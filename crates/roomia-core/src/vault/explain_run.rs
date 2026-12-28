//! An explain run: the planned calls of the chosen parts, filed in plan order. Each reply is
//! read and logged, its claims filed, and at the end the pages are written. The run log lets a
//! stopped or failed run go on later without asking again about what was answered. The caller
//! makes the model calls.

use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions, TryLockError},
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    thread,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use roomia_platform::fs::FileLock as _;
use serde::{Deserialize, Serialize};

use super::{
    CODE_WRITER, NoteActor, Vault,
    claims::{ClaimCheck, ClaimKey, claim_key},
    explain::{self, Call, Estimate, Plan},
    explain_log::{EXPLAIN_LOG_FILE, RunLog},
    explain_reply::{self, Rejected},
    explain_review::ReviewPacket,
    garden, inventory, parts, ranges,
};
use crate::{room::atomic_write, state::UnlockOnDrop};

/// In the room. Locked while a run goes, so two never pay for the same calls.
const LOCK_FILE: &str = "wiki-run.lock";
/// Parts queued by landed jobs for `roomia vault explain --auto`.
const AUTO_QUEUE_FILE: &str = "wiki-auto.json";
const AUTO_QUEUE_LOCK: &str = "wiki-auto-queue.lock";
/// The estimated tokens one pass of the stale-claim refresh may spend; the claims it does not
/// reach stay stale for the next pass or a manual run.
const REFRESH_TOKEN_BUDGET: u64 = 48_000;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PendingWiki {
    parts: BTreeSet<String>,
    files: BTreeSet<String>,
}

/// What an explain run of some parts works on.
#[derive(Debug)]
pub struct ExplainPlan {
    room: PathBuf,
    /// The whole project: pages link to every file of it and list them.
    project: Plan,
    /// The chosen parts alone.
    chosen: Plan,
}

impl ExplainPlan {
    /// What a run of the chosen parts from nothing is expected to make and cost.
    pub fn estimate(&self) -> Estimate {
        self.chosen.estimate
    }

    /// The calls still to make: those of the chosen parts, less what the run log has answers for.
    pub fn remaining(&self) -> Result<Vec<Call>> {
        let log = RunLog::open(&self.room.join(EXPLAIN_LOG_FILE))?;
        Ok(log.remaining(&self.chosen))
    }
}

/// What the agent of one call sent back.
#[derive(Clone, Debug)]
pub struct Answer {
    pub text: String,
    /// The account that wrote it, and its job: the writer of the claims.
    pub writer: String,
    pub job: String,
}

/// Where a run is.
#[derive(Debug)]
pub enum Progress<'a> {
    /// How many calls there are to make, before the first.
    Calls(usize),
    /// A file that goes into no prompt.
    LeftOut {
        number: Option<usize>,
        file: &'a str,
        reason: String,
    },
    /// Call `number` of `total`, 1-based, is about to be sent.
    Calling {
        number: usize,
        total: usize,
        files: usize,
    },
    Failed {
        number: usize,
    },
    Answered {
        number: usize,
        notes: usize,
        claims: usize,
        rejected: &'a [Rejected],
    },
}

/// What a run did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Explained {
    /// Calls sent to the agent.
    pub made: usize,
    /// Calls not answered, to make in a later run.
    pub left: usize,
    /// Asked to stop, or the wiki was turned off.
    pub stopped: bool,
    /// Why the run ended early by itself.
    pub failed: Option<String>,
    pub claims: usize,
    /// Pages created or changed.
    pub pages: usize,
    /// Pages a person wrote or edited, left as they are.
    pub kept: Vec<String>,
    /// The review input prepared for a strong reviewer: every claim that needs a look and a
    /// bounded sample of the current ones, citations already checked by code.
    pub review: Option<ReviewPacket>,
}

enum Writers<'a> {
    Serial(&'a mut dyn FnMut(&str) -> Result<Answer>),
    Parallel(usize, &'a (dyn Fn(&str) -> Result<Answer> + Sync)),
}

enum PendingAnswer<'scope> {
    Ready(Result<Answer>),
    Running(thread::ScopedJoinHandle<'scope, Result<Answer>>),
}

impl Writers<'_> {
    fn start<'scope, 'env: 'scope>(
        &mut self,
        scope: &'scope thread::Scope<'scope, 'env>,
        source: String,
        failed: &'scope AtomicBool,
    ) -> PendingAnswer<'scope>
    where
        Self: 'scope,
    {
        match self {
            Self::Serial(ask) => PendingAnswer::Ready(ask(&source)),
            Self::Parallel(_, ask) => {
                let ask = *ask;
                PendingAnswer::Running(scope.spawn(move || {
                    let result = ask(&source);
                    if result.is_err() {
                        failed.store(true, Ordering::Release);
                    }
                    result
                }))
            }
        }
    }
}

impl PendingAnswer<'_> {
    fn finish(self) -> Result<Answer> {
        match self {
            Self::Ready(answer) => answer,
            Self::Running(handle) => handle
                .join()
                .unwrap_or_else(|_| bail!("writer thread panicked")),
        }
    }
}

impl Vault {
    fn ensure_explainable(&self) -> Result<()> {
        ensure!(
            self.wiki(),
            "the wiki is off for this room (`[vault] wiki` in room.toml): nothing is explained"
        );
        ensure!(self.exists(), "no vault yet: run `roomia vault init`");
        Ok(())
    }

    /// Plans an explain run of the parts named, as [`parts::list`] names them. Refused while the
    /// wiki is off. Nothing is written and no model is called.
    pub fn explain_plan(&self, names: &BTreeSet<String>) -> Result<ExplainPlan> {
        self.ensure_explainable()?;
        let room = self.root.parent().context("the vault is not in a room")?;
        let options = inventory::Options {
            room: Some(room.to_owned()),
            ..Default::default()
        };
        let split = ranges::split(&self.workspace, &options)?;
        let chosen = parts::only(&split, names)?;
        Ok(ExplainPlan {
            room: room.to_owned(),
            project: explain::plan(split),
            chosen: explain::plan(chosen),
        })
    }

    /// Makes the calls of `planned` that have no answer yet, asking `ask` for each reply, with
    /// prose in `language`. `stop` is checked before each call, so a call that is out finishes
    /// and is kept. A call that fails, or a reply without a single readable note, ends the run.
    /// What was answered becomes claims and pages however the run ends.
    pub fn run_explain(
        &self,
        planned: &ExplainPlan,
        language: &str,
        mut ask: impl FnMut(&str) -> Result<Answer>,
        stop: impl Fn() -> bool,
        progress: impl FnMut(Progress<'_>),
    ) -> Result<Explained> {
        self.ensure_explainable()?;
        let lock = lock_run(&planned.room)?;
        self.run_explain_locked(
            planned,
            &BTreeSet::new(),
            language,
            Writers::Serial(&mut ask),
            stop,
            progress,
            lock,
        )
    }

    /// As [`Self::run_explain`], with up to eight independent writer calls at once.
    pub fn run_explain_parallel(
        &self,
        planned: &ExplainPlan,
        language: &str,
        parallel: usize,
        ask: impl Fn(&str) -> Result<Answer> + Sync,
        stop: impl Fn() -> bool,
        progress: impl FnMut(Progress<'_>),
    ) -> Result<Explained> {
        ensure!((1..=8).contains(&parallel), "parallel must be 1 to 8");
        if parallel == 1 {
            return self.run_explain(planned, language, ask, stop, progress);
        }
        self.ensure_explainable()?;
        let lock = lock_run(&planned.room)?;
        self.run_explain_locked(
            planned,
            &BTreeSet::new(),
            language,
            Writers::Parallel(parallel, &ask),
            stop,
            progress,
            lock,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_explain_locked(
        &self,
        planned: &ExplainPlan,
        changed_files: &BTreeSet<String>,
        language: &str,
        mut writers: Writers<'_>,
        stop: impl Fn() -> bool,
        mut progress: impl FnMut(Progress<'_>),
        _lock: UnlockOnDrop,
    ) -> Result<Explained> {
        let mut log = RunLog::open(&planned.room.join(EXPLAIN_LOG_FILE))?;
        let forget: BTreeSet<&str> = changed_files.iter().map(String::as_str).collect();
        log.forget_files(&forget)?;
        // A killed run may have logged an answer and not filed its claims.
        let mut out = Explained {
            claims: self.file_logged_claims(&log)?,
            ..Explained::default()
        };
        let calls = log.remaining(&planned.chosen);
        let total = calls.len();
        out.left = total;
        progress(Progress::Calls(total));
        let width = match writers {
            Writers::Serial(_) => 1,
            Writers::Parallel(width, _) => width,
        };
        let failed = AtomicBool::new(false);
        for (batch, chunk) in calls.chunks(width).enumerate() {
            // Join in plan order. Never refill a slot before checking every reply in
            // this batch, including replies that parsed to no notes.
            thread::scope(|scope| -> Result<()> {
                let mut pending = Vec::new();
                for (offset, call) in chunk.iter().enumerate() {
                    let number = batch * width + offset + 1;
                    if failed.load(Ordering::Acquire) {
                        break;
                    }
                    if stop() || !self.wiki() {
                        out.stopped = true;
                        break;
                    }
                    let mut prompt =
                        explain_reply::writer_prompt(self, &planned.project, call, language)?;
                    for skipped in &prompt.skipped {
                        progress(Progress::LeftOut {
                            number: Some(number),
                            file: &skipped.file,
                            reason: skipped.reason.to_string(),
                        });
                    }
                    let entry = log.start(&prompt, Utc::now(), self.project_head().as_deref())?;
                    let Some(source) = prompt.text.take() else {
                        log.finish(entry, Vec::new())?;
                        out.left -= 1;
                        continue;
                    };
                    let files: BTreeSet<&str> = prompt
                        .ranges
                        .iter()
                        .map(|range| range.file.as_str())
                        .collect();
                    if failed.load(Ordering::Acquire) {
                        break;
                    }
                    if width > 1 && (stop() || !self.wiki()) {
                        out.stopped = true;
                        break;
                    }
                    progress(Progress::Calling {
                        number,
                        total,
                        files: files.len(),
                    });
                    out.made += 1;
                    let work = writers.start(scope, source, &failed);
                    pending.push((number, entry, prompt, work));
                }
                for (number, entry, prompt, work) in pending {
                    let answer = match work.finish() {
                        Ok(answer) => answer,
                        Err(error) => {
                            progress(Progress::Failed { number });
                            out.failed.get_or_insert_with(|| format!("{error:#}"));
                            continue;
                        }
                    };
                    let reply = explain_reply::read_reply(self, &prompt, &answer.text);
                    progress(Progress::Answered {
                        number,
                        notes: reply.notes.len(),
                        claims: reply.notes.iter().map(|note| note.claims.len()).sum(),
                        rejected: &reply.rejected,
                    });
                    let unreadable = reply.notes.is_empty();
                    log.sign(entry, &answer.writer, &answer.job)?;
                    log.finish(entry, reply.notes)?;
                    out.claims += self.file_logged_claims(&log)?;
                    if unreadable {
                        // The next replies would likely be paid for and lost the same way.
                        let writer = answer.writer;
                        progress(Progress::Failed { number });
                        out.failed.get_or_insert_with(|| {
                            format!("the reply of {writer} had no readable note")
                        });
                        continue;
                    }
                    out.left -= 1;
                }
                Ok(())
            })?;
            if out.stopped || out.failed.is_some() {
                break;
            }
        }
        let noted = log
            .entries()
            .iter()
            .any(|entry| entry.reply.iter().flatten().next().is_some());
        if noted && self.wiki() {
            let records = planned.room.join(parts::RECORDS_FILE);
            let written = self.write_pages(&planned.project, &log, &records, language)?;
            // An interrupted multi-part run may already have finished whole parts.
            // Keep those answers too until the run can finish.
            if !out.stopped && out.failed.is_none() {
                log.forget(&written.settled)?;
            }
            out.pages = written.pages.len();
            out.kept = written.kept;
        }
        if self.wiki() {
            out.review = Some(self.explain_review_packet()?);
        }
        Ok(out)
    }

    /// Queues the parts `paths` changed for an automatic wiki refresh when the vault exists and
    /// both `[vault] wiki` and `[vault] wiki_auto_update` are on. Returns the parts queued.
    pub fn queue_wiki_auto(&self, paths: &[String]) -> Result<BTreeSet<String>> {
        if !self.exists() || !self.wiki() || !self.wiki_auto_update() || paths.is_empty() {
            return Ok(BTreeSet::new());
        }
        let room = self.root.parent().context("the vault is not in a room")?;
        let options = inventory::Options {
            room: Some(room.to_owned()),
            ..Default::default()
        };
        let changed = parts::changed(&self.workspace, paths, &options)?;
        if changed.is_empty() {
            return Ok(BTreeSet::new());
        }
        let files: BTreeSet<String> = paths
            .iter()
            .map(|raw| raw.replace('\\', "/"))
            .map(|path| {
                path.trim()
                    .trim_start_matches("./")
                    .trim_matches('/')
                    .to_owned()
            })
            .filter(|path| !path.is_empty())
            .collect();
        self.requeue_wiki_auto(&changed, &files)?;
        Ok(changed)
    }

    /// Takes the parts and changed files queued for `roomia vault explain --auto`.
    pub fn take_wiki_auto(&self) -> Result<Option<(BTreeSet<String>, BTreeSet<String>)>> {
        let room = self.root.parent().context("the vault is not in a room")?;
        let _lock = lock_auto_queue(room)?;
        let file = room.join(AUTO_QUEUE_FILE);
        let pending = load_pending_wiki(&file);
        match fs::remove_file(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("could not remove {}", file.display()));
            }
        }
        if pending.parts.is_empty() {
            return Ok(None);
        }
        Ok(Some((pending.parts, pending.files)))
    }

    /// Whether parts wait in the automatic refresh queue.
    pub fn wiki_auto_pending(&self) -> bool {
        self.root.parent().is_some_and(|room| {
            !load_pending_wiki(&room.join(AUTO_QUEUE_FILE))
                .parts
                .is_empty()
        })
    }

    /// Puts `parts` and `files` back into the automatic refresh queue.
    pub fn requeue_wiki_auto(
        &self,
        parts: &BTreeSet<String>,
        files: &BTreeSet<String>,
    ) -> Result<()> {
        if parts.is_empty() {
            return Ok(());
        }
        let room = self.root.parent().context("the vault is not in a room")?;
        let _lock = lock_auto_queue(room)?;
        let file = room.join(AUTO_QUEUE_FILE);
        let mut pending = load_pending_wiki(&file);
        pending.parts.extend(parts.iter().cloned());
        pending.files.extend(files.iter().cloned());
        let data = serde_json::to_vec(&pending)?;
        atomic_write(&file, &data).with_context(|| format!("could not write {}", file.display()))
    }

    /// Refreshes the currently existing `parts` in `language`, forgetting `changed_files` from
    /// the run log first so edited files are always re-read. Returns `None` when the wiki or
    /// auto-update is off or none of `parts` still has explainable source.
    pub fn refresh_wiki_parts(
        &self,
        parts: &BTreeSet<String>,
        changed_files: &BTreeSet<String>,
        language: &str,
        mut ask: impl FnMut(&str) -> Result<Answer>,
        stop: impl Fn() -> bool,
        mut progress: impl FnMut(Progress<'_>),
    ) -> Result<Option<Explained>> {
        if !self.exists() || !self.wiki() || !self.wiki_auto_update() || parts.is_empty() {
            return Ok(None);
        }
        let room = self.root.parent().context("the vault is not in a room")?;
        let options = inventory::Options {
            room: Some(room.to_owned()),
            ..Default::default()
        };
        let split = ranges::split(&self.workspace, &options)?;
        let crates = parts::crate_roots(&split.ranges);
        let listed: BTreeSet<&str> = split
            .ranges
            .iter()
            .map(|range| parts::part_of(&range.file, &crates))
            .collect();
        let active: BTreeSet<String> = parts
            .iter()
            .filter(|name| listed.contains(name.as_str()))
            .cloned()
            .collect();
        if active.is_empty() {
            return Ok(None);
        }
        // One lock for the whole refresh: the claim calls and the part calls are a single run,
        // so no other run pays for the same change while this one is out.
        let lock = lock_run(room)?;
        // Only the claims the changed files touched are rewritten, one call each within the
        // refresh budget; the parts the refresh owns are not generated again, even when the
        // budget deferred some of their claims. Every other record stays byte for byte.
        let (mut out, handled) = self.stale_claim_refresh(
            language,
            Some(changed_files),
            &mut ask,
            &stop,
            &mut progress,
        )?;
        if out.failed.is_some() || out.stopped {
            return Ok(Some(out));
        }
        // A part with a changed file the refresh did not touch still falls back to the part
        // calls; the files the refresh owns are left out of them.
        let regenerate: BTreeSet<String> = active
            .iter()
            .filter(|part| {
                changed_files.iter().any(|file| {
                    parts::part_of(file, &crates) == part.as_str() && !handled.contains(file)
                })
            })
            .cloned()
            .collect();
        if regenerate.is_empty() {
            return Ok(Some(out));
        }
        let covered = ranges::Split {
            ranges: split
                .ranges
                .iter()
                .filter(|range| !handled.contains(range.file.as_str()))
                .cloned()
                .collect(),
            skipped: split
                .skipped
                .iter()
                .filter(|skipped| !handled.contains(skipped.file.as_str()))
                .cloned()
                .collect(),
        };
        let chosen = parts::only(&covered, &regenerate)?;
        let planned = ExplainPlan {
            room: room.to_owned(),
            project: explain::plan(split),
            chosen: explain::plan(chosen),
        };
        let pending: BTreeSet<String> = changed_files.difference(&handled).cloned().collect();
        let done = self.run_explain_locked(
            &planned,
            &pending,
            language,
            Writers::Serial(&mut ask),
            stop,
            progress,
            lock,
        )?;
        out.made += done.made;
        out.left += done.left;
        out.claims += done.claims;
        out.stopped |= done.stopped;
        out.failed = done.failed;
        out.pages = done.pages;
        out.kept = done.kept;
        out.review = done.review;
        Ok(Some(out))
    }

    /// Rewrites the claims that need a look, one call each, within [`REFRESH_TOKEN_BUDGET`]
    /// estimated tokens; the claims it does not reach stay stale for the next pass or a manual
    /// run. `Ok(None)` when the wiki or auto-update is off, there is no vault, or the run lock
    /// is held. No pages are written: what a claim says reaches them on the next explain.
    pub fn refresh_stale_claims(
        &self,
        language: &str,
        ask: impl FnMut(&str) -> Result<Answer>,
        stop: impl Fn() -> bool,
        progress: impl FnMut(Progress<'_>),
    ) -> Result<Option<Explained>> {
        if !self.exists() || !self.wiki() || !self.wiki_auto_update() {
            return Ok(None);
        }
        let room = self.root.parent().context("the vault is not in a room")?;
        let _lock = lock_run(room)?;
        self.stale_claim_refresh(language, None, ask, stop, progress)
            .map(|(out, _)| Some(out))
    }

    /// The stale-claim refresh itself; the caller holds the run lock. With `affected` files
    /// only the claims whose evidence quotes one of them are rewritten, and the returned set is
    /// the changed files those claims touched: the refresh owns them, so the part calls skip
    /// them. `None` rewrites every stale claim and owns nothing.
    fn stale_claim_refresh(
        &self,
        language: &str,
        affected: Option<&BTreeSet<String>>,
        mut ask: impl FnMut(&str) -> Result<Answer>,
        stop: impl Fn() -> bool,
        mut progress: impl FnMut(Progress<'_>),
    ) -> Result<(Explained, BTreeSet<String>)> {
        let stale = self.stale_claims()?;
        let mut handled = BTreeSet::new();
        let wanted = match affected {
            Some(files) => {
                let mut wanted = 0;
                for (_, check) in &stale.claims {
                    let touched = touched_files(check, files);
                    wanted += usize::from(!touched.is_empty());
                    handled.extend(touched);
                }
                wanted
            }
            None => stale.claims.len(),
        };
        // Every prompt is built before the first call: what cannot be asked costs nothing and
        // stays stale, and the budget is checked against the estimates.
        let mut planned = Vec::new();
        let mut spent = 0u64;
        for (claim, check) in &stale.claims {
            if affected.is_some_and(|files| touched_files(check, files).is_empty()) {
                continue;
            }
            let prompt = explain_reply::claim_prompt(self, claim, check, language)?;
            let Some(text) = prompt.text.clone() else {
                for skipped in &prompt.skipped {
                    progress(Progress::LeftOut {
                        number: None,
                        file: &skipped.file,
                        reason: skipped.reason.to_string(),
                    });
                }
                continue;
            };
            let estimate = garden::estimate_tokens(&text, 1);
            if spent + estimate > REFRESH_TOKEN_BUDGET {
                break;
            }
            spent += estimate;
            let superseded = claim_key(&claim.text, &claim.evidence);
            planned.push((claim.id.clone(), superseded, text, prompt));
        }
        let room = self.root.parent().context("the vault is not in a room")?;
        // Opened before the first call: an unreadable log fails here, with nothing paid.
        let mut log = RunLog::open(&room.join(EXPLAIN_LOG_FILE))?;
        let mut out = Explained::default();
        let total = planned.len();
        progress(Progress::Calls(total));
        for (number, (id, superseded, text, prompt)) in (1..).zip(&planned) {
            if stop() || !self.wiki() || !self.wiki_auto_update() {
                out.stopped = true;
                break;
            }
            let files: BTreeSet<&str> = prompt
                .ranges
                .iter()
                .map(|range| range.file.as_str())
                .collect();
            progress(Progress::Calling {
                number,
                total,
                files: files.len(),
            });
            out.made += 1;
            let answer = match ask(text) {
                Ok(answer) => answer,
                Err(error) => {
                    out.failed = Some(format!("{error:#}"));
                    break;
                }
            };
            let reply = explain_reply::read_claim_reply(self, prompt, &answer.text);
            let taken = reply.claim.is_some();
            progress(Progress::Answered {
                number,
                notes: 0,
                claims: usize::from(taken),
                rejected: &reply.rejected,
            });
            let Some(reply_claim) = reply.claim else {
                // The next replies would likely be paid for and lost the same way.
                out.failed = Some(format!(
                    "the reply of {} had no readable claim",
                    answer.writer
                ));
                break;
            };
            let actor = NoteActor::Agent {
                writer: if answer.writer.is_empty() {
                    CODE_WRITER
                } else {
                    &answer.writer
                },
                job: &answer.job,
            };
            // The log lets go of the old claim first: a run killed in between still has it in
            // its record, while the other order would let a resume file it a second time.
            if let Err(error) = log.forget_claim(superseded).and_then(|()| {
                self.refresh_claim(
                    actor,
                    id,
                    Some(&reply_claim.text),
                    Some(reply_claim.evidence),
                )
            }) {
                out.failed = Some(format!("{error:#}"));
                break;
            }
            out.claims += 1;
        }
        out.left = wanted.saturating_sub(out.claims);
        if self.wiki() {
            out.review = Some(self.explain_review_packet()?);
        }
        Ok((out, handled))
    }

    /// Refreshes the wiki pages of the parts `paths` changed when `[vault] wiki` and
    /// `[vault] wiki_auto_update` are both on. Never fails: any error is captured in
    /// [`Explained::failed`].
    pub fn refresh_wiki_after_landing(
        &self,
        paths: &[String],
        language: &str,
        ask: impl FnMut(&str) -> Result<Answer>,
        progress: impl FnMut(Progress<'_>),
    ) -> Option<Explained> {
        match self.queue_wiki_auto(paths) {
            Ok(queued) if queued.is_empty() => return None,
            Ok(_) => {}
            Err(error) => {
                return Some(Explained {
                    failed: Some(format!("{error:#}")),
                    ..Explained::default()
                });
            }
        }
        let (parts, files) = match self.take_wiki_auto() {
            Ok(Some(taken)) => taken,
            Ok(None) => return None,
            Err(error) => {
                return Some(Explained {
                    failed: Some(format!("{error:#}")),
                    ..Explained::default()
                });
            }
        };
        match self.refresh_wiki_parts(
            &parts,
            &files,
            language,
            ask,
            || !self.wiki_auto_update(),
            progress,
        ) {
            Ok(done) => done,
            Err(error) => Some(Explained {
                failed: Some(format!("{error:#}")),
                ..Explained::default()
            }),
        }
    }

    /// Files the claims of the log's answers that are not stored yet.
    fn file_logged_claims(&self, log: &RunLog) -> Result<usize> {
        let mut stored: BTreeSet<ClaimKey> = self
            .claims()?
            .claims
            .iter()
            .map(|claim| claim_key(&claim.text, &claim.evidence))
            .collect();
        let mut filed = 0;
        for entry in log.entries() {
            let actor = NoteActor::Agent {
                writer: if entry.writer.is_empty() {
                    CODE_WRITER
                } else {
                    &entry.writer
                },
                job: &entry.job,
            };
            for claim in entry.reply.iter().flatten().flat_map(|note| &note.claims) {
                if stored.insert(claim_key(&claim.text, &claim.evidence)) {
                    self.file_claim(actor, &claim.text, claim.evidence.clone())?;
                    filed += 1;
                }
            }
        }
        Ok(filed)
    }
}

/// The files of `files` a stale claim's evidence quotes, where the lines are now included so a
/// moved excerpt still counts as touched.
fn touched_files(check: &ClaimCheck, files: &BTreeSet<String>) -> BTreeSet<String> {
    let mut touched = BTreeSet::new();
    for piece in &check.evidence {
        for file in [
            piece.evidence.file.as_str(),
            piece.place().map_or("", |place| place.file.as_str()),
        ] {
            if files.contains(file) {
                touched.insert(file.to_owned());
            }
        }
    }
    touched
}

/// Holds the run lock until the returned guard is dropped.
fn lock_run(room: &Path) -> Result<UnlockOnDrop> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(room.join(LOCK_FILE))
        .context("could not open the explain lock")?;
    match file.try_lock_file() {
        Ok(()) => Ok(UnlockOnDrop(file)),
        Err(TryLockError::WouldBlock) => bail!("an explain run is already going in this room"),
        Err(TryLockError::Error(error)) => Err(error).context("could not lock the explain run"),
    }
}

fn lock_auto_queue(room: &Path) -> Result<UnlockOnDrop> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(room.join(AUTO_QUEUE_LOCK))
        .context("could not open the wiki auto-update queue lock")?;
    file.lock_file()
        .context("could not lock the wiki auto-update queue")?;
    Ok(UnlockOnDrop(file))
}

fn load_pending_wiki(path: &Path) -> PendingWiki {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        fs,
        sync::{Mutex, mpsc},
        time::Duration,
    };

    use tempfile::TempDir;

    use super::*;
    use crate::vault::{parts::State, project_git};

    struct Fixture {
        _temp: TempDir,
        workspace: PathBuf,
        vault: Vault,
    }

    impl Fixture {
        /// Two crates of one file each, committed, with an empty vault.
        fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let workspace = roomia_platform::fs::canonicalize(temp.path())?;
            for (file, body) in [
                (".gitignore", ".roomia/\n"),
                ("one/Cargo.toml", "[package]\n"),
                ("one/src/lib.rs", "fn one() {}\n"),
                ("two/Cargo.toml", "[package]\n"),
                ("two/src/lib.rs", "fn two() {}\n"),
            ] {
                let path = workspace.join(file);
                fs::create_dir_all(path.parent().context("no parent")?)?;
                fs::write(path, body)?;
            }
            for args in [
                &["init", "-q"][..],
                &["add", "-A"],
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.com",
                    "commit",
                    "-q",
                    "-m",
                    "start",
                ],
            ] {
                let out = project_git(&workspace).args(args).output()?;
                ensure!(out.status.success(), "git {args:?} failed");
            }
            let room = workspace.join(".roomia");
            fs::create_dir_all(&room)?;
            let vault = Vault::init(&room, &workspace)?;
            Ok(Self {
                _temp: temp,
                workspace,
                vault,
            })
        }

        fn room(&self) -> PathBuf {
            self.workspace.join(".roomia")
        }

        fn plan(&self, names: &[&str]) -> Result<ExplainPlan> {
            let names = names.iter().map(|name| (*name).to_owned()).collect();
            self.vault.explain_plan(&names)
        }

        fn states(&self) -> Result<Vec<State>> {
            let records = self.room().join(parts::RECORDS_FILE);
            let listing = parts::list(&self.workspace, &records, &Default::default())?;
            Ok(listing
                .parts
                .iter()
                .filter(|part| part.name != parts::ROOT_PART)
                .map(|part| part.state)
                .collect())
        }
    }

    /// A writer that answers every file it was shown, with one claim per source file.
    fn fake(prompt: &str) -> Result<Answer> {
        let mut text = String::new();
        for file in ["one/Cargo.toml", "one/src/lib.rs"] {
            if prompt.contains(&format!("### {file},")) {
                text.push_str(&format!("@@note {file}\nProsa.\n"));
                if file.ends_with(".rs") {
                    text.push_str(&format!(
                        "@@claim Faz um.\n@@quote {file} 1-1\n|fn one() {{}}\n"
                    ));
                }
                text.push_str("@@end\n");
            }
        }
        Ok(Answer {
            text,
            writer: "fake".to_owned(),
            job: "j0001".to_owned(),
        })
    }

    // Force one file per call without relying on the planner's packing limits.
    fn separate_files(fixture: &Fixture) -> Result<ExplainPlan> {
        let mut plan = fixture.plan(&["one", "two"])?;
        plan.chosen.calls = plan
            .chosen
            .calls
            .into_iter()
            .flat_map(|call| call.ranges)
            .map(|range| Call {
                bytes: range.bytes,
                ranges: vec![range],
            })
            .collect();
        assert_eq!(plan.chosen.calls.len(), 4);
        Ok(plan)
    }

    fn both_crates(prompt: &str) -> Result<Answer> {
        let mut answer = fake(prompt)?;
        for file in ["two/Cargo.toml", "two/src/lib.rs"] {
            if prompt.contains(&format!("### {file},")) {
                answer.text = format!("@@note {file}\nSecond.\n@@end\n");
            }
        }
        Ok(answer)
    }

    #[test]
    fn overlapping_writers_file_the_same_answers_as_serial() -> Result<()> {
        let serial = Fixture::new()?;
        let expected = serial.vault.run_explain(
            &separate_files(&serial)?,
            "en",
            both_crates,
            || false,
            |_| {},
        )?;
        let fixture = Fixture::new()?;
        let planned = separate_files(&fixture)?;
        let (send, receive) = mpsc::channel();
        let receive = Mutex::new(receive);
        let mut answered = Vec::new();
        let done = fixture.vault.run_explain_parallel(
            &planned,
            "en",
            2,
            |prompt| {
                if prompt.contains("### one/Cargo.toml,") {
                    receive
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))?;
                } else if prompt.contains("### one/src/lib.rs,") {
                    send.send(())?;
                }
                both_crates(prompt)
            },
            || false,
            |step| {
                if let Progress::Answered { number, .. } = step {
                    answered.push(number);
                }
            },
        )?;
        assert_eq!(answered, [1, 2, 3, 4]);
        assert_eq!(done, expected);
        for call in &planned.chosen.calls {
            let page = format!("wiki/files/{}.md", call.ranges[0].file);
            assert_eq!(
                fs::read(fixture.vault.root.join(&page))?,
                fs::read(serial.vault.root.join(page))?
            );
        }
        Ok(())
    }

    #[test]
    fn failure_drains_the_other_writer_then_resumes() -> Result<()> {
        let fixture = Fixture::new()?;
        let planned = separate_files(&fixture)?;
        let (send, receive) = mpsc::channel();
        let receive = Mutex::new(receive);
        let done = fixture.vault.run_explain_parallel(
            &planned,
            "en",
            2,
            |prompt| {
                if prompt.contains("### one/Cargo.toml,") {
                    receive
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))?;
                    bail!("no quota");
                }
                send.send(())?;
                both_crates(prompt)
            },
            || false,
            |_| {},
        )?;
        assert_eq!(done.failed.as_deref(), Some("no quota"));
        assert_eq!((done.made, done.left, done.claims), (2, 3, 1));
        assert_eq!(planned.remaining()?.len(), 3);
        let resumed =
            fixture
                .vault
                .run_explain_parallel(&planned, "en", 2, both_crates, || false, |_| {})?;
        assert_eq!((resumed.made, resumed.left, resumed.claims), (3, 0, 0));
        Ok(())
    }

    #[test]
    fn stop_drains_the_batch_and_resume_skips_a_finished_part() -> Result<()> {
        let fixture = Fixture::new()?;
        let planned = separate_files(&fixture)?;
        let stop = AtomicBool::new(false);
        let done = fixture.vault.run_explain_parallel(
            &planned,
            "en",
            2,
            |prompt| {
                if prompt.contains("### one/src/lib.rs,") {
                    stop.store(true, Ordering::Release);
                }
                both_crates(prompt)
            },
            || stop.load(Ordering::Acquire),
            |_| {},
        )?;
        assert!(done.stopped);
        assert_eq!((done.made, done.left, done.claims), (2, 2, 1));
        assert_eq!(fixture.states()?, [State::UpToDate, State::NeverDone]);
        let resumed =
            fixture
                .vault
                .run_explain_parallel(&planned, "en", 2, both_crates, || false, |_| {})?;
        assert_eq!((resumed.made, resumed.left), (2, 0));
        assert_eq!(fixture.states()?, [State::UpToDate, State::UpToDate]);
        Ok(())
    }

    #[test]
    fn a_run_files_claims_writes_pages_and_forgets_the_settled_part() -> Result<()> {
        let fixture = Fixture::new()?;
        let planned = fixture.plan(&["one"])?;
        assert_eq!(planned.remaining()?.len(), 1);
        let mut seen = String::new();

        let done = fixture.vault.run_explain(
            &planned,
            "pt-BR",
            |prompt| {
                seen = prompt.to_owned();
                fake(prompt)
            },
            || false,
            |_| {},
        )?;

        assert!(seen.contains("claims in pt-BR."));
        assert!(!seen.contains("### two/"));
        assert_eq!((done.made, done.left, done.claims), (1, 0, 1));
        assert_eq!((done.stopped, done.failed), (false, None));
        let review = done.review.as_ref().context("no review packet")?;
        assert_eq!((review.claims, review.risky, review.sampled), (1, 0, 1));
        assert!(review.tokens > 0);
        assert!(done.pages > 0);
        let page = fs::read_to_string(fixture.vault.root.join("wiki/files/one/src/lib.rs.md"))?;
        assert!(page.contains("## Afirmações"));
        assert_eq!(fixture.vault.claims()?.claims[0].writer, "fake");
        assert_eq!(fixture.states()?, [State::UpToDate, State::NeverDone]);
        let log = RunLog::open(&fixture.room().join(EXPLAIN_LOG_FILE))?;
        assert_eq!(log.entries(), []);

        // Refreshing asks again, and the same claim is not stored twice.
        let again = fixture
            .vault
            .run_explain(&planned, "pt-BR", fake, || false, |_| {})?;
        assert_eq!((again.made, again.claims), (1, 0));
        assert_eq!(fixture.vault.claims()?.claims.len(), 1);
        Ok(())
    }

    #[test]
    fn a_failed_or_stopped_run_goes_on_later() -> Result<()> {
        let fixture = Fixture::new()?;
        let planned = fixture.plan(&["one"])?;

        let failed =
            fixture
                .vault
                .run_explain(&planned, "en", |_| bail!("no quota"), || false, |_| {})?;
        assert_eq!((failed.made, failed.left), (1, 1));
        assert_eq!(failed.failed.as_deref(), Some("no quota"));

        let asked = Cell::new(false);
        let stopped = fixture.vault.run_explain(
            &planned,
            "en",
            |prompt| {
                asked.set(true);
                fake(prompt)
            },
            || true,
            |_| {},
        )?;
        assert!(stopped.stopped && !asked.get());
        assert_eq!((stopped.made, stopped.left, stopped.pages), (0, 1, 0));

        // A reply with one of the two notes leaves only the other file to ask about.
        let partial = fixture.vault.run_explain(
            &planned,
            "en",
            |_| {
                Ok(Answer {
                    text: "@@note one/Cargo.toml\nText.\n@@end\n".to_owned(),
                    writer: "fake".to_owned(),
                    job: "j0002".to_owned(),
                })
            },
            || false,
            |_| {},
        )?;
        assert_eq!((partial.made, partial.failed), (1, None));
        assert_eq!(fixture.states()?, [State::NeverDone, State::NeverDone]);
        let left = planned.remaining()?;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].ranges.len(), 1);
        assert_eq!(left[0].ranges[0].file, "one/src/lib.rs");

        let done = fixture
            .vault
            .run_explain(&planned, "en", fake, || false, |_| {})?;
        assert_eq!((done.made, done.left, done.claims), (1, 0, 1));
        assert_eq!(fixture.states()?, [State::UpToDate, State::NeverDone]);
        Ok(())
    }

    #[test]
    fn a_reply_without_notes_ends_the_run() -> Result<()> {
        let fixture = Fixture::new()?;
        let done = fixture.vault.run_explain(
            &fixture.plan(&["one"])?,
            "en",
            |_| {
                Ok(Answer {
                    text: "I cannot.".to_owned(),
                    writer: "fake".to_owned(),
                    job: "j0003".to_owned(),
                })
            },
            || false,
            |_| {},
        )?;
        assert_eq!((done.made, done.left), (1, 1));
        assert_eq!(
            done.failed.as_deref(),
            Some("the reply of fake had no readable note")
        );
        Ok(())
    }

    #[test]
    fn refused_with_the_wiki_off_or_an_unknown_part_or_a_run_going() -> Result<()> {
        let fixture = Fixture::new()?;
        let error = fixture.plan(&["three"]).unwrap_err().to_string();
        assert!(error.contains("no part named three"), "{error}");

        let planned = fixture.plan(&["one"])?;
        let held = lock_run(&fixture.room())?;
        let error = fixture
            .vault
            .run_explain(&planned, "en", fake, || false, |_| {})
            .unwrap_err();
        assert!(error.to_string().contains("already going"), "{error}");
        drop(held);

        fs::write(fixture.room().join("room.toml"), "[vault]\nwiki = false\n")?;
        let error = fixture.plan(&["one"]).unwrap_err().to_string();
        assert!(error.contains("the wiki is off"), "{error}");
        assert!(
            fixture
                .vault
                .run_explain(&planned, "en", fake, || false, |_| {})
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn landing_refresh_respects_switches_updates_only_changed_parts_and_never_fails() -> Result<()>
    {
        let fixture = Fixture::new()?;
        let changed = vec!["one/src/lib.rs".to_owned()];

        // Default OFF: no call is made and nothing is written.
        let called = Cell::new(false);
        let outcome = fixture.vault.refresh_wiki_after_landing(
            &changed,
            "en",
            |prompt| {
                called.set(true);
                fake(prompt)
            },
            |_| {},
        );
        assert_eq!(outcome, None);
        assert!(!called.get());
        assert_eq!(fixture.states()?, [State::NeverDone, State::NeverDone]);

        // Wiki off with auto-update on: still nothing runs.
        fs::write(
            fixture.room().join("room.toml"),
            "[vault]\nwiki = false\nwiki_auto_update = true\n",
        )?;
        assert_eq!(
            fixture
                .vault
                .refresh_wiki_after_landing(&changed, "en", fake, |_| {}),
            None
        );

        // Two landings before a pass make one queued refresh, taken once.
        fs::write(
            fixture.room().join("room.toml"),
            "[vault]\nwiki_auto_update = true\n",
        )?;
        fixture.vault.queue_wiki_auto(&changed)?;
        fixture.vault.queue_wiki_auto(&changed)?;
        assert!(fixture.vault.wiki_auto_pending());
        let (parts, files) = fixture.vault.take_wiki_auto()?.context("queued")?;
        assert_eq!((parts.len(), files.len()), (1, 1));
        assert!(!fixture.vault.wiki_auto_pending());
        assert_eq!(fixture.vault.take_wiki_auto()?, None);

        // Both on: refreshes only `one`, leaving `two` untouched.
        fs::write(
            fixture.room().join("room.toml"),
            "[vault]\nwiki = true\nwiki_auto_update = true\n",
        )?;
        let done = fixture
            .vault
            .refresh_wiki_after_landing(&changed, "en", fake, |_| {})
            .context("expected auto refresh")?;
        assert_eq!((done.made, done.left, done.failed), (1, 0, None));
        assert_eq!(fixture.states()?, [State::UpToDate, State::NeverDone]);
        assert!(
            fixture
                .vault
                .root
                .join("wiki/files/one/src/lib.rs.md")
                .is_file()
        );
        assert!(
            !fixture
                .vault
                .root
                .join("wiki/files/two/src/lib.rs.md")
                .exists()
        );

        // A failing agent call is captured, never turning into a landing failure.
        let failed = fixture
            .vault
            .refresh_wiki_after_landing(&changed, "en", |_| bail!("quota spent"), |_| {})
            .context("expected captured failure")?;
        assert_eq!(failed.failed.as_deref(), Some("quota spent"));
        Ok(())
    }

    /// The claims of the fixture's vault, by text, with their record bytes.
    fn claim_records(fixture: &Fixture) -> Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        for claim in &fixture.vault.claims()?.claims {
            let record =
                fs::read_to_string(fixture.vault.root.join(format!("claims/{}.toml", claim.id)))?;
            out.push((claim.text.clone(), record));
        }
        Ok(out)
    }

    #[test]
    fn one_stale_claim_gets_one_call_and_other_records_stay_identical() -> Result<()> {
        let fixture = Fixture::new()?;
        let actor = NoteActor::Agent {
            writer: "fake",
            job: "j0001",
        };
        fs::write(
            fixture.workspace.join("one/src/lib.rs"),
            "fn one() {\n    let kept = 1;\n    kept + 1\n}\n",
        )?;
        let stale_quote = fixture.vault.quote("one/src/lib.rs", 2, 3)?;
        let kept_quote = fixture.vault.quote("one/src/lib.rs", 1, 1)?;
        fixture
            .vault
            .file_claim(actor, "One adds one.", vec![stale_quote])?;
        fixture
            .vault
            .file_claim(actor, "One opens.", vec![kept_quote])?;
        let before = claim_records(&fixture)?;

        // Only the first claim's lines change: the second stays current.
        fs::write(
            fixture.workspace.join("one/src/lib.rs"),
            "fn one() {\n    let kept = 1;\n    kept + 2\n}\n",
        )?;
        let stale = fixture.vault.stale_claims()?;
        assert_eq!(stale.claims.len(), 1);
        assert_eq!(stale.claims[0].0.text, "One adds one.");

        fs::write(
            fixture.room().join("room.toml"),
            "[vault]\nwiki_auto_update = true\n",
        )?;
        let calls = Cell::new(0);
        let done = fixture
            .vault
            .refresh_stale_claims(
                "en",
                |_| {
                    calls.set(calls.get() + 1);
                    Ok(Answer {
                        text: "@@claim One adds two.\n@@quote one/src/lib.rs 2-3\n|    let kept = 1;\n|    kept + 2\n"
                            .to_owned(),
                        writer: "fake".to_owned(),
                        job: "j0002".to_owned(),
                    })
                },
                || false,
                |_| {},
            )?
            .context("expected a refresh")?;

        assert_eq!(calls.get(), 1);
        assert_eq!(
            (done.made, done.left, done.claims, done.failed),
            (1, 0, 1, None)
        );
        assert!(done.review.is_some());
        let after = claim_records(&fixture)?;
        assert_eq!(after.len(), 2);
        let kept = after
            .iter()
            .find(|(text, _)| text == "One opens.")
            .context("kept claim")?;
        let untouched = before
            .iter()
            .find(|(text, _)| text == "One opens.")
            .context("before")?;
        assert_eq!(kept.1, untouched.1);
        let refreshed = fixture
            .vault
            .claims()?
            .claims
            .into_iter()
            .find(|claim| claim.text == "One adds two.")
            .context("refreshed claim")?;
        assert!(fixture.vault.check_claims(std::slice::from_ref(&refreshed))[0].is_current());
        assert_eq!(fixture.vault.claims()?.claims.len(), 2);
        Ok(())
    }

    #[test]
    fn the_claim_refresh_is_opt_in_and_a_bad_reply_leaves_the_record() -> Result<()> {
        let fixture = Fixture::new()?;
        let actor = NoteActor::Agent {
            writer: "fake",
            job: "j0001",
        };
        fs::write(
            fixture.workspace.join("one/src/lib.rs"),
            "fn one() {\n    let kept = 1;\n    kept + 1\n}\n",
        )?;
        let quote = fixture.vault.quote("one/src/lib.rs", 2, 3)?;
        fixture
            .vault
            .file_claim(actor, "One adds one.", vec![quote])?;
        fs::write(
            fixture.workspace.join("one/src/lib.rs"),
            "fn one() {\n    let kept = 1;\n    kept + 2\n}\n",
        )?;
        let before = claim_records(&fixture)?;
        let called = Cell::new(false);

        // Opt-in stays: without `wiki_auto_update` nothing is asked or written.
        let off = fixture.vault.refresh_stale_claims(
            "en",
            |_| {
                called.set(true);
                bail!("must not be called")
            },
            || false,
            |_| {},
        )?;
        assert_eq!(off, None);
        assert!(!called.get());

        fs::write(
            fixture.room().join("room.toml"),
            "[vault]\nwiki_auto_update = true\n",
        )?;
        let done = fixture
            .vault
            .refresh_stale_claims(
                "en",
                |_| {
                    called.set(true);
                    Ok(Answer {
                        text: "I cannot.".to_owned(),
                        writer: "fake".to_owned(),
                        job: "j0002".to_owned(),
                    })
                },
                || false,
                |_| {},
            )?
            .context("expected a refresh")?;

        assert!(called.get());
        assert_eq!((done.made, done.claims), (1, 0));
        assert_eq!(
            done.failed.as_deref(),
            Some("the reply of fake had no readable claim")
        );
        assert_eq!(claim_records(&fixture)?, before);
        Ok(())
    }

    #[test]
    fn the_auto_refresh_rewrites_only_the_claims_the_change_touched() -> Result<()> {
        let fixture = Fixture::new()?;
        let actor = NoteActor::Agent {
            writer: "fake",
            job: "j0001",
        };
        for (file, body) in [
            (
                "one/src/lib.rs",
                "fn one() {\n    let kept = 1;\n    kept + 1\n}\n",
            ),
            ("two/src/lib.rs", "fn two() {\n    1\n}\n"),
        ] {
            fs::write(fixture.workspace.join(file), body)?;
        }
        for args in [
            &["add", "-A"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "-m",
                "content",
            ][..],
        ] {
            let out = project_git(&fixture.workspace).args(args).output()?;
            ensure!(out.status.success(), "git {args:?} failed");
        }
        fixture.vault.file_claim(
            actor,
            "One adds one.",
            vec![fixture.vault.quote("one/src/lib.rs", 2, 3)?],
        )?;
        fixture.vault.file_claim(
            actor,
            "Two returns one.",
            vec![fixture.vault.quote("two/src/lib.rs", 2, 2)?],
        )?;
        let before = claim_records(&fixture)?;

        // Both claims go stale, but only `one` lands: `two`'s claim is not this change's.
        fs::write(
            fixture.workspace.join("one/src/lib.rs"),
            "fn one() {\n    let kept = 1;\n    kept + 2\n}\n",
        )?;
        fs::write(
            fixture.workspace.join("two/src/lib.rs"),
            "fn two() {\n    2\n}\n",
        )?;
        for args in [
            &["add", "-A"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "-m",
                "change",
            ][..],
        ] {
            let out = project_git(&fixture.workspace).args(args).output()?;
            ensure!(out.status.success(), "git {args:?} failed");
        }
        fs::write(
            fixture.room().join("room.toml"),
            "[vault]\nwiki_auto_update = true\n",
        )?;
        let changed = vec!["one/src/lib.rs".to_owned()];
        let stale = fixture.vault.stale_claims()?;
        assert_eq!(stale.claims.len(), 2);

        // The run lock is taken before any model call: held, the refresh spends nothing.
        let held = lock_run(&fixture.room())?;
        let locked = fixture
            .vault
            .refresh_wiki_after_landing(&changed, "en", fake, |_| {})
            .context("expected a captured failure")?;
        assert!(
            locked
                .failed
                .as_deref()
                .is_some_and(|error| error.contains("already going")),
            "{:?}",
            locked.failed
        );
        drop(held);

        let prompts = std::cell::RefCell::new(Vec::new());
        let done = fixture
            .vault
            .refresh_wiki_after_landing(
                &changed,
                "en",
                |prompt| {
                    prompts.borrow_mut().push(prompt.to_owned());
                    if prompt.contains("Rewrite one claim") {
                        return Ok(Answer {
                            text: "@@claim One adds two.\n@@quote one/src/lib.rs 2-3\n|    let \
                                   kept = 1;\n|    kept + 2\n"
                                .to_owned(),
                            writer: "fake".to_owned(),
                            job: "j0002".to_owned(),
                        });
                    }
                    let mut files = BTreeSet::new();
                    let mut text = String::new();
                    for line in prompt.lines() {
                        if let Some(rest) = line.strip_prefix("### ")
                            && let Some(file) = rest.split(", lines").next()
                            && files.insert(file.to_owned())
                        {
                            text.push_str(&format!("@@note {file}\nProsa.\n@@end\n"));
                        }
                    }
                    Ok(Answer {
                        text,
                        writer: "fake".to_owned(),
                        job: "j0002".to_owned(),
                    })
                },
                |_| {},
            )
            .context("expected a refresh")?;

        // The touched claim gets its one call; the part it belongs to is not generated again.
        let prompts = prompts.into_inner();
        assert_eq!(prompts.len(), 1, "{prompts:#?}");
        assert!(prompts[0].contains("Rewrite one claim"));
        assert!(!prompts[0].contains("two/src/lib.rs"));
        assert_eq!(
            (done.made, done.left, done.pages, done.failed),
            (1, 0, 0, None)
        );
        assert_eq!(done.claims, 1);
        assert!(
            !fixture
                .vault
                .root
                .join("wiki/files/one/src/lib.rs.md")
                .exists()
        );

        let after = claim_records(&fixture)?;
        assert_eq!(after.len(), 2);
        let untouched = before
            .iter()
            .find(|(text, _)| text == "Two returns one.")
            .context("before")?;
        let kept = after
            .iter()
            .find(|(text, _)| text == "Two returns one.")
            .context("kept claim")?;
        assert_eq!(kept.1, untouched.1);
        let stale = fixture.vault.stale_claims()?;
        assert_eq!(stale.claims.len(), 1);
        assert_eq!(stale.claims[0].0.text, "Two returns one.");
        Ok(())
    }

    #[test]
    fn a_resume_after_a_selective_refresh_does_not_file_the_old_claim_again() -> Result<()> {
        let fixture = Fixture::new()?;
        fs::write(
            fixture.room().join("room.toml"),
            "[vault]\nwiki_auto_update = true\n",
        )?;
        // Both parts stay unfinished: only lib.rs gets a note, so the log keeps its claim.
        for part in ["one", "two"] {
            fixture.vault.run_explain(
                &fixture.plan(&[part])?,
                "en",
                |_| {
                    Ok(Answer {
                        text: format!(
                            "@@note {part}/src/lib.rs\nProsa.\n@@claim Old {part}.\n\
                             @@quote {part}/src/lib.rs 1-1\n|fn {part}() {{}}\n@@end\n"
                        ),
                        writer: "fake".to_owned(),
                        job: "j0001".to_owned(),
                    })
                },
                || false,
                |_| {},
            )?;
        }
        let path = fixture.room().join(EXPLAIN_LOG_FILE);
        let logged = RunLog::open(&path)?;
        assert_eq!(logged.entries().len(), 2);

        fs::write(
            fixture.workspace.join("one/src/lib.rs"),
            "fn one() { /* v2 */ }\n",
        )?;
        let done = fixture
            .vault
            .refresh_wiki_after_landing(
                &["one/src/lib.rs".to_owned()],
                "en",
                |_| {
                    Ok(Answer {
                        text: "@@claim New one.\n@@quote one/src/lib.rs 1-1\n\
                               |fn one() { /* v2 */ }\n"
                            .to_owned(),
                        writer: "fake".to_owned(),
                        job: "j0002".to_owned(),
                    })
                },
                |_| {},
            )
            .context("expected a refresh")?;
        assert_eq!((done.made, done.claims, done.failed), (1, 1, None));
        let refreshed = claim_records(&fixture)?;

        // The resume files the logged claims before it looks at `stop`.
        let planned = fixture.plan(&["one"])?;
        let resumed = fixture
            .vault
            .run_explain(&planned, "en", fake, || true, |_| {})?;
        assert_eq!(resumed.claims, 0);
        assert_eq!(claim_records(&fixture)?, refreshed);
        let after = RunLog::open(&path)?;
        assert_eq!(after.entries()[0].ranges, logged.entries()[0].ranges);
        assert_eq!(after.entries()[1], logged.entries()[1]);
        Ok(())
    }

    #[test]
    fn a_manual_refresh_drops_only_the_superseded_claim_from_the_log() -> Result<()> {
        let fixture = Fixture::new()?;
        fs::write(
            fixture.room().join("room.toml"),
            "[vault]\nwiki_auto_update = true\n",
        )?;
        // The part stays unfinished: only lib.rs gets a note, so the log keeps its claim.
        let planned = fixture.plan(&["one"])?;
        fixture.vault.run_explain(
            &planned,
            "en",
            |_| {
                Ok(Answer {
                    text: "@@note one/src/lib.rs\nProsa.\n@@claim Old one.\n\
                           @@quote one/src/lib.rs 1-1\n|fn one() {}\n@@end\n"
                        .to_owned(),
                    writer: "fake".to_owned(),
                    job: "j0001".to_owned(),
                })
            },
            || false,
            |_| {},
        )?;

        // A claim on the same file that a killed run logged and never filed.
        let path = fixture.room().join(EXPLAIN_LOG_FILE);
        let mut log = RunLog::open(&path)?;
        let mut notes = log.entries()[0].reply.clone().context("no reply")?;
        let mut unfiled = notes[0].claims[0].clone();
        unfiled.text = "Never filed.".to_owned();
        notes[0].claims.push(unfiled);
        log.finish(0, notes)?;
        let logged = RunLog::open(&path)?;

        fs::write(
            fixture.workspace.join("one/src/lib.rs"),
            "fn one() { /* v2 */ }\n",
        )?;

        // A rejected update leaves the log as it was.
        let rejected = fixture
            .vault
            .refresh_stale_claims(
                "en",
                |_| {
                    Ok(Answer {
                        text: "I cannot.".to_owned(),
                        writer: "fake".to_owned(),
                        job: "j0002".to_owned(),
                    })
                },
                || false,
                |_| {},
            )?
            .context("expected a refresh")?;
        assert_eq!(rejected.claims, 0);
        assert_eq!(RunLog::open(&path)?.entries(), logged.entries());

        let done = fixture
            .vault
            .refresh_stale_claims(
                "en",
                |_| {
                    Ok(Answer {
                        text: "@@claim New one.\n@@quote one/src/lib.rs 1-1\n\
                               |fn one() { /* v2 */ }\n"
                            .to_owned(),
                        writer: "fake".to_owned(),
                        job: "j0003".to_owned(),
                    })
                },
                || false,
                |_| {},
            )?
            .context("expected a refresh")?;
        assert_eq!((done.claims, done.failed), (1, None));

        // The resume files the claim that never was, and not the superseded one.
        let resumed = fixture
            .vault
            .run_explain(&planned, "en", fake, || true, |_| {})?;
        assert_eq!(resumed.claims, 1);
        let texts: BTreeSet<String> = claim_records(&fixture)?
            .into_iter()
            .map(|(text, _)| text)
            .collect();
        assert_eq!(
            texts,
            BTreeSet::from(["Never filed.".to_owned(), "New one.".to_owned()])
        );
        Ok(())
    }

    /// Answers every file a prompt shows with a note and no claims.
    fn explain_answer(prompt: &str) -> Result<Answer> {
        let mut text = String::new();
        for line in prompt.lines() {
            if let Some(rest) = line.strip_prefix("### ")
                && let Some(file) = rest.split(',').next()
            {
                text.push_str(&format!("@@note {file}\nProsa.\n@@end\n"));
            }
        }
        Ok(Answer {
            text,
            writer: "fake".to_owned(),
            job: "j0001".to_owned(),
        })
    }

    #[test]
    fn a_mixed_refresh_rewrites_the_touched_claim_and_regenerates_only_the_rest() -> Result<()> {
        let fixture = Fixture::new()?;
        fs::write(
            fixture.room().join("room.toml"),
            "[vault]\nwiki_auto_update = true\n",
        )?;
        fixture.vault.run_explain(
            &fixture.plan(&["one"])?,
            "en",
            explain_answer,
            || false,
            |_| {},
        )?;
        let actor = NoteActor::Agent {
            writer: "fake",
            job: "j0001",
        };
        fixture.vault.file_claim(
            actor,
            "One opens.",
            vec![fixture.vault.quote("one/src/lib.rs", 1, 1)?],
        )?;
        fixture.vault.file_claim(
            actor,
            "Two is stable.",
            vec![fixture.vault.quote("two/src/lib.rs", 1, 1)?],
        )?;
        let claims_before = claim_records(&fixture)?;
        let lib_page = fixture.vault.root.join("wiki/files/one/src/lib.rs.md");
        let lib_page_before = fs::read(&lib_page)?;
        let records_before = fs::read(fixture.room().join(parts::RECORDS_FILE))?;

        // Both files of `one` change; only the claim on lib.rs goes stale.
        fs::write(
            fixture.workspace.join("one/src/lib.rs"),
            "fn one() { /* v2 */ }\n",
        )?;
        fs::write(
            fixture.workspace.join("one/Cargo.toml"),
            "[package]\n# v2\n",
        )?;
        let stale = fixture.vault.stale_claims()?;
        assert_eq!(stale.claims.len(), 1);
        assert_eq!(stale.claims[0].0.text, "One opens.");

        let prompts = std::cell::RefCell::new(Vec::new());
        let done = fixture
            .vault
            .refresh_wiki_after_landing(
                &["one/src/lib.rs".to_owned(), "one/Cargo.toml".to_owned()],
                "en",
                |prompt| {
                    prompts.borrow_mut().push(prompt.to_owned());
                    if prompt.contains("Rewrite one claim") {
                        return Ok(Answer {
                            text: "@@claim One changed.\n@@quote one/src/lib.rs 1-1\n|fn one() { \
                                   /* v2 */ }\n"
                                .to_owned(),
                            writer: "fake".to_owned(),
                            job: "j0002".to_owned(),
                        });
                    }
                    let mut text = String::new();
                    for line in prompt.lines() {
                        if let Some(rest) = line.strip_prefix("### ")
                            && let Some(file) = rest.split(',').next()
                        {
                            text.push_str(&format!("@@note {file}\nProsa v2.\n@@end\n"));
                        }
                    }
                    Ok(Answer {
                        text,
                        writer: "fake".to_owned(),
                        job: "j0002".to_owned(),
                    })
                },
                |_| {},
            )
            .context("expected a refresh")?;

        // One claim call, then the part call for the file no claim touched — without the file
        // the claim refresh owns.
        let prompts = prompts.into_inner();
        assert_eq!(prompts.len(), 2, "{prompts:#?}");
        assert!(prompts[0].contains("Rewrite one claim"));
        assert!(prompts[1].contains("### one/Cargo.toml,"));
        assert!(!prompts[1].contains("one/src/lib.rs"), "{}", prompts[1]);
        assert_eq!(
            (done.made, done.left, done.claims, done.pages, done.failed),
            (2, 0, 1, 1, None)
        );

        // Unchanged records: the untouched claim, the handled file's page and the parts record.
        let claims_after = claim_records(&fixture)?;
        assert_eq!(claims_after.len(), 2);
        for (text, record) in &claims_before {
            if text == "Two is stable." {
                let kept = claims_after
                    .iter()
                    .find(|(other, _)| other == text)
                    .context("kept claim")?;
                assert_eq!(kept.1, *record);
            }
        }
        assert!(claims_after.iter().any(|(text, _)| text == "One changed."));
        assert_eq!(fs::read(&lib_page)?, lib_page_before);
        let cargo_page =
            fs::read_to_string(fixture.vault.root.join("wiki/files/one/Cargo.toml.md"))?;
        assert!(cargo_page.contains("v2"), "{cargo_page}");
        assert_eq!(
            fs::read(fixture.room().join(parts::RECORDS_FILE))?,
            records_before
        );
        // The changed files make the part out of date; the untouched part keeps its record.
        let states = fixture.states()?;
        assert!(matches!(states[0], State::OutOfDate { .. }), "{states:?}");
        assert_eq!(states[1], State::NeverDone);
        Ok(())
    }

    #[test]
    fn a_claim_deferred_by_the_budget_still_owns_its_file() -> Result<()> {
        let fixture = Fixture::new()?;
        // One file big enough that only some of the claims quoting it fit the refresh budget.
        let mut big = String::from("fn big() {\n    let marker = 1;\n    marker + 1\n}\n");
        while big.len() < 45_000 {
            big.push_str("    // padding to grow the file past the refresh budget\n");
        }
        fs::write(fixture.workspace.join("one/src/big.rs"), &big)?;
        for args in [
            &["add", "-A"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "-m",
                "big",
            ][..],
        ] {
            let out = project_git(&fixture.workspace).args(args).output()?;
            ensure!(out.status.success(), "git {args:?} failed");
        }
        fs::write(
            fixture.room().join("room.toml"),
            "[vault]\nwiki_auto_update = true\n",
        )?;
        fixture.vault.run_explain(
            &fixture.plan(&["one"])?,
            "en",
            explain_answer,
            || false,
            |_| {},
        )?;
        let actor = NoteActor::Agent {
            writer: "fake",
            job: "j0001",
        };
        for n in 1..=4 {
            fixture.vault.file_claim(
                actor,
                &format!("Big claim number {n}."),
                vec![fixture.vault.quote("one/src/big.rs", 1, 3)?],
            )?;
        }
        let claims_before = claim_records(&fixture)?;
        let pages_before: Vec<(String, Vec<u8>)> = [
            "wiki/files/one/src/big.rs.md",
            "wiki/All files.md",
            "wiki/Home.md",
        ]
        .iter()
        .map(|page| {
            let path = fixture.vault.root.join(page);
            Ok(((*page).to_owned(), fs::read(&path)?))
        })
        .collect::<Result<_>>()?;

        // The quoted lines change: every claim on the file goes stale at once.
        let changed = big.replacen("    marker + 1\n", "    marker + 2\n", 1);
        fs::write(fixture.workspace.join("one/src/big.rs"), changed)?;
        let stale = fixture.vault.stale_claims()?;
        assert_eq!(stale.claims.len(), 4);

        let prompts = std::cell::RefCell::new(Vec::new());
        let done = fixture
            .vault
            .refresh_wiki_after_landing(
                &["one/src/big.rs".to_owned()],
                "en",
                |prompt| {
                    prompts.borrow_mut().push(prompt.to_owned());
                    Ok(Answer {
                        text: concat!(
                            "@@claim Big adds two now.\n",
                            "@@quote one/src/big.rs 1-3\n",
                            "|fn big() {\n",
                            "|    let marker = 1;\n",
                            "|    marker + 2\n",
                        )
                        .to_owned(),
                        writer: "fake".to_owned(),
                        job: "j0002".to_owned(),
                    })
                },
                |_| {},
            )
            .context("expected a refresh")?;

        // Only claim calls ran: the deferred claim still owns the file, so no part call — and
        // no page write — repeats it.
        let prompts = prompts.into_inner();
        assert!(!prompts.is_empty());
        assert!(
            prompts
                .iter()
                .all(|prompt| prompt.contains("Rewrite one claim")),
            "{prompts:#?}"
        );
        assert_eq!(done.made, prompts.len());
        assert!(done.made < 4, "the budget deferred nothing: {done:?}");
        assert_eq!((done.claims, done.pages, done.failed), (done.made, 0, None));
        assert_eq!(done.left, 4 - done.made);
        for page in &pages_before {
            assert_eq!(
                fs::read(fixture.vault.root.join(&page.0))?,
                page.1,
                "{} was written again",
                page.0
            );
        }

        // The deferred claim is still stale with its record as it was; the rest are current.
        let stale = fixture.vault.stale_claims()?;
        assert_eq!(stale.claims.len(), 1);
        let deferred = &stale.claims[0].0.text;
        let claims_after = claim_records(&fixture)?;
        let before_record = &claims_before
            .iter()
            .find(|(text, _)| text == deferred)
            .context("deferred claim before")?
            .1;
        let after_record = &claims_after
            .iter()
            .find(|(text, _)| text == deferred)
            .context("deferred claim after")?
            .1;
        assert_eq!(before_record, after_record);
        assert!(
            claims_after
                .iter()
                .any(|(text, _)| text == "Big adds two now.")
        );
        Ok(())
    }
}

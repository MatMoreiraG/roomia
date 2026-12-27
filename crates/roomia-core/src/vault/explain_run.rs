//! An explain run: the planned calls of the chosen parts, made one after another. Each reply is
//! read and logged, its claims filed, and at the end the pages are written. The run log lets a
//! stopped or failed run go on later without asking again about what was answered. The caller
//! makes the model calls.

use std::{
    collections::BTreeSet,
    fs::{OpenOptions, TryLockError},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use roomia_platform::fs::FileLock as _;

use super::{
    CODE_WRITER, NoteActor, Vault,
    claims::Evidence,
    explain::{self, Call, Estimate, Plan},
    explain_log::{EXPLAIN_LOG_FILE, RunLog},
    explain_reply::{self, Rejected},
    inventory, output, parts, project_git, ranges, text,
    write::single_line,
};
use crate::state::UnlockOnDrop;

/// In the room. Locked while a run goes, so two never pay for the same calls.
const LOCK_FILE: &str = "wiki-run.lock";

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
    LeftOut { file: &'a str, reason: String },
    /// Call `number` of `total`, 1-based, is about to be sent.
    Calling {
        number: usize,
        total: usize,
        files: usize,
    },
    Answered {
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
        mut progress: impl FnMut(Progress<'_>),
    ) -> Result<Explained> {
        self.ensure_explainable()?;
        let _lock = lock_run(&planned.room)?;
        let mut log = RunLog::open(&planned.room.join(EXPLAIN_LOG_FILE))?;
        // A killed run may have logged an answer and not filed its claims.
        let mut out = Explained {
            claims: self.file_logged_claims(&log)?,
            ..Explained::default()
        };
        let calls = log.remaining(&planned.chosen);
        let total = calls.len();
        out.left = total;
        progress(Progress::Calls(total));
        for (number, call) in (1..).zip(&calls) {
            if stop() || !self.wiki() {
                out.stopped = true;
                break;
            }
            let prompt = explain_reply::writer_prompt(self, &planned.project, call, language)?;
            for skipped in &prompt.skipped {
                progress(Progress::LeftOut {
                    file: &skipped.file,
                    reason: skipped.reason.to_string(),
                });
            }
            let entry = log.start(&prompt, Utc::now(), self.project_head().as_deref())?;
            let Some(source) = prompt.text.as_deref() else {
                log.finish(entry, Vec::new())?;
                out.left -= 1;
                continue;
            };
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
            let answer = match ask(source) {
                Ok(answer) => answer,
                Err(error) => {
                    out.failed = Some(format!("{error:#}"));
                    break;
                }
            };
            let reply = explain_reply::read_reply(self, &prompt, &answer.text);
            progress(Progress::Answered {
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
                out.failed = Some(format!("the reply of {writer} had no readable note"));
                break;
            }
            out.left -= 1;
        }
        let noted = log
            .entries()
            .iter()
            .any(|entry| entry.reply.iter().flatten().next().is_some());
        if noted && self.wiki() {
            let records = planned.room.join(parts::RECORDS_FILE);
            let written = self.write_pages(&planned.project, &log, &records, language)?;
            log.forget(&written.settled)?;
            out.pages = written.pages.len();
            out.kept = written.kept;
        }
        Ok(out)
    }

    fn project_head(&self) -> Option<String> {
        output(project_git(&self.workspace).args(["rev-parse", "--verify", "-q", "HEAD"]))
            .map(|out| text(&out))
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

/// A claim's words and quoted lines, wherever in the file those are now.
type ClaimKey = (String, Vec<(String, String)>);

fn claim_key(text: &str, evidence: &[Evidence]) -> ClaimKey {
    let quoted = evidence
        .iter()
        .map(|evidence| (evidence.file.clone(), evidence.excerpt.clone()))
        .collect();
    (single_line(text), quoted)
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

#[cfg(test)]
mod tests {
    use std::{cell::Cell, fs};

    use tempfile::TempDir;

    use super::*;
    use crate::vault::parts::State;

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

        let failed = fixture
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
}

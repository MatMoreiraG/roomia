//! The Jobs tab's reads and commands. Like `read`, each is a plain blocking function the views
//! run on background threads. List and panel reads go through core's read-only job history: no
//! lock and no writes; only the panel's changed files run Git (`jobs::findings`). Cancelling runs
//! the `roomia` binary and never edits job files. Showing a diff and the review commands call core as the user: the app is the user's own
//! screen, and core records the receipt and the decision.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, SystemTime},
};

use chrono::Utc;
use roomia_core::{
    adapter::{self, capture},
    jobs::{self, BulkReview, Conversation, Jobs, NextStep, ReviewState, Reviewer, Status},
    meeting::{
        Actor,
        edits::{self, EditReview},
    },
    registry::RoomPaths,
    room::Room,
    thread::{DeliveryState, Thread, ThreadId, TurnId},
    vault::garden,
    view,
};
use serde::{Deserialize, de::IgnoredAny};

use super::{
    chair_reply,
    chat::{ChatSession, ChatTurn, SessionReadError},
    jobs::{
        BulkOutcome, Cost, DiffDoc, JobDetail, JobRow, Report, Stage, is_gardener, nothing_to_save,
        overdue_after,
    },
    memory_read::{review_done, run_cli},
    merge::Diff,
};

mod chat_tail;
pub use chat_tail::{ChatTail, ReadOutcome, parse_page, retain_items, turn_of};
pub(super) use chat_tail::{MAX_ITEMS, MAX_TEXT_BYTES, merge_items, text_bytes, trim_items};

fn open(path: &Path) -> Result<Room, String> {
    super::read::open_room(path, &RoomPaths::read())
}

/// Blocking read of one exact session: every job of the session (oldest first, later jobs
/// included) with its prompt provenance, every saved durable thread named by those jobs,
/// and explicit partial-read errors. Missing rooms, missing or unreadable selected jobs,
/// and corrupt thread files fail explicitly.
#[cfg(test)]
pub fn session_thread(path: &Path, job_id: &str) -> Result<ChatSession, String> {
    let room = open(path)?;
    session_thread_in(&room, job_id)
}

/// Like `session_thread`, for an already opened [`Room`].
pub fn session_thread_in(room: &Room, job_id: &str) -> Result<ChatSession, String> {
    read_session_thread(room, job_id, |entry| entry.prompt_provenance(room))
}

fn read_session_thread(
    room: &Room,
    job_id: &str,
    mut provenance: impl FnMut(
        &view::HistoryEntry,
    ) -> anyhow::Result<Option<roomia_core::chat::PromptProvenance>>,
) -> Result<ChatSession, String> {
    let session = view::session_thread(room, job_id).map_err(|error| format!("{error:#}"))?;
    let mut errors = Vec::new();
    let mut turns = Vec::with_capacity(session.jobs.len());
    for entry in session.jobs {
        let provenance = match provenance(&entry) {
            Ok(parts) => parts,
            Err(error) => {
                errors.push(SessionReadError::Provenance {
                    job_id: entry.job_id.clone(),
                    error: format!("{error:#}"),
                });
                None
            }
        };
        turns.push(ChatTurn { entry, provenance });
    }
    for thread in &session.threads {
        let unreadable = thread.unreadable();
        if unreadable > 0 {
            errors.push(SessionReadError::UnreadableTurns {
                thread_id: thread.id.to_string(),
                count: unreadable,
            });
        }
    }
    Ok(ChatSession {
        turns,
        threads: session.threads,
        errors,
    })
}

/// What a job's record says about replying to it, beyond what `view::job_view` shows.
#[derive(Deserialize)]
struct ReplyRecord {
    chair: Option<usize>,
    session: Option<String>,
    conversation: Option<Conversation>,
    #[serde(default)]
    stopping: bool,
    dismissed: Option<IgnoredAny>,
    chair_freed: Option<IgnoredAny>,
    merge: Option<IgnoredAny>,
    changes: Option<IgnoredAny>,
    work: Option<IgnoredAny>,
    #[serde(default)]
    reviews: Vec<IgnoredAny>,
    plan: Option<serde_json::Value>,
}

/// [`reply_target_in`] for the room at `path`.
#[cfg(test)]
pub fn reply_target(path: &Path, job_id: &str) -> Result<chair_reply::Target, String> {
    reply_target_in(&open(path)?, job_id)
}

/// Blocking, read-only: where a reply to job `job_id` goes and what it can do. The session
/// preflight needs core's call configuration, so `resume_check` is left `None`. A record or
/// thread that cannot be read in full is an error, never an empty queue.
pub fn reply_target_in(room: &Room, job_id: &str) -> Result<chair_reply::Target, String> {
    let error = |error: anyhow::Error| format!("{error:#}");
    // The view projects the status: a job whose process is gone is no longer running.
    let job = view::job_view(room, job_id, Utc::now()).map_err(error)?;
    let file = view::job_file(room, &job.id, "json").map_err(error)?;
    let record: ReplyRecord = fs::read(&file)
        .map_err(anyhow::Error::from)
        .and_then(|bytes| Ok(serde_json::from_slice(&bytes)?))
        .map_err(|cause| error(cause.context(format!("reading {}", file.display()))))?;
    let session_root = view::session_history(room, &job.id)
        .map_err(error)?
        .into_iter()
        .next()
        .map_or_else(|| job.id.clone(), |entry| entry.job_id);
    let thread = ThreadId::new(job.id.as_str())
        .and_then(|id| Thread::load(room.path(), &id))
        .map_err(error)?;
    if let Some(thread) = &thread
        && thread.unreadable() > 0
    {
        return Err(format!(
            "thread {} has unreadable turns: {}",
            thread.id,
            thread.unreadable()
        ));
    }
    let turns = thread.as_ref().map_or(&[][..], |thread| &thread.turns);
    let running = record
        .plan
        .as_ref()
        .and_then(|plan| plan["conversation_turn"]["turn"].as_u64())
        .map(TurnId);
    let read_only = record.merge.is_none()
        && record.changes.is_none()
        && record.work.is_none()
        && record.reviews.is_empty()
        && job.access.as_ref().is_none_or(|access| {
            access.edit.is_empty() && access.moved.is_empty() && access.shared.is_empty()
        });
    let facts = chair_reply::Facts {
        status: job.status,
        session: record
            .session
            .is_some_and(|session| !session.trim().is_empty()),
        conversation: record.conversation,
        chair: record.chair.is_some(),
        stopping: record.stopping,
        dismissed: record.dismissed.is_some(),
        chair_freed: record.chair_freed.is_some(),
        read_only,
        // A finished record still names the turn it ran last.
        turn_running: job.status.pending() && running.is_some(),
        queued_turns: turns
            .iter()
            .filter(|turn| turn.state == DeliveryState::Queued && Some(turn.id) != running)
            .count(),
        last_unfinished: turns
            .iter()
            .rev()
            .map(|turn| &turn.state)
            .find(|state| !matches!(state, DeliveryState::Completed | DeliveryState::Cancelled))
            .cloned(),
        resume_check: None,
    };
    Ok(chair_reply::Target {
        job_id: job.id,
        session_root,
        facts,
    })
}

/// Every job of the room, newest first.
pub fn history(path: &Path) -> Result<Vec<JobRow>, String> {
    read_history(path, None).map(|(rows, _)| rows)
}

/// Each refresh takes a snapshot of its room's cache. Only the latest response for the
/// selected room can replace it or publish rows.
#[derive(Default)]
pub struct HistoryReads {
    revision: u64,
    rooms: HashMap<PathBuf, Arc<HistoryCache>>,
}

impl HistoryReads {
    pub fn invalidate(&mut self) {
        self.revision += 1;
    }

    pub fn start(&mut self, path: PathBuf) -> HistoryRead {
        self.invalidate();
        HistoryRead {
            revision: self.revision,
            previous: self.rooms.get(&path).cloned(),
            path,
        }
    }

    pub fn accept(
        &mut self,
        response: HistoryResponse,
        selected: &Path,
    ) -> Option<Result<Vec<JobRow>, String>> {
        if self.revision != response.revision || selected != response.path {
            return None;
        }
        Some(match response.result {
            Ok((rows, cache)) => {
                self.rooms.insert(response.path, Arc::new(cache));
                Ok(rows)
            }
            Err(error) => Err(error),
        })
    }
}

pub struct HistoryRead {
    revision: u64,
    path: PathBuf,
    previous: Option<Arc<HistoryCache>>,
}

impl HistoryRead {
    pub fn run(self) -> HistoryResponse {
        let result = read_history(&self.path, self.previous.as_deref());
        HistoryResponse {
            revision: self.revision,
            path: self.path,
            result,
        }
    }
}

pub struct HistoryResponse {
    revision: u64,
    path: PathBuf,
    result: Result<(Vec<JobRow>, HistoryCache), String>,
}

/// Core caches the parsed history. Keep the extra facts used by the Jobs tab alongside
/// it, so stage, review and gardener tags do not require opening a finished record again.
struct HistoryCache {
    room: PathBuf,
    records: HashMap<String, (RecordRevision, HistoryFacts)>,
}

#[derive(PartialEq, Eq)]
struct RecordRevision {
    modified: SystemTime,
    len: u64,
    #[cfg(unix)]
    inode: u64,
    status: Status,
}

impl RecordRevision {
    fn read(path: &Path, job: &view::JobView) -> Option<Self> {
        if job.status.pending() {
            return None;
        }
        let meta = fs::symlink_metadata(path)
            .ok()
            .filter(|meta| meta.is_file())?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            modified: meta.modified().ok()?,
            len: meta.len(),
            #[cfg(unix)]
            inode: meta.ino(),
            status: job.status,
        })
    }
}

#[derive(Clone, Default)]
struct HistoryFacts {
    stage: Option<Stage>,
    review: Option<ReviewState>,
    gardener: bool,
    reverts: Option<String>,
}

fn read_history(
    path: &Path,
    previous: Option<&HistoryCache>,
) -> Result<(Vec<JobRow>, HistoryCache), String> {
    let room = open(path)?;
    history_rows(&room, previous, |path| fs::read(path).ok())
}

fn history_rows(
    room: &Room,
    previous: Option<&HistoryCache>,
    mut read_record: impl FnMut(&Path) -> Option<Vec<u8>>,
) -> Result<(Vec<JobRow>, HistoryCache), String> {
    let jobs = view::job_history(room, Utc::now()).map_err(|error| format!("{error:#}"))?;
    let previous = previous.filter(|cache| cache.room == room.path());
    let mut cache = HistoryCache {
        room: room.path().to_owned(),
        records: HashMap::with_capacity(jobs.len()),
    };
    let mut reverted = HashSet::new();
    let mut rows: Vec<JobRow> = jobs
        .iter()
        .map(|job| {
            let facts = view::job_file(room, &job.id, "json")
                .ok()
                .and_then(|path| {
                    // Take the stamp before reading so a concurrent replacement is checked again.
                    let revision = RecordRevision::read(&path, job);
                    let facts = match previous.and_then(|cache| cache.records.get(&job.id)) {
                        Some((seen, facts)) if Some(seen) == revision.as_ref() => facts.clone(),
                        _ => {
                            let record = read_record(&path)?;
                            HistoryFacts {
                                stage: Stage::of(job.status, &record),
                                review: jobs::review_state(&record, job.status),
                                gardener: is_gardener(&record),
                                reverts: jobs::standing_revert(&record, job.status),
                            }
                        }
                    };
                    if let Some(revision) = revision {
                        cache
                            .records
                            .insert(job.id.clone(), (revision, facts.clone()));
                    }
                    Some(facts)
                })
                .unwrap_or_default();
            reverted.extend(facts.reverts);
            JobRow {
                stage: facts.stage,
                review: facts.review,
                gardener: facts.gardener,
                ..JobRow::from_view(job)
            }
        })
        .collect();
    for row in &mut rows {
        if let Some(review) = &mut row.review
            && reverted.contains(&row.id)
        {
            review.revertible = false;
        }
    }
    Ok((rows, cache))
}

/// Applies `[merge] unanswered_review` to the room at `path` as the app sees time pass. A landing
/// runs in a `job-run` process of `binary`, never of the app itself, so without one it waits.
pub fn answer_unanswered(binary: Result<PathBuf, String>, path: &Path) {
    let Some(binary) = binary.ok().and_then(|path| std::path::absolute(path).ok()) else {
        return;
    };
    if let Ok(room) = Room::open(path) {
        // A job that could not be answered keeps waiting, and the list shows it.
        let _ = Jobs::new(&room).answer_unanswered(&room, Utc::now(), Some(&binary));
    }
}

/// Keep core's receipt with the complete lines shown in the meeting. DiffDoc::line
/// shortens long lines, which would hide part of what the person is signing off on.
pub struct GuestDiff {
    pub shown: EditReview,
    pub lines: Vec<String>,
    pub longest: usize,
}

pub enum GuestCommand {
    Recover,
    Open,
    Answer {
        diff: Arc<GuestDiff>,
        approve: bool,
        binary: Result<PathBuf, String>,
    },
}

/// Blocking. Only Open can issue a receipt. Recovery only reconciles an existing verdict.
pub fn guest_edit(
    path: &Path,
    meeting: &str,
    request: &str,
    command: GuestCommand,
) -> anyhow::Result<Option<GuestDiff>> {
    let room = Room::open(path)?;
    match command {
        GuestCommand::Recover => {
            edits::recover(&room, meeting, request)?;
        }
        GuestCommand::Open => {
            let shown = edits::review(&room, meeting, request)?;
            let lines: Vec<_> = shown.diff().lines().map(str::to_owned).collect();
            let longest = lines
                .iter()
                .enumerate()
                .max_by_key(|(_, line)| line.chars().count())
                .map(|(index, _)| index)
                .ok_or_else(|| {
                    anyhow::anyhow!(roomia_i18n::t(
                        "meeting.edit_empty",
                        "The guest diff is empty."
                    ))
                })?;
            return Ok(Some(GuestDiff {
                shown,
                lines,
                longest,
            }));
        }
        GuestCommand::Answer {
            diff,
            approve,
            binary,
        } => {
            let program = if approve {
                Some(std::path::absolute(binary.map_err(anyhow::Error::msg)?)?)
            } else {
                None
            };
            edits::answer(
                &room,
                meeting,
                Actor::Person,
                &diff.shown,
                approve,
                program.as_deref(),
            )?;
        }
    }
    Ok(None)
}

/// The diff of job `id`, waiting for review or landed, split into lines. Core records its
/// receipt, so this is only for "Open diff".
pub fn diff(path: &Path, id: &str) -> Result<DiffDoc, String> {
    let room = Room::open(path).map_err(|error| format!("{error:#}"))?;
    let jobs = Jobs::new(&room);
    let selector = format!("id {id}");
    let mut shown = jobs
        .show_diff(&room, &selector)
        .map_err(|error| format!("{error:#}"))?;
    let waiting = shown["waiting"] == true;
    let mut take = |key: &str| match shown[key].take() {
        serde_json::Value::String(text) => text,
        _ => String::new(),
    };
    let (commit, receipt, text) = (take("commit"), take("receipt"), take("diff"));
    // The changes an approval can leave out of a waiting job, or a revert can take back from a
    // landed one. A diff they cannot be read for is still shown, and is then decided whole.
    if waiting {
        let units = jobs
            .review_units(&room, &selector, &commit)
            .unwrap_or_default();
        Ok(DiffDoc::new(commit, receipt, text).with_units(units))
    } else {
        let units = jobs.landed_units(&room, &selector).unwrap_or_default();
        Ok(DiffDoc::new(commit, receipt, text).with_landed_units(units))
    }
}

/// What the user does to a job from the Jobs tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewCommand {
    Mark {
        receipt: String,
    },
    /// `dropped` names the changes of the diff to leave out.
    Approve {
        receipt: String,
        reason: String,
        dropped: Vec<usize>,
    },
    SendBack {
        note: String,
    },
    Reject {
        reason: String,
    },
    AskLeader {
        reason: String,
    },
    Next {
        step: NextStep,
    },
    /// `only` names the changes of the landed job to revert; none reverts the whole job.
    Revert {
        only: Vec<usize>,
    },
}

/// Runs `command` on job `id` as the user. An approval or send-back returns once core has handed
/// it to a `roomia job-run` process of the `binary`.
pub fn review(
    binary: Result<PathBuf, String>,
    path: &Path,
    id: &str,
    command: ReviewCommand,
) -> Result<(), String> {
    let room = Room::open(path).map_err(|error| format!("{error:#}"))?;
    let jobs = Jobs::new(&room);
    let selector = format!("id {id}");
    let program = || -> Result<PathBuf, String> {
        let binary = binary.map_err(|error| format!("No roomia binary\n{error}"))?;
        std::path::absolute(binary).map_err(|error| error.to_string())
    };
    let done = match command {
        ReviewCommand::Mark { receipt } => {
            jobs.mark_reviewed(&room, &selector, Reviewer::User, &receipt)
        }
        ReviewCommand::Approve {
            receipt,
            reason,
            dropped,
        } => jobs.hand_off_approval_by(
            &room,
            Reviewer::User,
            &selector,
            &receipt,
            &reason,
            &dropped,
            Some(&program()?),
        ),
        ReviewCommand::SendBack { note } => {
            adapter::hand_off_send_back_by(&room, &selector, &note, &program()?)
        }
        ReviewCommand::Reject { reason } => {
            jobs.reject_review_by(&room, Reviewer::User, &selector, &reason)
        }
        ReviewCommand::AskLeader { reason } => jobs.ask_leader_review(&room, &selector, &reason),
        ReviewCommand::Next { step } => jobs.choose_next_step(&room, &selector, step),
        ReviewCommand::Revert { only } => jobs.hand_off_revert_of(
            &room,
            &selector,
            Reviewer::User,
            (!only.is_empty()).then_some(only.as_slice()),
            Some(&program()?),
        ),
    };
    done.map(drop).map_err(|error| format!("{error:#}"))
}

/// The agents "Review all with AI" offers, and what it would read with `agent` (`None`: the
/// automatic choice). No agent is called.
pub fn bulk_plan(path: &Path, agent: Option<&str>) -> Result<(Vec<String>, BulkReview), String> {
    let error = |error: anyhow::Error| format!("{error:#}");
    let room = Room::open(path).map_err(error)?;
    let agents = garden::review_agents(&room)
        .map_err(error)?
        .into_iter()
        .filter(|agent| agent.quota_left)
        .map(|agent| agent.agent)
        .collect();
    let plan = Jobs::new(&room)
        .bulk_review_plan(&room, agent.unwrap_or_default())
        .map_err(error)?;
    Ok((agents, plan))
}

/// `roomia --room ROOM merge ai-review [--agent A] --apply ID...`: only the jobs that were
/// counted on screen.
fn bulk_command(binary: &Path, room: &Path, agent: Option<&str>, ids: &[String]) -> Command {
    let mut command = Command::new(binary);
    command
        .arg("--room")
        .arg(room)
        .args(["merge", "ai-review", "--apply"]);
    if let Some(agent) = agent {
        command.args(["--agent", agent]);
    }
    command.args(ids).stdin(std::process::Stdio::null());
    command
}

/// How many jobs were reviewed and failed, with why the first one failed. Blocking for the
/// whole run: call it off the UI thread.
pub fn bulk_review(
    binary: Result<PathBuf, String>,
    path: &Path,
    agent: Option<&str>,
    ids: &[String],
) -> Result<BulkOutcome, String> {
    let binary = binary.map_err(|error| format!("No roomia binary\n{error}"))?;
    let binary = std::path::absolute(binary).map_err(|error| error.to_string())?;
    let stdout = run_cli(
        bulk_command(&binary, path, agent, ids),
        "roomia merge ai-review",
    )?;
    bulk_outcome(&stdout).ok_or_else(|| "roomia merge ai-review reported no result".into())
}

fn bulk_outcome(stdout: &str) -> Option<BulkOutcome> {
    let (reviewed, failed) = review_done(stdout)?;
    Some(BulkOutcome {
        reviewed,
        failed,
        why: (failed > 0)
            .then(|| stdout.lines().next().map(str::to_owned))
            .flatten(),
    })
}

/// Sends the leader every job unreviewed for `after_minutes` or longer. Returns how many.
pub fn ask_leader_overdue(path: &Path, after_minutes: u64) -> Result<usize, String> {
    let room = Room::open(path).map_err(|error| format!("{error:#}"))?;
    Jobs::new(&room)
        .ask_leader_overdue(&room, overdue_after(after_minutes), Utc::now())
        .map(|sent| sent.len())
        .map_err(|error| format!("{error:#}"))
}

/// One job's record, its final reply when there is one, and its raw log's path. At most
/// `reply_bytes` of the reply are read (`jobs.reply_preview_kib`); a longer one says where the rest
/// is.
pub fn detail(path: &Path, id: &str, reply_bytes: u64) -> Result<JobDetail, String> {
    let room = open(path)?;
    let mut job = view::job_view(&room, id, Utc::now()).map_err(|error| format!("{error:#}"))?;
    let file = |extension| view::job_file(&room, id, extension).map_err(|error| error.to_string());
    let (reply, reply_cut) = match read_capped(&file("md")?, reply_bytes) {
        Some((text, cut)) => (Some(text), cut),
        None => (None, false),
    };
    let log = Some(file("log")?).filter(|log| log.is_file());
    // The record `job_view` already parsed carries the prompt provenance; the app does not
    // read the record a second time for it.
    let prompt_parts = job.prompt_parts.take();
    Ok(JobDetail {
        report: report(&room, id),
        job,
        reply,
        reply_cut,
        log,
        prompt_parts,
        nothing_to_save: std::fs::read(file("json")?).is_ok_and(|record| nothing_to_save(&record)),
    })
}

/// The changed files, review verdict and tokens of job `id`; a part that cannot be read is left
/// out, and the rest of the panel still shows.
fn report(room: &Room, id: &str) -> Report {
    let cost = room.cost_history().ok().and_then(|history| {
        Cost::total(
            history
                .iter()
                .filter(|call| call.job.as_deref() == Some(id))
                .map(|call| (call.input_tokens, call.cached_tokens, call.output_tokens)),
        )
    });
    match jobs::findings(room, id, Utc::now()) {
        Ok(found) => Report {
            changes: found.changes.map(|changes| match changes {
                Ok(files) => Diff::Ready(files),
                Err(error) => Diff::Failed(error),
            }),
            verdict: found.verdict,
            cost,
        },
        Err(_) => Report {
            cost,
            ..Report::default()
        },
    }
}

/// Up to `limit` bytes of a text file and whether there was more; `None` when it cannot be read.
fn read_capped(path: &Path, limit: u64) -> Option<(String, bool)> {
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    let cut = bytes.len() as u64 > limit;
    bytes.truncate(limit as usize);
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if cut && text.ends_with('\u{fffd}') {
        // The limit split a character.
        text.pop();
    }
    Some((text, cut))
}

/// The two job commands the app runs: `roomia job cancel` and `roomia job dismiss`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobCommand {
    /// Stop a running, waiting or queued job.
    Cancel,
    /// Free the chair a finished job still shows in. The result stays unread for the leader.
    Dismiss,
}

impl JobCommand {
    fn verb(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::Dismiss => "dismiss",
        }
    }
}

fn job_command(binary: &Path, room: &Path, command: JobCommand, id: &str) -> Command {
    let mut child = Command::new(binary);
    child
        .arg("--room")
        .arg(room)
        .args(["job", command.verb(), id]);
    child
}

/// `roomia --room ROOM job cancel ID`. Blocks until the child exits or `timeout`
/// (`jobs.cancel_timeout_s`) runs out.
pub fn cancel(
    binary: Result<PathBuf, String>,
    room: &Path,
    id: &str,
    timeout: Duration,
) -> Result<(), String> {
    run(binary, room, JobCommand::Cancel, id, timeout)
}

/// `roomia --room ROOM job cancel|dismiss ID`. Blocks until the child exits or `timeout` runs
/// out.
pub fn run(
    binary: Result<PathBuf, String>,
    room: &Path,
    command: JobCommand,
    id: &str,
    timeout: Duration,
) -> Result<(), String> {
    let binary = binary.map_err(|error| format!("No roomia binary\n{error}"))?;
    let binary = std::path::absolute(binary).map_err(|error| error.to_string())?;
    let output = capture(job_command(&binary, room, command, id), timeout)
        .map_err(|error| format!("{error:#}"))?;
    output
        .ensure_success("roomia")
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, fs};

    use super::*;
    use crate::state::jobs::PromptPart;

    #[test]
    fn cancel_passes_room_and_id_as_separate_arguments() {
        let binary = Path::new("/opt/roomia app/roomia");
        for (job, word, room) in [
            (JobCommand::Cancel, "cancel", "/work/room $(foo)"),
            (JobCommand::Dismiss, "dismiss", "/work/room; rm -rf x"),
        ] {
            let command = job_command(binary, Path::new(room), job, "ab12c");
            assert_eq!(command.get_program(), binary.as_os_str());
            assert_eq!(
                command.get_args().collect::<Vec<_>>(),
                ["--room", room, "job", word, "ab12c"].map(OsStr::new),
            );
        }
    }

    #[test]
    fn a_bulk_review_names_the_counted_jobs_and_reads_its_result() {
        let ids = ["a1".to_owned(), "b2".to_owned()];
        let command = bulk_command(
            Path::new("/bin/roomia"),
            Path::new("/r"),
            Some("claude"),
            &ids,
        );
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "--room",
                "/r",
                "merge",
                "ai-review",
                "--apply",
                "--agent",
                "claude",
                "a1",
                "b2"
            ]
            .map(OsStr::new),
        );
        assert_eq!(
            bulk_outcome("b2: no quota\nReview done: 1 reviewed, 1 failed\n"),
            Some(BulkOutcome {
                reviewed: 1,
                failed: 1,
                why: Some("b2: no quota".into()),
            })
        );
        assert_eq!(bulk_outcome("nothing"), None);
    }

    fn history_room(root: &Path) -> PathBuf {
        // The room is read by its real path (`/private/var` on macOS).
        let project = roomia_platform::fs::canonicalize(root)
            .unwrap()
            .join("project");
        let room = project.join(".roomia");
        fs::create_dir_all(room.join("jobs")).unwrap();
        fs::write(room.join("sessions.json"), "{}").unwrap();
        fs::write(
            room.join("room.toml"),
            format!("workspace = {project:?}\n[room]\nchairs = 1\n"),
        )
        .unwrap();
        room
    }

    #[test]
    fn history_refresh_reads_only_changed_and_pending_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = history_room(dir.path());
        let room = open(&path).unwrap();
        let write = |id: &str, status: &str, merge: &str| {
            fs::write(
                path.join("jobs").join(format!("{id}.json")),
                format!(
                    r#"{{"id":"{id}","status":"{status}","agent":"codex","task":"Task {id}",
                       "started":"2026-12-01T10:00:00Z","pid":0,"merge":{merge}}}"#
                ),
            )
            .unwrap();
        };
        write("a", "done", "null");
        write("b", "done", "null");
        write("live", "review", "null");

        let refresh = |previous| {
            let mut reads = Vec::new();
            let (rows, cache) = history_rows(&room, previous, |path| {
                reads.push(path.file_stem().unwrap().to_str().unwrap().to_owned());
                fs::read(path).ok()
            })
            .unwrap();
            (rows, cache, reads)
        };
        let (initial, cache, reads) = refresh(None);
        assert_eq!(reads, ["a", "b", "live"]);
        let (idle, cache, reads) = refresh(Some(&cache));
        assert_eq!(reads, ["live"]);
        assert_eq!(idle, initial);

        fs::remove_file(path.join("jobs/a.json")).unwrap();
        write(
            "b",
            "done",
            r#"{"state":"accepted","from":"base","to":"landed","head":"job-head"}"#,
        );
        write("live", "done", "null");
        let (changed, cache, reads) = refresh(Some(&cache));
        assert_eq!(reads, ["b", "live"]);
        assert_eq!(changed[0].stage, Some(Stage::Landed));
        assert!(changed[0].review.as_ref().unwrap().revertible);
        assert_eq!(changed[1].status, Status::Done);
        assert!(!cache.records.contains_key("a"));
        assert!(refresh(Some(&cache)).2.is_empty());

        let revert = path.join("jobs/revert.json");
        fs::write(
            &revert,
            r#"{"id":"revert","status":"done","agent":"codex","task":"Revert b",
                "started":"2026-12-01T10:00:00Z","pid":0,"reverts":"b"}"#,
        )
        .unwrap();
        let (reverted, cache, reads) = refresh(Some(&cache));
        assert_eq!(reads, ["revert"]);
        assert!(!reverted[0].review.as_ref().unwrap().revertible);

        fs::remove_file(revert).unwrap();
        let (restored, _, reads) = refresh(Some(&cache));
        assert!(reads.is_empty());
        assert!(restored[0].review.as_ref().unwrap().revertible);
    }

    #[test]
    fn newer_history_reads_win_and_room_caches_are_reused_on_return() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let a = history_room(a.path());
        let b = history_room(b.path());
        let mut reads = HistoryReads::default();
        let old = reads.start(a.clone()).run();
        let new = reads.start(a.clone()).run();
        assert!(reads.accept(new, &a).unwrap().unwrap().is_empty());
        let first_cache = Arc::clone(&reads.rooms[&a]);
        assert!(reads.accept(old, &a).is_none());
        assert!(Arc::ptr_eq(&reads.rooms[&a], &first_cache));

        let wrong_room = reads.start(b.clone()).run();
        assert!(reads.accept(wrong_room, &a).is_none());
        assert!(!reads.rooms.contains_key(&b));
        let pending = reads.start(a.clone()).run();
        reads.invalidate();
        assert!(reads.accept(pending, &a).is_none());

        let other = reads.start(b.clone());
        assert!(other.previous.is_none());
        assert!(reads.accept(other.run(), &b).is_some());
        let back = reads.start(a);
        assert!(Arc::ptr_eq(back.previous.as_ref().unwrap(), &first_cache));
    }

    #[test]
    fn reads_history_and_a_detail_with_its_reply_and_log() {
        let dir = tempfile::tempdir().unwrap();
        let room = history_room(dir.path());
        let jobs = room.join("jobs");
        for (id, started) in [
            ("old", "2026-12-01T10:00:00Z"),
            ("new", "2026-12-02T10:00:00Z"),
        ] {
            fs::write(
                jobs.join(format!("{id}.json")),
                format!(
                    r#"{{"id":"{id}","status":"done","agent":"codex","model":null,
                       "effort":null,"task":"Title {id}\nbody","started":"{started}",
                       "finished":"{started}","pid":0,"session":null,"error":null}}"#
                ),
            )
            .unwrap();
        }
        assert_eq!(history(&room).unwrap()[0].stage, None);
        let new_record = jobs.join("new.json");
        let merged = fs::read_to_string(&new_record).unwrap().replacen(
            '{',
            r#"{"merge":{"state":"accepted"},"prompt_parts":[
                {"name":"task","author":"caller","start":0,"end":10},
                {"name":"brief_goal","author":"caller","start":10,"end":30},
                {"name":"vault_draft","author":"vault","start":30,"end":55},
                {"name":"odd","author":"roomia","start":9,"end":4},
                {"name":"capabilities","author":"roomia","start":55,"end":90}],"#,
            1,
        );
        fs::write(new_record, merged).unwrap();
        assert_eq!(history(&room).unwrap()[0].stage, Some(Stage::Landed));
        fs::write(jobs.join("old.md"), "Reply text").unwrap();
        fs::write(jobs.join("old.log"), "{}").unwrap();

        let opened = open(&room).unwrap();
        let old_session = session_thread_in(&opened, "old").unwrap();
        assert!(old_session.turns[0].provenance.is_none());
        assert!(old_session.threads.is_empty());
        assert!(old_session.errors.is_empty());
        let new_session = session_thread_in(&opened, "new").unwrap();
        assert!(!new_session.is_partial());
        let parts = new_session.turns[0].provenance.as_ref().unwrap();
        assert_eq!(parts.caller.len(), 2);
        assert_eq!(parts.additions.len(), 3);
        assert_eq!(parts.additions[1].name, "unknown");

        let rows = history(&room).unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row.title.as_str())
                .collect::<Vec<_>>(),
            ["Title new", "Title old"]
        );
        let old = detail(&room, "old", 256 * 1024).unwrap();
        assert_eq!(old.job.full_task, "Title old\nbody");
        assert_eq!(old.reply.as_deref(), Some("Reply text"));
        assert!(!old.reply_cut);
        assert_eq!(old.log, Some(jobs.join("old.log")));
        let new = detail(&room, "new", 256 * 1024).unwrap();
        assert_eq!((new.reply, new.log), (None, None));
        // The saved prompt provenance: byte lengths and a backwards range read as zero.
        // (Core writes only well-formed entries; a malformed one fails the record read
        // itself, so the detail read fails with it.)
        assert_eq!(
            new.prompt_parts,
            Some(vec![
                PromptPart {
                    name: "task".into(),
                    author: "caller".into(),
                    bytes: 10,
                },
                PromptPart {
                    name: "brief_goal".into(),
                    author: "caller".into(),
                    bytes: 20,
                },
                PromptPart {
                    name: "vault_draft".into(),
                    author: "vault".into(),
                    bytes: 25,
                },
                PromptPart {
                    name: "odd".into(),
                    author: "roomia".into(),
                    bytes: 0,
                },
                PromptPart {
                    name: "capabilities".into(),
                    author: "roomia".into(),
                    bytes: 35,
                },
            ])
        );
        // A job recorded before Memory 3.6 has no provenance.
        assert_eq!(old.prompt_parts, None);
        assert!(detail(&room, "../old", 256 * 1024).is_err());
        assert!(history(&dir.path().join("gone")).is_err());
    }

    #[test]
    fn prompt_parts_cover_missing_empty_and_malformed_records() {
        let dir = tempfile::tempdir().unwrap();
        let project = roomia_platform::fs::canonicalize(dir.path())
            .unwrap()
            .join("project");
        let room = project.join(".roomia");
        let jobs = room.join("jobs");
        fs::create_dir_all(&jobs).unwrap();
        fs::write(room.join("sessions.json"), "{}").unwrap();
        fs::write(
            room.join("room.toml"),
            format!("workspace = {project:?}\n[room]\nchairs = 1\n"),
        )
        .unwrap();
        let record = |prompt_parts: &str| {
            format!(
                r#"{{"id":"job","status":"done","agent":"codex","model":null,
                   "effort":null,"task":"task","started":"2026-12-01T10:00:00Z",
                   "finished":"2026-12-01T10:00:00Z","pid":0,"session":null,"error":null{prompt_parts}}}"#
            )
        };
        // Missing: a record from before Memory 3.6 has no provenance, and neither does
        // one that stores an explicit null.
        for missing in ["", r#","prompt_parts":null"#] {
            fs::write(jobs.join("job.json"), record(missing)).unwrap();
            assert_eq!(
                detail(&room, "job", 256 * 1024).unwrap().prompt_parts,
                None,
                "{missing}"
            );
        }
        // Empty: the field is there but lists no parts.
        fs::write(jobs.join("job.json"), record(r#","prompt_parts":[]"#)).unwrap();
        assert_eq!(
            detail(&room, "job", 256 * 1024).unwrap().prompt_parts,
            Some(Vec::new())
        );
        // Malformed: a part without its fields, or a field that is not a list, makes the
        // record unreadable, so the detail read fails instead of showing partial data.
        for bad in [
            r#","prompt_parts":[{"name":"task"}]"#,
            r#","prompt_parts":{"name":"task"}"#,
            r#","prompt_parts":[{"name":"task","author":"caller","start":"x","end":4}]"#,
        ] {
            fs::write(jobs.join("job.json"), record(bad)).unwrap();
            assert!(detail(&room, "job", 256 * 1024).is_err(), "{bad}");
        }
    }

    #[test]
    fn session_thread_keeps_later_jobs_durable_turns_and_provenance_for_exact_session() {
        use roomia_core::thread::{Author, DeliveryState, NewTurn, OperationId, Thread, ThreadId};

        let dir = tempfile::tempdir().unwrap();
        let room = history_room(dir.path());
        let jobs = room.join("jobs");
        let write_job = |id: &str,
                         account: &str,
                         session: Option<&str>,
                         minute: u8,
                         parts: &str| {
            let session = match session {
                Some(s) => format!("{s:?}"),
                None => "null".into(),
            };
            fs::write(
                jobs.join(format!("{id}.json")),
                format!(
                    r#"{{"id":"{id}","status":"done","agent":"codex","account":"{account}",
                       "task":"Task {id}","started":"2026-12-01T10:{minute:02}:00Z",
                       "finished":"2026-12-01T10:{minute:02}:30Z","pid":0,"session":{session}{parts}}}"#
                ),
            )
            .unwrap();
        };
        write_job(
            "j0001",
            "work",
            Some("s1"),
            1,
            r#","prompt_parts":[{"name":"task","author":"caller","start":0,"end":10},{"name":"worktree","author":"roomia","start":10,"end":30}]"#,
        );
        write_job("j0002", "other", Some("s1"), 2, "");
        write_job(
            "j0003",
            "work",
            Some("s1"),
            3,
            r#","prompt_parts":[{"name":"task","author":"caller","start":0,"end":12},{"name":"vault_draft","author":"vault","start":12,"end":40}]"#,
        );
        write_job("j0004", "work", None, 4, "");

        let append = |id: &str, op: &str, author: Author, text: &str, state: DeliveryState| {
            Thread::append(
                &room,
                &ThreadId::new(id).unwrap(),
                NewTurn {
                    operation: OperationId::new(op).unwrap(),
                    author,
                    text: text.into(),
                    state,
                    strict: false,
                    job: Some(id.into()),
                },
                Utc::now(),
            )
            .unwrap();
        };
        append(
            "j0001",
            "op-1",
            Author::Person,
            "first reply",
            DeliveryState::Completed,
        );
        append(
            "j0001",
            "op-2",
            Author::Agent,
            "agent answer",
            DeliveryState::Completed,
        );
        append(
            "j0002",
            "op-other",
            Author::Person,
            "wrong account",
            DeliveryState::Queued,
        );
        append(
            "j0003",
            "op-3",
            Author::Leader,
            "later turn",
            DeliveryState::Queued,
        );
        append(
            "j0004",
            "op-4",
            Author::Roomia,
            "solo turn",
            DeliveryState::Completed,
        );

        // Selecting the earlier job includes the later job of the same exact session, both
        // provenance records and only their durable threads.
        for selector in ["j0001", "j0003"] {
            let found = session_thread(&room, selector).unwrap();
            assert!(!found.is_partial());
            assert!(found.errors.is_empty());
            let job_ids: Vec<&str> = found
                .turns
                .iter()
                .map(|t| t.entry.job_id.as_str())
                .collect();
            assert_eq!(job_ids, ["j0001", "j0003"]);
            assert_eq!(
                found.turns[0].provenance.as_ref().unwrap().additions[0].name,
                "worktree"
            );
            assert_eq!(
                found.turns[1].provenance.as_ref().unwrap().additions[0].name,
                "vault_draft"
            );
            let thread_ids: Vec<&str> = found.threads.iter().map(|t| t.id.as_str()).collect();
            assert_eq!(thread_ids, ["j0001", "j0003"]);
            let texts: Vec<(&str, &Author, &str)> = found
                .durable_turns()
                .map(|(thread, turn)| (thread.id.as_str(), &turn.author, turn.text.as_str()))
                .collect();
            assert_eq!(
                texts,
                [
                    ("j0001", &Author::Person, "first reply"),
                    ("j0001", &Author::Agent, "agent answer"),
                    ("j0003", &Author::Leader, "later turn"),
                ]
            );
        }

        // A job with no session reads only itself and its own thread.
        let solo = session_thread(&room, "j0004").unwrap();
        assert!(!solo.is_partial());
        assert_eq!(solo.turns.len(), 1);
        assert_eq!(solo.turns[0].entry.job_id, "j0004");
        assert!(solo.turns[0].provenance.is_none());
        assert_eq!(solo.threads.len(), 1);
        assert_eq!(solo.threads[0].turns[0].text, "solo turn");
    }

    #[test]
    fn session_thread_reports_partial_reads_and_corrupt_files_explicitly() {
        use roomia_core::thread::{Author, DeliveryState, NewTurn, OperationId, Thread, ThreadId};

        let dir = tempfile::tempdir().unwrap();
        let room = history_room(dir.path());
        let jobs = room.join("jobs");
        for (id, minute, parts) in [
            ("j0001", 1u8, ""),
            (
                "j0002",
                2u8,
                r#","prompt_parts":[{"name":"task","author":"caller","start":0,"end":8},{"name":"worktree","author":"roomia","start":8,"end":20}]"#,
            ),
        ] {
            fs::write(
                jobs.join(format!("{id}.json")),
                format!(
                    r#"{{"id":"{id}","status":"done","agent":"codex","account":"work",
                       "task":"Task {id}","started":"2026-12-01T10:{minute:02}:00Z",
                       "finished":"2026-12-01T10:{minute:02}:30Z","pid":0,"session":"s1"{parts}}}"#
                ),
            )
            .unwrap();
        }
        Thread::append(
            &room,
            &ThreadId::new("j0001").unwrap(),
            NewTurn {
                operation: OperationId::new("op-1").unwrap(),
                author: Author::Person,
                text: "good turn".into(),
                state: DeliveryState::Completed,
                strict: false,
                job: Some("j0001".into()),
            },
            Utc::now(),
        )
        .unwrap();

        // Inject an unreadable turn into j0001's saved thread alongside the valid one.
        let thread_path = room.join("threads/j0001/thread.json");
        let mut saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&thread_path).unwrap()).unwrap();
        saved["turns"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"broken": true}));
        fs::write(&thread_path, serde_json::to_vec_pretty(&saved).unwrap()).unwrap();

        // Partial read: readable turns and later jobs stay intact, and unreadable turns are
        // reported as an explicit error.
        let partial = session_thread(&room, "j0001").unwrap();
        assert!(partial.is_partial());
        assert_eq!(partial.turns.len(), 2);
        assert_eq!(partial.threads.len(), 1);
        assert_eq!(partial.threads[0].turns.len(), 1);
        assert_eq!(partial.threads[0].turns[0].text, "good turn");
        assert_eq!(
            partial.errors,
            vec![SessionReadError::UnreadableTurns {
                thread_id: "j0001".into(),
                count: 1,
            }]
        );

        // Provenance failure for one job is reported explicitly without dropping the rest.
        let opened = open(&room).unwrap();
        let with_prov_err = read_session_thread(&opened, "j0001", |entry| {
            if entry.job_id == "j0001" {
                anyhow::bail!("corrupt prompt_parts");
            }
            entry.prompt_provenance(&opened)
        })
        .unwrap();
        assert!(with_prov_err.is_partial());
        assert!(with_prov_err.turns[0].provenance.is_none());
        assert!(with_prov_err.turns[1].provenance.is_some());
        assert_eq!(
            with_prov_err.errors,
            vec![
                SessionReadError::Provenance {
                    job_id: "j0001".into(),
                    error: "corrupt prompt_parts".into(),
                },
                SessionReadError::UnreadableTurns {
                    thread_id: "j0001".into(),
                    count: 1,
                },
            ]
        );

        // Corrupt thread JSON fails the session read explicitly instead of defaulting to empty.
        let broken_thread = room.join("threads/j0002");
        fs::create_dir_all(&broken_thread).unwrap();
        fs::write(broken_thread.join("thread.json"), "{not json").unwrap();
        assert!(session_thread(&room, "j0001").is_err());

        // Missing job and missing room fail explicitly.
        assert!(session_thread(&room, "missing").is_err());
        assert!(session_thread(&dir.path().join("gone"), "j0001").is_err());
    }

    #[test]
    fn reply_targets_share_a_draft_only_within_the_exact_session() {
        use super::super::{chair_reply::reply, chat_drafts::ChatDrafts};
        use roomia_core::thread::{Author, DeliveryState, NewTurn, OperationId, Thread, ThreadId};

        let dir = tempfile::tempdir().unwrap();
        let room = history_room(dir.path());
        let jobs = room.join("jobs");
        let write = |id: &str, minute: u8, account: &str, extra: &str| {
            fs::write(
                jobs.join(format!("{id}.json")),
                format!(
                    r#"{{"id":"{id}","status":"done","agent":"codex","account":"{account}",
                       "task":"Task","started":"2026-12-01T10:{minute:02}:00Z",
                       "finished":"2026-12-01T10:{minute:02}:30Z","pid":0,"session":"s1"{extra}}}"#
                ),
            )
            .unwrap();
        };
        write("j0001", 1, "work", "");
        write("j0002", 2, "other", "");
        write(
            "j0003",
            3,
            "work",
            r#","chair":1,"conversation":{"round_trips":2,"limit":4,"on_limit":"cancel"},
               "plan":{"conversation_turn":{"turn":1}}"#,
        );
        for (op, state) in [
            ("op-1", DeliveryState::Failed),
            ("op-2", DeliveryState::Queued),
        ] {
            Thread::append(
                &room,
                &ThreadId::new("j0003").unwrap(),
                NewTurn {
                    operation: OperationId::new(op).unwrap(),
                    author: Author::Person,
                    text: op.into(),
                    state,
                    strict: false,
                    job: Some("j0003".into()),
                },
                Utc::now(),
            )
            .unwrap();
        }

        let first = reply_target(&room, "j0001").unwrap();
        let other = reply_target(&room, "j0002").unwrap();
        let later = reply_target(&room, "j0003").unwrap();
        assert_eq!(later.job_id, "j0003");
        assert_eq!(later.session_root, "j0001");
        assert_eq!(other.session_root, "j0002");
        let mut drafts = ChatDrafts::new();
        let key = first.draft_key(&mut drafts, &room);
        assert_eq!(later.draft_key(&mut drafts, &room), key);
        assert_ne!(other.draft_key(&mut drafts, &room), key);

        assert!(later.facts.chair && later.facts.read_only && later.facts.session);
        assert!(!later.facts.turn_running);
        assert_eq!(later.facts.queued_turns, 1);
        assert_eq!(later.facts.last_unfinished, Some(DeliveryState::Queued));
        let shown = reply(&later.facts);
        assert!(shown.composer);
        assert!(shown.queued_label.is_some());
        // A job without a conversation needs the preflight before it offers a reply.
        assert!(!reply(&first.facts).composer);

        write("j0001", 1, "work", r#","access":{"edit":["a"]}"#);
        assert!(!reply_target(&room, "j0001").unwrap().facts.read_only);
        assert!(reply_target(&room, "missing").is_err());
        fs::write(room.join("threads/j0003/thread.json"), "{not json").unwrap();
        assert!(reply_target(&room, "j0003").is_err());
    }

    #[test]
    fn long_replies_are_cut_on_a_character_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reply.md");
        fs::write(&path, "abé").unwrap();
        assert_eq!(read_capped(&path, 3), Some(("ab".into(), true)));
        assert_eq!(read_capped(&path, 4), Some(("abé".into(), false)));
        assert_eq!(read_capped(&dir.path().join("none"), 4), None);
    }
}

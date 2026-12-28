//! The per-workspace merge queue (issue 72, job J4).
//!
//! A writing job that ran in its own worktree ends with a sealed job head. [`process`] appends it
//! to a FIFO under `$STATE/roomia/workspaces/<workspace key>.queue/`, waits until it is the head
//! entry, tests the candidate merge commit in the integration checkout, and fast-forwards the room
//! branch only when the tests passed and the branch has not moved since the candidate was built.
//! With `[merge] batch` on, up to four jobs, the head entry and those behind it that can join it,
//! are tested once and landed as one merge commit ([`run_batch`], #350). A batch that fails is
//! reduced until the job that broke it is tested by itself.
//!
//! Queue layout:
//! - `seq`: the last sequence number handed out, changed only under `queue.lock`.
//! - `queue.lock`: held briefly to append or remove an entry.
//! - `turn.lock`: held by the one process that works on the head entry (its own, or a dead
//!   holder's during recovery). It records the turn holder's PID. Waiting processes poll it,
//!   so the wait can be cancelled. The Git command that moves the branch holds it too, so it stays
//!   locked until Git exits when the holder is killed meanwhile.
//! - `<seq>-<room key>-<id>.json`: one [`Entry`] per job, ordered by the zero-padded sequence.
//!   Its state is rewritten atomically before each step, so a later process can tell how far a
//!   dead holder got.
//! - `batch.json`: the one batch of entries the turn holder lands together, while there is one
//!   (see [`batch`]).

use roomia_platform::fs::FileLock as _;
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{self, Command},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(all(test, unix))]
use serde_json::json;

use crate::{
    adapter, admission,
    call_policy::{LandWhenDirty, MergePolicy, OnConflict, ReviewMode, RoomPolicy},
    check::{self, CheckRun, GateOutcome, GateState, Next},
    culprit::{self, Culprit},
    jobs::{self, Jobs, ParentState},
    landed_outside::{self, OutsideLanding},
    platform, registry,
    room::{Room, atomic_write},
    room_identity::RoomId,
    room_locator,
    state::{self, UnlockOnDrop},
    test_runner::{self, CoveredCmd, RunOpts, TestCmd, TestOutcome, TestState},
    trust,
    workspace::{self, Candidate, DroppedParent, LandError, MergeSource, Parent, Worktree},
};

/// The excerpt sent to the leader never exceeds this many characters, whatever
/// `[merge] excerpt_lines` says.
pub const EXCERPT_CHARS: usize = 2000;
/// Why a documentation-only change lands untested (#350).
const DOCUMENTATION_ONLY: &str = "tests skipped: the job changes only documentation (Markdown \
     and docs/ pages) that no Rust source includes at compile time; landed without tests";
/// Lines of output kept per test command for the merge log.
pub(crate) const LOG_TAIL_LINES: usize = 5000;
/// How often a waiting process looks at the queue again.
const POLL: Duration = Duration::from_millis(50);
/// How often a job that waits for a job it started from looks at the room branch again (#350).
const PARENT_POLL: Duration = Duration::from_secs(1);
/// How long a gate held for low memory sleeps before it looks again (issue 245).
const MEM_HOLD_SLEEP: Duration = Duration::from_secs(5);
/// The longest a gate is held for low memory in total; after that it starts anyway.
const MEM_HOLD_MAX: Duration = Duration::from_secs(10 * 60);
/// A dead holder's entry is run again this many times before it is blocked.
const MAX_RECOVERIES: u32 = 1;

/// Whether a gate about to start waits in the queue (issue 245): free memory is known and under
/// `floor`, another gate holds a slot and the wait so far is under `max_wait`. The only running
/// gate is never held, and an unknown amount of memory never holds.
fn hold_gate(
    free: Option<u64>,
    floor: u64,
    held_slots: usize,
    waited: Duration,
    max_wait: Duration,
) -> bool {
    free.is_some_and(|free| free < floor) && held_slots > 0 && waited < max_wait
}

/// The blocked reason of a gate that was killed by SIGKILL or timed out while free memory was
/// under the floor, in plain words; `None` for any other failure (issue 245).
fn out_of_memory_reason(run: &TestOutcome, id: &str) -> Option<String> {
    run.out_of_memory().then(|| {
        format!(
            "out of memory while the gate ran; retry with roomia merge retry {id}; nothing landed"
        )
    })
}

/// A sealed job worktree waiting to be merged: the worktree and the head `seal` returned.
pub struct PendingMerge {
    pub(crate) worktree: Worktree,
    pub(crate) head: String,
}

impl PendingMerge {
    pub(crate) fn new(worktree: Worktree, head: String) -> Self {
        Self { worktree, head }
    }

    /// Reattaches to the worktree of job `id` and seals it again (crash recovery, and later
    /// `roomia merge retry`). Sealing a sealed worktree only repeats the tamper checks.
    pub(crate) fn load(room: &Room, id: &str) -> Result<Self> {
        let mut worktree = Worktree::load(room, id)?;
        worktree.resume_replay()?;
        let paths = Jobs::new(room).declared_paths(id);
        let head = worktree.seal(id, &paths)?;
        Ok(Self::new(worktree, head))
    }
}

/// How a queued merge ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeState {
    WaitingForReview,
    /// Tests passed (or nothing had to move) and the room branch holds the job's work.
    Accepted,
    /// Landed without running tests, with the reason recorded in the outcome.
    AcceptedUnverified,
    /// The job head does not merge cleanly with the room branch; the leader decides.
    Conflict,
    /// A test command failed or timed out; nothing landed.
    TestsFailed,
    /// Landing is not possible right now (dirty paths in the room checkout, branch switched,
    /// a Git operation in progress, the branch kept moving). Nothing landed.
    Parked,
    /// The job was cancelled before landing; nothing landed.
    Cancelled,
    /// Kept for merge records written before automatic conflict resolution.
    NotImplemented,
    /// Anything else that stopped the merge (Git failure, rewritten room branch, lost worktree).
    #[default]
    Blocked,
    /// The room branch got the job's work by another route (a manual merge, a cherry-pick, a
    /// chair commit) while the job was queued, parked or blocked (issue 123); the outcome's
    /// `outside` says where, when and by whom.
    LandedOutside,
}

impl MergeState {
    /// The room branch holds the job's work.
    pub fn landed(self) -> bool {
        matches!(
            self,
            Self::Accepted | Self::AcceptedUnverified | Self::LandedOutside
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::WaitingForReview => "waiting_for_review",
            Self::Accepted => "accepted",
            Self::AcceptedUnverified => "accepted_unverified",
            Self::Conflict => "conflict",
            Self::TestsFailed => "tests_failed",
            Self::Parked => "parked",
            Self::Cancelled => "cancelled",
            Self::NotImplemented => "not_implemented",
            Self::Blocked => "blocked",
            Self::LandedOutside => "landed_outside",
        }
    }
}

/// One test command as it ran on the candidate.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestSummary {
    pub folder: PathBuf,
    pub command: String,
    /// passed, passed_on_retry, failed or timed_out.
    pub state: String,
    pub exit: Option<i32>,
    pub retried: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<String>,
}

/// What the queue did with one job. `jobs.rs` stores it as an opaque JSON value
/// (`Jobs::record_merge`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MergeOutcome {
    pub state: MergeState,
    /// One line for the leader: why the merge ended this way.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The sealed job head.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<MergeSource>,
    /// The candidate commit the tests ran on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tested: Option<String>,
    /// Kept for merge records written while a check gate in the job checkout could stand in for
    /// the queue's tests; the queue now always runs them.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub gate_passed: bool,
    /// The test run as `[check]` reads it, for the fix rounds; `None` when `[check]` is off, no
    /// command ran, or a command was killed.
    #[serde(skip)]
    pub(crate) check: Option<CheckRun>,
    /// For a job whose tests failed after a batch failure had pointed to it (#350): that batch,
    /// for the prompt of the fix round. `reason` says it too.
    #[serde(skip)]
    pub(crate) batch_note: Option<String>,
    /// The room branch before and after landing (equal when nothing had to move).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// The other jobs the same merge commit landed (#350); `from..to` holds their work too.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub batch: Vec<String>,
    /// Paths that stopped the merge.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<String>,
    pub tests: Vec<TestSummary>,
    /// Configured folder commands that did not run because the root command runs them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<CoveredCmd>,
    /// Test totals over every command whose runner's output roomia reads (`test_output`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counts: Option<String>,
    /// Tests that passed or failed. Zero when none ran; absent when a command ran whose output
    /// roomia cannot count, or when there was nothing new to test.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests_run: Option<u64>,
    /// A failing command passed on its retry (possible flaky or order-dependent test).
    pub passed_on_retry: bool,
    /// The test commands ran under the platform sandbox.
    pub sandboxed: bool,
    /// How often the candidate was rebuilt and retested because the room branch moved.
    pub retests: usize,
    /// The failing output, at most `excerpt_lines` lines and [`EXCERPT_CHARS`] characters.
    pub excerpt: String,
    pub excerpt_truncated: bool,
    /// The full merge log, `jobs/<id>.merge.log`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<PathBuf>,
    /// Manual steps when the worktree was kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<String>,
    /// Landed, but cleanup left something behind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Another queue process finished this merge after the job's own process died.
    pub recovered: bool,
    /// [`MergeState::LandedOutside`]: the commit that carried the work, its time and author.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outside: Option<OutsideLanding>,
}

impl MergeOutcome {
    fn new(state: MergeState, reason: impl Into<String>) -> Self {
        Self {
            state,
            reason: Some(reason.into()),
            ..Self::default()
        }
    }

    /// Ends the reason with the plain fact, so a pass without tests never reads as tested.
    fn say_no_tests_ran(&mut self) {
        if let Some(reason) = &mut self.reason {
            reason.push_str("; no tests ran (0 tests run)");
        }
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(
            |error| serde_json::json!({"state": "blocked", "reason": format!("{error:#}")}),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MergeQueueView {
    pub length: usize,
    pub testing: Option<QueueHead>,
    pub parked: Vec<ParkedMerge>,
    /// This room's jobs whose work reached the branch outside the queue.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub landed_outside: Vec<OutsideMerge>,
    /// Landings the leader acknowledged (`roomia merge ack`) or made through its own commit
    /// path: left out of `landed_outside`, kept for `roomia status --all`.
    #[serde(skip)]
    pub acknowledged_outside: Vec<OutsideMerge>,
    /// Every landing outside the queue of this room's jobs: `landed_outside` and
    /// `acknowledged_outside` together.
    pub landed_outside_count: usize,
    /// Every job record of the room, the denominator of `landed_outside_share`.
    pub job_records: usize,
    /// `landed_outside_count` over `job_records` in percent, rounded to one decimal; `None`
    /// when the room has no job records.
    pub landed_outside_share: Option<f64>,
    /// Every entry of the workspace queue, first in line first, for in-process readers (the
    /// app's Merge queue card). Not part of the JSON output.
    #[serde(skip)]
    pub entries: Vec<QueuedMerge>,
    /// The branch the queue lands on (the workspace checkout's branch, `main`), read from Git's
    /// `HEAD` file without running Git. `None` when detached or unreadable.
    #[serde(skip)]
    pub branch: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct QueueHead {
    pub id: String,
    pub room: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ParkedMerge {
    pub id: String,
    pub reason: Value,
    /// The sealed job head the merge tried to land, when the outcome recorded it.
    #[serde(skip)]
    pub head: Option<String>,
}

/// A job of this room that landed outside the merge queue (issue 123).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OutsideMerge {
    pub id: String,
    /// The sealed job head.
    #[serde(skip)]
    pub head: Option<String>,
    pub outside: OutsideLanding,
    /// The job's record says so; `false` while only a read found it (a read-only view, or a
    /// queue entry the queue has not reached yet).
    pub recorded: bool,
}

/// The merge records a job list gives the queue view.
#[derive(Clone, Debug, Default)]
pub(crate) struct MergeRecords {
    pub parked: Vec<ParkedMerge>,
    pub outside: Vec<OutsideMerge>,
    /// Every job record of the room, read with the merges.
    pub jobs: usize,
}

/// One entry of the workspace merge queue as a reader sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedMerge {
    pub id: String,
    /// The room the job belongs to (canonical, as the merging process opened it).
    pub room: PathBuf,
    pub state: QueuedState,
    /// The sealed job head.
    pub head: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueuedState {
    /// Waiting for its turn.
    Queued,
    /// First in line, its candidate under test.
    Testing,
    /// Tests passed (or were not needed); moving the room branch.
    Landing,
}

/// `git diff --numstat` of a sealed job head against the starting commit of the job's checkout,
/// read-only. Run it off the UI thread: it starts Git.
pub fn job_changes(
    room: &Room,
    id: &str,
    head: &str,
) -> Result<Vec<crate::workspace::ChangedFile>> {
    crate::workspace::sealed_numstat(room, id, head)
}

/// Reports the workspace queue and the parked merges recorded in this room.
pub fn status(room: &Room) -> Result<Value> {
    Ok(serde_json::to_value(snapshot(room)?)?)
}

pub fn snapshot(room: &Room) -> Result<MergeQueueView> {
    snapshot_with_records(room, None)
}

pub(crate) fn snapshot_with_records(
    room: &Room,
    records: Option<MergeRecords>,
) -> Result<MergeQueueView> {
    let records = match records {
        Some(records) => records,
        None => Jobs::new(room).merge_records(Utc::now())?,
    };
    let queue = Queue {
        dir: snapshot_dir(room)?,
    };
    let job_records = records.jobs;
    let mut outside = records.outside;
    let mut length = 0;
    let mut testing = None;
    let mut entries = Vec::new();
    for path in queue.line()? {
        if let Some(entry) = read_entry(&path)? {
            if !valid_id(&entry.id) {
                length += 1;
                continue;
            }
            let Ok(room_path) = entry.room.path(&path) else {
                length += 1;
                continue;
            };
            let alive = entry.holder_alive(&room_path);
            let here = room_path == room.path();
            if here {
                if outside.iter().any(|known| known.id == entry.id) {
                    continue;
                }
                if entry.state == EntryState::Queued
                    && let Some(landing) = landed_outside::detect(
                        room,
                        &entry.id,
                        &entry.head,
                        entry.source.as_ref(),
                        Some(&serde_json::json!({"state": "queued"})),
                    )
                {
                    outside.push(OutsideMerge {
                        id: entry.id,
                        head: Some(entry.head),
                        outside: landing,
                        recorded: false,
                    });
                    continue;
                }
            }
            length += 1;
            // Several entries can be under test together; the first one's process runs the tests.
            if entry.state == EntryState::Testing && alive && testing.is_none() {
                testing = Some(QueueHead {
                    id: entry.id.clone(),
                    room: room_path.clone(),
                });
            }
            entries.push(QueuedMerge {
                id: entry.id,
                room: room_path,
                // A dead holder's entry waits for recovery by the next merge.
                state: match entry.state {
                    EntryState::Testing if alive => QueuedState::Testing,
                    EntryState::Landing if alive => QueuedState::Landing,
                    _ => QueuedState::Queued,
                },
                head: entry.head,
            });
        }
    }
    let (acknowledged_outside, landed_outside): (Vec<_>, Vec<_>) = outside
        .iter()
        .cloned()
        .partition(|known| known.outside.acknowledged.is_some());
    let landed_outside_count = outside.len();
    Ok(MergeQueueView {
        length,
        testing,
        parked: records
            .parked
            .into_iter()
            .filter(|parked| !outside.iter().any(|known| known.id == parked.id))
            .collect(),
        landed_outside,
        acknowledged_outside,
        landed_outside_count,
        job_records,
        landed_outside_share: landed_outside::share_percent(landed_outside_count, job_records),
        entries,
        branch: checkout_branch(&room.workspace()),
    })
}

/// Records externally landed entries whose queue runner has exited, without running tests.
pub(crate) fn reconcile_dead_outside(room: &Room, pending: &[OutsideMerge]) -> Result<()> {
    if !pending.iter().any(|entry| !entry.recorded) {
        return Ok(());
    }
    let queue = Queue {
        dir: snapshot_dir(room)?,
    };
    if !queue.dir.is_dir() {
        return Ok(());
    }
    let Some(_turn) = queue.try_turn()? else {
        return Ok(());
    };
    queue.verify_room(room)?;
    let jobs = Jobs::new(room);
    for path in queue.entries()? {
        let Some(entry) = read_entry(&path)? else {
            continue;
        };
        if !valid_id(&entry.id)
            || entry.state != EntryState::Queued
            || !pending
                .iter()
                .any(|found| !found.recorded && found.id == entry.id)
            || entry.room.path(&path).ok().as_deref() != Some(room.path())
            || entry.holder_alive(room.path())
        {
            continue;
        }
        let previous = previous_outcome(&jobs, &entry.id, entry.state.as_str());
        if let Some(landing) = landed_outside::detect(
            room,
            &entry.id,
            &entry.head,
            entry.source.as_ref(),
            Some(&previous),
        ) {
            let mut outcome = landing.outcome(&entry.head);
            outcome.source = entry.source;
            outcome.recovered = true;
            jobs.record_merge(&entry.id, outcome.to_value())?;
            queue.remove(&path)?;
        }
    }
    Ok(())
}

/// The branch checked out in `workspace`, from `.git/HEAD` (or the `HEAD` of the Git directory
/// a `.git` file points to), without running Git.
fn checkout_branch(workspace: &Path) -> Option<String> {
    let dot_git = workspace.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let text = fs::read_to_string(&dot_git).ok()?;
        let target = Path::new(text.strip_prefix("gitdir:")?.trim());
        workspace.join(target)
    };
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

pub(crate) fn snapshot_dir(room: &Room) -> Result<PathBuf> {
    let directory = state::base_path()?.join("workspaces");
    Ok(Queue::at(room, &directory)?.dir)
}

/// Queues the sealed job, waits for its turn, tests and lands it, and records the outcome on
/// the job (`Jobs::record_merge`). Never fails: every problem is an outcome, and an outcome
/// that did not land keeps the worktree and carries its recovery text.
///
/// `room` must be the job's own room (not the isolated room of the worktree).
pub fn process(room: &Room, jobs: &Jobs, id: &str, pending: PendingMerge) -> MergeOutcome {
    process_with(room, jobs, id, pending, &adapter::resolve_merge_conflict)
}

/// How a job's merge ended once no fix round is left to run.
pub(crate) struct Settled {
    pub outcome: MergeOutcome,
    /// The fix rounds as one turn: the last reply with the usage of every round.
    pub turn: Option<adapter::Turn>,
    /// How `[check]` ended, stored on the job result.
    pub check: Option<GateOutcome>,
}

impl Settled {
    pub(crate) fn new(outcome: MergeOutcome) -> Self {
        Self {
            outcome,
            turn: None,
            check: None,
        }
    }
}

/// The agent side of a fix round.
struct Fixer<'a> {
    /// Why the job's session cannot be resumed, or `None` when it can.
    cannot_resume: &'a dyn Fn(&Room, &str) -> Option<String>,
    /// Resumes the session in the job's checkout with a prompt and seals what it leaves.
    resume: &'a dyn Fn(&Room, &str, &str) -> Result<adapter::Turn>,
}

/// [`process`], and with `[check] enabled` the fix rounds after a failed test run (#350): the
/// job, already out of the queue, takes a chair, its agent's session resumes with the failure
/// digest, and the job joins the back of the queue with the new commit. An error is one of the
/// fix round itself (a timeout, a limit, a violation) and ends the job as in any call.
pub(crate) fn process_and_fix(
    room: &Room,
    jobs: &Jobs,
    id: &str,
    pending: PendingMerge,
) -> Result<Settled> {
    let fixer = Fixer {
        cannot_resume: &adapter::cannot_fix,
        resume: &adapter::fix_failed_merge,
    };
    process_and_fix_with(
        room,
        jobs,
        id,
        pending,
        &adapter::resolve_merge_conflict,
        &fixer,
    )
}

fn process_and_fix_with(
    room: &Room,
    jobs: &Jobs,
    id: &str,
    mut pending: PendingMerge,
    resolve: &ResolveConflict<'_>,
    fixer: &Fixer<'_>,
) -> Result<Settled> {
    let log = MergeLog::new(room, id);
    let mut turn: Option<adapter::Turn> = None;
    loop {
        let mut outcome = process_with(room, jobs, id, pending, resolve);
        let failed = matches!(
            outcome.state,
            MergeState::TestsFailed | MergeState::Conflict
        );
        let settled = |outcome, turn, check| {
            Ok(Settled {
                outcome,
                turn,
                check,
            })
        };
        let run = outcome.check.take();
        // A landed run was counted in the save that recorded the landing (`finish`).
        if outcome.state.landed() {
            return settled(outcome, turn, jobs.passed_check(id));
        }
        let Some(run) = run.filter(|_| failed) else {
            return settled(outcome, turn, None);
        };
        let why = (fixer.cannot_resume)(room, id);
        let next = RoomPolicy::load(room.path())
            .and_then(|policy| jobs.after_queue_test(id, &policy.check, why.as_deref(), run));
        let (prompt, rounds) = match next {
            // The note stays out of the digest: the next failure is compared with that one.
            Ok((Next::Resume(mut prompt), rounds)) => {
                if let Some(note) = outcome.batch_note.take() {
                    prompt = format!("{prompt}\n\n{note}");
                }
                if let Some(dropped) = jobs.dropped_note(id) {
                    prompt.push_str(&format!(
                        "\n\nThe reviewer left part of your change out on purpose. Do not bring \
                         it back; make what was kept work without it. In short: {dropped}."
                    ));
                }
                (prompt, rounds)
            }
            Ok((Next::Ended(check), _)) => {
                if check.state == GateState::Blocked {
                    outcome.reason = Some(blocked_reason(id, outcome.reason.as_deref(), &check));
                    record_again(jobs, id, &outcome, &log);
                }
                let check = Some(check).filter(|check| check.state != GateState::Skipped);
                return settled(outcome, turn, check);
            }
            // What the queue decided stands: the work landed, or the job stays blocked.
            Err(error) => {
                log.line(format!("could not count the test run: {error:#}"));
                return settled(outcome, turn, None);
            }
        };
        log.line(format!(
            "discarded the merge; resuming the agent for fix round {}",
            rounds.resumes
        ));
        if let Err(error) = jobs.begin_fix(id, rounds) {
            if jobs::cancelled_record(room.path(), id) {
                outcome.state = MergeState::Cancelled;
                outcome.reason =
                    Some("cancelled before the agent could fix the tests; nothing landed".into());
            } else {
                outcome.reason = Some(format!(
                    "{}\nThe agent was not resumed: {error:#}",
                    outcome.reason.as_deref().unwrap_or("the tests failed")
                ));
            }
            record_again(jobs, id, &outcome, &log);
            return settled(outcome, turn, None);
        }
        let next = (fixer.resume)(room, id, &prompt)?;
        jobs.add_fix_tokens(id, next.usage)?;
        let unfinished = crate::vault::declared_unfinished(&next.text);
        turn = Some(match turn {
            Some(first) => first.followed_by(next),
            None => next,
        });
        jobs.enter_merge(id)?;
        pending = PendingMerge::load(room, id)?;
        if let Some(left) = unfinished {
            let outcome = park_unfinished(room, jobs, id, &pending, &left);
            return settled(outcome, turn, None);
        }
        jobs.note_fix_head(id, &pending.head)?;
    }
}

/// The blocked job's reason for the leader: why no fix round follows, the digest and what the
/// queue said.
fn blocked_reason(id: &str, reason: Option<&str>, check: &GateOutcome) -> String {
    let mut text = check.blocked_text();
    if let Some(reason) = reason {
        text.push_str(&format!("\nMerge queue: {reason}."));
    }
    text.push_str(&format!(
        "\nThe job checkout is kept: fix it there and run `roomia merge retry {id}` to land it."
    ));
    if check.timed_out {
        text.push_str(
            " A retry without a change is safe too: the check hit its time limit, which is not a \
             code failure.",
        );
    }
    text
}

/// Records an outcome [`finish`] already recorded, after its state or reason changed.
fn record_again(jobs: &Jobs, id: &str, outcome: &MergeOutcome, log: &MergeLog) {
    let reason = outcome.reason.as_deref().unwrap_or_default();
    log.line(format!("outcome: {}: {reason}", outcome.state.as_str()));
    if let Err(error) = jobs.record_merge(id, outcome.to_value()) {
        log.line(format!(
            "could not record the outcome on the job: {error:#}"
        ));
    }
}

/// Merges a job whose own run has ended (an approved review, `roomia merge retry`, a salvage),
/// with its fix rounds, and finishes the job unless it waits for leader review again.
pub fn land(room: &Room, jobs: &Jobs, id: &str, pending: PendingMerge) -> Result<MergeOutcome> {
    match process_and_fix(room, jobs, id, pending) {
        Ok(Settled { outcome, .. }) => {
            if outcome.state != MergeState::WaitingForReview {
                jobs.finish_merge(id, outcome.state.landed(), outcome.reason.clone())?;
            }
            Ok(outcome)
        }
        Err(error) => {
            jobs.finish_failed_fix(id, &error)?;
            Err(error)
        }
    }
}

/// Reverts the landed job `selector` for `by` (#170) and waits for the merge: a new commit that
/// takes back that job's own changes, or those named in `only` by their [`Jobs::landed_units`]
/// ids, through the merge queue like any other job. Later changes that overlap them refuse it at
/// once. See [`Jobs::hand_off_revert_of`] for a caller that must not wait.
pub fn revert_job(
    room: &Room,
    by: jobs::Reviewer,
    selector: &str,
    only: Option<&[usize]>,
) -> Result<Value> {
    let jobs = Jobs::new(room);
    let (id, pending, reverted) = jobs.prepare_revert(room, selector, by, only)?;
    let outcome = land(room, &jobs, &id, pending)?;
    Ok(serde_json::json!({"id": id, "reverts": reverted, "merge": outcome}))
}

pub fn approve_review(room: &Room, selector: &str, receipt: &str, reason: &str) -> Result<Value> {
    approve_review_by(room, jobs::Reviewer::Leader, selector, receipt, reason, &[])
}

/// As [`approve_review`], for the party `by`: `[merge] approver` may allow only the user. `drop`
/// names changes of the diff to leave out, by their [`Jobs::review_units`] ids.
pub fn approve_review_by(
    room: &Room,
    by: jobs::Reviewer,
    selector: &str,
    receipt: &str,
    reason: &str,
    drop: &[usize],
) -> Result<Value> {
    let jobs = Jobs::new(room);
    let (id, pending, diff) = jobs.approve_review_by(room, by, selector, receipt, reason, drop)?;
    let commit = pending.head.clone();
    // Read before the merge: a fix round opens a new review.
    let dropped = jobs.dropped_note(&id);
    let outcome = land(room, &jobs, &id, pending)?;
    let mut result =
        serde_json::json!({"id": id, "approved_commit": commit, "diff": diff, "merge": outcome});
    if let Some(dropped) = dropped {
        result["dropped"] = dropped.into();
    }
    Ok(result)
}

/// Merges a job whose approval [`Jobs::hand_off_approval`] recorded, in the runner it started
/// (#326). The checkout is sealed again: a commit other than the approved one goes back to
/// leader review instead of landing.
pub fn run_handed_off_approval(room: &Room, id: &str) -> Result<()> {
    let jobs = Jobs::new(room);
    // This runner does not hold the job's `.run` lock: the queue reads that lock as the sign
    // that every entry of the job is alive, an earlier runner's dead one included. Its scoped
    // `<id>.handoff-<pid>` lock marks this runner alive instead.
    let _handoff = jobs::hold_handoff_lock(&room.path().join("jobs"), id, process::id())?;
    let pending = match PendingMerge::load(room, id) {
        Ok(pending) => pending,
        Err(error) => {
            let reason = format!("could not open the approved checkout: {error:#}");
            jobs.finish_merge(id, false, Some(reason))?;
            return Err(error);
        }
    };
    land(room, &jobs, id, pending).map(|_| ())
}

/// Whether the review rule applies to a sealed commit of the job at all.
/// [`Jobs::request_merge_review`] then decides about the commit.
fn asks_for_review(room: &Room, jobs: &Jobs, id: &str, worktree: &Worktree) -> Result<bool> {
    if jobs.has_review(id) || !worktree.dropped_parents().is_empty() {
        return Ok(true);
    }
    let merge = RoomPolicy::load(room.path())?.merge;
    Ok(merge.review != ReviewMode::None || merge.auto_review)
}

fn review_outcome(jobs: &Jobs, id: &str, pending: &PendingMerge) -> MergeOutcome {
    let why = jobs
        .review_reason_of(id)
        .map_or_else(String::new, |why| format!(": {why}"));
    let mut outcome = MergeOutcome::new(
        MergeState::WaitingForReview,
        format!("Waiting for leader review{why}. {}", jobs::REVIEW_HINT),
    );
    outcome.head = Some(pending.head.clone());
    outcome
}

/// Parks the job of an agent that declared its work unfinished: nothing is queued or landed,
/// the checkout stays for the leader (`roomia merge retry` lands it after review).
pub fn park_unfinished(
    room: &Room,
    jobs: &Jobs,
    id: &str,
    pending: &PendingMerge,
    left: &str,
) -> MergeOutcome {
    let log = MergeLog::new(room, id);
    let cancel = Cancel {
        room: room.path(),
        id,
        own: true,
    };
    let reason = format!(
        "unfinished: {left}; the agent said the work is not finished, so nothing landed. \
         Review it, then `roomia merge retry` to land it"
    );
    let outcome = MergeOutcome::new(MergeState::Parked, reason);
    finish(jobs, &log, pending, &cancel, Ok(outcome), false)
}

type ResolveConflict<'a> = dyn Fn(&Room, &str, &MergePolicy, &str) -> Result<()> + 'a;

fn process_with(
    room: &Room,
    jobs: &Jobs,
    id: &str,
    mut pending: PendingMerge,
    resolve: &ResolveConflict<'_>,
) -> MergeOutcome {
    let log = MergeLog::new(room, id);
    let cancel = Cancel {
        room: room.path(),
        id,
        own: true,
    };
    match queue_and_run(room, jobs, id, &mut pending, &log, &cancel, resolve) {
        Ok(outcome) => outcome,
        // The recovery of this job's dead process can land the work and remove the checkout
        // before a retry is queued. The landing stands; the missing checkout is no failure.
        Err(error) => jobs
            .finished_landing(id)
            .unwrap_or_else(|| finish(jobs, &log, &pending, &cancel, Err(error), false)),
    }
}

fn queue_and_run(
    room: &Room,
    jobs: &Jobs,
    id: &str,
    pending: &mut PendingMerge,
    log: &MergeLog,
    cancel: &Cancel<'_>,
    resolve: &ResolveConflict<'_>,
) -> Result<MergeOutcome> {
    ensure!(valid_id(id), "invalid job id {id:?}");
    let queue = loop {
        if asks_for_review(room, jobs, id, &pending.worktree)?
            && jobs.request_merge_review(id, pending, None)?
        {
            return Ok(review_outcome(jobs, id, pending));
        }
        let queue = Queue::open(room)?;
        // A job that changed nothing has nothing to wait for or test (#350). One that left a
        // queue entry behind goes through the queue, so that its recovery cannot overwrite this
        // outcome.
        if pending
            .worktree
            .sealed_paths(&pending.head)
            .is_ok_and(|changed| changed.is_empty())
            && !queue.has_entry(room, id)?
        {
            let outcome = finish_unchanged(room, jobs, id, pending, log, cancel);
            return Ok(finish(jobs, log, pending, cancel, outcome, false));
        }
        match wait_parents(room, jobs, &pending.worktree, log, cancel)? {
            Parents::Landed => break queue,
            Parents::Stopped => {
                if let Some(outcome) = jobs.finished_landing(id) {
                    return Ok(outcome);
                }
                let outcome = MergeOutcome::new(
                    MergeState::Cancelled,
                    "cancelled while waiting for the job it started from; nothing landed",
                );
                return Ok(finish(jobs, log, pending, cancel, Ok(outcome), false));
            }
            // The replayed commit starts over: the review rule reads it like any sealed head.
            Parents::Ended { onto, dropped } => {
                if let Some(outcome) = replay_patch(jobs, id, pending, log, &onto, dropped)? {
                    return Ok(finish(jobs, log, pending, cancel, Ok(outcome), false));
                }
            }
        }
    };
    let pid = process::id();
    let mut entry = Entry {
        room: EntryRoom::for_room(room)?,
        id: id.into(),
        pid,
        birth: jobs::process_birth(pid),
        boot: jobs::current_boot(),
        approved_at: jobs.review_approved_at(id),
        state: EntryState::Queued,
        candidate: None,
        tested_parent: None,
        unverified: None,
        head: pending.head.clone(),
        source: Some(pending.worktree.merge_source()),
        resolution: None,
        recovered: 0,
        alone: jobs.merges_alone(id),
        part: None,
        blamed: None,
    };
    let path = queue.append(room, &entry)?;
    let guard = EntryGuard {
        queue: &queue,
        path: path.clone(),
    };
    log.line(format!("queued as {}", file_name(&path)));
    // A job that needed no review enters the queue here; this records that stage. A job
    // without a record has none.
    let _ = jobs.set_phase(id, "queued");
    // Each pass after the first follows a batch that did not land. Such a batch leaves every job
    // in it to merge alone or in a smaller part, so the passes end.
    loop {
        let turn = match wait_turn(&queue, room, &path, &entry.head, jobs, cancel)? {
            Waited::Turn(turn) => turn,
            Waited::Landed(outcome) => {
                log.line("another queue process landed and recorded this job");
                return Ok(*outcome);
            }
            Waited::Cancelled => {
                let previous = previous_outcome(jobs, id, entry.state.as_str());
                let outcome = landed_outside::detect(
                    room,
                    id,
                    &entry.head,
                    entry.source.as_ref(),
                    Some(&previous),
                )
                .map(|landing| landing.outcome(&entry.head))
                .unwrap_or_else(|| {
                    MergeOutcome::new(
                        MergeState::Cancelled,
                        "cancelled while waiting in the merge queue; nothing landed",
                    )
                });
                return Ok(finish(jobs, log, pending, cancel, Ok(outcome), false));
            }
        };
        log.line("first in the queue");
        // Recovering the entry of this job's dead process can show that its work had landed.
        if let Some(outcome) = jobs.finished_landing(id) {
            return Ok(outcome);
        }
        // A batch it was in may have failed meanwhile, which its entry says.
        match read_entry(&path) {
            Ok(Some(current)) => {
                entry.alone |= current.alone;
                entry.part = current.part;
                entry.blamed = current.blamed;
            }
            // A batch could not mark this entry, so it would be formed again and again.
            _ => entry.alone = true,
        }
        let mut step = Step {
            room,
            pending: &mut *pending,
            log,
            cancel,
            turn: &turn,
            path: &path,
            entry: entry.clone(),
            partners: Vec::new(),
            resolve,
        };
        match run_batch(&queue, &turn, &mut step, jobs)? {
            Batched::Landed(outcome) => return Ok(*outcome),
            // Another job may be next now, so the turn goes free.
            Batched::Again => continue,
            Batched::No => {}
        }
        let outcome = run_entry(step);
        let outcome = finish(jobs, log, pending, cancel, outcome, false);
        // Keep the entry until its outcome has been recorded.
        drop(guard);
        return Ok(outcome);
    }
}

/// How the wait for the jobs a job started from ended.
enum Parents {
    /// The room branch holds the pinned commit of each one, or the job has none.
    Landed,
    /// The job itself was cancelled or closed.
    Stopped,
    /// None of those missing on the room branch will land as the job knew it.
    Ended {
        /// The room commit that showed it.
        onto: String,
        /// Those that landed nothing; the others landed with other contents.
        dropped: Vec<DroppedParent>,
    },
}

/// Waits until the room branch holds the work of every pending job this one started from (#350),
/// or until each one still missing has ended, with the reason in the job's phase. The job has no
/// queue entry meanwhile, so it holds nobody back. There is no time limit: a parent that is
/// blocked or parked can still be fixed or retried.
fn wait_parents(
    room: &Room,
    jobs: &Jobs,
    worktree: &Worktree,
    log: &MergeLog,
    cancel: &Cancel<'_>,
) -> Result<Parents> {
    let parents = worktree.parents();
    if parents.is_empty() {
        return Ok(Parents::Landed);
    }
    let target = worktree.merge_source().target;
    let mut seen: Option<String> = None;
    let mut missing: Vec<Parent> = Vec::new();
    let mut shown: Option<String> = None;
    loop {
        if cancel.requested() || jobs::closed_record(cancel.room, cancel.id) {
            return Ok(Parents::Stopped);
        }
        // Read before the branch: a landing moves the branch first and is recorded after, so the
        // head read next holds the work of every parent recorded as landed here.
        let states: Vec<(&Parent, ParentState)> = parents
            .iter()
            .map(|parent| (parent, jobs.parent_state(parent)))
            .collect();
        let head = project_head(room)?;
        if seen.as_ref() != Some(&head) {
            missing = worktree
                .unlanded_parents(&head)?
                .into_iter()
                .cloned()
                .collect();
            seen = Some(head.clone());
        }
        if missing.is_empty() {
            // A job without a record has no phase.
            let _ = jobs.set_parent_wait(cancel.id, None);
            return Ok(Parents::Landed);
        }
        let mut open = None;
        let mut dropped = Vec::new();
        for (parent, state) in states {
            if !missing.contains(parent) {
                continue;
            }
            match state {
                ParentState::Open(why) => open = open.or(Some((parent, why))),
                // Git has the last word on a landing: a record can say accepted for a job that
                // was closed without one.
                ParentState::Ended { why, landed } => {
                    let reached = landed
                        .is_some_and(|commit| on_branch(room, &target, &commit).unwrap_or(false));
                    if !reached {
                        dropped.push(DroppedParent {
                            job: parent.job.clone(),
                            why: why.into(),
                        });
                    }
                }
            }
        }
        let reason = if let Some((parent, why)) = open {
            format!("waiting for job {}: {why}", parent.job)
        } else if landed_outside::branch_head(&room.workspace(), &target).as_ref() == Some(&head) {
            let _ = jobs.set_parent_wait(cancel.id, None);
            return Ok(Parents::Ended {
                onto: head,
                dropped,
            });
        } else {
            format!("waiting for the room checkout to be on {target} again")
        };
        if shown.as_ref() != Some(&reason) {
            let _ = jobs.set_parent_wait(cancel.id, Some(&reason));
            log.line(&reason);
            shown = Some(reason);
        }
        thread::sleep(PARENT_POLL);
    }
}

/// Replays the job's own change on the room commit `onto`, without the commits of the parents it
/// started from (#350), and makes the result its sealed head. Returns the blocked outcome when
/// the change does not apply; the checkout and its commit are then untouched.
fn replay_patch(
    jobs: &Jobs,
    id: &str,
    pending: &mut PendingMerge,
    log: &MergeLog,
    onto: &str,
    dropped: Vec<DroppedParent>,
) -> Result<Option<MergeOutcome>> {
    let head = pending.head.clone();
    let base = pending.worktree.base().to_owned();
    let parents = pending
        .worktree
        .parents()
        .iter()
        .map(|parent| parent.job.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    log.line(format!("replaying {base}..{head} on {onto}"));
    match pending.worktree.replay(&head, onto, dropped)? {
        Ok(replayed) => {
            log.line(format!(
                "replayed as {replayed}; {head} stays at {} in the job's Git folder",
                workspace::BEFORE_REPLAY
            ));
            pending.head = replayed;
            // A job without a record shows no parents.
            let _ = jobs.record_parents(id, &[]);
            Ok(None)
        }
        Err(paths) => {
            let mut outcome = MergeOutcome::new(
                MergeState::Blocked,
                format!(
                    "the job started from the work of job {parents}, which is not on the room \
                     branch as it was then, and the job's own patch does not apply without it \
                     (CONFLICT in {}); nothing landed. The checkout and commit {head} are \
                     unchanged; `git diff {base} {head}` there shows the patch",
                    paths.join(", ")
                ),
            );
            outcome.conflicts = paths;
            Ok(Some(outcome))
        }
    }
}

/// Ends a job that changed no tracked file, outside the queue: keeps its deliverables and
/// removes its checkout. The room branch does not move.
fn finish_unchanged(
    room: &Room,
    jobs: &Jobs,
    id: &str,
    pending: &PendingMerge,
    log: &MergeLog,
    cancel: &Cancel<'_>,
) -> Result<MergeOutcome> {
    log.line("the job changed nothing; not entering the merge queue");
    let worktree = &pending.worktree;
    let paths = jobs.declared_paths(id);
    let deliverables = worktree.deliverable_paths(&paths)?;
    worktree.ensure_no_untracked_files(&deliverables)?;
    let previous = previous_outcome(jobs, id, EntryState::Queued.as_str());
    let source = worktree.merge_source();
    let with_note = |mut outcome: MergeOutcome| -> Result<MergeOutcome> {
        if let Some(note) = keep_deliverables(room, worktree, id, log, &deliverables)? {
            outcome.reason = outcome.reason.map(|reason| format!("{reason}; {note}"));
        }
        Ok(outcome)
    };
    if let Some(landing) =
        landed_outside::detect(room, id, &pending.head, Some(&source), Some(&previous))
    {
        return with_note(landing.outcome(&pending.head));
    }
    // A report can be the entire result of a job that changed nothing.
    let reply = jobs
        .path(id, "md")
        .ok()
        .and_then(|path| fs::read_to_string(path).ok())
        .unwrap_or_default();
    if reply.trim().is_empty() && deliverables.is_empty() {
        return Ok(MergeOutcome::new(
            MergeState::Blocked,
            "the agent returned an empty reply and changed nothing",
        ));
    }
    if cancel.requested() {
        return Ok(MergeOutcome::new(
            MergeState::Cancelled,
            "cancelled before the job finished; nothing landed",
        ));
    }
    if let Some(outcome) =
        only_wrote_deliverables(room, jobs, worktree, id, log, &pending.head, &deliverables)?
    {
        return Ok(outcome);
    }
    // The branch does not move, so there is no turn to hold.
    let landed =
        worktree.land_with_deliverables(room, &Candidate::UpToDate, None, &deliverables, None);
    let landed = match landed {
        Ok(landed) => landed,
        Err(LandError::Failed(error)) => return Err(error),
        Err(LandError::Cancelled) => {
            return Ok(MergeOutcome::new(
                MergeState::Cancelled,
                "cancelled before the job finished; nothing landed",
            ));
        }
        Err(error) => {
            return Ok(MergeOutcome::new(
                MergeState::Parked,
                format!("{error}; nothing landed"),
            ));
        }
    };
    let mut outcome = with_note(MergeOutcome::new(
        MergeState::Accepted,
        "the room branch already holds the job's work",
    ))?;
    outcome.from = Some(landed.from);
    outcome.to = Some(landed.to);
    outcome.warning = kept_for_newer_work(worktree, &pending.head)
        .or_else(|| worktree.cleanup_with_deliverables(&pending.head, &deliverables));
    Ok(outcome)
}

/// The outcome of a job told to edit or move files outside `deliverables/` that changed
/// nothing and wrote only in there (#390): its work is missing, so it must not count as landed.
/// The written files are kept in the room and the checkout stays.
fn only_wrote_deliverables(
    room: &Room,
    jobs: &Jobs,
    worktree: &Worktree,
    id: &str,
    log: &MergeLog,
    head: &str,
    written: &[PathBuf],
) -> Result<Option<MergeOutcome>> {
    if written.is_empty()
        || !written.iter().all(|file| file.starts_with("deliverables"))
        || !worktree.sealed_paths(head)?.is_empty()
    {
        return Ok(None);
    }
    let mut declared = jobs.declared_paths(id);
    if let Some(access) = jobs.declared_access(id) {
        declared.extend(access.edit);
        declared.extend(access.moved);
        declared.extend(access.shared);
    }
    let project = room.workspace();
    // The whole workspace names no file.
    declared.retain(|raw| {
        crate::plan::Area::parse(&project, raw).is_ok_and(|area| {
            area.parts()
                .first()
                .is_some_and(|first| first != "deliverables")
        })
    });
    declared.sort();
    declared.dedup();
    if declared.is_empty() {
        return Ok(None);
    }
    let files: Vec<String> = written
        .iter()
        .map(|file| file.display().to_string())
        .collect();
    let mut reason = format!(
        "the job did not change the declared {}; it only wrote {}, kept in {}; nothing landed",
        declared.join(", "),
        files.join(", "),
        room.deliverables().display()
    );
    if let Some(note) = keep_deliverables(room, worktree, id, log, written)? {
        reason = format!("{reason}; {note}");
    }
    Ok(Some(MergeOutcome::new(MergeState::Blocked, reason)))
}

/// The warning for a checkout that must stay after its job landed as the commit `head`, because it
/// no longer holds exactly that commit: what came later did not land, and a cleanup deletes it.
fn kept_for_newer_work(worktree: &Worktree, head: &str) -> Option<String> {
    let why = match worktree.sealed_head() {
        Ok(now) if now == head => return None,
        Ok(now) => format!("its commit {now} is newer than the one that landed"),
        Err(error) => format!("{error:#}"),
    };
    Some(format!(
        "kept the checkout {}: {why}",
        worktree.path.display()
    ))
}

/// Removes the checkout of a job whose commit `head` just moved the room branch, once the
/// deliverables that Git ignores are in the room. The work landed, so whatever goes wrong here is
/// a warning on `outcome` and the checkout stays.
fn clean_up_landed(
    room: &Room,
    worktree: &Worktree,
    id: &str,
    log: &MergeLog,
    head: &str,
    outcome: &mut MergeOutcome,
) {
    if let Some(warning) = kept_for_newer_work(worktree, head) {
        outcome.warning = Some(warning);
        return;
    }
    let paths = Jobs::new(room).declared_paths(id);
    let saved = worktree.landed_deliverables(&paths).and_then(|files| {
        let note = keep_deliverables(room, worktree, id, log, &files)?;
        Ok((files, note))
    });
    match saved {
        Ok((files, note)) => {
            if let Some(note) = note {
                let reason = outcome.reason.take();
                outcome.reason = reason.map(|reason| format!("{reason}; {note}"));
            }
            // It looks at the head again: copying the files left time for a newer commit.
            outcome.warning = worktree.cleanup_with_deliverables(head, &files);
        }
        Err(error) => {
            outcome.warning = Some(format!(
                "kept the checkout {}: could not save its deliverables: {error:#}",
                worktree.path.display()
            ));
        }
    }
}

/// Turns an error into an outcome, adds the common fields, logs and records it.
fn finish(
    jobs: &Jobs,
    log: &MergeLog,
    pending: &PendingMerge,
    cancel: &Cancel<'_>,
    outcome: Result<MergeOutcome>,
    recovered: bool,
) -> MergeOutcome {
    let mut outcome = outcome.unwrap_or_else(|error| {
        if cancel.requested() {
            MergeOutcome::new(
                MergeState::Cancelled,
                format!("cancelled during the merge ({error:#}); nothing landed"),
            )
        } else {
            MergeOutcome::new(MergeState::Blocked, format!("{error:#}"))
        }
    });
    if outcome.state == MergeState::WaitingForReview {
        return outcome;
    }
    outcome.head = Some(pending.head.clone());
    outcome.source = Some(pending.worktree.merge_source());
    outcome.log = Some(log.path.clone());
    outcome.recovered |= recovered;
    if !outcome.state.landed() && outcome.recovery.is_none() {
        outcome.recovery = Some(pending.worktree.recovery());
    }
    log.line(format!(
        "outcome: {}{}",
        outcome.state.as_str(),
        outcome
            .reason
            .as_deref()
            .map(|reason| format!(": {reason}"))
            .unwrap_or_default()
    ));
    if let Some(warning) = &outcome.warning {
        log.line(format!("warning: {warning}"));
    }
    // The run `[check]` reads goes into the same save as the outcome. One that passed but did
    // not land (a parked merge, say) is not counted.
    let run = outcome
        .check
        .clone()
        .filter(|_| {
            outcome.state.landed()
                || matches!(
                    outcome.state,
                    MergeState::TestsFailed | MergeState::Conflict
                )
        })
        .and_then(|run| match RoomPolicy::load(cancel.room) {
            Ok(policy) => Some((policy.check, run)),
            Err(error) => {
                log.line(format!("could not count the test run: {error:#}"));
                None
            }
        });
    if let Err(error) = jobs.record_queue_run(cancel.id, outcome.to_value(), run) {
        log.line(format!(
            "could not record the outcome on the job: {error:#}"
        ));
    }
    // #232: a job that can no longer return to its checkout drops its build output.
    crate::workspace::build_cache::release_at(cancel.room, cancel.id);
    outcome
}

/// How the wait for the turn ended.
enum Waited {
    /// The job's entry is the first one, and this process works on it.
    Turn(Turn),
    /// The job was cancelled and its entry removed.
    Cancelled,
    /// Another process landed the job, in a batch or as a recovery, and recorded this outcome.
    Landed(Box<MergeOutcome>),
}

/// Waits until `mine`, the entry of this process's job with the sealed commit `commit`, is the
/// head entry. While holding the turn it recovers dead holders in front of it. The first entry's
/// process can meanwhile test and land this job in a batch with its own.
fn wait_turn(
    queue: &Queue,
    room: &Room,
    mine: &Path,
    commit: &str,
    jobs: &Jobs,
    cancel: &Cancel<'_>,
) -> Result<Waited> {
    let recorded = || {
        jobs.recorded_landing(cancel.id)
            .filter(|outcome| outcome.head.as_deref() == Some(commit))
            .map(|outcome| Waited::Landed(Box::new(outcome)))
    };
    let mut behind = None;
    loop {
        let state = match read_entry(mine) {
            // A landing is recorded before the entry goes.
            Ok(None) => {
                if let Some(landed) = recorded() {
                    return Ok(landed);
                }
                if cancel.requested() {
                    return Ok(Waited::Cancelled);
                }
                bail!("the job's merge queue entry {} disappeared", mine.display());
            }
            Ok(Some(entry)) => entry.state,
            Err(_) => EntryState::Queued,
        };
        // While a batch lands the job, the cancel waits for how that ends.
        if cancel.requested() && queue.withdraw(mine)? {
            return Ok(recorded().unwrap_or(Waited::Cancelled));
        }
        if let Some(turn) = queue.try_turn()? {
            queue.verify_room(room)?;
            // A dead owner's batch says what its entries mean, so it goes before any of them.
            batch::recover(queue, &turn, room)?;
            loop {
                if !mine.try_exists()? {
                    break;
                }
                let Some((head, _)) = queue.first()? else {
                    break;
                };
                let head = &head;
                if head == mine {
                    return Ok(Waited::Turn(turn));
                }
                match read_entry(head) {
                    // Removed between the listing and the read.
                    Ok(None) => continue,
                    Err(_) => {
                        // An unreadable entry would block the queue forever.
                        queue.remove(head)?;
                        continue;
                    }
                    Ok(Some(entry)) => {
                        let location = match entry.room.path(head) {
                            Ok(location) => location,
                            Err(_)
                                if jobs::same_process(
                                    entry.pid,
                                    jobs::birth_here(entry.birth, entry.boot),
                                ) =>
                            {
                                break;
                            }
                            Err(_) => {
                                // A vanished room with no live runner must not stall the FIFO.
                                queue.remove(head)?;
                                continue;
                            }
                        };
                        if entry.holder_alive(&location) {
                            break;
                        }
                        recover(queue, &turn, head, entry, &location)?;
                    }
                }
                if cancel.requested() {
                    break;
                }
            }
            drop(turn);
        }
        if state != EntryState::Queued {
            // In a batch: the process that tests it writes the phase.
            behind = None;
            thread::sleep(POLL);
            continue;
        }
        let blocker = queue
            .first()
            .ok()
            .flatten()
            .filter(|(head, _)| head != mine)
            .and_then(|(_, entry)| entry)
            .map(|entry| entry.id);
        if behind != blocker {
            let phase = blocker
                .as_ref()
                .map_or_else(|| "queued".into(), |id| format!("queued behind {id}"));
            if jobs.set_phase(cancel.id, &phase).is_ok() {
                behind = blocker;
            }
        }
        thread::sleep(POLL);
    }
}

/// The outcome of work that reached the room branch before its queue process died. `unverified`
/// is why no tests ran on it.
fn landed_before_death(unverified: Option<&str>) -> MergeOutcome {
    let mut outcome = match unverified {
        Some(reason) => MergeOutcome::new(
            MergeState::AcceptedUnverified,
            format!("Landed before the queue process died. {reason}"),
        ),
        None => MergeOutcome::new(
            MergeState::Accepted,
            "landed before the queue process died; recorded by recovery",
        ),
    };
    if unverified.is_some() {
        outcome.tests_run = Some(0);
        outcome.say_no_tests_ran();
    }
    outcome.recovered = true;
    outcome
}

/// Finishes the head entry of a process that died (section (e) of the design). Called with the
/// turn held. The entry is gone afterwards; the outcome is recorded on that job.
fn recover(
    queue: &Queue,
    turn: &Turn,
    path: &Path,
    mut entry: Entry,
    location: &Path,
) -> Result<()> {
    let guard = EntryGuard {
        queue,
        path: path.to_owned(),
    };
    // Without its room there is nobody to report to.
    let Ok(room) = Room::open(location) else {
        return Ok(());
    };
    queue.verify_room(&room)?;
    if !valid_id(&entry.id) {
        return Ok(());
    }
    let id = entry.id.clone();
    let log = MergeLog::new(&room, &id);
    let jobs = Jobs::new(&room);
    // A previous queue entry may survive a crash between requesting another review and
    // removing the entry. Its recovery must not take over a later approval.
    if jobs.waiting_for_review(&id)
        || entry
            .approved_at
            .is_some_and(|at| jobs.review_approved_at(&id) != Some(at))
    {
        return Ok(());
    }
    log.line(format!(
        "the queue process {} died with this entry in state {}; recovering",
        entry.pid,
        entry.state.as_str()
    ));
    let record = |mut outcome: MergeOutcome| {
        outcome.source = entry.source.clone();
        log.line(format!(
            "recovered outcome: {}{}",
            outcome.state.as_str(),
            outcome
                .reason
                .as_deref()
                .map(|reason| format!(": {reason}"))
                .unwrap_or_default()
        ));
        if let Err(error) = jobs.record_merge(&id, outcome.to_value()) {
            log.line(format!(
                "could not record the outcome on the job: {error:#}"
            ));
        }
        crate::workspace::build_cache::release(&room, &id);
    };
    // `roomia merge retry` has an entry of its own behind this one. Running both would test the
    // job twice, and the second would find its checkout gone.
    let taken_over = jobs.merge_taken_over(&id, entry.pid, entry.birth);
    // The leader can close, acknowledge or dismiss the job after its process died (#343), also
    // while this recovery runs. Its record stays as the leader left it and nothing lands.
    let closed = jobs::closed_record(room.path(), &id);
    let drop_closed = || {
        log.line("dropped the dead entry; the leader already closed or dismissed this job");
        crate::workspace::build_cache::release(&room, &id);
    };

    if entry.state == EntryState::Resolving {
        let mut reason =
            "the merge runner stopped during conflict resolution; nothing landed".to_owned();
        let worktree = Worktree::load(&room, &id).ok();
        if let Some(worktree) = &worktree
            && let Some(parent) = &entry.tested_parent
            && let Err(error) = worktree
                .verify_git()
                .and_then(|()| abort_conflict(&worktree.path, &entry.head, parent))
        {
            reason.push_str(&format!("; could not abort the conflict merge: {error:#}"));
        }
        if taken_over {
            log.line(reason);
            return Ok(());
        }
        if closed {
            log.line(reason);
            drop_closed();
            return Ok(());
        }
        let mut outcome = MergeOutcome::new(MergeState::Conflict, reason);
        outcome.recovery = worktree.as_ref().map(Worktree::recovery);
        outcome.head = Some(entry.head.clone());
        outcome.conflicts = entry.resolution.clone().unwrap_or_default();
        outcome.log = Some(log.path.clone());
        outcome.recovered = true;
        record(outcome);
        return Ok(());
    }

    // Check the queue candidate itself. An ancestor job head alone could be a manual merge.
    if entry.state == EntryState::Landing
        && let Some(candidate) = entry.candidate.as_ref().and_then(Candidate::commit)
        && on_branch(&room, entry.target(), candidate).unwrap_or(false)
    {
        // It died between recording the landing and removing the entry.
        if jobs
            .finished_landing(&id)
            .is_some_and(|done| done.to.as_deref() == Some(candidate))
        {
            return Ok(());
        }
        let mut outcome = landed_before_death(entry.unverified.as_deref());
        outcome.head = Some(entry.head.clone());
        outcome.from = entry.tested_parent.clone();
        outcome.to = entry
            .candidate
            .as_ref()
            .and_then(Candidate::commit)
            .map(str::to_owned);
        outcome.log = Some(log.path.clone());
        match Worktree::load(&room, &id) {
            Ok(worktree) => {
                clean_up_landed(&room, &worktree, &id, &log, &entry.head, &mut outcome);
            }
            Err(error) => {
                outcome.warning = Some(format!("could not remove the job worktree: {error:#}"));
            }
        }
        record(outcome);
        return Ok(());
    }

    if taken_over {
        log.line("dropped the dead entry; a retry merges this job");
        return Ok(());
    }
    if closed {
        drop_closed();
        return Ok(());
    }
    let previous = previous_outcome(&jobs, &id, entry.state.as_str());
    if let Some(landing) = landed_outside::detect(
        &room,
        &id,
        &entry.head,
        entry.source.as_ref(),
        Some(&previous),
    ) {
        let mut outcome = landing.outcome(&entry.head);
        outcome.recovered = true;
        outcome.log = Some(log.path.clone());
        record(outcome);
        return Ok(());
    }

    let mut pending = match PendingMerge::load(&room, &id) {
        Ok(pending) if entry.recovered < MAX_RECOVERIES => pending,
        Ok(pending) => {
            let mut outcome = MergeOutcome::new(
                MergeState::Blocked,
                "the merge queue process died again while handling this job; not retried",
            );
            outcome.recovered = true;
            outcome.head = Some(pending.head.clone());
            outcome.recovery = Some(pending.worktree.recovery());
            outcome.log = Some(log.path.clone());
            record(outcome);
            return Ok(());
        }
        Err(error) => {
            let mut outcome = MergeOutcome::new(
                MergeState::Blocked,
                format!(
                    "the merge queue process died and the job worktree cannot be reattached: \
                     {error:#}"
                ),
            );
            outcome.recovered = true;
            outcome.head = Some(entry.head.clone());
            outcome.log = Some(log.path.clone());
            record(outcome);
            return Ok(());
        }
    };

    // Run it again once, now owned by this process.
    let pid = process::id();
    let birth = jobs::process_birth(pid);
    entry.room = EntryRoom::for_room(&room)?;
    entry.pid = pid;
    entry.birth = birth;
    entry.boot = jobs::current_boot();
    entry.recovered += 1;
    entry.state = EntryState::Queued;
    entry.candidate = None;
    entry.tested_parent = None;
    entry.unverified = None;
    // The entry keeps the commit it was queued with: `run_entry` compares the checkout with it.
    entry.source = Some(pending.worktree.merge_source());
    write_entry(path, &entry)?;
    // A cancellation signal for this process belongs to its own job, not to the adopted one.
    let cancel = Cancel {
        room: room.path(),
        id: &id,
        own: false,
    };
    let outcome = run_entry(Step {
        room: &room,
        pending: &mut pending,
        log: &log,
        cancel: &cancel,
        turn,
        path,
        entry,
        partners: Vec::new(),
        resolve: &adapter::resolve_merge_conflict,
    });
    // A retry can start while this run is under way and waits behind it. Recording a failure
    // here would close the job as blocked, and it would stay so after the retry lands it.
    let landed = outcome.as_ref().is_ok_and(|done| done.state.landed());
    if !landed && jobs.merge_taken_over(&id, pid, birth) {
        let why = match &outcome {
            Ok(outcome) => format!(
                "{}: {}",
                outcome.state.as_str(),
                outcome.reason.as_deref().unwrap_or("no reason given")
            ),
            Err(error) => format!("{error:#}"),
        };
        log.line(format!(
            "the recovery did not land ({why}); a retry merges this job"
        ));
        return Ok(());
    }
    if !landed && jobs::closed_record(room.path(), &id) {
        drop_closed();
        return Ok(());
    }
    finish(&jobs, &log, &pending, &cancel, outcome, true);
    drop(guard);
    Ok(())
}

/// One entry being worked on by the turn holder.
struct Step<'a> {
    room: &'a Room,
    pending: &'a mut PendingMerge,
    log: &'a MergeLog,
    cancel: &'a Cancel<'a>,
    turn: &'a Turn,
    path: &'a Path,
    entry: Entry,
    /// The jobs tested and landed together with this one, in queue order; none outside a batch.
    partners: Vec<Partner>,
    resolve: &'a ResolveConflict<'a>,
}

/// A later job of a batch (#350), from the same room as the first. Its own process waits in
/// [`wait_turn`] meanwhile.
struct Partner {
    pending: PendingMerge,
    path: PathBuf,
    entry: Entry,
    log: MergeLog,
}

impl Partner {
    /// Its checkout with the commit it was queued with.
    fn sealed(&self) -> (&Worktree, &str) {
        (&self.pending.worktree, self.entry.head.as_str())
    }

    fn cancel<'a>(&'a self, room: &'a Room) -> Cancel<'a> {
        Cancel {
            room: room.path(),
            id: &self.entry.id,
            own: false,
        }
    }
}

enum Tested {
    /// The room branch already holds the job's work; there is nothing new to test.
    Nothing,
    /// Tests were not run; the reason says why.
    Unverified(String),
    /// The test sandbox could not start, so nothing ran: the merge is parked, never landed.
    SandboxUnavailable(String),
    Ran {
        run: TestOutcome,
        sandboxed: bool,
    },
}

impl Step<'_> {
    fn refresh_review(&mut self, jobs: &Jobs, paths: &[String]) -> Result<Option<MergeOutcome>> {
        let head = self.pending.worktree.seal(&self.entry.id, paths)?;
        self.take_head(head)?;
        Ok(jobs
            .request_merge_review(&self.entry.id, self.pending, None)?
            .then(|| review_outcome(jobs, &self.entry.id, self.pending)))
    }

    /// Makes `head`, which the checkout holds, the commit this merge works on. Returns whether it
    /// is another one than before.
    fn take_head(&mut self, head: String) -> Result<bool> {
        let changed = head != self.entry.head;
        if changed {
            // Another process may have resolved a conflict there, which its record says.
            self.pending.worktree = Worktree::load(self.room, &self.entry.id)?;
        }
        self.entry.head.clone_from(&head);
        self.pending.head = head;
        Ok(changed)
    }

    /// Takes over the commit the checkout holds now. When it is not the one the job was queued
    /// with, with `recheck`, or when it would bring back room changes the branch discarded, the
    /// review rule decides about it like about any sealed commit, also for a job that needed no
    /// review before: the outcome is then the wait for that review. A job that has a review is
    /// always sealed and asked about again. A checkout that cannot be read is an error: taken for
    /// an unchanged one, it could land a commit nobody asked about.
    fn adopt_head(
        &mut self,
        jobs: &Jobs,
        paths: &[String],
        recheck: bool,
    ) -> Result<Option<MergeOutcome>> {
        if jobs.has_review(&self.entry.id) {
            return self.refresh_review(jobs, paths);
        }
        let head = self.pending.worktree.sealed_head()?;
        let changed = self.take_head(head)?;
        let (worktree, head) = (&self.pending.worktree, &self.pending.head);
        // The room branch can also be reset while the job waits or is tested.
        if asks_for_review(self.room, jobs, &self.entry.id, worktree)?
            && (changed || recheck || worktree.restores_discarded(head)?)
            && jobs.request_merge_review(&self.entry.id, self.pending, None)?
        {
            return Ok(Some(review_outcome(jobs, &self.entry.id, self.pending)));
        }
        Ok(None)
    }

    fn resolve_conflict(
        &mut self,
        policy: &RoomPolicy,
        parent: &str,
        paths: &[String],
        declared: &[String],
    ) -> Result<()> {
        self.pending.worktree.note_resolution(parent)?;
        self.entry.resolution = Some(paths.to_vec());
        self.entry
            .mark(self.path, EntryState::Resolving, None, Some(parent))?;
        self.phase("resolving merge conflict");
        let worktree = &self.pending.worktree;
        let dir = &worktree.path;
        let head = &self.pending.head;
        let resolve = || -> Result<String> {
            let branch = git_text(dir, &["symbolic-ref", "HEAD"])?;
            let output = git(dir)
                .args([
                    "-c",
                    "rerere.enabled=false",
                    "-c",
                    "user.name=Roomia",
                    "-c",
                    "user.email=roomia@localhost",
                    "merge",
                    "--no-commit",
                    "--no-edit",
                    "--no-autostash",
                    parent,
                ])
                .output()
                .context("could not start the conflict merge")?;
            let unmerged = unmerged_paths(dir)?;
            ensure!(
                output.status.code() == Some(1)
                    && git_text(dir, &["rev-parse", "--verify", "MERGE_HEAD"])? == parent
                    && !unmerged.is_empty(),
                "could not prepare the conflict in the job checkout ({})",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            let text_conflicts: BTreeSet<_> = unmerged
                .into_iter()
                .filter(|path| has_merge_markers(&dir.join(path)))
                .collect();
            let prompt = format!(
                "Resolve the merge conflict in this job checkout. Conflicting files:\n{}\n\n\
                 Resolve the conflict markers while keeping both sides' intent. Edit the files \
                 in place, stage any conflicts without markers explicitly, and leave the merge \
                 commit to Roomia.",
                paths
                    .iter()
                    .map(|path| format!("- {path:?}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            // The job holds no chair while it merges (#318): take one for the resolver.
            let jobs = Jobs::new(self.room);
            jobs.seat_resolver(&self.entry.id)?;
            let called = (self.resolve)(self.room, &self.entry.id, &policy.merge, &prompt);
            let freed = jobs.unseat_resolver(&self.entry.id);
            called?;
            freed?;
            // The resolver could write the checkout's Git admin folder: check it before Git
            // runs there again.
            worktree.verify_git()?;
            ensure!(!self.cancel.requested(), "job cancelled");
            ensure!(
                git_text(dir, &["symbolic-ref", "HEAD"])? == branch
                    && git_text(dir, &["rev-parse", "HEAD"])? == *head
                    && git_text(dir, &["rev-parse", "--verify", "MERGE_HEAD"])? == parent,
                "the resolution call changed the Git merge state"
            );
            worktree.ensure_no_untracked_files(&[])?;
            let unstaged = unmerged_paths(dir)?;
            let unresolved: Vec<_> = unstaged
                .difference(&text_conflicts)
                .map(|path| path.display().to_string())
                .collect();
            ensure!(
                unresolved.is_empty(),
                "stage resolutions for conflicts without markers: {}",
                unresolved.join(", ")
            );
            git_text(dir, &["add", "-u", "--", "."])?;
            ensure_no_conflict_markers(dir)?;
            let tree = git_text(dir, &["write-tree"])?;
            let resolved = git_text(
                dir,
                &[
                    "-c",
                    "user.name=Roomia",
                    "-c",
                    "user.email=roomia@localhost",
                    "commit-tree",
                    &tree,
                    "--no-gpg-sign",
                    "-p",
                    parent,
                    "-p",
                    head,
                    "-m",
                    &workspace::merge_subject(&self.entry.id),
                ],
            )?;
            git_text(dir, &["merge", "--quit"])?;
            git_text(dir, &["update-ref", "HEAD", &resolved, head])?;
            worktree.seal(&self.entry.id, declared)
        };
        let resolved = match resolve() {
            Ok(resolved) => resolved,
            Err(error) => {
                worktree
                    .verify_git()
                    .and_then(|()| abort_conflict(dir, head, parent))
                    .with_context(|| format!("{error:#}; could not abort the conflict merge"))?;
                return Err(error);
            }
        };
        self.log
            .line(format!("conflict resolution produced {resolved}"));
        self.pending.head = resolved.clone();
        self.entry.head = resolved;
        self.entry.mark(self.path, EntryState::Queued, None, None)
    }

    fn outside(&self, previous: &Value) -> Option<OutsideLanding> {
        let source = self.pending.worktree.merge_source();
        landed_outside::detect(
            self.room,
            &self.entry.id,
            &self.pending.head,
            Some(&source),
            Some(previous),
        )
    }

    fn keep_deliverables(&self, deliverables: &[PathBuf]) -> Result<Option<String>> {
        keep_deliverables(
            self.room,
            &self.pending.worktree,
            &self.entry.id,
            self.log,
            deliverables,
        )
    }

    fn phase(&self, phase: &str) {
        let jobs = Jobs::new(self.room);
        for id in self.ids() {
            let _ = jobs.set_phase(id, phase);
        }
    }

    /// Records the stage times of a gate command on the jobs it tests. A job without a record
    /// has none.
    fn command_started(&self, cmd: &TestCmd, admitted: bool) {
        let jobs = Jobs::new(self.room);
        for id in self.ids() {
            let _ = jobs.record_test_command_started(id, &cmd.folder, &cmd.command, admitted);
        }
    }

    fn command_finished(&self, cmd: &TestCmd) {
        let jobs = Jobs::new(self.room);
        for id in self.ids() {
            let _ = jobs.record_test_command_finished(id, &cmd.folder, &cmd.command);
        }
    }

    /// The job and those it is in a batch with, in queue order.
    fn ids(&self) -> Vec<&str> {
        let partners = self.partners.iter().map(|partner| &*partner.entry.id);
        std::iter::once(&*self.entry.id).chain(partners).collect()
    }

    /// Adds a line to the merge log of the job, and of those it is in a batch with.
    fn line(&self, text: impl AsRef<str>) {
        let text = text.as_ref();
        self.log.line(text);
        for partner in &self.partners {
            partner.log.line(text);
        }
    }

    fn raw(&self, text: &str) {
        self.log.raw(text);
        for partner in &self.partners {
            partner.log.raw(text);
        }
    }

    /// The job was cancelled, or one it is in a batch with was, or left the queue.
    fn stopped(&self) -> bool {
        self.cancel.requested()
            || self
                .partners
                .iter()
                .any(|partner| partner.cancel(self.room).requested() || !partner.path.exists())
    }

    /// The paths changed by the job, and by those it is in a batch with.
    fn changed_paths(&self) -> Result<Vec<PathBuf>> {
        let mut changed = self.pending.worktree.changed_paths(&self.pending.head)?;
        for Partner { pending, .. } in &self.partners {
            changed.extend(pending.worktree.changed_paths(&pending.head)?);
        }
        if !self.partners.is_empty() {
            changed.sort();
            changed.dedup();
        }
        Ok(changed)
    }

    fn test(&self, policy: &RoomPolicy, sha: &str) -> Result<Tested> {
        if policy.tests.command.trim().is_empty() && policy.tests.folders.is_empty() {
            return Ok(Tested::Unverified(
                "no test command is configured in [tests]; landed without tests".into(),
            ));
        }
        let changed = self.changed_paths()?;
        if policy.merge.skip_docs_tests
            && self
                .pending
                .worktree
                .candidate_documentation_only(&changed, sha)?
        {
            return Ok(Tested::Unverified(DOCUMENTATION_ONLY.into()));
        }
        if !trust::is_trusted(self.room)? {
            return Ok(Tested::Unverified(format!(
                "the workspace is not trusted, so the test commands did not run; landed without \
                 tests. {}",
                trust::notice(self.room)
            )));
        }
        let checkout = workspace::integration_checkout(self.room)?;
        checkout.checkout(sha)?;
        for line in checkout.prune_build(workspace::build_cache::INTEGRATION_BUILD_CAP) {
            self.line(line);
        }
        let (cmds, closure_note, covered) =
            test_runner::plan_with_closure(self.room, &policy.tests, checkout.path(), &changed);
        if cmds.is_empty() {
            return Ok(Tested::Unverified(
                "no test command is configured in [tests] for the changed paths; landed without tests".into(),
            ));
        }
        let sandbox = if policy.merge.sandbox_tests {
            match platform::test_sandbox(self.room, checkout.path()) {
                Ok(sandbox) => Some(sandbox),
                Err(error) => {
                    let reason = format!(
                        "Test sandbox unavailable ({error:#}). Tests skipped; the merge is \
                         parked and nothing landed. Fix the sandbox and run `roomia merge retry`"
                    );
                    self.line(&reason);
                    return Ok(Tested::SandboxUnavailable(reason));
                }
            }
        } else {
            None
        };
        self.line(format!(
            "testing {sha} in {} ({} command{}, sandbox {}{})",
            checkout.path().display(),
            cmds.len(),
            if cmds.len() == 1 { "" } else { "s" },
            if sandbox.is_some() { "on" } else { "off" },
            closure_note
                .map(|note| format!("; {note}"))
                .unwrap_or_default(),
        ));
        for skipped in &covered {
            self.line(skipped.line());
        }
        let admission = policy.admission.gate(self.room.path());
        if let Some(gate) = &admission {
            self.hold_gate_for_memory(gate);
        }
        let opts = RunOpts {
            timeout: policy.merge.test_timeout,
            // The digest a fix round gets says the failure is not flaky, so it needs both runs.
            retry_failed: policy.merge.retry_failed_test || policy.check.enabled,
            kill_pause: test_runner::KILL_PAUSE,
            env: policy.tests.env.clone(),
            tail_lines: LOG_TAIL_LINES,
            admission,
            gate_test_threads: policy.merge.gate_test_threads,
        };
        let mut run = test_runner::run_with_progress(
            checkout.path(),
            &cmds,
            &opts,
            sandbox
                .as_ref()
                .map(|wrap| wrap as &dyn Fn(Command) -> Command),
            || self.stopped(),
            |cmd| {
                self.phase(&testing_phase(cmd));
                self.command_started(cmd, opts.admission.is_some());
            },
            |cmd| self.command_finished(cmd),
            |reason| self.phase(reason),
        );
        run.covered = covered;
        self.phase("merging");
        for command in &run.commands {
            if let Some(first) = &command.first_failure {
                self.line("first run failed:");
                self.raw(first);
            }
            self.line(format!(
                "$ {} (in {}): {}{}{}",
                command.command,
                display_folder(&command.folder),
                state_name(command.state),
                command
                    .status
                    .map(|code| format!(", exit {code}"))
                    .unwrap_or_default(),
                if command.retried { ", retried" } else { "" }
            ));
            self.raw(&command.excerpt);
        }
        Ok(Tested::Ran {
            sandboxed: sandbox.is_some() && !run.commands.is_empty(),
            run,
        })
    }

    /// Holds this gate while free memory is under [`test_runner::GATE_MEM_FLOOR`] and another
    /// gate holds a slot (issue 245), for at most [`MEM_HOLD_MAX`] of memory waiting; then it
    /// starts anyway. The parallel cap is not polled here: `admission::acquire_slot` takes the
    /// slot under the ledger lock when the run starts, so gates cannot pass the count before
    /// any of them registers (issue 268).
    fn hold_gate_for_memory(&self, gate: &admission::Gate) {
        let mut mem_waited = Duration::ZERO;
        let mut noted = false;
        while !self.stopped() {
            if hold_gate(
                roomia_platform::memory::available(),
                test_runner::GATE_MEM_FLOOR,
                admission::gate_slots(gate),
                mem_waited,
                MEM_HOLD_MAX,
            ) {
                mem_waited += MEM_HOLD_SLEEP;
                if !noted {
                    noted = true;
                    self.line("holding the gate: low free memory while another gate runs");
                }
                self.phase("waiting for memory");
            } else {
                break;
            }
            thread::sleep(MEM_HOLD_SLEEP);
        }
    }

    /// The outcome fields that come from the test step.
    fn tested(
        &self,
        state: MergeState,
        reason: String,
        tested: &Tested,
        policy: &RoomPolicy,
    ) -> MergeOutcome {
        let mut outcome = MergeOutcome::new(state, reason);
        if let Tested::Ran { run, sandboxed } = tested {
            if policy.check.enabled && !run.out_of_memory() && !run.killed() {
                outcome.check = Some(check::from_outcome(
                    run,
                    policy.check.error_lines,
                    policy.merge.test_timeout,
                ));
            }
            outcome.sandboxed = *sandboxed;
            outcome.skipped.clone_from(&run.covered);
            outcome.tests = run
                .commands
                .iter()
                .map(|command| TestSummary {
                    folder: command.folder.clone(),
                    command: command.command.clone(),
                    state: state_name(command.state).into(),
                    exit: command.status,
                    retried: command.retried,
                    counts: command.counts.map(|counts| counts.to_string()),
                })
                .collect();
            outcome.counts = run.counts.map(|counts| counts.to_string());
            outcome.passed_on_retry = run
                .commands
                .iter()
                .any(|command| command.state == TestState::PassedOnRetry);
            if !run.is_passed() {
                let failing = run
                    .commands
                    .iter()
                    .filter(|command| {
                        !matches!(command.state, TestState::Passed | TestState::PassedOnRetry)
                    })
                    .map(|command| command.excerpt.trim_end())
                    .filter(|text| !text.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                let (excerpt, truncated) = excerpt(&failing, policy.merge.excerpt_lines);
                outcome.excerpt = excerpt;
                outcome.excerpt_truncated = truncated;
            }
            outcome.tests_run = run
                .commands
                .iter()
                .map(|command| command.counts.map(|counts| counts.passed + counts.failed))
                .sum();
        } else if matches!(
            tested,
            Tested::Unverified(_) | Tested::SandboxUnavailable(_)
        ) {
            outcome.tests_run = Some(0);
        }
        if outcome.tests_run == Some(0) {
            outcome.say_no_tests_ran();
        }
        outcome
    }
}

/// Copies the job's untracked deliverables to the room before the checkout can be cleaned,
/// and records which ones were kept. Returns the note, if any file was copied. An error
/// means a copy failed, so the checkout must stay.
fn keep_deliverables(
    room: &Room,
    worktree: &Worktree,
    id: &str,
    log: &MergeLog,
    deliverables: &[PathBuf],
) -> Result<Option<String>> {
    let kept = worktree.keep_deliverables(room, deliverables)?;
    if kept.is_empty() {
        return Ok(None);
    }
    let files: Vec<String> = kept
        .iter()
        .map(|(file, copy)| format!("{} as {}", file.display(), copy.display()))
        .collect();
    let note = format!(
        "kept files the room branch does not hold: {}",
        files.join(", ")
    );
    if let Err(error) = Jobs::new(room).add_changes(id, &note) {
        log.line(format!("could not record the kept files: {error:#}"));
    }
    Ok(Some(note))
}

fn previous_outcome(jobs: &Jobs, id: &str, state: &str) -> Value {
    jobs.merge_value(id)
        .unwrap_or_else(|| serde_json::json!({"state": state}))
}

/// The state and the reason of work that landed after `tested`.
fn landing_after(tested: &Tested) -> (MergeState, String) {
    match tested {
        Tested::Nothing => (
            MergeState::Accepted,
            "the room branch already holds the job's work".to_owned(),
        ),
        // A sandbox failure stops the merge and never reaches the landing.
        Tested::Unverified(reason) | Tested::SandboxUnavailable(reason) => {
            (MergeState::AcceptedUnverified, reason.clone())
        }
        Tested::Ran { run, .. } => (
            MergeState::Accepted,
            if run.state == TestState::PassedOnRetry {
                "tests passed on retry; landed".to_owned()
            } else {
                "tests passed; landed".to_owned()
            },
        ),
    }
}

/// `job a`, `jobs a and b` or `jobs a, b and c`.
fn job_list(ids: &[&str]) -> String {
    match ids {
        [] => "no job".into(),
        [only] => format!("job {only}"),
        [first @ .., last] => format!("jobs {} and {last}", first.join(", ")),
    }
}

/// The queued jobs that can share the test run of the first one, and the commit that lands all.
struct FoundBatch {
    partners: Vec<Partner>,
    policy: RoomPolicy,
    /// The room head the commit is built on.
    parent: String,
    commit: String,
}

/// Whether the job can land in a batch exactly as it was queued. One that cannot loses nothing:
/// its own turn says what is wrong with it. `Some` says why it cannot.
fn unfit_for_batch(
    room: &Room,
    jobs: &Jobs,
    entry: &Entry,
    pending: &PendingMerge,
) -> Result<Option<&'static str>> {
    let (id, worktree) = (&entry.id, &pending.worktree);
    let why = if entry.alone || jobs.merges_alone(id) {
        "it must merge alone"
    } else if jobs::cancelled_record(room.path(), id) || jobs::closed_record(room.path(), id) {
        "it was cancelled or closed"
    } else if jobs.merge_taken_over(id, entry.pid, entry.birth) {
        "another process took over its merge"
    } else if jobs.recorded_landing(id).is_some() {
        "its landing is already recorded"
    } else if jobs.review_approved_at(id) != entry.approved_at {
        "its review approval changed"
    } else if pending.head != entry.head || worktree.sealed_head()? != entry.head {
        "its commit changed since it was queued"
    } else if jobs.needs_merge_review(id, pending)? {
        "it needs a review before it merges"
    } else if worktree.ensure_no_untracked_files(&[]).is_err() {
        "its checkout has untracked files"
    } else if worktree.fixture_only_change()?.is_some() {
        "it changes only test fixtures"
    } else {
        return Ok(None);
    };
    Ok(Some(why))
}

/// Collects the entries right behind the first one that can share its test run, in queue order,
/// without changing anything about them; none while `[merge] batch` is off. It stops at the first
/// that does not fit: taking a later one would pass over a job that has waited longer. All come
/// from the same room, whose settings and test commands then hold for each of them.
fn find_batch(queue: &Queue, step: &Step<'_>, jobs: &Jobs) -> Result<Option<FoundBatch>> {
    let room = step.room;
    let line = queue.line()?;
    let mut behind = line
        .iter()
        .skip_while(|path| *path != step.path)
        .skip(1)
        .peekable();
    if step.cancel.requested() {
        return Ok(None);
    }
    let policy = RoomPolicy::load(room.path())?;
    if !policy.merge.batch {
        return Ok(None);
    }
    let none = |why: &str| {
        step.log.line(format!("no batch: {why}"));
        Ok(None)
    };
    if behind.peek().is_none() {
        return none("no other job is queued behind this one");
    }
    let parent = project_head(room)?;
    if let Some(why) = unfit_for_batch(room, jobs, &step.entry, step.pending)? {
        return none(&format!("this job cannot join one: {why}"));
    }
    let worktree = &step.pending.worktree;
    let target = worktree.merge_source().target;
    if landed_outside::branch_head(&room.workspace(), &target).as_ref() != Some(&parent) {
        return none(&format!(
            "the target branch {target} is not at the room's HEAD"
        ));
    }
    if policy.merge.land_when_dirty == LandWhenDirty::Never
        && !worktree.main_dirty_paths()?.is_empty()
    {
        return none("the room checkout has uncommitted changes and land_when_dirty is never");
    }
    let mut partners = Vec::new();
    let mut commit = None;
    for path in behind.take(batch::MAX_MEMBERS - 1) {
        match next_member(step, jobs, path, &partners, &target, &parent) {
            Ok(Ok((partner, merged))) => {
                partners.push(partner);
                commit = Some(merged);
            }
            Ok(Err(why)) => {
                step.log.line(why);
                break;
            }
            // The jobs before it can still share a run.
            Err(error) => {
                step.log.line(format!(
                    "no batch with entry {}: {error:#}",
                    file_name(path)
                ));
                break;
            }
        }
    }
    Ok(commit.map(|commit| FoundBatch {
        partners,
        policy,
        parent,
        commit,
    }))
}

/// The job of the entry at `path` when it fits behind the first one and `partners`, with the
/// commit on `parent` that lands them all, else the merge log line that says why not.
fn next_member(
    step: &Step<'_>,
    jobs: &Jobs,
    path: &Path,
    partners: &[Partner],
    target: &str,
    parent: &str,
) -> Result<std::result::Result<(Partner, String), String>> {
    let (room, own) = (step.room, &step.entry);
    let Some(entry) = read_entry(path)? else {
        return Ok(Err(format!(
            "no batch with entry {}: it left the queue",
            file_name(path)
        )));
    };
    let no = |why: &str| Ok(Err(format!("no batch with job {}: {why}", entry.id)));
    if entry.state != EntryState::Queued {
        return no("it is not waiting in the queue");
    }
    if entry.recovered > 0 {
        return no("its entry was recovered from a dead process");
    }
    if !valid_id(&entry.id)
        || entry.id == own.id
        || partners.iter().any(|other| other.entry.id == entry.id)
    {
        return no("its job id is invalid or already in the batch");
    }
    if entry.part != own.part {
        return no("it is in another part of a failed batch");
    }
    if entry.room.path(path)? != room.path() {
        return no("it comes from another room");
    }
    if !entry.holder_alive(room.path()) {
        return no("its queue process is not running");
    }
    let pending = PendingMerge::new(Worktree::load(room, &entry.id)?, entry.head.clone());
    if pending.worktree.merge_source().target != target {
        return no("it targets another branch");
    }
    if let Some(why) = unfit_for_batch(room, jobs, &entry, &pending)? {
        return no(why);
    }
    let mut members = vec![(&step.pending.worktree, own.head.as_str())];
    members.extend(partners.iter().map(Partner::sealed));
    members.push((&pending.worktree, entry.head.as_str()));
    let Some(commit) = workspace::batch_candidate(parent, &members)? else {
        return no("it does not merge cleanly with what is before it, or one of them adds nothing");
    };
    let partner = Partner {
        pending,
        path: path.to_owned(),
        log: MergeLog::new(room, &entry.id),
        entry,
    };
    Ok(Ok((partner, commit)))
}

/// What [`run_batch`] did with the first entry.
enum Batched {
    /// There is no batch: the entry is worked on alone, still in this turn.
    No,
    /// The batch landed, and every job in it has its outcome.
    Landed(Box<MergeOutcome>),
    /// The batch did not land. Its jobs are back in the queue, marked with how each goes on, and
    /// another one may be first now.
    Again,
}

/// Tests the first entry together with those behind it that fit and lands them as one merge
/// commit (#350). When the tests fail, the entries say what follows: the job the failure points to
/// is tested by itself after the others, which stay together; without such a job the batch is cut
/// in half. After any other end each job merges alone. An error means the queue could not be put
/// in order again.
fn run_batch(queue: &Queue, turn: &Turn, step: &mut Step<'_>, jobs: &Jobs) -> Result<Batched> {
    let started = find_batch(queue, step, jobs).and_then(|found| {
        let Some(found) = found else {
            return Ok(None);
        };
        let mut members = vec![batch::Member::new(step.path, &step.entry, step.pending)?];
        for partner in &found.partners {
            members.push(batch::Member::new(
                &partner.path,
                &partner.entry,
                &partner.pending,
            )?);
        }
        let running = batch::Batch::create(step.room, queue, turn, &found.parent, members)?;
        Ok(Some((running, found)))
    });
    let (mut running, found) = match started {
        Ok(Some(started)) => started,
        Ok(None) => return Ok(Batched::No),
        Err(error) => {
            step.log
                .line(format!("no batch with the next jobs: {error:#}"));
            return Ok(Batched::No);
        }
    };
    let FoundBatch {
        partners,
        policy,
        parent,
        commit,
    } = found;
    step.partners = partners;
    let names = job_list(&step.ids());
    step.line(format!(
        "batch of {names} on {parent}: merge commit {commit}"
    ));
    step.phase("merging");
    match test_and_land(&mut running, step, &policy, &parent, &commit) {
        Ok(BatchRun::Landed(tested, landed)) => {
            let outcome = record_batch(running, step, jobs, &policy, &tested, &landed);
            return Ok(Batched::Landed(Box::new(outcome)));
        }
        Ok(BatchRun::Failed(run)) => {
            step.line(format!(
                "the batch of {names} did not land: a test command did not pass"
            ));
            running.split(name_culprit(step, &run))?;
        }
        Err(error) => {
            step.line(format!(
                "the batch of {names} did not land ({error:#}); each job is merged alone"
            ));
            running.close()?;
        }
    }
    Ok(Batched::Again)
}

/// How far [`test_and_land`] got.
enum BatchRun {
    Landed(Tested, workspace::Landed),
    /// The tests ran and did not pass.
    Failed(TestOutcome),
}

/// Tests the batch's `commit`, built on `parent`, and moves the room branch to it. After an error
/// or a failed run the branch does not hold it.
fn test_and_land(
    running: &mut batch::Batch<'_>,
    step: &Step<'_>,
    policy: &RoomPolicy,
    parent: &str,
    commit: &str,
) -> Result<BatchRun> {
    running.start_tests(commit)?;
    let tested = step.test(policy, commit)?;
    ensure!(
        !step.stopped(),
        "one of the jobs was cancelled or closed, or left the queue"
    );
    let tested = match tested {
        Tested::Ran { run, .. } if !run.is_passed() => return Ok(BatchRun::Failed(run)),
        tested => tested,
    };
    let unverified = match &tested {
        Tested::Ran { .. } => None,
        Tested::Unverified(reason) => Some(reason.as_str()),
        Tested::SandboxUnavailable(reason) => bail!("{reason}"),
        Tested::Nothing => bail!("there was nothing to test"),
    };
    if policy.merge.land_when_dirty == LandWhenDirty::Never {
        let dirty = step.pending.worktree.main_dirty_paths()?;
        ensure!(
            dirty.is_empty(),
            "land_when_dirty = \"never\" and the room checkout has uncommitted changes: {}",
            dirty.join(", ")
        );
    }
    running.start_landing(unverified)?;
    let mut members = vec![(&step.pending.worktree, step.entry.head.as_str())];
    members.extend(step.partners.iter().map(Partner::sealed));
    let target = step.pending.worktree.merge_source().target;
    let landed = match Worktree::land_batch(step.room, &members, commit, &step.turn.lock.0) {
        Ok(landed) => landed,
        // Git can report a failure after it moved the branch. What landed is never taken back.
        // The room checkout can be elsewhere, also on this very commit, so only the branch counts.
        Err(error) if on_branch(step.room, &target, commit)? => {
            step.line(format!("the batch landed, but Git reported: {error}"));
            workspace::Landed {
                from: parent.to_owned(),
                to: commit.to_owned(),
            }
        }
        Err(error) => bail!("{error}"),
    };
    Ok(BatchRun::Landed(tested, landed))
}

/// The job of a failed batch the test output points to, by its position, and what points at it
/// (#350). Every merge log of the batch gets that, or why it points to none. It is no proof: a
/// match only means that the job changed the file.
fn name_culprit(step: &Step<'_>, run: &TestOutcome) -> Option<(usize, String)> {
    let mut pending = vec![&*step.pending];
    pending.extend(step.partners.iter().map(|partner| &partner.pending));
    match batch_culprit(step.room, &pending, run) {
        Ok(Culprit::Member { index, why }) => {
            let id = step.ids()[index];
            step.line(format!("the failure points to job {id}: {why}"));
            Some((index, why))
        }
        Ok(Culprit::Unknown(why)) => {
            step.line(format!("the failure points to no single job: {why}"));
            None
        }
        Err(error) => {
            step.line(format!(
                "could not tell which job broke the batch: {error:#}"
            ));
            None
        }
    }
}

/// The [`culprit`] reading of a batch's test run; `jobs` are the batch's members in order.
fn batch_culprit(room: &Room, jobs: &[&PendingMerge], run: &TestOutcome) -> Result<Culprit> {
    let mut members = Vec::new();
    for pending in jobs {
        let worktree = &pending.worktree;
        members.push(culprit::Member {
            files: worktree.changed_paths(&pending.head)?,
            tests: culprit::added_tests(&worktree.rust_diff(&pending.head)?),
        });
    }
    // The test step let go of the checkout; it still holds the batch's commit.
    let checkout = workspace::integration_checkout(room)?;
    let root = |folder: &Path| test_runner::cargo_root(checkout.path(), folder);
    Ok(culprit::find_culprit(
        &run.commands,
        checkout.path(),
        root,
        &members,
    ))
}

/// Gives every job of a landed batch its outcome and removes their checkouts and entries. The
/// work is on the room branch, so no error here may turn into a failed merge: whatever could not
/// be saved stays in the batch record, and the next process with the turn records it.
fn record_batch(
    mut running: batch::Batch<'_>,
    step: &Step<'_>,
    jobs: &Jobs,
    policy: &RoomPolicy,
    tested: &Tested,
    landed: &workspace::Landed,
) -> MergeOutcome {
    step.line(format!("landed {} -> {}", landed.from, landed.to));
    let note = |result: Result<()>| {
        if let Err(error) = result {
            step.line(format!(
                "could not finish the batch record: {error:#}; the next merge does"
            ));
        }
    };
    note(running.landed());
    let mut settle = |id: &str, path: &Path| -> Result<()> {
        ensure!(
            jobs.recorded_landing(id).is_some(),
            "the outcome of job {id} is not on its record"
        );
        running.settle(path)
    };
    let outcome = |pending: &PendingMerge, id: &str, log: &MergeLog| {
        let mut others = step.ids();
        others.retain(|other| *other != id);
        let (state, reason) = landing_after(tested);
        let reason = format!("{reason} (in one merge commit with {})", job_list(&others));
        let mut outcome = step.tested(state, reason, tested, policy);
        outcome.tested = Some(landed.to.clone());
        outcome.from = Some(landed.from.clone());
        outcome.to = Some(landed.to.clone());
        outcome.batch = others.into_iter().map(str::to_owned).collect();
        let (worktree, head) = (&pending.worktree, &pending.head);
        clean_up_landed(step.room, worktree, id, log, head, &mut outcome);
        outcome
    };
    for partner in &step.partners {
        let id = &partner.entry.id;
        let done = outcome(&partner.pending, id, &partner.log);
        // Recording the outcome marks the job done, whether or not its own process still lives.
        let orphaned = !partner.entry.holder_alive(step.room.path());
        let cancel = partner.cancel(step.room);
        finish(
            jobs,
            &partner.log,
            &partner.pending,
            &cancel,
            Ok(done),
            orphaned,
        );
        note(settle(id, &partner.path));
    }
    let done = outcome(step.pending, &step.entry.id, step.log);
    let done = finish(jobs, step.log, step.pending, step.cancel, Ok(done), false);
    note(settle(&step.entry.id, step.path));
    note(running.close());
    done
}

fn run_entry(mut step: Step<'_>) -> Result<MergeOutcome> {
    step.phase("merging");
    let jobs = Jobs::new(step.room);
    let previous = previous_outcome(&jobs, &step.entry.id, step.entry.state.as_str());
    let paths = jobs.declared_paths(&step.entry.id);
    let reviewed = jobs.has_review(&step.entry.id);
    // `merge retry` seals the checkout before it has the turn, and a recovery ahead of it can
    // resolve a conflict there: merge and record the head the checkout holds now. A process that
    // died after a conflict resolution may not have asked the review rule about the result.
    let unasked = step.entry.recovered > 0 && step.entry.resolution.is_some();
    if let Some(review) = step.adopt_head(&jobs, &paths, unasked)? {
        return Ok(review);
    }
    let worktree = &step.pending.worktree;
    if let Some(landing) = step.outside(&previous) {
        let deliverables = worktree.deliverable_paths(&paths)?;
        worktree.ensure_no_untracked_files(&deliverables)?;
        let mut outcome = landing.outcome(&step.pending.head);
        if let Some(note) = step.keep_deliverables(&deliverables)? {
            outcome.reason = outcome.reason.map(|reason| format!("{reason}; {note}"));
        }
        return Ok(outcome);
    }
    let policy = RoomPolicy::load(step.room.path())?;
    if let Some(paths) = worktree.fixture_only_change()? {
        // A job that changed no source but left test fixtures behind would land them as its
        // only commit, as in 954f75c. Refuse; the leader can delete them and retry.
        const SHOWN: usize = 5;
        let more = paths.len().saturating_sub(SHOWN);
        return Ok(MergeOutcome::new(
            MergeState::Blocked,
            format!(
                "the job only adds files in leftover test fixture folders or ignored paths \
                 ({}{}) and no source change; nothing landed. Land them by hand from the \
                 kept worktree if they are wanted",
                paths
                    .iter()
                    .take(SHOWN)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                if more == 0 {
                    String::new()
                } else {
                    format!(" and {more} more")
                }
            ),
        ));
    }
    let mut retests = 0;
    loop {
        if step.cancel.requested() {
            return Ok(MergeOutcome::new(
                MergeState::Cancelled,
                "cancelled before the merge was tested; nothing landed",
            ));
        }
        // The checkout can hold another commit than the one of the last pass.
        if retests > 0
            && let Some(review) = step.adopt_head(&jobs, &paths, false)?
        {
            return Ok(review);
        }
        let worktree = &step.pending.worktree;
        let parent = project_head(step.room)?;
        let candidate = match worktree.candidate_for(&parent, Some(&step.pending.head)) {
            Ok(candidate) => candidate,
            Err(error) => {
                if reviewed && let Some(review) = step.refresh_review(&jobs, &paths)? {
                    return Ok(review);
                }
                return Err(error);
            }
        };
        let mut deliverables = if candidate == Candidate::UpToDate {
            worktree.deliverable_paths(&paths)?
        } else {
            Vec::new()
        };
        worktree.ensure_no_untracked_files(&deliverables)?;
        if candidate == Candidate::UpToDate
            && let Some(landing) = step.outside(&previous)
        {
            let mut outcome = landing.outcome(&step.pending.head);
            if let Some(note) = step.keep_deliverables(&deliverables)? {
                outcome.reason = outcome.reason.map(|reason| format!("{reason}; {note}"));
            }
            return Ok(outcome);
        }
        step.log
            .line(format!("candidate on {parent}: {}", describe(&candidate)));
        if let Candidate::Conflict(conflicts) = &candidate {
            let reason = match policy.merge.on_conflict {
                OnConflict::AskLeader => format!(
                    "the job does not merge cleanly with the room branch (CONFLICT in {}); \
                     nothing landed and no conflict markers were written",
                    conflicts.join(", ")
                ),
                _ if step.entry.resolution.is_some() => format!(
                    "a conflict remains after one resolution round (CONFLICT in {}); nothing landed",
                    conflicts.join(", ")
                ),
                _ if jobs.is_revert(&step.entry.id) => format!(
                    "the revert no longer applies to the room branch (CONFLICT in {}); nothing \
                     landed, and no agent resolves a revert",
                    conflicts.join(", ")
                ),
                OnConflict::SameAgent | OnConflict::Resolver => {
                    match step.resolve_conflict(&policy, &parent, conflicts, &paths) {
                        Ok(()) => {
                            // Also without an earlier review: the resolution can change
                            // files outside the declaration.
                            if (reviewed
                                || policy.merge.review != ReviewMode::None
                                || policy.merge.auto_review)
                                && jobs.request_merge_review(
                                    &step.entry.id,
                                    step.pending,
                                    Some(&parent),
                                )?
                            {
                                return Ok(review_outcome(&jobs, &step.entry.id, step.pending));
                            }
                            continue;
                        }
                        Err(error) => format!(
                            "could not resolve the merge conflict in {}: {error:#}; nothing landed",
                            conflicts.join(", ")
                        ),
                    }
                }
            };
            let mut outcome =
                if policy.merge.on_conflict != OnConflict::AskLeader && step.cancel.requested() {
                    MergeOutcome::new(
                        MergeState::Cancelled,
                        "cancelled during conflict resolution; nothing landed",
                    )
                } else {
                    MergeOutcome::new(MergeState::Conflict, reason)
                };
            outcome.conflicts = conflicts.clone();
            outcome.retests = retests;
            return Ok(outcome);
        }

        step.entry.mark(
            step.path,
            EntryState::Testing,
            Some(&candidate),
            Some(&parent),
        )?;
        let tested = match candidate.commit() {
            None => {
                // A report can be the entire result of an up-to-date job.
                let reply = jobs
                    .path(&step.entry.id, "md")
                    .ok()
                    .and_then(|p| fs::read_to_string(p).ok())
                    .unwrap_or_default();
                if reply.trim().is_empty()
                    && deliverables.is_empty()
                    && worktree.sealed_paths(&step.pending.head)?.is_empty()
                {
                    return Ok(MergeOutcome::new(
                        MergeState::Blocked,
                        "the agent returned an empty reply and changed nothing".to_owned(),
                    ));
                }
                if let Some(outcome) = only_wrote_deliverables(
                    step.room,
                    &jobs,
                    worktree,
                    &step.entry.id,
                    step.log,
                    &step.pending.head,
                    &deliverables,
                )? {
                    return Ok(outcome);
                }
                Tested::Nothing
            }
            Some(sha) => match step.test(&policy, sha) {
                Ok(tested) => tested,
                Err(error) => {
                    let Some(paths) = &step.entry.resolution else {
                        return Err(error);
                    };
                    let mut outcome = MergeOutcome::new(
                        MergeState::Conflict,
                        format!("the merge gate failed after conflict resolution: {error:#}"),
                    );
                    outcome.conflicts = paths.clone();
                    outcome.retests = retests;
                    return Ok(outcome);
                }
            },
        };
        let commit = candidate.commit().map(str::to_owned);
        if landed_outside::branch_head(&step.room.workspace(), &worktree.merge_source().target)
            .is_some_and(|current| current != parent)
        {
            let mut test_outcome = step.tested(
                MergeState::Parked,
                "branch moved during tests".into(),
                &tested,
                &policy,
            );
            test_outcome.tested = commit.clone();
            if let Some(mut landing) = step.outside(&test_outcome.to_value()) {
                landing.was = previous["state"].as_str().map(str::to_owned);
                return Ok(landing.outcome(&step.pending.head));
            }
        }
        if step.cancel.requested() {
            let mut outcome = step.tested(
                MergeState::Cancelled,
                "cancelled during the tests; nothing landed".into(),
                &tested,
                &policy,
            );
            outcome.tested = commit;
            outcome.retests = retests;
            return Ok(outcome);
        }
        if reviewed && let Some(review) = step.refresh_review(&jobs, &paths)? {
            return Ok(review);
        }
        let worktree = &step.pending.worktree;
        // The branch can be reset during the tests, and a fast-forward would still land then.
        if worktree.restores_discarded(&step.pending.head)?
            && jobs.request_merge_review(&step.entry.id, step.pending, None)?
        {
            return Ok(review_outcome(&jobs, &step.entry.id, step.pending));
        }
        if let Tested::SandboxUnavailable(reason) = &tested {
            let mut outcome = step.tested(MergeState::Parked, reason.clone(), &tested, &policy);
            outcome.tested = commit;
            outcome.retests = retests;
            return Ok(outcome);
        }
        if let Tested::Ran { run, .. } = &tested
            && !run.is_passed()
        {
            let reason = if let Some(reason) = out_of_memory_reason(run, &step.entry.id) {
                reason
            } else if run.state == TestState::TimedOut {
                format!(
                    "a test command timed out after {} s on the candidate; nothing landed",
                    policy.merge.test_timeout.as_secs()
                )
            } else if run.killed() {
                "oom: a test command was killed by SIGKILL on the candidate, most likely because \
                 the machine ran out of memory, not because a test failed; nothing landed. Run \
                 `roomia merge retry` once memory is free; `[room] min_free_mem` keeps chairs \
                 from filling it"
                    .into()
            } else {
                "a test command failed on the candidate; nothing landed".into()
            };
            let note = step.entry.blamed.as_ref().map(Blamed::note);
            let reason = match &note {
                Some(note) => format!("{reason}. {note}"),
                None => reason,
            };
            let mut outcome = if let Some(paths) = &step.entry.resolution {
                let mut outcome = step.tested(
                    MergeState::Conflict,
                    format!("the merge gate failed after conflict resolution: {reason}"),
                    &tested,
                    &policy,
                );
                outcome.conflicts = paths.clone();
                outcome
            } else {
                step.tested(MergeState::TestsFailed, reason, &tested, &policy)
            };
            outcome.batch_note = note;
            outcome.tested = commit;
            outcome.retests = retests;
            return Ok(outcome);
        }
        if policy.merge.land_when_dirty == LandWhenDirty::Never {
            let dirty = worktree.main_dirty_paths()?;
            if !dirty.is_empty() {
                let mut outcome = step.tested(
                    MergeState::Parked,
                    format!(
                        "land_when_dirty = \"never\" and the room checkout has uncommitted \
                         changes: {}",
                        dirty.join(", ")
                    ),
                    &tested,
                    &policy,
                );
                outcome.tested = commit;
                outcome.retests = retests;
                return Ok(outcome);
            }
        }

        step.entry.unverified = match &tested {
            Tested::Unverified(reason) => Some(reason.clone()),
            _ => None,
        };
        // Under the jobs lock: a cancel or `merge close` either sees this mark and is refused, or
        // has ended the job before the landing reads its record.
        jobs.locked(|| {
            step.entry.mark(
                step.path,
                EntryState::Landing,
                Some(&candidate),
                Some(&parent),
            )
        })?;
        let parked = |reason: String| {
            let mut outcome = step.tested(MergeState::Parked, reason, &tested, &policy);
            outcome.tested = commit.clone();
            outcome.retests = retests;
            outcome
        };
        let turn = Some(&step.turn.lock.0);
        match worktree.land_with_deliverables(
            step.room,
            &candidate,
            Some(&parent),
            &deliverables,
            turn,
        ) {
            Ok(landed) => {
                let (state, reason) = landing_after(&tested);
                step.log
                    .line(format!("landed {} -> {}", landed.from, landed.to));
                let mut outcome = step.tested(state, reason, &tested, &policy);
                outcome.tested = commit;
                let head = &step.pending.head;
                if landed.from != landed.to {
                    outcome.retests = retests;
                    outcome.from = Some(landed.from);
                    outcome.to = Some(landed.to);
                    let id = &step.entry.id;
                    clean_up_landed(step.room, worktree, id, step.log, head, &mut outcome);
                    return Ok(outcome);
                }
                if let Some(landing) = step.outside(&outcome.to_value()) {
                    outcome = landing.outcome(head);
                }
                if candidate.commit().is_some() {
                    deliverables = worktree.deliverable_paths(&paths)?;
                }
                // Cleanup can delete the only copy of a report. Keep the checkout if
                // preservation fails.
                if let Some(note) = step.keep_deliverables(&deliverables)? {
                    outcome.reason = outcome.reason.map(|reason| format!("{reason}; {note}"));
                }
                outcome.retests = retests;
                outcome.from = Some(landed.from);
                if outcome.outside.is_none() {
                    outcome.to = Some(landed.to);
                    outcome.warning = kept_for_newer_work(worktree, head)
                        .or_else(|| worktree.cleanup_with_deliverables(head, &deliverables));
                }
                return Ok(outcome);
            }
            Err(LandError::HeadMoved(now)) if retests < policy.merge.max_retests => {
                retests += 1;
                step.log.line(format!(
                    "the room branch moved to {now} during the tests; rebuilding and retesting \
                     ({retests} of {})",
                    policy.merge.max_retests
                ));
                // The next pass writes `testing` before it tests; a crash in between finds the
                // job head off the branch and runs the entry again.
            }
            Err(LandError::HeadMoved(now)) => {
                return Ok(parked(format!(
                    "the room branch moved (now {now}) during the tests {} time{}, more than \
                     max_retests = {}; nothing landed. Commit less often during merges or raise \
                     [merge] max_retests",
                    retests + 1,
                    if retests == 0 { "" } else { "s" },
                    policy.merge.max_retests
                )));
            }
            Err(
                error @ (LandError::MainDirty(_)
                | LandError::Untracked(_)
                | LandError::BranchSwitched
                | LandError::Busy(_)),
            ) => return Ok(parked(format!("{error}; nothing landed"))),
            Err(LandError::Conflict(paths)) => {
                let mut outcome = parked(format!("CONFLICT in {}", paths.join(", ")));
                outcome.state = MergeState::Conflict;
                outcome.conflicts = paths;
                return Ok(outcome);
            }
            Err(LandError::Cancelled) => {
                let mut outcome = parked("cancelled before landing; nothing landed".into());
                outcome.state = MergeState::Cancelled;
                return Ok(outcome);
            }
            Err(LandError::Failed(error)) => return Err(error),
        }
    }
}

/// Up to `max_lines` trailing lines of `text`, then at most [`EXCERPT_CHARS`] trailing
/// characters. The flag says whether anything was cut.
pub fn excerpt(text: &str, max_lines: usize) -> (String, bool) {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    let mut out = lines[start..].join("\n");
    let mut truncated = start > 0;
    let chars = out.chars().count();
    if chars > EXCERPT_CHARS {
        let cut = out
            .char_indices()
            .nth(chars - EXCERPT_CHARS)
            .map_or(out.len(), |(index, _)| index);
        out.drain(..cut);
        truncated = true;
    }
    (out, truncated)
}

fn state_name(state: TestState) -> &'static str {
    match state {
        TestState::Passed => "passed",
        TestState::PassedOnRetry => "passed_on_retry",
        TestState::Failed => "failed",
        TestState::TimedOut => "timed_out",
        TestState::Unverified => "unverified",
    }
}

fn describe(candidate: &Candidate) -> String {
    match candidate {
        Candidate::UpToDate => "up to date".into(),
        Candidate::FastForward(sha) => format!("fast-forward to {sha}"),
        Candidate::Merge(sha) => format!("merge commit {sha}"),
        Candidate::Conflict(paths) => format!("conflict in {}", paths.join(", ")),
    }
}

fn testing_phase(cmd: &TestCmd) -> String {
    let detail = if cmd.folder.as_os_str().is_empty() || cmd.folder == Path::new(".") {
        std::borrow::Cow::Borrowed(cmd.command.as_str())
    } else {
        cmd.folder.to_string_lossy()
    };
    let detail: String = detail
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    if detail.is_empty() {
        "testing".into()
    } else {
        format!("testing {detail}")
    }
}

fn display_folder(folder: &Path) -> String {
    if folder.as_os_str().is_empty() {
        ".".into()
    } else {
        folder.display().to_string()
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Job ids as `Jobs` accepts them, so an id never escapes the queue or jobs directory.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Cancellation of the job whose entry is being handled: the job record says cancelled
/// (`Jobs::cancel` on a merging job), or, for the process's own job, the runner got the stop
/// signal. For an adopted entry (`own` is false) it is also the leader closing or dismissing the
/// job (#343); a process's own job can read as done because a recovery landed it.
struct Cancel<'a> {
    room: &'a Path,
    id: &'a str,
    own: bool,
}

impl Cancel<'_> {
    fn requested(&self) -> bool {
        (self.own && jobs::cancellable() && jobs::check_cancelled().is_err())
            || jobs::cancelled_record(self.room, self.id)
            || (!self.own && jobs::closed_record(self.room, self.id))
    }
}

/// `jobs/<id>.merge.log` in the job's room: every step, and the output of each test command.
struct MergeLog {
    path: PathBuf,
}

impl MergeLog {
    fn new(room: &Room, id: &str) -> Self {
        let name = if valid_id(id) { id } else { "invalid-id" };
        Self {
            path: room.path().join("jobs").join(format!("{name}.merge.log")),
        }
    }

    fn line(&self, text: impl AsRef<str>) {
        let stamp = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        self.raw(&format!("{stamp} {}\n", text.as_ref()));
    }

    fn raw(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let _ = (|| -> io::Result<()> {
            if let Some(parent) = self.path.parent() {
                roomia_platform::fs::create_private_dir(parent)?;
            }
            let mut file = roomia_platform::fs::open_private_append(&self.path, true)?;
            file.write_all(text.as_bytes())?;
            if !text.ends_with('\n') {
                file.write_all(b"\n")?;
            }
            Ok(())
        })();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EntryState {
    Queued,
    Resolving,
    Testing,
    Landing,
}

impl EntryState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Resolving => "resolving",
            Self::Testing => "testing",
            Self::Landing => "landing",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum EntryRoom {
    Id(RoomId),
    Legacy(PathBuf),
}

impl EntryRoom {
    fn for_room(room: &Room) -> Result<Self> {
        let Some(id) = room.id()? else {
            return Ok(Self::Legacy(room.path().to_owned()));
        };
        room_locator::locate(
            &id,
            room_locator::Candidates {
                room: Some(room.path()),
                workspace: Some(&room.workspace()),
            },
        )?;
        Ok(Self::Id(id))
    }

    fn path(&self, entry: &Path) -> Result<PathBuf> {
        let id = match self {
            Self::Id(id) => id.clone(),
            Self::Legacy(path) => {
                // Older entries carry the original room digest in the filename. Prefer its
                // reserved owner even if the path now belongs to another room.
                let owner = entry
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.split('-').nth(1))
                    .filter(|key| {
                        key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
                    .map(|key| registry::key_owner(&registry::directory()?, key))
                    .transpose()?
                    .flatten();
                let Some(owner) = owner else {
                    ensure!(path.is_absolute(), "invalid legacy merge queue room path");
                    return Ok(path.clone());
                };
                RoomId::parse(&owner).context("invalid merge queue room owner")?
            }
        };
        Ok(room_locator::locate(&id, room_locator::Candidates::default())?.room)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    room: EntryRoom,
    id: String,
    pid: u32,
    birth: Option<u64>,
    /// The boot `birth` counts from; entries of older versions do not say it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approved_at: Option<chrono::DateTime<chrono::Utc>>,
    state: EntryState,
    #[serde(default)]
    candidate: Option<Candidate>,
    /// The room branch head the candidate was built on.
    #[serde(default)]
    tested_parent: Option<String>,
    /// Retain the verification status if the process dies after moving the branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unverified: Option<String>,
    /// The sealed job head; recovery checks whether it reached the room branch.
    head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<MergeSource>,
    /// The paths that triggered this entry's one resolution call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resolution: Option<Vec<String>>,
    /// How often another process took this entry over after its holder died.
    #[serde(default)]
    recovered: u32,
    /// The job was in a batch that did not land and was left by itself, so no batch takes it again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    alone: bool,
    /// The part of a failed batch the job is in (#350 slice 6b): it shares a test run only with
    /// jobs that have the same one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    part: Option<String>,
    /// The failed batch the job was taken out of, because the failure pointed to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blamed: Option<Blamed>,
}

/// Why a job was taken out of a failed batch. Its own test run, after the other jobs', decides
/// whether it failed.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Blamed {
    /// The other jobs of the batch.
    batch: Vec<String>,
    /// Their queue entries, by file name. This job waits behind them, see [`Queue::line`].
    after: Vec<String>,
    /// What pointed at the job.
    why: String,
}

impl Blamed {
    /// For the leader and the job's agent, once the job failed its own tests too.
    fn note(&self) -> String {
        let batch: Vec<&str> = self.batch.iter().map(String::as_str).collect();
        format!(
            "Before that, the job failed in a merge batch with {}, where the test output pointed \
             to this job: {}",
            job_list(&batch),
            self.why
        )
    }
}

impl Entry {
    /// Writes the entry's state before the step it names.
    fn mark(
        &mut self,
        path: &Path,
        state: EntryState,
        candidate: Option<&Candidate>,
        parent: Option<&str>,
    ) -> Result<()> {
        self.state = state;
        self.candidate = candidate.cloned();
        self.tested_parent = parent.map(str::to_owned);
        write_entry(path, self)
    }

    /// The branch the job lands on, as a full ref name. Entries of older versions do not say it;
    /// for them it is what the room checkout is on.
    fn target(&self) -> &str {
        self.source
            .as_ref()
            .map_or("HEAD", |source| source.target.as_str())
    }

    fn holder_alive(&self, room: &Path) -> bool {
        let birth = jobs::birth_here(self.birth, self.boot);
        valid_id(&self.id) && jobs::runner_alive(&room.join("jobs"), &self.id, self.pid, birth)
    }
}

fn read_entry(path: &Path) -> Result<Option<Entry>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).with_context(|| {
            format!("invalid merge queue entry {}", path.display())
        })?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn write_entry(path: &Path, entry: &Entry) -> Result<()> {
    atomic_write(path, &serde_json::to_vec_pretty(entry)?)
}

struct Queue {
    dir: PathBuf,
}

struct Turn {
    lock: UnlockOnDrop,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let _ = self.lock.0.set_len(0);
    }
}

impl Queue {
    /// Whether an entry of job `id` of this room is queued, its holder alive or dead.
    fn has_entry(&self, room: &Room, id: &str) -> Result<bool> {
        let room_key = registry::storage_key(&registry::directory()?, room)?;
        let suffix = format!("-{room_key}-{id}.json");
        Ok(self
            .entries()?
            .iter()
            .any(|path| file_name(path).ends_with(&suffix)))
    }

    /// The queue of the room's workspace, next to the workspace lock (same state directory
    /// and key as `Workspace::lock`).
    fn open(room: &Room) -> Result<Self> {
        let directory = state::directory("workspaces")?;
        state::external(&directory, room)?;
        let queue = Self::at(room, &directory)?;
        fs::create_dir_all(&queue.dir)?;
        Ok(queue)
    }

    fn at(room: &Room, directory: &Path) -> Result<Self> {
        let project = roomia_platform::fs::canonicalize(room.workspace())
            .context("could not resolve workspace")?;
        let key = workspace::storage_key(room, &project)?;
        Ok(Self::with_key(directory, &key))
    }

    fn with_key(directory: &Path, key: &str) -> Self {
        Self {
            dir: directory.join(format!("{key}.queue")),
        }
    }

    fn verify_room(&self, room: &Room) -> Result<()> {
        let directory = self.dir.parent().context("merge queue has no parent")?;
        ensure!(
            Self::at(room, directory)?.dir == self.dir,
            "the workspace merge queue changed"
        );
        Ok(())
    }

    fn lock(&self) -> Result<UnlockOnDrop> {
        let file = open_lock(&self.dir.join("queue.lock"))?;
        file.lock_file()?;
        Ok(UnlockOnDrop(file))
    }

    /// The turn to work on the head entry, if no other process holds it.
    fn try_turn(&self) -> Result<Option<Turn>> {
        // Serialize publication with the rename probe so a busy turn identifies its owner.
        let _lock = self.lock()?;
        let Some(lock) = self.try_lock_turn()? else {
            return Ok(None);
        };
        let turn = Turn { lock };
        turn.lock.0.set_len(0)?;
        write!(&turn.lock.0, "{}", process::id())?;
        Ok(Some(turn))
    }

    fn try_lock_turn(&self) -> Result<Option<UnlockOnDrop>> {
        let file = open_lock(&self.dir.join("turn.lock"))?;
        match file.try_lock_file() {
            Ok(()) => Ok(Some(UnlockOnDrop(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn append(&self, room: &Room, entry: &Entry) -> Result<PathBuf> {
        let _lock = self.lock()?;
        self.verify_room(room)?;
        let room_key = registry::storage_key(&registry::directory()?, room)?;
        let counter = self.dir.join("seq");
        let last: u64 = match fs::read_to_string(&counter) {
            Ok(text) => text
                .trim()
                .parse()
                .with_context(|| format!("invalid merge queue counter {}", counter.display()))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        let seq = last
            .checked_add(1)
            .context("merge queue counter overflow")?;
        atomic_write(&counter, seq.to_string().as_bytes())?;
        let path = self
            .dir
            .join(format!("{seq:020}-{room_key}-{}.json", entry.id));
        write_entry(&path, entry)?;
        Ok(path)
    }

    /// Entry files in the order they are worked on: first in, first out, except that a job taken
    /// out of a failed batch ([`Entry::blamed`]) comes right behind the last job of that batch
    /// that is still queued.
    fn line(&self) -> Result<Vec<PathBuf>> {
        let entries = self.entries()?;
        let names: BTreeSet<String> = entries.iter().map(|path| file_name(path)).collect();
        let mut line: Vec<(String, bool, PathBuf)> = entries
            .into_iter()
            .map(|path| {
                let name = file_name(&path);
                let entry = read_entry(&path).ok().flatten();
                match Self::deferred_to(&name, entry.as_ref(), &names) {
                    Some(last) => (last, true, path),
                    None => (name, false, path),
                }
            })
            .collect();
        line.sort();
        Ok(line.into_iter().map(|(_, _, path)| path).collect())
    }

    /// The entry that the one called `name` waits behind in [`Queue::line`], if any.
    fn deferred_to(name: &str, entry: Option<&Entry>, names: &BTreeSet<String>) -> Option<String> {
        entry?
            .blamed
            .as_ref()?
            .after
            .iter()
            .filter(|other| other.as_str() > name && names.contains(other.as_str()))
            .max()
            .cloned()
    }

    /// The first entry of [`Queue::line`], with what it holds if it can be read. It reads entry
    /// files only up to the first that waits behind no other, so a waiting process can poll it.
    fn first(&self) -> Result<Option<(PathBuf, Option<Entry>)>> {
        let entries = self.entries()?;
        let names: BTreeSet<String> = entries.iter().map(|path| file_name(path)).collect();
        // The earliest of the entries seen so far that wait behind a later one.
        let mut deferred: Option<(String, PathBuf, Option<Entry>)> = None;
        for path in entries {
            let name = file_name(&path);
            // No entry from here on can come before it: none sorts ahead of its own name.
            if deferred.as_ref().is_some_and(|(last, ..)| *last < name) {
                break;
            }
            let entry = read_entry(&path).ok().flatten();
            let Some(last) = Self::deferred_to(&name, entry.as_ref(), &names) else {
                return Ok(Some((path, entry)));
            };
            if deferred
                .as_ref()
                .is_none_or(|(best, other, _)| (&last, &path) < (best, other))
            {
                deferred = Some((last, path, entry));
            }
        }
        Ok(deferred.map(|(_, path, entry)| (path, entry)))
    }

    /// Entry files by sequence number. [`Queue::line`] is the order they are worked on.
    fn entries(&self) -> Result<Vec<PathBuf>> {
        let mut entries = Vec::new();
        let directory = match fs::read_dir(&self.dir) {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(entries),
            Err(error) => return Err(error.into()),
        };
        for item in directory {
            let item = item?;
            let name = item.file_name();
            if name.to_str().is_some_and(|name| {
                name.ends_with(".json") && name.starts_with(|c: char| c.is_ascii_digit())
            }) {
                entries.push(item.path());
            }
        }
        entries.sort();
        Ok(entries)
    }

    fn remove(&self, path: &Path) -> Result<()> {
        let _lock = self.lock()?;
        match fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Removes the entry of a waiting job that was cancelled. False while the entry says that a
    /// batch is landing the job: it stays until the batch has landed or put it back. Like
    /// [`Queue::rewrite`] under the queue lock, so the batch cannot pass that point meanwhile.
    fn withdraw(&self, path: &Path) -> Result<bool> {
        let _lock = self.lock()?;
        if let Ok(Some(entry)) = read_entry(path)
            && entry.state == EntryState::Landing
        {
            return Ok(false);
        }
        match fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(true),
        }
    }

    /// Saves what `change` makes of another process's entry, unless the entry is gone or cannot
    /// be read, or `change` returns false. Returns whether it was saved. The queue lock keeps an
    /// entry its own process removes meanwhile from coming back.
    fn rewrite(&self, path: &Path, change: impl FnOnce(&mut Entry) -> bool) -> Result<bool> {
        let _lock = self.lock()?;
        let Ok(Some(mut entry)) = read_entry(path) else {
            return Ok(false);
        };
        if !change(&mut entry) {
            return Ok(false);
        }
        write_entry(path, &entry)?;
        Ok(true)
    }
}

/// Fences appending and acquiring the turn for the duration of a managed move. The same
/// directory and lock inodes will be used when the workspace is opened at its new path.
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn guard_rename(base: &Path, key: &str) -> Result<(UnlockOnDrop, UnlockOnDrop)> {
    let directory = base.join("workspaces");
    fs::create_dir_all(&directory)?;
    let queue = Queue::with_key(&roomia_platform::fs::canonicalize(&directory)?, key);
    fs::create_dir_all(&queue.dir)?;
    ensure!(
        roomia_platform::fs::canonicalize(&queue.dir)? == queue.dir,
        "invalid merge queue directory {}",
        queue.dir.display()
    );
    let gate = open_lock(&queue.dir.join("queue.lock"))?;
    gate.try_lock_file()
        .context("the merge queue is updating its FIFO")?;
    let gate = UnlockOnDrop(gate);
    if let Some(turn) = queue.try_lock_turn()? {
        return Ok((turn, gate));
    }
    let pid = fs::read_to_string(queue.dir.join("turn.lock"))?
        .parse::<u32>()
        .ok()
        .or_else(|| {
            // Older turn holders only recorded ownership on the active entry.
            queue.entries().ok()?.iter().find_map(|path| {
                let entry = read_entry(path).ok()??;
                (entry.pid != 0 && entry.state != EntryState::Queued).then_some(entry.pid)
            })
        });
    if let Some(pid) = pid {
        bail!("rename deferred while merge queue process PID {pid} holds the landing turn");
    }
    bail!(
        "rename deferred while the merge queue landing turn is held at {}",
        queue.dir.display()
    );
}

/// Upgrade path records while the FIFO is frozen, keeping their filenames and all other fields.
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn prepare_rename<'a>(
    base: &Path,
    workspace_key: &str,
    locations: impl Iterator<Item = &'a room_locator::RoomLocation>,
) -> Result<Vec<room_locator::journal::FileEdit>> {
    use room_locator::journal::FileEdit;

    let locations: std::collections::BTreeMap<_, _> = locations
        .map(|location| (location.recorded_room.as_path(), location))
        .collect();
    let directory = roomia_platform::fs::canonicalize(base.join("workspaces"))?;
    let queue = Queue::with_key(&directory, workspace_key);
    let batch = batch::path(&queue);
    ensure!(
        !batch.try_exists()?,
        "rename deferred: the merge batch in {} was interrupted, and the next merge in this \
         workspace has to recover it first",
        batch.display()
    );
    let mut edits = Vec::new();
    for path in queue.entries()? {
        let before = FileEdit::read(&path)?;
        let mut record: Value = serde_json::from_slice(&before)
            .with_context(|| format!("reading merge queue entry {}", path.display()))?;
        if let EntryRoom::Legacy(room) = serde_json::from_value(record["room"].clone())?
            && let Some(location) = locations.get(room.as_path())
        {
            record["room"] = serde_json::to_value(&location.id)?;
            edits.push(FileEdit::new(
                location,
                &path,
                &before,
                serde_json::to_vec_pretty(&record)?,
            )?);
        }
    }
    Ok(edits)
}

/// Removes the entry however processing ends (a crash leaves it for recovery).
struct EntryGuard<'a> {
    queue: &'a Queue,
    path: PathBuf,
}

impl Drop for EntryGuard<'_> {
    fn drop(&mut self) {
        let _ = self.queue.remove(&self.path);
    }
}

fn open_lock(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    roomia_platform::fs::open_nofollow(path, &mut options)
}

fn project_head(room: &Room) -> Result<String> {
    let project = roomia_platform::fs::canonicalize(room.workspace())?;
    git_text(&project, &["rev-parse", "--verify", "HEAD^{commit}"])
}

/// The job's sealed head changes nothing against the room branch: its tree equals the tree at
/// the merge base with the room checkout's HEAD (also true when the head is already on it).
pub fn adds_nothing(room: &Room, id: &str) -> Result<bool> {
    let pending = PendingMerge::load(room, id)?;
    let path = pending.worktree.path.as_path();
    let room_head = project_head(room)?;
    let base = git_text(path, &["merge-base", &room_head, &pending.head])?;
    Ok(git_text(path, &["rev-parse", &format!("{base}^{{tree}}")])?
        == git_text(path, &["rev-parse", &format!("{}^{{tree}}", pending.head)])?)
}

/// The queue is landing the job, or a dead process moved the room branch and no recovery has
/// recorded it yet. A cancel, a close and a dismissal ask this under the jobs lock, which the
/// `Landing` mark is also written under.
///
/// While someone has the turn, a `Landing` entry counts whoever queued it: the process that lands a
/// batch has it, and so has the Git command of a killed one, which still moves the branch.
pub(crate) fn is_landing(room: &Room, id: &str) -> Result<bool> {
    let queue = Queue::open(room)?;
    let room_key = registry::storage_key(&registry::directory()?, room)?;
    let suffix = format!("-{room_key}-{id}.json");
    for path in queue.entries()? {
        if !file_name(&path).ends_with(&suffix) {
            continue;
        }
        let Ok(Some(entry)) = read_entry(&path) else {
            continue;
        };
        let reached = |commit: &str| on_branch(room, entry.target(), commit).unwrap_or(false);
        if entry.state == EntryState::Landing
            && (entry.holder_alive(room.path())
                // Without the queue lock, which a folder rename holds while it reads the jobs.
                || queue.try_lock_turn()?.is_none()
                || entry
                    .candidate
                    .as_ref()
                    .and_then(Candidate::commit)
                    .is_some_and(reached))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `branch`, a full ref name, holds `commit`. The room checkout's `HEAD` says nothing about
/// a landing: it can be detached or on another branch.
fn on_branch(room: &Room, branch: &str, commit: &str) -> Result<bool> {
    let project = roomia_platform::fs::canonicalize(room.workspace())?;
    branch_holds(&project, branch, commit)
}

/// [`on_branch`] in the canonical `project`. An error is never an answer: taking it for a no could
/// land work twice.
fn branch_holds(project: &Path, branch: &str, commit: &str) -> Result<bool> {
    let output = git(project)
        .args(["cat-file", "-e", commit])
        .output()
        .context("could not run git")?;
    match output.status.code() {
        Some(0) => {}
        // A commit the project does not have cannot be on its branch.
        Some(1) => return Ok(false),
        _ => bail!(
            "git cat-file failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
    let tip = format!("{branch}^{{commit}}");
    let tip = git_text(project, &["rev-parse", "--verify", &tip])?;
    workspace::is_ancestor(project, commit, &tip)
}

fn abort_conflict(path: &Path, head: &str, parent: &str) -> Result<()> {
    if git_text(path, &["rev-parse", "--verify", "MERGE_HEAD"])
        .as_deref()
        .ok()
        == Some(parent)
        && git_text(path, &["rev-parse", "HEAD"]).as_deref().ok() == Some(head)
    {
        git_text(path, &["merge", "--abort"])?;
    }
    Ok(())
}

fn unmerged_paths(path: &Path) -> Result<BTreeSet<PathBuf>> {
    let output = git(path).args(["ls-files", "-u", "-z"]).output()?;
    ensure!(output.status.success(), "could not read the unmerged index");
    Ok(output
        .stdout
        .split(|&byte| byte == 0)
        .filter_map(|entry| entry.splitn(2, |&byte| byte == b'\t').nth(1))
        .map(|path| roomia_platform::fs::path_from_bytes(path).into_owned())
        .collect())
}

fn has_merge_markers(path: &Path) -> bool {
    if !fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    let Ok(file) = platform::os::fs::open_nofollow(path, OpenOptions::new().read(true)) else {
        return false;
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .any(|line| {
            line.strip_suffix(" HEAD")
                .is_some_and(|prefix| !prefix.is_empty() && prefix.bytes().all(|byte| byte == b'<'))
        })
}

fn ensure_no_conflict_markers(path: &Path) -> Result<()> {
    let output = git(path)
        .env("LC_ALL", "C")
        .args(["diff", "--cached", "--check", "--"])
        .output()
        .context("could not check the resolution for conflict markers")?;
    let markers: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.ends_with(": leftover conflict marker"))
        .map(str::to_owned)
        .collect();
    ensure!(
        markers.is_empty(),
        "conflict markers remain in the proposed resolution: {}",
        markers.join(", ")
    );
    ensure!(
        output
            .status
            .code()
            .is_some_and(|code| matches!(code, 0 | 2)),
        "could not check the resolution for conflict markers: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

fn git_text(path: &Path, args: &[&str]) -> Result<String> {
    let output = git(path).args(args).output().context("could not run git")?;
    ensure!(
        output.status.success(),
        "git {} failed: {}",
        args.first().unwrap_or(&""),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

/// Git with hooks, fsmonitor and inherited Git variables off, naming roomia's own folders.
fn git(path: &Path) -> Command {
    workspace::git_command(path)
}

/// The saved record of a batch (#350): several queued jobs that one merge commit lands together.
///
/// The process that holds the turn owns the batch. Each member keeps its queue entry until its
/// landing is recorded, and the record is saved before anything it describes can happen. So a
/// record found with the turn free belongs to an owner that stopped, and [`recover`] can tell from
/// it and from Git whether the batch landed.
mod batch {
    use super::*;

    /// The record's name in the queue directory. [`Queue::entries`] takes only names that start
    /// with a digit, so it is never read as an entry.
    const FILE: &str = "batch.json";
    const VERSION: u32 = 1;
    /// The most jobs one batch holds.
    pub(super) const MAX_MEMBERS: usize = 4;

    /// What a batch that did not land leaves on the entry of one of its jobs. The default is a
    /// job that merges alone from then on.
    #[derive(Clone, Default)]
    struct Mark {
        part: Option<String>,
        blamed: Option<Blamed>,
    }

    /// How far a batch got. Each one is saved before the work it names, except `Landed`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub(super) enum Stage {
        /// The members are chosen; the candidate is not known yet.
        Building,
        /// The tests run on the candidate.
        Testing,
        /// The tests ended well and the room branch may move to the candidate at any time.
        Landing,
        /// The room branch holds the candidate; the members' outcomes are being recorded.
        Landed,
    }

    impl Stage {
        fn as_str(self) -> &'static str {
            match self {
                Self::Building => "building",
                Self::Testing => "testing",
                Self::Landing => "landing",
                Self::Landed => "landed",
            }
        }
    }

    /// One job of a batch, as it was queued.
    #[derive(Clone, Debug, Serialize, Deserialize)]
    pub(super) struct Member {
        /// The file name of its queue entry.
        entry: String,
        room: EntryRoom,
        id: String,
        /// The sealed job head.
        head: String,
        /// When the leader approved it; `None` for a job that was queued without a review.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approved_at: Option<chrono::DateTime<Utc>>,
        /// The jobs it started from. Their work was on the room branch when it was queued.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        parents: Vec<Parent>,
        source: MergeSource,
        /// Its landing is on the job record.
        #[serde(default)]
        recorded: bool,
    }

    impl Member {
        /// The job of the queue entry at `path`, with its checkout sealed in `pending`.
        pub(super) fn new(path: &Path, entry: &Entry, pending: &PendingMerge) -> Result<Self> {
            ensure!(
                pending.worktree.id() == entry.id && pending.head == entry.head,
                "the commit of job {} changed after it was queued",
                entry.id
            );
            Ok(Self {
                entry: file_name(path),
                room: entry.room.clone(),
                id: entry.id.clone(),
                head: entry.head.clone(),
                approved_at: entry.approved_at,
                parents: pending.worktree.parents().to_vec(),
                source: pending.worktree.merge_source(),
                recorded: false,
            })
        }

        fn open_room(&self, queue: &Queue) -> Result<Room> {
            Room::open(self.room.path(&queue.dir.join(&self.entry))?)
        }

        /// Refuses a job that may no longer land as it was queued. Called under its jobs lock.
        fn ensure_wanted(&self, room: &Room, jobs: &Jobs) -> Result<()> {
            let id = &self.id;
            ensure!(
                !jobs::cancelled_record(room.path(), id) && !jobs::closed_record(room.path(), id),
                "job {id} was cancelled or closed after it was queued"
            );
            ensure!(
                !jobs.waiting_for_review(id) && jobs.review_approved_at(id) == self.approved_at,
                "the approval of job {id} changed after it was queued"
            );
            Ok(())
        }
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    struct Record {
        version: u32,
        /// The process that owns the batch.
        pid: u32,
        birth: Option<u64>,
        stage: Stage,
        /// The branch the batch lands on, as a full ref name.
        target: String,
        /// The room head the batch is built on.
        parent: String,
        /// The merge commit that holds every member's head, from `testing` on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        candidate: Option<String>,
        /// Why no tests ran on the candidate, when it lands without them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unverified: Option<String>,
        members: Vec<Member>,
    }

    impl Record {
        /// Refuses a record this version cannot act on, also before it is written.
        fn check(&self) -> Result<()> {
            ensure!(
                self.version == VERSION,
                "it has version {}, and this roomia reads version {VERSION}",
                self.version
            );
            ensure!(
                (2..=MAX_MEMBERS).contains(&self.members.len()),
                "a batch holds 2 to {MAX_MEMBERS} jobs, not {}",
                self.members.len()
            );
            ensure!(
                self.target.starts_with("refs/heads/")
                    && workspace::is_commit_id(&self.parent)
                    && self
                        .candidate
                        .as_deref()
                        .is_none_or(workspace::is_commit_id),
                "its branch or one of its commits is not valid"
            );
            ensure!(
                self.candidate.is_none() == (self.stage == Stage::Building),
                "its candidate does not fit stage {}",
                self.stage.as_str()
            );
            // The name of an entry after its sequence number: the room key and the job.
            let job = |member: &Member| {
                member
                    .entry
                    .split_once('-')
                    .map(|(_, job)| job.to_owned())
                    .unwrap_or_default()
            };
            for (index, member) in self.members.iter().enumerate() {
                ensure!(
                    valid_id(&member.id)
                        && member.entry.starts_with(|c: char| c.is_ascii_digit())
                        && member.entry.ends_with(&format!("-{}.json", member.id))
                        && !member.entry.contains(['/', '\\'])
                        && workspace::is_commit_id(&member.head)
                        && member.source.target == self.target
                        && (!member.recorded || self.stage == Stage::Landed),
                    "its job number {} is not valid",
                    index + 1
                );
                ensure!(
                    self.members[..index]
                        .iter()
                        .all(|other| job(other) != job(member)),
                    "job {} is in it twice",
                    member.id
                );
            }
            Ok(())
        }

        /// Whether the target branch holds the candidate, see [`branch_holds`].
        fn on_target(&self, project: &Path) -> Result<bool> {
            match &self.candidate {
                Some(candidate) => branch_holds(project, &self.target, candidate),
                None => Ok(false),
            }
        }

        /// Moves the member's queue entry to `state`, with the batch's candidate. False when the
        /// entry is gone or holds another commit.
        fn mark(&self, queue: &Queue, member: &Member, state: EntryState) -> Result<bool> {
            queue.rewrite(&queue.dir.join(&member.entry), |entry| {
                if entry.head != member.head {
                    return false;
                }
                entry.state = state;
                entry.candidate = self.candidate.clone().map(Candidate::Merge);
                entry.tested_parent = Some(self.parent.clone());
                entry.unverified.clone_from(&self.unverified);
                true
            })
        }

        /// Marks that let every member merge alone.
        fn all_alone(&self) -> Vec<Mark> {
            vec![Mark::default(); self.members.len()]
        }

        /// Makes every member an ordinary waiting entry again, with its mark of `marks`. One
        /// whose entry is gone stays out: its own process has ended that merge and recorded how.
        fn put_back(&self, queue: &Queue, why: &str, marks: &[Mark]) -> Result<()> {
            for (member, mark) in self.members.iter().zip(marks) {
                let alone = mark.part.is_none();
                let back = queue.rewrite(&queue.dir.join(&member.entry), |entry| {
                    entry.state = EntryState::Queued;
                    entry.candidate = None;
                    entry.tested_parent = None;
                    entry.unverified = None;
                    entry.alone |= alone;
                    entry.part.clone_from(&mark.part);
                    // One an interrupted split already wrote stays: it is still true.
                    if mark.blamed.is_some() {
                        entry.blamed.clone_from(&mark.blamed);
                    }
                    true
                })?;
                if back && let Ok(room) = member.open_room(queue) {
                    let log = MergeLog::new(&room, &member.id);
                    let next = if alone {
                        "to be merged alone".to_owned()
                    } else {
                        let with: Vec<&str> = self
                            .members
                            .iter()
                            .zip(marks)
                            .filter(|(other, theirs)| {
                                theirs.part == mark.part && other.entry != member.entry
                            })
                            .map(|(other, _)| other.id.as_str())
                            .collect();
                        format!("to be tested again with {}", job_list(&with))
                    };
                    log.line(format!("{why}; nothing landed, back in the queue {next}"));
                    let jobs = Jobs::new(&room);
                    // The entry goes with this merge; a fix round or a retry queues a new one.
                    if alone && let Err(error) = jobs.merge_alone(&member.id) {
                        log.line(format!(
                            "could not note on the job that it merges alone: {error:#}"
                        ));
                    }
                    // A job without a record has no phase.
                    let _ = jobs.set_phase(&member.id, "queued");
                }
            }
            Ok(())
        }

        /// Marks a member of a landed batch done on its job record and removes its checkout.
        /// Running it again after a crash changes nothing that was recorded.
        fn record_landing(&self, queue: &Queue, member: &Member) -> Result<()> {
            // Without its room there is nobody to report to.
            let Ok(room) = member.open_room(queue) else {
                return Ok(());
            };
            let id = &member.id;
            let jobs = Jobs::new(&room);
            if jobs
                .finished_landing(id)
                .is_some_and(|done| done.to == self.candidate)
            {
                return Ok(());
            }
            let log = MergeLog::new(&room, id);
            log.line(format!(
                "the queue process {} died after it landed this job in a batch; recovering",
                self.pid
            ));
            let mut outcome = landed_before_death(self.unverified.as_deref());
            outcome.head = Some(member.head.clone());
            outcome.source = Some(member.source.clone());
            if self.unverified.is_none() {
                outcome.tested.clone_from(&self.candidate);
            }
            outcome.from = Some(self.parent.clone());
            outcome.to.clone_from(&self.candidate);
            outcome.batch = self
                .members
                .iter()
                .filter(|other| other.entry != member.entry)
                .map(|other| other.id.clone())
                .collect();
            outcome.log = Some(log.path.clone());
            match Worktree::load(&room, id) {
                Ok(worktree) => {
                    clean_up_landed(&room, &worktree, id, &log, &member.head, &mut outcome);
                }
                Err(error) => {
                    outcome.warning = Some(format!("could not remove the job worktree: {error:#}"));
                }
            }
            log.line(format!("recovered outcome: {}", outcome.state.as_str()));
            if let Err(error) = jobs.record_merge(id, outcome.to_value()) {
                log.line(format!(
                    "could not record the outcome on the job: {error:#}"
                ));
                // A job whose record was deleted has nothing left to mark.
                ensure!(
                    !jobs.path(id, "json")?.try_exists()?,
                    "job {id} landed in a merge batch, but that could not be recorded: {error:#}. \
                     The batch record {} is kept, and the next merge tries again",
                    path(queue).display()
                );
            }
            workspace::build_cache::release(&room, id);
            Ok(())
        }
    }

    pub(super) fn path(queue: &Queue) -> PathBuf {
        queue.dir.join(FILE)
    }

    fn read(queue: &Queue) -> Result<Option<Record>> {
        let path = path(queue);
        let parse = |bytes: Vec<u8>| -> Result<Record> {
            let record: Record = serde_json::from_slice(&bytes)?;
            record.check()?;
            Ok(record)
        };
        let record = match fs::read(&path) {
            Ok(bytes) => parse(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => Err(error.into()),
        };
        record.map(Some).with_context(|| {
            format!(
                "the merge queue is stopped: its batch record {} cannot be read, so roomia cannot \
                 tell whether the jobs in it landed. This merge tested and landed nothing. Look \
                 for those jobs in `git log` of the room branch, move the file away, then run \
                 `roomia merge retry` for each job that did not land",
                path.display()
            )
        })
    }

    fn write(queue: &Queue, record: &Record) -> Result<()> {
        record.check().context("invalid merge batch")?;
        atomic_write(&path(queue), &serde_json::to_vec_pretty(record)?)
    }

    fn remove(queue: &Queue) -> Result<()> {
        match fs::remove_file(path(queue)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Finishes the batch an earlier turn holder left behind, if there is one: every member ends
    /// either landed and marked done, or as an ordinary queue entry. It runs no tests and moves
    /// no branch. An error leaves the record as it is and stops the merge that called this.
    pub(super) fn recover(queue: &Queue, _turn: &Turn, room: &Room) -> Result<()> {
        let Some(mut record) = read(queue)? else {
            return Ok(());
        };
        let project = roomia_platform::fs::canonicalize(room.workspace())?;
        let landed = match record.stage {
            Stage::Building | Stage::Testing => false,
            Stage::Landed if record.members.iter().all(|member| member.recorded) => true,
            Stage::Landing | Stage::Landed => record.on_target(&project).with_context(|| {
                format!(
                    "the merge queue is stopped: Git cannot tell whether the batch in {} landed",
                    path(queue).display()
                )
            })?,
        };
        if !landed {
            ensure!(
                record.stage != Stage::Landed,
                "the merge queue is stopped: the batch record {} says that {} was at commit {}, \
                 which is no longer on it. Bring that commit back, or move the file away and run \
                 `roomia merge retry` for each job that should land again",
                path(queue).display(),
                record.target,
                record.candidate.as_deref().unwrap_or_default()
            );
            let why = format!(
                "the queue process {} died with this job in a batch in stage {}",
                record.pid,
                record.stage.as_str()
            );
            // Also when the owner died while it split the batch: some entries may be marked already.
            record.put_back(queue, &why, &record.all_alone())?;
            return remove(queue);
        }
        if record.stage == Stage::Landing {
            record.stage = Stage::Landed;
            write(queue, &record)?;
        }
        for index in 0..record.members.len() {
            if !record.members[index].recorded {
                record.record_landing(queue, &record.members[index])?;
                record.members[index].recorded = true;
                write(queue, &record)?;
            }
            queue.remove(&queue.dir.join(&record.members[index].entry))?;
        }
        remove(queue)
    }

    /// A batch this process works on. Dropping it leaves the record for [`recover`], like a crash.
    pub(super) struct Batch<'a> {
        queue: &'a Queue,
        /// Held as long as the batch, so that no other process recovers it meanwhile.
        _turn: &'a Turn,
        project: PathBuf,
        record: Record,
    }

    impl<'a> Batch<'a> {
        /// Saves a new batch of `members`, to be built on the room head `parent`.
        pub(super) fn create(
            room: &Room,
            queue: &'a Queue,
            turn: &'a Turn,
            parent: &str,
            members: Vec<Member>,
        ) -> Result<Self> {
            queue.verify_room(room)?;
            ensure!(
                read(queue)?.is_none(),
                "the merge queue already has a batch in {}",
                path(queue).display()
            );
            let project = roomia_platform::fs::canonicalize(room.workspace())?;
            for member in &members {
                for work in &member.parents {
                    ensure!(
                        workspace::holds_job_work(&project, &work.base, &work.commit, parent)?
                            .is_some(),
                        "job {} started from job {}, whose work is not on the room branch",
                        member.id,
                        work.job
                    );
                }
            }
            let target = members
                .first()
                .map(|member| member.source.target.clone())
                .unwrap_or_default();
            let pid = process::id();
            let record = Record {
                version: VERSION,
                pid,
                birth: jobs::process_birth(pid),
                stage: Stage::Building,
                target,
                parent: parent.to_owned(),
                candidate: None,
                unverified: None,
                members,
            };
            write(queue, &record)?;
            Ok(Self {
                queue,
                _turn: turn,
                project,
                record,
            })
        }

        /// Call before the tests run on `candidate`, which must hold the batch's room head and
        /// the sealed head of every member.
        pub(super) fn start_tests(&mut self, candidate: &str) -> Result<()> {
            self.ensure_stage(Stage::Building)?;
            let heads = self.record.members.iter().map(|member| &member.head);
            for commit in std::iter::once(&self.record.parent).chain(heads) {
                ensure!(
                    workspace::is_ancestor(&self.project, commit, candidate)?,
                    "the batch candidate {candidate} does not hold commit {commit}"
                );
            }
            let mut next = self.record.clone();
            next.stage = Stage::Testing;
            next.candidate = Some(candidate.to_owned());
            self.save(next)?;
            for member in &self.record.members {
                ensure!(
                    self.record.mark(self.queue, member, EntryState::Testing)?,
                    "job {} left the merge queue",
                    member.id
                );
            }
            Ok(())
        }

        /// Call once the tests passed on the candidate, or with the reason why none ran, and
        /// before the room branch moves. Fails when a member was cancelled or closed, left the
        /// queue or lost its approval; the batch must then be closed. Afterwards a cancel and
        /// `merge close` refuse the members (see [`is_landing`]).
        pub(super) fn start_landing(&mut self, unverified: Option<&str>) -> Result<()> {
            self.ensure_stage(Stage::Testing)?;
            let mut next = self.record.clone();
            next.stage = Stage::Landing;
            next.unverified = unverified.map(str::to_owned);
            self.save(next)?;
            for member in &self.record.members {
                let room = member.open_room(self.queue)?;
                let jobs = Jobs::new(&room);
                // As in `run_entry`: a cancel or `merge close` either sees the mark or came first.
                jobs.locked(|| {
                    member.ensure_wanted(&room, &jobs)?;
                    ensure!(
                        self.record.mark(self.queue, member, EntryState::Landing)?,
                        "job {} left the merge queue",
                        member.id
                    );
                    Ok(())
                })?;
            }
            Ok(())
        }

        /// Call after the room branch moved to the candidate, before any outcome is recorded.
        pub(super) fn landed(&mut self) -> Result<()> {
            self.ensure_stage(Stage::Landing)?;
            ensure!(
                self.record.on_target(&self.project)?,
                "{} does not hold the batch candidate",
                self.record.target
            );
            let mut next = self.record.clone();
            next.stage = Stage::Landed;
            self.save(next)
        }

        /// Call after the outcome of the member with the queue entry at `entry` is on its job
        /// record. Removes the entry.
        pub(super) fn settle(&mut self, entry: &Path) -> Result<()> {
            self.ensure_stage(Stage::Landed)?;
            let name = file_name(entry);
            let mut next = self.record.clone();
            next.members
                .iter_mut()
                .find(|member| member.entry == name)
                .with_context(|| format!("{name} is not in the batch"))?
                .recorded = true;
            self.save(next)?;
            self.queue.remove(entry)
        }

        /// Ends the batch: after a landing once every member is settled, else by putting the
        /// members back as ordinary entries. On an error the record stays for [`recover`].
        pub(super) fn close(self) -> Result<()> {
            if self.record.stage == Stage::Landed {
                ensure!(
                    self.record.members.iter().all(|member| member.recorded),
                    "the batch landed, but not every job in it is recorded"
                );
            } else {
                ensure!(
                    self.record.stage != Stage::Landing || !self.record.on_target(&self.project)?,
                    "the batch landed; its jobs cannot go back to the queue"
                );
                let why = format!(
                    "the batch with this job ended in stage {}",
                    self.record.stage.as_str()
                );
                self.record
                    .put_back(self.queue, &why, &self.record.all_alone())?;
            }
            remove(self.queue)
        }

        /// Ends a batch whose tests failed. The member `culprit` names, by its position and with
        /// what points at it, is tested by itself behind the others, which stay together. Without
        /// a name the first half stays together and so does the second. A job left by itself
        /// merges alone, so every split leads to smaller test runs. When this fails or the
        /// process dies in it, the record is still there and [`recover`] lets each job merge
        /// alone.
        pub(super) fn split(self, culprit: Option<(usize, String)>) -> Result<()> {
            self.ensure_stage(Stage::Testing)?;
            let members = &self.record.members;
            let named = culprit.as_ref().map(|(index, _)| *index);
            let half = members.len().div_ceil(2);
            let second = |index: usize| named.map_or(index >= half, |named| index == named);
            let candidate = self.record.candidate.as_deref().unwrap_or_default();
            let mut marks = self.record.all_alone();
            for (index, mark) in marks.iter_mut().enumerate() {
                let part = second(index);
                let size = (0..members.len())
                    .filter(|other| second(*other) == part)
                    .count();
                if size > 1 {
                    // The failed commit makes the name new, so nobody else can have it.
                    mark.part = Some(format!("{candidate}/{}", if part { 2 } else { 1 }));
                }
            }
            if let Some((index, why)) = culprit {
                let others = || {
                    members
                        .iter()
                        .enumerate()
                        .filter(move |(other, _)| *other != index)
                        .map(|(_, member)| member)
                };
                let mark = marks
                    .get_mut(index)
                    .context("the named job is not in the batch")?;
                mark.blamed = Some(Blamed {
                    batch: others().map(|member| member.id.clone()).collect(),
                    after: others().map(|member| member.entry.clone()).collect(),
                    why,
                });
            }
            let why = "the tests of the batch with this job failed";
            self.record.put_back(self.queue, why, &marks)?;
            remove(self.queue)
        }

        fn ensure_stage(&self, stage: Stage) -> Result<()> {
            ensure!(
                self.record.stage == stage,
                "the batch is in stage {}, not {}",
                self.record.stage.as_str(),
                stage.as_str()
            );
            Ok(())
        }

        fn save(&mut self, next: Record) -> Result<()> {
            write(self.queue, &next)?;
            self.record = next;
            Ok(())
        }
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use nix::{
        sys::{
            signal::{Signal, kill, killpg},
            wait::{WaitPidFlag, WaitStatus, waitpid},
        },
        unistd::{ForkResult, Pid, fork},
    };

    use super::*;
    use crate::{adapter::Config, workspace::Holds};
    use std::time::Instant;

    const FLOOR: u64 = test_runner::GATE_MEM_FLOOR;
    const SEC: Duration = Duration::from_secs(1);

    /// The short cut a waiting job polls with agrees with the full order, for every way four
    /// entries can wait behind one another, readable or not.
    #[test]
    fn the_first_entry_is_the_first_of_the_line() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let queue = Queue::with_key(dir.path(), "key");
        fs::create_dir_all(&queue.dir)?;
        assert!(queue.first()?.is_none());
        let names: Vec<String> = (1..=4)
            .map(|seq| format!("{seq:020}-room-job{seq}.json"))
            .collect();
        // Three bits for each entry: which of the other three it waits behind.
        for mask in 0..1_u32 << 12 {
            for (index, name) in names.iter().enumerate() {
                let after: Vec<&String> = names
                    .iter()
                    .filter(|other| *other != name)
                    .enumerate()
                    .filter(|(bit, _)| mask & (1 << (index * 3 + bit)) != 0)
                    .map(|(_, other)| other)
                    .collect();
                let mut entry = json!({
                    "room": "/room",
                    "id": format!("job{}", index + 1),
                    "pid": 1,
                    "birth": null,
                    "state": "queued",
                    "head": "head",
                });
                if !after.is_empty() {
                    entry["blamed"] = json!({"batch": [], "after": after, "why": ""});
                }
                fs::write(queue.dir.join(name), serde_json::to_vec(&entry)?)?;
            }
            let first = queue.first()?.map(|(path, _)| path);
            assert_eq!(first.as_ref(), queue.line()?.first(), "mask {mask:#x}");
        }
        fs::write(queue.dir.join(&names[0]), "not an entry")?;
        let first = queue.first()?.context("no first entry")?;
        assert_eq!(first.0, queue.dir.join(&names[0]));
        assert!(first.1.is_none());
        Ok(())
    }

    #[test]
    fn a_gate_is_held_only_for_low_memory_beside_another_gate() {
        let max = MEM_HOLD_MAX;
        // Low memory and another gate running: hold.
        assert!(hold_gate(Some(FLOOR - 1), FLOOR, 1, SEC, max));
        assert!(hold_gate(Some(0), FLOOR, 3, SEC, max));
        // Never the only running gate.
        assert!(!hold_gate(Some(0), FLOOR, 0, SEC, max));
        // Enough memory, exactly the floor, or unknown memory never holds.
        assert!(!hold_gate(Some(FLOOR), FLOOR, 2, SEC, max));
        assert!(!hold_gate(Some(FLOOR * 4), FLOOR, 2, SEC, max));
        assert!(!hold_gate(None, FLOOR, 2, SEC, max));
    }

    #[test]
    fn a_held_gate_starts_anyway_after_the_longest_wait() {
        let max = MEM_HOLD_MAX;
        assert!(hold_gate(Some(0), FLOOR, 1, max - SEC, max));
        assert!(!hold_gate(Some(0), FLOOR, 1, max, max));
        assert!(!hold_gate(Some(0), FLOOR, 1, max + SEC, max));
    }

    fn run_of(killed: bool, timed_out: bool, low_memory: bool) -> TestOutcome {
        let state = if timed_out {
            TestState::TimedOut
        } else {
            TestState::Failed
        };
        TestOutcome {
            state,
            counts: None,
            excerpt: String::new(),
            reason: None,
            commands: vec![test_runner::TestCommandOutcome {
                folder: PathBuf::new(),
                command: "cargo test".into(),
                state,
                status: None,
                timed_out,
                killed,
                low_memory,
                retried: false,
                first_failure: None,
                excerpt: String::new(),
                counts: None,
            }],
            covered: Vec::new(),
        }
    }

    #[test]
    fn a_kill_or_timeout_under_low_memory_blocks_as_out_of_memory() {
        for (killed, timed_out) in [(true, false), (false, true)] {
            let reason = out_of_memory_reason(&run_of(killed, timed_out, true), "abc12")
                .expect("out of memory");
            assert!(
                reason.starts_with(
                    "out of memory while the gate ran; retry with roomia merge retry abc12"
                ),
                "{reason}"
            );
            assert!(!reason.contains("signal"), "{reason}");
        }
    }

    #[test]
    fn a_kill_or_timeout_with_enough_memory_or_a_plain_failure_keeps_its_wording() {
        assert_eq!(
            out_of_memory_reason(&run_of(true, false, false), "abc12"),
            None
        );
        assert_eq!(
            out_of_memory_reason(&run_of(false, true, false), "abc12"),
            None
        );
        // Low memory alone, without a kill or timeout, is not an out-of-memory block.
        assert_eq!(
            out_of_memory_reason(&run_of(false, false, true), "abc12"),
            None
        );
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        dir: PathBuf,
        project: PathBuf,
        room: Room,
        base: String,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let dir = roomia_platform::fs::canonicalize(temp.path())?;
            let project = dir.join("project");
            fs::create_dir(&project)?;
            git(&project, &["init", "-q", "-b", "main"])?;
            let base = commit(&project, "seed", "seed\n")?;
            // The room lives untracked in the project, as in the workspace tests.
            let room = Room::init(&project)?;
            trust::set(&project, true)?;
            let fixture = Self {
                _temp: temp,
                dir,
                project,
                room,
                base,
            };
            fixture.config("")?;
            Ok(fixture)
        }

        /// Writes room.toml. The tests predate the `leader` review default, so a config that
        /// leaves `[merge] review` out gets `none`; tests of the review ask for it explicitly.
        fn config(&self, text: &str) -> Result<()> {
            let mut table: toml::Table = toml::from_str(text)?;
            let merge = table
                .entry("merge")
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
                .expect("[merge] is a table");
            merge
                .entry("review")
                .or_insert_with(|| toml::Value::String("none".into()));
            // Every test command here ends in seconds. The 600 s production default equals the
            // gate's per-test timeout, so a command whose output pipe never reaches end of file
            // (see `bound_forked_child`) would outlive the gate and leave no message. A test that
            // sets its own `test_timeout` keeps it.
            merge
                .entry("test_timeout")
                .or_insert_with(|| toml::Value::String("120s".into()));
            fs::write(self.room.path().join("room.toml"), toml::to_string(&table)?)?;
            Ok(())
        }

        fn pending(&self, id: &str, file: &str, content: &str) -> Result<PendingMerge> {
            let worktree = Worktree::create(&self.room, id)?;
            commit(&worktree.path, file, content)?;
            let head = worktree.seal(id, &[])?;
            Ok(PendingMerge::new(worktree, head))
        }

        fn process(&self, id: &str, pending: PendingMerge) -> MergeOutcome {
            process(&self.room, &Jobs::new(&self.room), id, pending)
        }

        fn head(&self) -> Result<String> {
            git(&self.project, &["rev-parse", "HEAD"])
        }

        fn landed(&self, head: &str) -> Result<bool> {
            on_branch(&self.room, "refs/heads/main", head)
        }

        /// Turns `[merge] batch` on, and leaves the other settings as they are.
        fn batch_on(&self) -> Result<()> {
            let path = self.room.path().join("room.toml");
            let mut table: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
            table["merge"]
                .as_table_mut()
                .context("[merge] is a table")?
                .insert("batch".into(), toml::Value::Boolean(true));
            Ok(fs::write(path, toml::to_string(&table)?)?)
        }

        fn log(&self, id: &str) -> Result<String> {
            Ok(fs::read_to_string(
                self.room
                    .path()
                    .join("jobs")
                    .join(format!("{id}.merge.log")),
            )?)
        }

        fn queue(&self) -> Result<Queue> {
            Queue::open(&self.room)
        }

        fn dead_entry(&self, id: &str, state: EntryState, head: &str, recovered: u32) -> Entry {
            Entry {
                room: EntryRoom::Legacy(self.room.path().to_owned()),
                id: id.into(),
                // No such process: the holder is dead.
                pid: u32::MAX - 1,
                birth: Some(1),
                boot: None,
                approved_at: None,
                state,
                candidate: None,
                tested_parent: None,
                unverified: None,
                head: head.into(),
                source: None,
                resolution: None,
                recovered,
                alone: false,
                part: None,
                blamed: None,
            }
        }
    }

    fn git(dir: &Path, args: &[&str]) -> Result<String> {
        let output = crate::test_git(dir)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@localhost",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
    }

    fn commit(dir: &Path, name: &str, content: &str) -> Result<String> {
        fs::write(dir.join(name), content)?;
        git(dir, &["add", "--", name])?;
        git(dir, &["commit", "-qm", name])?;
        git(dir, &["rev-parse", "HEAD"])
    }

    fn entry_of(queue: &Queue, id: &str) -> Option<Entry> {
        let suffix = format!("-{id}.json");
        queue
            .entries()
            .ok()?
            .into_iter()
            .find(|path| file_name(path).ends_with(&suffix))
            .and_then(|path| read_entry(&path).ok().flatten())
    }

    fn wait_until(what: &str, ready: impl FnMut() -> bool) -> Result<()> {
        wait_within(Duration::from_secs(60), what, ready)
    }

    fn wait_within(limit: Duration, what: &str, mut ready: impl FnMut() -> bool) -> Result<()> {
        let deadline = Instant::now() + limit;
        while !ready() {
            ensure!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    /// Waits for `ready` as long as the forked merge child lives, however loaded the machine
    /// is: its alarm ends it after `CHILD_LIMIT`.
    fn wait_while_alive(child: Pid, what: &str, mut ready: impl FnMut() -> bool) -> Result<()> {
        while !ready() {
            let status = waitpid(child, Some(WaitPidFlag::WNOHANG))?;
            ensure!(
                status == WaitStatus::StillAlive,
                "the merge child ended while waiting for {what}: {status:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    /// The longest a forked merge child may live. Its jobs end in seconds; this is far above
    /// that and far below the gate's 600 s test timeout, so a hung child fails its test with a
    /// message instead of holding the whole test binary until the gate kills it.
    const CHILD_LIMIT: Duration = Duration::from_secs(240);

    /// The first thing a forked merge child does, using only plain system calls (the other
    /// test threads' locks may be held for good in the child).
    ///
    /// - `alarm` ends a child that hangs, for example on a lock another thread held at the fork,
    ///   or in `wait_turn`, which has no limit of its own.
    /// - `PR_SET_PDEATHSIG` ends it when the test thread that forked it ends, however the test
    ///   ends, so a failed test leaves no orphan behind. Linux tracks the forking thread.
    /// - Descriptors above stderr are closed. A fork copies every descriptor, including the write
    ///   end of stdout/stderr pipes another test thread has just created for `git`, `bwrap` or a
    ///   test command (`spawn_watched` and `Command::output` read them until end of file) and
    ///   file/directory locks (`flock`) held by concurrent tests. The child never execs, so it
    ///   would hold those descriptors open until it exits. `Fixture` and `PendingMerge` hold no
    ///   open descriptors, and the child has opened none yet.
    fn bound_forked_child() {
        // SAFETY: `alarm`, `prctl` and `close` are plain async-signal-safe system calls.
        unsafe {
            nix::libc::alarm(CHILD_LIMIT.as_secs() as u32);
            #[cfg(target_os = "linux")]
            nix::libc::prctl(
                nix::libc::PR_SET_PDEATHSIG,
                nix::libc::SIGKILL as nix::libc::c_ulong,
                0 as nix::libc::c_ulong,
                0 as nix::libc::c_ulong,
                0 as nix::libc::c_ulong,
            );
            for fd in 3..4096 {
                nix::libc::close(fd);
            }
        }
    }

    /// Runs `process` for the job in a forked child, which shares this thread's state root
    /// (the test state directory is per thread). Exit code 0 means accepted.
    fn fork_merge(fixture: &Fixture, id: &str, pending: PendingMerge) -> Result<Pid> {
        // SAFETY: the child never returns into the test harness; it leaves with `_exit`.
        match unsafe { fork() }? {
            ForkResult::Child => {
                bound_forked_child();
                let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match fixture
                    .process(id, pending)
                    .state
                {
                    MergeState::Accepted => 0,
                    state => 10 + state as i32,
                }))
                .unwrap_or(99);
                unsafe { nix::libc::_exit(code) }
            }
            ForkResult::Parent { child } => Ok(child),
        }
    }

    fn exit_code(child: Pid) -> Result<i32> {
        // The child stops itself after `CHILD_LIMIT`; this is the backstop.
        let deadline = Instant::now() + CHILD_LIMIT + Duration::from_secs(30);
        loop {
            match waitpid(child, Some(WaitPidFlag::WNOHANG))? {
                WaitStatus::StillAlive => {}
                WaitStatus::Exited(_, code) => return Ok(code),
                WaitStatus::Signaled(_, Signal::SIGALRM, _) => bail!(
                    "the merge child hung: it was still running after {} s and its alarm \
                     stopped it (inferred: a lock or a queue turn it waited on was never freed)",
                    CHILD_LIMIT.as_secs()
                ),
                other => bail!("merge child ended with {other:?}"),
            }
            if Instant::now() >= deadline {
                let _ = kill(child, Signal::SIGKILL);
                let _ = waitpid(child, None);
                bail!(
                    "the merge child was still running {} s after the fork and was killed",
                    (CHILD_LIMIT + Duration::from_secs(30)).as_secs()
                );
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// A job that leaves `files` uncommitted, sealed the way Roomia seals a finished job.
    fn leaves(fx: &Fixture, id: &str, files: &[&str]) -> Result<PendingMerge> {
        let worktree = Worktree::create(&fx.room, id)?;
        for file in files {
            let path = worktree.path.join(file);
            fs::create_dir_all(path.parent().expect("file in a folder"))?;
            fs::write(path, "fixture\n")?;
        }
        let head = worktree.seal(id, &[".".into()])?;
        Ok(PendingMerge::new(worktree, head))
    }

    #[test]
    fn a_job_that_only_adds_test_fixture_folders_is_refused() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[merge]\nsandbox_tests = false\n")?;
        let before = fx.head()?;

        // What 954f75c landed: folders left by interrupted `tempfile` fixtures, nothing else.
        let junk = leaves(
            &fx,
            "junk",
            &[
                "crates/core/.tmp35YutK/workspace/inside.txt",
                "crates/core/.tmpOOf3Yb/outside",
            ],
        )?;
        let head = junk.head.clone();
        let outcome = fx.process("junk", junk);
        assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
        let reason = outcome.reason.as_deref().unwrap_or_default();
        assert!(
            reason.contains("crates/core/.tmp35YutK/workspace/inside.txt"),
            "{reason}"
        );
        assert!(reason.contains("nothing landed"), "{reason}");
        assert!(outcome.recovery.is_some());
        assert_eq!(fx.head()?, before);
        assert!(!fx.landed(&head)?);

        // Paths the room checkout now ignores count as fixtures too.
        fs::write(fx.project.join(".gitignore"), "scratch/\n")?;
        git(&fx.project, &["add", ".gitignore"])?;
        git(&fx.project, &["commit", "-qm", "ignore scratch"])?;
        let before = fx.head()?;
        let ignored = leaves(&fx, "ignored", &["scratch/state", "x/.tmpAbCdEf/y"])?;
        let outcome = fx.process("ignored", ignored);
        assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
        assert_eq!(fx.head()?, before);

        // A source change next to a leftover fixture still lands.
        let mixed = leaves(&fx, "mixed", &["src.rs", "crates/core/.tmpZz9Yy8/left"])?;
        let head = mixed.head.clone();
        let outcome = fx.process("mixed", mixed);
        assert_eq!(outcome.state, MergeState::AcceptedUnverified, "{outcome:?}");
        assert!(fx.landed(&head)?);

        // So does a job that adds an ordinary new file.
        let plain = leaves(&fx, "plain", &["notes/new.md"])?;
        let outcome = fx.process("plain", plain);
        assert!(outcome.state.landed(), "{outcome:?}");
        Ok(())
    }

    #[test]
    fn landing_removes_a_checkout_with_an_ignored_nested_worktree() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[merge]\nsandbox_tests = false\n")?;
        commit(&fx.project, ".gitignore", ".tmp*/\n/.roomia/\n")?;
        let pending = fx.pending("ignored-fixture", "result", "job change")?;
        let head = pending.head.clone();
        let checkout = pending.worktree.path.clone();
        let fixture = checkout.join("crates/roomia-cli/.tmpFixture");
        let repo = fixture.join("repo");
        let nested = fixture.join("state/checkout");
        fs::create_dir_all(&repo)?;
        git(&repo, &["init", "-q"])?;
        commit(&repo, "seed", "fixture")?;
        git(
            &repo,
            &["worktree", "add", "--detach", nested.to_str().unwrap()],
        )?;
        assert!(nested.join(".git").is_file());
        std::os::unix::fs::symlink(fx.room.path(), fixture.join("room-link"))?;

        let outcome = fx.process("ignored-fixture", pending);
        assert!(outcome.state.landed(), "{outcome:?}");
        assert!(outcome.warning.is_none(), "{outcome:?}");
        assert!(fx.landed(&head)?);
        assert!(!checkout.exists());
        assert!(fx.room.path().join("room.toml").is_file());
        Ok(())
    }

    #[test]
    fn an_untracked_file_left_beside_the_real_change_stays_and_nothing_lands() -> Result<()> {
        let fx = Fixture::new()?;
        let before = fx.head()?;
        let worktree = Worktree::create(&fx.room, "extra")?;
        fs::write(worktree.path.join("seed"), "job edit\n")?;
        fs::write(worktree.path.join("deny.toml"), "untested\n")?;
        let path = worktree.path.clone();
        let head = worktree.seal("extra", &[])?;
        assert_eq!(worktree.sealed_paths(&head)?, [PathBuf::from("seed")]);

        let outcome = fx.process("extra", PendingMerge::new(worktree, head));
        assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
        let reason = outcome.reason.as_deref().unwrap_or_default();
        assert!(reason.contains("deny.toml"), "{reason}");
        assert_eq!(fx.head()?, before);
        assert_eq!(fs::read_to_string(path.join("deny.toml"))?, "untested\n");
        Ok(())
    }

    #[test]
    fn a_job_that_left_only_untracked_files_is_blocked_without_a_commit() -> Result<()> {
        let fx = Fixture::new()?;
        let before = fx.head()?;
        let worktree = Worktree::create(&fx.room, "onlynew")?;
        fs::write(worktree.path.join("deny.toml"), "untested\n")?;
        // Staged but never committed is still not committed by the agent.
        fs::write(worktree.path.join("audit.md"), "half\n")?;
        git(&worktree.path, &["add", "audit.md"])?;
        let path = worktree.path.clone();
        let head = worktree.seal("onlynew", &[])?;
        assert_eq!(head, fx.base);

        let outcome = fx.process("onlynew", PendingMerge::new(worktree, head));
        assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
        let reason = outcome.reason.as_deref().unwrap_or_default();
        assert!(reason.contains("deny.toml"), "{reason}");
        assert!(reason.contains("audit.md"), "{reason}");
        assert_eq!(fx.head()?, before);
        assert!(path.join("deny.toml").exists() && path.join("audit.md").exists());
        Ok(())
    }

    #[test]
    fn the_merge_record_says_when_no_tests_ran() -> Result<()> {
        let fx = Fixture::new()?;
        // No test command at all.
        let outcome = fx.process("none", fx.pending("none", "a", "a\n")?);
        let value = outcome.to_value();
        assert_eq!(value["tests_run"], 0, "{value}");
        assert!(
            value["reason"].as_str().unwrap().contains("no tests ran"),
            "{value}"
        );

        // A test command that ran and counted nothing.
        fx.config(
            "[merge]\nsandbox_tests = false\n[tests]\n\
             command = \"echo 'test result: ok. 0 passed; 0 failed; 0 ignored;' # cargo test\"\n",
        )?;
        let outcome = fx.process("zero", fx.pending("zero", "b", "b\n")?);
        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        let value = outcome.to_value();
        assert_eq!(value["tests_run"], 0, "{value}");
        assert!(
            value["reason"].as_str().unwrap().contains("no tests ran"),
            "{value}"
        );

        // A run that counted tests says how many, and nothing about none.
        fx.config(
            "[merge]\nsandbox_tests = false\n[tests]\n\
             command = \"echo 'test result: ok. 3 passed; 0 failed; 1 ignored;' # cargo test\"\n",
        )?;
        let value = fx
            .process("three", fx.pending("three", "c", "c\n")?)
            .to_value();
        assert_eq!(value["tests_run"], 3, "{value}");
        assert!(
            !value["reason"].as_str().unwrap().contains("no tests ran"),
            "{value}"
        );
        Ok(())
    }

    #[test]
    fn a_job_with_no_change_does_not_enter_the_queue() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[merge]\nsandbox_tests = false\n[tests]\ncommand = \"exit 1\"\n")?;
        fs::create_dir_all(fx.room.path().join("jobs"))?;
        let worktree = Worktree::create(&fx.room, "same")?;
        let checkout = worktree.path.clone();
        let head = worktree.seal("same", &[])?;
        fs::write(fx.room.path().join("jobs/same.md"), "Nothing to change.")?;

        let outcome = fx.process("same", PendingMerge::new(worktree, head));

        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert!(outcome.tests.is_empty());
        assert_eq!(fx.head()?, fx.base);
        let log = fx.log("same")?;
        assert!(log.contains("not entering the merge queue"), "{log}");
        assert!(!log.contains("queued as"), "{log}");
        assert!(!checkout.exists());
        assert_eq!(
            fs::read_to_string(fx.room.path().join("jobs/same.md"))?,
            "Nothing to change."
        );
        Ok(())
    }

    #[test]
    fn a_documentation_change_lands_without_tests_and_says_so() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config(
            "[merge]\nsandbox_tests = false\nskip_docs_tests = true\n\
             [tests]\ncommand = \"exit 1\"\n",
        )?;

        let outcome = fx.process("doc", fx.pending("doc", "notes.md", "# Notes\n")?);

        assert_eq!(outcome.state, MergeState::AcceptedUnverified, "{outcome:?}");
        assert!(outcome.tests.is_empty());
        assert!(!outcome.gate_passed);
        assert_eq!(outcome.tests_run, Some(0));
        let reason = outcome.reason.as_deref().unwrap();
        assert!(reason.contains("only documentation"), "{reason}");
        assert_ne!(fx.head()?, fx.base);
        Ok(())
    }

    #[test]
    fn markdown_that_the_code_includes_is_tested() -> Result<()> {
        let fx = Fixture::new()?;
        // Assembled so that this source does not itself include the file.
        let source = format!("const DOC: &str = {}!(\"notes.md\");\n", "include_str");
        commit(&fx.project, "lib.rs", &source)?;
        fx.config(
            "[merge]\nsandbox_tests = false\nretry_failed_test = false\nskip_docs_tests = true\n\
             [tests]\ncommand = \"exit 1\"\n",
        )?;

        let outcome = fx.process("doc", fx.pending("doc", "notes.md", "# Notes\n")?);

        assert_eq!(outcome.state, MergeState::TestsFailed, "{outcome:?}");
        Ok(())
    }

    #[test]
    fn a_documentation_change_is_tested_unless_the_room_skips_it() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config(
            "[merge]\nsandbox_tests = false\nretry_failed_test = false\n\
             [tests]\ncommand = \"exit 1\"\n",
        )?;

        let outcome = fx.process("doc", fx.pending("doc", "notes.md", "# Notes\n")?);

        assert_eq!(outcome.state, MergeState::TestsFailed, "{outcome:?}");
        assert_eq!(outcome.tests.len(), 1);
        assert_eq!(fx.head()?, fx.base);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn the_merge_record_names_the_folder_command_the_root_one_covers() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let fx = Fixture::new()?;
        let bin = fx.dir.join("bin");
        fs::create_dir(&bin)?;
        let cargo = bin.join("cargo");
        fs::write(&cargo, "#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))?;
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\n[tests]\ncommand = 'cargo test --workspace'\n\
             always = ['.']\n[tests.env]\nPATH = {bin:?}\n\
             [tests.folders]\n'member' = 'cargo test'\n"
        ))?;
        fs::create_dir(fx.project.join("member"))?;
        commit(
            &fx.project,
            "member/Cargo.toml",
            "[package]\nname = 'member'\n",
        )?;
        commit(
            &fx.project,
            "Cargo.toml",
            "[workspace]\nmembers = ['member']\n",
        )?;

        let outcome = fx.process("m", fx.pending("m", "member/a.rs", "pub fn a() {}\n")?);

        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert_eq!(outcome.tests.len(), 1, "{outcome:?}");
        let value = outcome.to_value();
        assert_eq!(value["skipped"][0]["folder"], "member", "{value}");
        assert_eq!(value["skipped"][0]["command"], "cargo test", "{value}");
        let reason = value["skipped"][0]["reason"].as_str().unwrap();
        assert!(reason.contains("cargo test --workspace"), "{reason}");
        let log = fx.log("m")?;
        assert!(log.contains("skipped `cargo test` in member"), "{log}");
        Ok(())
    }

    #[test]
    fn merge_queue_reports_waiting_and_testing_phase_text() -> Result<()> {
        let fx = Fixture::new()?;
        let release = fx.dir.join("release");
        let command = r#"while [ ! -e "$RELEASE" ]; do sleep 0.05; done"#;
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\ntest_timeout = '10s'\n[tests]\ncommand = '{command}'\n\
             [tests.env]\nRELEASE = {release:?}\n"
        ))?;
        let queue = fx.queue()?;
        let turn = queue.try_turn()?.context("could not hold the queue")?;
        let blocker = queue.append(
            &fx.room,
            &fx.dead_entry("first", EntryState::Testing, &fx.base, 0),
        )?;
        let jobs = Jobs::new(&fx.room);
        jobs.run_sync(
            "codex",
            &Config::default(),
            "edit",
            |id| {
                let pending = fx.pending(id, "new-file", "change")?;
                jobs.enter_merge(id)?;
                thread::scope(|scope| -> Result<()> {
                    let room = &fx.room;
                    let observer = scope.spawn(move || -> Result<()> {
                        let shows = |phase| {
                            jobs::statusline_jobs(room.path())
                                .iter()
                                .any(|job| job.id == id && job.phase() == Some(phase))
                        };
                        let queued =
                            wait_until("queued behind first", || shows("queued behind first"));
                        queue.remove(&blocker)?;
                        drop(turn);
                        queued?;
                        let testing = format!("testing {command}");
                        wait_until(&testing, || shows(&testing))?;
                        fs::write(release, "")?;
                        Ok(())
                    });
                    let outcome = fx.process(id, pending);
                    observer.join().expect("phase observer")?;
                    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
                    jobs.finish_merge(id, true, None)?;
                    assert!(jobs.status(Some(&format!("id {id}")))?["phase"].is_null());
                    Ok(())
                })
            },
            |_| json!({"text": "reply"}),
        )
    }

    #[test]
    fn two_entries_land_in_fifo_order_and_the_second_is_tested_on_the_first() -> Result<()> {
        let fx = Fixture::new()?;
        let record = fx.dir.join("record");
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\n[tests]\n\
             command = 'sleep 0.3; ls -1 | paste -sd, - >> {}'\n",
            record.display()
        ))?;
        let a = fx.pending("a", "a", "a\n")?;
        let b = fx.pending("b", "b", "b\n")?;
        let (a_head, b_head) = (a.head.clone(), b.head.clone());
        let queue = fx.queue()?;

        let child = fork_merge(&fx, "a", a)?;
        wait_until("the first entry", || entry_of(&queue, "a").is_some())?;
        let second = fx.process("b", b);

        assert_eq!(exit_code(child)?, 0);
        assert_eq!(second.state, MergeState::Accepted, "{second:?}");
        // The first candidate held only a; the second was built on the landed first.
        assert_eq!(fs::read_to_string(&record)?, "a,seed\na,b,seed\n");
        assert_eq!(git(&fx.project, &["rev-parse", "HEAD^1"])?, a_head);
        assert_eq!(git(&fx.project, &["rev-parse", "HEAD^2"])?, b_head);
        assert_eq!(second.tests.len(), 1);
        assert_eq!(second.tests[0].state, "passed");
        assert!(!second.sandboxed);
        assert_eq!(second.from.as_deref(), Some(a_head.as_str()));
        assert!(queue.entries()?.is_empty());
        assert!(Worktree::load(&fx.room, "a").is_err());
        assert!(Worktree::load(&fx.room, "b").is_err());
        Ok(())
    }

    #[test]
    fn a_conflict_with_the_first_blocks_the_second_and_keeps_the_first() -> Result<()> {
        let fx = Fixture::new()?;
        let a = fx.pending("a", "seed", "from a\n")?;
        let b = fx.pending("b", "seed", "from b\n")?;
        let a_head = a.head.clone();

        let first = fx.process("a", a);
        assert_eq!(first.state, MergeState::AcceptedUnverified, "{first:?}");
        let second = fx.process("b", b);
        assert_eq!(second.state, MergeState::Conflict, "{second:?}");
        assert_eq!(second.conflicts, ["seed"]);
        assert!(second.recovery.is_some());
        assert!(second.excerpt.is_empty());
        assert_eq!(fx.head()?, a_head);
        assert_eq!(fs::read_to_string(fx.project.join("seed"))?, "from a\n");
        assert!(!fx.project.join(".git/MERGE_HEAD").exists());
        assert!(Worktree::load(&fx.room, "b").is_ok());

        assert!(fx.queue()?.entries()?.is_empty());
        Ok(())
    }

    #[test]
    fn a_conflict_resolution_returns_the_changed_commit_to_leader_review() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[room]\nchairs = 1\n[merge]\nreview = 'leader'\non_conflict = 'same_agent'\n")?;
        let jobs = Jobs::new(&fx.room);
        let id = jobs.run_sync(
            "codex",
            &Config::default(),
            "edit seed",
            |id| {
                let pending = fx.pending(id, "seed", "job change\n")?;
                jobs.enter_merge(id)?;
                assert_eq!(fx.process(id, pending).state, MergeState::WaitingForReview);
                Ok(id.to_owned())
            },
            |_| serde_json::json!({"text": "agent reply"}),
        )?;
        let first = jobs.review_diff(&fx.room, &id)?;
        let parent = commit(&fx.project, "seed", "leader change\n")?;
        let receipt = first["receipt"].as_str().unwrap();
        let (_, pending, _) = jobs.approve_review(&fx.room, &id, receipt, "Looks good")?;
        let checkout = pending.worktree.path.clone();
        let outcome = process_with(&fx.room, &jobs, &id, pending, &|_, _, _, _| {
            fs::write(checkout.join("seed"), "resolved change\n")?;
            Ok(())
        });
        assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
        assert_eq!(fx.head()?, parent);
        assert!(fx.queue()?.entries()?.is_empty());
        let second = jobs.review_diff(&fx.room, &id)?;
        assert_ne!(first["commit"], second["commit"]);
        assert_eq!(second["base"], parent.as_str());
        assert!(
            second["diff"]
                .as_str()
                .unwrap()
                .contains("+resolved change")
        );
        assert!(
            jobs.approve_review(&fx.room, &id, receipt, "Stale")
                .is_err()
        );
        let approved = approve_review(
            &fx.room,
            &id,
            second["receipt"].as_str().unwrap(),
            "Resolution checked",
        )?;
        assert_eq!(
            approved["merge"]["state"], "accepted_unverified",
            "{approved}"
        );
        assert_eq!(
            fs::read_to_string(fx.project.join("seed"))?,
            "resolved change\n"
        );
        Ok(())
    }

    #[test]
    fn an_approval_with_a_dropped_change_lands_the_rest_and_saves_the_whole() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[room]\nchairs = 1\n[merge]\nreview = 'leader'\n")?;
        let jobs = Jobs::new(&fx.room);
        let id = jobs.run_sync(
            "codex",
            &Config::default(),
            "edit seed and add a file",
            |id| {
                let worktree = Worktree::create(&fx.room, id)?;
                commit(&worktree.path, "seed", "job change\n")?;
                commit(&worktree.path, "extra", "extra\n")?;
                let head = worktree.seal(id, &[])?;
                jobs.enter_merge(id)?;
                let pending = PendingMerge::new(worktree, head);
                assert_eq!(fx.process(id, pending).state, MergeState::WaitingForReview);
                Ok(id.to_owned())
            },
            |_| serde_json::json!({"text": "agent reply"}),
        )?;
        let shown = jobs.review_diff(&fx.room, &id)?;
        let reviewed = shown["commit"].as_str().unwrap().to_owned();
        let units = jobs.review_units(&fx.room, &id, &reviewed)?;
        assert_eq!(units.len(), 2, "{units:?}");
        assert_eq!(units[0].label(), "extra (whole: new file)");

        let approved = approve_review_by(
            &fx.room,
            jobs::Reviewer::Leader,
            &id,
            shown["receipt"].as_str().unwrap(),
            "Without the extra file",
            &[1],
        )?;
        assert_eq!(
            approved["merge"]["state"], "accepted_unverified",
            "{approved}"
        );
        assert_ne!(approved["approved_commit"], reviewed.as_str());
        assert!(approved["dropped"].as_str().unwrap().contains("extra"));
        assert_eq!(fs::read_to_string(fx.project.join("seed"))?, "job change\n");
        assert!(!fx.project.join("extra").exists());
        let saved = format!("roomia/dropped/{id}-{}:extra", &reviewed[..12]);
        assert_eq!(git(&fx.project, &["show", &saved])?.trim(), "extra");
        Ok(())
    }

    #[test]
    fn a_handed_off_approval_lands_only_the_approved_commit() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[room]\nchairs = 1\n[merge]\nreview = 'leader'\n")?;
        let jobs = Jobs::new(&fx.room);
        let id = jobs.run_sync(
            "codex",
            &Config::default(),
            "edit seed",
            |id| {
                let pending = fx.pending(id, "seed", "job change\n")?;
                jobs.enter_merge(id)?;
                assert_eq!(fx.process(id, pending).state, MergeState::WaitingForReview);
                Ok(id.to_owned())
            },
            |_| serde_json::json!({"text": "agent reply"}),
        )?;
        let before = fx.head()?;
        let first = jobs.review_diff(&fx.room, &id)?;
        let receipt = first["receipt"].as_str().unwrap();
        let (_, pending, _) = jobs.approve_review(&fx.room, &id, receipt, "Looks good")?;
        // The checkout changes before the runner opens it.
        fs::write(
            pending.worktree.path.join("seed"),
            "changed after approval\n",
        )?;
        drop(pending);
        run_handed_off_approval(&fx.room, &id)?;
        assert!(jobs.waiting_for_review(&id));
        assert_eq!(fx.head()?, before);

        let second = jobs.review_diff(&fx.room, &id)?;
        assert_ne!(first["commit"], second["commit"]);
        let receipt = second["receipt"].as_str().unwrap();
        jobs.approve_review(&fx.room, &id, receipt, "Change checked")?;
        run_handed_off_approval(&fx.room, &id)?;
        assert_eq!(
            fs::read_to_string(fx.project.join("seed"))?,
            "changed after approval\n"
        );
        Ok(())
    }

    #[derive(Clone, Copy)]
    enum FakeResolution {
        Edit,
        Fail,
        LeaveMarkers,
        /// Points the checkout's Git admin folder at another common directory.
        Redirect,
    }

    fn conflict_resolution(
        merge_config: &str,
        resolver: &str,
        action: FakeResolution,
        test_command: &str,
    ) -> Result<(Fixture, MergeOutcome, String, String)> {
        let fx = Fixture::new()?;
        fx.config(&format!(
            "[room]\nchairs = 1\n[merge]\nsandbox_tests = false\nretry_failed_test = false\n\
             {merge_config}\n[tests]\ncommand = '{test_command}'\n"
        ))?;
        // Cursor needs senior and no agent is senior by default: routing.toml raises it.
        fs::write(
            fx.room.path().join("routing.toml"),
            "[cursor]\nrole = 'senior'\n",
        )?;
        let calls = std::cell::Cell::new(0);
        let jobs = Jobs::new(&fx.room);
        let (id, outcome, parent) = jobs.run_sync(
            "codex",
            &Config::default(),
            "edit seed",
            |id| {
                jobs.record_session(id, "original-session")?;
                let pending = fx.pending(id, "seed", "job change\n")?;
                let parent = commit(&fx.project, "seed", "leader change\n")?;
                jobs.enter_merge(id)?;
                let resolve = |room: &Room, job: &str, policy: &MergePolicy, prompt: &str| {
                    let resolved = adapter::resolve_merge_conflict_with(
                        room,
                        job,
                        policy,
                        prompt,
                        |instance, mut config, prompt| {
                            assert_eq!(instance.name(), resolver);
                            config.home = fx.dir.clone();
                            adapter::call(
                                instance.adapter().name(),
                                room,
                                &config,
                                prompt,
                                |run_room, _, _, session, prompt| {
                                    calls.set(calls.get() + 1);
                                    let child = jobs::current_id().expect("resolution chair job");
                                    assert_ne!(child, id);
                                    assert!(Jobs::owns_chair(room.path(), &child, resolver));
                                    assert!(!Jobs::owns_chair(room.path(), id, "codex"));
                                    assert_eq!(
                                        session.resume.as_deref(),
                                        (resolver == "codex").then_some("original-session")
                                    );
                                    assert!(prompt.contains("\"seed\""));
                                    assert!(prompt.contains("both sides' intent"));
                                    let seed = run_room.workspace().join("seed");
                                    let markers = fs::read_to_string(&seed)?;
                                    assert!(markers.contains("<<<<<<<"));
                                    assert!(markers.contains("job change"));
                                    assert!(markers.contains("leader change"));
                                    match action {
                                        FakeResolution::Edit => fs::write(seed, "both changes\n")?,
                                        FakeResolution::Fail => bail!("fake resolver failed"),
                                        FakeResolution::LeaveMarkers => {}
                                        FakeResolution::Redirect => {
                                            let checkout = Worktree::load(room, id)?.path;
                                            let admin = git(
                                                &checkout,
                                                &["rev-parse", "--absolute-git-dir"],
                                            )?;
                                            fs::write(
                                                Path::new(admin.trim()).join("commondir"),
                                                "/elsewhere\n",
                                            )?;
                                        }
                                    }
                                    adapter::turn(
                                        Some(
                                            session.resume.as_deref().unwrap_or("resolver-session"),
                                        ),
                                        Some("resolution reply"),
                                        adapter::Usage::default(),
                                    )
                                },
                            )
                        },
                    );
                    // The borrowed chair is back with the job, however the resolver ended.
                    assert!(Jobs::owns_chair(room.path(), id, "codex"));
                    resolved
                };
                let outcome = process_with(&fx.room, &jobs, id, pending, &resolve);
                assert_eq!(jobs::current_id().as_deref(), Some(id));
                jobs.finish_merge(id, outcome.state.landed(), outcome.reason.clone())?;
                let job = jobs.status(Some(&format!("id {id}")))?;
                assert_eq!(job["merge"], outcome.to_value());
                Ok((id.to_owned(), outcome, parent))
            },
            |_| json!({"text": "original reply"}),
        )?;
        assert_eq!(calls.get(), 1);
        assert!(fx.queue()?.entries()?.is_empty());
        Ok((fx, outcome, id, parent))
    }

    #[test]
    fn same_agent_resumes_the_original_session_and_tests_the_resolution() -> Result<()> {
        let (fx, outcome, _, parent) = conflict_resolution(
            "on_conflict = 'same_agent'",
            "codex",
            FakeResolution::Edit,
            r#"grep -qx "both changes" seed"#,
        )?;
        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert_eq!(outcome.tests[0].state, "passed");
        assert_eq!(
            fs::read_to_string(fx.project.join("seed"))?,
            "both changes\n"
        );
        assert_eq!(git(&fx.project, &["rev-parse", "HEAD^1"])?, parent);
        assert_eq!(outcome.head, outcome.to);
        Ok(())
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the role sandbox is Linux-only (bubblewrap) for now"
    )]
    fn resolver_agent_gets_a_fresh_session_in_the_conflicted_checkout() -> Result<()> {
        let (fx, outcome, _, _) = conflict_resolution(
            "on_conflict = 'resolver'\nresolver_agent = 'cursor'",
            "cursor",
            FakeResolution::Edit,
            r#"grep -qx "both changes" seed"#,
        )?;
        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert_eq!(outcome.tests[0].state, "passed");
        assert_eq!(
            fs::read_to_string(fx.project.join("seed"))?,
            "both changes\n"
        );
        Ok(())
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the role sandbox is Linux-only (bubblewrap) for now"
    )]
    fn failed_or_unresolved_calls_park_the_original_job() -> Result<()> {
        for (action, reason) in [
            (FakeResolution::Fail, "fake resolver failed"),
            (FakeResolution::LeaveMarkers, "conflict markers remain"),
            // Checked before Git runs in the checkout again, the abort included.
            (FakeResolution::Redirect, "common Git directory"),
        ] {
            let (fx, outcome, id, parent) = conflict_resolution(
                "on_conflict = 'resolver'\nresolver_agent = 'cursor'",
                "cursor",
                action,
                "true",
            )?;
            assert_eq!(outcome.state, MergeState::Conflict, "{outcome:?}");
            assert_eq!(outcome.conflicts, ["seed"]);
            assert!(
                outcome.reason.as_deref().unwrap().contains(reason),
                "{outcome:?}"
            );
            assert!(outcome.tests.is_empty());
            assert_eq!(fx.head()?, parent);
            let kept = Worktree::load(&fx.room, &id)?;
            let seed = fs::read_to_string(kept.path.join("seed"))?;
            if reason == "common Git directory" {
                // No Git ran there again, the abort included: the conflict stays for the leader.
                assert!(seed.contains("<<<<<<<"), "{seed}");
                continue;
            }
            assert_eq!(seed, "job change\n");
            assert!(git(&kept.path, &["rev-parse", "--verify", "MERGE_HEAD"]).is_err());
        }
        Ok(())
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the role sandbox is Linux-only (bubblewrap) for now"
    )]
    fn a_failed_gate_parks_the_resolved_checkout() -> Result<()> {
        let (fx, outcome, id, parent) = conflict_resolution(
            "on_conflict = 'resolver'\nresolver_agent = 'cursor'",
            "cursor",
            FakeResolution::Edit,
            "false",
        )?;
        assert_eq!(outcome.state, MergeState::Conflict, "{outcome:?}");
        assert!(
            outcome
                .reason
                .as_deref()
                .unwrap()
                .contains("merge gate failed")
        );
        assert_eq!(outcome.tests[0].state, "failed");
        assert_eq!(outcome.conflicts, ["seed"]);
        assert_eq!(fx.head()?, parent);
        let kept = Worktree::load(&fx.room, &id)?;
        assert_eq!(
            fs::read_to_string(kept.path.join("seed"))?,
            "both changes\n"
        );
        Ok(())
    }

    #[test]
    fn a_holder_killed_while_testing_is_requeued_once_and_nothing_landed() -> Result<()> {
        let fx = Fixture::new()?;
        let (mark, pid) = (fx.dir.join("mark"), fx.dir.join("pid"));
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\n[tests]\n\
             command = 'if [ ! -e {0} ]; then touch {0}; echo $$ > {1}; sleep 30; fi'\n",
            mark.display(),
            pid.display()
        ))?;
        let a = fx.pending("a", "a", "a\n")?;
        let b = fx.pending("b", "b", "b\n")?;
        let (a_head, b_head) = (a.head.clone(), b.head.clone());
        let queue = fx.queue()?;

        let child = fork_merge(&fx, "a", a)?;
        let mut shell = None;
        wait_until("the first test command", || {
            shell = fs::read_to_string(&pid)
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok());
            shell.is_some()
        })?;
        let entry = entry_of(&queue, "a").expect("the first entry");
        assert_eq!(entry.state, EntryState::Testing);
        assert!(matches!(entry.candidate, Some(Candidate::FastForward(_))));
        kill(child, Signal::SIGKILL)?;
        assert!(matches!(waitpid(child, None)?, WaitStatus::Signaled(..)));
        let group = roomia_platform::process::checked_group(i64::from(shell.unwrap()))?;
        let _ = killpg(Pid::from_raw(group), Signal::SIGKILL);
        assert_eq!(
            fx.head()?,
            fx.base,
            "nothing may land before the tests pass"
        );

        let second = fx.process("b", b);
        assert_eq!(second.state, MergeState::Accepted, "{second:?}");
        assert!(fx.landed(&a_head)? && fx.landed(&b_head)?);
        let log = fx.log("a")?;
        assert!(
            log.contains("died with this entry in state testing"),
            "{log}"
        );
        assert!(log.contains("outcome: accepted"), "{log}");
        assert!(Worktree::load(&fx.room, "a").is_err());
        assert!(queue.entries()?.is_empty());
        Ok(())
    }

    #[test]
    fn a_dead_holder_already_recovered_once_is_blocked_not_rerun() -> Result<()> {
        let fx = Fixture::new()?;
        let a = fx.pending("a", "a", "a\n")?;
        let b = fx.pending("b", "b", "b\n")?;
        let queue = fx.queue()?;
        queue.append(
            &fx.room,
            &fx.dead_entry("a", EntryState::Testing, &a.head, MAX_RECOVERIES),
        )?;

        let second = fx.process("b", b);
        assert_eq!(second.state, MergeState::AcceptedUnverified, "{second:?}");
        assert!(!fx.landed(&a.head)?);
        let log = fx.log("a")?;
        assert!(log.contains("recovered outcome: blocked"), "{log}");
        assert!(log.contains("died again"), "{log}");
        assert!(Worktree::load(&fx.room, "a").is_ok());
        assert!(queue.entries()?.is_empty());
        Ok(())
    }

    #[test]
    fn a_live_handed_off_holder_in_another_pid_namespace_is_not_dead() -> Result<()> {
        let fx = Fixture::new()?;
        let queue = fx.queue()?;
        // The entry's pid cannot be verified, as from inside another PID namespace; the
        // handed-off runner holds only its scoped `<id>.handoff-<pid>` lock, not `.run`.
        let entry = fx.dead_entry("held", EntryState::Testing, &fx.base, 0);
        let jobs_dir = fx.room.path().join("jobs");
        fs::create_dir_all(&jobs_dir)?;
        queue.append(&fx.room, &entry)?;
        assert!(!entry.holder_alive(fx.room.path()));
        let runner = jobs::hold_handoff_lock(&jobs_dir, "held", entry.pid)?;
        assert!(entry.holder_alive(fx.room.path()));
        // The runner dies: past the start grace the entry reads dead for recovery.
        drop(runner);
        let path = jobs::handoff_lock_path(&jobs_dir, "held", entry.pid);
        jobs::wait_until_unlocked(&path)?;
        fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))?;
        assert!(!entry.holder_alive(fx.room.path()));
        Ok(())
    }

    /// The job of the #337 tests.
    const INTERRUPTED: &str = "r1abc";

    /// A job whose merging process died while testing: its record still says `merging`, its
    /// checkout is kept and its entry waits in the queue.
    fn interrupted_merge(fx: &Fixture) -> Result<()> {
        let pending = fx.pending(INTERRUPTED, "feature", "job work\n")?;
        let entry = fx.dead_entry(INTERRUPTED, EntryState::Testing, &pending.head, 0);
        fx.queue()?.append(&fx.room, &entry)?;
        let jobs = fx.room.path().join("jobs");
        fs::create_dir_all(&jobs)?;
        fs::write(
            jobs.join(format!("{INTERRUPTED}.json")),
            serde_json::to_vec(&json!({
                "id": INTERRUPTED, "status": "merging", "agent": "codex", "task": "Add feature",
                "started": Utc::now(), "pid": entry.pid, "birth": entry.birth,
            }))?,
        )?;
        Ok(())
    }

    /// What `roomia merge retry` does once it has claimed the job.
    fn finish_retry(fx: &Fixture, jobs: &Jobs, pending: PendingMerge) -> Result<MergeOutcome> {
        let outcome = fx.process(INTERRUPTED, pending);
        jobs.finish_merge(INTERRUPTED, outcome.state.landed(), outcome.reason.clone())?;
        Ok(outcome)
    }

    fn assert_landed_and_done(fx: &Fixture, jobs: &Jobs, head: &str) -> Result<()> {
        assert!(fx.landed(head)?);
        let job = jobs.status(Some(&format!("id {INTERRUPTED}")))?;
        assert_eq!(job["status"], "done", "{job}");
        assert_eq!(job["merge"]["state"], "accepted", "{job}");
        let log = fx.log(INTERRUPTED)?;
        assert!(!log.contains("outcome: blocked"), "{log}");
        assert!(fx.queue()?.entries()?.is_empty());
        Ok(())
    }

    /// Starts the retry while another process, merging job `b`, already tests the dead entry.
    /// Every test run waits until the retry is queued too, adds a line to the returned file and
    /// then runs `check`.
    fn retry_during_recovery(fx: &Fixture, check: &str) -> Result<(MergeOutcome, String, PathBuf)> {
        let (go, runs) = (fx.dir.join("go"), fx.dir.join("runs"));
        // The loop also ends once a failed test has removed its directory.
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\nretry_failed_test = false\n[tests]\n\
             command = 'while [ -d {dir} ] && [ ! -e {go} ]; do sleep 0.05; done; \
             echo run >> {runs}; {check}'\n",
            dir = fx.dir.display(),
            go = go.display(),
            runs = runs.display(),
        ))?;
        interrupted_merge(fx)?;
        let b = fx.pending("b", "b", "b\n")?;
        let queue = fx.queue()?;
        let child = fork_merge(fx, "b", b)?;
        wait_while_alive(child, "the recovery to test the dead entry", || {
            entry_of(&queue, INTERRUPTED)
                .is_some_and(|entry| entry.recovered == 1 && entry.state == EntryState::Testing)
        })?;

        let jobs = Jobs::new(&fx.room);
        let (_, pending) = jobs.begin_merge_retry(&fx.room, INTERRUPTED)?;
        let head = pending.head.clone();
        // Another thread has another state root, so give it the paths it needs.
        let dir = queue.dir.clone();
        let release = thread::spawn(move || -> Result<()> {
            let suffix = format!("-{INTERRUPTED}.json");
            let queued = wait_within(CHILD_LIMIT, "the entry of the retry", || {
                fs::read_dir(&dir).is_ok_and(|items| {
                    items
                        .flatten()
                        .filter(|item| item.file_name().to_string_lossy().ends_with(&suffix))
                        .count()
                        == 2
                })
            });
            // Release the test runs even after a timeout, so no run waits for a file that
            // never comes. The error still fails the test.
            fs::write(&go, "")?;
            queued
        });
        let outcome = finish_retry(fx, &jobs, pending)?;
        release.join().expect("release thread")?;
        assert_eq!(exit_code(child)?, 0, "job b lands");
        Ok((outcome, head, runs))
    }

    #[test]
    fn a_retry_before_the_recovery_replaces_the_dead_entry() -> Result<()> {
        let fx = Fixture::new()?;
        let runs = fx.dir.join("runs");
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\n[tests]\ncommand = 'echo run >> {}'\n",
            runs.display()
        ))?;
        interrupted_merge(&fx)?;

        let jobs = Jobs::new(&fx.room);
        let (_, pending) = jobs.begin_merge_retry(&fx.room, INTERRUPTED)?;
        let head = pending.head.clone();
        let outcome = finish_retry(&fx, &jobs, pending)?;

        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert_eq!(fs::read_to_string(&runs)?, "run\n", "tested once");
        let log = fx.log(INTERRUPTED)?;
        assert!(log.contains("dropped the dead entry"), "{log}");
        assert_landed_and_done(&fx, &jobs, &head)
    }

    #[test]
    fn a_retry_behind_a_recovery_that_lands_does_not_test_again() -> Result<()> {
        let fx = Fixture::new()?;
        let (outcome, head, runs) = retry_during_recovery(&fx, "true")?;

        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert!(outcome.recovered, "{outcome:?}");
        // One run for the interrupted job and one for job b.
        assert_eq!(fs::read_to_string(&runs)?, "run\nrun\n");
        assert_landed_and_done(&fx, &Jobs::new(&fx.room), &head)
    }

    #[test]
    fn a_retry_behind_a_recovery_that_fails_lands_and_ends_done() -> Result<()> {
        let fx = Fixture::new()?;
        let failed = fx.dir.join("failed");
        let check = format!("[ -e {0} ] || {{ touch {0}; exit 1; }}", failed.display());
        let (outcome, head, runs) = retry_during_recovery(&fx, &check)?;

        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert!(!outcome.recovered, "{outcome:?}");
        // The failed recovery, job b, and the retry's own run: nothing lands untested.
        assert_eq!(fs::read_to_string(&runs)?, "run\nrun\nrun\n");
        let log = fx.log(INTERRUPTED)?;
        assert!(log.contains("the recovery did not land"), "{log}");
        assert_landed_and_done(&fx, &Jobs::new(&fx.room), &head)
    }

    #[test]
    fn a_job_landed_before_its_retry_is_queued_is_not_blocked() -> Result<()> {
        let fx = Fixture::new()?;
        interrupted_merge(&fx)?;
        let jobs = Jobs::new(&fx.room);
        let (_, pending) = jobs.begin_merge_retry(&fx.room, INTERRUPTED)?;
        let head = pending.head.clone();

        // What another process's recovery leaves behind once it has landed the job.
        let candidate = pending.worktree.candidate(&fx.base)?;
        pending.worktree.land(&fx.room, &candidate)?;
        assert_eq!(pending.worktree.cleanup(), None);
        let mut landed = MergeOutcome::new(MergeState::Accepted, "tests passed; landed");
        landed.recovered = true;
        jobs.record_merge(INTERRUPTED, landed.to_value())?;
        let queue = fx.queue()?;
        for path in queue.entries()? {
            queue.remove(&path)?;
        }

        // The review check reads the checkout before the retry has an entry.
        fx.config("[merge]\nreview = 'leader'\n")?;
        let outcome = finish_retry(&fx, &jobs, pending)?;
        assert_eq!(outcome, landed);
        assert!(fx.landed(&head)?);
        let job = jobs.status(Some(&format!("id {INTERRUPTED}")))?;
        assert_eq!(job["status"], "done", "{job}");
        assert_eq!(job["merge"]["state"], "accepted", "{job}");
        Ok(())
    }

    /// Every test run adds a line to the returned file.
    fn count_runs(fx: &Fixture) -> Result<PathBuf> {
        let runs = fx.dir.join("runs");
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\n[tests]\ncommand = 'echo run >> {}'\n",
            runs.display()
        ))?;
        Ok(runs)
    }

    /// The interrupted job as its record shows it; reading it notices the dead process.
    fn interrupted_job(jobs: &Jobs) -> Result<Value> {
        jobs.status(Some(&format!("id {INTERRUPTED}")))
    }

    /// Merges job `b` behind the dead entry of a job the leader settled (#343): only `b` is
    /// tested and lands, and the settled job keeps its record and its checkout.
    fn assert_recovery_drops_the_job(fx: &Fixture, jobs: &Jobs, runs: &Path) -> Result<()> {
        let queue = fx.queue()?;
        let head = entry_of(&queue, INTERRUPTED).expect("the dead entry").head;
        let before = interrupted_job(jobs)?;
        let b = fx.pending("b", "b", "b\n")?;
        let b_head = b.head.clone();

        let second = fx.process("b", b);

        assert_eq!(second.state, MergeState::Accepted, "{second:?}");
        assert!(fx.landed(&b_head)?);
        assert!(!fx.landed(&head)?, "the settled job landed");
        assert_eq!(fs::read_to_string(runs)?, "run\n", "only job b is tested");
        assert!(queue.entries()?.is_empty());
        let after = interrupted_job(jobs)?;
        assert_eq!(after["status"], before["status"], "{after}");
        assert_eq!(after["merge"], before["merge"], "{after}");
        assert!(Worktree::load(&fx.room, INTERRUPTED).is_ok());
        let log = fx.log(INTERRUPTED)?;
        assert!(log.contains("already closed or dismissed"), "{log}");
        Ok(())
    }

    #[test]
    fn recovery_drops_the_entry_of_a_closed_job() -> Result<()> {
        for state in [
            EntryState::Queued,
            EntryState::Testing,
            EntryState::Resolving,
            // The runner died before it moved the branch, so the close still counts.
            EntryState::Landing,
        ] {
            let fx = Fixture::new()?;
            let runs = count_runs(&fx)?;
            interrupted_merge(&fx)?;
            let path = fx.queue()?.entries()?.remove(0);
            let mut entry = read_entry(&path)?.expect("the dead entry");
            entry.state = state;
            write_entry(&path, &entry)?;
            let jobs = Jobs::new(&fx.room);
            assert_eq!(interrupted_job(&jobs)?["status"], "blocked");

            jobs.close_merge(&fx.room, INTERRUPTED, "not wanted", false)?;

            assert_recovery_drops_the_job(&fx, &jobs, &runs)?;
            let job = interrupted_job(&jobs)?;
            assert_eq!(job["status"], "done", "{job}");
            assert_eq!(job["merge"]["reason"], "not wanted", "{job}");
        }
        Ok(())
    }

    #[test]
    fn recovery_drops_the_entry_of_a_job_acknowledged_as_fixed_by_hand() -> Result<()> {
        let fx = Fixture::new()?;
        let landing = hand_merged_job(&fx)?;
        let runs = count_runs(&fx)?;
        interrupted_merge(&fx)?;
        let jobs = Jobs::new(&fx.room);
        assert_eq!(interrupted_job(&jobs)?["status"], "blocked");

        jobs.acknowledge_hand_fix(&landing, "fixed by hand", Some(INTERRUPTED))?;

        assert_recovery_drops_the_job(&fx, &jobs, &runs)?;
        assert_eq!(interrupted_job(&jobs)?["status"], "done");
        Ok(())
    }

    #[test]
    fn recovery_drops_the_entry_of_a_dismissed_job() -> Result<()> {
        let fx = Fixture::new()?;
        let runs = count_runs(&fx)?;
        interrupted_merge(&fx)?;
        let jobs = Jobs::new(&fx.room);

        jobs.dismiss(&format!("id {INTERRUPTED}"))?;

        assert_recovery_drops_the_job(&fx, &jobs, &runs)
    }

    /// Freeing the chair tile leaves the result for the leader, so the job is still recovered.
    #[test]
    fn a_blocked_job_with_only_its_chair_freed_is_still_recovered() -> Result<()> {
        let fx = Fixture::new()?;
        let runs = count_runs(&fx)?;
        interrupted_merge(&fx)?;
        let head = entry_of(&fx.queue()?, INTERRUPTED)
            .expect("the dead entry")
            .head;
        let jobs = Jobs::new(&fx.room);
        jobs.dismiss_as(&format!("id {INTERRUPTED}"), jobs::Dismissal::Chair)?;
        assert_eq!(interrupted_job(&jobs)?["status"], "blocked");

        let b = fx.pending("b", "b", "b\n")?;
        let second = fx.process("b", b);

        assert_eq!(second.state, MergeState::Accepted, "{second:?}");
        assert_eq!(fs::read_to_string(&runs)?, "run\nrun\n");
        assert_landed_and_done(&fx, &jobs, &head)
    }

    /// The leader closes the job while another process, merging job `b`, already tests it.
    #[test]
    fn closing_a_job_during_its_recovery_stops_the_landing() -> Result<()> {
        let fx = Fixture::new()?;
        let go = fx.dir.join("go");
        // The loop also ends once a failed test has removed its directory.
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\nretry_failed_test = false\n[tests]\n\
             command = 'while [ -d {} ] && [ ! -e {} ]; do sleep 0.05; done'\n",
            fx.dir.display(),
            go.display(),
        ))?;
        interrupted_merge(&fx)?;
        let b = fx.pending("b", "b", "b\n")?;
        let b_head = b.head.clone();
        let queue = fx.queue()?;
        let child = fork_merge(&fx, "b", b)?;
        wait_while_alive(child, "the recovery to test the dead entry", || {
            entry_of(&queue, INTERRUPTED)
                .is_some_and(|entry| entry.recovered == 1 && entry.state == EntryState::Testing)
        })?;
        let head = entry_of(&queue, INTERRUPTED)
            .expect("the adopted entry")
            .head;

        let jobs = Jobs::new(&fx.room);
        assert_eq!(interrupted_job(&jobs)?["status"], "blocked");
        jobs.close_merge(&fx.room, INTERRUPTED, "not wanted", false)?;
        wait_while_alive(child, "the recovery to drop the entry", || {
            entry_of(&queue, INTERRUPTED).is_none()
        })?;
        fs::write(&go, "")?;

        assert_eq!(exit_code(child)?, 0, "job b lands");
        assert!(fx.landed(&b_head)?);
        assert!(!fx.landed(&head)?, "the closed job landed");
        let job = interrupted_job(&jobs)?;
        assert_eq!(job["status"], "done", "{job}");
        assert_eq!(job["merge"]["reason"], "not wanted", "{job}");
        Ok(())
    }

    /// A close must not succeed while a runner lands the job, nor once a dead one has moved
    /// the branch: the recovery's record would replace the close reason.
    #[test]
    fn closing_a_job_the_queue_is_landing_is_refused() -> Result<()> {
        let fx = Fixture::new()?;
        count_runs(&fx)?;
        interrupted_merge(&fx)?;
        let queue = fx.queue()?;
        let path = queue.entries()?.remove(0);
        let mut entry = read_entry(&path)?.expect("the dead entry");
        let dead = (entry.pid, entry.birth);
        let pending = PendingMerge::load(&fx.room, INTERRUPTED)?;
        let candidate = pending.worktree.candidate(&fx.base)?;
        entry.state = EntryState::Landing;
        entry.candidate = Some(candidate.clone());
        // A live runner that has not moved the branch yet.
        (entry.pid, entry.birth) = (process::id(), jobs::process_birth(process::id()));
        write_entry(&path, &entry)?;
        let jobs = Jobs::new(&fx.room);
        let before = interrupted_job(&jobs)?;
        assert_eq!(before["status"], "blocked", "{before}");
        let close = || jobs.close_merge(&fx.room, INTERRUPTED, "not wanted", false);

        assert!(close().is_err());

        // It dies after moving the branch and before recording that.
        pending.worktree.land(&fx.room, &candidate)?;
        (entry.pid, entry.birth) = dead;
        write_entry(&path, &entry)?;

        assert!(close().is_err());
        assert_eq!(interrupted_job(&jobs)?["merge"], before["merge"]);

        let second = fx.process("b", fx.pending("b", "b", "b\n")?);

        assert_eq!(second.state, MergeState::Accepted, "{second:?}");
        assert_landed_and_done(&fx, &jobs, &pending.head)
    }

    /// A recovery ahead of `merge retry` can resolve a conflict in the checkout after the retry
    /// sealed it, which moves the head before the retry has the turn.
    #[test]
    fn a_retry_records_the_head_it_merges_when_the_checkout_moved() -> Result<()> {
        let fx = Fixture::new()?;
        count_runs(&fx)?;
        interrupted_merge(&fx)?;
        let jobs = Jobs::new(&fx.room);
        let (_, pending) = jobs.begin_merge_retry(&fx.room, INTERRUPTED)?;
        let moved = commit(&pending.worktree.path, "feature", "resolved work\n")?;

        let outcome = finish_retry(&fx, &jobs, pending)?;

        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert_eq!(outcome.head.as_deref(), Some(moved.as_str()), "{outcome:?}");
        assert_landed_and_done(&fx, &jobs, &moved)
    }

    #[test]
    fn a_holder_killed_after_landing_unverified_keeps_that_status() -> Result<()> {
        let fx = Fixture::new()?;
        let a = fx.pending("a", "a", "a\n")?;
        let b = fx.pending("b", "b", "b\n")?;
        let b_head = b.head.clone();
        // The dead process got as far as the fast-forward.
        let candidate = a.worktree.candidate(&fx.base)?;
        a.worktree.land(&fx.room, &candidate)?;
        let mut entry = fx.dead_entry("a", EntryState::Landing, &a.head, 0);
        entry.candidate = Some(candidate);
        entry.tested_parent = Some(fx.base.clone());
        entry.unverified = Some("no test command is configured".into());
        let queue = fx.queue()?;
        queue.append(&fx.room, &entry)?;

        let second = fx.process("b", b);
        assert_eq!(second.state, MergeState::AcceptedUnverified, "{second:?}");
        assert!(fx.landed(&a.head)? && fx.landed(&b_head)?);
        let log = fx.log("a")?;
        assert!(
            log.contains("recovered outcome: accepted_unverified"),
            "{log}"
        );
        assert!(
            log.contains("Landed before the queue process died. no test command is configured"),
            "{log}"
        );
        assert!(Worktree::load(&fx.room, "a").is_err(), "recovery cleans up");
        assert!(queue.entries()?.is_empty());
        Ok(())
    }

    /// Recovers the first entry, whose process is dead, as the next turn holder does.
    fn recover_first(fx: &Fixture) -> Result<()> {
        let queue = fx.queue()?;
        let path = queue.entries()?.remove(0);
        let entry = read_entry(&path)?.context("the entry is gone")?;
        let turn = queue.try_turn()?.context("the turn is taken")?;
        recover(&queue, &turn, &path, entry, fx.room.path())
    }

    /// Lands `pending` and leaves its entry as a process does that died before it recorded that.
    fn die_after_landing(fx: &Fixture, id: &str, pending: &PendingMerge) -> Result<()> {
        let candidate = pending.worktree.candidate(&fx.head()?)?;
        pending.worktree.land(&fx.room, &candidate)?;
        let mut entry = fx.dead_entry(id, EntryState::Landing, &pending.head, 0);
        entry.candidate = Some(candidate);
        entry.source = Some(pending.worktree.merge_source());
        fx.queue()?.append(&fx.room, &entry)?;
        Ok(())
    }

    /// The cancel has the jobs lock first and saves the record while the landing, which already
    /// looked for a cancel once, waits for that lock.
    #[test]
    fn a_cancel_saved_just_before_the_branch_moves_stops_the_landing() -> Result<()> {
        let fx = Fixture::new()?;
        let pending = fx.pending("a", "a", "a\n")?;
        let candidate = pending.worktree.candidate(&fx.base)?;
        let record = Jobs::new(&fx.room).path("a", "json")?;
        let (locked, ready) = std::sync::mpsc::channel();

        let landed = thread::scope(|scope| -> Result<_> {
            let cancel = scope.spawn(|| {
                Jobs::new(&fx.room).locked(|| {
                    locked.send(())?;
                    thread::sleep(Duration::from_millis(500));
                    let job = json!({"id": "a", "status": "failed", "error": "cancelled"});
                    Ok(fs::write(&record, serde_json::to_vec(&job)?)?)
                })
            });
            ready.recv_timeout(Duration::from_secs(60))?;
            let landed = pending.worktree.land(&fx.room, &candidate);
            cancel.join().expect("cancel thread")?;
            Ok(landed)
        })?;

        assert!(matches!(landed, Err(LandError::Cancelled)), "{landed:?}");
        assert_eq!(fx.head()?, fx.base);
        Ok(())
    }

    /// Kills a process that has the turn while its Git command, which stands for a slow
    /// `git merge`, runs on. That command ends once the returned file exists.
    fn kill_owner_during_git(fx: &Fixture, queue: &Queue) -> Result<PathBuf> {
        let (started, go) = (fx.dir.join("started"), fx.dir.join("go"));
        // The loop also ends once a failed test has removed its directory.
        let alias = format!(
            "alias.slow=!touch {}; while [ -d {} ] && [ ! -e {} ]; do sleep 0.05; done",
            started.display(),
            fx.dir.display(),
            go.display()
        );
        // SAFETY: the child never returns into the test harness; it leaves with `_exit`.
        let owner = match unsafe { fork() }? {
            ForkResult::Child => {
                bound_forked_child();
                let hold = || -> Result<()> {
                    let turn = queue.try_turn()?.context("the turn is taken")?;
                    let args = ["-c", alias.as_str(), "slow"];
                    workspace::worktree_git_holding(&fx.project, args, Some(&turn.lock.0))?;
                    Ok(())
                };
                let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(hold))
                    .map_or(99, |held| i32::from(held.is_err()));
                unsafe { nix::libc::_exit(code) }
            }
            ForkResult::Parent { child } => child,
        };
        wait_until("the owner's Git", || started.exists())?;
        kill(owner, Signal::SIGKILL)?;
        assert!(matches!(waitpid(owner, None)?, WaitStatus::Signaled(..)));
        Ok(go)
    }

    /// Without this the next turn holder could put the job back in the queue, and the Git command
    /// of the dead one would land it after that.
    #[test]
    fn the_turn_stays_locked_until_the_git_of_a_killed_owner_exits() -> Result<()> {
        let fx = Fixture::new()?;
        let queue = fx.queue()?;
        let go = kill_owner_during_git(&fx, &queue)?;

        assert!(queue.try_turn()?.is_none(), "Git still runs");

        fs::write(&go, "")?;
        wait_until("the turn", || {
            queue.try_turn().is_ok_and(|turn| turn.is_some())
        })
    }

    /// The jobs lock went free with the owner, so only the turn says that the branch may still
    /// move.
    #[test]
    fn a_job_the_git_of_a_killed_owner_lands_cannot_be_cancelled_or_closed() -> Result<()> {
        let fx = Fixture::new()?;
        interrupted_merge(&fx)?;
        let queue = fx.queue()?;
        let path = queue.entries()?.remove(0);
        let mut entry = read_entry(&path)?.expect("the dead entry");
        let pending = PendingMerge::load(&fx.room, INTERRUPTED)?;
        entry.state = EntryState::Landing;
        entry.candidate = Some(pending.worktree.candidate(&fx.base)?);
        write_entry(&path, &entry)?;
        let jobs = Jobs::new(&fx.room);
        let record = jobs.path(INTERRUPTED, "json")?;
        let dead = fs::read(&record)?;
        let id = format!("id {INTERRUPTED}");
        let go = kill_owner_during_git(&fx, &queue)?;

        // A batch partner: its own process lives, only the owner of the batch died.
        let mut partner: Value = serde_json::from_slice(&dead)?;
        partner["pid"] = json!(process::id());
        partner["birth"] = json!(jobs::process_birth(process::id()));
        fs::write(&record, serde_json::to_vec(&partner)?)?;
        let error = jobs.cancel(&id).unwrap_err().to_string();
        assert!(error.contains("is landing job"), "{error}");
        assert_eq!(interrupted_job(&jobs)?["status"], "merging");

        // The job whose own process had the turn.
        fs::write(&record, &dead)?;
        assert_eq!(interrupted_job(&jobs)?["status"], "blocked");
        let close = || jobs.close_merge(&fx.room, INTERRUPTED, "not wanted", false);
        assert!(close().is_err());
        assert!(jobs.dismiss(&id).is_err());

        // Git ends without moving the branch, so nothing lands the job any more.
        fs::write(&go, "")?;
        wait_until("the turn", || {
            queue.try_turn().is_ok_and(|turn| turn.is_some())
        })?;
        assert!(close()?.is_some());
        Ok(())
    }

    /// The commit was made after the job was queued, and the checkout cannot be read when the job
    /// gets the turn, but can when the candidate is built.
    #[test]
    fn a_checkout_that_cannot_be_read_does_not_count_as_unchanged() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[merge]\nreview = 'leader'\n")?;
        interrupted_merge(&fx)?;
        let checkout = Worktree::load(&fx.room, INTERRUPTED)?.path;
        commit(&checkout, "undeclared", "more\n")?;
        let mut pending = PendingMerge::load(&fx.room, INTERRUPTED)?;
        let jobs = Jobs::new(&fx.room);
        let queue = fx.queue()?;
        let path = queue.entries()?.remove(0);
        let entry = read_entry(&path)?.context("the entry is gone")?;
        let queued = entry.head.clone();
        let turn = queue.try_turn()?.context("the turn is taken")?;
        let log = MergeLog::new(&fx.room, INTERRUPTED);
        let cancel = Cancel {
            room: fx.room.path(),
            id: INTERRUPTED,
            own: false,
        };
        let mut step = Step {
            room: &fx.room,
            pending: &mut pending,
            log: &log,
            cancel: &cancel,
            turn: &turn,
            path: &path,
            entry,
            partners: Vec::new(),
            resolve: &adapter::resolve_merge_conflict,
        };

        fs::write(checkout.join("seed"), "half written\n")?;
        assert!(step.adopt_head(&jobs, &[], false).is_err());
        assert_eq!(step.entry.head, queued);

        fs::write(checkout.join("seed"), "seed\n")?;
        let review = step.adopt_head(&jobs, &[], false)?.context("no review")?;
        assert_eq!(review.state, MergeState::WaitingForReview);
        Ok(())
    }

    /// The process died after the resolution and before the review rule read it. The resolution
    /// puts an undeclared file back as it was when the job started, which undoes the room's change.
    #[test]
    fn a_resolution_found_after_a_crash_is_compared_with_the_room_it_was_made_on() -> Result<()> {
        for retried in [false, true] {
            let fx = Fixture::new()?;
            fx.config("[merge]\nreview = 'leader'\nsandbox_tests = false\n")?;
            interrupted_merge(&fx)?;
            let jobs = Jobs::new(&fx.room);
            let record = jobs.path(INTERRUPTED, "json")?;
            let mut job: Value = serde_json::from_slice(&fs::read(&record)?)?;
            job["paths"] = json!(["feature"]);
            job["role"] = json!("junior");
            fs::write(&record, serde_json::to_vec(&job)?)?;
            commit(&fx.project, "feature", "room work\n")?;
            let parent = commit(&fx.project, "seed", "leader change\n")?;

            let mut worktree = Worktree::load(&fx.room, INTERRUPTED)?;
            worktree.note_resolution(&parent)?;
            let head = worktree.sealed_head()?;
            let dir = &worktree.path;
            fs::write(dir.join("feature"), "both\n")?;
            git(dir, &["add", "feature"])?;
            let tree = git(dir, &["write-tree"])?;
            let args = [
                "commit-tree",
                &tree,
                "-p",
                &parent,
                "-p",
                &head,
                "-m",
                "resolved",
            ];
            let resolved = git(dir, &args)?;
            git(dir, &["update-ref", "HEAD", &resolved, &head])?;
            let path = fx.queue()?.entries()?.remove(0);
            let mut entry = read_entry(&path)?.context("the entry is gone")?;
            entry.state = EntryState::Queued;
            entry.head = resolved;
            entry.resolution = Some(vec!["feature".into()]);
            write_entry(&path, &entry)?;

            if retried {
                let (_, pending) = jobs.begin_merge_retry(&fx.room, INTERRUPTED)?;
                let outcome = fx.process(INTERRUPTED, pending);
                assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
            } else {
                recover_first(&fx)?;
            }

            assert!(jobs.waiting_for_review(INTERRUPTED), "retried: {retried}");
            assert_eq!(fx.head()?, parent);
            // The leader sees the room's change go.
            let review = jobs.review_diff(&fx.room, &format!("id {INTERRUPTED}"))?;
            assert_eq!(review["base"], parent.as_str());
            let diff = review["diff"].as_str().unwrap_or_default();
            assert!(diff.contains("-leader change"), "{diff}");
        }
        Ok(())
    }

    /// The room branch goes back to the job's starting commit after a conflict was resolved on a
    /// later one (#356): after failed tests, after an approval and failed tests, or while the tests
    /// run. The resolution still holds the discarded room changes, in files the job declared.
    #[test]
    fn a_reset_branch_gets_discarded_room_changes_back_only_after_a_review() -> Result<()> {
        for (approved, during_tests) in [(false, false), (true, false), (false, true)] {
            let case = format!("approved: {approved}, during the tests: {during_tests}");
            let fx = Fixture::new()?;
            let config = |command: &str| {
                fx.config(&format!(
                    "[merge]\nreview = 'leader'\non_conflict = 'same_agent'\n\
                     sandbox_tests = false\nretry_failed_test = false\n\
                     [tests]\ncommand = '{command}'\n"
                ))
            };
            let reset = format!(
                "git -C {} reset -q --hard {}",
                fx.project.display(),
                fx.base
            );
            config(if during_tests {
                reset.as_str()
            } else {
                "false"
            })?;
            let jobs = Jobs::new(&fx.room);
            let pending = fx.pending(INTERRUPTED, "feature", "job work\n")?;
            let checkout = pending.worktree.path.clone();
            // The resolution changes `seed` too, which needs a review when it is not declared.
            let paths = if approved {
                json!(["feature"])
            } else {
                json!(["feature", "seed"])
            };
            let record = jobs.path(INTERRUPTED, "json")?;
            fs::create_dir_all(record.parent().context("no jobs folder")?)?;
            fs::write(
                &record,
                serde_json::to_vec(&json!({
                    "id": INTERRUPTED, "status": "merging", "agent": "codex",
                    "task": "Add feature", "started": Utc::now(), "pid": process::id(),
                    "birth": jobs::process_birth(process::id()), "role": "junior",
                    "paths": paths,
                }))?,
            )?;
            commit(&fx.project, "feature", "room work\n")?;
            let parent = commit(&fx.project, "seed", "leader change\n")?;
            let id = format!("id {INTERRUPTED}");

            let mut outcome = process_with(&fx.room, &jobs, INTERRUPTED, pending, &|_, _, _, _| {
                fs::write(checkout.join("feature"), "both\n")?;
                fs::write(checkout.join("seed"), "leader change\nresolved\n")?;
                Ok(())
            });
            if approved {
                assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
                let review = jobs.review_diff(&fx.room, &id)?;
                assert_eq!(review["base"], parent.as_str());
                let receipt = review["receipt"].as_str().context("no receipt")?;
                let (_, pending, _) = jobs.approve_review(&fx.room, &id, receipt, "Checked")?;
                outcome = fx.process(INTERRUPTED, pending);
            }
            if !during_tests {
                assert_eq!(outcome.tests[0].state, "failed", "{case}: {outcome:?}");
                assert_eq!(fx.head()?, parent, "{case}");
                jobs.finish_merge(INTERRUPTED, false, outcome.reason.clone())?;
                git(&fx.project, &["reset", "-q", "--hard", &fx.base])?;
                config("true")?;
                let (_, pending) = jobs.begin_merge_retry(&fx.room, INTERRUPTED)?;
                outcome = fx.process(INTERRUPTED, pending);
            }

            assert_eq!(
                outcome.state,
                MergeState::WaitingForReview,
                "{case}: {outcome:?}"
            );
            assert_eq!(fx.head()?, fx.base, "{case}");
            let why = jobs.review_reason_of(INTERRUPTED).unwrap_or_default();
            assert!(why.contains("discarded"), "{case}: {why}");
            // The leader sees the discarded change come back, and an approval of that lands.
            let review = jobs.review_diff(&fx.room, &id)?;
            assert_eq!(review["base"], fx.base.as_str(), "{case}");
            let diff = review["diff"].as_str().unwrap_or_default();
            assert!(diff.contains("+leader change"), "{case}: {diff}");
            config("true")?;
            let receipt = review["receipt"].as_str().context("no receipt")?;
            let landed = approve_review(&fx.room, &id, receipt, "Bring it back")?;
            assert_eq!(landed["merge"]["state"], "accepted", "{case}: {landed}");
            assert_eq!(
                fs::read_to_string(fx.project.join("seed"))?,
                "leader change\nresolved\n"
            );
        }
        Ok(())
    }

    #[test]
    fn an_ignored_file_declared_only_as_an_edit_is_kept_when_the_code_lands() -> Result<()> {
        let fx = Fixture::new()?;
        commit(&fx.project, ".gitignore", "*.out\n")?;
        let pending = fx.pending("a", "feature", "job work\n")?;
        let record = Jobs::new(&fx.room).path("a", "json")?;
        fs::create_dir_all(record.parent().context("no jobs folder")?)?;
        fs::write(
            &record,
            serde_json::to_vec(&json!({
                "id": "a", "status": "merging", "agent": "codex", "task": "Add feature",
                "started": Utc::now(), "pid": process::id(),
                "birth": jobs::process_birth(process::id()),
                "access": {"edit": ["feature", "audit.out", "build/"]},
            }))?,
        )?;
        let checkout = pending.worktree.path.clone();
        fs::write(checkout.join("audit.out"), "report\n")?;
        fs::create_dir(checkout.join("build"))?;
        fs::write(checkout.join("build/cache.out"), "build output\n")?;

        let outcome = fx.process("a", pending);

        assert!(outcome.state.landed(), "{outcome:?}");
        assert_eq!(outcome.warning, None);
        let kept = fx.room.path().join("deliverables");
        assert_eq!(fs::read_to_string(kept.join("audit.out"))?, "report\n");
        assert!(!kept.join("build").exists());
        assert!(!checkout.exists());
        Ok(())
    }

    /// The process died after it queued the job, and the checkout has another commit since. The
    /// job needed no review for the first one.
    #[test]
    fn a_commit_made_after_queueing_is_not_adopted_without_the_review_rule() -> Result<()> {
        for changed in [false, true] {
            let fx = Fixture::new()?;
            fx.config("[merge]\nreview = 'leader'\nsandbox_tests = false\n")?;
            interrupted_merge(&fx)?;
            let jobs = Jobs::new(&fx.room);
            let record = jobs.path(INTERRUPTED, "json")?;
            let mut job: Value = serde_json::from_slice(&fs::read(&record)?)?;
            job["paths"] = json!(["feature"]);
            job["role"] = json!("junior");
            fs::write(&record, serde_json::to_vec(&job)?)?;
            if changed {
                let checkout = Worktree::load(&fx.room, INTERRUPTED)?.path;
                commit(&checkout, "undeclared", "more\n")?;
            }

            recover_first(&fx)?;

            assert_eq!(jobs.waiting_for_review(INTERRUPTED), changed);
            assert_eq!(fx.head()? == fx.base, changed, "only the queued commit");
            assert_eq!(Worktree::load(&fx.room, INTERRUPTED).is_ok(), changed);
            assert!(fx.queue()?.entries()?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn an_ignored_report_beside_code_is_kept_when_the_code_lands() -> Result<()> {
        for recovered in [false, true] {
            let fx = Fixture::new()?;
            commit(&fx.project, ".gitignore", "/deliverables/\n")?;
            let pending = fx.pending("a", "feature", "job work\n")?;
            let (head, checkout) = (pending.head.clone(), pending.worktree.path.clone());
            fs::create_dir(checkout.join("deliverables"))?;
            fs::write(checkout.join("deliverables/audit.md"), "report\n")?;
            let copy = fx.room.path().join("deliverables/audit.md");

            if recovered {
                die_after_landing(&fx, "a", &pending)?;
                recover_first(&fx)?;
            } else {
                let outcome = fx.process("a", pending);
                assert!(outcome.state.landed(), "{outcome:?}");
                assert_eq!(outcome.warning, None);
                let reason = outcome.reason.unwrap_or_default();
                assert!(reason.contains(&copy.display().to_string()), "{reason}");
            }

            assert!(fx.landed(&head)?);
            assert_eq!(fs::read_to_string(&copy)?, "report\n");
            assert!(!checkout.exists(), "recovered: {recovered}");
        }
        Ok(())
    }

    #[test]
    fn recovery_of_a_single_landing_keeps_a_newer_commit() -> Result<()> {
        let fx = Fixture::new()?;
        let pending = fx.pending("a", "a", "a\n")?;
        let checkout = pending.worktree.path.clone();
        die_after_landing(&fx, "a", &pending)?;
        let later = commit(&checkout, "later", "later\n")?;

        recover_first(&fx)?;

        assert!(fx.landed(&pending.head)?);
        assert_eq!(git(&checkout, &["rev-parse", "HEAD"])?, later);
        let log = fx.log("a")?;
        assert!(log.contains("recovered outcome: accepted"), "{log}");
        assert!(fx.queue()?.entries()?.is_empty());
        Ok(())
    }

    /// The jobs of the batch tests.
    const BATCHED: [&str; 2] = ["r2abc", "r3abc"];
    /// The same two and the jobs behind them.
    const QUEUED: [&str; 5] = ["r2abc", "r3abc", "r4abc", "r5abc", "r6abc"];

    /// Queued jobs whose processes died, and a merge commit that holds all of them.
    struct Pair {
        ids: Vec<&'static str>,
        queue: Queue,
        entries: Vec<PathBuf>,
        heads: Vec<String>,
        candidate: String,
    }

    impl Pair {
        fn new(fx: &Fixture) -> Result<Self> {
            Self::of(fx, &BATCHED)
        }

        fn of(fx: &Fixture, ids: &[&'static str]) -> Result<Self> {
            let queue = fx.queue()?;
            let records = fx.room.path().join("jobs");
            fs::create_dir_all(&records)?;
            let mut candidate = fx.base.clone();
            let (mut entries, mut heads) = (Vec::new(), Vec::new());
            for &id in ids {
                let pending = fx.pending(id, id, "job work\n")?;
                let entry = fx.dead_entry(id, EntryState::Queued, &pending.head, 0);
                entries.push(queue.append(&fx.room, &entry)?);
                fs::write(
                    records.join(format!("{id}.json")),
                    serde_json::to_vec(&json!({
                        "id": id, "status": "merging", "agent": "codex", "task": "Add a file",
                        "started": Utc::now(), "pid": entry.pid, "birth": entry.birth,
                    }))?,
                )?;
                candidate = pending
                    .worktree
                    .candidate(&candidate)?
                    .commit()
                    .context("the jobs do not merge")?
                    .to_owned();
                heads.push(pending.head);
            }
            Ok(Self {
                ids: ids.to_vec(),
                queue,
                entries,
                heads,
                candidate,
            })
        }

        fn batch<'a>(&'a self, fx: &Fixture, turn: &'a Turn) -> Result<batch::Batch<'a>> {
            let members = self
                .entries
                .iter()
                .map(|path| {
                    let entry = read_entry(path)?.context("the entry is gone")?;
                    let pending = PendingMerge::load(&fx.room, &entry.id)?;
                    batch::Member::new(path, &entry, &pending)
                })
                .collect::<Result<Vec<_>>>()?;
            batch::Batch::create(&fx.room, &self.queue, turn, &fx.base, members)
        }

        fn turn(&self) -> Result<Turn> {
            self.queue.try_turn()?.context("the turn is taken")
        }

        fn land(&self, fx: &Fixture) -> Result<()> {
            let args = ["merge", "-q", "--ff-only", self.candidate.as_str()];
            git(&fx.project, &args).map(|_| ())
        }

        /// Leaves the batch as an owner that died in `stage` does: the record stays and the turn
        /// is free. `landed` says whether the room branch had moved.
        fn stop_at(&self, fx: &Fixture, stage: batch::Stage, landed: bool) -> Result<()> {
            let turn = self.turn()?;
            let mut running = self.batch(fx, &turn)?;
            if stage != batch::Stage::Building {
                running.start_tests(&self.candidate)?;
            }
            if matches!(stage, batch::Stage::Landing | batch::Stage::Landed) {
                running.start_landing(None)?;
            }
            if landed {
                self.land(fx)?;
            }
            if stage == batch::Stage::Landed {
                running.landed()?;
            }
            Ok(())
        }

        fn recover(&self, fx: &Fixture) -> Result<()> {
            batch::recover(&self.queue, &self.turn()?, &fx.room)
        }

        fn assert_back_in_the_queue(&self) -> Result<()> {
            assert!(!batch::path(&self.queue).exists());
            assert_eq!(self.queue.entries()?, self.entries);
            for path in &self.entries {
                let entry = read_entry(path)?.expect("the entry");
                assert_eq!(entry.state, EntryState::Queued);
                assert!(entry.candidate.is_none() && entry.tested_parent.is_none());
                assert!(entry.alone, "no batch may take it again");
            }
            Ok(())
        }

        fn assert_landed_and_done(&self, fx: &Fixture) -> Result<()> {
            let jobs = Jobs::new(&fx.room);
            for (id, head) in self.ids.iter().zip(&self.heads) {
                assert!(fx.landed(head)?, "{id}");
                let job = jobs.status(Some(&format!("id {id}")))?;
                assert_eq!(job["status"], "done", "{job}");
                assert_eq!(job["merge"]["state"], "accepted", "{job}");
                assert!(Worktree::load(&fx.room, id).is_err(), "{id}");
            }
            assert!(self.queue.entries()?.is_empty());
            assert!(!batch::path(&self.queue).exists());
            Ok(())
        }
    }

    #[test]
    fn a_batch_that_did_not_land_goes_back_and_each_job_lands_alone() -> Result<()> {
        for stage in [
            batch::Stage::Building,
            batch::Stage::Testing,
            batch::Stage::Landing,
        ] {
            let fx = Fixture::new()?;
            let runs = count_runs(&fx)?;
            let pair = Pair::new(&fx)?;
            pair.stop_at(&fx, stage, false)?;

            pair.recover(&fx)?;

            assert_eq!(fx.head()?, fx.base, "{stage:?}");
            pair.assert_back_in_the_queue()?;
            let log = fx.log(BATCHED[1])?;
            assert!(log.contains("back in the queue"), "{log}");

            let child = fork_merge(&fx, "c", fx.pending("c", "c", "c\n")?)?;
            assert_eq!(exit_code(child)?, 0, "job c lands");
            assert_eq!(fs::read_to_string(&runs)?, "run\nrun\nrun\n", "{stage:?}");
            pair.assert_landed_and_done(&fx)?;
        }
        Ok(())
    }

    #[test]
    fn a_landed_batch_is_recorded_once_and_never_lands_again() -> Result<()> {
        for stage in [batch::Stage::Landing, batch::Stage::Landed] {
            let fx = Fixture::new()?;
            let runs = count_runs(&fx)?;
            let pair = Pair::new(&fx)?;
            pair.stop_at(&fx, stage, true)?;

            pair.recover(&fx)?;

            pair.assert_landed_and_done(&fx)?;
            assert_eq!(fx.head()?, pair.candidate, "{stage:?}");
            assert!(!runs.exists(), "recovery runs no tests");
            let jobs = Jobs::new(&fx.room);
            for id in BATCHED {
                let merge = jobs.merge_value(id).expect("the merge outcome");
                assert_eq!(merge["recovered"], true, "{merge}");
                assert_eq!(merge["from"], fx.base.as_str(), "{merge}");
                assert_eq!(merge["to"], pair.candidate.as_str(), "{merge}");
                assert!(merge["warning"].is_null(), "{merge}");
            }
            pair.recover(&fx)?;
            assert_eq!(fx.head()?, pair.candidate, "{stage:?}");
        }
        Ok(())
    }

    #[test]
    fn the_next_merge_recovers_a_landed_batch_before_its_own_job() -> Result<()> {
        let fx = Fixture::new()?;
        let runs = count_runs(&fx)?;
        let pair = Pair::new(&fx)?;
        pair.stop_at(&fx, batch::Stage::Landing, true)?;

        let child = fork_merge(&fx, "c", fx.pending("c", "c", "c\n")?)?;

        assert_eq!(exit_code(child)?, 0, "job c lands");
        assert_eq!(fs::read_to_string(&runs)?, "run\n", "only job c is tested");
        pair.assert_landed_and_done(&fx)
    }

    #[test]
    fn a_partly_recorded_batch_keeps_what_was_recorded() -> Result<()> {
        // The owner died before or after the batch record knew about the first job's outcome.
        for settled in [false, true] {
            let fx = Fixture::new()?;
            let pair = Pair::new(&fx)?;
            let jobs = Jobs::new(&fx.room);
            let mut done = MergeOutcome::new(MergeState::Accepted, "tests passed; landed");
            done.to = Some(pair.candidate.clone());
            {
                let turn = pair.turn()?;
                let mut running = pair.batch(&fx, &turn)?;
                running.start_tests(&pair.candidate)?;
                running.start_landing(None)?;
                pair.land(&fx)?;
                running.landed()?;
                assert_eq!(Worktree::load(&fx.room, BATCHED[0])?.cleanup(), None);
                jobs.record_merge(BATCHED[0], done.to_value())?;
                jobs.finish_merge(BATCHED[0], true, None)?;
                if settled {
                    running.settle(&pair.entries[0])?;
                }
                assert!(running.close().is_err(), "the second job is not recorded");
            }

            pair.recover(&fx)?;

            pair.assert_landed_and_done(&fx)?;
            assert_eq!(jobs.merge_value(BATCHED[0]), Some(done.to_value()));
            let second = jobs.merge_value(BATCHED[1]).expect("the merge outcome");
            assert_eq!(second["recovered"], true, "{second}");
        }
        Ok(())
    }

    #[test]
    fn a_batch_record_that_cannot_be_read_stops_the_queue_with_the_reason() -> Result<()> {
        for text in ["{", "{\"version\": 2}"] {
            let fx = Fixture::new()?;
            let record = batch::path(&fx.queue()?);
            fs::write(&record, text)?;

            let child = fork_merge(&fx, "c", fx.pending("c", "c", "c\n")?)?;

            assert_ne!(exit_code(child)?, 0, "job c must not land");
            let log = fx.log("c")?;
            assert!(log.contains("outcome: blocked"), "{log}");
            assert!(log.contains("batch.json cannot be read"), "{log}");
            assert_eq!(fx.head()?, fx.base);
            assert_eq!(fs::read_to_string(&record)?, text);
            assert!(Worktree::load(&fx.room, "c").is_ok());
        }
        Ok(())
    }

    /// The record says the batch landed and Git says the branch does not hold it: neither
    /// landing it again nor calling it done is safe.
    #[test]
    fn a_landed_batch_that_left_the_branch_stops_the_queue() -> Result<()> {
        let fx = Fixture::new()?;
        let pair = Pair::new(&fx)?;
        pair.stop_at(&fx, batch::Stage::Landed, true)?;
        git(&fx.project, &["reset", "-q", "--hard", &fx.base])?;

        let error = format!("{:#}", pair.recover(&fx).unwrap_err());

        assert!(error.contains("no longer on it"), "{error}");
        assert_eq!(fx.head()?, fx.base);
        assert_eq!(pair.queue.entries()?, pair.entries);
        assert!(batch::path(&pair.queue).exists());
        Ok(())
    }

    #[test]
    fn recovery_does_not_bring_back_a_job_that_left_the_queue() -> Result<()> {
        let fx = Fixture::new()?;
        let pair = Pair::new(&fx)?;
        pair.stop_at(&fx, batch::Stage::Testing, false)?;
        pair.queue.remove(&pair.entries[1])?;

        pair.recover(&fx)?;

        assert_eq!(pair.queue.entries()?, pair.entries[..1]);
        assert!(!batch::path(&pair.queue).exists());
        Ok(())
    }

    #[test]
    fn recovery_keeps_a_checkout_with_a_commit_that_did_not_land() -> Result<()> {
        let fx = Fixture::new()?;
        let pair = Pair::new(&fx)?;
        pair.stop_at(&fx, batch::Stage::Landing, true)?;
        let checkout = Worktree::load(&fx.room, BATCHED[1])?.path;
        let later = commit(&checkout, "later", "later\n")?;

        pair.recover(&fx)?;

        assert_eq!(git(&checkout, &["rev-parse", "HEAD"])?, later);
        let merge = Jobs::new(&fx.room)
            .merge_value(BATCHED[1])
            .expect("the merge outcome");
        assert_eq!(merge["state"], "accepted", "{merge}");
        let warning = merge["warning"].as_str().unwrap_or_default();
        assert!(warning.contains("kept the checkout"), "{merge}");
        Ok(())
    }

    #[test]
    fn a_batch_does_not_land_a_job_closed_or_without_its_approval() -> Result<()> {
        for approval in [false, true] {
            let fx = Fixture::new()?;
            let pair = Pair::new(&fx)?;
            if approval {
                // Queued with an approval that the job record no longer has.
                let mut entry = read_entry(&pair.entries[1])?.expect("the entry");
                entry.approved_at = Some(Utc::now());
                write_entry(&pair.entries[1], &entry)?;
            }
            let turn = pair.turn()?;
            let mut running = pair.batch(&fx, &turn)?;
            running.start_tests(&pair.candidate)?;
            if !approval {
                let jobs = Jobs::new(&fx.room);
                // Reading the job notices its dead process.
                jobs.status(Some(&format!("id {}", BATCHED[1])))?;
                jobs.close_merge(&fx.room, BATCHED[1], "not wanted", false)?;
            }

            let error = format!("{:#}", running.start_landing(None).unwrap_err());

            let expected = if approval { "approval" } else { "closed" };
            assert!(error.contains(expected), "{error}");
            running.close()?;
            assert_eq!(fx.head()?, fx.base);
            pair.assert_back_in_the_queue()?;
        }
        Ok(())
    }

    #[test]
    fn closing_a_job_a_live_batch_is_landing_is_refused() -> Result<()> {
        let fx = Fixture::new()?;
        let pair = Pair::new(&fx)?;
        let turn = pair.turn()?;
        let mut running = pair.batch(&fx, &turn)?;
        running.start_tests(&pair.candidate)?;
        running.start_landing(None)?;
        let jobs = Jobs::new(&fx.room);
        for id in BATCHED {
            // The job's own process is dead; the one that lands the batch is this one.
            let job = jobs.status(Some(&format!("id {id}")))?;
            assert_eq!(job["status"], "blocked", "{job}");
            assert!(
                jobs.close_merge(&fx.room, id, "not wanted", false).is_err(),
                "{id}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_batch_is_refused_beside_another_or_with_one_job_or_a_foreign_candidate() -> Result<()> {
        let fx = Fixture::new()?;
        let pair = Pair::new(&fx)?;
        let turn = pair.turn()?;
        let entry = read_entry(&pair.entries[0])?.expect("the entry");
        let pending = PendingMerge::load(&fx.room, BATCHED[0])?;
        let one = vec![batch::Member::new(&pair.entries[0], &entry, &pending)?];
        assert!(batch::Batch::create(&fx.room, &pair.queue, &turn, &fx.base, one).is_err());
        assert!(!batch::path(&pair.queue).exists());

        let mut running = pair.batch(&fx, &turn)?;
        assert!(pair.batch(&fx, &turn).is_err());
        // It leaves the second job out.
        assert!(running.start_tests(&pair.heads[0]).is_err());
        running.close()?;
        pair.assert_back_in_the_queue()
    }

    /// As [`fork_merge`], for a job with a record that names the child as its process. The child
    /// also ends the job, as a call does. Exit code 0 means accepted, else see [`code_of`].
    fn fork_job(fx: &Fixture, id: &str, pending: PendingMerge) -> Result<Pid> {
        // SAFETY: the child never returns into the test harness; it leaves with `_exit`.
        match unsafe { fork() }? {
            ForkResult::Child => {
                bound_forked_child();
                let run = || -> Result<i32> {
                    let pid = process::id();
                    let records = fx.room.path().join("jobs");
                    fs::create_dir_all(&records)?;
                    fs::write(
                        records.join(format!("{id}.json")),
                        serde_json::to_vec(&json!({
                            "id": id, "status": "merging", "agent": "codex", "task": "Add a file",
                            "started": Utc::now(), "pid": pid, "birth": jobs::process_birth(pid),
                        }))?,
                    )?;
                    let outcome = fx.process(id, pending);
                    let state = outcome.state;
                    Jobs::new(&fx.room).finish_merge(id, state.landed(), outcome.reason)?;
                    Ok(code_of(state))
                };
                let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
                    .map_or(99, |code| code.unwrap_or(98));
                unsafe { nix::libc::_exit(code) }
            }
            ForkResult::Parent { child } => Ok(child),
        }
    }

    fn code_of(state: MergeState) -> i32 {
        match state {
            MergeState::Accepted => 0,
            state => 10 + state as i32,
        }
    }

    /// Queues a job for each of [`BATCHED`], see [`queue_jobs`].
    fn queue_two(fx: &Fixture, files: [(&str, &str); 2]) -> Result<(Vec<String>, Vec<Pid>)> {
        queue_jobs(fx, &files)
    }

    /// As [`queue_in_line`], with `[merge] batch` turned on.
    fn queue_jobs(fx: &Fixture, files: &[(&str, &str)]) -> Result<(Vec<String>, Vec<Pid>)> {
        fx.batch_on()?;
        queue_in_line(fx, files)
    }

    /// Queues a job for each file, changing it, with the ids of [`QUEUED`] in that order, while
    /// nobody can have the turn, so that the first one finds the others behind it. Returns their
    /// commits and their processes, which go on once this returns.
    fn queue_in_line(fx: &Fixture, files: &[(&str, &str)]) -> Result<(Vec<String>, Vec<Pid>)> {
        let queue = fx.queue()?;
        let turn = queue.try_turn()?.context("the turn is taken")?;
        let (mut heads, mut children) = (Vec::new(), Vec::new());
        for (id, &(file, content)) in QUEUED.into_iter().zip(files) {
            let pending = fx.pending(id, file, content)?;
            heads.push(pending.head.clone());
            children.push(fork_job(fx, id, pending)?);
            wait_until("the queue entry", || entry_of(&queue, id).is_some())?;
        }
        drop(turn);
        Ok((heads, children))
    }

    /// Nothing of a batch is left behind, and the queue is empty.
    fn assert_queue_is_clean(fx: &Fixture) -> Result<()> {
        let queue = fx.queue()?;
        assert!(queue.entries()?.is_empty());
        assert!(!batch::path(&queue).exists());
        Ok(())
    }

    #[test]
    fn two_queued_jobs_are_tested_once_and_land_as_one_merge_commit() -> Result<()> {
        let fx = Fixture::new()?;
        let runs = count_runs(&fx)?;

        let (heads, children) = queue_two(&fx, [("one", "1\n"), ("two", "2\n")])?;
        for child in children {
            assert_eq!(exit_code(child)?, 0);
        }

        assert_eq!(fs::read_to_string(&runs)?, "run\n", "one run for both");
        // The branch moved by one merge commit, and each job keeps its own commit inside it.
        assert_eq!(git(&fx.project, &["rev-parse", "HEAD^1"])?, fx.base);
        let subjects = git(&fx.project, &["log", "--format=%s"])?;
        assert!(
            subjects.starts_with("Merge roomia chair jobs r2abc and r3abc\n"),
            "{subjects}"
        );
        assert!(
            subjects.contains("Merge roomia chair job r3abc\n"),
            "{subjects}"
        );
        let jobs = Jobs::new(&fx.room);
        let landed = fx.head()?;
        for (index, id) in BATCHED.into_iter().enumerate() {
            assert!(fx.landed(&heads[index])?, "{id}");
            assert_eq!(jobs.status(Some(&format!("id {id}")))?["status"], "done");
            let merge = jobs.merge_value(id).expect("the merge outcome");
            assert_eq!(merge["state"], "accepted", "{merge}");
            assert_eq!(merge["head"], heads[index].as_str(), "{merge}");
            assert_eq!(merge["from"], fx.base.as_str(), "{merge}");
            assert_eq!(merge["to"], landed.as_str(), "{merge}");
            assert_eq!(merge["batch"], json!([BATCHED[1 - index]]), "{merge}");
            assert_eq!(merge["recovered"], false, "{merge}");
            assert!(merge["warning"].is_null(), "{merge}");
            assert!(Worktree::load(&fx.room, id).is_err(), "{id}");
        }
        assert_queue_is_clean(&fx)
    }

    #[test]
    fn without_the_batch_setting_every_queued_job_is_tested_and_lands_alone() -> Result<()> {
        let fx = Fixture::new()?;
        let runs = count_runs(&fx)?;

        let (heads, children) = queue_in_line(&fx, &[("one", "1\n"), ("two", "2\n")])?;
        for child in children {
            assert_eq!(exit_code(child)?, 0);
        }

        assert_eq!(fs::read_to_string(&runs)?, "run\nrun\n", "one run for each");
        for (id, head) in BATCHED.into_iter().zip(&heads) {
            assert!(fx.landed(head)?, "{id}");
            let merge = merge_of(&fx, id);
            assert_eq!(merge["state"], "accepted", "{merge}");
            assert!(merge["batch"].is_null(), "{merge}");
            let log = fx.log(id)?;
            assert!(!log.contains("batch"), "{log}");
        }
        assert_queue_is_clean(&fx)
    }

    /// Somebody looks at the tested commit in the room checkout. The room branch did not move, so
    /// nothing landed, although `HEAD` holds the candidate.
    #[test]
    fn a_candidate_checked_out_detached_during_the_test_did_not_land() -> Result<()> {
        let fx = Fixture::new()?;
        let go = fx.dir.join("go");
        // The loop also ends once a failed test has removed its directory.
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\n[tests]\n\
             command = 'while [ -d {} ] && [ ! -e {} ]; do sleep 0.05; done'\n",
            fx.dir.display(),
            go.display(),
        ))?;
        let (_, children) = queue_two(&fx, [("one", "1\n"), ("two", "2\n")])?;
        let queue = fx.queue()?;
        let mut candidate = None;
        wait_until("the batch test", || {
            candidate = entry_of(&queue, BATCHED[1])
                .filter(|entry| entry.state == EntryState::Testing)
                .and_then(|entry| entry.candidate?.commit().map(str::to_owned));
            candidate.is_some()
        })?;
        let candidate = candidate.context("no candidate")?;
        git(&fx.project, &["checkout", "-q", "--detach", &candidate])?;
        fs::write(&go, "")?;

        for (id, child) in BATCHED.into_iter().zip(children) {
            assert_ne!(exit_code(child)?, 0, "{id} did not land");
            assert!(Worktree::load(&fx.room, id).is_ok(), "{id}");
        }
        assert_eq!(git(&fx.project, &["rev-parse", "main"])?, fx.base);
        assert_queue_is_clean(&fx)
    }

    #[test]
    fn a_batch_that_fails_its_tests_is_tried_again_one_job_at_a_time() -> Result<()> {
        let fx = Fixture::new()?;
        let runs = fx.dir.join("runs");
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\nretry_failed_test = false\n[tests]\n\
             command = 'echo run >> {}; test ! -e bad'\n",
            runs.display()
        ))?;

        let (heads, children) = queue_two(&fx, [("good", "1\n"), ("bad", "2\n")])?;

        assert_eq!(exit_code(children[0])?, 0, "the good job lands");
        assert_eq!(exit_code(children[1])?, code_of(MergeState::TestsFailed));
        // Together, then each one alone. The second attempt of the pair would add a run.
        assert_eq!(fs::read_to_string(&runs)?, "run\nrun\nrun\n");
        assert_eq!(fx.head()?, heads[0]);
        assert!(!fx.landed(&heads[1])?);
        let jobs = Jobs::new(&fx.room);
        for id in BATCHED {
            assert!(jobs.merges_alone(id), "{id} may join a batch again");
            let log = fx.log(id)?;
            assert!(log.contains("did not land"), "{log}");
        }
        let failed = jobs.status(Some(&format!("id {}", BATCHED[1])))?;
        assert_eq!(failed["status"], "blocked", "{failed}");
        assert_eq!(failed["merge"]["state"], "tests_failed", "{failed}");
        assert!(Worktree::load(&fx.room, BATCHED[1]).is_ok());
        assert_queue_is_clean(&fx)
    }

    /// Sets a `cargo test` that adds the files of the commit it tests, as one line, to the
    /// returned file, then runs the shell lines `check`. There `broken FILE` ends the run with a
    /// compile error in that file.
    fn fake_cargo(fx: &Fixture, check: &str) -> Result<PathBuf> {
        let runs = fx.dir.join("runs");
        let bin = fx.dir.join("bin");
        fs::create_dir(&bin)?;
        let cargo = bin.join("cargo");
        fs::write(
            &cargo,
            format!(
                "#!/bin/sh\necho * >> '{}'\nbroken() {{\nprintf '%s\\n' \
                 'error[E0425]: cannot find value `x` in this scope' \" --> $1:1:1\" \
                 'error: could not compile `calc` (lib) due to 1 previous error'\nexit 101\n}}\n\
                 {check}\nexit 0\n",
                runs.display()
            ),
        )?;
        crate::make_test_program(&cargo)?;
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\nretry_failed_test = false\n[tests]\n\
             command = 'cargo test'\n[tests.env]\nPATH = {bin:?}\n"
        ))?;
        Ok(runs)
    }

    /// The files of each tested commit, one line per run, from a command that is not cargo and
    /// fails when `bad` is one of them.
    fn plain_command(fx: &Fixture) -> Result<PathBuf> {
        let runs = fx.dir.join("runs");
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\nretry_failed_test = false\n[tests]\n\
             command = 'echo * >> {}; test ! -e bad'\n",
            runs.display()
        ))?;
        Ok(runs)
    }

    fn merge_of(fx: &Fixture, id: &str) -> Value {
        Jobs::new(&fx.room)
            .merge_value(id)
            .expect("the merge outcome")
    }

    #[test]
    fn up_to_four_queued_jobs_are_tested_once_and_a_fifth_waits() -> Result<()> {
        let fx = Fixture::new()?;
        let runs = plain_command(&fx)?;

        let files = ["a", "b", "c", "d", "e"].map(|file| (file, "1\n"));
        let (heads, children) = queue_jobs(&fx, &files)?;
        for child in children {
            assert_eq!(exit_code(child)?, 0);
        }

        assert_eq!(
            fs::read_to_string(&runs)?,
            "a b c d seed\na b c d e seed\n",
            "one run for the first four"
        );
        let jobs = Jobs::new(&fx.room);
        for (id, head) in QUEUED.into_iter().zip(&heads) {
            assert!(fx.landed(head)?, "{id}");
            assert_eq!(jobs.status(Some(&format!("id {id}")))?["status"], "done");
        }
        let landed = merge_of(&fx, QUEUED[0]);
        assert_eq!(landed["from"], fx.base.as_str(), "{landed}");
        for (index, id) in QUEUED[..4].iter().enumerate() {
            let mut others = QUEUED[..4].to_vec();
            others.remove(index);
            let merge = merge_of(&fx, id);
            assert_eq!(merge["batch"], json!(others), "{merge}");
            assert_eq!(merge["to"], landed["to"], "{merge}");
        }
        assert!(merge_of(&fx, QUEUED[4])["batch"].is_null());
        assert_queue_is_clean(&fx)
    }

    #[test]
    fn the_job_a_failed_batch_points_to_is_tested_alone_after_the_rest_landed() -> Result<()> {
        for culprit in 0..3 {
            let fx = Fixture::new()?;
            let runs = fake_cargo(&fx, "[ -e bad ] && broken bad")?;
            let mut files = vec![("one", "1\n"), ("two", "2\n")];
            files.insert(culprit, ("bad", "3\n"));

            let (heads, children) = queue_jobs(&fx, &files)?;

            for (index, child) in children.into_iter().enumerate() {
                let expected = if index == culprit {
                    code_of(MergeState::TestsFailed)
                } else {
                    0
                };
                assert_eq!(exit_code(child)?, expected, "job {index}");
                assert_eq!(fx.landed(&heads[index])?, index != culprit);
            }
            // All, the rest in one run, then the named job on the new head.
            assert_eq!(
                fs::read_to_string(&runs)?,
                "bad one seed two\none seed two\nbad one seed two\n",
                "culprit {culprit}"
            );
            let mut rest = QUEUED[..3].to_vec();
            let id = rest.remove(culprit);
            assert_eq!(merge_of(&fx, rest[0])["batch"], json!([rest[1]]));
            let failed = Jobs::new(&fx.room).status(Some(&format!("id {id}")))?;
            assert_eq!(failed["status"], "blocked", "{failed}");
            assert_eq!(failed["merge"]["state"], "tests_failed", "{failed}");
            let reason = failed["merge"]["reason"].as_str().unwrap_or_default();
            let batch = format!("in a merge batch with jobs {} and {}", rest[0], rest[1]);
            assert!(reason.contains(&batch), "{reason}");
            assert!(reason.contains("at bad:1:1"), "{reason}");
            assert!(Worktree::load(&fx.room, id).is_ok());
            assert_queue_is_clean(&fx)?;
        }
        Ok(())
    }

    #[test]
    fn a_job_named_by_mistake_still_lands() -> Result<()> {
        let fx = Fixture::new()?;
        // `breaker` is at fault, but the error shows up in `named` while that file is there.
        let runs = fake_cargo(
            &fx,
            "[ -e breaker ] || exit 0\n[ -e named ] && broken named\nbroken breaker",
        )?;

        let files = ["named", "breaker", "good"].map(|file| (file, "1\n"));
        let (heads, children) = queue_jobs(&fx, &files)?;

        assert_eq!(exit_code(children[0])?, 0, "the named job lands");
        assert_eq!(exit_code(children[1])?, code_of(MergeState::TestsFailed));
        assert_eq!(exit_code(children[2])?, 0, "the good job lands");
        assert_eq!(
            fs::read_to_string(&runs)?,
            "breaker good named seed\nbreaker good seed\ngood seed\nbreaker good seed\n\
             good named seed\n"
        );
        assert!(fx.landed(&heads[0])? && fx.landed(&heads[2])?);
        assert!(!fx.landed(&heads[1])?);
        let log = fx.log(QUEUED[0])?;
        assert!(
            log.contains("the failure points to job r2abc"),
            "it was named: {log}"
        );
        assert!(!log.contains("outcome: tests_failed"), "{log}");
        assert_eq!(merge_of(&fx, QUEUED[0])["state"], "accepted");
        assert_queue_is_clean(&fx)
    }

    #[test]
    fn a_failed_batch_that_points_to_no_job_is_cut_in_half() -> Result<()> {
        let fx = Fixture::new()?;
        let runs = plain_command(&fx)?;

        let files = ["one", "two", "three", "bad"].map(|file| (file, "1\n"));
        let (heads, children) = queue_jobs(&fx, &files)?;

        for (index, child) in children.into_iter().enumerate() {
            let expected = if index == 3 {
                code_of(MergeState::TestsFailed)
            } else {
                0
            };
            assert_eq!(exit_code(child)?, expected, "job {index}");
            assert_eq!(fx.landed(&heads[index])?, index != 3);
        }
        // All, the first half, the second half on top of it, then each job of that half.
        assert_eq!(
            fs::read_to_string(&runs)?,
            "bad one seed three two\none seed two\nbad one seed three two\n\
             one seed three two\nbad one seed three two\n"
        );
        assert_eq!(merge_of(&fx, QUEUED[0])["batch"], json!([QUEUED[1]]));
        assert!(merge_of(&fx, QUEUED[2])["batch"].is_null());
        // The jobs that were not left alone are not kept out of a later batch.
        let jobs = Jobs::new(&fx.room);
        assert_eq!(
            QUEUED[..4]
                .iter()
                .map(|id| jobs.merges_alone(id))
                .collect::<Vec<_>>(),
            [false, false, true, true]
        );
        assert_queue_is_clean(&fx)
    }

    #[test]
    fn a_job_that_does_not_fit_ends_the_batch_and_is_not_passed_over() -> Result<()> {
        let fx = Fixture::new()?;
        let runs = plain_command(&fx)?;

        let files = [("a", "1\n"), ("b", "1\n"), ("a", "2\n"), ("c", "1\n")];
        let (_, children) = queue_jobs(&fx, &files)?;

        let expected = [0, 0, code_of(MergeState::Conflict), 0];
        for (child, expected) in children.into_iter().zip(expected) {
            assert_eq!(exit_code(child)?, expected);
        }
        // The last job would fit, but the conflicting one is before it.
        assert_eq!(fs::read_to_string(&runs)?, "a b seed\na b c seed\n");
        let log = fx.log(QUEUED[0])?;
        assert!(log.contains("no batch with job r4abc"), "{log}");
        assert_eq!(merge_of(&fx, QUEUED[0])["batch"], json!([QUEUED[1]]));
        assert_queue_is_clean(&fx)
    }

    #[test]
    fn a_partly_reduced_batch_is_recovered_and_every_job_lands() -> Result<()> {
        // The owner died after it took a job out of the batch, or while it did.
        for interrupted in [false, true] {
            let fx = Fixture::new()?;
            let runs = plain_command(&fx)?;
            let three = Pair::of(&fx, &["r2abc", "r3abc", "r4abc"])?;
            {
                let turn = three.turn()?;
                let mut running = three.batch(&fx, &turn)?;
                running.start_tests(&three.candidate)?;
                let record = fs::read(batch::path(&three.queue))?;
                let last = fs::read(&three.entries[2])?;
                running.split(Some((0, "the failing test x".into())))?;
                if interrupted {
                    fs::write(batch::path(&three.queue), record)?;
                    fs::write(&three.entries[2], last)?;
                }
            }
            let behind = [1, 2, 0].map(|index: usize| three.entries[index].clone());
            assert_eq!(three.queue.line()?, behind, "the named job is last");

            three.recover(&fx)?;

            assert!(!batch::path(&three.queue).exists());
            if interrupted {
                three.assert_back_in_the_queue()?;
            } else {
                let rest = [1, 2].map(|index: usize| {
                    let entry = read_entry(&three.entries[index]).ok().flatten();
                    entry.expect("the entry")
                });
                assert!(rest.iter().all(|job| !job.alone && job.part.is_some()));
                assert_eq!(rest[0].part, rest[1].part);
            }

            let child = fork_merge(&fx, "c", fx.pending("c", "c", "c\n")?)?;
            assert_eq!(exit_code(child)?, 0, "job c lands");
            assert_eq!(
                fs::read_to_string(&runs)?,
                "r3abc seed\nr3abc r4abc seed\nr2abc r3abc r4abc seed\n\
                 c r2abc r3abc r4abc seed\n",
                "interrupted: {interrupted}"
            );
            three.assert_landed_and_done(&fx)?;
        }
        Ok(())
    }

    /// The fix round of a job that a failed batch pointed to: its prompt names that batch, and
    /// the same failure after the round still counts as no progress.
    #[test]
    fn the_prompt_of_a_job_taken_out_of_a_batch_names_the_batch() -> Result<()> {
        let fx = Fixture::new()?;
        fix_config(&fx, "enabled = true")?;
        let queue = fx.queue()?;
        let turn = queue.try_turn()?.context("the turn is taken")?;
        // What a failed batch leaves on the entry, written before the job gets the turn.
        let marks = Queue {
            dir: queue.dir.clone(),
        };
        let marker = thread::spawn(move || -> Result<()> {
            wait_until("the queue entry", || {
                marks.entries().is_ok_and(|entries| !entries.is_empty())
            })?;
            let marked = marks.rewrite(&marks.entries()?[0], |entry| {
                entry.alone = true;
                entry.blamed = Some(Blamed {
                    batch: vec!["r8abc".into(), "r9abc".into()],
                    after: Vec::new(),
                    why: "the failing test x".into(),
                });
                true
            })?;
            ensure!(marked, "the entry was not marked");
            drop(turn);
            Ok(())
        });
        let prompts = std::cell::RefCell::new(Vec::new());
        let (_, settled) = merge_with_fixes(&fx, "broken\n", None, &|_, _, prompt| {
            prompts.borrow_mut().push(prompt.to_owned());
            fix_turn()
        })?;
        marker.join().expect("marker thread")?;

        let prompts = prompts.into_inner();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("broken"), "{}", prompts[0]);
        assert!(
            prompts[0].contains("in a merge batch with jobs r8abc and r9abc"),
            "{}",
            prompts[0]
        );
        assert_eq!(settled.outcome.state, MergeState::TestsFailed);
        let reason = settled.outcome.reason.unwrap_or_default();
        assert!(reason.contains("no progress"), "{reason}");
        Ok(())
    }

    #[test]
    fn a_failed_batch_says_in_both_logs_which_job_it_points_to() -> Result<()> {
        let fx = Fixture::new()?;
        fake_cargo(&fx, "[ -e bad ] && broken bad")?;

        let (heads, children) = queue_two(&fx, [("good", "1\n"), ("bad", "2\n")])?;

        assert_eq!(exit_code(children[0])?, 0, "the good job lands");
        assert_eq!(exit_code(children[1])?, code_of(MergeState::TestsFailed));
        assert_eq!(fx.head()?, heads[0]);
        for id in BATCHED {
            let log = fx.log(id)?;
            let points = format!("the failure points to job {}", BATCHED[1]);
            assert!(log.contains(&points), "{log}");
            assert!(log.contains("at bad:1:1"), "{log}");
        }
        assert_queue_is_clean(&fx)
    }

    #[test]
    fn two_jobs_that_conflict_are_not_batched() -> Result<()> {
        let fx = Fixture::new()?;
        let runs = count_runs(&fx)?;

        let (heads, children) = queue_two(&fx, [("seed", "first\n"), ("seed", "second\n")])?;

        assert_eq!(exit_code(children[0])?, 0, "the first job lands");
        assert_eq!(exit_code(children[1])?, code_of(MergeState::Conflict));
        assert_eq!(fs::read_to_string(&runs)?, "run\n", "only the first job");
        assert_eq!(fx.head()?, heads[0]);
        let log = fx.log(BATCHED[0])?;
        assert!(log.contains("no batch with job r3abc"), "{log}");
        let log = fx.log(BATCHED[1])?;
        assert!(
            log.contains("no batch: no other job is queued behind this one"),
            "{log}"
        );
        // Neither was in a batch, so both may still join another one.
        let jobs = Jobs::new(&fx.room);
        assert!(BATCHED.iter().all(|id| !jobs.merges_alone(id)));
        assert!(Worktree::load(&fx.room, BATCHED[1]).is_ok());
        assert_queue_is_clean(&fx)
    }

    #[test]
    fn a_cancel_during_the_batch_test_lands_only_the_other_job() -> Result<()> {
        for cancelled in [0, 1] {
            let fx = Fixture::new()?;
            let runs = fx.dir.join("runs");
            // Only the run with both jobs hangs, until the cancel stops it.
            fx.config(&format!(
                "[merge]\nsandbox_tests = false\nretry_failed_test = false\n[tests]\n\
                 command = 'echo run >> {}; if [ -e one ] && [ -e two ]; then sleep 60; fi'\n",
                runs.display()
            ))?;
            let (heads, children) = queue_two(&fx, [("one", "1\n"), ("two", "2\n")])?;
            wait_until("the batch test", || runs.exists())?;
            let queue = fx.queue()?;
            for id in BATCHED {
                let state = entry_of(&queue, id).map(|entry| entry.state);
                assert_eq!(state, Some(EntryState::Testing), "{id}");
            }

            // What `Jobs::cancel` leaves on a merging job; it would also signal the child, which
            // shares this process group.
            let jobs = Jobs::new(&fx.room);
            let record = jobs.path(BATCHED[cancelled], "json")?;
            jobs.locked(|| {
                let mut job: Value = serde_json::from_slice(&fs::read(&record)?)?;
                job["status"] = json!("failed");
                job["error"] = json!("cancelled");
                atomic_write(&record, &serde_json::to_vec(&job)?)
            })?;

            let other = 1 - cancelled;
            assert_eq!(exit_code(children[other])?, 0, "the other job lands");
            assert_eq!(
                exit_code(children[cancelled])?,
                code_of(MergeState::Cancelled)
            );
            assert_eq!(fs::read_to_string(&runs)?, "run\nrun\n");
            assert_eq!(fx.head()?, heads[other]);
            assert!(!fx.landed(&heads[cancelled])?);
            let job = jobs.status(Some(&format!("id {}", BATCHED[cancelled])))?;
            assert_eq!(job["error"], "cancelled", "{job}");
            assert!(Worktree::load(&fx.room, BATCHED[cancelled]).is_ok());
            assert_queue_is_clean(&fx)?;
        }
        Ok(())
    }

    #[test]
    fn cancel_while_waiting_removes_the_entry() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[merge]\nsandbox_tests = false\n[tests]\ncommand = 'sleep 1'\n")?;
        let a = fx.pending("a", "a", "a\n")?;
        let b = fx.pending("b", "b", "b\n")?;
        let (a_head, b_head) = (a.head.clone(), b.head.clone());
        let queue = fx.queue()?;

        let child = fork_merge(&fx, "a", a)?;
        wait_until("the first entry testing", || {
            entry_of(&queue, "a").is_some_and(|entry| entry.state == EntryState::Testing)
        })?;
        // Another thread has another state root, so give it the paths it needs.
        let (dir, jobs_dir) = (queue.dir.clone(), fx.room.path().join("jobs"));
        let canceller = thread::spawn(move || -> Result<()> {
            let queued = || {
                fs::read_dir(&dir).is_ok_and(|items| {
                    items
                        .flatten()
                        .any(|item| item.file_name().to_string_lossy().ends_with("-b.json"))
                })
            };
            wait_until("the second entry", queued)?;
            // What `Jobs::cancel` leaves on a merging job.
            fs::create_dir_all(&jobs_dir)?;
            fs::write(
                jobs_dir.join("b.json"),
                r#"{"id": "b", "status": "failed", "error": "cancelled"}"#,
            )?;
            Ok(())
        });
        let second = fx.process("b", b);
        canceller.join().expect("canceller thread")?;

        assert_eq!(second.state, MergeState::Cancelled, "{second:?}");
        assert!(second.recovery.is_some());
        assert!(entry_of(&queue, "b").is_none());
        assert_eq!(exit_code(child)?, 0);
        assert!(fx.landed(&a_head)?);
        assert!(!fx.landed(&b_head)?);
        assert!(Worktree::load(&fx.room, "b").is_ok());
        assert!(queue.entries()?.is_empty());
        Ok(())
    }

    #[test]
    fn cancelling_a_merging_job_stops_the_test_and_keeps_its_worktree() -> Result<()> {
        let fx = Fixture::new()?;
        let started = fx.dir.join("test-started");
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\ntest_timeout = '5s'\n[tests]\n\
             command = 'touch {}; sleep 30'\n",
            started.display()
        ))?;
        let queue = fx.queue()?;
        let jobs = Jobs::new(&fx.room);
        let id = jobs.run_sync(
            "codex",
            &Config::default(),
            "edit",
            |id| {
                let pending = fx.pending(id, "job-file", "job changes\n")?;
                jobs.enter_merge(id)?;
                thread::scope(|scope| -> Result<()> {
                    let cancel = scope.spawn(|| -> Result<()> {
                        wait_until("the test to start", || started.is_file())?;
                        assert_eq!(entry_of(&queue, id).unwrap().state, EntryState::Testing);
                        assert_eq!(jobs.status(Some(&format!("id {id}")))?["status"], "merging");
                        let cancelled = jobs.cancel(&format!("id {id}"))?;
                        assert_eq!(cancelled["status"], "failed");
                        assert_eq!(cancelled["error"], "cancelled");
                        Ok(())
                    });
                    let outcome = fx.process(id, pending);
                    cancel.join().expect("canceller thread")?;
                    assert_eq!(outcome.state, MergeState::Cancelled);
                    assert_eq!(outcome.tests[0].state, "failed");
                    assert!(!outcome.tests[0].retried);
                    assert!(outcome.excerpt.contains("merge cancelled"));
                    jobs.finish_merge(id, outcome.state.landed(), outcome.reason)
                })?;
                Ok(id.to_owned())
            },
            |_| json!({"text": "reply"}),
        )?;

        let job = jobs.status(Some(&format!("id {id}")))?;
        assert_eq!(job["status"], "failed");
        assert_eq!(job["error"], "cancelled");
        assert_eq!(job["merge"]["state"], "cancelled");
        assert!(job["merge"]["recovery"].is_string());
        assert_eq!(fx.head()?, fx.base);
        assert!(queue.entries()?.is_empty());
        assert_eq!(
            fs::read_to_string(Worktree::load(&fx.room, &id)?.path.join("job-file"))?,
            "job changes\n"
        );
        Ok(())
    }

    #[test]
    fn retry_requeues_a_blocked_or_parked_job_and_updates_its_saved_reply() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config(
            "[merge]\nsandbox_tests = false\nretry_failed_test = false\n[tests]\ncommand = 'false'\n",
        )?;
        let jobs = Jobs::new(&fx.room);
        let (id, pending) = jobs.run_sync(
            "codex",
            &Config::default(),
            "edit",
            |id| {
                let pending = fx.pending(id, "seed", "job edit\n")?;
                jobs.save_reply(id, "agent reply")?;
                jobs.save_merge_result(id, json!({"agent": "codex", "warning": "model warning"}))?;
                jobs.enter_merge(id)?;
                let outcome = fx.process(id, pending);
                assert_eq!(outcome.state, MergeState::TestsFailed);
                jobs.finish_merge(id, false, outcome.reason)?;
                assert_eq!(jobs.status(Some(&format!("id {id}")))?["status"], "blocked");
                // An older record of a blocked job can still name its chair; the retry gives it to
                // the queue while it merges (#318).
                let record = fx.room.path().join("jobs").join(format!("{id}.json"));
                let mut job: Value = serde_json::from_slice(&fs::read(&record)?)?;
                job["chair"] = json!(1);
                fs::write(&record, serde_json::to_vec(&job)?)?;
                fx.config("")?;
                fs::write(fx.project.join("seed"), "unsaved leader edit\n")?;
                // Start the retry before the original call saves its final result.
                jobs.begin_merge_retry(&fx.room, id)
            },
            |_| json!({"text": "stale runner reply"}),
        )?;
        let selector = format!("id {id}");
        let retried = jobs.status(Some(&selector))?;
        assert_eq!(retried["status"], "merging");
        assert!(retried["chair"].is_null(), "{retried}");
        assert!(jobs.begin_merge_retry(&fx.room, &id).is_err());
        let parked = fx.process(&id, pending);
        assert_eq!(parked.state, MergeState::Parked);
        jobs.finish_merge(&id, parked.state.landed(), parked.reason.clone())?;
        assert_eq!(
            fs::read_to_string(fx.project.join("seed"))?,
            "unsaved leader edit\n"
        );

        let queue = fx.queue()?;
        let mut entry = fx.dead_entry("other", EntryState::Testing, &fx.base, 0);
        let other_room = Room::init_with_workspace(fx.dir.join("other-room"), Some(&fx.project))?;
        entry.room = EntryRoom::Legacy(other_room.path().to_owned());
        entry.pid = process::id();
        entry.birth = jobs::process_birth(entry.pid);
        let testing = queue.append(&other_room, &entry)?;
        entry.id = "waiting".into();
        entry.state = EntryState::Queued;
        let waiting = queue.append(&other_room, &entry)?;
        assert_eq!(
            status(&fx.room)?,
            json!({
                "length": 2, "testing": {"id": "other", "room": other_room.path()},
                "parked": [{"id": id, "reason": parked.reason}],
                "landed_outside_count": 0, "job_records": 1, "landed_outside_share": 0.0,
            })
        );
        queue.remove(&testing)?;
        queue.remove(&waiting)?;

        fs::write(fx.project.join("seed"), "seed\n")?;
        let (retry_id, pending) = jobs.begin_merge_retry(&fx.room, &id)?;
        let accepted = fx.process(&retry_id, pending);
        assert_eq!(accepted.state, MergeState::AcceptedUnverified);
        jobs.finish_merge(&retry_id, accepted.state.landed(), accepted.reason)?;
        assert_eq!(jobs.status(Some(&selector))?["status"], "done");
        assert_eq!(
            status(&fx.room)?,
            json!({
                "length": 0, "testing": null, "parked": [],
                "landed_outside_count": 0, "job_records": 1, "landed_outside_share": 0.0,
            })
        );
        let result = jobs.result(&selector)?;
        assert_eq!(result["merge"]["state"], "accepted_unverified");
        assert_eq!(result["text"], "agent reply");
        assert_eq!(result["warning"], "model warning");
        assert!(result.get("worktree_merge_blocked").is_none());
        assert_eq!(fs::read_to_string(fx.project.join("seed"))?, "job edit\n");
        assert!(jobs.begin_merge_retry(&fx.room, &id).is_err());
        Ok(())
    }

    /// Sets `[check]` and a test command that fails, printing the file `a`, unless `a` is absent
    /// or says `fixed`. Each run adds the commit it tests to the returned file; the integration
    /// checkout has no `.git`, its Git directory lies beside it.
    fn fix_config(fx: &Fixture, check: &str) -> Result<PathBuf> {
        let seen = fx.dir.join("seen");
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\n[check]\n{check}\n[tests]\n\
             command = 'git --git-dir=../git rev-parse HEAD >> {}; \
             text=$(cat a 2>/dev/null || echo fixed); \
             if [ \"$text\" != fixed ]; then echo \"$text\"; exit 1; fi'\n",
            seen.display(),
        ))?;
        Ok(seen)
    }

    fn settle(
        fx: &Fixture,
        id: &str,
        pending: PendingMerge,
        cannot_resume: Option<&str>,
        resume: &dyn Fn(&Room, &str, &str) -> Result<adapter::Turn>,
    ) -> Result<Settled> {
        let why = |_: &Room, _: &str| cannot_resume.map(str::to_owned);
        process_and_fix_with(
            &fx.room,
            &Jobs::new(&fx.room),
            id,
            pending,
            &adapter::resolve_merge_conflict,
            &Fixer {
                cannot_resume: &why,
                resume,
            },
        )
    }

    /// Runs a job whose agent left `content` in `a` and merges it the way a call does, with
    /// `resume` as the agent of the fix rounds.
    fn merge_with_fixes(
        fx: &Fixture,
        content: &str,
        cannot_resume: Option<&str>,
        resume: &dyn Fn(&Room, &str, &str) -> Result<adapter::Turn>,
    ) -> Result<(String, Settled)> {
        let jobs = Jobs::new(&fx.room);
        jobs.run_sync(
            "codex",
            &Config::default(),
            "edit",
            |id| {
                let pending = fx.pending(id, "a", content)?;
                jobs.save_reply(id, "reply")?;
                jobs.save_merge_result(id, json!({"input_tokens": 10, "output_tokens": 5}))?;
                jobs.enter_merge(id)?;
                let settled = settle(fx, id, pending, cannot_resume, resume)?;
                let outcome = &settled.outcome;
                jobs.finish_merge(id, outcome.state.landed(), outcome.reason.clone())?;
                Ok((id.to_owned(), settled))
            },
            |_| json!({"text": "reply"}),
        )
    }

    fn fix_turn() -> Result<adapter::Turn> {
        let usage = adapter::Usage {
            input_tokens: 100,
            cached_tokens: 0,
            output_tokens: 1,
        };
        adapter::turn(Some("session"), Some("done"), usage)
    }

    #[test]
    fn a_failed_test_run_resumes_the_agent_outside_the_queue_and_lands_the_fix() -> Result<()> {
        let fx = Fixture::new()?;
        let seen = fix_config(&fx, "enabled = true")?;
        let prompts = std::cell::RefCell::new(Vec::new());
        let (id, settled) = merge_with_fixes(&fx, "broken\n", None, &|room, id, prompt| {
            prompts.borrow_mut().push(prompt.to_owned());
            // The agent has a chair, and the queue goes on without the job.
            let record = fx.room.path().join("jobs").join(format!("{id}.json"));
            let job: Value = serde_json::from_slice(&fs::read(record)?)?;
            assert_eq!(job["status"], "running");
            assert!(!job["chair"].is_null(), "{job}");
            assert!(job["merge"].is_null(), "{job}");
            assert!(entry_of(&fx.queue()?, id).is_none());
            let other = fx.process("other", fx.pending("other", "other", "other\n")?);
            assert_eq!(other.state, MergeState::Accepted, "{other:?}");
            commit(&Worktree::load(room, id)?.path, "a", "fixed\n")?;
            fix_turn()
        })?;

        let outcome = &settled.outcome;
        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        // Both jobs landed, and the last test run saw the commit the branch is at now.
        assert_eq!(fs::read_to_string(fx.project.join("a"))?, "fixed\n");
        assert_eq!(fs::read_to_string(fx.project.join("other"))?, "other\n");
        let head = fx.head()?;
        assert_eq!(outcome.tested.as_deref(), Some(head.as_str()));
        assert_eq!(
            fs::read_to_string(&seen)?.lines().last(),
            Some(head.as_str())
        );
        let prompts = prompts.into_inner();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("broken"), "{}", prompts[0]);
        assert!(prompts[0].contains("fix round 1 of 2"), "{}", prompts[0]);
        let check = settled.check.expect("the check ran");
        assert_eq!(check.state, GateState::Passed);
        assert_eq!((check.runs, check.resumes), (2, 1));
        assert_eq!((check.tokens, check.fix_tokens), (116, 101));
        assert_eq!(settled.turn.expect("a fix round").usage.input_tokens, 100);
        let job = Jobs::new(&fx.room).status(Some(&format!("id {id}")))?;
        assert_eq!(job["status"], "done");
        Ok(())
    }

    #[test]
    fn fix_rounds_stop_without_progress_and_at_the_limit() -> Result<()> {
        let fx = Fixture::new()?;
        fix_config(&fx, "enabled = true")?;
        let rounds = std::cell::Cell::new(0);
        let idle = |_: &Room, _: &str, _: &str| {
            rounds.set(rounds.get() + 1);
            fix_turn()
        };
        let (id, settled) = merge_with_fixes(&fx, "broken\n", None, &idle)?;
        assert_eq!(settled.outcome.state, MergeState::TestsFailed);
        let reason = settled.outcome.reason.unwrap_or_default();
        assert!(reason.contains("no progress"), "{reason}");
        assert!(reason.contains("broken"), "{reason}");
        assert!(reason.contains("roomia merge retry"), "{reason}");
        assert_eq!(rounds.get(), 1);
        let jobs = Jobs::new(&fx.room);
        let selector = format!("id {id}");
        assert_eq!(jobs.status(Some(&selector))?["status"], "blocked");

        // A retry counts on: the failures the agent already saw do not resume it again.
        let (id, pending) = jobs.begin_merge_retry(&fx.room, &id)?;
        let settled = settle(&fx, &id, pending, None, &idle)?;
        let reason = settled.outcome.reason.unwrap_or_default();
        assert!(reason.contains("no progress"), "{reason}");
        assert_eq!(rounds.get(), 1);
        jobs.finish_merge(&id, false, Some(reason))?;

        // Other failures after each round: `max_resumes` stops them.
        rounds.set(0);
        let (_, settled) = merge_with_fixes(&fx, "broken 0\n", None, &|room, id, _| {
            rounds.set(rounds.get() + 1);
            let content = format!("broken {}\n", rounds.get());
            commit(&Worktree::load(room, id)?.path, "a", &content)?;
            fix_turn()
        })?;
        assert_eq!(settled.outcome.state, MergeState::TestsFailed);
        let reason = settled.outcome.reason.unwrap_or_default();
        assert!(reason.contains("max_resumes = 2"), "{reason}");
        assert!(reason.contains("broken 2"), "{reason}");
        assert_eq!(rounds.get(), 2);
        assert_eq!(fx.head()?, fx.base);
        assert!(fx.queue()?.entries()?.is_empty());
        Ok(())
    }

    fn no_fix(_: &Room, _: &str, _: &str) -> Result<adapter::Turn> {
        bail!("the agent must not be resumed")
    }

    /// #355: a landed job read `done` before its `check` was saved.
    #[test]
    fn the_check_result_is_saved_with_the_merge_outcome() -> Result<()> {
        let fx = Fixture::new()?;
        fix_config(&fx, "enabled = true")?;
        let jobs = Jobs::new(&fx.room);
        for (content, status, check) in [
            ("broken\n", "merging", "blocked"),
            ("fixed\n", "done", "passed"),
        ] {
            jobs.run_sync(
                "codex",
                &Config::default(),
                "edit",
                |id| {
                    let pending = fx.pending(id, "a", content)?;
                    jobs.save_reply(id, "reply")?;
                    jobs.save_merge_result(id, json!({}))?;
                    jobs.enter_merge(id)?;
                    // The queue alone: what it saved is what a reader sees, or a crash leaves,
                    // before `process_and_fix` goes on.
                    let outcome = fx.process(id, pending);
                    let record = fx.room.path().join("jobs").join(format!("{id}.json"));
                    let job: Value = serde_json::from_slice(&fs::read(record)?)?;
                    assert_eq!(job["status"], status, "{outcome:?}");
                    assert_eq!(job["result"]["check"]["state"], check, "{job}");
                    jobs.finish_merge(id, outcome.state.landed(), outcome.reason)?;
                    Ok(())
                },
                |_| json!({"text": "reply"}),
            )?;
        }
        Ok(())
    }

    #[test]
    fn a_failure_blocks_at_once_when_no_session_can_resume_or_check_is_off() -> Result<()> {
        let fx = Fixture::new()?;
        fix_config(&fx, "enabled = true")?;
        let (_, settled) = merge_with_fixes(&fx, "broken\n", Some("no session"), &no_fix)?;
        assert_eq!(settled.outcome.state, MergeState::TestsFailed);
        let reason = settled.outcome.reason.unwrap_or_default();
        assert!(reason.contains("no session"), "{reason}");
        assert!(reason.contains("broken"), "{reason}");
        assert_eq!(settled.check.expect("the check ran").resumes, 0);

        fix_config(&fx, "enabled = false")?;
        let (_, settled) = merge_with_fixes(&fx, "broken\n", None, &no_fix)?;
        assert_eq!(settled.outcome.state, MergeState::TestsFailed);
        assert!(settled.check.is_none());
        assert_eq!(fx.head()?, fx.base);
        Ok(())
    }

    /// A job parked at the merge, with a kept checkout that adds `change` (or nothing).
    fn parked_job(fx: &Fixture, jobs: &Jobs, change: bool) -> Result<String> {
        jobs.run_sync(
            "codex",
            &Config::default(),
            "edit",
            |id| {
                let pending = if change {
                    fx.pending(id, "new", "job work\n")?
                } else {
                    let worktree = Worktree::create(&fx.room, id)?;
                    let head = worktree.seal(id, &[])?;
                    PendingMerge::new(worktree, head)
                };
                jobs.save_reply(id, "Done: x\nLeft: docs")?;
                jobs.enter_merge(id)?;
                let outcome = park_unfinished(&fx.room, jobs, id, &pending, "stuck");
                assert_eq!(outcome.state, MergeState::Parked);
                jobs.finish_merge(id, false, outcome.reason)?;
                Ok(id.to_owned())
            },
            |_| json!({"text": "reply"}),
        )
    }

    #[test]
    fn closing_a_parked_job_records_the_reason_and_needs_one() -> Result<()> {
        let fx = Fixture::new()?;
        let jobs = Jobs::new(&fx.room);
        let id = parked_job(&fx, &jobs, true)?;
        let selector = format!("id {id}");
        assert_eq!(jobs.status(Some(&selector))?["status"], "blocked");
        assert!(jobs.close_merge(&fx.room, &id, "  ", false).is_err());
        assert_eq!(jobs.status(Some(&selector))?["status"], "blocked");
        let before = fx.head()?;
        let closed = jobs.close_merge(&fx.room, &id, "leader landed it elsewhere", false)?;
        assert_eq!(closed.unwrap()["closed"], true);
        let view = jobs.status(Some(&selector))?;
        assert_eq!(view["status"], "done");
        assert_eq!(view["merge"]["state"], "accepted");
        assert_eq!(view["merge"]["reason"], "leader landed it elsewhere");
        assert_eq!(fx.head()?, before);
        // A closed job has no parked merge left to close or retry.
        assert!(jobs.close_merge(&fx.room, &id, "again", false).is_err());
        assert!(jobs.begin_merge_retry(&fx.room, &id).is_err());
        Ok(())
    }

    /// A finished job that landed `content` in `file`.
    fn landed_job(fx: &Fixture, jobs: &Jobs, file: &str, content: &str) -> Result<String> {
        jobs.run_sync(
            "codex",
            &Config::default(),
            "edit",
            |id| {
                let pending = fx.pending(id, file, content)?;
                jobs.save_reply(id, "Done: x")?;
                jobs.save_merge_result(id, json!({"agent": "codex"}))?;
                jobs.enter_merge(id)?;
                let outcome = fx.process(id, pending);
                assert!(outcome.state.landed(), "{outcome:?}");
                jobs.finish_merge(id, true, None)?;
                Ok(id.to_owned())
            },
            |_| json!({"text": "reply"}),
        )
    }

    #[test]
    fn a_revert_takes_back_only_that_jobs_changes() -> Result<()> {
        let fx = Fixture::new()?;
        let jobs = Jobs::new(&fx.room);
        let id = landed_job(&fx, &jobs, "feature", "job work\n")?;
        commit(&fx.project, "later", "later work\n")?;
        fs::write(fx.project.join("seed"), "uncommitted\n")?;
        let before = fx.head()?;

        let reverted = revert_job(&fx.room, jobs::Reviewer::User, &id, None)?;

        assert_eq!(reverted["reverts"], id.as_str(), "{reverted}");
        assert!(!fx.project.join("feature").exists(), "{reverted}");
        assert_eq!(
            fs::read_to_string(fx.project.join("later"))?,
            "later work\n"
        );
        assert_eq!(
            fs::read_to_string(fx.project.join("seed"))?,
            "uncommitted\n"
        );
        // A new commit on top: nothing is rewritten.
        assert_ne!(fx.head()?, before);
        git(
            &fx.project,
            &["merge-base", "--is-ancestor", &before, "HEAD"],
        )?;

        let again = revert_job(&fx.room, jobs::Reviewer::Leader, &id, None).unwrap_err();
        assert!(
            format!("{again:#}").contains("nothing to revert"),
            "{again:#}"
        );
        Ok(())
    }

    #[test]
    fn a_revert_that_later_work_overlaps_is_refused_and_changes_nothing() -> Result<()> {
        let fx = Fixture::new()?;
        let jobs = Jobs::new(&fx.room);
        let id = landed_job(&fx, &jobs, "feature", "job work\n")?;
        commit(&fx.project, "feature", "later edit\n")?;
        let before = fx.head()?;

        let error = revert_job(&fx.room, jobs::Reviewer::User, &id, None).unwrap_err();

        let error = format!("{error:#}");
        assert!(error.contains("cannot revert job"), "{error}");
        assert!(error.contains("feature"), "{error}");
        assert_eq!(fx.head()?, before);
        assert_eq!(
            fs::read_to_string(fx.project.join("feature"))?,
            "later edit\n"
        );
        Ok(())
    }

    /// Thirty numbered lines, with those of `changed` replaced.
    fn thirty_lines(changed: &[(usize, &str)]) -> String {
        (1..=30)
            .map(|number| {
                let text = changed.iter().find(|(at, _)| *at == number);
                text.map_or_else(
                    || format!("line {number}\n"),
                    |(_, text)| format!("{text}\n"),
                )
            })
            .collect()
    }

    /// A finished job that landed three changes: the new file `extra` (1), and line 2 (2) and
    /// line 25 (3) of `lines`.
    fn landed_in_parts(fx: &Fixture, jobs: &Jobs) -> Result<String> {
        commit(&fx.project, "lines", &thirty_lines(&[]))?;
        let id = jobs.run_sync(
            "codex",
            &Config::default(),
            "edit in parts",
            |id| {
                let worktree = Worktree::create(&fx.room, id)?;
                commit(&worktree.path, "extra", "extra\n")?;
                let edited = thirty_lines(&[(2, "two"), (25, "twenty five")]);
                commit(&worktree.path, "lines", &edited)?;
                let head = worktree.seal(id, &[])?;
                jobs.save_reply(id, "Done: x")?;
                jobs.save_merge_result(id, json!({"agent": "codex"}))?;
                jobs.enter_merge(id)?;
                let outcome = fx.process(id, PendingMerge::new(worktree, head));
                assert!(outcome.state.landed(), "{outcome:?}");
                jobs.finish_merge(id, true, None)?;
                Ok(id.to_owned())
            },
            |_| json!({"text": "reply"}),
        )?;
        let units = jobs.landed_units(&fx.room, &id)?;
        assert_eq!(units.len(), 3, "{units:?}");
        assert_eq!(units[0].label(), "extra (whole: new file)");
        Ok(id)
    }

    /// The record of the job `reverted` names, as [`revert_job`] returned it.
    fn revert_record(fx: &Fixture, reverted: &Value) -> Result<Vec<u8>> {
        let id = reverted["id"].as_str().context("no revert job")?;
        Ok(fs::read(
            fx.room.path().join("jobs").join(format!("{id}.json")),
        )?)
    }

    #[test]
    fn parts_of_a_landed_job_are_reverted_one_after_another() -> Result<()> {
        let fx = Fixture::new()?;
        let jobs = Jobs::new(&fx.room);
        let id = landed_in_parts(&fx, &jobs)?;
        let units = jobs.landed_units(&fx.room, &id)?;
        let user = jobs::Reviewer::User;

        // One hunk goes back; the other one and the new file stay.
        let first = revert_job(&fx.room, user, &id, Some(&[2]))?;
        assert_eq!(
            fs::read_to_string(fx.project.join("lines"))?,
            thirty_lines(&[(25, "twenty five")]),
            "{first}"
        );
        assert!(fx.project.join("extra").exists());
        let record = revert_record(&fx, &first)?;
        let task = serde_json::from_slice::<Value>(&record)?["task"].to_string();
        assert!(
            task.contains(&format!("only change(s) 2 of job {id}")) && task.contains("lines @@"),
            "{task}"
        );
        // The job does not read as reverted, and its changes keep their numbers.
        assert_eq!(jobs::standing_revert(&record, jobs::Status::Done), None);
        assert_eq!(jobs.landed_units(&fx.room, &id)?, units);

        // The new file goes back whole.
        let second = revert_job(&fx.room, user, &id, Some(&[1]))?;
        assert!(!fx.project.join("extra").exists(), "{second}");
        assert_eq!(
            fs::read_to_string(fx.project.join("lines"))?,
            thirty_lines(&[(25, "twenty five")])
        );

        // Without a choice, what is left goes back.
        let rest = revert_job(&fx.room, user, &id, None)?;
        assert_eq!(
            fs::read_to_string(fx.project.join("lines"))?,
            thirty_lines(&[]),
            "{rest}"
        );
        Ok(())
    }

    #[test]
    fn a_partial_revert_keeps_later_work_and_refuses_what_overlaps() -> Result<()> {
        let fx = Fixture::new()?;
        let jobs = Jobs::new(&fx.room);
        let id = landed_in_parts(&fx, &jobs)?;
        let later = [(2, "later two"), (14, "later"), (25, "twenty five")];
        commit(&fx.project, "lines", &thirty_lines(&later))?;
        let before = fx.head()?;
        let records = || -> Result<usize> {
            let mut count = 0;
            for entry in fs::read_dir(fx.room.path().join("jobs"))? {
                count += usize::from(entry?.path().extension().is_some_and(|ext| ext == "json"));
            }
            Ok(count)
        };
        let made = records()?;

        let error = revert_job(&fx.room, jobs::Reviewer::User, &id, Some(&[2])).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("CONFLICT in lines"), "{error}");
        assert_eq!(fx.head()?, before);
        assert_eq!(records()?, made);

        let reverted = revert_job(&fx.room, jobs::Reviewer::User, &id, Some(&[3]))?;
        assert_eq!(
            fs::read_to_string(fx.project.join("lines"))?,
            thirty_lines(&later[..2]),
            "{reverted}"
        );
        Ok(())
    }

    #[test]
    fn a_partial_revert_needs_known_changes_and_all_of_them_are_a_full_one() -> Result<()> {
        let fx = Fixture::new()?;
        let jobs = Jobs::new(&fx.room);
        let id = landed_in_parts(&fx, &jobs)?;
        let before = fx.head()?;
        let refused: [(&[usize], &str); 3] = [
            (&[4], "there is no change 4"),
            (&[0, 1], "there is no change 0"),
            (&[], "name at least one"),
        ];
        for (only, why) in refused {
            let error = revert_job(&fx.room, jobs::Reviewer::User, &id, Some(only)).unwrap_err();
            assert!(format!("{error:#}").contains(why), "{error:#}");
        }
        assert_eq!(fx.head()?, before);

        let all = revert_job(&fx.room, jobs::Reviewer::User, &id, Some(&[1, 2, 3]))?;
        assert!(!fx.project.join("extra").exists(), "{all}");
        assert_eq!(
            fs::read_to_string(fx.project.join("lines"))?,
            thirty_lines(&[])
        );
        let record = revert_record(&fx, &all)?;
        assert_eq!(jobs::standing_revert(&record, jobs::Status::Done), Some(id));
        Ok(())
    }

    #[test]
    fn a_job_that_never_landed_cannot_be_reverted() -> Result<()> {
        let fx = Fixture::new()?;
        let jobs = Jobs::new(&fx.room);
        let id = parked_job(&fx, &jobs, true)?;
        let error = revert_job(&fx.room, jobs::Reviewer::User, &id, None).unwrap_err();
        assert!(
            format!("{error:#}").contains("only a landed job"),
            "{error:#}"
        );
        Ok(())
    }

    /// A job that waits for review after changing `seed`.
    fn reviewed_job(fx: &Fixture, jobs: &Jobs) -> Result<String> {
        jobs.run_sync(
            "codex",
            &Config::default(),
            "edit seed",
            |id| {
                let pending = fx.pending(id, "seed", "job change\n")?;
                jobs.enter_merge(id)?;
                assert_eq!(fx.process(id, pending).state, MergeState::WaitingForReview);
                Ok(id.to_owned())
            },
            |_| json!({"text": "agent reply"}),
        )
    }

    #[test]
    fn an_unanswered_review_waits_unless_the_room_says_otherwise() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[merge]\nreview = 'leader'\n")?;
        let jobs = Jobs::new(&fx.room);
        let id = reviewed_job(&fx, &jobs)?;
        let later = chrono::Utc::now() + chrono::Duration::days(30);
        assert!(jobs.answer_unanswered(&fx.room, later, None)?.is_empty());
        assert!(jobs.waiting_for_review(&id));
        assert_eq!(fx.head()?, fx.base);
        Ok(())
    }

    #[test]
    fn an_unanswered_review_is_parked_after_the_delay() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config(
            "[merge]\nreview = 'leader'\nunanswered_review = 'park'\nunanswered_after = '1h'\n",
        )?;
        let jobs = Jobs::new(&fx.room);
        let id = reviewed_job(&fx, &jobs)?;
        let now = chrono::Utc::now();
        assert!(jobs.answer_unanswered(&fx.room, now, None)?.is_empty());
        assert!(jobs.waiting_for_review(&id));

        let later = now + chrono::Duration::hours(2);
        let done = jobs.answer_unanswered(&fx.room, later, None)?;

        assert_eq!(done.len(), 1, "{done:?}");
        assert_eq!(done[0]["action"], "parked", "{done:?}");
        let view = jobs.status(Some(&format!("id {id}")))?;
        assert_eq!(view["status"], "blocked", "{view}");
        assert_eq!(view["merge"]["state"], "parked", "{view}");
        assert_eq!(fx.head()?, fx.base);
        assert!(jobs.answer_unanswered(&fx.room, later, None)?.is_empty());
        Ok(())
    }

    /// A codex job that writes `file` and used `tokens`, in a room with `[merge] auto_review` and
    /// `merge_config`, whose automatic reviewer is a fake agent ending its reply with `verdict`.
    /// Returns the merge outcome, the job and how often the reviewer ran.
    fn auto_reviewed(
        merge_config: &str,
        file: &str,
        tokens: u64,
        verdict: &str,
    ) -> Result<(Fixture, MergeOutcome, String, usize)> {
        let fx = Fixture::new()?;
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\nauto_review = true\n{merge_config}\n\
             [tests]\ncommand = 'true'\n"
        ))?;
        let calls = std::cell::Cell::new(0);
        let jobs = Jobs::new(&fx.room);
        let (id, outcome) = jobs.run_sync(
            "codex",
            &Config::default(),
            "edit a file",
            |id| {
                let pending = fx.pending(id, file, "job = 1\n")?;
                fx.room.log_cost(serde_json::from_value(json!({
                    "time": chrono::Utc::now(), "agent": "codex", "model": null, "effort": null,
                    "input_tokens": tokens, "cached_tokens": 0, "output_tokens": 0,
                    "seconds": 1.0, "session": "author", "job": id,
                }))?)?;
                jobs.enter_merge(id)?;
                jobs.auto_review_with(
                    id,
                    &pending,
                    None,
                    &|room, instance, mut config, prompt| {
                        assert_eq!(instance.name(), "claude");
                        assert_eq!(config.model.as_deref(), Some("haiku"));
                        assert!(config.read_only);
                        config.home = fx.dir.clone();
                        adapter::call(
                            instance.adapter().name(),
                            room,
                            &config,
                            prompt,
                            |_, _, role, _, prompt| {
                                calls.set(calls.get() + 1);
                                assert_eq!(role.name, "intern");
                                assert!(!role.capabilities.unrestricted_shell());
                                assert!(prompt.contains("+job = 1"), "{prompt}");
                                let token = prompt
                                    .split_whitespace()
                                    .find(|word| word.starts_with("VERDICT-"))
                                    .context("no verdict token")?;
                                adapter::turn(
                                    Some("reviewer-session"),
                                    Some(&format!("Read it.\n{token} {verdict}")),
                                    adapter::Usage::default(),
                                )
                            },
                        )
                    },
                )?;
                Ok((id.to_owned(), fx.process(id, pending)))
            },
            |_| json!({"text": "agent reply"}),
        )?;
        let calls = calls.get();
        Ok((fx, outcome, id, calls))
    }

    fn review_of(fx: &Fixture, id: &str, status: jobs::Status) -> Result<jobs::ReviewState> {
        let record = fs::read(fx.room.path().join("jobs").join(format!("{id}.json")))?;
        jobs::review_state(&record, status).context("a record")
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the role sandbox is Linux-only (bubblewrap) for now"
    )]
    fn a_cleared_risky_job_lands_marked_as_not_reviewed_by_a_person() -> Result<()> {
        let claude = "auto_review_agent = 'claude'";
        let (fx, outcome, id, calls) = auto_reviewed(claude, "config.toml", 100_000, "CLEAR")?;
        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert_eq!(calls, 1);
        assert_ne!(fx.head()?, fx.base);
        let tags = review_of(&fx, &id, jobs::Status::Done)?.tags;
        assert!(tags.not_reviewed && tags.auto_cleared, "{tags:?}");
        assert!(!tags.leader && !tags.user);
        Ok(())
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the role sandbox is Linux-only (bubblewrap) for now"
    )]
    fn an_escalation_waits_for_review_with_its_reason() -> Result<()> {
        let claude = "auto_review_agent = 'claude'\nunanswered_review = 'land'";
        let (fx, outcome, id, calls) =
            auto_reviewed(claude, "config.toml", 100_000, "ESCALATE drops a check")?;
        assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
        assert_eq!(calls, 1);
        assert_eq!(fx.head()?, fx.base);
        let jobs = Jobs::new(&fx.room);
        let why = jobs.review_reason_of(&id).context("a reason")?;
        assert!(why.contains("drops a check"), "{why}");
        let review = review_of(&fx, &id, jobs::Status::Review)?;
        assert!(review.auto.is_some_and(|auto| !auto.cleared));
        // Silence does not land what the reviewer flagged.
        let done = jobs.answer_unanswered(&fx.room, chrono::Utc::now(), None)?;
        assert!(done.is_empty(), "{done:?}");
        Ok(())
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the role sandbox is Linux-only (bubblewrap) for now"
    )]
    fn a_clear_verdict_lifts_no_hold_of_the_review_rule() -> Result<()> {
        let config = "auto_review_agent = 'claude'\nreview = 'always'";
        let (fx, outcome, id, calls) = auto_reviewed(config, "config.toml", 100_000, "CLEAR")?;
        assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
        assert_eq!(calls, 1);
        let why = Jobs::new(&fx.room)
            .review_reason_of(&id)
            .context("a reason")?;
        assert!(
            why.contains("always") && why.contains("cleared it"),
            "{why}"
        );
        Ok(())
    }

    #[test]
    fn the_automatic_reviewer_is_not_called_when_it_may_not_clear() -> Result<()> {
        for (agent, file, tokens, reason) in [
            ("claude", "sandbox.toml", 100_000, "never clears"),
            ("claude", "config.toml", 1_000, "over 5%"),
            ("codex", "config.toml", 100_000, "author's provider"),
        ] {
            let config = format!("auto_review_agent = '{agent}'");
            let (fx, outcome, id, calls) = auto_reviewed(&config, file, tokens, "CLEAR")?;
            assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
            assert_eq!(calls, 0, "{file}");
            let why = Jobs::new(&fx.room)
                .review_reason_of(&id)
                .context("a reason")?;
            assert!(why.contains(reason), "{why}");
        }
        // A change that is not risky lands without a call.
        let (fx, outcome, _, calls) = auto_reviewed(
            "auto_review_agent = 'claude'",
            "notes.txt",
            100_000,
            "CLEAR",
        )?;
        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert_eq!(calls, 0);
        assert_ne!(fx.head()?, fx.base);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn an_unanswered_review_that_lands_reads_not_reviewed() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[merge]\nreview = 'leader'\nunanswered_review = 'land'\n")?;
        let jobs = Jobs::new(&fx.room);
        let id = reviewed_job(&fx, &jobs)?;

        // A stand-in runner that exits at once: the test does its work below.
        let done = jobs.answer_unanswered(
            &fx.room,
            chrono::Utc::now(),
            Some(Path::new("/usr/bin/true")),
        )?;
        assert_eq!(done.len(), 1, "{done:?}");
        assert_eq!(done[0]["action"], "landing", "{done:?}");
        run_handed_off_approval(&fx.room, &id)?;

        assert_eq!(fs::read_to_string(fx.project.join("seed"))?, "job change\n");
        let record = fs::read(fx.room.path().join("jobs").join(format!("{id}.json")))?;
        let review = jobs::review_state(&record, jobs::Status::Done).context("a record")?;
        assert!(review.tags.not_reviewed, "{:?}", review.tags);
        assert!(!review.tags.leader && !review.tags.user);
        Ok(())
    }

    #[test]
    fn a_job_that_adds_nothing_closes_as_no_changes_and_one_that_adds_work_does_not() -> Result<()>
    {
        let fx = Fixture::new()?;
        let jobs = Jobs::new(&fx.room);
        let empty = parked_job(&fx, &jobs, false)?;
        let work = parked_job(&fx, &jobs, true)?;
        assert!(adds_nothing(&fx.room, &empty)?);
        assert!(!adds_nothing(&fx.room, &work)?);

        assert!(
            jobs.close_merge(&fx.room, &work, "no changes", true)?
                .is_none()
        );
        assert_eq!(
            jobs.status(Some(&format!("id {work}")))?["status"],
            "blocked"
        );

        assert!(
            jobs.close_merge(&fx.room, &empty, "no changes", true)?
                .is_some()
        );
        let view = jobs.status(Some(&format!("id {empty}")))?;
        assert_eq!(view["status"], "done");
        assert_eq!(view["merge"]["state"], "accepted");
        assert_eq!(view["merge"]["reason"], "no changes");
        // A done job is left alone by the dismissal path.
        assert!(
            jobs.close_merge(&fx.room, &empty, "no changes", true)?
                .is_none()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn the_merge_gate_records_a_time_for_each_test_command() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[tests]\ncommand = \"true\"\n[merge]\nsandbox_tests = false\n")?;
        let jobs = Jobs::new(&fx.room);
        let id = jobs.run_sync(
            "codex",
            &Config::default(),
            "edit",
            |id| {
                let pending = fx.pending(id, "feature", "one\n")?;
                jobs.save_reply(id, "reply")?;
                jobs.save_merge_result(id, json!({"agent": "codex"}))?;
                jobs.enter_merge(id)?;
                let outcome = fx.process(id, pending);
                assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
                jobs.finish_merge(id, true, None)?;
                Ok(id.to_owned())
            },
            |_| json!({"text": "reply"}),
        )?;
        let view = jobs.status(Some(&format!("id {id}")))?;
        let runs = &view["stages"]["test_commands"];
        assert_eq!(runs.as_array().map(Vec::len), Some(1), "{view}");
        assert_eq!(runs[0]["command"], "true");
        assert!(runs[0]["started"].is_string());
        assert!(runs[0]["finished"].is_string());
        Ok(())
    }

    /// Issue 123: a parked job stays parked while the branch lacks its work, and once someone
    /// merges it by hand it reads as landed outside the queue (read-only first, then recorded
    /// with the minutes by the next refresh), never as parked.
    #[test]
    fn a_parked_job_whose_commit_is_on_the_branch_landed_outside_the_queue() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[merge]\nsandbox_tests = false\nland_when_dirty = \"never\"\n")?;
        let jobs = Jobs::new(&fx.room);
        let (id, head) = jobs.run_sync(
            "codex",
            &Config::default(),
            "edit",
            |id| {
                let pending = fx.pending(id, "feature", "one\ntwo\n")?;
                let head = pending.head.clone();
                jobs.save_reply(id, "reply")?;
                jobs.save_merge_result(id, json!({"agent": "codex"}))?;
                jobs.enter_merge(id)?;
                fs::write(fx.project.join("seed"), "dirty\n")?;
                let outcome = fx.process(id, pending);
                assert_eq!(outcome.state, MergeState::Parked, "{outcome:?}");
                jobs.finish_merge(id, false, outcome.reason)?;
                Ok((id.to_owned(), head))
            },
            |_| json!({"text": "reply"}),
        )?;
        fs::write(fx.project.join("seed"), "seed\n")?;
        let selector = format!("id {id}");

        // Not on the branch, even after the branch moved: still parked.
        commit(&fx.project, "unrelated", "x\n")?;
        let view = snapshot(&fx.room)?;
        assert_eq!(view.parked.len(), 1, "{view:?}");
        assert!(view.landed_outside.is_empty(), "{view:?}");
        assert_eq!(jobs.status(Some(&selector))?["status"], "blocked");

        // Merging the job on another branch does not satisfy the queue's target.
        git(&fx.project, &["switch", "-qc", "other"])?;
        git(
            &fx.project,
            &["merge", "--no-ff", "-qm", "merge on another branch", &head],
        )?;
        assert_eq!(snapshot(&fx.room)?.parked.len(), 1);
        git(&fx.project, &["switch", "-q", "main"])?;

        // The leader merges the kept job head by hand.
        git(
            &fx.project,
            &["merge", "--no-ff", "-q", "-m", "merge by hand", &head],
        )?;
        let merged = fx.head()?;
        let view = snapshot(&fx.room)?;
        assert!(view.parked.is_empty(), "{view:?}");
        let [found] = view.landed_outside.as_slice() else {
            panic!("{view:?}");
        };
        assert_eq!(found.id, id);
        assert_eq!(view.landed_outside_count, 1);
        assert_eq!(view.job_records, 1);
        assert_eq!(view.landed_outside_share, Some(100.0));
        assert_eq!(found.outside.commit, merged);
        assert_eq!(found.outside.how, Some(Holds::Commits));
        assert!(found.outside.gate_skipped);
        assert_eq!(found.outside.author, "Test");
        assert!(
            found.outside.by.starts_with("Test (no Roomia mark"),
            "{found:?}"
        );
        assert!(
            found
                .outside
                .was
                .as_deref()
                .unwrap()
                .starts_with("landed by hand after: parked: ")
        );
        assert_eq!(
            found.outside.kind,
            Some(landed_outside::OutsideKind::HandLanding)
        );
        assert_eq!(
            found.outside.files,
            [crate::workspace::ChangedFile {
                path: "feature".into(),
                added: Some(2),
                removed: Some(0),
            }]
        );
        // A read-only view does not write the record.
        assert!(!found.recorded);
        let record: Value = serde_json::from_slice(&fs::read(
            fx.room.path().join("jobs").join(format!("{id}.json")),
        )?)?;
        assert_eq!(record["status"], "blocked");

        // Persist through the app refresh entry point, even after recovery removes the checkout.
        assert_eq!(Worktree::load(&fx.room, &id)?.cleanup(), None);
        crate::view::reconcile_outside_landings(&fx.room, &view)?;
        assert_eq!(jobs.status(Some(&selector))?["status"], "done");
        assert_eq!(jobs.status(Some(&selector))?["status"], "done");
        let result = jobs.result(&selector)?;
        assert_eq!(result["merge"]["state"], "landed_outside");
        assert_eq!(result["merge"]["outside"]["commit"], merged.as_str());
        assert!(result.get("worktree_merge_blocked").is_none());
        let minutes = fs::read_to_string(fx.room.path().join("minutes.md"))?;
        let line = format!("Job {id} landed outside the merge queue: commit {merged} by Test");
        assert_eq!(minutes.matches(&line).count(), 1, "{minutes}");
        assert!(minutes.contains("The gate was skipped"), "{minutes}");
        let view = snapshot(&fx.room)?;
        assert!(view.parked.is_empty());
        assert!(view.landed_outside[0].recorded);
        assert!(jobs.begin_merge_retry(&fx.room, &id).is_err());
        Ok(())
    }

    /// A job parked on a dirty checkout whose head the leader then merges by hand: it landed
    /// outside the queue with no Roomia mark.
    fn hand_merged_job(fx: &Fixture) -> Result<String> {
        fx.config("[merge]\nsandbox_tests = false\nland_when_dirty = \"never\"\n")?;
        let jobs = Jobs::new(&fx.room);
        let (id, head) = jobs.run_sync(
            "codex",
            &Config::default(),
            "edit",
            |id| {
                let pending = fx.pending(id, "feature", "one\ntwo\n")?;
                let head = pending.head.clone();
                jobs.save_reply(id, "reply")?;
                jobs.save_merge_result(id, json!({"agent": "codex"}))?;
                jobs.enter_merge(id)?;
                fs::write(fx.project.join("seed"), "dirty\n")?;
                let outcome = fx.process(id, pending);
                jobs.finish_merge(id, false, outcome.reason)?;
                Ok((id.to_owned(), head))
            },
            |_| json!({"text": "reply"}),
        )?;
        fs::write(fx.project.join("seed"), "seed\n")?;
        git(
            &fx.project,
            &["merge", "--no-ff", "-q", "-m", "merge by hand", &head],
        )?;
        Ok(id)
    }

    /// Acknowledging a landing outside the queue takes it out of the queue view; the view
    /// keeps it in `acknowledged_outside`, which `roomia status --all` lists.
    #[test]
    fn acknowledging_a_landing_outside_hides_it_and_keeps_it_for_all() -> Result<()> {
        let fx = Fixture::new()?;
        let id = hand_merged_job(&fx)?;
        let view = snapshot(&fx.room)?;
        assert_eq!(view.landed_outside.len(), 1, "{view:?}");
        assert!(view.landed_outside[0].outside.acknowledged.is_none());

        let jobs = Jobs::new(&fx.room);
        assert!(jobs.acknowledge_outside("nosuch", "x").is_err());
        let result = jobs.acknowledge_outside(&id, " seen, hand merge ")?;
        assert_eq!(result["acknowledged"]["note"], "seen, hand merge");

        let view = snapshot(&fx.room)?;
        assert!(view.landed_outside.is_empty(), "{view:?}");
        assert!(view.parked.is_empty(), "{view:?}");
        let [kept] = view.acknowledged_outside.as_slice() else {
            panic!("{view:?}");
        };
        assert_eq!(kept.id, id);
        let ack = kept.outside.acknowledged.as_ref().expect("acknowledged");
        assert_eq!(ack.note, "seen, hand merge");
        assert!(!ack.at.is_empty());
        // The record still says it landed outside; acknowledging again keeps the first note.
        let again = jobs.acknowledge_outside(&id, "later")?;
        assert_eq!(again["acknowledged"]["note"], "seen, hand merge");
        Ok(())
    }

    /// A job the queue accepted in the ordinary way.
    fn accepted_job(fx: &Fixture) -> Result<String> {
        let jobs = Jobs::new(&fx.room);
        jobs.run_sync(
            "codex",
            &Config::default(),
            "edit",
            |id| {
                let pending = fx.pending(id, "other", "other\n")?;
                jobs.save_reply(id, "reply")?;
                jobs.save_merge_result(id, json!({"agent": "codex"}))?;
                jobs.enter_merge(id)?;
                let outcome = fx.process(id, pending);
                jobs.finish_merge(id, outcome.state.landed(), outcome.reason)?;
                Ok(id.to_owned())
            },
            |_| json!({"text": "reply"}),
        )
    }

    fn reply_of(fx: &Fixture, id: &str) -> Result<String> {
        Ok(fs::read_to_string(
            fx.room.path().join("jobs").join(format!("{id}.md")),
        )?)
    }

    /// Makes the finished job a background one, whose result the unread list tracks, and marks
    /// it seen: closing it by hand must bring it back once.
    fn as_background_seen(fx: &Fixture, id: &str) -> Result<()> {
        let path = fx.room.path().join("jobs").join(format!("{id}.json"));
        let mut record: Value = serde_json::from_slice(&fs::read(&path)?)?;
        record["background"] = true.into();
        record["seen_at"] = "2026-12-10T11:44:15Z".into();
        fs::write(&path, serde_json::to_vec(&record)?)?;
        Ok(())
    }

    fn unread(fx: &Fixture, id: &str) -> bool {
        crate::jobs::statusline_jobs(fx.room.path())
            .iter()
            .any(|job| job.id == id && job.unread_finish())
    }

    /// The leader fixed a blocked job by hand and landed it: `merge ack --job` puts the diff in
    /// its note, closes it as accepted, frees its chair and lists it once as unread.
    #[test]
    fn a_job_fixed_by_hand_is_closed_as_accepted_with_its_diff() -> Result<()> {
        let fx = Fixture::new()?;
        let id = hand_merged_job(&fx)?;
        let jobs = Jobs::new(&fx.room);
        as_background_seen(&fx, &id)?;
        assert!(!unread(&fx, &id));
        let result = jobs.acknowledge_hand_fix(&id, "fixed the conflict", Some(&id))?;
        assert_eq!(result["closed"], id.as_str());
        assert_eq!(result["acknowledged"]["note"], "fixed the conflict");

        let reply = reply_of(&fx, &id)?;
        assert!(reply.starts_with("reply\n\n## Fixed by hand"), "{reply}");
        assert!(reply.contains("fixed by hand by the leader: fixed the conflict"));
        assert!(reply.contains("feature"), "{reply}");
        assert!(reply.contains("+two"), "{reply}");
        assert!(!reply.contains("unavailable"), "{reply}");

        let status = jobs.status(Some(&id))?;
        assert_eq!(status["status"], "done");
        assert_eq!(status["merge"]["state"], "accepted");
        assert!(
            status["merge"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with("fixed by hand by the leader"))
        );
        assert!(status["chair"].is_null(), "{status}");
        assert!(unread(&fx, &id));
        // The leader reads and dismisses it like any other finished job.
        jobs.dismiss(&id)?;
        assert!(!unread(&fx, &id));
        Ok(())
    }

    /// Without a readable diff the note says so, and still names the files it changed.
    #[test]
    fn a_hand_fix_without_a_diff_says_so() -> Result<()> {
        let fx = Fixture::new()?;
        let id = hand_merged_job(&fx)?;
        let jobs = Jobs::new(&fx.room);
        jobs.acknowledge_fixed(&id, "fixed it", Some(&id), |_| None)?;
        let reply = reply_of(&fx, &id)?;
        assert!(
            reply.contains("The hand-made diff is unavailable"),
            "{reply}"
        );
        assert!(!reply.contains("```diff"), "{reply}");
        Ok(())
    }

    #[test]
    fn a_long_hand_diff_is_cut_with_a_marker() {
        let text: String = (0..250).map(|n| format!("line {n}\n")).collect();
        let capped = crate::landed_outside::cap_lines(&text, 200);
        assert_eq!(capped.lines().count(), 201);
        assert!(capped.ends_with("[diff truncated: 50 more lines not shown]"));
        assert_eq!(crate::landed_outside::cap_lines("a\nb", 200), "a\nb");
    }

    #[test]
    fn an_unknown_dismissed_or_accepted_job_is_refused_and_nothing_changes() -> Result<()> {
        let fx = Fixture::new()?;
        let id = hand_merged_job(&fx)?;
        let jobs = Jobs::new(&fx.room);
        let before = reply_of(&fx, &id)?;
        let error = jobs
            .acknowledge_fixed(&id, "x", Some("zzzzz"), |_| Some("d".into()))
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("zzzzz is unknown"),
            "{error:#}"
        );
        assert_eq!(reply_of(&fx, &id)?, before);
        assert!(!jobs.status(Some(&id))?["merge"]["outside"]["acknowledged"].is_object());
        assert_eq!(jobs.status(Some(&id))?["merge"]["state"], "landed_outside");
        assert!(
            jobs.acknowledge_hand_fix("nosuch", "x", Some("nosuch"))
                .is_err()
        );

        // A dismissed job is not closed.
        jobs.dismiss(&id)?;
        let error = jobs.acknowledge_hand_fix(&id, "x", Some(&id)).unwrap_err();
        assert!(format!("{error:#}").contains("dismissed"), "{error:#}");
        assert_eq!(reply_of(&fx, &id)?, before);
        assert_eq!(jobs.status(Some(&id))?["merge"]["state"], "landed_outside");

        // A job the queue accepted is already accepted.
        let other = accepted_job(&fx)?;
        let error = jobs
            .acknowledge_hand_fix(&id, "x", Some(&other))
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("already accepted"),
            "{error:#}"
        );
        let state = jobs.status(Some(&other))?["merge"]["state"].clone();
        assert!(state.as_str().is_some_and(|s| s.starts_with("accepted")));
        Ok(())
    }

    #[test]
    fn closing_a_job_by_hand_twice_changes_nothing() -> Result<()> {
        let fx = Fixture::new()?;
        let id = hand_merged_job(&fx)?;
        let jobs = Jobs::new(&fx.room);
        let first = jobs.acknowledge_hand_fix(&id, "first", Some(&id))?;
        let reply = reply_of(&fx, &id)?;
        let status = jobs.status(Some(&id))?;
        let again = jobs.acknowledge_hand_fix(&id, "second", Some(&id))?;
        assert_eq!(again["already"], true);
        assert_eq!(again["acknowledged"], first["acknowledged"]);
        assert_eq!(reply_of(&fx, &id)?, reply);
        assert_eq!(reply.matches("## Fixed by hand").count(), 1);
        assert_eq!(jobs.status(Some(&id))?, status);
        // Even after the leader dismissed the result.
        jobs.dismiss(&id)?;
        assert_eq!(
            jobs.acknowledge_hand_fix(&id, "third", Some(&id))?["already"],
            true
        );
        assert_eq!(reply_of(&fx, &id)?, reply);
        Ok(())
    }

    /// A landing carrying the leader's own mark counts as acknowledged at once.
    #[test]
    fn a_leader_landing_is_acknowledged_at_once() {
        let mut landing = OutsideLanding {
            leader: Some("claude2".into()),
            at: Some("2026-12-10T11:44:15-03:00".into()),
            ..OutsideLanding::default()
        };
        landing.settle();
        assert!(landing.acknowledged.is_some());
        let mut hand = OutsideLanding {
            by: "Test (no Roomia mark)".into(),
            ..OutsideLanding::default()
        };
        hand.settle();
        assert!(hand.acknowledged.is_none());
    }

    /// Issue 123: a queued job whose same changes reached the branch as a chair commit is
    /// recorded by the queue as landed outside, naming that commit, not landed a second time.
    #[test]
    fn an_unchanged_branch_head_reuses_the_detection_result() -> Result<()> {
        let fx = Fixture::new()?;
        let pending = fx.pending("cached", "feature", "changes\n")?;
        let (dir, source) = workspace::sealed_git(&fx.room, "cached")?;
        let detect = |dir: &Path, current: &str| {
            landed_outside::detect_at(
                dir,
                &fx.room,
                "cached",
                &pending.head,
                &source.base,
                current,
                None,
            )
        };
        assert!(detect(&dir, &fx.base)?.is_none());
        // A cache miss would have to run Git, which cannot start in this directory.
        let missing = fx.dir.join("missing");
        assert!(detect(&missing, &fx.base)?.is_none());
        pending.worktree.candidate(&fx.base)?;
        commit(&fx.project, "unrelated", "leader edit\n")?;
        git(&fx.project, &["cherry-pick", &pending.head])?;
        let current = fx.head()?;
        assert_ne!(current, fx.base);
        assert!(detect(&missing, &current).is_err());
        let landing = detect(&dir, &current)?.expect("cherry-pick landed");
        assert_eq!(landing.how, Some(Holds::Changes));
        assert_eq!(landing.commit, current);
        assert!(detect(&missing, &current)?.is_some());
        Ok(())
    }

    #[test]
    fn a_manually_landed_tested_commit_keeps_its_gate_result() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[merge]\nsandbox_tests = false\nland_when_dirty = \"never\"\n[tests]\ncommand = 'true'\n")?;
        let jobs = Jobs::new(&fx.room);
        let id = jobs.run_sync(
            "codex",
            &Config::default(),
            "edit",
            |id| {
                let pending = fx.pending(id, "feature", "one\n")?;
                jobs.enter_merge(id)?;
                fs::write(fx.project.join("seed"), "dirty\n")?;
                let parked = fx.process(id, pending);
                assert_eq!(parked.state, MergeState::Parked);
                jobs.finish_merge(id, false, parked.reason)?;
                fs::write(fx.project.join("seed"), "seed\n")?;
                git(
                    &fx.project,
                    &["merge", "--ff-only", parked.tested.as_deref().unwrap()],
                )?;
                Ok(id.to_owned())
            },
            |_| json!({"text": "reply"}),
        )?;
        let queue = snapshot(&fx.room)?;
        assert_eq!(queue.landed_outside[0].id, id);
        assert!(!queue.landed_outside[0].outside.gate_skipped);
        Ok(())
    }

    #[test]
    fn the_queue_records_a_job_whose_changes_a_chair_commit_landed() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[merge]\nsandbox_tests = false\n")?;
        let pending = fx.pending("q1abc", "feature", "same\n")?;
        let head = pending.head.clone();
        fs::write(fx.project.join("feature"), "same\n")?;
        git(&fx.project, &["add", "feature"])?;
        git(&fx.project, &["commit", "-qm", "Roomia chair job q1abc"])?;
        let chair = fx.head()?;
        commit(&fx.project, "later", "later\n")?;
        let after = fx.head()?;

        let held = landed_outside::detect(&fx.room, "q1abc", &head, None, None).expect("landed");
        assert_eq!(held.commit, chair);
        assert_eq!(held.how, Some(Holds::Changes));
        assert_eq!(held.by, "Roomia chair job q1abc (this job)");

        let outcome = fx.process("q1abc", pending);
        assert_eq!(outcome.state, MergeState::LandedOutside, "{outcome:?}");
        assert!(outcome.state.landed());
        let outside = outcome.outside.expect("landing");
        assert_eq!(outside.commit, chair);
        assert!(outside.gate_skipped);
        assert_eq!(fx.head()?, after, "nothing landed a second time");
        assert!(!fx.landed(&head)?);
        Ok(())
    }

    #[test]
    fn refresh_records_a_landed_queue_entry_after_its_runner_exits() -> Result<()> {
        let fx = Fixture::new()?;
        let id = "q1abc";
        let pending = fx.pending(id, "feature", "recovered\n")?;
        let queue = fx.queue()?;
        let entry = fx.dead_entry(id, EntryState::Queued, &pending.head, 0);
        queue.append(&fx.room, &entry)?;
        let path = fx.room.path().join("jobs");
        fs::create_dir_all(&path)?;
        fs::write(
            path.join(format!("{id}.json")),
            serde_json::to_vec(&json!({
                "id": id, "status": "merging", "agent": "codex", "task": "Recover feature",
                "started": Utc::now(), "pid": entry.pid, "birth": entry.birth,
            }))?,
        )?;
        pending.worktree.candidate(&fx.base)?;
        git(&fx.project, &["merge", "--ff-only", &pending.head])?;

        let view = snapshot(&fx.room)?;
        assert_eq!(view.length, 0);
        assert!(!view.landed_outside[0].recorded);
        crate::view::reconcile_outside_landings(&fx.room, &view)?;
        assert!(queue.entries()?.is_empty());
        let view = snapshot(&fx.room)?;
        assert!(view.landed_outside[0].recorded);
        assert_eq!(view.landed_outside[0].outside.commit, pending.head);
        assert!(view.parked.is_empty());
        assert!(fs::read_to_string(fx.room.path().join("minutes.md"))?.contains(id));
        Ok(())
    }

    #[test]
    fn a_leader_commit_during_the_test_retests_and_too_many_park() -> Result<()> {
        let fx = Fixture::new()?;
        let count = fx.dir.join("count");
        let config = |limit: u32| {
            format!(
                "[merge]\nsandbox_tests = false\nmax_retests = 1\n[tests]\n\
                 command = 'n=$(cat {count} 2>/dev/null || echo 0); n=$((n+1)); \
                 echo $n > {count}; if [ $n -le $LIMIT ]; then git -C {project} \
                 -c user.name=Leader -c user.email=leader@localhost -c commit.gpgSign=false \
                 commit -q --allow-empty -m leader$n; fi'\n\
                 env = {{ LIMIT = \"{limit}\", GIT_CONFIG_GLOBAL = \"/dev/null\", \
                 GIT_CONFIG_NOSYSTEM = \"1\" }}\n",
                count = count.display(),
                project = fx.project.display(),
            )
        };
        let a = fx.pending("a", "a", "a\n")?;
        let c = fx.pending("c", "c", "c\n")?;
        let (a_head, c_head) = (a.head.clone(), c.head.clone());

        // One leader commit during the first run: rebuilt on it, retested, landed.
        fx.config(&config(1))?;
        let first = fx.process("a", a);
        assert_eq!(first.state, MergeState::Accepted, "{first:?}");
        assert_eq!(first.retests, 1);
        assert_eq!(fs::read_to_string(&count)?.trim(), "2");
        assert!(fx.landed(&a_head)?);
        assert_eq!(
            git(&fx.project, &["log", "-1", "--format=%s", "HEAD^1"])?,
            "leader1"
        );

        // The leader commits during every run: past max_retests the entry is parked.
        fs::remove_file(&count)?;
        fx.config(&config(10))?;
        let second = fx.process("c", c);
        assert_eq!(second.state, MergeState::Parked, "{second:?}");
        assert_eq!(second.retests, 1);
        assert!(second.reason.as_deref().unwrap().contains("max_retests"));
        assert_eq!(fs::read_to_string(&count)?.trim(), "2");
        assert!(!fx.landed(&c_head)?);
        assert!(Worktree::load(&fx.room, "c").is_ok());
        assert!(fx.queue()?.entries()?.is_empty());
        Ok(())
    }

    #[test]
    fn cargo_workspaces_run_from_their_own_folders_in_both_gates() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let fx = Fixture::new()?;
        let bin = fx.dir.join("bin");
        fs::create_dir(&bin)?;
        let cargo = bin.join("cargo");
        let runs = fx.dir.join("runs");
        fs::write(
            &cargo,
            "#!/bin/sh\nprintf '%s %s\\n' \"${PWD##*/}\" \"$*\" >> \"$RUNS\"\n",
        )?;
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))?;
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\n[tests]\ncommand = 'cargo clippy --all-targets -- -D warnings && cargo test --workspace'\n\
             [tests.env]\nPATH = {:?}\nRUNS = {:?}\n",
            bin, runs,
        ))?;
        fs::create_dir(fx.project.join("app"))?;
        commit(&fx.project, "app/Cargo.toml", "[workspace]\n")?;
        let pending = fx.pending("app", "app/source.rs", "pub fn a() {}\n")?;
        let policy = RoomPolicy::load(fx.room.path())?;
        let changed = pending.worktree.sealed_paths(&pending.head)?;
        let checked =
            crate::check::run_outcome(&fx.room, &policy, &pending.worktree.path, &changed, || {
                false
            });
        assert!(checked.is_passed(), "{checked:?}");
        assert_eq!(checked.commands.len(), 2);
        let app_checks = "app clippy --manifest-path Cargo.toml --workspace --all-targets -- -D warnings\n\
                          app test --manifest-path Cargo.toml --workspace\n";
        assert!(fs::read_to_string(&runs)?.contains(app_checks));
        fs::remove_file(&runs)?;

        let outcome = fx.process("app", pending);
        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert_eq!(outcome.tests.len(), 2);
        assert!(fs::read_to_string(&runs)?.contains(app_checks));
        fs::remove_file(&runs)?;

        // Even a malformed workspace manifest must be sent to Cargo for verification.
        let pending = fx.pending("queue-app", "app/Cargo.toml", "[workspace\n")?;
        let outcome = fx.process("queue-app", pending);
        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert_eq!(outcome.tests.len(), 2);
        assert!(fs::read_to_string(&runs)?.contains(app_checks));

        fs::remove_file(&runs)?;
        let pending = fx.pending("root", "source.rs", "pub fn c() {}\n")?;
        let outcome = fx.process("root", pending);
        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert_eq!(outcome.tests.len(), 1);
        assert!(!fs::read_to_string(&runs)?.contains("app "));
        Ok(())
    }

    #[test]
    fn no_test_command_lands_unverified() -> Result<()> {
        let fx = Fixture::new()?;
        let a = fx.pending("a", "a", "a\n")?;
        let head = a.head.clone();
        let outcome = fx.process("a", a);
        assert_eq!(outcome.state, MergeState::AcceptedUnverified, "{outcome:?}");
        assert!(
            outcome
                .reason
                .as_deref()
                .unwrap()
                .contains("no test command")
        );
        assert!(outcome.tests.is_empty());
        assert!(!outcome.sandboxed);
        assert_eq!(fx.head()?, head);
        assert!(outcome.log.as_ref().unwrap().is_file());
        let value = outcome.to_value();
        assert_eq!(value["state"], "accepted_unverified");
        assert_eq!(value["sandboxed"], false);
        assert!(Worktree::load(&fx.room, "a").is_err());
        Ok(())
    }

    #[test]
    fn unavailable_test_sandbox_parks_the_merge_and_skips_the_command() -> Result<()> {
        let fx = Fixture::new()?;
        let checkout = workspace::integration_checkout(&fx.room)?;
        let marker = checkout.path().join("ran");
        fx.config(&format!(
            "[merge]\nsandbox_tests = true\n[sandbox]\nhide = [{}]\n\
             [tests]\ncommand = 'touch ran'\n",
            serde_json::to_string(checkout.path())?,
        ))?;
        drop(checkout);
        let pending = fx.pending("a", "a", "a\n")?;
        let before = fx.head()?;

        let outcome = fx.process("a", pending);

        assert_eq!(outcome.state, MergeState::Parked, "{outcome:?}");
        assert_eq!(outcome.to_value()["sandboxed"], false);
        assert!(outcome.tests.is_empty());
        assert!(!marker.exists());
        assert_eq!(fx.head()?, before);
        let reason = outcome.reason.as_deref().unwrap();
        assert!(reason.contains("Test sandbox unavailable"), "{reason}");
        assert!(reason.contains("nothing landed"), "{reason}");
        assert!(fx.log("a")?.contains(reason));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sandboxed_merge_tests_use_the_candidate_and_isolate_writes_and_network() -> Result<()> {
        let fx = Fixture::new()?;
        let checkout = workspace::integration_checkout(&fx.room)?;
        let build_file = checkout.path().join("checks/build-output");
        // The merge sandbox masks /tmp and the fixture cache. /var/tmp is visible read-only.
        let var_tmp = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/var/tmp"));
        let host_dir = tempfile::tempdir_in(var_tmp)?;
        let outside = host_dir.path().join("outside");
        fs::write(&outside, "host file")?;
        fx.config(&format!(
            r#"
[tests]
always = [".", "checks"]
command = 'test -f seed && test -d checks'
env = {{ OUTSIDE = {}, HOST_NET = {} }}

[tests.folders]
checks = '''
set -eu
test -f candidate
test -r "$OUTSIDE"
net=$(readlink /proc/self/ns/net)
test "$net" != "$HOST_NET"
if (echo changed > "$OUTSIDE") 2>/dev/null; then exit 1; fi
echo built > build-output
'''
"#,
            serde_json::to_string(&outside)?,
            serde_json::to_string(&fs::read_link("/proc/self/ns/net")?)?,
        ))?;
        drop(checkout);
        let worktree = Worktree::create(&fx.room, "a")?;
        fs::create_dir(worktree.path.join("checks"))?;
        commit(&worktree.path, "checks/candidate", "job change\n")?;
        let head = worktree.seal("a", &[])?;

        let outcome = fx.process("a", PendingMerge::new(worktree, head));

        if outcome.state == MergeState::Parked {
            let reason = outcome.reason.as_deref().unwrap();
            assert!(reason.contains("Test sandbox unavailable"), "{reason}");
            assert!(!outcome.sandboxed);
            assert!(outcome.tests.is_empty());
            assert!(!build_file.exists());
            eprintln!("skipping bubblewrap execution: {reason}");
        } else {
            assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
            assert_eq!(outcome.to_value()["sandboxed"], true);
            assert_eq!(outcome.tests.len(), 2);
            assert!(outcome.tests.iter().all(|test| test.state == "passed"));
            assert_eq!(fs::read_to_string(build_file)?, "built\n");
        }
        assert_eq!(fs::read_to_string(outside)?, "host file");
        Ok(())
    }

    #[test]
    fn failing_tests_keep_the_worktree_and_cap_the_excerpt() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config(
            "[merge]\nsandbox_tests = false\nexcerpt_lines = 5\nretry_failed_test = false\n[tests]\n\
             command = 'i=0; while [ $i -lt 50 ]; do echo line$i; i=$((i+1)); done; exit 1'\n",
        )?;
        let a = fx.pending("a", "a", "a\n")?;
        let outcome = fx.process("a", a);
        assert_eq!(outcome.state, MergeState::TestsFailed, "{outcome:?}");
        assert_eq!(
            outcome.excerpt.lines().collect::<Vec<_>>(),
            ["line45", "line46", "line47", "line48", "line49"]
        );
        assert!(outcome.excerpt_truncated);
        assert_eq!(outcome.tests[0].state, "failed");
        assert_eq!(outcome.tests[0].exit, Some(1));
        assert_eq!(fx.head()?, fx.base);
        assert!(outcome.recovery.is_some());
        assert!(Worktree::load(&fx.room, "a").is_ok());
        let log = fx.log("a")?;
        assert!(log.contains("line0\n") && log.contains("line49\n"), "{log}");
        Ok(())
    }

    #[test]
    fn excerpt_keeps_the_last_lines_and_at_most_2000_characters() {
        let text = (0..100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (short, truncated) = excerpt(&text, 40);
        assert!(truncated);
        assert_eq!(short.lines().count(), 40);
        assert_eq!(short.lines().last(), Some("line 99"));
        assert_eq!(short.lines().next(), Some("line 60"));

        let wide = format!("{}\nend", "é".repeat(3000));
        let (capped, truncated) = excerpt(&wide, 40);
        assert!(truncated);
        assert_eq!(capped.chars().count(), EXCERPT_CHARS);
        assert!(capped.ends_with("\nend"));

        assert_eq!(excerpt("a\nb\n", 40), ("a\nb".to_owned(), false));
        assert_eq!(excerpt("a\nb", 0), (String::new(), true));
    }

    #[test]
    fn empty_reply_without_work_fails() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[merge]\nsandbox_tests = false\n")?;
        // Ensure jobs directory exists (normally created when job is registered).
        fs::create_dir_all(fx.room.path().join("jobs"))?;
        let worktree = Worktree::create(&fx.room, "empty")?;
        // No commits made in the worktree.
        let head = worktree.seal("empty", &[])?;
        let pending = PendingMerge::new(worktree, head);
        // Write an empty reply file.
        fs::write(fx.room.path().join("jobs/empty.md"), "")?;
        let outcome = fx.process("empty", pending);
        assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
        assert_eq!(
            outcome.reason.as_deref(),
            Some("the agent returned an empty reply and changed nothing")
        );
        // Room branch should not have moved.
        assert_eq!(fx.head()?, fx.base);
        Ok(())
    }

    #[test]
    fn non_empty_reply_without_work_is_accepted() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[merge]\nsandbox_tests = false\n")?;
        // Ensure jobs directory exists (normally created when job is registered).
        fs::create_dir_all(fx.room.path().join("jobs"))?;
        let worktree = Worktree::create(&fx.room, "review")?;
        // No commits made in the worktree.
        let head = worktree.seal("review", &[])?;
        let pending = PendingMerge::new(worktree, head);
        // Write a non-empty reply file (simulating a review).
        fs::write(fx.room.path().join("jobs/review.md"), "Review: looks good!")?;
        let outcome = fx.process("review", pending);
        // Should be accepted (the room branch already holds the job's work).
        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert_eq!(
            outcome.reason.as_deref(),
            Some("the room branch already holds the job's work")
        );
        // Room branch should not have moved (still at base).
        assert_eq!(fx.head()?, fx.base);
        Ok(())
    }

    /// A job that commits nothing and writes `report` into the ignored `deliverables/` of its
    /// checkout, in a room at `.roomia` that already holds `existing` under that name.
    fn accept_report_only(existing: Option<&str>) -> Result<(Fixture, Value, MergeOutcome)> {
        let mut fx = Fixture::new()?;
        commit(&fx.project, ".gitignore", "/deliverables/\n")?;
        fx.room = Room::init_with_workspace(fx.project.join(".roomia"), Some(&fx.project))?;
        fx.config("[merge]\nsandbox_tests = false\n")?;
        let kept = fx.room.path().join("deliverables");
        if let Some(existing) = existing {
            fs::create_dir_all(&kept)?;
            fs::write(kept.join("audit.md"), existing)?;
        }
        let jobs = Jobs::new(&fx.room);
        let (id, outcome) = jobs.run_sync(
            "codex",
            &Config::default(),
            "audit",
            |id| {
                let worktree = Worktree::create(&fx.room, id)?;
                fs::create_dir_all(worktree.path.join("deliverables"))?;
                fs::write(worktree.path.join("deliverables/audit.md"), "report\n")?;
                let head = worktree.seal(id, &[])?;
                let checkout = worktree.path.clone();
                jobs.save_reply(id, "agent reply")?;
                jobs.enter_merge(id)?;
                let outcome = fx.process(id, PendingMerge::new(worktree, head));
                assert!(!checkout.exists(), "{outcome:?}");
                jobs.finish_merge(id, outcome.state.landed(), outcome.reason.clone())?;
                Ok((id.to_owned(), outcome))
            },
            |_| json!({"text": "agent reply"}),
        )?;
        let record = fx.room.path().join("jobs").join(format!("{id}.json"));
        let job = serde_json::from_slice(&fs::read(record)?)?;
        Ok((fx, job, outcome))
    }

    #[test]
    fn a_report_only_in_the_worktree_is_kept_after_acceptance() -> Result<()> {
        let (fx, job, outcome) = accept_report_only(None)?;
        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        let copy = fx.room.path().join("deliverables/audit.md");
        assert_eq!(fs::read_to_string(&copy)?, "report\n");
        let note = format!("deliverables/audit.md as {}", copy.display());
        assert!(outcome.reason.unwrap().contains(&note));
        assert!(job["changes"].as_str().unwrap().contains(&note), "{job}");
        Ok(())
    }

    #[test]
    fn an_untracked_deliverable_without_a_reply_is_kept_when_up_to_date() -> Result<()> {
        let mut fx = Fixture::new()?;
        fx.room = Room::init_with_workspace(fx.project.join(".roomia"), Some(&fx.project))?;
        let worktree = Worktree::create(&fx.room, "report")?;
        let checkout = worktree.path.clone();
        let file = "deliverables/review.md";
        fs::create_dir(checkout.join("deliverables"))?;
        fs::write(checkout.join(file), "review\n")?;
        assert_eq!(
            git(&checkout, &["ls-files", "--others", "--exclude-standard"])?,
            file
        );
        let head = worktree.seal("report", &[])?;
        assert_eq!(head, fx.base);

        let outcome = fx.process("report", PendingMerge::new(worktree, head));
        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert_eq!(outcome.from, outcome.to);
        assert_eq!(fx.head()?, fx.base);
        assert!(outcome.tests.is_empty());
        let copy = fx.room.path().join(file);
        assert_eq!(fs::read_to_string(&copy)?, "review\n");
        assert_eq!(
            outcome.reason,
            Some(format!(
                "the room branch already holds the job's work; kept files the room branch does not hold: {file} as {}",
                copy.display()
            ))
        );
        assert!(!checkout.exists(), "{outcome:?}");
        Ok(())
    }

    #[test]
    fn a_declared_file_written_only_under_deliverables_does_not_land() -> Result<()> {
        let fx = Fixture::new()?;
        let worktree = Worktree::create(&fx.room, "a")?;
        let record = Jobs::new(&fx.room).path("a", "json")?;
        fs::create_dir_all(record.parent().context("no jobs folder")?)?;
        fs::write(
            &record,
            serde_json::to_vec(&json!({
                "id": "a", "status": "merging", "agent": "codex", "task": "Write the README",
                "started": Utc::now(), "pid": process::id(),
                "birth": jobs::process_birth(process::id()),
                "access": {"edit": ["README.md"]},
            }))?,
        )?;
        let checkout = worktree.path.clone();
        fs::create_dir_all(checkout.join("deliverables"))?;
        fs::write(checkout.join("deliverables/README.md"), "readme\n")?;
        let head = worktree.seal("a", &[])?;

        let outcome = fx.process("a", PendingMerge::new(worktree, head));

        assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
        let copy = fx.room.path().join("deliverables/README.md");
        assert_eq!(fs::read_to_string(&copy)?, "readme\n");
        let reason = outcome.reason.context("no reason")?;
        assert!(reason.contains("declared README.md"), "{reason}");
        assert!(reason.contains(&copy.display().to_string()), "{reason}");
        assert!(checkout.exists());
        assert_eq!(fx.head()?, fx.base);
        Ok(())
    }

    #[test]
    fn an_identical_kept_report_is_not_duplicated() -> Result<()> {
        let (fx, job, outcome) = accept_report_only(Some("report\n"))?;
        assert_eq!(
            outcome.reason.as_deref(),
            Some("the room branch already holds the job's work")
        );
        assert_eq!(job["changes"], Value::Null);
        assert_eq!(
            fs::read_dir(fx.room.path().join("deliverables"))?.count(),
            1
        );
        Ok(())
    }

    #[test]
    fn a_different_report_in_the_room_is_not_overwritten() -> Result<()> {
        let (fx, job, _) = accept_report_only(Some("older\n"))?;
        let kept = fx.room.path().join("deliverables");
        assert_eq!(fs::read_to_string(kept.join("audit.md"))?, "older\n");
        let id = job["id"].as_str().unwrap();
        let copy = kept.join(format!("audit-{id}.md"));
        assert_eq!(fs::read_to_string(copy)?, "report\n");
        Ok(())
    }

    /// A job whose commit the room branch already holds, merged by hand before the queue ran
    /// it, still keeps the files it left in `deliverables/` before its checkout goes.
    #[test]
    fn a_deliverable_is_kept_when_the_job_landed_outside_the_queue() -> Result<()> {
        let fx = Fixture::new()?;
        fx.config("[merge]\nsandbox_tests = false\n")?;
        let jobs = Jobs::new(&fx.room);
        let (id, outcome, checkout) = jobs.run_sync(
            "codex",
            &Config::default(),
            "edit",
            |id| {
                let pending = fx.pending(id, "feature", "one\ntwo\n")?;
                let checkout = pending.worktree.path.clone();
                fs::create_dir_all(checkout.join("deliverables"))?;
                fs::write(checkout.join("deliverables/audit.md"), "report\n")?;
                // The job's commits live in its private Git directory until the queue imports
                // them, so the leader fetches the head before merging it by hand.
                git(
                    &fx.project,
                    &["fetch", "-q", &checkout.to_string_lossy(), &pending.head],
                )?;
                git(
                    &fx.project,
                    &[
                        "merge",
                        "--no-ff",
                        "-q",
                        "-m",
                        "merge by hand",
                        &pending.head,
                    ],
                )?;
                jobs.save_reply(id, "reply")?;
                jobs.enter_merge(id)?;
                let outcome = fx.process(id, pending);
                jobs.finish_merge(id, outcome.state.landed(), outcome.reason.clone())?;
                Ok((id.to_owned(), outcome, checkout))
            },
            |_| json!({"text": "reply"}),
        )?;
        assert_eq!(outcome.state, MergeState::LandedOutside, "{outcome:?}");
        let copy = fx.room.path().join("deliverables/audit.md");
        assert_eq!(fs::read_to_string(&copy)?, "report\n");
        assert!(
            outcome
                .reason
                .unwrap()
                .contains(&copy.display().to_string()),
            "{id}"
        );
        assert!(checkout.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn merge_logs_are_private_and_tighten_existing_files() -> Result<()> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let _umask = crate::jobs::test_umask_zero();
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path().join("room"))?;
        let jobs_dir = room.path().join("jobs");
        assert!(!jobs_dir.exists());

        MergeLog::new(&room, "m0001").raw("fresh merge log\n");
        assert_eq!(fs::metadata(&jobs_dir)?.mode() & 0o777, 0o700);
        let fresh = jobs_dir.join("m0001.merge.log");
        assert_eq!(fs::metadata(&fresh)?.mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&fresh)?, "fresh merge log\n");

        let existing = jobs_dir.join("m0002.merge.log");
        fs::write(&existing, "before\n")?;
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o644))?;
        assert_eq!(fs::metadata(&existing)?.mode() & 0o777, 0o644);
        MergeLog::new(&room, "m0002").raw("after\n");
        assert_eq!(fs::metadata(&existing)?.mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&existing)?, "before\nafter\n");
        Ok(())
    }
}

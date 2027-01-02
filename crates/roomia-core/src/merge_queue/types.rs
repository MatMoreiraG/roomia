use super::*;

/// A sealed job worktree waiting to be merged: the worktree and the head `seal` returned.
pub struct PendingMerge {
    pub(crate) worktree: Worktree,
    pub(crate) head: String,
    /// Only carried across automatic fix rounds. A manual retry starts fresh.
    pub(super) failed_gate: Option<Box<FailedGate>>,
}

impl PendingMerge {
    pub(crate) fn new(worktree: Worktree, head: String) -> Self {
        Self {
            worktree,
            head,
            failed_gate: None,
        }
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
    /// passed, passed_on_retry, failed, timed_out or skipped.
    pub state: String,
    pub exit: Option<i32>,
    pub retried: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<String>,
    /// Why a skipped command did not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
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
    /// For a job that only wrote under `deliverables/` (#390): why it did not land, for the one
    /// time its session is resumed with it.
    #[serde(skip)]
    pub(crate) send_back: Option<String>,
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
    pub(super) fn new(state: MergeState, reason: impl Into<String>) -> Self {
        Self {
            state,
            reason: Some(reason.into()),
            ..Self::default()
        }
    }

    /// Ends the reason with the plain fact, so a pass without tests never reads as tested.
    pub(super) fn say_no_tests_ran(&mut self) {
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
    /// Under test or landing in the batch now running (`[merge] batch`); only one runs at a
    /// time, so every entry with this set is in the same one.
    pub batch: bool,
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

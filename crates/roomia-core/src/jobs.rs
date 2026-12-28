use roomia_platform::fs::FileLock as _;
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    env,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions, TryLockError},
    hash::{BuildHasher, RandomState},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{self, Child, Command, Stdio},
    sync::{LazyLock, Mutex, OnceLock, PoisonError},
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, FixedOffset, Local, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod auto_review;
mod reviewed;

pub use auto_review::AutoReview;
pub use reviewed::{
    Decision, Findings, NextStep, NoDiff, ReviewState, ReviewTags, Reviewer, Verdict, findings,
    review_state, standing_revert,
};

use crate::{
    access::{FileWait, JobAccess},
    adapter::{Config, Effort, Usage, provider_refusal},
    adapters::{agy, claude, codex, opencode},
    call_policy::{
        Approver, CheckPolicy, Continue, DEFAULT_PROGRESS_CHARS, DEFAULT_TIMEOUT, ReviewMode,
        RoomPolicy, UnansweredReview,
    },
    check::{CheckRun, GateOutcome, GateState, Limits, Next, Rounds, fix_allowance},
    cost_summary::{self, Comparison},
    estimates::{Estimates, History, dirty_done},
    events,
    lessons::{self, Entry, JobContext},
    merge_queue::{self, MergeOutcome, MergeState, PendingMerge},
    names::Names,
    plan::{Plan, TaskRef},
    registry,
    room::{Room, RoomFence, atomic_write, atomic_write_private, warn_corrupt},
    route::{
        ConversationOnLimit, MAX_CONVERSATION_ROUND_TRIPS, MIN_CONVERSATION_ROUND_TRIPS, Settings,
        valid_agent_name,
    },
    state::UnlockOnDrop,
    vault::{ChangedPath, JobNote, Landing, Vault, changed_paths},
    view::{JobView, Options, PromptPartView},
    worker_folders::WorkerCall,
    workspace::{Parent, SavedStart, SavedWork},
};

const RECENT_HANDOFFS: usize = 20;
const ID_SPACE: u32 = 32_u32.pow(5);
const QUEUE_INTERVAL: Duration = Duration::from_millis(200);
const MAX_QUEUE_INTERVAL: Duration = Duration::from_secs(2);
/// The most jobs of a room that run, are fixed or merge at once (#350): a merging job holds no
/// chair, so chairs alone would let sealed jobs pile up behind the merge queue.
const MAX_UNFINISHED: usize = 8;
const OWED_IDS: usize = 3;
const CANCELLED_ERROR: &str = "cancelled";
/// How long a Gemini handoff waits for its result file before it counts as failed.
pub(crate) const HANDOFF_TTL: chrono::Duration = chrono::Duration::hours(24);
const HANDOFF_EXPIRED_ERROR: &str = "handoff expired: no result file within 24 hours";

/// The digits of a job id, in order: [`short_id`] writes five of them.
const ID_ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

fn short_id(mut number: u32) -> String {
    let mut id = ['0'; 5];
    for digit in id.iter_mut().rev() {
        *digit = ID_ALPHABET[(number % 32) as usize] as char;
        number /= 32;
    }
    id.into_iter().collect()
}

/// Whether `text` has the shape of an id [`short_id`] writes: five of its digits.
pub(crate) fn is_job_id(text: &str) -> bool {
    text.len() == 5 && text.bytes().all(|byte| ID_ALPHABET.contains(&byte))
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Running,
    Waiting,
    Handoff,
    Review,
    /// The agent finished and the work is in the merge queue.
    Merging,
    Done,
    Failed,
    Timeout,
    LimitHit,
    /// The merge could not land (conflict, failed tests, moved branch). Terminal.
    Blocked,
    /// Roomia stopped the running job at a limit (a cap guard, a provider window or the hard
    /// token cap), saved its work and asked the leader what to do with the rest (C13). Unlike
    /// `LimitHit`, which means refused before any work was done.
    StoppedAtLimit,
}

impl Status {
    pub fn pending(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Handoff | Self::Review | Self::Merging
        ) || self.seated()
    }

    pub(crate) fn seated(self) -> bool {
        matches!(self, Self::Running | Self::Waiting)
    }

    fn result_ready(self) -> bool {
        self == Self::Review || !self.pending()
    }

    pub fn label(self, chair: Option<usize>) -> String {
        match (self, chair) {
            (Self::Queued, _) => "queued".into(),
            (Self::Running, Some(chair)) => format!("chair {chair}"),
            (Self::Waiting, Some(chair)) => format!("chair {chair} (waiting)"),
            (Self::Waiting, None) => "waiting".into(),
            (Self::Merging, _) => "merging".into(),
            (Self::Review, _) => REVIEW_PHASE.into(),
            (Self::Blocked, Some(chair)) => format!("chair {chair} (blocked)"),
            (Self::Blocked, None) => "blocked".into(),
            (Self::Done, Some(chair)) => format!("chair {chair} (done)"),
            (Self::StoppedAtLimit, Some(chair)) => format!("chair {chair} (stopped at limit)"),
            (_, Some(chair)) => format!("chair {chair} (failed)"),
            (Self::Running, None) => "running".into(),
            (Self::Handoff, None) => "handoff".into(),
            (Self::Done, None) => "done".into(),
            (Self::StoppedAtLimit, None) => "stopped at limit".into(),
            _ => "failed".into(),
        }
    }

    fn display_order(self) -> u8 {
        match self {
            Self::Running | Self::Waiting | Self::Handoff | Self::Review | Self::Merging => 0,
            Self::Queued => 1,
            _ => 2,
        }
    }

    fn marker(self, chair: usize) -> String {
        match self {
            Self::Running | Self::Waiting => chair.to_string(),
            Self::Review | Self::Merging => format!("{chair}M"),
            Self::Done => format!("{chair}F"),
            _ => format!("{chair}X"),
        }
    }
}

pub const REVIEW_PHASE: &str = "waiting for leader review";
pub(crate) const REVIEW_HINT: &str = "Read the diff with job_review_diff or roomia merge review.";
/// Why anyone but the user is refused an approval with `[merge] approver = "user"`.
const USER_ONLY: &str = "this room lets only the user approve a job before it lands \
    ([merge] approver = \"user\"). Ask the user to approve it in the Jobs tab of the Roomia app, \
    or with roomia merge review and roomia merge approve in their own terminal";

#[derive(Clone, Deserialize, Serialize)]
struct ReviewRequest {
    base: String,
    commit: String,
    requested: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt: Option<String>,
    verdict: Option<ReviewVerdict>,
    /// The approval left changes out (#170): which, and where the whole work is saved. `commit`
    /// is then the commit built with the kept ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dropped: Option<String>,
    #[serde(flatten)]
    followup: reviewed::Followup,
}

#[derive(Clone, Deserialize, Serialize)]
struct ReviewVerdict {
    action: ReviewAction,
    reason: String,
    at: DateTime<Utc>,
    /// The job log's byte length when a send-back resumed the session into the same log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    log_offset: Option<u64>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ReviewAction {
    Approved,
    SentBack,
    Rejected,
}

/// Where a job that another one started from stands, while the room branch does not hold the
/// commit the other one pinned (#350). The texts are a few words for the leader.
pub(crate) enum ParentState {
    /// It may still land that work, so its child waits.
    Open(&'static str),
    /// It will not land that commit any more.
    Ended {
        why: &'static str,
        /// The room commit its record says it landed as, with other contents.
        landed: Option<String>,
    },
}

/// The review decision a detached `job-run` process was started to carry out (#326).
#[derive(Debug, PartialEq, Eq)]
pub enum ReviewWork {
    /// Run the approved commit through the merge queue.
    Merge,
    /// Resume the author with this note.
    Revision(String),
}

/// What dismissing a finished job clears, see [`Jobs::dismiss_as`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dismissal {
    /// The leader handled the result: it leaves the unread list (MCP `job_dismiss`).
    Result,
    /// Only the chair tile: the chair shows free and the result stays unread.
    Chair,
}

/// The job records [`Jobs::snapshot`] last parsed, by jobs folder and id, so a long-lived reader
/// of a large room parses only the records whose files changed.
type ParsedRecords = HashMap<String, (FileStamp, Job)>;

static PARSED: LazyLock<Mutex<HashMap<PathBuf, ParsedRecords>>> = LazyLock::new(Mutex::default);

/// Modification time, size and inode. Records are replaced by rename, which changes the inode.
type FileStamp = (SystemTime, u64, u64);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::symlink_metadata(path)
        .ok()
        .filter(|meta| meta.is_file())?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let inode = 0;
    Some((meta.modified().ok()?, meta.len(), inode))
}

/// Recorded on a `continue` job when the previous session's last context passed `max_context`
/// and roomia started a fresh session instead of resuming it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreshSession {
    pub last_context: u64,
    pub max_context: u64,
}

/// Multi-turn conversation state on a job holding its chair between turns (#249).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Conversation {
    pub round_trips: u32,
    pub limit: u32,
    pub on_limit: ConversationOnLimit,
}

/// A follow-up turn the round-trip limit holds back (#249): the job's agent and account, and its
/// conversation as recorded. The approval card for `on_limit = ask` describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LimitedConversation {
    pub agent: String,
    pub account: String,
    pub conversation: Conversation,
}

/// Fixed, write-once timestamps for each stage of a job (#350 slice 1a). Each stage is recorded
/// once when first reached and never moved; stages a job does not go through stay `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct StageTimes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub called: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_started: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_finished: Option<DateTime<Utc>>,
    /// Only in records written when a finished job was also tested in its own checkout; kept so
    /// that they read and show as before. Nothing sets it now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_gate_finished: Option<DateTime<Utc>>,
    /// The first commit of what the agent left in its own checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sealed: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for_review: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_approved: Option<DateTime<Utc>>,
    /// The first entry in the merge queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entered_merge_queue: Option<DateTime<Utc>>,
    /// When admission first let a merge gate command of the job start. `None` without admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_memory_granted: Option<DateTime<Utc>>,
    /// Every merge gate test command, in the order they started; a later gate run adds to it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub test_commands: Vec<TestCommandTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<DateTime<Utc>>,
}

/// When one run of a merge gate test command started and ended, retries included.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct TestCommandTime {
    pub folder: PathBuf,
    pub command: String,
    pub started: DateTime<Utc>,
    /// `None` while it runs, and for good when its process died.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<DateTime<Utc>>,
}

impl StageTimes {
    fn called(at: DateTime<Utc>) -> Self {
        Self {
            called: Some(at),
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.called.is_none()
            && self.agent_started.is_none()
            && self.agent_finished.is_none()
            && self.check_gate_finished.is_none()
            && self.commit_sealed.is_none()
            && self.waiting_for_review.is_none()
            && self.review_approved.is_none()
            && self.entered_merge_queue.is_none()
            && self.gate_memory_granted.is_none()
            && self.test_commands.is_empty()
            && self.ended.is_none()
    }

    fn set_once(slot: &mut Option<DateTime<Utc>>, at: DateTime<Utc>) -> bool {
        if slot.is_some() {
            return false;
        }
        *slot = Some(at);
        true
    }

    fn record_agent_started(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.agent_started, at)
    }

    fn record_agent_finished(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.agent_finished, at)
    }

    fn record_commit_sealed(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.commit_sealed, at)
    }

    fn record_gate_memory_granted(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.gate_memory_granted, at)
    }

    fn record_waiting_for_review(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.waiting_for_review, at)
    }

    fn record_review_approved(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.review_approved, at)
    }

    fn record_entered_merge_queue(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.entered_merge_queue, at)
    }

    fn record_ended(&mut self, at: DateTime<Utc>) -> bool {
        Self::set_once(&mut self.ended, at)
    }
}

/// What a writing job's agent left when it stopped, readable before the merge queue tests it
/// (#350 slice 1b). The reply and diff are kept beside the record, as
/// `ID.provisional.md` and `ID.provisional.diff`. It says nothing about the job's end: the
/// status, the unread rule and the review receipt do not look at it.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Provisional {
    at: DateTime<Utc>,
    base: String,
    commit: String,
}

const PROVISIONAL_NOTE: &str = "PROVISIONAL: the agent stopped, but this is not tested and not on \
    the room branch, and it does not count as reviewed or done. It can still change. A separate \
    notice follows when the job lands or stops.";

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Job {
    id: String,
    chair: Option<usize>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    vacated_chairs: BTreeMap<usize, DateTime<Utc>>,
    /// The chair a job gave up to the queue when it began to wait for its merge, and when (#318).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    yielded_chair: Option<(usize, DateTime<Utc>)>,
    /// Since when the runner waits to run an agent for this job again: its place among the jobs
    /// that get a chair before the queued ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wants_chair_since: Option<DateTime<Utc>>,
    /// Queued to go on with work that already counts (a send-back, a fallback agent, a conflict
    /// resolver): [`MAX_UNFINISHED`] never holds it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    uncapped: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    stopping: bool,
    /// How the job's last conversation ended (#249): its round trips and why, for the vault note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conversation_end: Option<String>,
    // Only set when an in-memory projection changes the job's status.
    #[serde(skip)]
    stale: bool,
    agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    config_dir: Option<PathBuf>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::roles::deserialize_name"
    )]
    role: Option<String>,
    model: Option<String>,
    effort: Option<Effort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    estimate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hard_timeout_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    seen_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    background: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dismissed: Option<DateTime<Utc>>,
    /// When the user cleared the finished job from its chair tile. Unlike `dismissed`, it
    /// leaves the result unread and the job line in place: only the chair shows free.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chair_freed: Option<DateTime<Utc>>,
    task: String,
    /// The optional fields the call gave, kept apart from the text `task` carries them in.
    #[serde(default, skip_serializing_if = "Brief::is_empty")]
    brief: Brief,
    /// Optional byte provenance for the final prompt sent to the adapter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_parts: Option<Vec<PromptPart>>,
    started: DateTime<Utc>,
    finished: Option<DateTime<Utc>>,
    status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    waiting_on: Option<String>,
    pid: u32,
    session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    changes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_warning: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    partial_work: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    limit_hit: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    violation: Option<String>,
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    #[serde(default)]
    birth: Option<u64>,
    /// The boot `birth` counts from, see [`current_boot`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot: Option<u64>,
    #[serde(default)]
    handoff: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan_task: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outside_plan_reason: Option<String>,
    /// The leader's acknowledgement of this job's landing outside the queue (`merge ack`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outside_ack: Option<crate::landed_outside::Acknowledgement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_reason: Option<String>,
    /// The reasons that took the call above a limit, by kind (`role`, `caps`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    above_default_reasons: BTreeMap<String, String>,
    /// The leader run (`ROOMIA_LEADER_RUN`) that started the job, when there was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_session: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    paths: Vec<String>,
    /// The file access the call declared (`--edit/--move/--read`, MCP `access`, #227).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    access: Option<JobAccess>,
    /// Set by the scheduler while the job waits only for the files of another job (#227).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_wait: Option<FileWait>,
    /// The job writes nothing in the room checkout (own checkout, or read-only), so it does not
    /// wait for another such job on its declared files (#350). False, as on records of older
    /// builds, keeps the wait.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    isolated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vault: Option<JobVault>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_role_payload"
    )]
    result: Option<Value>,
    /// Set when the job ran past its limit: see `Jobs::note_overrun`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_role_payload"
    )]
    overrun: Option<Value>,
    /// The leader's delegate-or-do note: its one-line reason and session-length guess, with
    /// its own windows at that moment, to compare later with what happened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decision: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    quota_attempts: Vec<crate::action_cost::QuotaAttempt>,
    /// The call resumes a stored session (`continue`), so it waits for its agent's other jobs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    continues: bool,
    /// Set when a `continue` call started a fresh session because the previous context passed
    /// `max_context`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fresh_session: Option<FreshSession>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reviews: Vec<ReviewRequest>,
    /// Who reviewed the job's work, the leader and the user each with their own mark.
    #[serde(default, skip_serializing_if = "reviewed::Marks::is_empty")]
    marks: reviewed::Marks,
    /// The receipt of the diff last shown for a job that is not waiting for review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shown: Option<reviewed::ShownDiff>,
    /// The merge queue's serialized outcome (see `Jobs::record_merge`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    merge: Option<Value>,
    /// When the job entered `Merging`; `finish` moves `started` by the wait so that it counts
    /// neither as runtime nor in estimates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    merge_started: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    merge_seconds: Option<f64>,
    /// The fix rounds after failed merge queue tests (#350); a leader's send-back starts over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fix_rounds: Option<Rounds>,
    /// Fixed, write-once timestamps for each stage of the job (#350 slice 1a); `started` still
    /// shifts past review and merge waits for runtime and estimate callers.
    #[serde(default, skip_serializing_if = "StageTimes::is_empty")]
    stages: StageTimes,
    /// Set each time the agent stops in the job checkout; cleared when it starts again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provisional: Option<Provisional>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    merge_retried: bool,
    /// The job was in a merge batch that did not land and was left by itself (#350): it only
    /// merges alone from then on, also after a fix round or a retry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    merge_alone: bool,
    /// Why roomia stopped the job at a limit (C13). Facts only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stop: Option<Stop>,
    /// Where the work of a job stopped at a limit was saved (C13).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work: Option<SavedWork>,
    /// The job whose saved work this job's checkout started from (`from_saved`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from_saved: Option<String>,
    /// The `from_saved` jobs before this one, oldest first; its depth is the length.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    chain: Vec<String>,
    /// The pending jobs whose sealed commits this job's checkout started from, oldest first
    /// (#350). It does not land before they did; empty once its patch was replayed without them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    parents: Vec<Parent>,
    /// Why the sealed job waits for one of its `parents`, while it is `Merging`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_wait: Option<String>,
    /// The shell command patterns a senior call expects to run (#247).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    expected_shell: Vec<String>,
    /// The reason of a senior call that declared open investigation instead of a list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shell_free: Option<String>,
    /// Why a senior call without a list ran as junior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    role_downgraded: Option<String>,
    /// A senior call without a list on an agent that cannot run as junior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shell_undeclared: Option<String>,
    /// Shell commands the agent ran outside `expected_shell`, where the adapter sees them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shell_deviations: Option<crate::expected_shell::ShellDeviations>,
    /// The shell commands of the agent's last turn were seen; a fix round starts it over.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    shell_seen: bool,
    /// The sealed commit of the newest fix round.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fix_head: Option<String>,
    /// Why the job waits, or last waited, for leader review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review_reason: Option<String>,
    /// What the automatic reviewer said about the newest sealed commit it read (#226).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_review: Option<AutoReview>,
    /// Multi-turn conversation holding the job's chair between turns (#249).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conversation: Option<Conversation>,
    /// The worker login, worker folder and instructions of the last attempt (#330, #384). Older
    /// jobs have none: they ran in the account's own folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker: Option<WorkerCall>,
    /// The process (PID and start time) of a leader's foreground call that waits for this job
    /// (#359). The leader cannot act while it lives. Not set for background calls and unattended
    /// callers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    leader_call: Option<(u32, Option<u64>)>,
    /// The landed job this one takes back (#170): roomia wrote its commit, no agent ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reverts: Option<String>,
    /// The only changes of `reverts` this job takes back, by their [`Jobs::landed_units`] ids.
    /// Empty when it takes back the whole job.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reverts_only: Vec<usize>,
    /// The newest job made to revert this one, whole or in part. It holds back another revert
    /// while that one is on its way; [`standing_revert`] says whether the whole job is reverted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reverted_by: Option<String>,
}

// C13, stop at a limit and hand back. The core API the CLI half builds on; keep it stable:
// - `Status::StoppedAtLimit` (`stopped_at_limit`): the job record has `stop` (`Stop`) and, when
//   it ran in a job checkout, `work` (`workspace::SavedWork`). Job views and results add
//   `stop`, `work`, the leader's ask in `message`, and `from_saved`, `chain`, `depth`; the
//   result of a stopped job is an error whose text is that ask.
// - `events::Kind::StoppedAtLimit`: `line` is `{id}: stopped at limit (saved: {branch})` or
//   `(nothing saved)`, and `Event::text` holds the ask.
// - `adapter::Config::from_saved`: the call's checkout starts from that job's saved commit;
//   `Jobs::saved_start` refuses, before any spend, with "job {id} has no saved work".
// - `Jobs::resolve_job_id` and `workspace::recovery_for`: the Git steps for `--recover`.

/// Which limit stopped a running job (C13).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopKind {
    /// Roomia's own quota cap (`budgets.toml`, the room's caps) through the share watch.
    CapGuard,
    /// The provider refused for a full usage window after the job had done work.
    ProviderWindow,
    /// The role's hard token cap.
    HardTokenCap,
}

impl StopKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::CapGuard => "cap_guard",
            Self::ProviderWindow => "provider_window",
            Self::HardTokenCap => "hard_token_cap",
        }
    }
}

/// Whether the job stopped before crossing the limit or once it was crossed.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BeforeOrAfter {
    Before,
    After,
}

/// The `stop` record of a job stopped at a limit: facts only, no option list, no ranking.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Stop {
    pub kind: StopKind,
    pub account: String,
    pub limit: String,
    /// The guard's own sentence.
    pub reading: String,
    pub at: DateTime<Utc>,
    pub before_or_after: BeforeOrAfter,
    /// A display list of deliverables left on disk when the hard token cap was reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_deliverables: Option<String>,
}

impl Stop {
    /// The stop a limit error stands for, or `None` for any other error. A provider refusal is
    /// only a stop once the job did work; before that it stays `limit_hit`.
    pub(crate) fn from_error(error: &anyhow::Error, account: &str, did_work: bool) -> Option<Self> {
        let (kind, limit, reading, before_or_after) =
            if let Some(cap) = error.downcast_ref::<crate::roles::HardCapReached>() {
                (
                    StopKind::HardTokenCap,
                    format!(
                        "{} hard token cap ({} role)",
                        tokens_short(cap.cap),
                        cap.role
                    ),
                    cap.to_string(),
                    BeforeOrAfter::After,
                )
            } else if let Some(share) = error.downcast_ref::<crate::share_watch::ShareReached>() {
                let limit = share
                    .0
                    .rsplit_once(": ")
                    .map_or("quota cap", |(_, limit)| limit);
                (
                    StopKind::CapGuard,
                    format!("{account} {limit}"),
                    share.0.clone(),
                    if share.1 {
                        BeforeOrAfter::Before
                    } else {
                        BeforeOrAfter::After
                    },
                )
            } else if did_work && let Some(refusal) = provider_refusal(error) {
                let reading = refusal.to_string();
                (
                    StopKind::ProviderWindow,
                    "provider usage window".to_owned(),
                    events::first_line(&reading, 300),
                    BeforeOrAfter::After,
                )
            } else {
                return None;
            };
        Some(Self {
            kind,
            account: account.to_owned(),
            limit,
            reading,
            at: Utc::now(),
            before_or_after,
            kept_deliverables: None,
        })
    }
}

/// `3.0M`, `360k`, `950`.
pub(crate) fn tokens_short(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

/// The ask to the leader for a job stopped at a limit (C13): the facts of the stop, where the
/// work is, and the question. It names no other agent and recommends nothing.
fn stopped_message(job: &Job) -> Option<String> {
    let stop = job.stop.as_ref()?;
    let stopped = match stop.before_or_after {
        BeforeOrAfter::Before => "stopped before",
        BeforeOrAfter::After => "was stopped at",
    };
    let at = stop.at.with_timezone(&Local).format("%Y-%m-%d %H:%M");
    let mut text = format!(
        "Job {} ({}, {}) {stopped} a limit.\nLimit: {} on {}. Reading: \"{}\". Stopped {at}.\n",
        job.id,
        job.agent,
        events::first_line(&job.task, 60),
        stop.limit,
        stop.account,
        stop.reading.trim(),
    );
    if let Some(files) = &stop.kept_deliverables {
        text.push_str(&format!("Deliverables kept on disk: {files}.\n"));
    }
    let Some(work) = &job.work else {
        if stop.kept_deliverables.is_none() {
            text.push_str(
                "Work saved: nothing; the job ran in the shared checkout, so its files stay there.\n",
            );
        }
        text.push_str("What should happen to the rest of this task? You decide within the limits already configured.");
        return Some(text);
    };
    let patch = work
        .patch
        .as_ref()
        .map(|patch| display_patch(patch))
        .unwrap_or_else(|| "none".into());
    match (&work.branch, &work.commit) {
        (Some(branch), Some(commit)) => text.push_str(&format!(
            "Work saved: branch {branch} at {} (base {}); patch {patch}; worktree {}.\n",
            short_sha(commit),
            short_sha(&work.base),
            work.worktree.display()
        )),
        _ if !work.blocked_by_scan.is_empty() => text.push_str(&format!(
            "Work not committed: the scan found {}; worktree {} (base {}).\n",
            work.blocked_by_scan.join(", "),
            work.worktree.display(),
            short_sha(&work.base)
        )),
        _ => text.push_str(&format!(
            "Work saved: nothing to commit; worktree {} (base {}).\n",
            work.worktree.display(),
            short_sha(&work.base)
        )),
    }
    let diff_stat = if work.diff_stat.is_empty() {
        "+0 -0"
    } else {
        &work.diff_stat
    };
    let nested = if work.nested_git.is_empty() {
        "none".to_owned()
    } else {
        work.nested_git.join(", ")
    };
    text.push_str(&format!(
        "Changed: {} files, {diff_stat}. Build: {}. Not committed: {nested}.\n",
        work.files.len(),
        work.build.name()
    ));
    let minutes = (work.seconds / 60.0).round() as u64;
    let chain = if work.chain.is_empty() {
        String::new()
    } else {
        let mut ids = work.chain.clone();
        ids.push(job.id.clone());
        format!(
            "\nThis is step {} of chain {}.",
            work.depth,
            ids.join(" > ")
        )
    };
    text.push_str(&format!(
        "Last progress: \"{}\". Used {} tokens in {minutes} min.{chain}\n",
        work.last_progress.as_deref().unwrap_or("none"),
        tokens_short(work.tokens),
    ));
    text.push_str(
        "What should happen to the rest of this task? You decide within the limits already configured.",
    );
    Some(text)
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// The patch path as the leader reads it: from the project root when it is inside it.
fn display_patch(path: &Path) -> String {
    let shown = path
        .ancestors()
        .find(|dir| dir.file_name() == Some(OsStr::new(".roomia")))
        .and_then(|room| room.parent())
        .and_then(|project| path.strip_prefix(project).ok())
        .unwrap_or(path);
    shown.display().to_string()
}

#[derive(Clone, Deserialize, Serialize)]
struct JobVault {
    base: Option<String>,
    checkout: bool,
    changes: Vec<ChangedPath>,
    checked: Option<String>,
    logged_at: Option<DateTime<FixedOffset>>,
    #[serde(default)]
    shown: Vec<String>,
    #[serde(default)]
    pointer_lines: usize,
    #[serde(default)]
    pointer_tokens: usize,
    #[serde(default)]
    pointer_stale: usize,
    #[serde(default)]
    had_draft: bool,
    #[serde(default)]
    metrics_logged: bool,
    /// The prompt did not ask for a report (`report: false`, `[vault] report = false`): the
    /// session note is filed with `report: off`, not parsed for one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    report_off: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    facts: Vec<crate::vault::explain_reply::JobFact>,
    /// Merge retries so far; the session note's attempt number is this plus one.
    #[serde(default, skip_serializing_if = "is_zero")]
    retries: u32,
    /// `Vault::after_landing` ran for this job's landed changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    landed: bool,
}

fn deserialize_role_payload<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Value>, D::Error> {
    let mut payload = Option::<Value>::deserialize(deserializer)?;
    if let Some(role) = payload.as_mut().and_then(|value| value.get_mut("role"))
        && let Some(name) = role.as_str()
        && let Ok(canonical) = name.parse::<crate::roles::Role>()
        && canonical.name() != name
    {
        *role = canonical.name().into();
    }
    Ok(payload)
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// A merge retry is a new attempt: its session note gets a second row, the first one stays.
fn next_vault_attempt(job: &mut Job) {
    if let Some(run) = job.vault.as_mut() {
        run.retries += 1;
    }
}

pub(crate) struct PreparedVault {
    pub pointers: crate::vault::retrieve::Pointers,
    pub draft: Option<PathBuf>,
}

impl Job {
    pub(crate) fn outside_plan_reason(&self) -> Option<(&str, &str)> {
        Some((&self.id, self.outside_plan_reason.as_deref()?))
    }

    fn is_garden_job(&self) -> bool {
        use crate::vault::garden::{BATCH_REASON_PREFIX, REVIEW_REASON_PREFIX};
        self.outside_plan_reason.as_deref().is_some_and(|reason| {
            reason.starts_with(BATCH_REASON_PREFIX) || reason.starts_with(REVIEW_REASON_PREFIX)
        })
    }

    /// The merge outcome says the work landed outside the queue (issue 123).
    fn landed_outside(&self) -> Option<crate::landed_outside::OutsideLanding> {
        let mut landing = self
            .merge
            .as_ref()
            .and_then(crate::landed_outside::recorded)?;
        landing.settle_kind();
        Some(landing)
    }

    /// The leader fixed this job by hand and closed it as accepted (`merge ack --job`).
    fn hand_fixed(&self) -> bool {
        self.merge.as_ref().is_some_and(|merge| {
            merge["state"] == MergeState::Accepted.as_str()
                && merge["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.starts_with(crate::landed_outside::HAND_FIX_MARK))
        })
    }

    fn merge_landed(&self) -> bool {
        self.merge.as_ref().is_some_and(|merge| {
            serde_json::from_value::<MergeState>(merge["state"].clone())
                .is_ok_and(MergeState::landed)
        })
    }

    /// The room commit that carried the job's work, as its merge outcome says. `None` when the
    /// outcome moved nothing, such as a job closed as accepted or one that changed nothing.
    fn landing_commit(&self) -> Option<String> {
        landing_commit(self.merge.as_ref()?)
    }

    /// The leader settled this job, so a merge its dead process left in the queue must not land
    /// (#343): closed or acknowledged (done with an accepted or outside landing), or its result
    /// was dismissed. A chair freed by the user (`chair_freed`) settles nothing, and a retry
    /// makes the job pending again.
    fn closed(&self) -> bool {
        (self.status == Status::Done && self.merge_landed())
            || (self.dismissed.is_some() && !self.status.pending())
    }

    fn review_rejected(&self) -> bool {
        self.reviews
            .last()
            .and_then(|review| review.verdict.as_ref())
            .is_some_and(|verdict| verdict.action == ReviewAction::Rejected)
    }

    /// The job can no longer return to its session in its checkout (#232): it landed, it is
    /// done, the leader rejected it, it was cancelled with no session to resume, or its
    /// finished result was dismissed. Anything else (queued, running, merging, blocked, failed
    /// and waiting for a retry) may still go back to the same checkout.
    fn session_ended(&self) -> bool {
        self.merge_landed()
            || (self.status == Status::Done && !self.holds_conversation_chair())
            || self.review_rejected()
            || (self.status == Status::Failed
                && self.error.as_deref() == Some(CANCELLED_ERROR)
                && self.session.is_none())
            || (self.dismissed.is_some() && !self.status.pending())
    }

    /// Whether the record ended (not queued, running, in review or merging) more than `days`
    /// days before `now`. Always false for `days == 0`.
    fn ended_before_retention(&self, days: u32, now: DateTime<Utc>) -> bool {
        days > 0
            && !self.status.pending()
            && !self.holds_conversation_chair()
            && self
                .finished
                .is_some_and(|finished| now - finished > chrono::Duration::days(days.into()))
    }

    fn running(id: String, agent: &str, config: &Config, task: &str, pid: u32) -> Self {
        let now = Utc::now();
        Self {
            id,
            chair: None,
            vacated_chairs: BTreeMap::new(),
            yielded_chair: None,
            wants_chair_since: None,
            uncapped: false,
            stopping: false,
            stale: false,
            agent: config.agent(agent).into(),
            account: Some(config.account_name(agent).to_owned()),
            config_dir: config.account_dir(agent),
            role: config.role.clone().map(crate::roles::canonical_owned),
            model: config.effective_model(agent),
            effort: config.effort,
            estimate: config.estimate,
            timeout_seconds: Some(config.timeout.as_secs_f64()),
            hard_timeout_seconds: Some(config.hard_timeout.as_secs_f64()),
            seen_at: None,
            background: Some(false),
            dismissed: None,
            chair_freed: None,
            task: task.into(),
            brief: Brief::default(),
            prompt_parts: None,
            started: now,
            finished: None,
            status: Status::Running,
            phase: None,
            waiting_on: None,
            pid,
            session: None,
            session_at: None,
            changes: None,
            workspace_warning: None,
            partial_work: false,
            limit_hit: false,
            violation: None,
            error: None,
            warnings: Vec::new(),
            birth: process_birth(pid),
            boot: current_boot(),
            handoff: false,
            plan: None,
            plan_id: None,
            plan_task: None,
            outside_plan_reason: None,
            outside_ack: None,
            model_reason: None,
            above_default_reasons: BTreeMap::new(),
            parent_session: None,
            paths: Vec::new(),
            access: None,
            file_wait: None,
            isolated: false,
            vault: None,
            result: None,
            overrun: None,
            decision: None,
            quota_attempts: Vec::new(),
            continues: config.sessions.continuation != Continue::Latest(false),
            fresh_session: None,
            reviews: Vec::new(),
            marks: Default::default(),
            shown: None,
            merge: None,
            merge_started: None,
            merge_seconds: None,
            fix_rounds: None,
            stages: StageTimes::called(now),
            provisional: None,
            merge_retried: false,
            merge_alone: false,
            stop: None,
            work: None,
            from_saved: None,
            chain: Vec::new(),
            parents: Vec::new(),
            parent_wait: None,
            expected_shell: Vec::new(),
            shell_free: None,
            role_downgraded: None,
            shell_undeclared: None,
            shell_deviations: None,
            shell_seen: false,
            fix_head: None,
            review_reason: None,
            auto_review: None,
            conversation: None,
            conversation_end: None,
            worker: used_worker(config),
            leader_call: None,
            reverts: None,
            reverts_only: Vec::new(),
            reverted_by: None,
        }
    }

    fn queued(id: String, agent: &str, config: &Config, task: &str, pid: u32) -> Self {
        let mut job = Self::running(id, agent, config, task, pid);
        job.status = Status::Queued;
        job
    }

    fn occupies_chair(&self) -> bool {
        self.status.seated()
            || self.holds_merge_chair()
            || self.holds_conversation_chair()
            || self.stopping
    }

    /// The job keeps its chair while its work is not yet accepted or refused: in review, while
    /// a merge conflict is resolved (the merge queue otherwise frees it, #318), and after it
    /// ended blocked or parked while
    /// its session can still be resumed and nobody dismissed it or freed the chair.
    fn holds_merge_chair(&self) -> bool {
        self.holds_unlanded_chair() || self.holds_blocked_chair()
    }

    /// The chair of a job in review or merging that has not given it up.
    fn holds_unlanded_chair(&self) -> bool {
        // Older merging records could still name a chair that had already been released.
        matches!(self.status, Status::Review | Status::Merging)
            && self.chair.is_some()
            && self.phase.is_some()
    }

    /// Blocked covers both a blocked and a parked merge (`MergeState::Parked` is a merge
    /// state; the job's status is `Blocked`).
    fn holds_blocked_chair(&self) -> bool {
        self.status == Status::Blocked
            && self.chair.is_some()
            && self.session.is_some()
            && self.dismissed.is_none()
            && self.chair_freed.is_none()
            && !self.session_ended()
    }

    fn holds_conversation_chair(&self) -> bool {
        self.conversation.is_some()
            && self.chair.is_some()
            && self.dismissed.is_none()
            && self.chair_freed.is_none()
            && !self.stopping
    }

    /// The job keeps its chair until the leader acts on it: it waits for leader review, it is
    /// blocked with a session to resume, or its conversation is open between two turns. Unlike
    /// the chair of a job that runs or resolves a conflict, this one never comes free by itself.
    fn holds_chair_for_leader(&self) -> bool {
        !self.stopping
            && ((self.status == Status::Review && self.holds_unlanded_chair())
                || self.holds_blocked_chair()
                || (!self.status.pending() && self.holds_conversation_chair()))
    }

    /// A leader's foreground call waits for this job, so the leader can do nothing else (#359).
    fn blocks_leader(&self) -> bool {
        // `boot` was saved with `leader_call` or after it.
        !from_earlier_boot(self.boot)
            && self
                .leader_call
                .is_some_and(|(pid, birth)| same_process(pid, birth))
    }

    /// `birth` as this boot reads it.
    fn birth_here(&self) -> Option<u64> {
        birth_here(self.birth, self.boot)
    }

    /// Saves which process `pid` is: its start time and the boot that counts from.
    fn stamp_process(&mut self) {
        self.birth = process_birth(self.pid);
        self.boot = current_boot();
    }

    /// A job that only waits to merge keeps no chair from queued jobs (#318). The number is
    /// remembered, so the job can go back to it.
    fn yield_chair(&mut self) {
        self.wants_chair_since = None;
        if let Some(chair) = self.chair.take() {
            self.vacated_chairs.insert(chair, self.started);
            self.yielded_chair = Some((chair, Utc::now()));
        }
    }

    /// In review or the merge queue with no chair.
    fn merges_without_chair(&self) -> bool {
        matches!(self.status, Status::Review | Status::Merging) && self.chair.is_none()
    }

    /// A live process waits for a chair to run an agent for this job again. A dead one keeps no
    /// place.
    fn awaits_chair(&self) -> bool {
        self.wants_chair_since.is_some()
            && self.merges_without_chair()
            && same_process(self.pid, self.birth_here())
    }

    /// Counts towards [`MAX_UNFINISHED`]: running, in a fix round, or in or on its way to the
    /// merge queue. A job that waits for the leader does not, so an unread review stops no work,
    /// and neither does one that waits for a job it started from.
    fn unfinished(&self) -> bool {
        self.status.seated() || (self.status == Status::Merging && self.parent_wait.is_none())
    }

    /// Whether queued jobs on the declared files of this one wait for it (#227), when either of
    /// the two writes the room checkout (see `isolated`). A merging job's changes are not on the
    /// room branch yet, so its files stay declared although it holds no chair. One that waits
    /// for a parent holds none: the parent may have to run again on the same files, and a
    /// blocked one can stay so for long.
    fn holds_files(&self) -> bool {
        self.occupies_chair() || (self.merges_without_chair() && self.parent_wait.is_none())
    }

    /// The job's work is sealed, not on the room branch and not settled by the leader, so a new
    /// job on the same files may start from it (#350): in leader review or on its way through the
    /// merge queue. A blocked or parked job may never land, so none starts from it. The
    /// checkout has the last word (see [`crate::workspace::pin_parents`]).
    fn seals_pending_work(&self) -> bool {
        matches!(self.status, Status::Review | Status::Merging)
            && self.dismissed.is_none()
            && !self.stopping
            && !self.merge_landed()
            && !self.review_rejected()
    }

    /// The leader sent the job back and its revision is queued or running.
    fn in_revision(&self) -> bool {
        (self.status.seated() || self.status == Status::Queued)
            && self
                .reviews
                .last()
                .and_then(|review| review.verdict.as_ref())
                .is_some_and(|verdict| verdict.action == ReviewAction::SentBack)
    }

    /// Whether a send-back ended without a new review request: it timed out, failed, was
    /// cancelled or interrupted, or stopped at a limit.
    fn send_back_stopped(&self) -> bool {
        matches!(
            self.status,
            Status::Failed
                | Status::Timeout
                | Status::LimitHit
                | Status::Blocked
                | Status::StoppedAtLimit
        ) && self
            .reviews
            .last()
            .and_then(|review| review.verdict.as_ref())
            .is_some_and(|verdict| verdict.action == ReviewAction::SentBack)
    }

    /// The revision's process stopped early. The job blocks instead of failing, so
    /// `roomia merge retry` can bring its checkout back to leader review.
    fn interrupt_revision(&mut self, now: DateTime<Utc>) {
        self.stop_queue_clock(now);
        self.status = Status::Blocked;
        self.error = Some(REVISION_INTERRUPTED_ERROR.into());
        self.mark_finished(now);
        self.stages.record_ended(now);
        self.plan = None;
        self.end_conversation();
    }

    fn end_conversation(&mut self) {
        self.conversation = None;
    }

    /// Ends the conversation and keeps its round trips and the reason for the vault note (#249).
    fn end_conversation_because(&mut self, why: &str) {
        if let Some(conversation) = self.conversation {
            self.conversation_end = Some(format!(
                "{} of {} round trips, ended: {why}",
                conversation.round_trips, conversation.limit
            ));
        }
        self.conversation = None;
    }

    pub(crate) fn has_seat(&self) -> bool {
        self.chair.is_some()
            && (self.status.seated() || self.holds_merge_chair() || self.holds_conversation_chair())
    }

    fn phase(&self) -> Option<&str> {
        active_phase(self.status, self.phase.as_deref())
    }

    fn unread_at(&self, _now: DateTime<Utc>) -> bool {
        is_unread(
            self.background,
            self.status,
            self.finished,
            self.seen_at,
            self.dismissed,
        )
    }

    /// The provisional result while it is the newest thing to read: the agent stopped, and the
    /// job is still on its way to land or stop. Review and a finished job have their own result.
    fn readable_provisional(&self) -> Option<&Provisional> {
        self.provisional
            .as_ref()
            .filter(|_| provisional_readable(self.status, self.stopping))
    }

    /// The event log entry for this job: its review request, its provisional result, or its
    /// end: an unread finish (the same rule as the unread list) or the leader's own cancel,
    /// which confirmed itself. `None` while it runs with nothing to read.
    fn event(&self) -> Option<events::Event> {
        if let Some(provisional) = self.readable_provisional() {
            // A leader waiting on the call gets the landed result from it.
            if self.background == Some(false) {
                return None;
            }
            return Some(events::Event {
                seq: 0,
                at: provisional.at,
                kind: events::Kind::Provisional,
                // Once per run of the agent: a send-back adds a review record, a fix round
                // after failed queue tests does not.
                key: format!("provisional:{}@{}", self.id, self.reviews.len()),
                job: Some(self.id.clone()),
                finished: None,
                agent: Some(self.agent.clone()),
                chair: self.chair,
                status: Some(events::Kind::Provisional.name().into()),
                line: format!(
                    "{} provisional, not tested, not on the room branch: {} (read it with job_result)",
                    self.id,
                    events::first_line(&self.task, 80)
                ),
                text: None,
            });
        }
        if self.status == Status::Review {
            let review = self.reviews.last()?;
            return Some(events::Event {
                seq: 0,
                at: review.requested,
                kind: events::Kind::Review,
                key: format!("review:{}@{}", self.id, review.requested.to_rfc3339()),
                job: Some(self.id.clone()),
                finished: None,
                agent: Some(self.agent.clone()),
                chair: self.chair,
                status: Some(REVIEW_PHASE.into()),
                line: format!(
                    "{} ({}) is {REVIEW_PHASE}. {REVIEW_HINT}",
                    self.id, self.agent
                ),
                text: None,
            });
        }
        let finished = self.finished?;
        let cancelled = self.error.as_deref() == Some(CANCELLED_ERROR);
        let logged = self.unread_at(finished)
            || (cancelled && self.background != Some(false) && !self.status.pending());
        if !logged {
            return None;
        }
        let kind = match self.status {
            _ if self.handoff => events::Kind::Handoff,
            _ if cancelled => events::Kind::Cancelled,
            Status::Done => events::Kind::Finished,
            Status::Blocked => events::Kind::Blocked,
            Status::StoppedAtLimit => events::Kind::StoppedAtLimit,
            _ => events::Kind::Failed,
        };
        let mut line = format!(
            "{} {}: {}",
            self.id,
            self.label(),
            events::first_line(&self.task, 80)
        );
        let mut text = None;
        if kind == events::Kind::StoppedAtLimit {
            // C13: the short line for the channel batch, the full ask in `text`.
            let saved = self
                .work
                .as_ref()
                .and_then(|work| work.branch.as_deref())
                .map(|branch| format!("saved: {branch}"))
                .unwrap_or_else(|| {
                    if self
                        .stop
                        .as_ref()
                        .is_some_and(|stop| stop.kept_deliverables.is_some())
                    {
                        "deliverables kept".to_owned()
                    } else {
                        "nothing saved".to_owned()
                    }
                });
            line = format!("{}: stopped at limit ({saved})", self.id);
            text = stopped_message(self);
        } else if self.status != Status::Done
            && let Some(error) = &self.error
        {
            line.push_str(&format!(" ({})", events::first_line(error, 120)));
        }
        Some(events::Event {
            text,
            seq: 0,
            at: finished,
            kind,
            key: format!("job:{}@{}", self.id, finished.to_rfc3339()),
            job: Some(self.id.clone()),
            finished: Some(finished),
            agent: Some(self.agent.clone()),
            chair: self.chair,
            status: Some(self.status.label(None)),
            line,
        })
    }

    fn registry_event(&self) -> registry::Event<'_> {
        // Keep reporting the runner while a cancelled adapter exits or the merge queue works.
        // Seat caps check `owns_chair`, so a job that gave up its chair is not counted there.
        let status = if self.stopping
            || self.holds_unlanded_chair()
            || (self.status == Status::Merging && self.phase.is_some())
        {
            Status::Running
        } else {
            self.status
        };
        registry::Event::new(
            &self.id,
            &self.agent,
            status,
            self.pid,
            self.birth,
            self.finished,
        )
        .in_boot(self.boot)
    }

    fn label(&self) -> String {
        let label = self.status.label(self.chair);
        match &self.waiting_on {
            Some(holder) => format!("{label} for {holder}"),
            None => label,
        }
    }

    /// Call before a queued job ends without having started: its wait is not runtime (#349).
    fn stop_queue_clock(&mut self, now: DateTime<Utc>) {
        if self.status == Status::Queued {
            self.started = now;
        }
    }

    fn mark_finished(&mut self, now: DateTime<Utc>) {
        if self.waiting_on.take().is_some() {
            self.started = now;
        }
        self.finished = Some(now);
        self.phase = None;
    }
}

pub struct SessionJob {
    pub id: String,
    pub agent: String,
    pub account: Option<String>,
    pub config_dir: Option<PathBuf>,
    pub session: String,
    pub label: String,
}

/// The agent, model and effort of an earlier job ([`Jobs::model_of`]).
#[derive(Clone, Debug, PartialEq)]
pub struct JobModel {
    pub id: String,
    pub agent: String,
    pub model: String,
    pub effort: Option<Effort>,
}

// Older jobs recorded the adapter in "agent" and the account only in their plan or cost row.
/// What the memory admission sees when seating queued jobs: `[room] min_free_mem` and the
/// memory available now (`None` where it cannot be read, which never blocks a seat).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Memory {
    pub(crate) min_free: Option<u64>,
    pub(crate) available: Option<u64>,
}

impl Memory {
    fn short(self) -> bool {
        matches!((self.min_free, self.available), (Some(need), Some(free)) if free < need)
    }
}

/// The user-wide caps from `chairs` in `settings.json` under `$XDG_CONFIG_HOME/roomia`
/// or `~/.config/roomia`.
#[cfg(not(test))]
fn user_caps() -> BTreeMap<String, usize> {
    registry::user_caps(crate::quota::config_root().as_deref())
}

// Unit tests with account caps inject them through schedule_with and attempt_with.
#[cfg(test)]
fn user_caps() -> BTreeMap<String, usize> {
    BTreeMap::new()
}

/// A queued job that did not start keeps its turn on the files it declared (#227).
fn remember_ahead(ahead: &mut Vec<(String, JobAccess, bool)>, job: &Job) {
    if let Some(access) = &job.access {
        ahead.push((job.id.clone(), access.clone(), job.isolated));
    }
}

/// [`crate::adapter::stays_out_of_room_checkout`] for a new job that declared access. When it
/// cannot tell, the job waits as one that writes the room checkout.
fn starts_isolated(room: &Room, agent: &str, config: &Config, access: Option<&JobAccess>) -> bool {
    access.is_some()
        && crate::adapter::stays_out_of_room_checkout(room, agent, config).unwrap_or(false)
}

/// What a job records about the worker part of its call: nothing when there is nothing to say.
fn used_worker(config: &Config) -> Option<WorkerCall> {
    config
        .worker
        .clone()
        .filter(|worker| worker.record().is_some())
}

fn session_owner(mut job: Job, cost_account: Option<&str>) -> Job {
    if job.account.is_none()
        && let Some(account) = job
            .result
            .as_ref()
            .and_then(|result| result["account"].as_str())
            .or(cost_account)
            .or_else(|| {
                job.plan
                    .as_ref()
                    .and_then(|plan| plan["attempts"][0]["account"].as_str())
            })
    {
        job.agent = account.to_owned();
        job.account = Some(account.to_owned());
    }
    job
}

#[derive(Default)]
pub struct JobPolls(HashMap<String, PollSnapshot>);

#[derive(PartialEq, Eq)]
struct PollSnapshot {
    log: Option<(u64, Option<SystemTime>)>,
    agent: String,
    chair: Option<usize>,
    progress_chars: usize,
}

#[derive(Clone, Deserialize)]
pub struct JobSummary {
    pub id: String,
    pub chair: Option<usize>,
    #[serde(default)]
    pub(crate) vacated_chairs: BTreeMap<usize, DateTime<Utc>>,
    pub agent: String,
    #[serde(default, deserialize_with = "crate::roles::deserialize_name")]
    pub role: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    pub status: Status,
    #[serde(default)]
    pub(crate) phase: Option<String>,
    #[serde(default)]
    pub waiting_on: Option<String>,
    pub started: DateTime<Utc>,
    pub finished: Option<DateTime<Utc>>,
    pub seen_at: Option<DateTime<Utc>>,
    pub(crate) background: Option<bool>,
    pub dismissed: Option<DateTime<Utc>>,
    pub estimate: Option<f64>,
    pub timeout_seconds: Option<f64>,
    pub(crate) pid: Option<u32>,
    pub(crate) birth: Option<u64>,
    #[serde(default)]
    pub(crate) boot: Option<u64>,
    #[serde(default)]
    pub(crate) handoff: bool,
    #[serde(default)]
    pub(crate) merge_started: Option<DateTime<Utc>>,
    /// Read loosely (any JSON) so an odd value never hides the job; only the estimator uses
    /// them, to tell clean finished jobs from dirty ones and to group by effort.
    #[serde(default)]
    pub(crate) effort: Option<Value>,
    #[serde(default)]
    pub(crate) error: Option<Value>,
    #[serde(default)]
    pub(crate) merge: Option<Value>,
    #[serde(default)]
    pub(crate) chair_freed: Option<DateTime<Utc>>,
    #[serde(default)]
    pub(crate) stopping: bool,
    #[serde(default)]
    pub conversation: Option<Conversation>,
    /// The agent stopped and its provisional result can be read, by the rule of
    /// `Job::readable_provisional`. Until `statusline_job` applies that rule, only whether the
    /// record has one.
    #[serde(default, deserialize_with = "deserialize_is_object")]
    pub provisional: bool,
    /// The job is done and its work reached the room branch, by the rule of
    /// `Job::landing_commit`. Set by `statusline_job`.
    #[serde(skip)]
    pub landed: bool,
}

/// Whether the value is an object. Any other JSON reads as false, so it never hides the job.
fn deserialize_is_object<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<bool, D::Error> {
    Value::deserialize(deserializer).map(|value| value.is_object())
}

/// The one rule for a landing, shared by [`Job`] and [`JobSummary`]: see
/// [`Job::landing_commit`].
fn landing_commit(merge: &Value) -> Option<String> {
    if let Some(landing) = crate::landed_outside::recorded(merge) {
        return Some(landing.commit);
    }
    let to = merge["to"].as_str()?;
    (merge["from"].as_str() != Some(to)).then(|| to.to_owned())
}

/// The one rule for when a provisional result can be read, shared by [`Job`] and
/// [`JobSummary`]: see [`Job::readable_provisional`].
fn provisional_readable(status: Status, stopping: bool) -> bool {
    matches!(status, Status::Running | Status::Waiting | Status::Merging) && !stopping
}

/// The one rule for an unread result, shared by [`Job`] and [`JobSummary`]: a finished
/// background job nobody has seen or dismissed. There is no age cutoff: a result stays unread
/// until it is seen, so the status line, the room view and the `max_unread` gate agree.
fn is_unread(
    background: Option<bool>,
    status: Status,
    finished: Option<DateTime<Utc>>,
    seen_at: Option<DateTime<Utc>>,
    dismissed: Option<DateTime<Utc>>,
) -> bool {
    background != Some(false)
        && !status.pending()
        && finished.is_some()
        && seen_at.is_none()
        && dismissed.is_none()
}

fn owed_line(jobs: &[JobSummary], now: DateTime<Utc>) -> Option<String> {
    let mut oldest = Vec::with_capacity(OWED_IDS + 1);
    let mut count = 0;
    let mut failed = 0;
    for job in jobs {
        let Some(finished) = job.finished else {
            continue;
        };
        if !job.unread_at(now) {
            continue;
        }
        let failure = matches!(
            job.status,
            Status::Failed | Status::Timeout | Status::LimitHit | Status::Blocked
        );
        count += 1;
        failed += usize::from(failure);
        oldest.push((finished, job.id.as_str()));
        oldest.sort_unstable();
        oldest.truncate(OWED_IDS);
    }
    let (time, _) = oldest.first()?;
    let age = (now - *time).num_minutes().max(0);
    let ids = oldest
        .iter()
        .map(|(_, id)| *id)
        .collect::<Vec<_>>()
        .join(",");
    let more = if count > oldest.len() { ",…" } else { "" };
    let failed = if failed > 0 {
        format!(", {failed} failed")
    } else {
        String::new()
    };
    Some(format!(
        "{count} unread ({ids}{more}), oldest {age}m{failed}"
    ))
}

fn active_phase(status: Status, phase: Option<&str>) -> Option<&str> {
    phase.filter(|_| {
        matches!(
            status,
            Status::Queued | Status::Running | Status::Review | Status::Merging
        )
    })
}

impl JobSummary {
    /// `birth` as this boot reads it.
    fn birth_here(&self) -> Option<u64> {
        birth_here(self.birth, self.boot)
    }

    pub fn phase(&self) -> Option<&str> {
        active_phase(self.status, self.phase.as_deref())
    }

    pub fn unread_finish(&self) -> bool {
        self.unread_at(Utc::now())
    }

    fn unread_at(&self, _now: DateTime<Utc>) -> bool {
        is_unread(
            self.background,
            self.status,
            self.finished,
            self.seen_at,
            self.dismissed,
        )
    }

    pub fn elapsed(&self, now: DateTime<Utc>) -> i64 {
        elapsed(
            self.status,
            self.started,
            self.finished,
            self.merge_started,
            now,
        )
    }

    /// Status line order: running, then queued (oldest first), then the most recently finished.
    pub fn display_key(&self) -> (u8, Option<DateTime<Utc>>, std::cmp::Reverse<DateTime<Utc>>) {
        (
            self.status.display_order(),
            (self.status == Status::Queued).then_some(self.started),
            std::cmp::Reverse(self.finished.unwrap_or(self.started)),
        )
    }

    pub fn marker(&self) -> String {
        match (self.chair, self.status) {
            (_, Status::Queued) => "Q".into(),
            (Some(chair), status) => status.marker(chair),
            (None, status) => status.label(None),
        }
    }

    pub fn holds_conversation_chair(&self) -> bool {
        self.conversation.is_some()
            && self.chair.is_some()
            && self.dismissed.is_none()
            && self.chair_freed.is_none()
            && !self.stopping
    }
}

#[derive(Default)]
struct ChairAssignments<'a>(HashMap<usize, (bool, DateTime<Utc>, &'a str, bool)>);

impl<'a> ChairAssignments<'a> {
    fn record(
        &mut self,
        id: &'a str,
        chair: Option<usize>,
        holds_conversation: bool,
        started: DateTime<Utc>,
        vacated: &BTreeMap<usize, DateTime<Utc>>,
    ) {
        for (&chair, &started) in vacated {
            self.update(chair, (false, started, id, false));
        }
        if let Some(chair) = chair {
            self.update(chair, (holds_conversation, started, id, true));
        }
    }

    fn update(&mut self, chair: usize, assignment: (bool, DateTime<Utc>, &'a str, bool)) {
        let current = self.0.entry(chair).or_insert(assignment);
        *current = (*current).max(assignment);
    }

    fn current(&self, chair: usize) -> Option<&'a str> {
        self.0
            .get(&chair)
            .and_then(|&(_, _, id, current)| current.then_some(id))
    }

    fn shows(&self, id: &str, chair: Option<usize>, status: Status, handoff: bool) -> bool {
        // Keep older merging records visible even if their chair was already reused.
        if matches!(status, Status::Review | Status::Merging) {
            return true;
        }
        match chair {
            Some(chair) => self.current(chair) == Some(id),
            None => status.pending() || handoff,
        }
    }
}

pub fn retain_chair_markers(jobs: &mut Vec<JobSummary>) {
    let mut assignments = ChairAssignments::default();
    for job in jobs.iter() {
        assignments.record(
            &job.id,
            job.chair,
            job.holds_conversation_chair(),
            job.started,
            &job.vacated_chairs,
        );
    }
    let hidden: HashSet<_> = jobs
        .iter()
        .filter(|job| !assignments.shows(&job.id, job.chair, job.status, job.handoff))
        .map(|job| job.id.clone())
        .collect();
    jobs.retain(|job| !hidden.contains(&job.id));
}

/// Read the records without locking jobs or opening their logs.
pub fn statusline_jobs(room: &Path) -> Vec<JobSummary> {
    let mut jobs: Vec<JobSummary> = fs::read_dir(room.join("jobs"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.path().extension().is_some_and(|ext| ext == "json")
                && entry.file_type().is_ok_and(|kind| kind.is_file())
        })
        .filter_map(|entry| statusline_job(room, &entry.path()))
        .collect();
    jobs.sort_unstable_by_key(JobSummary::display_key);
    jobs
}

/// The provider session ids `room`'s jobs ran in, with those its agents continue from
/// (`sessions.json`). Takes no lock; a record that cannot be read is left out.
pub fn session_ids(room: &Path) -> BTreeSet<String> {
    #[derive(Deserialize)]
    struct Saved {
        #[serde(default)]
        session: Option<String>,
    }
    let mut ids: BTreeSet<String> = fs::read(room.join("sessions.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<BTreeMap<String, String>>(&bytes).ok())
        .into_iter()
        .flat_map(BTreeMap::into_values)
        .collect();
    ids.extend(
        fs::read_dir(room.join("jobs"))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .filter_map(|path| {
                let saved: Saved = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
                saved.session
            }),
    );
    ids
}

/// One record as [`statusline_jobs`] lists it.
fn statusline_job(room: &Path, path: &Path) -> Option<JobSummary> {
    let read = || -> Result<JobSummary> {
        let job: JobSummary = serde_json::from_slice(&fs::read(path)?)?;
        ensure!(
            path.file_stem() == Some(OsStr::new(&job.id)),
            "job record does not match filename"
        );
        Ok(job)
    };
    let mut job = match read() {
        Ok(job) => job,
        Err(_) => {
            warn_corrupt(path, None, "invalid or unreadable job record");
            return None;
        }
    };
    job.role = job.role.filter(|role| crate::roles::valid_name(role));
    if !listable(&job.id, &job.agent) {
        return None;
    }
    if job.status == Status::Handoff {
        job.handoff = true;
        if let Some(finished) =
            handoff_finished(&handoff_path(room, &job.id, "result.md"), job.started)
        {
            job.finished = Some(finished);
            job.status = Status::Done;
        } else if Utc::now() - job.started > HANDOFF_TTL {
            job.finished = Some(Utc::now());
            job.status = Status::Failed;
        }
    } else if (job.status.seated() || job.status == Status::Queued)
        && job
            .pid
            .is_some_and(|pid| !runner_alive(&room.join("jobs"), &job.id, pid, job.birth_here()))
    {
        let now = Utc::now();
        if job.waiting_on.take().is_some() || job.status == Status::Queued {
            job.started = now;
        }
        job.finished = Some(now);
        job.status = Status::Failed;
    } else if job.status == Status::Merging
        && job
            .pid
            .is_some_and(|pid| !runner_alive(&room.join("jobs"), &job.id, pid, job.birth_here()))
    {
        // Same rule as `project`: the merging process died.
        let now = Utc::now();
        if let Some(merging) = job.merge_started.take() {
            job.started += (now - merging).max(chrono::Duration::zero());
        }
        job.finished = Some(now);
        job.status = Status::Blocked;
    }
    // After the status is settled: a job whose process died is not provisional any more.
    job.provisional &= provisional_readable(job.status, job.stopping);
    job.landed =
        job.status == Status::Done && job.merge.as_ref().and_then(landing_commit).is_some();
    Some(job)
}

/// Whether a record's id and agent name are valid enough to list it.
fn listable(id: &str, agent: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && valid_agent_name(agent)
}

/// The runner process id of every live job of `room`: a job seated (running or waiting) or in
/// the merge queue, as its record names it. A runner whose process is gone is left out:
/// [`statusline_jobs`] already projects such a record to `Failed` or `Blocked`, so it never
/// reaches here.
pub fn running_runners(room: &Path) -> Vec<u32> {
    statusline_jobs(room)
        .into_iter()
        .filter(|job| job.status.seated() || job.status == Status::Merging)
        .filter_map(|job| job.pid)
        .collect()
}

/// The file a brief asks the agent to write, such as `docs/review.md` in
/// "write to docs/review.md". Only a word that looks like a path counts.
pub fn brief_output_path(task: &str) -> Option<&str> {
    // ASCII lowercase keeps byte offsets valid for slicing `task`.
    let lower = task.to_ascii_lowercase();
    [
        "write to ",
        "save to ",
        "output to ",
        "write it to ",
        "put it in ",
    ]
    .iter()
    .filter_map(|cue| lower.find(cue).map(|at| at + cue.len()))
    .filter_map(|at| {
        task[at..].split_whitespace().next().map(|word| {
            word.trim_start_matches(|c: char| "`'\"(".contains(c))
                .trim_end_matches(|c: char| "`'\".,;:)".contains(c))
        })
    })
    .find(|path| path.contains('/') || path.contains('.'))
}

/// The `jobs` directory of one room. A handle made by [`Jobs::new`] is fenced to that room: a
/// runner that keeps it across a move cannot write into a new room that reuses the old path.
pub struct Jobs(PathBuf, RoomFence);

/// Stable job IDs and shared locks held until the caller finishes delivering a wait.
pub struct JobWait {
    ids: Vec<String>,
    _locks: Vec<File>,
}

/// What the event log holds for the leader past its cursor, see [`Jobs::inbox`].
#[derive(Debug, Default)]
pub struct Inbox {
    /// The last `seq` delivered to the leader.
    pub cursor: u64,
    /// The highest `seq` after the cursor, or the cursor when there is none: delivering this
    /// inbox moves the cursor here.
    pub last_seq: u64,
    /// Events the leader still needs, oldest first.
    pub unread: Vec<events::Event>,
    /// Jobs with an event after the cursor whose result the leader already read.
    pub already_delivered: Vec<String>,
}

/// The last successful channel poll and the jobs that can change without a record write.
#[derive(Default)]
pub struct InboxPoll {
    stamp: Option<InboxStamp>,
    watched: Vec<Job>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct InboxStamp {
    jobs_modified: Option<SystemTime>,
    log_len: Option<u64>,
    cursor_modified: Option<SystemTime>,
}

impl Inbox {
    /// One footer line for a tool reply while events are unread: how many, the first few,
    /// the oldest age and the last `seq`.
    pub fn footer(&self, now: DateTime<Utc>) -> Option<String> {
        let oldest = self
            .unread
            .iter()
            .map(|event| event.finished.unwrap_or(event.at))
            .min()?;
        let count = self.unread.len();
        let mut shown: Vec<String> = self
            .unread
            .iter()
            .take(OWED_IDS)
            .map(|event| match (&event.job, &event.status) {
                (Some(id), Some(status)) => format!("{id} {status}"),
                _ => format!(
                    "{} {}",
                    event.kind.name(),
                    event.agent.as_deref().unwrap_or_default()
                ),
            })
            .collect();
        if count > shown.len() {
            shown.push("…".into());
        }
        let age = (now - oldest).num_minutes().max(0);
        let failed = self
            .unread
            .iter()
            .filter(|event| matches!(event.kind, events::Kind::Failed | events::Kind::Blocked))
            .count();
        let failed = if failed > 0 {
            format!(", {failed} failed")
        } else {
            String::new()
        };
        Some(format!(
            "{count} unread ({}), oldest {age}m{failed}, last seq {}. Call inbox.",
            shown.join(", "),
            self.last_seq
        ))
    }
}

pub(crate) struct JobSnapshot {
    pub visible: Vec<Job>,
    pub unread: Vec<Job>,
    pub chair_results: Vec<Job>,
    pub merges: crate::merge_queue::MergeRecords,
}

/// A metadata-only description of text in the final prompt sent for a job.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub(crate) struct PromptPart {
    pub name: String,
    pub author: String,
    pub start: u64,
    pub end: u64,
}

/// The optional fields of a call, beside or instead of its free-text task. Each holds only what
/// the caller wrote: an absent one means "none supplied", never "none exist".
#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Brief {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// What is already decided, rejected alternatives included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decided: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<String>,
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<String>,
}

impl Brief {
    /// Whether the call supplied a goal that says something.
    pub fn has_goal(&self) -> bool {
        supplied(&self.goal).is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.sections().is_empty()
    }

    /// The task the agent gets: the free text as written, then one section per supplied field.
    /// With no field supplied it is the free text, byte for byte.
    pub fn prompt<'a>(&self, task: &'a str) -> Cow<'a, str> {
        let sections = self.sections();
        if sections.is_empty() {
            Cow::Borrowed(task)
        } else if task.is_empty() {
            Cow::Owned(sections.join("\n"))
        } else {
            Cow::Owned(format!("{task}\n\n{}", sections.join("\n")))
        }
    }

    pub(crate) fn prompt_parts(&self, final_prompt: &str) -> Vec<PromptPart> {
        let sections = self.sections();
        if sections.is_empty() {
            return vec![PromptPart {
                name: "task".into(),
                author: "caller".into(),
                start: 0,
                end: final_prompt.len() as u64,
            }];
        }

        let names = [
            supplied(&self.goal).map(|_| "goal"),
            (!self
                .decided
                .iter()
                .filter(|item| !item.trim().is_empty())
                .collect::<Vec<_>>()
                .is_empty())
            .then_some("decided"),
            supplied(&self.limits).map(|_| "limits"),
            supplied(&self.location).map(|_| "where"),
            supplied(&self.done).map(|_| "done"),
        ];
        let names = names.into_iter().flatten().collect::<Vec<_>>();

        let suffix = sections.join("\n");
        let (free_len, separated) = if final_prompt == suffix {
            (0usize, false)
        } else if let Some(free) = final_prompt.strip_suffix(&format!("\n\n{suffix}")) {
            (free.len(), true)
        } else {
            (0usize, false)
        };

        let mut result = Vec::new();
        if separated {
            if free_len > 0 {
                result.push(PromptPart {
                    name: "task".into(),
                    author: "caller".into(),
                    start: 0,
                    end: free_len as u64,
                });
            }
        } else if final_prompt != suffix {
            result.push(PromptPart {
                name: "task".into(),
                author: "caller".into(),
                start: 0,
                end: 0,
            });
            result.last_mut().unwrap().end = final_prompt.len() as u64;
        }

        let mut current = free_len;
        for (index, (name, text)) in names.into_iter().zip(sections).enumerate() {
            let start = current;
            let separator = if index == 0 && separated {
                2
            } else if index > 0 {
                1
            } else {
                0
            };
            let end = start + separator + text.len();
            result.push(PromptPart {
                name: format!("brief_{name}"),
                author: "caller".into(),
                start: start as u64,
                end: end as u64,
            });
            current = end;
        }
        result
    }

    fn sections(&self) -> Vec<String> {
        let decided: String = self
            .decided
            .iter()
            .filter(|item| !item.trim().is_empty())
            .map(|item| format!("\n- {item}"))
            .collect();
        [
            supplied(&self.goal).map(|text| format!("Goal: {text}")),
            (!decided.is_empty()).then(|| format!("Decided:{decided}")),
            supplied(&self.limits).map(|text| format!("Limits: {text}")),
            supplied(&self.location).map(|text| format!("Where: {text}")),
            supplied(&self.done).map(|text| format!("Done when: {text}")),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// A blank field counts as not supplied.
fn supplied(field: &Option<String>) -> Option<&str> {
    field.as_deref().filter(|text| !text.trim().is_empty())
}

#[derive(Default)]
pub struct Submission {
    /// The call's optional fields; the task already carries their text.
    pub brief: Brief,
    pub plan_task: Option<TaskRef>,
    pub outside_plan_reason: Option<String>,
    pub model_reason: Option<String>,
    /// The reasons that took the call above a limit, by kind.
    pub above_default_reasons: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    pub paths: Vec<String>,
    /// The file access the call declared (#227), already validated against the workspace.
    pub access: Option<JobAccess>,
    pub max_unread: Option<usize>,
    pub decision: Option<Value>,
    /// What a senior call declared about its shell use (#247).
    pub shell: crate::expected_shell::ShellDeclaration,
    /// A read-only call that keeps its chair for follow-up turns (#249): the conversation the
    /// job opens when its first turn finishes `done`.
    pub conversation: Option<Conversation>,
    /// The leader waits for this job in the submitting process and can do nothing else
    /// meanwhile (#359): a wait for a chair that only the leader can free ends with an error.
    pub leader_waits: bool,
}

struct PlanLink {
    _lock: File,
    plan: Plan,
    task_index: usize,
}

impl PlanLink {
    fn save(mut self, room: &Path, job: &Job) -> Result<()> {
        let task = &mut self.plan.tasks[self.task_index];
        task.job = Some(job.id.clone());
        task.dispatched_agent =
            (task.agent.as_deref() != Some(job.agent.as_str())).then(|| job.agent.clone());
        task.error = None;
        self.plan.save(room)?;
        Ok(())
    }
}

impl Jobs {
    /// Unread background results, including jobs whose chair was reused.
    pub fn owed(&self) -> Option<String> {
        let room = self.0.parent()?;
        owed_line(&statusline_jobs(room), Utc::now())
    }

    /// Log the end of every job that should have an event and has none yet: finishes a save
    /// missed (records from before the log, or written by an older binary) and handoffs and
    /// dead runners that only reconciling persists. With `wait` false it gives up at once when
    /// another process holds the jobs lock; the next call catches up.
    pub fn sync_events(&self, wait: bool) -> Result<()> {
        self.sync_event_jobs(wait).map(|_| ())
    }

    // None means the jobs lock was busy and reconciliation should be retried.
    fn sync_event_jobs(&self, wait: bool) -> Result<Option<Vec<Job>>> {
        let Some(room) = self.0.parent() else {
            return Ok(Some(Vec::new()));
        };
        if !self.0.is_dir() {
            return Ok(Some(Vec::new()));
        }
        let lock = roomia_platform::fs::open_dir_lock(&self.0)?;
        if wait {
            lock.lock_file()?;
        } else if lock.try_lock_file().is_err() {
            return Ok(None);
        }
        let _lock = UnlockOnDrop(lock);
        let jobs = self.refreshed()?;
        let mut found: Vec<_> = jobs.iter().filter_map(Job::event).collect();
        // Older finishes first, so `seq` follows finish order.
        found.sort_by(|a, b| a.finished.cmp(&b.finished).then_with(|| a.job.cmp(&b.job)));
        events::append_fenced(room, &self.1, found)?;
        Ok(Some(jobs))
    }

    /// The leader's inbox: the logged events after its cursor, split into those it still needs
    /// and job events whose result it already read (job_result, job_dismiss, or its
    /// own cancel). The unread rule is the one of the unread list.
    pub fn inbox(&self, wait: bool) -> Result<Inbox> {
        let jobs = self.sync_event_jobs(wait)?;
        self.read_inbox(jobs.as_deref())
    }

    /// Refresh an inbox for the channel when records, the log or the leader cursor change.
    pub fn poll_inbox(&self, poll: &mut InboxPoll) -> Result<Option<Inbox>> {
        let room = self.0.parent().context("missing room")?;
        let modified = |path: &Path| fs::metadata(path).and_then(|meta| meta.modified()).ok();
        let stamp = InboxStamp {
            jobs_modified: modified(&self.0),
            log_len: fs::metadata(events::log_path(room))
                .ok()
                .map(|meta| meta.len()),
            cursor_modified: modified(&events::cursor_path(room)),
        };
        let now = Utc::now();
        if poll.stamp == Some(stamp)
            && !poll
                .watched
                .iter_mut()
                .any(|job| project(job, &self.0, now))
        {
            return Ok(None);
        }
        // Sample before reading so a concurrent write is picked up on the next poll.
        poll.stamp = None;
        let Some(jobs) = self.sync_event_jobs(false)? else {
            return Err(io::Error::from(io::ErrorKind::WouldBlock).into());
        };
        let inbox = self.read_inbox(Some(&jobs))?;
        poll.watched = jobs
            .into_iter()
            .filter(|job| {
                job.status.pending()
                    || job.stopping
                    || (job.status == Status::Blocked && job.merge.is_some() && !job.merge_landed())
            })
            .collect();
        poll.stamp = Some(stamp);
        Ok(Some(inbox))
    }

    /// `jobs` are the records the caller just reconciled; `None` when the jobs lock was busy,
    /// which reads them here.
    fn read_inbox(&self, jobs: Option<&[Job]>) -> Result<Inbox> {
        let room = self.0.parent().context("missing room")?;
        let summaries = match jobs {
            Some(_) => Vec::new(),
            None => statusline_jobs(room),
        };
        let loaded: Option<HashMap<&str, &Job>> =
            jobs.map(|jobs| jobs.iter().map(|job| (job.id.as_str(), job)).collect());
        // The finish time of job `id` when its result is unread.
        let unread = |id: &str| -> Option<Option<DateTime<Utc>>> {
            let summary = |job: &JobSummary| job.unread_finish().then_some(job.finished);
            let Some(loaded) = &loaded else {
                return summaries.iter().find(|job| job.id == id).and_then(summary);
            };
            if let Some(job) = loaded.get(id) {
                return (listable(&job.id, &job.agent) && job.unread_at(Utc::now()))
                    .then_some(job.finished);
            }
            // A record only the looser `JobSummary` can parse still counts.
            let path = self.path(id, "json").ok()?;
            fs::symlink_metadata(&path)
                .ok()
                .filter(|meta| meta.is_file())?;
            statusline_job(room, &path).as_ref().and_then(summary)
        };
        let cursor = events::cursor(room);
        let mut inbox = Inbox {
            cursor,
            last_seq: cursor,
            ..Inbox::default()
        };
        for event in events::load(room) {
            if event.seq <= cursor {
                continue;
            }
            inbox.last_seq = inbox.last_seq.max(event.seq);
            // A review request or a provisional result the job has moved past is dropped.
            if matches!(event.kind, events::Kind::Review | events::Kind::Provisional) {
                if event
                    .job
                    .as_deref()
                    .and_then(|id| match &loaded {
                        Some(loaded) => loaded.get(id).and_then(|job| job.event()),
                        None => self.read(id).ok().and_then(|job| job.event()),
                    })
                    .is_some_and(|current| current.key == event.key)
                {
                    inbox.unread.push(event);
                }
                continue;
            }
            match &event.job {
                Some(id) if unread(id) != Some(event.finished) => {
                    if !inbox.already_delivered.contains(id) {
                        inbox.already_delivered.push(id.clone());
                    }
                }
                _ => inbox.unread.push(event),
            }
        }
        Ok(inbox)
    }

    pub fn new(room: &Room) -> Self {
        Self(room.path().join("jobs"), room.fence())
    }

    /// Diff stat and merge check counts for a finished job, used by full-verbosity notices.
    pub fn notice_details(&self, id: &str) -> (Option<String>, Option<String>) {
        let Ok(job) = self.read(id) else {
            return (None, None);
        };
        let diff_stat = job
            .work
            .as_ref()
            .map(|work| work.diff_stat.trim())
            .filter(|stat| !stat.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                job.changes
                    .as_deref()
                    .map(str::trim)
                    .filter(|changes| !changes.is_empty())
                    .map(|changes| events::first_line(changes, 120))
            });
        let check_counts = job
            .merge
            .as_ref()
            .and_then(|value| {
                serde_json::from_value::<crate::merge_queue::MergeOutcome>(value.clone()).ok()
            })
            .and_then(|outcome| outcome.counts);
        (diff_stat, check_counts)
    }

    /// An unfenced handle on a jobs directory the caller has just resolved, for short reads
    /// that hold no path across a move, and for tests that have no room.
    fn at(path: PathBuf) -> Self {
        Self(path, RoomFence::default())
    }

    /// Resolve a wait's selectors once, before a chair can be reassigned.
    pub fn begin_wait<'a>(&self, selectors: impl IntoIterator<Item = &'a str>) -> Result<JobWait> {
        let _lock = self.lock()?;
        let mut ids = selectors
            .into_iter()
            .map(|selector| self.resolve(selector))
            .collect::<Result<Vec<_>>>()?;
        let mut seen = HashSet::new();
        ids.retain(|id| seen.insert(id.clone()));
        let locks = if env::var_os("ROOMIA_ROLE").is_none() {
            ids.iter()
                .filter_map(|id| self.wait_lock(id).ok())
                .collect()
        } else {
            Vec::new()
        };
        Ok(JobWait { ids, _locks: locks })
    }

    fn wait_lock(&self, id: &str) -> Result<File> {
        let file = roomia_platform::fs::create_private(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false),
        )
        .open(self.path(id, "wait")?)?;
        file.lock_file_shared()?;
        Ok(file)
    }

    pub fn actively_waited_on(&self, id: &str) -> bool {
        self.path(id, "wait")
            .ok()
            .filter(|path| path.is_file())
            .and_then(|path| File::open(path).ok())
            .is_some_and(|file| matches!(file.try_lock_file(), Err(TryLockError::WouldBlock)))
    }

    fn lock(&self) -> Result<UnlockOnDrop> {
        let lock = UnlockOnDrop(self.open_directory()?);
        lock.0.lock_file()?;
        // A managed rename needs this lock, so it waits; an external move does not. Check the
        // path again now that the lock is held, since records are written by path.
        self.check_fence()?;
        Ok(lock)
    }

    /// Runs `step` under the jobs lock, so that it cannot interleave with a change to a job
    /// record such as [`Jobs::close_merge`].
    pub(crate) fn locked<T>(&self, step: impl FnOnce() -> Result<T>) -> Result<T> {
        let _lock = self.lock()?;
        step()
    }

    /// Open (creating it if needed) the jobs directory. A fenced handle opens it relative to
    /// the verified room directory, so the lock it takes is always the fenced room's.
    fn open_directory(&self) -> Result<File> {
        #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
        if let (Some(room), Some(name)) = (self.0.parent(), self.0.file_name())
            && let Some(handle) = self.1.open(room)?
        {
            return crate::room::open_child_directory(&handle, name);
        }
        // The job logs hold raw provider output: the folder is private to the user.
        roomia_platform::fs::create_private_dir(&self.0)?;
        Ok(roomia_platform::fs::open_dir_lock(&self.0)?)
    }

    /// Refuse to write when the room path now names another directory or another room UUID
    /// than the one this handle was made for.
    fn check_fence(&self) -> Result<()> {
        match self.0.parent() {
            Some(room) => self.1.check(room),
            None => Ok(()),
        }
    }

    pub(crate) fn path(&self, id: &str, extension: &str) -> Result<PathBuf> {
        ensure!(
            !id.is_empty()
                && id.len() <= 100
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            "invalid job id"
        );
        Ok(self.0.join(format!("{id}.{extension}")))
    }

    fn read(&self, id: &str) -> Result<Job> {
        let path = self.path(id, "json")?;
        ensure!(
            fs::symlink_metadata(&path)?.is_file(),
            "job record must be a regular file"
        );
        let job: Job =
            serde_json::from_slice(&fs::read(&path).with_context(|| format!("reading job {id}"))?)?;
        ensure!(job.id == id, "job record does not match {id}");
        Ok(job)
    }

    pub(crate) fn prompt_parts(&self, id: &str, final_prompt: &str) -> Result<Vec<PromptPart>> {
        let job = self.read(id)?;
        Ok(job.brief.prompt_parts(final_prompt))
    }

    pub(crate) fn record_prompt_parts(&self, id: &str, parts: Vec<PromptPart>) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        job.prompt_parts = Some(parts);
        self.save(&job)
    }

    fn save(&self, job: &Job) -> Result<()> {
        self.check_fence()?;
        atomic_write_private(
            &self.path(&job.id, "json")?,
            &serde_json::to_vec_pretty(job)?,
        )?;
        if let Some(room) = self.0.parent() {
            // Best effort: the status lines of other rooms read this registry.
            let _ = registry::record(room, &[job.registry_event()], Utc::now());
            // Best effort too: `sync_events` logs a finish this misses.
            if let Some(event) = job.event() {
                let _ = events::append_fenced(room, &self.1, [event]);
            }
        }
        Ok(())
    }

    // The caller holds the jobs lock and passes the ID it just reserved.
    fn discard_start(&self, id: &str, mut error: anyhow::Error) -> anyhow::Error {
        for extension in ["json", "run"] {
            if let Err(cleanup) = fs::remove_file(self.0.join(format!("{id}.{extension}")))
                && cleanup.kind() != io::ErrorKind::NotFound
            {
                error = error.context(format!("could not remove {id}.{extension}: {cleanup:#}"));
            }
        }
        // A handed-off runner's scoped liveness file is named `<id>.handoff-<pid>`.
        if let Ok(entries) = fs::read_dir(&self.0) {
            let prefix = format!("{id}.handoff-");
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(&prefix))
                    && let Err(cleanup) = fs::remove_file(entry.path())
                    && cleanup.kind() != io::ErrorKind::NotFound
                {
                    error = error.context(format!(
                        "could not remove {}: {cleanup:#}",
                        entry.path().display()
                    ));
                }
            }
        }
        if let Some(room) = self.0.parent() {
            let event = registry::Event {
                id,
                process: None,
                seated: None,
                finished: None,
            };
            let _ = registry::record(room, &[event], Utc::now());
        }
        error
    }

    pub(crate) fn register_pending(room: &Path, snapshot: &[JobSummary], now: DateTime<Utc>) {
        let mut pending = snapshot
            .iter()
            .filter(|job| {
                job.status.seated()
                    || job.status == Status::Queued
                    || (job.status == Status::Merging && job.phase.is_some())
                    || (job.status == Status::Review && job.chair.is_some() && job.phase.is_some())
            })
            .peekable();
        if pending.peek().is_none() {
            return;
        }
        let jobs = Self::at(room.join("jobs"));
        let Ok(lock) = roomia_platform::fs::open_dir_lock(&jobs.0) else {
            return;
        };
        if lock.try_lock_file().is_err() {
            return;
        }
        let _lock = UnlockOnDrop(lock);
        // A snapshot can outlive a job or an attempt. Re-read while saves are excluded.
        let current = pending
            .filter_map(|job| jobs.read(&job.id).ok())
            .collect::<Vec<_>>();
        let events = current
            .iter()
            .map(Job::registry_event)
            .filter(|event| event.process.is_some())
            .collect::<Vec<_>>();
        if !events.is_empty() {
            let _ = registry::record(room, &events, now);
        }
    }

    pub(crate) fn owns_chair(room: &Path, id: &str, agent: &str) -> bool {
        Self::at(room.join("jobs"))
            .read(id)
            .is_ok_and(|job| job.agent == agent && job.occupies_chair())
    }

    fn ids(&self) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        let entries = match fs::read_dir(&self.0) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ids),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
                && let Some(id) = path.file_stem().and_then(|stem| stem.to_str())
            {
                ids.push(id.to_owned());
            }
        }
        Ok(ids)
    }

    fn scanned(&self, id: &str) -> Option<Job> {
        match self.read(id) {
            Ok(job) => Some(job),
            Err(_) => {
                warn_corrupt(
                    &self.0.join(format!("{id}.json")),
                    None,
                    "invalid or unreadable job record",
                );
                None
            }
        }
    }

    fn resolve_id(&self, prefix: &str) -> Result<String> {
        if self.path(prefix, "json")?.try_exists()? && self.scanned(prefix).is_some() {
            return Ok(prefix.into());
        }
        let mut matches = self
            .ids()?
            .into_iter()
            .filter(|id| id != prefix && id.starts_with(prefix) && self.scanned(id).is_some());
        let id = matches
            .next()
            .with_context(|| format!("no job matches {prefix}"))?;
        ensure!(matches.next().is_none(), "ambiguous job prefix {prefix}");
        Ok(id)
    }

    fn records(&self) -> Result<Vec<Job>> {
        self.ids()
            .map(|ids| ids.iter().filter_map(|id| self.scanned(id)).collect())
    }

    /// [`Jobs::records`], reusing the parsed record of every file that did not change.
    fn records_cached(&self) -> Result<Vec<Job>> {
        let ids = self.ids()?;
        let mut parsed = PARSED.lock().unwrap_or_else(PoisonError::into_inner);
        let cache = parsed.entry(self.0.clone()).or_default();
        let listed: HashSet<&String> = ids.iter().collect();
        cache.retain(|id, _| listed.contains(id));
        let mut jobs = Vec::with_capacity(ids.len());
        for id in &ids {
            // Taken before the read, so a later write is read next time.
            let stamp = file_stamp(&self.0.join(format!("{id}.json")));
            match cache.get(id) {
                Some((seen, job)) if Some(*seen) == stamp => jobs.push(job.clone()),
                _ => match (self.scanned(id), stamp) {
                    (Some(job), Some(stamp)) => {
                        cache.insert(id.clone(), (stamp, job.clone()));
                        jobs.push(job);
                    }
                    (job, _) => {
                        cache.remove(id);
                        jobs.extend(job);
                    }
                },
            }
        }
        Ok(jobs)
    }

    /// Reads job records without taking the jobs lock, since a vault save may already hold it.
    pub(crate) fn vault_running(room: &Path, excluding: Option<&str>) -> Result<Vec<String>> {
        let jobs = Self::at(room.join("jobs"));
        let mut running: Vec<_> = jobs
            .records()?
            .into_iter()
            .filter(|job| {
                Some(job.id.as_str()) != excluding
                    && (job.status == Status::Running || job.stopping)
                    && runner_alive(&jobs.0, &job.id, job.pid, job.birth_here())
            })
            .map(|job| job.id)
            .collect();
        running.sort();
        Ok(running)
    }

    /// When each job of the room at `room` ran and the agent and accounts it named, to tell job
    /// spend from spend without a job (`crate::spend`). The span covers the job and its quota
    /// attempts (`finish` moves `started` by the merge wait); a job with no finish ends at its
    /// hard timeout, as in `quota_history`.
    pub fn spans_at(room: &Path) -> Result<Vec<crate::spend::JobSpan>> {
        Ok(Self::at(room.join("jobs"))
            .records_cached()?
            .into_iter()
            .map(|job| {
                let mut names = vec![job.agent.clone()];
                names.extend(job.account.clone());
                names.extend(
                    job.quota_attempts
                        .iter()
                        .map(|attempt| attempt.account().to_owned()),
                );
                let started = job
                    .quota_attempts
                    .iter()
                    .map(|attempt| attempt.started)
                    .chain([job.started])
                    .min()
                    .unwrap_or(job.started);
                let finished = if job.status.seated() || job.status == Status::Queued {
                    None
                } else {
                    job.quota_attempts
                        .iter()
                        .filter_map(|attempt| attempt.finished)
                        .chain(job.finished)
                        .max()
                        .or_else(|| {
                            started.checked_add_signed(chrono::TimeDelta::seconds(
                                job.hard_timeout_seconds
                                    .unwrap_or(
                                        crate::call_policy::DEFAULT_HARD_TIMEOUT.as_secs_f64(),
                                    )
                                    .ceil()
                                    .clamp(0.0, i32::MAX as f64)
                                    as i64,
                            ))
                        })
                };
                crate::spend::JobSpan {
                    names,
                    started,
                    finished,
                }
            })
            .collect())
    }

    /// Every job of the room at `room`, as a leader session note lists them (no jobs lock: the
    /// vault lock may be held).
    pub(crate) fn leader_jobs(room: &Path) -> Result<Vec<crate::vault::LeaderJob>> {
        Ok(Self::at(room.join("jobs"))
            .records()?
            .into_iter()
            .map(|job| crate::vault::LeaderJob {
                status: serde_json::to_value(job.status)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                account: job.account.unwrap_or_else(|| job.agent.clone()),
                id: job.id,
                started: job.started,
                parent_session: job.parent_session,
            })
            .collect())
    }

    /// The account authorized to write this running job's vault draft.
    pub fn vault_draft_writer(&self, id: &str) -> Result<String> {
        let job = self.read(id)?;
        ensure!(
            job.status == Status::Running
                && job.vault.as_ref().is_some_and(|run| run.had_draft)
                && runner_alive(&self.0, &job.id, job.pid, job.birth_here()),
            "this call has no writable draft"
        );
        Ok(job.account.unwrap_or(job.agent))
    }

    pub fn lesson_job(&self, agent: &str, id: Option<&str>) -> Result<Option<JobContext>> {
        let job = if let Some(id) = id {
            let job = self.read(&self.resolve_id(id)?)?;
            ensure!(
                job.agent == agent,
                "job {} belongs to {}, expected {agent}",
                job.id,
                job.agent
            );
            Some(job)
        } else {
            self.records()?
                .into_iter()
                .filter(|job| job.agent == agent && !job.status.pending() && job.finished.is_some())
                .max_by(|a, b| (a.finished, &a.id).cmp(&(b.finished, &b.id)))
        };
        Ok(job.map(|job| self.lesson_context(&job, job.finished)))
    }

    fn comparison(&self, job: &Job, include: impl Fn(&str) -> bool) -> Option<Comparison> {
        let room = Room::open(self.0.parent()?).ok()?;
        cost_summary::compare_with_history(&room.cost_history().ok()?, &job.id, include)
            .filter(|comparison| comparison.agent == job.agent)
    }

    fn lesson_context(&self, job: &Job, finished: Option<DateTime<Utc>>) -> JobContext {
        let garden = job.is_garden_job();
        let comparison = self.comparison(job, |id| {
            !garden && !self.read(id).is_ok_and(|job| job.is_garden_job())
        });
        let usage = comparison
            .as_ref()
            .map(Comparison::usage)
            .or_else(|| serde_json::from_value::<Usage>(job.result.as_ref()?.clone()).ok());
        JobContext {
            job: job.id.clone(),
            model: job.model.clone(),
            effort: job.effort,
            role: job.role.clone(),
            seconds: finished
                .map(|time| (time - job.started).num_milliseconds().max(0) as f64 / 1000.0),
            usage,
            median: comparison.as_ref().and_then(Comparison::median_ratios),
        }
    }

    /// Record stops on attempts that will be replaced by a fallback in the same job.
    pub fn note_attempt_stop(&self, id: &str, error: &anyhow::Error) {
        if let Some(stop) = stop_lesson(error)
            && let Ok(job) = self.read(id)
            && !job.is_garden_job()
        {
            let now = Utc::now();
            let context = self.lesson_context(&job, Some(now));
            self.append_facts(&job, now, context, vec![stop]);
        }
    }

    fn note_completion_facts(&self, job: &Job, stop: Option<&'static str>) {
        if job.is_garden_job() {
            return;
        }
        let Some(finished) = job.finished else { return };
        let context = self.lesson_context(job, Some(finished));
        let mut facts: Vec<_> = stop.into_iter().collect();
        if let Some(median) = &context.median {
            facts.extend(median.outliers());
        }
        if let Some(merge) = &job.merge
            && let Ok(outcome) = serde_json::from_value::<MergeOutcome>(merge.clone())
        {
            let passed = !outcome.tests.is_empty()
                && outcome
                    .tests
                    .iter()
                    .all(|test| matches!(test.state.as_str(), "passed" | "passed_on_retry"));
            if outcome.passed_on_retry || (job.merge_retried && passed) {
                facts.push("Merge queue tests passed on retry.");
            }
            if outcome.state == MergeState::Conflict || !outcome.conflicts.is_empty() {
                facts.push("Merge queue found a conflict.");
            }
            if outcome.tests.iter().any(|test| test.state == "timed_out") {
                facts.push("Merge queue test stopped at the timeout.");
            }
            if passed
                && let Ok(path) = self.path(&job.id, "md")
                && let Ok(reply) = fs::read_to_string(path)
                && cargo_test_counts(&reply).failed > 0
            {
                facts.push("Agent reported failing tests, but the merge queue tests passed.");
            }
        }
        self.append_facts(job, finished, context, facts);
    }

    pub(crate) fn prepare_vault(
        &self,
        id: &str,
        vault: &Vault,
        task: &str,
        checkout_base: Option<&str>,
        draft: bool,
        report: bool,
    ) -> Result<Option<PreparedVault>> {
        if !vault.exists() {
            return Ok(None);
        }
        let base = checkout_base
            .map(str::to_owned)
            .or_else(|| vault.project_head());
        let (candidates, pointers) = {
            let _lock = self.lock()?;
            vault.audit_before_job(id)?;
            let job = self.read(id)?;
            let mut candidates = job.paths.clone();
            if let Some(plan_id) = job.plan_id.as_deref() {
                if candidates.is_empty()
                    && let Some(room) = self.0.parent()
                    && let Ok(plan) = crate::plan::Plan::load(room, plan_id)
                    && let Some(found) = plan
                        .tasks
                        .iter()
                        .find(|t| t.job.as_deref() == Some(id) || t.prompt == task)
                {
                    candidates.extend(found.paths.iter().cloned());
                }
                if let Some(prev) = self.previous_plan_job(plan_id, id)
                    && let Some(prev_vault) = &prev.vault
                {
                    for change in &prev_vault.changes {
                        candidates.push(change.path().to_owned());
                    }
                }
            }
            candidates.extend(crate::vault::retrieve::extract_paths(
                task,
                vault.workspace(),
            ));
            let pointers = vault.pointers(task, &candidates)?;
            (candidates, pointers)
        };
        let _ = candidates;
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        job.vault = Some(JobVault {
            base,
            checkout: checkout_base.is_some(),
            changes: Vec::new(),
            checked: None,
            logged_at: None,
            shown: pointers.shown.clone(),
            pointer_lines: pointers.lines,
            pointer_tokens: pointers.tokens,
            pointer_stale: pointers.stale,
            had_draft: draft,
            report_off: !report,
            metrics_logged: false,
            retries: 0,
            facts: Vec::new(),
            landed: false,
        });
        self.save(&job)?;
        let draft = draft.then(|| vault.prepare_draft(id)).transpose()?;
        Ok(Some(PreparedVault { pointers, draft }))
    }

    fn previous_plan_job(&self, plan_id: &str, current_id: &str) -> Option<Job> {
        let entries = fs::read_dir(&self.0).ok()?;
        let mut best: Option<Job> = None;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(OsStr::to_str) != Some("json") {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(job) = serde_json::from_slice::<Job>(&bytes) else {
                continue;
            };
            if job.plan_id.as_deref() == Some(plan_id)
                && job.id != current_id
                && job.finished.is_some()
                && best
                    .as_ref()
                    .is_none_or(|prev| job.finished > prev.finished)
            {
                best = Some(job);
            }
        }
        best
    }

    pub(crate) fn keep_job_facts(&self, id: &str, reply: &str, head: Option<&str>) -> Result<()> {
        let (facts, warnings) = crate::vault::explain_reply::job_facts(reply, head);
        if facts.is_empty() && warnings.is_empty() {
            return Ok(());
        }
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if let Some(run) = &mut job.vault {
            run.facts = facts;
            job.warnings.extend(warnings);
            self.save(&job)?;
        }
        Ok(())
    }

    pub(crate) fn record_vault_changes(
        &self,
        id: &str,
        vault: &Vault,
        workspace: &Path,
        report: &crate::workspace::Report,
    ) -> Result<()> {
        if !vault.exists() {
            return Ok(());
        }
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if let Some(run) = &mut job.vault {
            let mut paths = report.blame.clone().unwrap_or_default();
            paths.extend(report.commit_blame.iter().cloned());
            run.changes = changed_paths(workspace, run.base.as_deref(), None, &paths);
            run.checked = (!run.checkout).then(|| vault.project_head()).flatten();
            self.save(&job)?;
        }
        Ok(())
    }

    fn note_vault_completion(&self, job: &mut Job) {
        if let Err(error) = self.record_vault_completion(job) {
            eprintln!(
                "Warning: could not update the vault for job {}: {error:#}",
                job.id
            );
        }
    }

    fn record_vault_completion(&self, job: &mut Job) -> Result<()> {
        let (Some(run), Some(finished)) = (&mut job.vault, job.finished) else {
            return Ok(());
        };
        let room = Room::open(self.0.parent().context("missing room")?)?;
        let workspace = room.workspace();
        let vault = Vault::at(room.path(), &workspace).fenced(self.1.clone());
        if !vault.exists() {
            return Ok(());
        }
        let first_record = run.logged_at.is_none();
        if first_record {
            vault.audit_after_job(&job.id)?;
        }
        let at = *run
            .logged_at
            .get_or_insert_with(|| finished.with_timezone(&Local).fixed_offset());
        if first_record {
            self.save(job)?;
        }
        // Same rule as everywhere else: `MergeState::landed`, not a list of state names.
        let landed = if job.merge_landed() {
            job.merge.as_ref()
        } else {
            None
        };
        let merge_commit = landed.and_then(|merge| merge["to"].as_str());
        // A checkout job that ended without landing keeps its filled draft, filed marked
        // `not-landed`. A blocked merge still waits for a retry or a dismissal; a landed one
        // files as usual.
        let not_landed = job.vault.as_ref().is_some_and(|run| run.checkout)
            && landed.is_none()
            && !job.status.pending()
            && (job.dismissed.is_some() || job.status != Status::Blocked || job.review_rejected());
        let changes = landed
            .and_then(|merge| {
                if merge["batch"].is_null() {
                    return Some((merge["from"].as_str()?, merge["to"].as_str()?));
                }
                // One commit landed several jobs (#350): only its own commits say what this one
                // changed.
                Some((merge["source"]["base"].as_str()?, merge["head"].as_str()?))
            })
            .filter(|(base, end)| base != end)
            .map(|(base, end)| {
                changed_paths(&workspace, Some(base), Some(end), &Default::default())
            })
            .filter(|paths| !paths.is_empty());
        if let Some(changes) = &changes
            && let Some(run_mut) = job.vault.as_mut()
        {
            run_mut.changes.clone_from(changes);
            self.save(job)?;
        }
        let run = job.vault.as_ref().context("missing vault record")?;
        let checked = if run.checkout {
            merge_commit.or(run.base.as_deref())
        } else {
            run.checked.as_deref().or(run.base.as_deref())
        };
        let reply = fs::read_to_string(self.path(&job.id, "md")?).unwrap_or_default();
        let status = serde_json::to_value(job.status)?;
        let active_changes = changes.as_deref().unwrap_or(&run.changes);
        let log_metrics = job.status != Status::Merging && !run.metrics_logged;
        let draft_filled = if log_metrics && run.had_draft {
            vault.draft_is_filled(&job.id).ok().flatten()
        } else {
            None
        };
        let misses = if log_metrics {
            let changed_list: Vec<String> =
                active_changes.iter().map(|c| c.path().to_owned()).collect();
            vault
                .misses(&changed_list, &run.shown, &job.id)
                .unwrap_or(0)
        } else {
            0
        };
        let merge = job.merge.as_ref().and_then(|merge| {
            let state = merge["state"].as_str()?;
            Some(match merge["reason"].as_str() {
                Some(reason) => format!("{state}: {reason}"),
                None => state.to_owned(),
            })
        });
        let tokens = room.costs().ok().and_then(|costs| {
            let mine: Vec<_> = costs
                .iter()
                .filter(|entry| entry.job.as_deref() == Some(job.id.as_str()))
                .collect();
            (!mine.is_empty()).then(|| {
                mine.iter().fold((0, 0), |(input, output), entry| {
                    (input + entry.input_tokens, output + entry.output_tokens)
                })
            })
        });
        let local = |time: DateTime<Utc>| time.with_timezone(&Local).fixed_offset();
        let filed = vault.record_job_filed(&JobNote {
            id: &job.id,
            agent: &job.agent,
            account: job.account.as_deref().unwrap_or(&job.agent),
            model: job.model.as_deref(),
            effort: job.effort.map(Effort::name),
            role: job.role.as_deref(),
            status: if landed.is_some() {
                "merged"
            } else {
                status.as_str().unwrap_or_default()
            },
            seconds: (finished - job.started).num_seconds().max(0),
            plan: job.plan_id.as_deref(),
            merge_commit,
            at,
            reply: &reply,
            changes: active_changes,
            checked,
            ingest: !run.checkout || landed.is_some() || job.dismissed.is_some() || not_landed,
            task: &job.task,
            error: job.error.as_deref(),
            violation: job.violation.as_deref(),
            workspace_warning: job.workspace_warning.as_deref(),
            merge: merge.as_deref(),
            chair: job.chair.or_else(|| {
                job.vacated_chairs
                    .iter()
                    .max_by_key(|(_, left)| **left)
                    .map(|(chair, _)| *chair)
            }),
            parent_session: job.parent_session.as_deref(),
            plan_task: job.plan_task,
            tokens,
            attempt: run.retries + 1,
            started: local(job.started),
            finished: local(finished),
            report: !run.report_off,
            not_landed,
            conversation: job.conversation_end.as_deref(),
        })?;
        if not_landed && let Some(note) = filed {
            let warning = format!("Vault: the draft was filed as not landed: {note}");
            if !job.warnings.contains(&warning) {
                job.warnings.push(warning);
                self.save(job)?;
            }
        }
        // Notes a checkout job left in its outbox are filed once its work has landed.
        if run.checkout && landed.is_some() {
            match vault.ingest_outbox(&job.id, job.account.as_deref().unwrap_or(&job.agent)) {
                Ok(Some(done)) => {
                    for warning in &done.warnings {
                        eprintln!("Warning: vault outbox of job {}: {warning}", job.id);
                    }
                }
                Ok(None) => {}
                Err(error) => eprintln!(
                    "Warning: could not file the outbox of job {}: {error:#}",
                    job.id
                ),
            }
        }
        if log_metrics {
            let lines = run.pointer_lines;
            let stale = run.pointer_stale;
            let stale_share = if lines == 0 {
                0.0
            } else {
                stale as f64 / lines as f64
            };
            let metric = crate::vault::metrics::JobMetric {
                job: job.id.clone(),
                at,
                lines,
                tokens: run.pointer_tokens,
                stale,
                stale_share,
                shown: run.shown.clone(),
                misses,
                draft_filled,
                struggle: Self::job_struggled(job, finished),
            };
            crate::vault::metrics::append_metric(room.path(), &metric)?;
            if let Some(run_mut) = job.vault.as_mut() {
                run_mut.metrics_logged = true;
                self.save(job)?;
            }
        }
        // A checkout job lands when its merge does; a job working in the workspace itself has
        // landed once it stopped.
        let run = job.vault.as_ref().context("missing vault record")?;
        let lands = landed.is_some() || (!run.checkout && !job.status.pending());
        if lands && !run.landed {
            let paths: Vec<String> = run
                .changes
                .iter()
                .map(|change| change.path().to_owned())
                .collect();
            if landed.is_some() || job.status == Status::Done {
                for fact in &run.facts {
                    let actor = crate::vault::NoteActor::Agent {
                        writer: &job.agent,
                        job: &job.id,
                    };
                    let result = if paths.contains(&fact.file) {
                        vault.file_job_fact(actor, fact)
                    } else {
                        Err(anyhow::anyhow!("file not tracked among this job's changes"))
                    };
                    if let Err(reason) = result {
                        job.warnings
                            .push(format!("Job fact {} refused: {reason}", fact.number));
                    }
                }
            }
            if !paths.is_empty() {
                match vault.after_landing(&Landing {
                    job: &job.id,
                    paths: &paths,
                    at,
                }) {
                    Ok(done) => {
                        for warning in &done.warnings {
                            eprintln!("Warning: vault after job {}: {warning}", job.id);
                        }
                        if !done.stale_claims.is_empty() {
                            eprintln!(
                                "Note: after job {}, claims that need a look: {}; see \
                                 `roomia vault claim check`.",
                                job.id,
                                done.stale_claims.join(", ")
                            );
                        }
                        if done.commands_stale {
                            eprintln!(
                                "Note: job {} changed the CLI commands or MCP tools; run \
                                 `roomia vault inventory` to refresh their notes.",
                                job.id
                            );
                        }
                    }
                    Err(error) => eprintln!(
                        "Warning: could not refresh the vault after job {}: {error:#}",
                        job.id
                    ),
                }
                // The landing queued vault work; the auto garden picks its own batches (issue
                // 184). Nothing is spawned while gardening is off.
                if vault.garden_daily_tokens() > 0 {
                    kick_auto_garden(room.path());
                }
                // A job declared read-only landed nothing of its own. The wiki writers are
                // such jobs: edits made while one ran must not start the next refresh.
                let read_only = job.access.as_ref().is_some_and(|access| {
                    access.edit.is_empty() && access.moved.is_empty() && access.shared.is_empty()
                });
                if landed.is_some() || !read_only {
                    match vault.queue_wiki_auto(&paths) {
                        Ok(queued) if !queued.is_empty() => kick_auto_wiki(room.path()),
                        Ok(_) => {}
                        Err(error) => eprintln!(
                            "Warning: could not queue the wiki refresh after job {}: {error:#}",
                            job.id
                        ),
                    }
                }
            }
            if let Some(run_mut) = job.vault.as_mut() {
                run_mut.landed = true;
                self.save(job)?;
            }
        }
        Ok(())
    }

    fn job_struggled(job: &Job, finished: DateTime<Utc>) -> bool {
        if job.merge_retried {
            return true;
        }
        if let Some(merge) = &job.merge
            && let Ok(outcome) = serde_json::from_value::<MergeOutcome>(merge.clone())
            && (matches!(
                outcome.state,
                crate::merge_queue::MergeState::Conflict
                    | crate::merge_queue::MergeState::TestsFailed
            ) || outcome.passed_on_retry
                || outcome.tests.iter().any(|test| test.retried))
        {
            return true;
        }
        if job
            .overrun
            .as_ref()
            .and_then(|overrun| overrun["ratio"].as_f64())
            .is_some_and(|ratio| ratio > 2.0)
        {
            return true;
        }
        if let Some(estimate_minutes) = job.estimate.filter(|&minutes| minutes > 0.0) {
            let actual_s = (finished - job.started).num_milliseconds().max(0) as f64 / 1000.0;
            if actual_s > 2.0 * estimate_minutes * 60.0 {
                return true;
            }
        }
        false
    }

    fn append_facts(&self, job: &Job, time: DateTime<Utc>, context: JobContext, facts: Vec<&str>) {
        let Some(room) = self.0.parent() else { return };
        let date = time.with_timezone(&chrono::Local).date_naive();
        let entries = facts
            .into_iter()
            .map(|text| Entry {
                date,
                job: Some(context.clone()),
                text: text.into(),
                automatic: true,
            })
            .collect();
        if let Err(error) = lessons::append_entries(room, &job.agent, entries) {
            eprintln!(
                "warning: could not save lessons for job {}: {error:#}",
                job.id
            );
        }
    }

    fn assignments(jobs: &[Job]) -> ChairAssignments<'_> {
        let mut assignments = ChairAssignments::default();
        for job in jobs {
            assignments.record(
                &job.id,
                job.chair,
                job.holds_conversation_chair(),
                job.started,
                &job.vacated_chairs,
            );
        }
        assignments
    }

    // Chair selections are resolved while holding the jobs lock. Callers that
    // subsequently wait keep the selected job ID across chair changes.
    fn resolve(&self, selector: &str) -> Result<String> {
        if let Some(id) = selector.strip_prefix("id ") {
            return self.resolve_id(id);
        }
        let explicit = selector.strip_prefix("chair ");
        let number = explicit.unwrap_or(selector);
        let (digits, suffix) = match number.as_bytes().last() {
            Some(b'M' | b'm') => (&number[..number.len() - 1], Some('M')),
            Some(b'F' | b'f') => (&number[..number.len() - 1], Some('F')),
            Some(b'X' | b'x') => (&number[..number.len() - 1], Some('X')),
            _ => (number, None),
        };
        let Some(chair) = digits
            .parse::<usize>()
            .ok()
            .filter(|_| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
        else {
            ensure!(explicit.is_none(), "invalid chair reference {selector}");
            return self.resolve_id(selector);
        };
        let exact_id = explicit.is_none() && self.scanned_if_present(selector)?;
        ensure!(chair > 0 || exact_id, "chair numbers start at 1");
        let mut jobs = self.records()?;
        for job in &mut jobs {
            self.refresh(job)?;
        }
        let assignments = Self::assignments(&jobs);
        let current = assignments
            .current(chair)
            .and_then(|id| jobs.iter().find(|job| job.id == id));
        let selected = current.filter(|job| match suffix {
            Some('M') => job.holds_merge_chair(),
            Some('F') => !job.status.pending(),
            Some('X') => !job.status.pending() && job.status != Status::Done,
            _ => job.status.seated() || job.holds_merge_chair() || job.holds_conversation_chair(),
        });
        if let Some(job) = selected {
            let competing: Vec<_> = jobs
                .iter()
                .filter(|other| other.chair == Some(chair) && other.has_seat())
                .collect();
            if competing.len() > 1 {
                let choices = competing
                    .iter()
                    .map(|job| format!("{} (id {})", job.agent, job.id))
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!("chair {chair} is ambiguous; choose {choices}");
            }
            ensure!(
                !exact_id || job.id == selector,
                "{selector} is ambiguous; use 'chair {number}' or 'id {selector}'"
            );
            return Ok(job.id.clone());
        }
        if exact_id {
            return Ok(selector.into());
        }
        if let Some(job) = current {
            let choice = job.status.marker(chair);
            bail!("{}; use {choice}", job.label());
        }
        let mut choices: Vec<_> = jobs
            .iter()
            .filter_map(|job| {
                let chair = job.chair?;
                (assignments.current(chair) == Some(&job.id)).then_some((chair, job.status))
            })
            .collect();
        choices.sort_unstable_by_key(|&(chair, _)| chair);
        let choices = choices
            .into_iter()
            .map(|(chair, status)| status.marker(chair))
            .collect::<Vec<_>>()
            .join(", ");
        if choices.is_empty() {
            bail!("chair {chair} is empty; use a job ID to look up history or queued calls");
        }
        bail!("chair {chair} is empty; available chairs: {choices}");
    }

    fn scanned_if_present(&self, id: &str) -> Result<bool> {
        Ok(self.path(id, "json")?.try_exists()? && self.scanned(id).is_some())
    }

    fn agent_available_with(
        &self,
        agent: &str,
        active: usize,
        continues: bool,
        settings: &Settings,
        caps: &BTreeMap<String, usize>,
    ) -> Result<bool> {
        if settings.chairs(agent).is_some_and(|cap| active >= cap) {
            return Ok(false);
        }
        // The user-wide cap counts the jobs of this agent running in every room.
        if let Some(&cap) = caps.get(agent)
            && let Some(room) = self.0.parent()
            && active + registry::seated_elsewhere(room, agent) >= cap
        {
            return Ok(false);
        }
        if continues && active > 0 {
            // Any running job of the agent may hold the session this call would resume.
            return Ok(false);
        }
        ensure!(valid_agent_name(agent), "invalid job agent {agent}");
        // Fresh calls share the agent lock; a continuing call holds it alone while it picks
        // its session (see `adapter::run_call`).
        let path = self.0.with_file_name(format!(".{agent}.lock"));
        let lock = match File::open(path) {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error.into()),
        };
        let locked = if continues {
            lock.try_lock_file()
        } else {
            lock.try_lock_file_shared()
        };
        match locked {
            Ok(()) => {
                lock.unlock_file()?;
                Ok(true)
            }
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn schedule(&self, capacity: usize, settings: &Settings) -> Result<()> {
        let min_free = self
            .0
            .parent()
            .and_then(|room| RoomPolicy::load(room).ok())
            .and_then(|policy| policy.min_free_mem);
        let memory = Memory {
            min_free,
            available: min_free.and_then(|_| crate::platform::available_memory()),
        };
        self.schedule_with(capacity, settings, &user_caps(), memory)
    }

    fn schedule_with(
        &self,
        capacity: usize,
        settings: &Settings,
        caps: &BTreeMap<String, usize>,
        memory: Memory,
    ) -> Result<()> {
        // Held until the seats are saved, so another room cannot take the same last seat.
        let _chairs = if caps.is_empty() {
            None
        } else {
            Some(registry::lock_chairs()?)
        };
        let mut jobs = self.records_cached()?;
        let mut occupied = HashSet::new();
        let mut active_agents = HashMap::new();
        // The declared access of the jobs that hold their files (#227), each with `isolated`.
        let mut working: Vec<(String, JobAccess, bool)> = Vec::new();
        let mut unfinished = 0;
        for job in &mut jobs {
            self.refresh(job)?;
            unfinished += usize::from(job.unfinished());
            if job.occupies_chair() {
                occupied.extend(job.chair);
                *active_agents.entry(job.agent.clone()).or_insert(0) += 1;
            }
            if job.holds_files()
                && let Some(access) = &job.access
            {
                working.push((job.id.clone(), access.clone(), job.isolated));
            }
        }
        // Older runners with no assigned chair still count against the room limit.
        let running = active_agents.values().sum::<usize>();
        // Jobs that wait to run an agent again come before the queue (#318, #350): the chair and
        // the agent of each one that could start are kept for it.
        let wanted = self
            .ready_waiters(
                &jobs,
                Self::chair_waiters(&jobs),
                &mut active_agents,
                settings,
                caps,
            )?
            .len();

        let mut queue: Vec<_> = jobs
            .iter_mut()
            .filter(|job| job.status == Status::Queued)
            .collect();
        queue.sort_unstable_by(|left, right| {
            (left.started, &left.id).cmp(&(right.started, &right.id))
        });
        let mut free = (1..=capacity).filter(|chair| !occupied.contains(chair));
        let mut chair = free.next();
        let mut remaining = capacity.saturating_sub(running + wanted);
        // Memory admission (comms C12): below `[room] min_free_mem` no further chair is taken,
        // but a room with nothing running still starts one job, so the queue never stalls on
        // memory something else holds.
        let mut busy = running;
        // An agent's later jobs never pass its standing one, so a waiting `continue` call
        // is not starved by fresh calls arriving after it.
        let mut held = HashSet::new();
        // Earlier queued jobs that did not start keep their turn on their own files.
        let mut ahead: Vec<(String, JobAccess, bool)> = Vec::new();
        for job in queue {
            // The file wait is display state: refresh it even when the job cannot start
            // this pass, so a stale "waiting on files" does not linger (#227).
            // Two jobs that stay out of the room checkout never wait for each other (#350).
            let isolated = job.isolated;
            let wait = job.access.as_ref().and_then(|access| {
                working
                    .iter()
                    .filter(|(_, _, other)| !(isolated && *other))
                    .find_map(|(id, other, _)| {
                        access.conflicts(other).map(|path| (id.clone(), path))
                    })
                    .or_else(|| {
                        ahead
                            .iter()
                            .filter(|(_, _, other)| !(isolated && *other))
                            .find_map(|(id, other, _)| {
                                access
                                    .conflicts_in_queue(other)
                                    .map(|path| (id.clone(), path))
                            })
                    })
            });
            if let Some((holder, path)) = &wait {
                let wait = FileWait {
                    job: holder.clone(),
                    paths: vec![path.clone()],
                };
                if job.file_wait.as_ref() != Some(&wait) {
                    job.file_wait = Some(wait);
                    self.save(job)?;
                }
            } else if job.file_wait.take().is_some() {
                self.save(job)?;
            }
            // So is the cap, which status shows as the job's phase.
            let phase = (unfinished >= MAX_UNFINISHED && !job.uncapped).then(|| {
                format!("at the cap of {MAX_UNFINISHED} unfinished jobs; starts when one ends")
            });
            let capped = phase.is_some();
            if job.phase != phase {
                job.phase = phase;
                self.save(job)?;
            }
            if capped {
                // It keeps no turn on its files: only jobs the cap never holds can start now.
                continue;
            }
            let Some(seat) = chair.filter(|_| remaining > 0) else {
                remember_ahead(&mut ahead, job);
                continue;
            };
            if busy > 0 && memory.short() {
                remember_ahead(&mut ahead, job);
                continue;
            }
            if held.contains(&job.agent) {
                remember_ahead(&mut ahead, job);
                continue;
            }
            let active = active_agents.entry(job.agent.clone()).or_default();
            if !self.agent_available_with(&job.agent, *active, job.continues, settings, caps)? {
                held.insert(job.agent.clone());
                remember_ahead(&mut ahead, job);
                continue;
            }
            if wait.is_some() {
                remember_ahead(&mut ahead, job);
                continue;
            }
            job.chair = Some(seat);
            job.started = Utc::now();
            job.status = Status::Running;
            self.save(job)?;
            remember_ahead(&mut working, job);
            *active += 1;
            remaining -= 1;
            busy += 1;
            unfinished += 1;
            chair = free.next();
        }
        Ok(())
    }

    /// The jobs whose runner waits for a chair to run an agent again, longest wait first.
    fn chair_waiters(jobs: &[Job]) -> Vec<&Job> {
        let mut waiting: Vec<_> = jobs.iter().filter(|job| job.awaits_chair()).collect();
        waiting.sort_unstable_by(|left, right| {
            (left.wants_chair_since, &left.id).cmp(&(right.wants_chair_since, &right.id))
        });
        waiting
    }

    /// The jobs of `waiting`, in order, that only lack a chair, each added to `active` (the jobs
    /// per agent). One held back by its agent or by the files of a running job is left out, so it
    /// keeps no chair from the others. Sealed work of a merging job holds nobody back here: two
    /// merging jobs would wait for each other.
    fn ready_waiters<'a>(
        &self,
        jobs: &'a [Job],
        waiting: Vec<&'a Job>,
        active: &mut HashMap<String, usize>,
        settings: &Settings,
        caps: &BTreeMap<String, usize>,
    ) -> Result<Vec<&'a Job>> {
        let mut working: Vec<(&JobAccess, bool)> = jobs
            .iter()
            .filter(|job| job.status == Status::Running || job.stopping)
            .filter_map(|job| Some((job.access.as_ref()?, job.isolated)))
            .collect();
        let mut ready = Vec::new();
        for job in waiting {
            let held = job.access.as_ref().is_some_and(|access| {
                working.iter().any(|(other, isolated)| {
                    !(job.isolated && *isolated) && access.conflicts(other).is_some()
                })
            });
            let active = active.entry(job.agent.clone()).or_default();
            if held || !self.agent_available_with(&job.agent, *active, false, settings, caps)? {
                continue;
            }
            *active += 1;
            if let Some(access) = &job.access {
                working.push((access, job.isolated));
            }
            ready.push(job);
        }
        Ok(ready)
    }

    /// Ends a wait for a chair that would never end (#359): the leader waits for `job` in the
    /// foreground, and every chair it could take is held by a job that waits for the leader. Any
    /// other wait goes on (#349): a job that runs frees its chair by itself, and a leader who does
    /// not wait can act. The caller holds the jobs lock.
    fn ensure_chair_can_free(&self, job: &Job) -> Result<()> {
        // Only the foreground send-back waits in review. A handed-off one is queued.
        if job.status != Status::Review && !job.blocks_leader() {
            return Ok(());
        }
        let room = self.0.parent().context("missing room")?;
        let mut held = self.records_cached()?;
        held.retain(|other| other.id != job.id);
        for other in &mut held {
            self.refresh(other)?;
        }
        held.retain(Job::holds_chair_for_leader);
        if held.len() < RoomPolicy::load(room)?.chairs {
            // The room has a chair, but the agent may not: its own cap, or a call that continues
            // a session and waits for every other job of the agent (`agent_available_with`).
            held.retain(|other| other.agent == job.agent);
            let capped = Settings::load(room)?
                .chairs(&job.agent)
                .is_some_and(|cap| held.len() >= cap);
            let continues = job.status == Status::Queued && job.continues && !held.is_empty();
            if !capped && !continues {
                return Ok(());
            }
        }
        held.sort_unstable_by(|left, right| (left.chair, &left.id).cmp(&(right.chair, &right.id)));
        let holders = held
            .iter()
            .map(|other| {
                let why = match other.status {
                    Status::Review => REVIEW_PHASE,
                    Status::Blocked => "blocked",
                    _ => "open conversation",
                };
                format!("{} ({}, {why})", other.id, other.agent)
            })
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "no chair can come free for job {} while the leader waits for it: every chair it could \
             take is held by a job that waits for the leader: {holders}. Decide on one of them \
             first (approve, send back or reject a review, retry or dismiss a blocked job, end a \
             conversation), then try again",
            job.id
        )
    }

    /// Waits until the job holds a chair, however long that takes: queued time never counts
    /// against a job (#349). Stops with an error when the job was cancelled, the room closed or
    /// only the leader, who waits for this job, could free a chair (#359).
    fn await_chair(&self, id: &str) -> Result<()> {
        self.await_chair_with(id, thread::sleep)
    }

    fn await_chair_with(&self, id: &str, mut sleep: impl FnMut(Duration)) -> Result<()> {
        let mut interval = QUEUE_INTERVAL;
        loop {
            check_cancelled()?;
            {
                let room = self.0.parent().context("missing room")?;
                ensure!(
                    room.try_exists()? && self.0.try_exists()?,
                    "room closed while job {id} waited for a chair"
                );
                let _lock = self.lock()?;
                let mut job = self.read(id)?;
                if job.status == Status::Queued {
                    self.schedule(RoomPolicy::load(room)?.chairs, &Settings::load(room)?)?;
                    job = self.read(id)?;
                }
                match job.status {
                    Status::Running => return Ok(()),
                    Status::Queued => self.ensure_chair_can_free(&job)?,
                    _ => bail!("queued job cancelled"),
                }
            }
            sleep(interval);
            interval = (interval * 2).min(MAX_QUEUE_INTERVAL);
        }
    }

    /// Waits for a chair for a job that gave its own up and is about to run an agent again,
    /// then saves it with the changes `seated` makes. The job stays in `status` meanwhile, so a
    /// wait that fails loses nothing. The wait has no time limit (#349): it ends when the job
    /// leaves `status` (cancelled, dismissed), this process is told to stop or only the leader,
    /// who waits for this job, could free a chair (#359). The `wants_chair_since` of a waiter
    /// that died holds no chair back.
    fn take_chair<T>(
        &self,
        id: &str,
        status: Status,
        seated: impl FnOnce(&mut Job) -> Result<T>,
    ) -> Result<T> {
        let mut interval = QUEUE_INTERVAL;
        let mut seated = Some(seated);
        let mut waits = false;
        let mut attempt = || -> Result<Option<T>> {
            check_cancelled()?;
            let _lock = self.lock()?;
            let mut job = self.read(id)?;
            ensure!(job.status == status, "job {id} no longer waits for a chair");
            if !waits {
                // The place in line of an earlier wait, whose process died, is not this one's.
                job.wants_chair_since = None;
            }
            let Some(chair) = self.free_chair_for(&job)? else {
                self.ensure_chair_can_free(&job)?;
                if !waits {
                    waits = true;
                    job.wants_chair_since = Some(Utc::now());
                    job.pid = process::id();
                    job.stamp_process();
                    if status == Status::Merging {
                        job.phase = Some("waiting for a chair".into());
                    }
                    self.save(&job)?;
                }
                return Ok(None);
            };
            job.chair = Some(chair);
            job.yielded_chair = None;
            job.wants_chair_since = None;
            let value = seated.take().context("job was already seated")?(&mut job)?;
            self.save(&job)?;
            Ok(Some(value))
        };
        let error = loop {
            match attempt() {
                Ok(Some(value)) => return Ok(value),
                Ok(None) => {}
                Err(error) => break error,
            }
            thread::sleep(interval);
            interval = (interval * 2).min(MAX_QUEUE_INTERVAL);
        };
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.wants_chair_since.take().is_some() {
            self.save(&job)?;
        }
        Err(error)
    }

    /// The chair `job` can run in now, if any, after the jobs that have waited longer for one.
    /// The caller holds the jobs lock.
    fn free_chair_for(&self, job: &Job) -> Result<Option<usize>> {
        if job.chair.is_some() {
            return Ok(job.chair);
        }
        let room = self.0.parent().context("missing room")?;
        let settings = Settings::load(room)?;
        let caps = user_caps();
        let _chairs = if caps.is_empty() {
            None
        } else {
            Some(registry::lock_chairs()?)
        };
        let mut others = self.records()?;
        others.retain(|other| other.id != job.id);
        let mut occupied = HashSet::new();
        let mut active = HashMap::new();
        for other in &mut others {
            self.refresh(other)?;
            if other.occupies_chair() {
                occupied.extend(other.chair);
                *active.entry(other.agent.clone()).or_insert(0) += 1;
            }
        }
        // A job that does not wait yet goes behind all that do.
        let mut waiting = Self::chair_waiters(&others);
        waiting.retain(|other| {
            job.wants_chair_since.is_none()
                || (other.wants_chair_since, &other.id) < (job.wants_chair_since, &job.id)
        });
        waiting.push(job);
        let ready = self.ready_waiters(&others, waiting, &mut active, &settings, &caps)?;
        let free = (1..=RoomPolicy::load(room)?.chairs)
            .filter(|chair| !occupied.contains(chair))
            .count();
        if ready.last().is_none_or(|last| last.id != job.id) || free < ready.len() {
            return Ok(None);
        }
        let mut preferred = job.clone();
        preferred.chair = job.yielded_chair.map(|(chair, _)| chair);
        self.retry_chair(&preferred)
    }

    /// Seats a merging job before its conflict is resolved: the resolver borrows the chair.
    pub(crate) fn seat_resolver(&self, id: &str) -> Result<()> {
        self.seat_helper(id, "resolving merge conflict")
    }

    /// Seats a merging job for a call that works for it (the resolver, the automatic reviewer),
    /// showing `phase`.
    pub(crate) fn seat_helper(&self, id: &str, phase: &str) -> Result<()> {
        if !self.read(id).is_ok_and(|job| job.status == Status::Merging) {
            return Ok(());
        }
        self.take_chair(id, Status::Merging, |job| {
            job.phase = Some(phase.into());
            Ok(())
        })
    }

    /// Frees the chair again once the resolver or reviewer returned it.
    pub(crate) fn unseat_resolver(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.status == Status::Merging {
            job.yield_chair();
            self.save(&job)?;
        }
        Ok(())
    }

    /// Puts a job back on the chair it gave up, unless another job has used it since: a blocked
    /// job then keeps it for its retry (#251), and a finished one shows its result there. The
    /// caller holds the jobs lock.
    fn restore_chair(&self, job: &mut Job) {
        let Some((chair, since)) = job.yielded_chair.take() else {
            return;
        };
        if job.chair.is_none() && self.chair_untaken(&job.id, chair, since).unwrap_or(false) {
            job.chair = Some(chair);
        }
    }

    fn chair_untaken(&self, id: &str, chair: usize, since: DateTime<Utc>) -> Result<bool> {
        let room = self.0.parent().context("missing room")?;
        if chair > RoomPolicy::load(room)?.chairs {
            return Ok(false);
        }
        let mut others = self.records()?;
        others.retain(|other| other.id != id);
        for other in &mut others {
            self.refresh(other)?;
            if other.chair == Some(chair) && (other.occupies_chair() || other.started >= since) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn reserve_id(&self, start: u32) -> Result<(String, File)> {
        for offset in 0..ID_SPACE {
            let id = short_id((start + offset) % ID_SPACE);
            if self.path(&id, "json")?.try_exists()? {
                continue;
            }
            match roomia_platform::fs::create_private(
                OpenOptions::new().append(true).create_new(true),
            )
            .open(self.path(&id, "log")?)
            {
                Ok(log) => return Ok((id, log)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        bail!("no available job IDs")
    }

    pub fn gemini_handoff(&self, room: &Room, task: &str) -> Result<String> {
        ensure!(!task.trim().is_empty(), "handoff task must not be empty");
        let _lock = self.lock()?;
        let started = Utc::now();
        let seed = RandomState::new().hash_one(started) as u32 % ID_SPACE;
        let (id, _log) = self.reserve_id(seed)?;
        let path = handoff_path(room.path(), &id, "md");
        let result = handoff_path(room.path(), &id, "result.md");
        fs::create_dir_all(path.parent().context("missing handoff directory")?)?;
        let instruction = format!("Do the task in {}.", serde_json::to_string(&path)?);
        atomic_write(
            &path,
            format!(
                "# Gemini handoff {id}\n\nWrite the result to `{}`.\n\n## Task\n\n{task}\n",
                result.display()
            )
            .as_bytes(),
        )?;
        self.save(&Job {
            id,
            chair: None,
            vacated_chairs: BTreeMap::new(),
            yielded_chair: None,
            wants_chair_since: None,
            uncapped: false,
            stopping: false,
            stale: false,
            agent: "agy".into(),
            account: None,
            config_dir: None,
            role: None,
            model: None,
            effort: None,
            estimate: None,
            timeout_seconds: None,
            hard_timeout_seconds: None,
            seen_at: None,
            background: Some(true),
            dismissed: None,
            chair_freed: None,
            task: task.into(),
            brief: Brief::default(),
            prompt_parts: None,
            started,
            finished: None,
            status: Status::Handoff,
            phase: None,
            waiting_on: None,
            pid: 0,
            session: None,
            session_at: None,
            changes: None,
            workspace_warning: None,
            partial_work: false,
            limit_hit: false,
            violation: None,
            error: None,
            warnings: Vec::new(),
            birth: None,
            boot: None,
            handoff: true,
            plan: None,
            plan_id: None,
            plan_task: None,
            outside_plan_reason: None,
            outside_ack: None,
            model_reason: None,
            above_default_reasons: BTreeMap::new(),
            parent_session: None,
            paths: Vec::new(),
            access: None,
            file_wait: None,
            isolated: false,
            vault: None,
            result: None,
            overrun: None,
            decision: None,
            quota_attempts: Vec::new(),
            continues: false,
            fresh_session: None,
            reviews: Vec::new(),
            marks: Default::default(),
            shown: None,
            merge: None,
            merge_started: None,
            merge_seconds: None,
            fix_rounds: None,
            stages: StageTimes::called(started),
            provisional: None,
            merge_retried: false,
            merge_alone: false,
            stop: None,
            work: None,
            from_saved: None,
            chain: Vec::new(),
            parents: Vec::new(),
            parent_wait: None,
            expected_shell: Vec::new(),
            shell_free: None,
            role_downgraded: None,
            shell_undeclared: None,
            shell_deviations: None,
            shell_seen: false,
            fix_head: None,
            review_reason: None,
            auto_review: None,
            conversation: None,
            conversation_end: None,
            worker: None,
            leader_call: None,
            reverts: None,
            reverts_only: Vec::new(),
            reverted_by: None,
        })?;
        Ok(instruction)
    }

    pub fn quota_history(&self) -> Result<crate::action_cost::QuotaHistory> {
        let attempts = self.records()?.into_iter().flat_map(|job| {
            job.quota_attempts.into_iter().map(move |mut attempt| {
                // A runner can die before writing the final reading. Bound the
                // possible overlap by its finish time or the adapter's hard timeout.
                if attempt.finished.is_none() {
                    attempt.finished = job.finished.or_else(|| {
                        attempt
                            .started
                            .checked_add_signed(chrono::TimeDelta::seconds(
                                job.hard_timeout_seconds
                                    .unwrap_or(
                                        crate::call_policy::DEFAULT_HARD_TIMEOUT.as_secs_f64(),
                                    )
                                    .ceil()
                                    .clamp(0.0, i32::MAX as f64)
                                    as i64,
                            ))
                    });
                }
                attempt
            })
        });
        Ok(crate::action_cost::QuotaHistory::new(attempts.collect()))
    }

    pub(crate) fn record_quota_attempt(
        &self,
        id: &str,
        attempt: crate::action_cost::QuotaAttempt,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if let Some(last) = job.quota_attempts.last_mut()
            && last.started == attempt.started
        {
            *last = attempt;
        } else {
            job.quota_attempts.push(attempt);
        }
        self.save(&job)
    }

    // Take the plan lock under the jobs lock and hold both through job creation.
    fn plan_link(&self, room: &Path, link: &TaskRef) -> Result<PlanLink> {
        let lock = Plan::lock(room)?;
        let plan = Plan::load(room, &link.id)?;
        let task_index = plan
            .tasks
            .iter()
            .position(|task| task.n == link.task)
            .with_context(|| format!("plan {} has no task {}", link.id, link.task))?;
        let task = &plan.tasks[task_index];
        if let Some(job) = &task.job {
            bail!("plan {} task {} already has job {job}", link.id, link.task);
        }
        let now = Utc::now();
        for n in &task.after {
            let landed = plan
                .tasks
                .iter()
                .find(|task| task.n == *n)
                .and_then(|task| task.job.as_deref())
                .and_then(|id| self.projected(id, now).ok())
                .is_some_and(|job| {
                    job.status == Status::Done && (job.merge.is_none() || job.merge_landed())
                });
            ensure!(
                landed,
                "plan {} task {} is waiting for task {n} to land",
                link.id,
                link.task
            );
        }
        Ok(PlanLink {
            _lock: lock,
            plan,
            task_index,
        })
    }

    fn apply_submission(job: &mut Job, submission: Submission, link: Option<&PlanLink>) {
        job.brief = submission.brief;
        job.paths = submission.paths;
        job.access = submission.access;
        job.decision = submission.decision;
        job.outside_plan_reason = submission.outside_plan_reason;
        job.model_reason = submission.model_reason;
        job.above_default_reasons = submission.above_default_reasons;
        job.warnings = submission.warnings;
        job.expected_shell = submission.shell.expected_shell;
        job.shell_free = submission.shell.shell_free;
        job.conversation = submission.conversation;
        job.leader_call = submission.leader_waits.then(this_process);
        job.role_downgraded = submission.shell.role_downgraded;
        job.shell_undeclared = submission.shell.shell_undeclared;
        if let Some(link) = link {
            let task = &link.plan.tasks[link.task_index];
            job.plan_id = Some(link.plan.id.clone());
            job.plan_task = Some(task.n);
            if job.paths.is_empty() {
                job.paths.clone_from(&task.paths);
            }
        }
    }

    fn seat_submission(
        &self,
        room: &Path,
        job: &Job,
        capacity: usize,
        settings: &Settings,
        link: Option<PlanLink>,
    ) -> Result<Job> {
        self.save(job)?;
        self.schedule(capacity, settings)?;
        let job = self.read(&job.id)?;
        if let Some(link) = link {
            link.save(room, &job)?;
        }
        Ok(job)
    }

    pub fn start(
        &self,
        room: &Room,
        agent: &str,
        config: &Config,
        task: &str,
        plan: Value,
    ) -> Result<Value> {
        self.start_with(room, agent, config, task, plan, Submission::default())
    }

    pub fn start_with(
        &self,
        room: &Room,
        agent: &str,
        config: &Config,
        task: &str,
        plan: Value,
        submission: Submission,
    ) -> Result<Value> {
        let capacity = RoomPolicy::load(room.path())?.chairs;
        let settings = Settings::load(room.path())?;
        let current = env::current_exe().ok();
        let runner = runner_path(current.as_deref(), env::var_os("PATH"))
            .context("cannot find an executable roomia job runner")?;
        // Read before the lock: it runs Git.
        let isolated = starts_isolated(room, agent, config, submission.access.as_ref());
        let _lock = self.lock()?;
        self.check_unread(submission.max_unread)?;
        let link = submission
            .plan_task
            .as_ref()
            .map(|link| self.plan_link(room.path(), link))
            .transpose()?;
        let (id, log) = self.reserve_id(job_seed())?;
        let mut command = runner_command(&runner, room, &id, log)?;
        // The runner locks this file for its whole life, so any observer can tell a live runner
        // from a dead one even when it cannot see the runner's pid (another pid namespace).
        self.create_runner_lock(&id)
            .map_err(|error| self.discard_start(&id, error))?;
        let mut child = command
            .spawn()
            .context("could not start job runner")
            .map_err(|error| self.discard_start(&id, error))?;
        let mut job = Job::queued(id, agent, config, task, child.id());
        job.background = Some(true);
        job.isolated = isolated;
        job.plan = Some(plan);
        job.parent_session = non_empty(env::var(crate::leaders::RUN_VAR).ok());
        Self::apply_submission(&mut job, submission, link.as_ref());
        let job = match self.seat_submission(room.path(), &job, capacity, &settings, link) {
            Ok(job) => job,
            Err(error) => {
                // The child cannot enter its adapter while this room's jobs lock is held.
                // Reap it before unlinking so it cannot recreate the runner lock during startup.
                let _ = child.kill();
                let _ = child.wait();
                return Err(self.discard_start(&job.id, error));
            }
        };
        thread::spawn(move || {
            let _ = child.wait();
        });
        let mut receipt = json!({"id": job.id, "chair": job.chair, "label": job.label(), "status": job.status, "agent": job.agent, "account": job.account, "role": job.role, "model": job.model, "effort": job.effort, "estimate": job.estimate});
        if let Some(access) = &job.access {
            receipt["access"] = json!(access);
        }
        if let Some(phase) = job.phase() {
            receipt["phase"] = phase.into();
        }
        Ok(receipt)
    }

    pub fn run(&self, id: &str, execute: impl FnOnce(&str, Value) -> Result<Value>) -> Result<()> {
        install_cancel_handler()?;
        let _runner = self.hold_runner_lock(id)?;
        let (task, plan) = {
            let _lock = self.lock()?;
            let mut job = self.read(id)?;
            if !(job.status.seated() || job.status == Status::Queued) && !job.stopping {
                return Ok(());
            }
            ensure!(
                job.pid == process::id() && job.birth == process_birth(job.pid),
                "job belongs to another process"
            );
            if job.stopping {
                // Cancellation won the race before this runner could start an adapter.
                job.stopping = false;
                job.end_conversation();
                return self.save(&job);
            }
            (job.task, job.plan.context("missing job plan")?)
        };
        let log = roomia_platform::fs::open_private_append(&self.path(id, "log")?, false)?;
        let run = with_output(id, log, true, || {
            self.await_chair(id)?;
            execute(&task, plan)
        });
        self.finish(id, run.as_ref().map(Value::clone))
    }

    pub fn run_sync<T>(
        &self,
        agent: &str,
        config: &Config,
        task: &str,
        execute: impl FnOnce(&str) -> Result<T>,
        job_result: impl FnOnce(&T) -> Value,
    ) -> Result<T> {
        self.run_sync_with(
            agent,
            config,
            task,
            execute,
            job_result,
            Submission::default(),
        )
    }

    pub fn run_sync_with<T>(
        &self,
        agent: &str,
        config: &Config,
        task: &str,
        execute: impl FnOnce(&str) -> Result<T>,
        job_result: impl FnOnce(&T) -> Value,
        submission: Submission,
    ) -> Result<T> {
        self.run_sync_in(None, agent, config, task, execute, job_result, submission)
    }

    /// Runs a call in the chair `holder` keeps, such as the resolver of its merge conflict: a
    /// call that works for a job with a chair must not wait for another one. The chair is handed
    /// back before the call is settled. A holder without a chair makes this an ordinary
    /// [`Jobs::run_sync`].
    pub(crate) fn run_in_chair_of<T>(
        &self,
        holder: &str,
        agent: &str,
        config: &Config,
        task: &str,
        execute: impl FnOnce(&str) -> Result<T>,
        job_result: impl FnOnce(&T) -> Value,
    ) -> Result<T> {
        self.run_sync_in(
            Some(holder),
            agent,
            config,
            task,
            execute,
            job_result,
            Submission::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_sync_in<T>(
        &self,
        holder: Option<&str>,
        agent: &str,
        config: &Config,
        task: &str,
        execute: impl FnOnce(&str) -> Result<T>,
        job_result: impl FnOnce(&T) -> Value,
        submission: Submission,
    ) -> Result<T> {
        let room = self.0.parent().context("missing room")?;
        let capacity = RoomPolicy::load(room)?.chairs;
        let settings = Settings::load(room)?;
        #[cfg(target_os = "linux")]
        let _runner;
        let isolated = submission.access.is_some()
            && Room::open(room).is_ok_and(|room| {
                starts_isolated(&room, agent, config, submission.access.as_ref())
            });
        let (id, log) = {
            let _lock = self.lock()?;
            self.check_unread(submission.max_unread)?;
            let link = submission
                .plan_task
                .as_ref()
                .map(|link| self.plan_link(room, link))
                .transpose()?;
            let (id, log) = self.reserve_id(job_seed())?;
            #[cfg(target_os = "linux")]
            {
                _runner = self
                    .create_runner_lock(&id)
                    .and_then(|()| self.hold_runner_lock(&id))
                    .map_err(|error| self.discard_start(&id, error))?;
            }
            let mut job = Job::queued(id.clone(), agent, config, task, process::id());
            Self::apply_submission(&mut job, submission, link.as_ref());
            job.isolated = isolated;
            // The merge queue waits for a resolver, so the jobs behind it could never make room.
            job.uncapped = holder.is_some();
            let lent = match holder {
                Some(holder) => self
                    .lend_chair(holder, &mut job)
                    .map_err(|error| self.discard_start(&id, error))?,
                None => false,
            };
            if !lent {
                self.seat_submission(room, &job, capacity, &settings, link)
                    .map_err(|error| self.discard_start(&id, error))?;
            }
            (id, log)
        };
        let run = with_output(&id, log, false, || {
            self.await_chair(&id)?;
            execute(&id)
        });
        // A failed hand-back must not skip `finish`, or the job stays running with a live pid.
        let returned = holder.map(|holder| self.return_lent_chair(holder, &id));
        let finish = self.finish(&id, run.as_ref().map(job_result));
        let result = run?;
        finish?;
        returned.transpose()?;
        Ok(result)
    }

    /// Moves the chair of `holder` to `borrower` and saves both. Returns false, saving nothing,
    /// when `holder` has no chair. The caller holds the jobs lock.
    fn lend_chair(&self, holder: &str, borrower: &mut Job) -> Result<bool> {
        let mut lender = self.read(holder)?;
        // Who waits for the holder waits for this call too.
        borrower.leader_call = lender.leader_call;
        if !lender.has_seat() {
            return Ok(false);
        }
        borrower.chair = lender.chair.take();
        borrower.status = Status::Running;
        borrower.started = Utc::now();
        self.save(&lender)?;
        if let Err(error) = self.save(borrower) {
            // The borrower's record could not be saved after the chair left the lender: put the
            // chair back so it is not lost between the two records, then return the borrower's
            // error. A failed restore is attached to that error.
            lender.chair = borrower.chair.take();
            if let Err(restore) = self.save(&lender) {
                return Err(error.context(format!(
                    "could not return the chair to {holder}: {restore:#}"
                )));
            }
            return Err(error);
        }
        Ok(true)
    }

    /// Gives the chair `borrower` still has back to `holder`, in one step under the jobs lock so
    /// no queued job takes it in between.
    fn return_lent_chair(&self, holder: &str, borrower: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut borrower = self.read(borrower)?;
        let mut lender = self.read(holder)?;
        let lender_keeps_seat = lender.status.seated()
            || lender.status == Status::Merging
            || (lender.conversation.is_some()
                && lender.dismissed.is_none()
                && lender.chair_freed.is_none()
                && !lender.stopping);
        if lender.chair.is_some() || !lender_keeps_seat {
            return Ok(());
        }
        borrower.end_conversation();
        lender.chair = borrower.chair.take();
        self.save(&borrower)?;
        self.save(&lender)
    }

    fn finish(&self, id: &str, run: Result<Value, &anyhow::Error>) -> Result<()> {
        self.finish_run(id, run, false)
    }

    fn finish_run(
        &self,
        id: &str,
        run: Result<Value, &anyhow::Error>,
        revision: bool,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        // A retry can start while the original runner is saving its final result.
        if !revision && (job.merge_retried || !job.reviews.is_empty()) {
            return Ok(());
        }
        // The leader can decide on the new review before the revision's process ends. The job
        // then belongs to the process of that decision.
        if revision && job.pid != process::id() {
            return Ok(());
        }
        if job.stopping {
            job.stopping = false;
            job.end_conversation();
            self.save(&job)?;
            self.note_vault_completion(&mut job);
            return Ok(());
        }
        let was_merging = job.status == Status::Merging;
        if !(job.status.seated() || job.status == Status::Queued || was_merging) {
            // The adapter finishes the merge with the agent's reply already saved. Keep
            // the final call metadata supplied by the outer runner, including its job ID.
            if job.merge.is_some()
                && matches!(job.status, Status::Done | Status::Blocked)
                && let Ok(result) = run
            {
                let status = job.status;
                self.complete(&mut job, result)?;
                job.status = status;
                self.save(&job)?;
            }
            return Ok(());
        }
        let now = Utc::now();
        if was_merging {
            finish_merge_timing_at(&mut job, now);
            self.restore_chair(&mut job);
        } else {
            job.stop_queue_clock(now);
            job.mark_finished(now);
        }
        job.plan = None;
        let stop = run.as_ref().err().and_then(|error| stop_lesson(error));
        let late_output = run
            .as_ref()
            .err()
            .filter(|_| job.violation.is_none() && job.stop.is_none())
            .filter(|error| {
                !error.is::<crate::adapter::CallTimeout>()
                    && !error.is::<crate::adapter::WorktreeSealFailed>()
                    && provider_refusal(error).is_none()
                    && !error.is::<crate::quota::LimitReached>()
            })
            .and_then(|error| Some((self.late_output(&job)?, *error)));
        let recorded = match (run, late_output) {
            (Ok(result), _) => self.complete(&mut job, result),
            // The agent wrote the file the brief asked for and then failed (an HTTP error after
            // the last write, say): the work is there, so report it done with the error noted.
            (Err(_), Some((file, error))) => {
                let note = format!(
                    "The agent wrote {} and then reported an error: {error:#}\nCheck the file before relying on it.",
                    file.display()
                );
                let text = match fs::read_to_string(self.path(id, "md")?) {
                    Ok(partial) if !partial.trim().is_empty() => format!("{note}\n\n{partial}"),
                    _ => note,
                };
                let result = json!({
                    "text": text, "agent": job.agent, "model": job.model, "effort": job.effort,
                    "late_error": format!("{error:#}"), "output_file": file,
                });
                self.complete(&mut job, result)
            }
            (Err(error), None) => {
                job.status = match error {
                    _ if job.violation.is_some() => Status::Failed,
                    // C13: roomia stopped the running job at a limit and saved its work.
                    _ if job.stop.is_some() => Status::StoppedAtLimit,
                    error if error.is::<crate::adapter::CallTimeout>() => Status::Timeout,
                    error if is_limit(error) => Status::LimitHit,
                    _ => Status::Failed,
                };
                job.limit_hit |= job.status == Status::LimitHit;
                job.partial_work = job.violation.is_none()
                    && (job.changes.is_some()
                        || has_retained_worktree(&job)
                        || job
                            .stop
                            .as_ref()
                            .is_some_and(|stop| stop.kept_deliverables.is_some()));
                if job.status == Status::StoppedAtLimit {
                    // The recovery steps stay with `roomia job ID --recover`, out of job text.
                    job.workspace_warning
                        .take_if(|warning| warning.starts_with(RETAINED_PREFIX));
                }
                job.error = Some(format!("{error:#}"));
                Ok(())
            }
        };
        if let Err(error) = &recorded {
            job.status = Status::Failed;
            job.error = Some(format!("could not save job result: {error:#}"));
        } else if was_merging {
            let merge_blocked = job
                .merge
                .as_ref()
                .is_some_and(|merge| merge["state"] == "blocked");
            if merge_blocked || (job.status == Status::Failed && job.violation.is_none()) {
                job.status = Status::Blocked;
                if job.error.is_none() {
                    job.error = Some(
                        job.merge
                            .as_ref()
                            .and_then(|merge| merge["reason"].as_str())
                            .unwrap_or("merge blocked")
                            .to_owned(),
                    );
                }
            }
        }
        // Only a turn that finishes `done` keeps its conversation chair (#249); any other
        // outcome ends the conversation and frees the chair.
        if job.status != Status::Done {
            job.end_conversation();
        }
        if !was_merging && job.stages.agent_started.is_some() && job.status != Status::LimitHit {
            job.stages.record_agent_finished(now);
        }
        job.stages.record_ended(now);
        self.note_overrun(&mut job);
        self.save(&job)?;
        self.note_completion_facts(&job, stop);
        self.note_vault_completion(&mut job);
        recorded
    }

    /// Records an `overrun` when the job ran past its limit (the margin that turned it orange) and
    /// learns from it. Only a finished (`done`) job feeds the factor: failures, timeouts and
    /// cancellations are errors, not estimating mistakes. Best effort and free of tokens.
    fn note_overrun(&self, job: &mut Job) {
        let (Some(finished), Some(room)) = (job.finished, self.0.parent()) else {
            return;
        };
        let actual = (finished - job.started).num_milliseconds().max(0) as f64 / 1000.0;
        let history = History::new(&statusline_jobs(room), finished);
        let mut table = Estimates::load(room);
        let found = history.limit(
            &job.agent,
            job.role.as_deref(),
            job.model.as_deref(),
            job.effort.map(Effort::name),
            job.estimate,
            table.series(&job.agent, job.role.as_deref()),
        );
        // Without an estimate or history the status line falls back to 80% of the timeout.
        let (base, margin, factor) = match found {
            Some(found) => (found.base_s, found.margin_s, found.factor),
            None => {
                let margin = 0.8 * job.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT.as_secs_f64());
                (margin, margin, 1.0)
            }
        };
        let done = job.status == Status::Done;
        let overdue = actual > margin;
        if overdue {
            let events = progress(&self.path(&job.id, "log").unwrap_or_default(), None, 0)
                .ok()
                .and_then(|progress| progress["events"].as_u64());
            job.overrun = Some(json!({
                "limit_s": base, "margin_s": margin, "factor": factor, "actual_s": actual,
                "ratio": actual / base,
                "kind": if done { "estimate" } else { "error" },
                "reason": {
                    "role": job.role, "agent": job.agent, "model": job.model,
                    "prompt_chars": job.task.chars().count(),
                    "files_changed": job.changes.as_deref().is_some_and(|changes| !changes.trim().is_empty()),
                    "events": events,
                    "leader_estimate": job.estimate,
                },
            }));
        }
        // Only a clean finish teaches: a gate SIGKILL or a cancelled merge is not an estimate.
        let merge_state = job
            .merge
            .as_ref()
            .and_then(|merge| merge["state"].as_str())
            .unwrap_or("");
        let clean = done && dirty_done(job.error.as_deref().unwrap_or(""), merge_state).is_none();
        if let Some(found) = found.filter(|_| clean && base > 0.0) {
            let ratio = actual / base;
            table.record_for(
                &job.agent,
                job.role.as_deref(),
                &found,
                if overdue { ratio } else { ratio.min(1.0) },
            );
            let _ = table.save(room);
        }
    }

    fn limit_info(&self, job: &Job) -> Option<Value> {
        let room = self.0.parent()?;
        let history = History::new(&statusline_jobs(room), Utc::now());
        let table = Estimates::load(room);
        let found = history.limit(
            &job.agent,
            job.role.as_deref(),
            job.model.as_deref(),
            job.effort.map(Effort::name),
            job.estimate,
            table.series(&job.agent, job.role.as_deref()),
        )?;
        Some(json!({
            "estimate_s": found.base_s, "margin_s": found.margin_s, "factor": found.factor,
            "basis": match (found.explicit, found.scale) {
                (true, Some(_)) => "leader estimate x agent factor",
                (true, None) => "leader estimate",
                (false, _) => "history",
            },
            "agent_factor": found.scale,
        }))
    }

    /// The output file the brief named, if the job left it non-empty and written since it
    /// started. A relative path is looked up in the workspace and then in the room folder.
    fn late_output(&self, job: &Job) -> Option<PathBuf> {
        let path = Path::new(brief_output_path(&job.task)?);
        let room = Room::open(self.0.parent()?).ok()?;
        [room.workspace(), room.path().to_path_buf()]
            .into_iter()
            .map(|base| base.join(path))
            .find(|file| {
                fs::metadata(file).is_ok_and(|meta| {
                    meta.is_file()
                        && meta.len() > 0
                        && meta
                            .modified()
                            .is_ok_and(|time| DateTime::<Utc>::from(time) >= job.started)
                })
            })
    }

    fn complete(&self, job: &mut Job, mut result: Value) -> Result<()> {
        if !job.warnings.is_empty() {
            result["warnings"] = json!(job.warnings);
        }
        if let Some(fresh) = job.fresh_session {
            result["fresh_session"] = json!(fresh);
        }
        let reply = result
            .as_object_mut()
            .and_then(|value| value.remove("text"));
        let reply = reply
            .as_ref()
            .and_then(Value::as_str)
            .context("missing job reply")?;
        atomic_write_private(&self.path(&job.id, "md")?, reply.as_bytes())?;
        if let Some(session) = result["session_id"].as_str() {
            job.session = Some(session.into());
        }
        if let Some(agent) = result["agent"].as_str() {
            job.agent = agent.into();
        }
        job.model = result["model"].as_str().map(str::to_owned);
        job.effort = serde_json::from_value(result["effort"].clone())?;
        job.result = Some(result);
        job.status = Status::Done;
        Ok(())
    }

    pub fn session_job_with_costs(
        &self,
        prefix: &str,
        agent: Option<&str>,
        costs: &[crate::room::CostEntry],
    ) -> Result<SessionJob> {
        let id = self.resolve_id(prefix)?;
        let account = costs
            .iter()
            .rev()
            .find(|entry| entry.job.as_deref() == Some(&id))
            .and_then(|entry| entry.account.as_deref());
        let job = session_owner(self.read(&id)?, account);
        let label = job.label();
        if let Some(agent) = agent {
            ensure!(
                job.agent == agent,
                "{label} belongs to {}, expected {agent}",
                job.agent
            );
        }
        let session = job
            .session
            .with_context(|| format!("{label} has no session"))?;
        Ok(SessionJob {
            id: job.id,
            agent: job.agent,
            account: job.account,
            config_dir: job.config_dir,
            session,
            label,
        })
    }

    /// Every job of the selected job's exact session up to and including it, oldest first:
    /// same agent, account (resolved as [`session_owner`] does), configuration directory and
    /// a non-empty session id. Read-only: takes no lock and touches no unread state.
    pub(crate) fn session_history(
        &self,
        room: &Room,
        selector: &str,
    ) -> Result<Vec<crate::view::HistoryEntry>> {
        let costs = room.costs().unwrap_or_default();
        let mut accounts: HashMap<&str, &str> = HashMap::new();
        for entry in &costs {
            if let (Some(job), Some(account)) = (entry.job.as_deref(), entry.account.as_deref()) {
                accounts.insert(job, account);
            }
        }
        let owned = |job: Job| {
            let account = accounts.get(job.id.as_str()).copied();
            session_owner(job, account)
        };
        let id = self.resolve_id(selector)?;
        let selected = owned(self.read(&id)?);
        let key = |job: &Job| {
            let session = job
                .session
                .as_deref()
                .filter(|session| !session.is_empty())?;
            Some((
                job.agent.clone(),
                job.account.clone().unwrap_or_else(|| job.agent.clone()),
                job.config_dir.clone(),
                session.to_owned(),
            ))
        };
        let mut chain = match key(&selected) {
            Some(wanted) => self
                .records()?
                .into_iter()
                .map(owned)
                .filter(|job| {
                    key(job).as_ref() == Some(&wanted)
                        && (job.started, &job.id) <= (selected.started, &selected.id)
                })
                .collect(),
            None => vec![selected],
        };
        chain.sort_by(|a, b| a.started.cmp(&b.started).then_with(|| a.id.cmp(&b.id)));
        chain
            .into_iter()
            .map(|job| {
                let mut usage = Usage::default();
                for entry in costs
                    .iter()
                    .filter(|entry| entry.job.as_deref() == Some(&job.id))
                {
                    usage.add(entry.usage());
                }
                let revisions = job
                    .reviews
                    .iter()
                    .filter_map(|review| review.verdict.as_ref())
                    .filter(|verdict| verdict.action == ReviewAction::SentBack)
                    .map(|verdict| crate::view::Revision {
                        at: verdict.at,
                        at_offset: verdict.log_offset,
                        reason: verdict.reason.clone(),
                    })
                    .collect();
                Ok(crate::view::HistoryEntry {
                    log_path: self.path(&job.id, "log")?,
                    started: job.started,
                    finished: job.finished,
                    task: job.task,
                    job_id: job.id,
                    usage,
                    revisions,
                })
            })
            .collect()
    }

    /// The file access the job `prefix` declared, for a call that continues it or starts from
    /// its saved work (#227). `None` when there is no such job or it declared nothing.
    pub fn declared_access(&self, prefix: &str) -> Option<JobAccess> {
        let id = self.resolve_id(prefix).ok()?;
        self.read(&id).ok()?.access
    }

    /// What the job `prefix` ran on, for a call that continues it or starts from its saved work.
    /// `None` when there is no such job or its model is not known.
    pub fn model_of(&self, prefix: &str) -> Option<JobModel> {
        let id = self.resolve_id(prefix).ok()?;
        let job = self.read(&id).ok()?;
        Some(JobModel {
            id,
            agent: job.agent,
            model: job.model?,
            effort: job.effort,
        })
    }

    pub(crate) fn conflict_author(&self, id: &str) -> Result<(String, Config)> {
        let job = self.read(id)?;
        Ok((
            job.agent,
            Config {
                role: job.role,
                model: job.model,
                effort: job.effort,
                // The session is in the folder the job ran with, also when the worker login was
                // signed in since.
                worker: Some(job.worker.unwrap_or_default()),
                ..Config::default()
            },
        ))
    }

    /// The worker login folder the CLI saved `session` in, from the newest job that ran it.
    /// `None` is the account's own folder.
    pub fn session_login(&self, session: &str) -> Result<Option<PathBuf>> {
        let mut newest = None;
        for id in self.ids()? {
            let Some(job) = self.scanned(&id) else {
                continue;
            };
            if job.session.as_deref() != Some(session) {
                continue;
            }
            let time = job.session_at.or(job.finished).unwrap_or(job.started);
            if newest.as_ref().is_none_or(|(prev, _)| time > *prev) {
                newest = Some((time, job.worker.and_then(|worker| worker.login)));
            }
        }
        Ok(newest.and_then(|(_, login)| login))
    }

    pub(crate) fn wait_for_workspace(&self, id: &str, holder: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        ensure!(job.status.seated(), "job cancelled");
        job.status = Status::Waiting;
        job.waiting_on = Some(holder.into());
        self.save(&job)
    }

    pub(crate) fn start_workspace_run(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        ensure!(job.status.seated(), "job cancelled");
        let now = Utc::now();
        job.status = Status::Running;
        job.waiting_on = None;
        job.started = now;
        job.stages.record_agent_started(now);
        self.save(&job)
    }

    pub(crate) fn workspace_label(&self, id: &str, room: &Room) -> Option<String> {
        let job = self.read(id).ok()?;
        let chair = job.chair?;
        Some(format!(
            "chair {chair} in {} ({})",
            room.path().display(),
            job.agent
        ))
    }

    pub(crate) fn latest_session(
        &self,
        agent: &str,
        account: Option<&str>,
        dir: Option<&Path>,
        costs: &[crate::room::CostEntry],
    ) -> Result<Option<(DateTime<Utc>, String)>> {
        let accounts: HashMap<_, _> = costs
            .iter()
            .filter_map(|entry| Some((entry.job.as_deref()?, entry.account.as_deref()?)))
            .collect();
        let mut latest = None;
        for id in self.ids()? {
            let Some(job) = self.scanned(&id) else {
                continue;
            };
            let job = session_owner(job, accounts.get(id.as_str()).copied());
            if job.agent == agent
                && job.account.as_deref().unwrap_or(agent) == account.unwrap_or(agent)
                && job
                    .config_dir
                    .as_deref()
                    .is_none_or(|recorded| Some(recorded) == dir)
                && let Some(session) = job.session
            {
                let time = job.session_at.or(job.finished).unwrap_or(job.started);
                if latest.as_ref().is_none_or(|(prev, _)| time > *prev) {
                    latest = Some((time, session));
                }
            }
        }
        Ok(latest)
    }

    pub(crate) fn cost_matches_account(&self, id: Option<&str>, dir: Option<&Path>) -> bool {
        id.and_then(|id| self.read(id).ok())
            .and_then(|job| job.config_dir)
            .is_none_or(|recorded| Some(recorded.as_path()) == dir)
    }

    /// Saves the session id the moment the CLI reports it (before the call ends).
    pub(crate) fn record_session(&self, id: &str, session: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.session.as_deref() != Some(session) {
            job.session = Some(session.into());
            job.session_at = Some(Utc::now());
            self.save(&job)?;
        }
        Ok(())
    }

    pub(crate) fn record_call(
        &self,
        id: &str,
        session: Option<&str>,
        changes: Option<String>,
        workspace_warning: Option<String>,
        violation: Option<String>,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if let Some(session) = session {
            job.session = Some(session.into());
            job.session_at = Some(Utc::now());
        }
        job.changes = changes;
        job.workspace_warning = workspace_warning;
        job.violation = violation;
        job.stages.record_agent_finished(Utc::now());
        self.save(&job)
    }

    pub(crate) fn save_reply(&self, id: &str, text: &str) -> Result<()> {
        atomic_write_private(&self.path(id, "md")?, text.as_bytes())?;
        let _lock = self.lock()?;
        if let Ok(mut job) = self.read(id)
            && job.stages.record_agent_finished(Utc::now())
        {
            self.save(&job)?;
        }
        Ok(())
    }

    /// Keeps what the agent left when it stopped, sealed as `commit` on `base`, for the leader
    /// to read before the merge queue tests it (#350 slice 1b). The job's status and
    /// read state do not change.
    pub(crate) fn record_provisional(
        &self,
        id: &str,
        reply: &str,
        base: &str,
        commit: &str,
        diff: &str,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if !job.status.seated() || job.stopping {
            return Ok(());
        }
        // Copies: a fix round replaces `ID.md` before its changes are sealed.
        atomic_write_private(&self.path(id, "provisional.md")?, reply.as_bytes())?;
        atomic_write_private(&self.path(id, "provisional.diff")?, diff.as_bytes())?;
        let now = Utc::now();
        job.stages.record_commit_sealed(now);
        job.provisional = Some(Provisional {
            at: now,
            base: base.into(),
            commit: commit.into(),
        });
        self.save(&job)
    }

    /// The provisional result of `job`, in place of a result it does not have yet.
    fn provisional_result(&self, job: &Job) -> Result<Option<Value>> {
        let Some(provisional) = job.readable_provisional() else {
            return Ok(None);
        };
        let read = |extension: &str| -> Result<String> {
            let path = self.path(&job.id, extension)?;
            fs::read_to_string(&path).with_context(|| format!("could not read {}", path.display()))
        };
        let mut result = json!({
            "id": job.id,
            "chair": job.chair,
            "label": job.label(),
            "agent": job.agent,
            "account": job.account.as_deref().unwrap_or(&job.agent),
            "provisional": true,
            "status": job.status,
            "phase": job.phase(),
            "base": provisional.base,
            "commit": provisional.commit,
            "at": provisional.at,
            "note": PROVISIONAL_NOTE,
            "text": read("provisional.md")?,
            "diff": read("provisional.diff")?,
        });
        if !job.warnings.is_empty() {
            result["warnings"] = json!(job.warnings);
        }
        Ok(Some(result))
    }

    /// The workspace paths the job's call declared (`paths` or its plan task's), used to
    /// scope the worktree auto-commit. Empty when the job record is gone or declares none.
    pub(crate) fn declared_paths(&self, id: &str) -> Vec<String> {
        self.read(id).map(|job| job.paths).unwrap_or_default()
    }

    /// Adds a line to the job's workspace changes, so a job whose only output is a file Git
    /// does not track still counts as having changed files.
    pub(crate) fn add_changes(&self, id: &str, line: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        let changes = job.changes.get_or_insert_default();
        if !changes.is_empty() {
            changes.push('\n');
        }
        changes.push_str(line);
        self.save(&job)
    }

    pub(crate) fn record_workspace_warning(&self, id: &str, warning: Option<String>) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        job.workspace_warning = warning;
        self.save(&job)
    }

    pub fn append_warning(&self, id: &str, warning: String) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if !job.warnings.contains(&warning) {
            job.warnings.push(warning);
            self.save(&job)?;
        }
        Ok(())
    }

    pub(crate) fn record_fresh_session(&self, id: &str, fresh: FreshSession) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        job.fresh_session = Some(fresh);
        self.save(&job)
    }

    pub(crate) fn previous_task(&self, id: &str, session: &str) -> Result<String> {
        let Some(job) = self.scanned(id) else {
            return Ok("Previous task and reply are unavailable.".into());
        };
        let same_session = job.session.as_deref() == Some(session);
        let reply = if same_session {
            match fs::read_to_string(self.path(id, "md")?) {
                Ok(text) => Some(text),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        let short = |value: &str| {
            let mut chars = value.chars();
            let mut excerpt: String = chars.by_ref().take(1_500).collect();
            if chars.next().is_some() {
                excerpt.push('…');
            }
            excerpt
        };
        let mut text = format!(
            "Previous task\n{}\n\nPrevious final reply\n{}",
            short(&job.task),
            short(reply.as_deref().unwrap_or("No final reply was recorded."))
        );
        if same_session && let Some(changes) = job.changes {
            text.push_str(&format!("\n\nWorkspace changes\n{}", short(&changes)));
        }
        Ok(text)
    }

    pub fn attempt(&self, id: &str, adapter: &str, config: &Config) -> Result<Option<usize>> {
        self.attempt_with(id, adapter, config, &user_caps())
    }

    fn attempt_with(
        &self,
        id: &str,
        adapter: &str,
        config: &Config,
        caps: &BTreeMap<String, usize>,
    ) -> Result<Option<usize>> {
        let lock = self.lock()?;
        let mut job = self.read(id)?;
        ensure!(job.status == Status::Running, "job cancelled");
        let model = config.effective_model(adapter);
        let agent = config.agent(adapter);
        // A fallback that keeps its chair reserves the new agent just like the scheduler does.
        let chairs = (job.agent != agent && caps.contains_key(agent))
            .then(registry::lock_chairs)
            .transpose()?;
        if job.agent != agent {
            let settings = Settings::load(self.0.parent().context("missing room")?)?;
            let mut active = 0;
            let mut waiting = false;
            for mut other in self
                .records()?
                .into_iter()
                .filter(|other| other.agent == agent)
            {
                self.refresh(&mut other)?;
                active += usize::from(other.occupies_chair());
                waiting |= other.status == Status::Queued;
            }
            if waiting
                || !self.agent_available_with(agent, active, job.continues, &settings, caps)?
            {
                job.end_conversation();
                if let Some(chair) = job.chair.take() {
                    job.vacated_chairs.insert(chair, job.started);
                }
                job.status = Status::Queued;
                job.uncapped = true;
                job.started = Utc::now();
            }
        }
        let account = config.account_name(adapter);
        let config_dir = config.account_dir(adapter);
        if job.agent != agent
            || job.account.as_deref() != Some(account)
            || job.config_dir != config_dir
            || job
                .worker
                .as_ref()
                .and_then(|worker| worker.login.as_deref())
                != config.worker_login()
        {
            job.session = None;
            job.session_at = None;
        }
        job.agent = agent.into();
        job.phase = None;
        job.account = Some(account.to_owned());
        job.config_dir = config_dir;
        job.role = config.role.clone().map(crate::roles::canonical_owned);
        job.model = model;
        job.effort = config.effort;
        job.worker = used_worker(config);
        job.estimate = config.estimate;
        job.timeout_seconds = Some(config.timeout.as_secs_f64());
        job.hard_timeout_seconds = Some(config.hard_timeout.as_secs_f64());
        self.save(&job)?;
        drop(chairs);
        drop(lock);
        if job.status == Status::Queued {
            self.await_chair(id)?;
            job = self.read(id)?;
        }
        update_cli(|cli| *cli = CliProgress::default());
        Ok(job.chair)
    }

    /// Records why roomia stopped the job at a limit and where its work was saved (C13). The
    /// job's chain and depth go into the work record, with its last progress line.
    pub(crate) fn record_stop(
        &self,
        id: &str,
        stop: Stop,
        mut work: Option<SavedWork>,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if let Some(work) = work.as_mut() {
            work.chain.clone_from(&job.chain);
            work.depth = job.chain.len() + 1;
            if work.last_progress.is_none() {
                work.last_progress = self
                    .path(id, "log")
                    .ok()
                    .and_then(|log| progress_tail(&log, 64 * 1024))
                    .map(|line| events::first_line(&line, 160));
            }
        }
        let at = stop.at;
        job.stop = Some(stop);
        job.work = work;
        job.stages.record_agent_finished(at);
        self.save(&job)
    }

    /// The log file of the job `selector` names, the one the app's "Open log" opens.
    pub fn log_file(&self, selector: &str) -> Result<PathBuf> {
        let id = self.resolve_job_id(selector)?;
        let path = self.path(&id, "log")?;
        ensure!(
            fs::symlink_metadata(&path).is_ok_and(|file| file.is_file()),
            "job {id} has no log"
        );
        Ok(path)
    }

    /// The full job ID for a chair (`3X`), `id ID`, a bare ID or an ID prefix.
    pub fn resolve_job_id(&self, selector: &str) -> Result<String> {
        self.resolve(selector)
            .or_else(|_| self.resolve_id(selector))
    }

    /// Whether roomia recorded a stop at a limit for the job.
    pub(crate) fn stopped_at_limit(&self, id: &str) -> bool {
        self.read(id).is_ok_and(|job| job.stop.is_some())
    }

    /// Where a `from_saved` call starts: the saved commit of `selector`'s job. Refused, before
    /// any spend, when the job has no saved work or its branch is gone.
    pub fn saved_start(&self, room: &Room, selector: &str) -> Result<SavedStart> {
        let id = self
            .resolve(selector)
            .or_else(|_| self.resolve_id(selector))
            .with_context(|| format!("job {selector} has no saved work"))?;
        let mut job = self.read(&id)?;
        if job.work.as_ref().is_none_or(|work| work.commit.is_none()) && job.send_back_stopped() {
            job = self
                .save_reviewed_work(room, &id)
                .with_context(|| format!("job {id} has no saved work"))?;
        }
        let saved = job.work.as_ref().and_then(|work| {
            let commit = work.commit.clone()?;
            crate::workspace::saved_branch_at(room, &id, &commit).then(|| SavedStart {
                job: id.clone(),
                commit,
                base: work.base.clone(),
                parents: job.parents.clone(),
            })
        });
        saved.with_context(|| format!("job {id} has no saved work"))
    }

    /// Saves the commit the leader reviewed as the work of a job whose send-back timed out,
    /// failed or was cancelled (#379). Done when `from_saved` first asks, so every way a
    /// revision can end is covered.
    fn save_reviewed_work(&self, room: &Room, id: &str) -> Result<Job> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.work.as_ref().is_some_and(|work| work.commit.is_some()) || !job.send_back_stopped() {
            return Ok(job);
        }
        let review = job.reviews.last().context("missing review request")?;
        let saved = crate::workspace::Worktree::load(room, id)?.save_review(
            room,
            &review.base,
            &review.commit,
        )?;
        // A stop at a limit may have recorded work without a commit: keep its other facts.
        let stopped = job.work.take().unwrap_or_default();
        job.work = Some(SavedWork {
            branch: saved.branch,
            commit: saved.commit,
            base: saved.base,
            patch: saved.patch,
            worktree: saved.worktree,
            files: saved.files,
            diff_stat: saved.diff_stat,
            ..stopped
        });
        self.save(&job)?;
        Ok(job)
    }

    /// Records that the job's checkout starts from the saved work of `parent` (`from_saved`):
    /// its chain is the parent's chain plus the parent.
    pub(crate) fn record_from_saved(&self, id: &str, parent: &str) -> Result<SavedWork> {
        let _lock = self.lock()?;
        let parent_job = self.read(parent)?;
        let work = parent_job
            .work
            .clone()
            .with_context(|| format!("job {parent} has no saved work"))?;
        let mut job = self.read(id)?;
        job.from_saved = Some(parent.to_owned());
        job.chain = parent_job.chain.clone();
        job.chain.push(parent.to_owned());
        self.save(&job)?;
        Ok(work)
    }

    /// The commits job `id` starts from besides the room branch: those of the pending jobs that
    /// changed a file it declared it writes, oldest first (#350).
    pub(crate) fn pin_parents(&self, room: &Room, id: &str) -> Result<Vec<Parent>> {
        let new = self.read(id)?;
        let mut pending = self.records_cached()?;
        let now = Utc::now();
        for job in &mut pending {
            project(job, &self.0, now);
        }
        pending.retain(|job| job.id != id && job.seals_pending_work());
        pending.sort_unstable_by(|left, right| {
            (left.stages.called.unwrap_or(left.started), &left.id)
                .cmp(&(right.stages.called.unwrap_or(right.started), &right.id))
        });
        let pending: Vec<String> = pending.into_iter().map(|job| job.id).collect();
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        crate::workspace::pin_parents(room, &pending, &new.paths, new.access.as_ref())
    }

    /// Job `id` writes the room checkout after all, so it keeps the file wait (#350).
    pub(crate) fn record_shared_checkout(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.isolated {
            job.isolated = false;
            self.save(&job)?;
        }
        Ok(())
    }

    /// Records the pending jobs whose commits the checkout of job `id` started from (#350).
    pub(crate) fn record_parents(&self, id: &str, parents: &[Parent]) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.parents != parents {
            job.parents = parents.to_vec();
            self.save(&job)?;
        }
        Ok(())
    }

    /// Shows why a sealed job waits for one of its parents as its phase, or with `None` that the
    /// wait is over. The job is not in the merge queue meanwhile, so no stage is recorded.
    pub(crate) fn set_parent_wait(&self, id: &str, reason: Option<&str>) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.status != Status::Merging || job.parent_wait.as_deref() == reason {
            return Ok(());
        }
        job.phase = Some(reason.unwrap_or("queued").into());
        job.parent_wait = reason.map(str::to_owned);
        self.save(&job)
    }

    /// Where a parent whose pinned commit is not on the room branch stands.
    pub(crate) fn parent_state(&self, parent: &Parent) -> ParentState {
        let ended = |why| ParentState::Ended { why, landed: None };
        let Ok(job) = self.projected(&parent.job, Utc::now()) else {
            let gone = self
                .path(&parent.job, "json")
                .is_ok_and(|path| matches!(path.try_exists(), Ok(false)));
            return if gone {
                ended("its record is gone")
            } else {
                ParentState::Open("its record cannot be read")
            };
        };
        if job.review_rejected() && !job.merge_landed() {
            return ended("the leader rejected it");
        }
        if job.merge_landed() {
            return ParentState::Ended {
                why: "it was closed without landing",
                landed: job.landing_commit(),
            };
        }
        match job.status {
            Status::Review => ParentState::Open("it waits for leader review"),
            Status::Merging if job.parent_wait.is_some() => {
                ParentState::Open("it waits for a job it started from")
            }
            Status::Merging => ParentState::Open("it is in the merge queue"),
            Status::Queued | Status::Running | Status::Waiting | Status::Handoff => {
                ParentState::Open("its agent is changing it")
            }
            Status::Blocked if job.dismissed.is_none() => ParentState::Open("it is blocked"),
            _ if job.error.as_deref() == Some(CANCELLED_ERROR) => ended("it was cancelled"),
            _ if job.dismissed.is_some() => ended("the leader dismissed it"),
            _ => ended("it ended without landing"),
        }
    }

    /// A continued job (`continue: ID`) whose earlier job has saved work it does not start
    /// from: the fact line that says so, so the clean checkout is never silent.
    pub(crate) fn unused_saved_work(&self, parent: &str) -> Option<String> {
        let job = self.read(parent).ok()?;
        let branch = job.work.as_ref()?.branch.clone()?;
        Some(format!(
            "Your checkout starts from a clean checkout; job {parent} has saved work on {branch}."
        ))
    }

    /// Notes that the adapter saw the turn's shell commands, and keeps the ones outside the
    /// job's `expected_shell` (#247). Only a job with a list is compared; record only, never a
    /// refusal.
    pub(crate) fn record_shell_commands(&self, id: &str, ran: &[String]) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        job.shell_seen = true;
        if let Some(found) = crate::expected_shell::deviations(&job.expected_shell, ran)
            .filter(|_| !job.expected_shell.is_empty())
        {
            match &mut job.shell_deviations {
                Some(existing) => existing.merge(found),
                None => job.shell_deviations = Some(found),
            }
        }
        self.save(&job)
    }

    pub(crate) fn record_limit_hit(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        job.limit_hit = true;
        self.save(&job)
    }

    fn create_runner_lock(&self, id: &str) -> Result<()> {
        roomia_platform::fs::write_private(&self.path(id, "run")?, RUNNER_LOCK_FORMAT)
            .context("could not create the runner lock")
    }

    /// Marks the runner as alive until the returned file is dropped (or the process exits).
    #[cfg(target_os = "linux")]
    fn hold_runner_lock(&self, id: &str) -> Result<File> {
        use nix::{
            errno::Errno,
            fcntl::{FcntlArg, fcntl},
        };

        let file = roomia_platform::fs::open_private_append(&self.path(id, "run")?, true)?;
        match fcntl(&file, FcntlArg::F_OFD_SETLK(&runner_lock_request())) {
            Ok(_) => Ok(file),
            Err(Errno::EACCES | Errno::EAGAIN) => bail!("job {id} already has a runner"),
            Err(error) => Err(error.into()),
        }
    }

    /// Elsewhere an advisory lock on the same file marks the runner alive.
    #[cfg(not(target_os = "linux"))]
    fn hold_runner_lock(&self, id: &str) -> Result<File> {
        let file = roomia_platform::fs::create_private(
            OpenOptions::new().create(true).read(true).append(true),
        )
        .open(self.path(id, "run")?)?;
        match file.try_lock_file() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => bail!("job {id} already has a runner"),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn refresh(&self, job: &mut Job) -> Result<()> {
        self.refresh_at(job, Utc::now())
    }

    fn refresh_at(&self, job: &mut Job, now: DateTime<Utc>) -> Result<()> {
        let outside_before = job.landed_outside().is_some();
        if project(job, &self.0, now) {
            self.save(job)?;
            self.note_vault_completion(job);
            job.stale = false;
            if !outside_before
                && let Some(landing) = job.landed_outside()
                && let Some(room) = self.0.parent()
            {
                crate::landed_outside::note_minutes(room, &job.id, &landing);
            }
        }
        Ok(())
    }

    pub fn status(&self, id: Option<&str>) -> Result<Value> {
        self.status_with(id, DEFAULT_PROGRESS_CHARS, None)
    }

    pub fn poll_status(
        &self,
        id: Option<&str>,
        progress_chars: usize,
        polls: &mut JobPolls,
    ) -> Result<Value> {
        self.status_with(id, progress_chars, Some(polls))
    }

    fn status_with(
        &self,
        id: Option<&str>,
        progress_chars: usize,
        mut polls: Option<&mut JobPolls>,
    ) -> Result<Value> {
        let lock = self.lock()?;
        let Some(id) = id else {
            let jobs = self.listed()?;
            drop(lock);
            let jobs = jobs
                .iter()
                .map(|job| self.poll_view(job, progress_chars, polls.as_deref_mut()))
                .collect::<Result<Vec<_>>>()?;
            return Ok(json!({"jobs": jobs}));
        };
        let mut job = self.read(&self.resolve(id)?)?;
        self.refresh(&mut job)?;
        drop(lock);
        self.poll_view(&job, progress_chars, polls)
    }

    fn refreshed(&self) -> Result<Vec<Job>> {
        let mut jobs = self.records_cached()?;
        for job in &mut jobs {
            self.refresh_at(job, Utc::now())?;
        }
        Ok(jobs)
    }

    /// Persist completed handoffs and stale runner states under the jobs lock.
    pub fn reconcile(&self) -> Result<()> {
        let _lock = self.lock()?;
        self.refreshed()?;
        Ok(())
    }

    /// Read jobs and parked merges without taking the jobs lock or saving.
    pub(crate) fn snapshot(&self, now: DateTime<Utc>) -> Result<JobSnapshot> {
        let mut jobs = self.records_cached()?;
        for job in &mut jobs {
            project(job, &self.0, now);
        }
        // After the projection, so a parked job the branch already holds is not parked.
        let merges = Self::merges_from(&jobs);
        let (visible, unread, chair_results) = Self::snapshot_lists(jobs, now);
        Ok(JobSnapshot {
            visible,
            unread,
            chair_results,
            merges,
        })
    }

    /// The newest `limit` job records, projected like `snapshot` and sorted newest first (by
    /// start, then id). Records past the limit are dropped before projection, and `project` does
    /// not touch the start or id it sorts by.
    pub(crate) fn history_limited(&self, now: DateTime<Utc>, limit: usize) -> Result<Vec<Job>> {
        let mut jobs = self.records()?;
        jobs.sort_unstable_by(|a, b| b.started.cmp(&a.started).then_with(|| a.id.cmp(&b.id)));
        jobs.truncate(limit);
        for job in &mut jobs {
            project(job, &self.0, now);
        }
        Ok(jobs)
    }

    /// One job record, projected like `snapshot`, without taking the jobs lock.
    pub(crate) fn projected(&self, id: &str, now: DateTime<Utc>) -> Result<Job> {
        let mut job = self.read(id)?;
        project(&mut job, &self.0, now);
        Ok(job)
    }

    pub(crate) fn refresh_snapshot(&self) -> Result<(Vec<Job>, Vec<Job>, Vec<Job>)> {
        let _lock = self.lock()?;
        // Live reconciliation stamps each finish as it is found, as the job overview does.
        // A shared timestamp would tie simultaneous stale jobs and change result order.
        Ok(Self::snapshot_lists(self.refreshed()?, Utc::now()))
    }

    fn snapshot_lists(jobs: Vec<Job>, now: DateTime<Utc>) -> (Vec<Job>, Vec<Job>, Vec<Job>) {
        // An unread job can outlive its chair assignment.
        let unread = Self::unread_jobs(&jobs, now).into_iter().cloned().collect();
        let chair_results = Self::chair_results(&jobs);
        (Self::visible(jobs), unread, chair_results)
    }

    /// The most recently finished job of each chair number, by finish time, from the chair the
    /// record names. A held conversation job wins its chair while open; dismissing clears the
    /// card so a later job can show a new one.
    fn chair_results(jobs: &[Job]) -> Vec<Job> {
        let mut latest: BTreeMap<usize, &Job> = BTreeMap::new();
        let key = |job: &Job| {
            (
                job.holds_conversation_chair(),
                job.finished.unwrap_or(job.started),
                job.id.clone(),
            )
        };
        for job in jobs.iter().filter(|job| !job.status.pending()) {
            let Some(chair) = job.chair else { continue };
            let entry = latest.entry(chair).or_insert(job);
            if key(job) > key(entry) {
                *entry = job;
            }
        }
        latest
            .into_values()
            .filter(|job| job.dismissed.is_none() && job.chair_freed.is_none())
            .cloned()
            .collect()
    }

    pub(crate) fn view_job(
        &self,
        room: &Room,
        job: Job,
        names: &Names,
        options: &Options,
    ) -> JobView {
        let progress = if job.status == Status::Running && options.progress_bytes > 0 {
            self.path(&job.id, "log")
                .ok()
                .and_then(|path| progress_tail(&path, options.progress_bytes as u64))
        } else {
            None
        };
        JobView {
            label: job.label(),
            phase: job.phase().map(str::to_owned),
            task: Self::task_summary(&job),
            message: stopped_message(&job),
            checkout: if job.chair.is_some() && job.status.seated() {
                crate::workspace::job_checkout(room, &job.id)
            } else {
                None
            },
            unread: job.unread_at(options.now),
            chair_freed: job.chair_freed.is_some(),
            landed_outside: job.landed_outside(),
            access: job.access,
            file_wait: job.file_wait,
            parents: job.parents,
            conversation: job.conversation,
            prompt_parts: job
                .prompt_parts
                .map(|parts| parts.into_iter().map(PromptPartView::from).collect()),
            shell_deviations: job.shell_deviations.clone().filter(|found| found.count > 0),
            quota_attempts: job
                .quota_attempts
                .iter()
                .map(|attempt| attempt.view(names))
                .collect(),
            error: job.error,
            warnings: job.warnings,
            full_task: job.task,
            id: job.id,
            chair: job.chair,
            agent: job.agent,
            account: job.account.map(|id| names.show(&id).to_owned()),
            model: job.model,
            model_reason: job.model_reason,
            effort: job.effort,
            role: job.role,
            status: job.status,
            waiting_on: job.waiting_on,
            started: job.started,
            finished: job.finished,
            merge_started: job.merge_started,
            estimate_minutes: job.estimate,
            handoff: job.handoff,
            stale: job.stale,
            progress,
        }
    }

    fn listed(&self) -> Result<Vec<Job>> {
        Ok(Self::visible(self.refreshed()?))
    }

    fn visible(mut jobs: Vec<Job>) -> Vec<Job> {
        let assignments = Self::assignments(&jobs);
        let hidden: HashSet<_> = jobs
            .iter()
            .filter(|job| {
                !assignments.shows(&job.id, job.chair, job.status, job.handoff)
                    || (job.dismissed.is_some() && !job.status.pending())
            })
            .map(|job| job.id.clone())
            .collect();
        jobs.retain(|job| !hidden.contains(&job.id));
        jobs.sort_unstable_by_key(|job| {
            (
                job.status.display_order(),
                (job.status == Status::Queued).then_some(job.started),
                std::cmp::Reverse(job.finished.unwrap_or(job.started)),
            )
        });
        let mut handoffs = 0;
        jobs.retain(|job| {
            if job.handoff && !job.status.pending() {
                handoffs += 1;
                handoffs <= RECENT_HANDOFFS
            } else {
                true
            }
        });
        jobs
    }

    /// Free chairs of the room: its capacity minus the jobs that occupy a chair, counted
    /// as [`Jobs::schedule_with`] counts them.
    pub fn free_chairs(&self) -> Result<usize> {
        let _lock = self.lock()?;
        let room = self.0.parent().context("missing room")?;
        let capacity = RoomPolicy::load(room)?.chairs;
        let mut jobs = self.records()?;
        let mut busy = 0;
        for job in &mut jobs {
            self.refresh(job)?;
            busy += usize::from(job.occupies_chair());
        }
        Ok(capacity.saturating_sub(busy))
    }

    /// Labels of the jobs that hold a chair on `agent` now, other than the calling job.
    pub fn seated_for(&self, agent: &str) -> Result<Vec<String>> {
        let _lock = self.lock()?;
        let current = current_id();
        Ok(self
            .refreshed()?
            .iter()
            .filter(|job| job.agent == agent && job.status.seated())
            .filter(|job| current.as_deref() != Some(job.id.as_str()))
            .map(|job| format!("{} ({})", job.id, job.label()))
            .collect())
    }

    pub fn overview(&self) -> Result<Vec<Value>> {
        let _lock = self.lock()?;
        Ok(self.listed()?.iter().map(Self::overview_entry).collect())
    }

    /// The parked merges and the landings outside the queue of the room's jobs, read-only.
    pub(crate) fn merge_records(
        &self,
        now: DateTime<Utc>,
    ) -> Result<crate::merge_queue::MergeRecords> {
        let mut jobs = self.records_cached()?;
        for job in &mut jobs {
            project(job, &self.0, now);
        }
        Ok(Self::merges_from(&jobs))
    }

    /// Persist blocked jobs projected by the room's read-only snapshot. The queue itself
    /// records active entries when they reach the head of the queue.
    pub(crate) fn reconcile_outside(
        &self,
        landings: &[crate::merge_queue::OutsideMerge],
    ) -> Result<()> {
        let mut pending = landings.iter().filter(|entry| !entry.recorded).peekable();
        if pending.peek().is_none() {
            return Ok(());
        }
        let _lock = self.lock()?;
        for entry in pending {
            if let Ok(mut job) = self.read(&entry.id)
                && job.status == Status::Blocked
            {
                self.refresh(&mut job)?;
            }
        }
        Ok(())
    }

    /// `roomia merge ack` / MCP `merge_ack`: the leader has seen that job `id` landed outside
    /// the queue, so the app and `roomia status` stop listing it. Acknowledging twice keeps the
    /// first time and note.
    pub fn acknowledge_outside(&self, id: &str, note: &str) -> Result<Value> {
        self.acknowledge_fixed(id, note, None, |_| None)
    }

    /// [`Self::acknowledge_fixed`] with the hand-made diff read from the room workspace.
    pub fn acknowledge_hand_fix(&self, id: &str, note: &str, fixed: Option<&str>) -> Result<Value> {
        let workspace = self
            .0
            .parent()
            .and_then(|room| Room::open(room).ok())
            .map(|room| room.workspace());
        self.acknowledge_fixed(id, note, fixed, |landing| {
            crate::landed_outside::hand_diff(workspace.as_deref()?, landing)
        })
    }

    /// [`Self::acknowledge_outside`], and with `fixed` (`--job`) also closes that job as fixed by
    /// hand: the landing `id` must be a hand landing. The job's reply, which is its note in the
    /// project log, gets the leader's note and the hand-made diff from `diff_of` (a clear mark
    /// when it returns `None`); its merge state becomes `accepted`, its chair is freed and it is
    /// unread again, so it shows once in the finished list. An unknown, dismissed or already
    /// accepted job is an error and nothing changes. Closing a job twice changes nothing.
    pub fn acknowledge_fixed(
        &self,
        id: &str,
        note: &str,
        fixed: Option<&str>,
        diff_of: impl FnOnce(&crate::landed_outside::OutsideLanding) -> Option<String>,
    ) -> Result<Value> {
        use crate::landed_outside::{OutsideKind, hand_fix_note};
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.status == Status::Blocked {
            self.refresh(&mut job)?;
        }
        let mut target = match fixed {
            Some(fixed) if fixed != id => {
                let mut other = self
                    .read(fixed)
                    .with_context(|| format!("job {fixed} is unknown"))?;
                if other.status == Status::Blocked {
                    self.refresh(&mut other)?;
                }
                Some(other)
            }
            _ => None,
        };
        let closing = fixed.map(|_| target.as_ref().unwrap_or(&job));
        if closing.is_some_and(Job::hand_fixed) {
            let ack = job.outside_ack.clone();
            return Ok(
                json!({"id": job.id, "acknowledged": ack, "closed": fixed, "already": true}),
            );
        }
        let landing = job.landed_outside();
        ensure!(
            landing.is_some(),
            "job {id} did not land outside the merge queue; there is nothing to acknowledge"
        );
        if let (Some(fixed), Some(closing)) = (fixed, closing) {
            ensure!(
                landing.as_ref().and_then(|landing| landing.kind) == Some(OutsideKind::HandLanding),
                "job {id} did not land by hand (it is a bypass), so job {fixed} cannot be closed as fixed by hand"
            );
            ensure!(
                closing.dismissed.is_none(),
                "job {fixed} was dismissed; it cannot be closed as fixed by hand"
            );
            ensure!(
                !closing.status.pending(),
                "job {fixed} is still {}; wait for it to finish or cancel it first",
                format!("{:?}", closing.status).to_lowercase()
            );
            ensure!(
                !(closing.merge_landed() && closing.landed_outside().is_none()),
                "job {fixed} is already accepted"
            );
        }
        let ack = job
            .outside_ack
            .get_or_insert_with(|| crate::landed_outside::Acknowledgement {
                at: Utc::now().to_rfc3339(),
                note: note.trim().to_owned(),
            })
            .clone();
        let Some((fixed, landing)) = fixed.zip(landing) else {
            self.save(&job)?;
            return Ok(json!({"id": job.id, "acknowledged": ack}));
        };
        let text = hand_fix_note(note, &landing, diff_of(&landing).as_deref());
        if target.is_some() {
            self.save(&job)?;
        }
        let closed = target.as_mut().unwrap_or(&mut job);
        self.close_by_hand(closed, &landing, &text)?;
        self.save(closed)?;
        self.note_completion_facts(closed, None);
        self.note_vault_completion(closed);
        Ok(json!({"id": id, "acknowledged": ack, "closed": fixed}))
    }

    /// Closes `job` as accepted after the leader fixed it by hand: `text` joins its reply, its
    /// merge outcome is `accepted`, it frees its chair and shows once more as an unread result.
    fn close_by_hand(
        &self,
        job: &mut Job,
        landing: &crate::landed_outside::OutsideLanding,
        text: &str,
    ) -> Result<()> {
        let reply_path = self.path(&job.id, "md")?;
        let reply = fs::read_to_string(&reply_path).unwrap_or_default();
        if !reply.contains(crate::landed_outside::HAND_FIX_HEADING) {
            let text = format!("{}\n\n{text}\n", reply.trim_end());
            atomic_write_private(&reply_path, text.trim_start().as_bytes())?;
        }
        let head = job
            .merge
            .as_ref()
            .and_then(|merge| merge["head"].as_str())
            .map(str::to_owned);
        job.merge = Some(
            MergeOutcome {
                state: MergeState::Accepted,
                reason: Some(format!(
                    "{}: {}",
                    crate::landed_outside::HAND_FIX_MARK,
                    landing.line()
                )),
                head,
                to: landing.commit_known.then(|| landing.commit.clone()),
                ..MergeOutcome::default()
            }
            .to_value(),
        );
        job.status = Status::Done;
        job.error = None;
        job.plan = None;
        job.phase = None;
        job.stale = false;
        let ended = *job.finished.get_or_insert_with(Utc::now);
        job.stages.record_ended(ended);
        job.seen_at = None;
        job.end_conversation();
        if let Some(chair) = job.chair.take() {
            job.vacated_chairs.insert(chair, job.started);
        }
        Ok(())
    }

    /// The job's last merge outcome, as recorded.
    pub(crate) fn merge_value(&self, id: &str) -> Option<Value> {
        self.read(id).ok()?.merge
    }

    /// Whether a live process other than the given one merges the job now: a retry took the
    /// merge over from a process that died.
    pub(crate) fn merge_taken_over(&self, id: &str, pid: u32, birth: Option<u64>) -> bool {
        self.read(id).is_ok_and(|job| {
            job.status == Status::Merging
                && (job.pid, job.birth) != (pid, birth)
                && same_process(job.pid, job.birth_here())
        })
    }

    /// The recorded outcome of a job that is done because its work landed.
    pub(crate) fn finished_landing(&self, id: &str) -> Option<MergeOutcome> {
        let job = self.read(id).ok()?;
        if job.status != Status::Done || !job.merge_landed() {
            return None;
        }
        serde_json::from_value(job.merge?).ok()
    }

    /// The recorded outcome of a job whose work landed, also before its own process has marked
    /// the job done.
    pub(crate) fn recorded_landing(&self, id: &str) -> Option<MergeOutcome> {
        let job = self.read(id).ok()?;
        if !job.merge_landed() {
            return None;
        }
        serde_json::from_value(job.merge?).ok()
    }

    /// Whether the job may only merge alone, see [`Job::merge_alone`]. So may one without a
    /// record, which cannot say whether it needs a review.
    pub(crate) fn merges_alone(&self, id: &str) -> bool {
        self.read(id).map_or(true, |job| job.merge_alone)
    }

    /// Keeps the job out of every later merge batch.
    pub(crate) fn merge_alone(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if !job.merge_alone {
            job.merge_alone = true;
            self.save(&job)?;
        }
        Ok(())
    }

    /// Whether the sealed job still has to wait for the leader before it may land. Changes
    /// nothing, unlike [`Jobs::request_merge_review`].
    pub(crate) fn needs_merge_review(&self, id: &str, pending: &PendingMerge) -> Result<bool> {
        let _lock = self.lock()?;
        let job = self.read(id)?;
        Ok(job.status == Status::Review || self.review_reason(&job, pending, None)?.is_some())
    }

    fn merges_from(jobs: &[Job]) -> crate::merge_queue::MergeRecords {
        let mut outside: Vec<_> = jobs
            .iter()
            .filter_map(|job| {
                let mut landing = job.landed_outside()?;
                if job.outside_ack.is_some() {
                    landing.acknowledged.clone_from(&job.outside_ack);
                }
                landing.settle();
                Some((job, landing))
            })
            .collect();
        outside.sort_unstable_by_key(|(job, _)| (std::cmp::Reverse(job.finished), &job.id));
        crate::merge_queue::MergeRecords {
            parked: Self::parked_from(jobs),
            jobs: jobs.len(),
            outside: outside
                .into_iter()
                .map(|(job, landing)| crate::merge_queue::OutsideMerge {
                    id: job.id.clone(),
                    head: job
                        .merge
                        .as_ref()
                        .and_then(|merge| merge["head"].as_str())
                        .map(str::to_owned),
                    outside: landing,
                    recorded: !job.stale,
                })
                .collect(),
        }
    }

    fn parked_from(jobs: &[Job]) -> Vec<crate::merge_queue::ParkedMerge> {
        let mut parked: Vec<_> = jobs
            .iter()
            .filter_map(|job| {
                let merge = job.merge.as_ref()?;
                (job.status == Status::Blocked && merge["state"] == "parked")
                    .then_some((job, merge))
            })
            .collect();
        parked.sort_unstable_by_key(|(job, _)| (std::cmp::Reverse(job.finished), &job.id));
        parked
            .into_iter()
            .map(|(job, merge)| crate::merge_queue::ParkedMerge {
                id: job.id.clone(),
                reason: merge["reason"].clone(),
                head: merge["head"].as_str().map(str::to_owned),
            })
            .collect()
    }

    /// Runs `act` under the jobs lock when job `id` is not running, queued or merging, so no
    /// merge retry can claim its checkout meanwhile. A job with no record counts as idle.
    pub(crate) fn while_idle<T>(&self, id: &str, act: impl FnOnce() -> Result<T>) -> Result<T> {
        let _lock = self.lock()?;
        match self.read(id) {
            Ok(mut job) => {
                self.refresh(&mut job)?;
                ensure!(
                    !job.status.pending(),
                    "job {id} is still {}; wait for it to finish or cancel it first",
                    format!("{:?}", job.status).to_lowercase()
                );
            }
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
        act()
    }

    /// Runs `act` under the jobs lock when job `id` can no longer return to its session
    /// ([`Job::session_ended`]; a job with no record has none), or ended more than
    /// `retention_days` days before `now` without being queued or running (0: never). Otherwise
    /// returns why not.
    pub(crate) fn when_session_ended_or_old<T>(
        &self,
        id: &str,
        retention_days: u32,
        now: DateTime<Utc>,
        act: impl FnOnce() -> Result<T>,
    ) -> Result<Result<T, String>> {
        let _lock = self.lock()?;
        match self.read(id) {
            Ok(job) if !job.session_ended() && !job.ended_before_retention(retention_days, now) => {
                return Ok(Err(format!(
                    "job {id} is {} and may still return to its checkout",
                    format!("{:?}", job.status).to_lowercase()
                )));
            }
            Ok(_) => {}
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
        act().map(Ok)
    }

    pub(crate) fn can_clean_worktree(&self, id: &str) -> Result<bool> {
        match self.read(id) {
            Ok(job) => Ok(job.status == Status::Done && job.merge_landed()),
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    fn overview_entry(job: &Job) -> Value {
        let mut entry = json!({
            "id": job.id, "chair": job.chair, "label": job.label(),
            "agent": job.agent, "status": job.status, "waiting_on": job.waiting_on,
            "task": Self::task_summary(job),
        });
        if let Some(phase) = job.phase() {
            entry["phase"] = phase.into();
        }
        // C13: the ask of a job stopped at a limit is listed in full.
        if let Some(message) = stopped_message(job) {
            entry["message"] = message.into();
        }
        if let Some(reason) = &job.outside_plan_reason {
            entry["reason"] = reason.as_str().into();
        }
        if let Some(conversation) = job.conversation {
            entry["conversation"] = json!(conversation);
        }
        if !job.parents.is_empty() {
            entry["parents"] = json!(job.parents);
        }
        if job.review_tags().auto_cleared {
            entry["auto_review"] = "cleared by a model, not reviewed by a person".into();
        } else if let Some(auto) = job.waiting_auto_review() {
            entry["auto_review"] = if auto.cleared {
                "automatic reviewer: no problem found".into()
            } else {
                format!("automatic reviewer escalated: {}", auto.reason).into()
            };
        }
        entry
    }

    fn task_summary(job: &Job) -> String {
        job.task
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(100)
            .collect()
    }

    fn unread_jobs(jobs: &[Job], now: DateTime<Utc>) -> Vec<&Job> {
        let mut unread: Vec<_> = jobs.iter().filter(|job| job.unread_at(now)).collect();
        unread.sort_unstable_by_key(|job| (std::cmp::Reverse(job.finished), &job.id));
        unread
    }

    /// The unread lock a submission would meet, checked without starting anything (`dry_run`).
    pub fn check_unread_lock(&self, max_unread: Option<usize>) -> Result<()> {
        let _lock = self.lock()?;
        self.check_unread(max_unread)
    }

    /// Called with the jobs lock held, before reserving a job ID.
    fn check_unread(&self, max_unread: Option<usize>) -> Result<()> {
        let Some(max_unread) = max_unread else {
            return Ok(());
        };
        let jobs = self.refreshed()?;
        let unread = Self::unread_jobs(&jobs, Utc::now());
        if unread.len() > max_unread {
            let first = unread[0];
            let ids = unread
                .iter()
                .map(|job| job.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "Finished jobs are unread ({ids}). Read {} first with `job_result` (id: \"id {}\"): {} ({})",
                first.id,
                first.id,
                Self::task_summary(first),
                first.label(),
            );
        }
        Ok(())
    }

    pub fn overview_with_unread(&self) -> Result<(Vec<Value>, Vec<Value>)> {
        let _lock = self.lock()?;
        let jobs = self.refreshed()?;
        let unread = Self::unread_jobs(&jobs, Utc::now())
            .into_iter()
            .take(10)
            .map(Self::overview_entry)
            .collect();
        let active = Self::visible(jobs)
            .iter()
            .filter(|job| job.status.pending() || job.holds_conversation_chair())
            .map(Self::overview_entry)
            .collect();
        Ok((active, unread))
    }

    fn poll_view(
        &self,
        job: &Job,
        progress_chars: usize,
        polls: Option<&mut JobPolls>,
    ) -> Result<Value> {
        if let Some(polls) = polls {
            if job.status == Status::Running {
                let log = fs::metadata(self.path(&job.id, "log")?)
                    .ok()
                    .map(|log| (log.len(), log.modified().ok()));
                let current = PollSnapshot {
                    log,
                    agent: job.agent.clone(),
                    chair: job.chair,
                    progress_chars,
                };
                if polls.0.get(&job.id) == Some(&current) {
                    let seconds = (Utc::now() - job.started).num_seconds().max(0);
                    let elapsed = if seconds >= 60 {
                        format!("{}m", seconds / 60)
                    } else {
                        format!("{seconds}s")
                    };
                    let message = match job.chair {
                        Some(chair) => format!("chair {chair} running {elapsed}, no new output"),
                        None => format!("running {elapsed}, no new output"),
                    };
                    return Ok(
                        json!({"id": job.id, "chair": job.chair, "label": job.label(), "status": job.status, "message": message}),
                    );
                }
                let view = self.view(job, progress_chars)?;
                polls.0.insert(job.id.clone(), current);
                return Ok(view);
            }
            polls.0.remove(&job.id);
        }
        self.view(job, progress_chars)
    }

    pub fn wait(&self, prefix: &str, timeout: Option<Duration>) -> Result<Value> {
        let started = Instant::now();
        let wait = self.begin_wait([prefix])?;
        let mut jobs = self.wait_jobs(
            &wait,
            timeout,
            Duration::from_millis(50),
            || false,
            |jobs| jobs.iter().any(|job| job.status.result_ready()),
        )?;
        let job = jobs.pop().context("missing job")?;
        ensure!(
            job.status.result_ready(),
            "timed out waiting for {} after {:.3}s (job is still pending)",
            job.label(),
            started.elapsed().as_secs_f64()
        );
        self.result(&format!("id {}", job.id))
    }

    /// Wait for one job's result or review request without marking its result read,
    /// so the leader still receives it through `job_result`. Returns a compact status.
    pub fn wait_finish(&self, prefix: &str, timeout: Option<Duration>) -> Result<Value> {
        self.wait_compact(prefix, timeout, false)
    }

    /// Like [`Jobs::wait_finish`], but also returns once the provisional result can be read;
    /// the reply then has `provisional: true`.
    pub fn wait_provisional(&self, prefix: &str, timeout: Option<Duration>) -> Result<Value> {
        self.wait_compact(prefix, timeout, true)
    }

    fn wait_compact(&self, prefix: &str, timeout: Option<Duration>, early: bool) -> Result<Value> {
        let ready = |job: &Job| {
            job.status.result_ready() || (early && job.readable_provisional().is_some())
        };
        let started = Instant::now();
        let wait = self.begin_wait([prefix])?;
        let mut jobs = self.wait_jobs(
            &wait,
            timeout,
            Duration::from_millis(50),
            || false,
            |jobs| jobs.iter().any(ready),
        )?;
        let job = jobs.pop().context("missing job")?;
        ensure!(
            ready(&job),
            "timed out waiting for {} after {:.3}s (job is still pending)",
            job.label(),
            started.elapsed().as_secs_f64()
        );
        let label = job.label();
        let mut reply = json!({
            "id": job.id,
            "chair": job.chair,
            "label": label,
            "agent": job.agent,
            "status": job.status,
            "finished": job.finished,
            "seen_at": job.seen_at,
            "error": job.error,
        });
        if !job.status.result_ready() {
            reply["provisional"] = true.into();
        }
        Ok(reply)
    }

    /// Wait for several jobs: until the first one finishes, or with `all` until every one has.
    /// Returns the results of the finished jobs and the IDs still pending. A timeout is an error.
    pub fn wait_many(
        &self,
        selectors: &[&str],
        all: bool,
        timeout: Option<Duration>,
    ) -> Result<Value> {
        let started = Instant::now();
        let wait = self.begin_wait(selectors.iter().copied())?;
        let jobs = self.wait_jobs(
            &wait,
            timeout,
            Duration::from_millis(50),
            || false,
            |jobs| {
                let mut finished = jobs.iter().map(|job| job.status.result_ready());
                if all {
                    finished.all(|done| done)
                } else {
                    finished.any(|done| done)
                }
            },
        )?;
        let (pending, done): (Vec<_>, Vec<_>) =
            jobs.into_iter().partition(|job| !job.status.result_ready());
        ensure!(
            pending.is_empty() || (!all && !done.is_empty()),
            "timed out waiting for {} after {:.3}s (still pending)",
            pending
                .iter()
                .map(Job::label)
                .collect::<Vec<_>>()
                .join(", "),
            started.elapsed().as_secs_f64()
        );
        let finished = done
            .iter()
            .map(|job| Ok(json!({"id": job.id, "result": self.result(&format!("id {}", job.id))?})))
            .collect::<Result<Vec<_>>>()?;
        let pending: Vec<_> = pending.iter().map(|job| job.id.as_str()).collect();
        Ok(json!({"finished": finished, "pending": pending}))
    }

    /// Follow stable IDs until an unread finish is ready, none are pending, or time runs out.
    /// Each entry carries whether the leader already saw that job's result.
    pub fn wait_any(
        &self,
        selectors: &[String],
        timeout: Duration,
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<(String, Status, bool)>> {
        let wait = self.begin_wait(selectors.iter().map(String::as_str))?;
        self.wait_for_any(&wait, timeout, cancelled)
    }

    /// Wait with a registration the caller can keep through delivery of the results.
    pub fn wait_for_any(
        &self,
        wait: &JobWait,
        timeout: Duration,
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<(String, Status, bool)>> {
        Ok(self
            .wait_jobs(
                wait,
                Some(timeout),
                Duration::from_millis(250),
                cancelled,
                |jobs| {
                    jobs.iter().all(|job| job.status.result_ready())
                        || jobs.iter().any(|job| {
                            job.status == Status::Review
                                || (job.status.result_ready() && job.seen_at.is_none())
                        })
                },
            )?
            .into_iter()
            .map(|job| (job.id, job.status, job.seen_at.is_some()))
            .collect())
    }

    fn wait_jobs(
        &self,
        wait: &JobWait,
        timeout: Option<Duration>,
        interval: Duration,
        cancelled: impl Fn() -> bool,
        ready: impl Fn(&[Job]) -> bool,
    ) -> Result<Vec<Job>> {
        let started = Instant::now();
        loop {
            ensure!(!cancelled(), "wait cancelled");
            let jobs = {
                let _lock = self.lock()?;
                wait.ids
                    .iter()
                    .map(|id| {
                        let mut job = self.read(id)?;
                        self.refresh(&mut job)?;
                        Ok(job)
                    })
                    .collect::<Result<Vec<_>>>()?
            };
            let sleep = timeout.map_or(interval, |timeout| {
                interval.min(timeout.saturating_sub(started.elapsed()))
            });
            if sleep.is_zero() || ready(&jobs) {
                return Ok(jobs);
            }
            thread::sleep(sleep);
        }
    }

    pub fn result(&self, id: &str) -> Result<Value> {
        self.read_result(id, None, false, true)
    }

    /// Recheck delivery under the jobs lock in case a concurrent request read the result.
    /// Does not mark the job seen: the caller confirms with `mark_selected_seen` once the reply
    /// is written.
    pub fn wait_result(&self, id: &str) -> Result<Option<Value>> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.seen_at.is_some() {
            return Ok(None);
        }
        self.read_job_result(&mut job, None, false, false).map(Some)
    }

    /// Mark the job a selector names as seen, after the reply that carried its result was
    /// written to the leader.
    pub fn mark_selected_seen(&self, selector: &str) -> Result<()> {
        if std::env::var_os("ROOMIA_ROLE").is_some() {
            return Ok(());
        }
        let _lock = self.lock()?;
        let id = self.resolve(selector)?;
        let mut job = self.read(&id)?;
        if !job.status.pending() && job.seen_at.is_none() {
            job.seen_at = Some(Utc::now());
            self.save(&job)?;
        }
        Ok(())
    }

    /// Mark finished jobs read once a reply has delivered them to the leader.
    pub fn mark_seen(&self, ids: &[String]) -> Result<()> {
        self.mark_seen_for(ids, std::env::var_os("ROOMIA_ROLE").is_none())
    }

    fn mark_seen_for(&self, ids: &[String], leader: bool) -> Result<()> {
        if !leader {
            return Ok(());
        }
        let _lock = self.lock()?;
        for id in ids {
            let mut job = self.read(id)?;
            if !job.status.pending() && job.seen_at.is_none() {
                job.seen_at = Some(Utc::now());
                self.save(&job)?;
            }
        }
        Ok(())
    }

    /// Mark finished jobs unread again, for a reply that was read but never delivered.
    pub fn unsee(&self, ids: &[String]) -> Result<()> {
        let _lock = self.lock()?;
        for id in ids {
            let mut job = self.read(id)?;
            if job.seen_at.take().is_some() {
                self.save(&job)?;
            }
        }
        Ok(())
    }

    /// Like `result`; a `note` from the leader is stored with the job's overrun, if it has one.
    pub fn result_with_note(&self, id: &str, note: Option<&str>) -> Result<Value> {
        self.read_result(id, note, true, true)
    }

    /// Like `result_with_note`, but leaves the job unread until `mark_selected_seen` confirms
    /// the reply was written. A job whose agent stopped but that has not landed gives its
    /// provisional result (`provisional: true`), which is never marked read.
    pub fn peek_result_with_note(&self, id: &str, note: Option<&str>) -> Result<Value> {
        self.read_result(id, note, true, false)
    }

    fn read_result(
        &self,
        id: &str,
        note: Option<&str>,
        report_failure: bool,
        mark: bool,
    ) -> Result<Value> {
        let _lock = self.lock()?;
        let id = self.resolve(id)?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
        // Only a peek gives it: `result` and `wait` promise the job's own result.
        if !mark && let Some(result) = self.provisional_result(&job)? {
            return Ok(result);
        }
        self.read_job_result(&mut job, note, report_failure, mark)
    }

    fn read_job_result(
        &self,
        job: &mut Job,
        note: Option<&str>,
        report_failure: bool,
        mark: bool,
    ) -> Result<Value> {
        let id = &job.id;
        let mut result = match job.status {
            Status::Done if job.handoff => Ok(json!({
                "agent": job.agent,
                "text": read_handoff_reply(&handoff_result(&self.0, id))?,
                "seconds": (job.finished.unwrap_or(job.started) - job.started).num_seconds(),
            })),
            Status::Done | Status::Blocked | Status::Review if job.result.is_some() => {
                let mut result = job.result.clone().context("missing job result")?;
                let path = self.path(id, "md")?;
                let text = fs::read_to_string(&path)
                    .with_context(|| format!("could not read {}", path.display()))?;
                if let Some(tests) = test_counts(&text) {
                    result["tests"] = tests.into();
                }
                result["text"] = text.into();
                if matches!(job.status, Status::Blocked | Status::Review) {
                    result["status"] = json!(job.status);
                    result["error"] = json!(job.error);
                    if !job.warnings.is_empty() {
                        result["warnings"] = json!(job.warnings);
                    }
                }
                if job.status == Status::Review {
                    let review = job.reviews.last().context("missing review request")?;
                    result["merge"] = json!({"state": "waiting_for_review", "head": review.commit});
                    result["warning"] = format!("Waiting for leader review. {REVIEW_HINT}").into();
                    if let Some(reason) = &job.review_reason {
                        result["review_reason"] = reason.as_str().into();
                    }
                    if let Some(result) = result.as_object_mut() {
                        result.remove("worktree_merge_blocked");
                    }
                }
                Ok(result)
            }
            Status::Done => bail!("missing job result"),
            Status::Queued => bail!("job is queued"),
            Status::Running => bail!("{} is still running", job.label()),
            Status::Waiting => bail!("{}", job.label()),
            Status::Handoff => bail!("handoff is still running"),
            Status::Merging => bail!("{} is waiting in the merge queue", job.label()),
            _ if report_failure => {
                let partial = self.path(id, "md")?;
                let log = self.path(id, "log")?;
                let mut result = json!({
                    "agent": job.agent,
                    "status": job.status,
                    "error": job.error.as_deref().unwrap_or("failed"),
                    "changes": job.changes,
                    "partial_reply": partial.is_file().then_some(partial),
                    "log": log.is_file().then_some(log),
                });
                if !job.warnings.is_empty() {
                    result["warnings"] = json!(job.warnings);
                }
                if let Some(fresh) = job.fresh_session {
                    result["fresh_session"] = json!(fresh);
                }
                if let Some(warning) = &job.workspace_warning {
                    result["workspace_warning"] = warning.clone().into();
                }
                if job.limit_hit {
                    result["limit_hit"] = true.into();
                }
                if job.partial_work {
                    result["partial_work"] = true.into();
                }
                if let Some(salvage) = self.salvage_offer(job) {
                    result["salvage"] = salvage;
                }
                add_stop_facts(&mut result, job);
                Ok(result)
            }
            Status::StoppedAtLimit if job.stop.is_some() => Err(anyhow::anyhow!(
                "{}",
                stopped_message(job).unwrap_or_default()
            )),
            _ => Err(anyhow::anyhow!(
                "{}: {}{}",
                job.label(),
                job.error.as_deref().unwrap_or("failed"),
                job.overrun
                    .as_ref()
                    .map_or_else(String::new, |overrun| format!(
                        "\n{}",
                        overrun_line(overrun)
                    ))
            )),
        };
        let mut dirty = false;
        let leader = std::env::var_os("ROOMIA_ROLE").is_none();
        if let Some(note) = note.map(str::trim).filter(|note| !note.is_empty())
            && let Some(overrun) = job.overrun.as_mut()
        {
            overrun["reason"]["note"] = note.chars().take(500).collect::<String>().into();
            dirty = true;
        }
        if mark && leader && job.seen_at.is_none() {
            job.seen_at = Some(Utc::now());
            dirty = true;
        }
        // The cost log is optional, including for failures that never started an adapter.
        if !job.handoff
            && let Some(comparison) = self.comparison(job, |_| true)
        {
            let line = comparison.summary();
            match &mut result {
                Ok(result) => result["cost_summary"] = line.into(),
                Err(error) => *error = anyhow::anyhow!("{error}\n{line}"),
            }
        }
        if dirty {
            self.save(job)?;
        }
        if let Ok(result) = &mut result {
            if let Some(deviations) = &job.shell_deviations {
                result["shell_deviations"] = json!(deviations);
            }
            if let Some(overrun) = &job.overrun {
                result["overrun"] = overrun.clone();
                result["overrun_note"] = overrun_line(overrun).into();
            }
            result["id"] = job.id.clone().into();
            result["chair"] = job.chair.into();
            result["label"] = job.label().into();
            if let Some(access) = &job.access {
                result["access"] = json!(access);
            }
            if let Some(reason) = &job.outside_plan_reason {
                result["reason"] = reason.as_str().into();
            }
            if let Some(worker) = job.worker.as_ref().and_then(WorkerCall::record) {
                result["worker"] = worker;
            }
            if result["account"].is_null() && !job.handoff {
                result["account"] = job.account.as_deref().unwrap_or(&job.agent).into();
            }
        }
        result
    }

    pub fn cancel(&self, id: &str) -> Result<Value> {
        self.cancel_for(id, std::env::var_os("ROOMIA_ROLE").is_none())
    }

    fn cancel_for(&self, id: &str, leader: bool) -> Result<Value> {
        let lock = self.lock()?;
        let id = self.resolve(id)?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
        if job.merge_landed() {
            bail!("{} already merged", job.label());
        }
        ensure!(
            job.status.pending() || job.holds_conversation_chair(),
            "{} is no longer running",
            job.label()
        );
        ensure!(
            job.status != Status::Review,
            "use job_review_reject or roomia merge reject"
        );
        if job.status == Status::Merging {
            self.ensure_not_landing(&id, "cancelled")?;
        }
        if job.status.seated() {
            ensure!(job.plan.is_some(), "only background jobs can be cancelled");
            interrupt(&job)?;
            job.stopping = true;
        }
        job.end_conversation_because("cancelled");
        let was_running = job.status == Status::Running;
        let now = Utc::now();
        job.stop_queue_clock(now);
        job.status = Status::Failed;
        self.restore_chair(&mut job);
        job.error = Some(CANCELLED_ERROR.into());
        job.mark_finished(now);
        job.stages.record_ended(now);
        job.plan = None;
        // The reply to the cancel is the leader's confirmation: nothing is left to read.
        if leader {
            job.seen_at = Some(Utc::now());
        }
        if was_running {
            self.note_overrun(&mut job);
        }
        self.save(&job)?;
        if !job.stopping {
            self.note_vault_completion(&mut job);
        }
        drop(lock);
        crate::workspace::build_cache::release_at(self.0.parent().unwrap_or(&self.0), &job.id);
        Ok(json!({
            "id": job.id,
            "chair": job.chair,
            "label": job.label(),
            "status": job.status,
            "error": job.error,
        }))
    }

    /// Refuses to cancel, close or dismiss a job the merge queue is landing. The Git command that
    /// moves the branch goes on when its process is killed, which frees the jobs lock. Call it
    /// under that lock: the queue marks a landing under it.
    fn ensure_not_landing(&self, id: &str, ended: &str) -> Result<()> {
        let room = Room::open(self.0.parent().context("missing room")?)?;
        ensure!(
            !merge_queue::is_landing(&room, id)?,
            "the merge queue is landing job {id}, or landed it and has not recorded that yet; \
             it cannot be {ended}. Check it again shortly, or run `roomia merge retry {id}`"
        );
        Ok(())
    }

    /// Updates the phase on the same job record that holds the merge outcome.
    pub(crate) fn set_phase(&self, id: &str, phase: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        let mut changed = false;
        if matches!(job.status, Status::Running | Status::Merging)
            && job.phase.as_deref() != Some(phase)
        {
            job.phase = Some(phase.into());
            changed = true;
        }
        if job.status == Status::Merging && job.stages.record_entered_merge_queue(Utc::now()) {
            changed = true;
        }
        if changed {
            self.save(&job)?;
        }
        Ok(())
    }

    /// Records that a merge gate test command of the job starts now; `admitted` says that
    /// admission let it, so its memory was granted.
    pub(crate) fn record_test_command_started(
        &self,
        id: &str,
        folder: &Path,
        command: &str,
        admitted: bool,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.status != Status::Merging {
            return Ok(());
        }
        let now = Utc::now();
        if admitted {
            job.stages.record_gate_memory_granted(now);
        }
        job.stages.test_commands.push(TestCommandTime {
            folder: folder.to_owned(),
            command: command.into(),
            started: now,
            finished: None,
        });
        self.save(&job)
    }

    /// Records that the merge gate test command started last as `command` in `folder` ended.
    pub(crate) fn record_test_command_finished(
        &self,
        id: &str,
        folder: &Path,
        command: &str,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        let Some(run) =
            job.stages.test_commands.iter_mut().rev().find(|run| {
                run.finished.is_none() && run.folder == folder && run.command == command
            })
        else {
            return Ok(());
        };
        run.finished = Some(Utc::now());
        self.save(&job)
    }

    /// Whether `job` may still wait for leader review, so it has not entered the merge queue
    /// yet. [`Jobs::review_reason`] decides once its commit is sealed.
    fn may_wait_for_review(&self, job: &Job, head: Option<&str>) -> bool {
        let approved = job.reviews.last().is_some_and(|review| {
            head.is_none_or(|head| review.commit == head)
                && review
                    .verdict
                    .as_ref()
                    .is_some_and(|verdict| verdict.action == ReviewAction::Approved)
        });
        if approved {
            return false;
        }
        !job.reviews.is_empty()
            || self
                .0
                .parent()
                .and_then(|room| RoomPolicy::load(room).ok())
                .is_some_and(|policy| {
                    policy.merge.review != ReviewMode::None || policy.merge.auto_review
                })
    }

    /// The one place that decides whether a sealed job waits for leader review before the merge
    /// queue, and why, in one short line: the room's review rule, then the automatic reviewer.
    fn review_reason(
        &self,
        job: &Job,
        pending: &PendingMerge,
        from: Option<&str>,
    ) -> Result<Option<String>> {
        let held = self.rule_reason(job, pending, from)?;
        self.with_auto_review(job, pending, from, held)
    }

    /// The room's review rule alone. `from` is the room head a conflict was resolved on;
    /// without it the job's changes are read from the one its checkout recorded
    /// ([`crate::workspace::Worktree::resolved_on`]), else from its starting commit.
    fn rule_reason(
        &self,
        job: &Job,
        pending: &PendingMerge,
        from: Option<&str>,
    ) -> Result<Option<String>> {
        let room = self.0.parent().context("missing room")?;
        let mode = RoomPolicy::load(room)?.merge.review;
        let worktree = &pending.worktree;
        let shown = |files: &[PathBuf]| {
            let names = files.iter().map(|file| file.display().to_string());
            first_few(names, files.len())
        };
        if let Some(review) = job.reviews.last() {
            let approved = review
                .verdict
                .as_ref()
                .is_some_and(|verdict| verdict.action == ReviewAction::Approved);
            if !approved {
                return Ok(Some(
                    "it already has a review, and a send-back stays in review".into(),
                ));
            }
            // The approved diff started at a room commit the branch lost since, so it left out
            // the room changes that would come back.
            if worktree.discarded(&review.base)? {
                return Ok(Some(RESTORES_DISCARDED.into()));
            }
            if review.commit == pending.head {
                return Ok(None);
            }
            // After a partial approval a fix round could bring the dropped work back inside
            // the declaration, so its commit is always reviewed.
            if mode == ReviewMode::Leader
                && review.dropped.is_none()
                && job.fix_head.as_ref() == Some(&pending.head)
            {
                let changed = worktree.paths_between(&review.commit, &pending.head)?;
                let mut outside = worktree.undeclared(&job.paths, changed);
                outside.extend(worktree.left_out_files(&job.paths)?);
                return Ok((!outside.is_empty()).then(|| {
                    format!(
                        "after the approval a fix round changed, outside the declaration: {}",
                        shown(&outside)
                    )
                }));
            }
            // The approval was for the patch on work that landed differently or not at all.
            if worktree.replayed_from(&review.base) {
                return Ok(Some(without_parents(worktree).unwrap_or_else(|| {
                    "after the approval its patch was replayed, because work it started from \
                     landed with other contents"
                        .into()
                })));
            }
            return Ok(Some("the commit changed after the approval".into()));
        }
        // In every mode: the job was written on work that never landed.
        if let Some(reason) = without_parents(worktree) {
            return Ok(Some(reason));
        }
        if mode == ReviewMode::None {
            return Ok(None);
        }
        // Also when the declaration covers the files: the job did not make those changes.
        if worktree.restores_discarded(&pending.head)? {
            return Ok(Some(RESTORES_DISCARDED.into()));
        }
        let resolved = worktree.resolved_on(&pending.head)?;
        let from = from.or(resolved).unwrap_or_else(|| worktree.review_base());
        let changed = worktree.paths_between(from, &pending.head)?;
        if mode == ReviewMode::Always {
            return Ok((!changed.is_empty()).then(|| "review is set to always".into()));
        }
        let left_out = worktree.left_out_files(&job.paths)?;
        if changed.is_empty() && left_out.is_empty() {
            return Ok(None);
        }
        if job.paths.is_empty() && job.access.as_ref().is_none_or(JobAccess::is_empty) {
            return Ok(Some("no declared files to compare its changes with".into()));
        }
        let mut outside = worktree.undeclared(&job.paths, changed);
        outside.extend(left_out);
        if !outside.is_empty() {
            return Ok(Some(format!(
                "changed outside the declaration: {}",
                shown(&outside)
            )));
        }
        if let Some(found) = job
            .shell_deviations
            .as_ref()
            .filter(|found| found.count > 0)
        {
            return Ok(Some(format!(
                "ran commands outside expected_shell: {}",
                first_few(found.commands.iter().cloned(), found.count)
            )));
        }
        // Only these two roles have no shell; a job without a recorded role may have had one.
        if matches!(job.role.as_deref(), Some("intern" | "junior")) {
            return Ok(None);
        }
        Ok(if job.shell_free.is_some() {
            Some("shell_free: roomia cannot tell what its shell ran".into())
        } else if job.expected_shell.is_empty() {
            Some("it had a shell and no expected_shell list to compare with".into())
        } else if !job.shell_seen {
            Some(format!(
                "it had a shell and roomia did not see its commands ({})",
                job.agent
            ))
        } else {
            None
        })
    }

    pub(crate) fn review_reason_of(&self, id: &str) -> Option<String> {
        self.read(id).ok()?.review_reason
    }

    /// Keeps the sealed commit of a fix round: after an approval, only what a fix round changed
    /// outside the declaration brings the job back to review.
    pub(crate) fn note_fix_head(&self, id: &str, head: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        job.fix_head = Some(head.into());
        self.save(&job)
    }

    /// Moves the job into the merge queue and frees its chair for queued jobs (#318).
    pub fn enter_merge(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        ensure!(
            job.status.seated() && !job.stopping,
            "{} is not running, so it cannot enter the merge queue",
            job.label()
        );
        let now = Utc::now();
        job.waiting_on = None;
        job.status = Status::Merging;
        job.phase = Some("queued".into());
        job.merge_started = Some(now);
        if !self.may_wait_for_review(&job, None) {
            job.stages.record_entered_merge_queue(now);
        }
        job.yield_chair();
        self.save(&job)
    }

    /// Counts a failed merge queue test run of the job and decides what follows (#350). Rounds
    /// that end are saved here with the job's `check` result; a round that starts is saved by
    /// [`Jobs::begin_fix`], so one that never got a chair does not count. A run that landed is
    /// counted by [`Jobs::record_queue_run`].
    pub(crate) fn after_queue_test(
        &self,
        id: &str,
        policy: &CheckPolicy,
        cannot_resume: Option<&str>,
        run: CheckRun,
    ) -> Result<(Next, Rounds)> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        let (next, rounds) = count_queue_test(&mut job, policy, cannot_resume, run);
        if matches!(next, Next::Ended(_)) {
            job.fix_rounds = Some(rounds.clone());
            self.save(&job)?;
        }
        Ok((next, rounds))
    }

    /// The `check` result saved on a job whose test run passed.
    pub(crate) fn passed_check(&self, id: &str) -> Option<GateOutcome> {
        let check = self.read(id).ok()?.result?.get("check")?.clone();
        serde_json::from_value::<GateOutcome>(check)
            .ok()
            .filter(|check| check.state == GateState::Passed)
    }

    /// Seats a job whose tests failed in the merge queue and sets it running again for a fix
    /// round (#350). It has already left the queue, so waiting for the chair holds up no other
    /// job, and neither the merge nor that wait counts as runtime.
    pub(crate) fn begin_fix(&self, id: &str, rounds: Rounds) -> Result<()> {
        self.take_chair(id, Status::Merging, |job| {
            // The attempt is discarded: its outcome leaves the record and the saved result.
            let discarded = MergeOutcome {
                state: MergeState::Accepted,
                ..MergeOutcome::default()
            };
            apply_merge_result(job, &discarded, &Value::Null)?;
            if let Some(result) = job.result.as_mut().and_then(Value::as_object_mut) {
                result.remove("merge");
                result.remove("check");
            }
            job.merge = None;
            job.shell_seen = false;
            finish_merge_timing_at(job, Utc::now());
            job.finished = None;
            job.status = Status::Running;
            job.phase = Some(format!(
                "fixing round {} ({} tokens spent)",
                rounds.resumes,
                rounds.tokens.saturating_add(rounds.fix_tokens)
            ));
            job.provisional = None;
            job.error = None;
            job.seen_at = None;
            job.fix_rounds = Some(rounds);
            if current_id().as_deref() != Some(id) {
                // As for a review revision: a cancel would signal this process, which does more
                // than run the job.
                job.plan = None;
            }
            job.pid = process::id();
            job.stamp_process();
            Ok(())
        })
    }

    pub(crate) fn add_fix_tokens(&self, id: &str, usage: Usage) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        let rounds = job.fix_rounds.get_or_insert_default();
        rounds.fix_tokens = rounds
            .fix_tokens
            .saturating_add(usage.input_tokens)
            .saturating_add(usage.output_tokens);
        self.save(&job)
    }

    /// What the job has used so far, as its saved result says.
    pub(crate) fn saved_usage(&self, id: &str) -> Result<Usage> {
        let result = self.read(id)?.result.unwrap_or_default();
        let tokens = |name: &str| result[name].as_u64().unwrap_or_default();
        Ok(Usage {
            input_tokens: tokens("input_tokens"),
            cached_tokens: tokens("cached_tokens"),
            output_tokens: tokens("output_tokens"),
        })
    }

    /// Saves the result of a fix round over the one before it, with the tokens and the time of
    /// both.
    pub(crate) fn save_fix_result(&self, id: &str, mut round: Value) -> Result<()> {
        let mut result = {
            let _lock = self.lock()?;
            self.read(id)?.result.unwrap_or_else(|| json!({}))
        };
        for name in ["input_tokens", "cached_tokens", "output_tokens"] {
            let tokens = |value: &Value| value[name].as_u64().unwrap_or_default();
            round[name] = tokens(&result).saturating_add(tokens(&round)).into();
        }
        let seconds = |value: &Value| value["seconds"].as_f64().unwrap_or_default();
        round["seconds"] = (seconds(&result) + seconds(&round)).into();
        if let (Some(result), Value::Object(round)) = (result.as_object_mut(), round) {
            result.extend(round);
        }
        self.save_merge_result(id, result)
    }

    /// Ends a job whose fix round failed in a process that is not its own runner.
    pub(crate) fn finish_failed_fix(&self, id: &str, error: &anyhow::Error) -> Result<()> {
        self.finish_run(id, Err(error), true)
    }

    /// Gives a call that goes on with the job's own work the estimate and the time limits the
    /// job started with.
    pub(crate) fn keep_limits(&self, id: &str, config: &mut Config) -> Result<()> {
        let job = self.read(id)?;
        let limit =
            |seconds: Option<f64>| seconds.and_then(|s| Duration::try_from_secs_f64(s).ok());
        config.estimate = job.estimate;
        config.timeout = limit(job.timeout_seconds).unwrap_or(config.timeout);
        config.hard_timeout = limit(job.hard_timeout_seconds).unwrap_or(config.hard_timeout);
        Ok(())
    }

    /// Runs `run` as part of the job: as it is in the job's own runner, and with the job's log
    /// open in any other process (an approval, `roomia merge retry`).
    pub(crate) fn as_job<T>(&self, id: &str, run: impl FnOnce() -> Result<T>) -> Result<T> {
        if current_id().as_deref() == Some(id) {
            return run();
        }
        let log = roomia_platform::fs::open_private_append(&self.path(id, "log")?, true)?;
        with_output(id, log, false, run)
    }

    pub(crate) fn has_review(&self, id: &str) -> bool {
        self.read(id).is_ok_and(|job| !job.reviews.is_empty())
    }

    pub(crate) fn waiting_for_review(&self, id: &str) -> bool {
        self.read(id).is_ok_and(|job| job.status == Status::Review)
    }

    pub(crate) fn review_approved_at(&self, id: &str) -> Option<DateTime<Utc>> {
        let job = self.read(id).ok()?;
        let verdict = job.reviews.last()?.verdict.as_ref()?;
        (verdict.action == ReviewAction::Approved).then_some(verdict.at)
    }

    /// Yield the queue turn whenever the sealed commit still needs a verdict.
    pub(crate) fn request_merge_review(
        &self,
        id: &str,
        pending: &PendingMerge,
        base: Option<&str>,
    ) -> Result<bool> {
        // Before the lock: the reviewer's call takes a chair and can take minutes.
        self.auto_review_with(id, pending, base, &|room, instance, config, prompt| {
            instance.adapter().adapter(config).call(room, prompt)
        })?;
        let _lock = self.lock()?;
        let mut job = match self.read(id) {
            Ok(job) => job,
            // With nothing to review, a missing record holds nothing up.
            Err(_)
                if pending.worktree.sealed_paths(&pending.head)?.is_empty()
                    && pending.worktree.left_out_files(&[])?.is_empty() =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let Some(reason) = self.review_reason(&job, pending, base)? else {
            return Ok(false);
        };
        ensure!(
            matches!(job.status, Status::Merging | Status::Review)
                || (job.status == Status::Blocked
                    && job.error.as_deref() == Some(MERGE_INTERRUPTED_ERROR)),
            "{} cannot go to leader review",
            job.label()
        );
        if job.status != Status::Review {
            let room = self.0.parent().context("missing room")?;
            let user_only = RoomPolicy::load(room)?.merge.approver == Approver::User;
            job.review_reason = Some(if user_only {
                format!("{reason}; only the user can approve it")
            } else {
                reason
            });
            self.open_review(&mut job, pending, base)?;
        }
        Ok(true)
    }

    fn open_review(&self, job: &mut Job, pending: &PendingMerge, base: Option<&str>) -> Result<()> {
        let now = Utc::now();
        if job.merge_started.is_some() || job.finished.is_none() {
            finish_merge_timing_at(job, now);
        }
        // A review from before a replay started from work the job no longer stands on, and one from
        // before a reset can start from a room commit the branch lost.
        let last = match job.reviews.last().map(|review| review.base.as_str()) {
            Some(base)
                if !pending.worktree.replayed_from(base)
                    && !pending.worktree.discarded(base)? =>
            {
                Some(base)
            }
            _ => None,
        };
        let base = base
            .or(pending.worktree.resolved_on(&pending.head)?)
            .or(last)
            .unwrap_or_else(|| pending.worktree.review_base())
            .to_owned();
        job.reviews.push(ReviewRequest {
            base,
            commit: pending.head.clone(),
            requested: now,
            receipt: None,
            verdict: None,
            dropped: None,
            followup: Default::default(),
        });
        job.marks.keep(&pending.head);
        job.status = Status::Review;
        job.stages.record_waiting_for_review(now);
        // A review waits for the leader, who may send it back: it holds its chair if it can.
        self.restore_chair(job);
        job.phase = Some(REVIEW_PHASE.into());
        job.merge = None;
        job.error = None;
        job.seen_at = None;
        self.save(job)
    }

    /// Caller holds the jobs lock. Resealing catches edits made since the review was requested.
    fn review_checkout(&self, room: &Room, job: &mut Job) -> Result<(PendingMerge, bool)> {
        let pending = PendingMerge::load(room, &job.id)?;
        let changed = job.reviews.last().context("missing review request")?.commit != pending.head;
        if changed {
            self.open_review(job, &pending, None)?;
        }
        Ok((pending, changed))
    }

    fn review_job(&self, selector: &str) -> Result<Job> {
        let job = self.read(&self.resolve(selector)?)?;
        ensure!(
            job.status == Status::Review,
            "{} is not {REVIEW_PHASE}",
            job.id
        );
        Ok(job)
    }

    /// Only the diff response exposes the receipt for this request.
    pub fn review_diff(&self, room: &Room, selector: &str) -> Result<Value> {
        let _lock = self.lock()?;
        let mut job = self.review_job(selector)?;
        let (pending, _) = self.review_checkout(room, &mut job)?;
        let review = job.reviews.last_mut().context("missing review request")?;
        let diff = pending.worktree.review_diff(&review.base, &review.commit)?;
        let receipt = review
            .receipt
            .get_or_insert_with(crate::leaders::new_run_id);
        let mut result = json!({"id": job.id, "commit": review.commit, "base": review.base,
                                "diff": null, "receipt": receipt});
        // A file list that cannot be read only drops the note.
        if let Ok(files) = pending.worktree.paths_between(&review.base, &review.commit) {
            auto_review::note_risk(&mut result, &files, &diff);
        }
        // Moved in afterwards: `json!` would copy it.
        result["diff"] = diff.into();
        if let Some(auto) = job.waiting_auto_review() {
            result["auto_review"] = json!(auto);
        }
        self.save(&job)?;
        Ok(result)
    }

    /// The changes of the diff in review that can be dropped from it or take a line note (#170).
    /// `commit` is the one the diff showed; another one in review by now is an error.
    pub fn review_units(
        &self,
        room: &Room,
        selector: &str,
        commit: &str,
    ) -> Result<Vec<crate::workspace::hunks::Unit>> {
        let _lock = self.lock()?;
        let job = self.review_job(selector)?;
        let review = job.reviews.last().context("missing review request")?;
        ensure!(review.commit == commit, "job commit changed. {REVIEW_HINT}");
        crate::workspace::Worktree::load(room, &job.id)?.units(&review.base, commit)
    }

    /// What the last approval of the job left out, when it left anything out.
    pub(crate) fn dropped_note(&self, id: &str) -> Option<String> {
        self.read(id).ok()?.reviews.pop()?.dropped
    }

    /// Records the leader's approval for a merge this process runs.
    #[cfg(test)]
    pub(crate) fn approve_review(
        &self,
        room: &Room,
        selector: &str,
        receipt: &str,
        reason: &str,
    ) -> Result<(String, PendingMerge, String)> {
        self.approve_review_by(room, Reviewer::Leader, selector, receipt, reason, &[])
    }

    /// Records the approval of `by` for a merge this process runs. `drop` names the changes of
    /// the diff to leave out, by their [`Jobs::review_units`] ids.
    pub(crate) fn approve_review_by(
        &self,
        room: &Room,
        by: Reviewer,
        selector: &str,
        receipt: &str,
        reason: &str,
        drop: &[usize],
    ) -> Result<(String, PendingMerge, String)> {
        let _lock = self.lock()?;
        let (job, pending, diff) =
            self.record_approval(room, by, selector, receipt, reason, drop, |job, pending| {
                job.pid = process::id();
                job.leader_call = Some(this_process());
                let review = job.reviews.last().context("missing review request")?;
                pending.worktree.review_diff(&review.base, &review.commit)
            })?;
        Ok((job.id, pending, diff))
    }

    /// Records the leader's approval and leaves the merge to a detached runner (#326). Returns
    /// the job's state without waiting for the queue or the tests.
    pub fn hand_off_approval(
        &self,
        room: &Room,
        selector: &str,
        receipt: &str,
        reason: &str,
    ) -> Result<Value> {
        self.hand_off_approval_by(room, Reviewer::Leader, selector, receipt, reason, &[], None)
    }

    /// As [`Jobs::hand_off_approval`], for the party `by`, leaving out the changes `drop` (ids
    /// of [`Jobs::review_units`]). A caller that is not roomia itself (the app) names the
    /// `roomia` program to run as `program`.
    #[allow(clippy::too_many_arguments)]
    pub fn hand_off_approval_by(
        &self,
        room: &Room,
        by: Reviewer,
        selector: &str,
        receipt: &str,
        reason: &str,
        drop: &[usize],
        program: Option<&Path>,
    ) -> Result<Value> {
        let _lock = self.lock()?;
        // Dropped before the jobs lock on any error, so an unrecorded runner never starts work.
        let mut runner = None;
        let (job, pending, ()) =
            self.record_approval(room, by, selector, receipt, reason, drop, |job, _| {
                let spawned = self.spawn_review_runner(room, &job.id, program)?;
                job.pid = runner.insert(spawned).id();
                // Nobody waits for this merge, so its end must reach the leader as a notice.
                job.background = Some(true);
                job.leader_call = None;
                Ok(())
            })?;
        if let Some(runner) = runner {
            runner.release();
        }
        let mut result = json!({
            "id": job.id,
            "status": job.status,
            "phase": job.phase(),
            "approved_commit": pending.head,
            "next": "The merge runs in the background. A notice follows when it lands or stops; job_status shows its progress.",
        });
        if let Some(note) = job
            .reviews
            .last()
            .and_then(|review| review.dropped.as_deref())
        {
            result["dropped"] = note.into();
        }
        Ok(result)
    }

    /// Checks the receipt and records the approval. Once every check has passed, `assign` sets
    /// the `pid` of the process that will merge and returns what its caller needs; an error there
    /// records nothing. The caller holds the jobs lock.
    #[allow(clippy::too_many_arguments)]
    fn record_approval<T>(
        &self,
        room: &Room,
        by: Reviewer,
        selector: &str,
        receipt: &str,
        reason: &str,
        drop: &[usize],
        assign: impl FnOnce(&mut Job, &PendingMerge) -> Result<T>,
    ) -> Result<(Job, PendingMerge, T)> {
        ensure!(
            by == Reviewer::User || RoomPolicy::load(room.path())?.merge.approver != Approver::User,
            USER_ONLY
        );
        let verdict = review_verdict(ReviewAction::Approved, reason)?;
        let mut job = self.review_job(selector)?;
        let (mut pending, changed) = self.review_checkout(room, &mut job)?;
        ensure!(!changed, "job commit changed. {REVIEW_HINT}");
        let review = job.reviews.last_mut().context("missing review request")?;
        ensure!(
            review.receipt.as_deref() == Some(receipt),
            "supply the receipt from the current diff. {REVIEW_HINT}"
        );
        // With changes left out, another commit is approved: built now, and the checkout moves
        // to it only once nothing else can refuse the approval.
        let mut partial = None;
        if !drop.is_empty() {
            let ids: std::collections::BTreeSet<usize> = drop.iter().copied().collect();
            let (kept, names) =
                pending
                    .worktree
                    .commit_without(&review.base, &pending.head, &ids)?;
            review.commit.clone_from(&kept);
            partial = Some((std::mem::replace(&mut pending.head, kept), names));
        }
        let approved_at = verdict.at;
        review.receipt = None;
        review.verdict = Some(verdict);
        // An approval is a review of the diff whose receipt it gave.
        job.marks.set(by, &review.commit, approved_at);
        start_approved_merge(&mut job, approved_at);
        let assigned = assign(&mut job, &pending)?;
        if let Some((whole, names)) = partial {
            let worktree = &pending.worktree;
            let (branch, patch) = worktree.save_dropped(room, &whole, &pending.head)?;
            worktree.take_commit(&whole, &pending.head)?;
            let count = names.len();
            let note = format!(
                "the approval dropped {count} change(s): {}. The whole work is on branch \
                 {branch}; the dropped part alone is in {}",
                first_few(names.into_iter(), count),
                patch.display()
            );
            job.warnings.push(note.clone());
            let review = job.reviews.last_mut().context("missing review request")?;
            review.dropped = Some(note);
        }
        job.stamp_process();
        job.seen_at = None;
        job.yield_chair();
        self.save(&job)?;
        Ok((job, pending, assigned))
    }

    /// Starts `job-run` for a recorded review decision. The caller holds the jobs lock, which
    /// the runner needs before it can read the record, and saves the runner's PID there.
    fn spawn_review_runner(
        &self,
        room: &Room,
        id: &str,
        program: Option<&Path>,
    ) -> Result<SpawnedRunner> {
        let current = program
            .map(Path::to_owned)
            .or_else(|| env::current_exe().ok());
        let runner = runner_path(current.as_deref(), env::var_os("PATH"))
            .context("cannot find an executable roomia job runner")?;
        let log = roomia_platform::fs::open_private_append(&self.path(id, "log")?, true)?;
        let child = runner_command(&runner, room, id, log)?
            .spawn()
            .context("could not start job runner")?;
        let spawned = SpawnedRunner(Some(child));
        // The record names this pid next; its scoped lock must exist first so a status reader
        // in another PID namespace sees the startup grace rather than a dead runner.
        create_handoff_lock(&self.0, id, spawned.id())?;
        Ok(spawned)
    }

    /// The review decision this process was started for, or `None` for an ordinary job run. Only
    /// the process the record names may act on it.
    pub fn review_work(&self, id: &str) -> Result<Option<ReviewWork>> {
        // A new job's runner must take its runner lock at once, not wait here for the jobs lock.
        if !self.has_review(id) && !self.is_revert(id) {
            return Ok(None);
        }
        let _lock = self.lock()?;
        let job = self.read(id)?;
        if job.pid != process::id() || job.birth != process_birth(job.pid) {
            return Ok(None);
        }
        // A revert has no agent to run: its runner only merges it.
        if job.reverts.is_some() && job.reviews.is_empty() {
            return Ok((job.status == Status::Merging).then_some(ReviewWork::Merge));
        }
        let in_revision = job.in_revision();
        let verdict = job
            .reviews
            .last()
            .and_then(|review| review.verdict.as_ref());
        Ok(match verdict {
            Some(verdict) if in_revision => Some(ReviewWork::Revision(verdict.reason.clone())),
            Some(verdict)
                if verdict.action == ReviewAction::Approved && job.status == Status::Merging =>
            {
                Some(ReviewWork::Merge)
            }
            _ => None,
        })
    }

    /// The leader's rejection; see [`Jobs::reject_review_by`].
    pub fn reject_review(&self, room: &Room, selector: &str, reason: &str) -> Result<Value> {
        self.reject_review_by(room, Reviewer::Leader, selector, reason)
    }

    /// Rejects the work and saves it. The reply's `next_steps` lists what `by` can do next.
    pub fn reject_review_by(
        &self,
        room: &Room,
        by: Reviewer,
        selector: &str,
        reason: &str,
    ) -> Result<Value> {
        let verdict = review_verdict(ReviewAction::Rejected, reason)?;
        let lock = self.lock()?;
        let mut job = self.review_job(selector)?;
        let pending = PendingMerge::load(room, &job.id)?;
        let review = job.reviews.last_mut().context("missing review request")?;
        let work = pending
            .worktree
            .save_review(room, &review.base, &pending.head)?;
        review.commit = pending.head;
        review.receipt = None;
        let rejected_at = verdict.at;
        let who = match by {
            Reviewer::Leader => "Leader",
            Reviewer::User => "User",
        };
        job.error = Some(format!("{who} rejected the changes: {}", verdict.reason));
        review.verdict = Some(verdict);
        review.followup.rejected_by = Some(by);
        job.status = Status::Blocked;
        job.stages.record_ended(rejected_at);
        job.phase = None;
        job.plan = None;
        job.seen_at = Some(Utc::now());
        job.end_conversation();
        if let Some(chair) = job.chair.take() {
            job.vacated_chairs.insert(chair, job.started);
        }
        job.yielded_chair = None;
        job.work = Some(work);
        self.save(&job)?;
        self.note_vault_completion(&mut job);
        drop(lock);
        // The work is saved as commits; the job will not return to build in its checkout.
        crate::workspace::build_cache::release_at(self.0.parent().unwrap_or(&self.0), &job.id);
        Ok(
            json!({"id": job.id, "verdict": "rejected", "work": job.work,
                  "next_steps": reviewed::next_steps(&job.id, &job.agent, by)}),
        )
    }

    pub(crate) fn run_review_revision(
        &self,
        selector: &str,
        note: &str,
        run: impl FnOnce(&str) -> Result<Value>,
    ) -> Result<Value> {
        let mut verdict = review_verdict(ReviewAction::SentBack, note)?;
        let id = {
            let _lock = self.lock()?;
            self.revisable_job(selector)?.id
        };
        // Scoped liveness for the revision runner: `.run` stays free, as the merge queue reads
        // it as every entry of the job being alive.
        let _handoff = hold_handoff_lock(&self.0, &id, process::id())?;
        // The agent resumes only in a chair, which a review may have to wait for (#318).
        let log = self.take_chair(&id, Status::Review, |job| {
            let log = roomia_platform::fs::open_private_append(&self.path(&job.id, "log")?, false)?;
            verdict.log_offset = log.metadata().ok().map(|meta| meta.len());
            let review = job.reviews.last_mut().context("missing review request")?;
            review.receipt = None;
            review.verdict = Some(verdict);
            // The agent works again: what was reviewed is not what comes back.
            job.marks = Default::default();
            job.shown = None;
            job.status = Status::Running;
            // As when a queued revision is seated: the wait for this chair is not runtime.
            job.started = Utc::now();
            job.finished = None;
            job.plan = None;
            job.phase = None;
            job.provisional = None;
            job.fix_rounds = None;
            job.pid = process::id();
            job.stamp_process();
            job.leader_call = Some(this_process());
            Ok(log)
        })?;
        let result = with_output(&id, log, false, || run(&id));
        self.finish_run(&id, result.as_ref().map(Value::clone), true)?;
        result
    }

    fn revisable_job(&self, selector: &str) -> Result<Job> {
        let job = self.review_job(selector)?;
        ensure!(
            job.session.is_some(),
            "job {} has no session to resume",
            job.id
        );
        Ok(job)
    }

    /// Records the send-back and leaves the revision to a detached runner (#326). Without a free
    /// chair the job joins the queue; the runner then waits for its turn, not the caller.
    pub(crate) fn hand_off_revision(
        &self,
        room: &Room,
        selector: &str,
        note: &str,
        program: Option<&Path>,
    ) -> Result<Value> {
        let mut verdict = review_verdict(ReviewAction::SentBack, note)?;
        let _lock = self.lock()?;
        let mut job = self.revisable_job(selector)?;
        job.wants_chair_since = None;
        job.uncapped = true;
        let chair = self.free_chair_for(&job)?;
        verdict.log_offset = fs::metadata(self.path(&job.id, "log")?)
            .ok()
            .map(|meta| meta.len());
        let review = job.reviews.last_mut().context("missing review request")?;
        review.receipt = None;
        review.verdict = Some(verdict);
        job.marks = Default::default();
        job.shown = None;
        job.status = if chair.is_some() {
            Status::Running
        } else {
            Status::Queued
        };
        job.chair = chair;
        job.yielded_chair = None;
        job.finished = None;
        job.plan = None;
        job.phase = None;
        job.provisional = None;
        job.fix_rounds = None;
        job.seen_at = None;
        // Nobody waits for this run, so its end must reach the leader as a notice.
        job.background = Some(true);
        job.leader_call = None;
        let runner = self.spawn_review_runner(room, &job.id, program)?;
        job.pid = runner.id();
        job.stamp_process();
        self.save(&job)?;
        runner.release();
        Ok(json!({
            "id": job.id,
            "status": job.status,
            "chair": job.chair,
            "label": job.label(),
            "session": job.session,
            "next": "The agent works on your note in the background. A notice follows when the job is back in review or stops; job_status shows its progress.",
        }))
    }

    /// Runs the revision [`Jobs::hand_off_revision`] recorded, in the runner it started.
    pub(crate) fn run_handed_off_revision(
        &self,
        id: &str,
        run: impl FnOnce(&str) -> Result<Value>,
    ) -> Result<()> {
        install_cancel_handler()?;
        // The record already names this pid; hold its scoped liveness lock, not `.run`, which
        // the merge queue reads as every entry of the job being alive.
        let _handoff = hold_handoff_lock(&self.0, id, process::id())?;
        let log = roomia_platform::fs::open_private_append(&self.path(id, "log")?, false)?;
        let result = with_output(id, log, true, || {
            if let Err(error) = self.await_chair(id) {
                self.reopen_review(id, &error)?;
                return Err(error);
            }
            run(id)
        });
        if result.is_err() && check_cancelled().is_err() {
            let _lock = self.lock()?;
            let mut job = self.read(id)?;
            if job.in_revision() && job.pid == process::id() {
                job.interrupt_revision(Utc::now());
                self.save(&job)?;
                self.note_vault_completion(&mut job);
            }
            return result.map(|_| ());
        }
        self.finish_run(id, result.as_ref().map(Value::clone), true)?;
        result.map(|_| ())
    }

    /// Puts a sent-back job that never got a chair back into leader review. A job cancelled in
    /// the queue stays cancelled.
    fn reopen_review(&self, id: &str, error: &anyhow::Error) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.status != Status::Queued || !job.in_revision() {
            return Ok(());
        }
        let now = Utc::now();
        let review = job.reviews.last_mut().context("missing review request")?;
        review.verdict = None;
        // A new request time gives the leader a new notice.
        review.requested = now;
        job.stop_queue_clock(now);
        job.mark_finished(now);
        job.status = Status::Review;
        job.stages.record_waiting_for_review(now);
        job.phase = Some(REVIEW_PHASE.into());
        job.file_wait = None;
        job.warnings
            .push(format!("The send-back did not start: {error:#}"));
        self.save(&job)
    }

    /// Reopens a blocked merge after reattaching to its worktree. Only one retry can claim it.
    pub fn begin_merge_retry(&self, room: &Room, id: &str) -> Result<(String, PendingMerge)> {
        self.reopen_merge(
            room,
            id,
            |job| {
                ensure!(
                    job.status == Status::Blocked && !job.merge_landed(),
                    "job {} has no parked or blocked merge",
                    job.id
                );
                ensure!(
                    !job.review_rejected(),
                    "job {} was rejected. Use from_saved to start from its saved work",
                    job.id
                );
                Ok(())
            },
            |_| Ok(()),
        )
    }

    /// `job_salvage` (comms C12): a job that died mid-work (failed, timed out or hit a limit)
    /// and kept its checkout seals that checkout and sends it through the merge
    /// queue, as a finished job would, instead of leaving the leader Git commands to run. Its
    /// partial reply, or a line saying there was none, becomes the job's reply.
    /// `job_continue` (comms C12): the ID and the brief that resume the session of a job that
    /// died mid-work, telling the agent where it was cut off. The call itself goes through
    /// `call_agent` with `continue` set to the ID, so it meets every check a new call meets.
    pub fn continuation(&self, selector: &str) -> Result<(String, String)> {
        let job = {
            let _lock = self.lock()?;
            let id = self
                .resolve(selector)
                .or_else(|_| self.resolve_id(selector))?;
            let mut job = self.read(&id)?;
            self.refresh(&mut job)?;
            job
        };
        ensure!(
            matches!(
                job.status,
                Status::Failed | Status::Timeout | Status::LimitHit | Status::StoppedAtLimit
            ),
            "{} is {:?}: job_continue resumes a job that failed, timed out or hit a limit; \
             call_agent with continue set to its ID resumes any other finished job",
            job.label(),
            job.status
        );
        ensure!(
            !job.stopping,
            "{} was cancelled; call_agent with continue set to its ID resumes it on purpose",
            job.label()
        );
        ensure!(
            job.session.is_some(),
            "{} kept no session to resume; job_salvage lands what its kept checkout holds",
            job.label()
        );
        let cut = job
            .error
            .as_deref()
            .and_then(|error| error.lines().next())
            .map(|line| line.chars().take(300).collect::<String>())
            .unwrap_or_else(|| "no error recorded".into());
        let status = format!("{:?}", job.status).to_lowercase();
        let brief = format!(
            "You were cut off before you finished ({status}: {cut}). This resumes your session: \
             pick up where you stopped, finish the task, and reply as it asked. Check the files \
             first: edits from before the cut are only here if the job ran in this checkout or \
             was salvaged."
        );
        Ok((job.id, brief))
    }

    pub fn begin_salvage(&self, room: &Room, selector: &str) -> Result<(String, PendingMerge)> {
        // A chair (`3X`), `id ID` or a bare job ID, as `job_cancel` takes.
        let id = self
            .resolve(selector)
            .or_else(|_| self.resolve_id(selector))?;
        self.reopen_merge(
            room,
            &id,
            |job| {
                ensure!(
                    matches!(
                        job.status,
                        Status::Failed
                            | Status::Timeout
                            | Status::LimitHit
                            | Status::StoppedAtLimit
                    ),
                    "{} is {:?}: only a job that failed, timed out or hit a limit can be \
                     salvaged",
                    job.label(),
                    job.status
                );
                ensure!(
                    !job.stopping,
                    "{} was cancelled; its checkout is kept, but it is not salvaged",
                    job.label()
                );
                Ok(())
            },
            |job| {
                let reply = self.path(&job.id, "md")?;
                if !reply.is_file() {
                    let line = format!(
                        "Salvaged: the agent stopped before its reply ({:?}: {}). Its kept \
                         checkout went through the merge queue.\n",
                        job.status,
                        job.error.as_deref().unwrap_or("failed")
                    );
                    atomic_write_private(&reply, line.as_bytes())?;
                }
                job.result = Some(json!({
                    "agent": job.agent,
                    "salvaged": {"status": job.status, "error": job.error},
                }));
                Ok(())
            },
        )
    }

    /// For a job that died mid-work and kept its checkout: the two ways to keep the work
    /// instead of losing it (comms C12), shown with its failure result.
    fn salvage_offer(&self, job: &Job) -> Option<Value> {
        if !matches!(
            job.status,
            Status::Failed | Status::Timeout | Status::LimitHit | Status::StoppedAtLimit
        ) || job.stopping
        {
            return None;
        }
        let room = Room::open(self.0.parent()?).ok()?;
        let checkout = crate::workspace::job_checkout(&room, &job.id)?;
        Some(json!({
            "checkout": checkout,
            "job_salvage": job.id,
            "continue": job.session.is_some().then_some(&job.id),
            "hint": "job_salvage lands the kept checkout through the merge queue and its tests. \
                     call_agent with continue set to this job ID resumes the agent's session \
                     instead; its new checkout starts from the room branch, so salvage first if \
                     the agent should see its earlier edits.",
        }))
    }

    /// The chair a retried merge runs on, under the jobs lock: the job's own chair while no
    /// other job holds or was seated on it, else any free chair, else none.
    fn retry_chair(&self, job: &Job) -> Result<Option<usize>> {
        let room = self.0.parent().context("missing room")?;
        let capacity = RoomPolicy::load(room)?.chairs;
        let mut others = self.records()?;
        others.retain(|other| other.id != job.id);
        let mut occupied = HashSet::new();
        for other in &mut others {
            self.refresh(other)?;
            if other.occupies_chair() {
                occupied.extend(other.chair);
            }
        }
        let current = job.chair.filter(|chair| {
            *chair <= capacity
                && !occupied.contains(chair)
                && others.iter().all(|other| {
                    // A job seated there since the chair was released has taken it over.
                    other.chair != Some(*chair) || other.started < job.started
                })
        });
        Ok(current.or_else(|| (1..=capacity).find(|chair| !occupied.contains(chair))))
    }

    /// Reattaches to the kept worktree of a finished job and moves the job to `Merging`, under
    /// the jobs lock, so only one caller can claim it. `check` runs before the worktree is
    /// sealed (committed), `prepare` after.
    fn reopen_merge(
        &self,
        room: &Room,
        id: &str,
        check: impl FnOnce(&Job) -> Result<()>,
        prepare: impl FnOnce(&mut Job) -> Result<()>,
    ) -> Result<(String, PendingMerge)> {
        let _lock = self.lock()?;
        let id = self.resolve_id(id)?;
        let mut job = self.read(&id)?;
        if job.status == Status::Merging || job.in_revision() {
            // Nothing may have noticed yet that the process merging or revising the job died.
            self.refresh(&mut job)?;
        }
        check(&job)?;
        let pending = PendingMerge::load(room, &id)
            .with_context(|| format!("{} has no kept checkout to merge", job.label()))?;
        prepare(&mut job)?;
        let now = Utc::now();
        // A retry only waits to merge, so it gives its chair to the queue (#318) and returns to
        // it afterwards. Where another job was seated there since, it remembers a free one.
        // Record the old assignment before shifting the start below so a job seated there keeps
        // it.
        let own = self.retry_chair(&job)?;
        job.end_conversation();
        if let Some(chair) = job.chair.take()
            && own != Some(chair)
        {
            job.vacated_chairs.insert(chair, job.started);
        }
        job.chair = own;
        if let Some(finished) = job.finished.take() {
            job.started += (now - finished).max(chrono::Duration::zero());
        }
        job.merge_started = Some(now);
        job.merge_retried = true;
        next_vault_attempt(&mut job);
        job.status = Status::Merging;
        job.phase = Some("queued".into());
        // The checkout may have been fixed by hand since the agent stopped.
        job.provisional = None;
        if !self.may_wait_for_review(&job, Some(&pending.head)) {
            job.stages.record_entered_merge_queue(now);
        }
        job.pid = process::id();
        job.stamp_process();
        job.leader_call = Some(this_process());
        job.error = None;
        job.seen_at = None;
        job.dismissed = None;
        job.chair_freed = None;
        job.yield_chair();
        self.save(&job)?;
        Ok((id, pending))
    }

    /// Keeps the agent result available if a different runner recovers the merge.
    pub(crate) fn save_merge_result(&self, id: &str, mut result: Value) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        ensure!(job.status.seated() && !job.stopping, "job cancelled");
        // The reply was already saved by the adapter.
        let object = result.as_object_mut().context("missing job result")?;
        object.remove("text");
        object.insert("id".into(), id.into());
        job.result = Some(result);
        self.save(&job)
    }

    /// Stores the merge queue's outcome on the job. A merging job whose work landed is done with
    /// the same save: its process can die before it calls `finish_merge`, and nothing would
    /// finish the job later. So is a recovered entry, which has no original runner left.
    pub fn record_merge(&self, id: &str, merge: Value) -> Result<()> {
        self.record_queue_run(id, merge, None)
    }

    /// [`Jobs::record_merge`] with the test run `[check]` reads, for a run that landed or failed:
    /// `check` goes into the same save as the outcome, so no reader and no crash finds the job
    /// finished without it. A landed run is counted here. For a failed one
    /// [`Jobs::after_queue_test`] still decides what follows; until it has, `check` says the agent
    /// was not resumed, which stays true if this process dies first.
    pub(crate) fn record_queue_run(
        &self,
        id: &str,
        merge: Value,
        run: Option<(CheckPolicy, CheckRun)>,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.landed_outside().is_some() {
            return Ok(());
        }
        let mut finished_here = false;
        if let Ok(outcome) = serde_json::from_value::<MergeOutcome>(merge.clone()) {
            let landed = outcome.state.landed();
            apply_merge_result(&mut job, &outcome, &merge)?;
            if let Some((policy, run)) = run {
                let unresumed = (!landed).then_some("roomia did not resume it");
                let (_, rounds) = count_queue_test(&mut job, &policy, unresumed, run);
                // A failed run is counted by `after_queue_test`.
                if landed {
                    job.fix_rounds = Some(rounds);
                }
            }
            // A stop can arrive after the fast-forward but before the outcome is written.
            let cancelled_after_landing = landed
                && job.status == Status::Failed
                && job.error.as_deref() == Some(CANCELLED_ERROR)
                && job.merge_started.is_some();
            // A status refresh may already have blocked the job when its merging process died;
            // the process that lands it in a batch, or recovers its entry, still decides the
            // outcome.
            let interrupted = job.status == Status::Blocked
                && job.error.as_deref() == Some(MERGE_INTERRUPTED_ERROR);
            let merging = job.status == Status::Merging;
            if ((merging || interrupted) && (landed || outcome.recovered))
                || (outcome.outside.is_some() && (merging || job.status == Status::Blocked))
                || cancelled_after_landing
            {
                self.complete_merge(&mut job, landed, outcome.reason);
                finished_here = true;
            }
        }
        job.merge = Some(merge);
        self.save(&job)?;
        if let Some(landing) = job.landed_outside()
            && let Some(room) = self.0.parent()
        {
            crate::landed_outside::note_minutes(room, &job.id, &landing);
        }
        if finished_here {
            self.note_completion_facts(&job, None);
            self.note_vault_completion(&mut job);
        }
        Ok(())
    }

    /// Finishes a merging job. Calls after a recorded cancellation or completion are harmless.
    pub fn finish_merge(&self, id: &str, ok: bool, error: Option<String>) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.status == Status::Merging {
            self.complete_merge(&mut job, ok, error);
            self.save(&job)?;
            self.note_completion_facts(&job, None);
            self.note_vault_completion(&mut job);
        }
        Ok(())
    }

    fn complete_merge(&self, job: &mut Job, ok: bool, error: Option<String>) {
        let now = Utc::now();
        finish_merge_timing_at(job, now);
        job.plan = None;
        job.status = if ok { Status::Done } else { Status::Blocked };
        job.stages.record_ended(now);
        self.restore_chair(job);
        job.error = (!ok).then(|| error.unwrap_or_else(|| "merge blocked".into()));
        self.note_overrun(job);
    }

    /// `roomia merge close` and the no-changes dismissal: closes a parked or blocked job as
    /// accepted with `reason` recorded in its merge outcome. Nothing landed, so the kept checkout
    /// stays. With `only_unchanged` a job whose branch adds something is left alone (`Ok(None)`);
    /// otherwise it is an error when the job is not parked or blocked.
    pub fn close_merge(
        &self,
        room: &Room,
        id: &str,
        reason: &str,
        only_unchanged: bool,
    ) -> Result<Option<Value>> {
        let reason = reason.trim();
        ensure!(!reason.is_empty(), "closing a merge needs a reason");
        let _lock = self.lock()?;
        let id = self.resolve_id(id)?;
        let mut job = self.read(&id)?;
        if job.status == Status::Blocked {
            self.refresh(&mut job)?;
        }
        let open = job.status == Status::Blocked && !job.merge_landed();
        if only_unchanged && !open {
            return Ok(None);
        }
        ensure!(open, "job {} has no parked or blocked merge", job.id);
        if only_unchanged && !merge_queue::adds_nothing(room, &id).unwrap_or(false) {
            return Ok(None);
        }
        // A job whose merging process died reads blocked while the queue's recovery lands it.
        self.ensure_not_landing(&id, "closed")?;
        let head = job
            .merge
            .as_ref()
            .and_then(|merge| merge["head"].as_str())
            .map(str::to_owned);
        job.merge = Some(
            MergeOutcome {
                state: MergeState::Accepted,
                reason: Some(reason.to_owned()),
                head,
                ..MergeOutcome::default()
            }
            .to_value(),
        );
        job.status = Status::Done;
        job.error = None;
        job.plan = None;
        job.phase = None;
        job.stale = false;
        let ended = *job.finished.get_or_insert_with(Utc::now);
        job.stages.record_ended(ended);
        job.seen_at = None;
        job.end_conversation();
        if let Some(chair) = job.chair.take() {
            job.vacated_chairs.insert(chair, job.started);
        }
        self.save(&job)?;
        self.note_completion_facts(&job, None);
        self.note_vault_completion(&mut job);
        Ok(Some(
            json!({"id": job.id, "closed": true, "reason": reason}),
        ))
    }

    /// Opens a conversation chair hold on an existing finished read-only job record (#249).
    /// New calls open theirs through [`Submission::conversation`] instead; this stays for
    /// records finished before the flag existed and for tests.
    pub fn hold_conversation(
        &self,
        id: &str,
        limit: u32,
        on_limit: ConversationOnLimit,
    ) -> Result<()> {
        ensure!(
            (MIN_CONVERSATION_ROUND_TRIPS..=MAX_CONVERSATION_ROUND_TRIPS).contains(&limit),
            "conversation_round_trips must be an integer from {MIN_CONVERSATION_ROUND_TRIPS} to {MAX_CONVERSATION_ROUND_TRIPS}"
        );
        let _lock = self.lock()?;
        let id = self.resolve_id(id).or_else(|_| self.resolve(id))?;
        let mut job = self.read(&id)?;
        ensure!(
            job.status == Status::Done,
            "job {} is {:?}, expected done",
            job.id,
            job.status
        );
        ensure!(job.chair.is_some(), "job {} has no chair to hold", job.id);
        ensure!(
            job.dismissed.is_none() && job.chair_freed.is_none(),
            "job {} was already dismissed",
            job.id
        );
        ensure!(
            !job.stopping && !job.handoff,
            "job {} cannot hold a conversation",
            job.id
        );
        Self::ensure_read_only(&job)?;
        job.conversation = Some(Conversation {
            round_trips: 1,
            limit,
            on_limit,
        });
        self.save(&job)
    }

    /// The job must be a plain read-only record: no merge, kept changes or work, reviews or
    /// declared writes. Shared by [`Jobs::hold_conversation`] and the conversation turn checks
    /// (#249).
    fn ensure_read_only(job: &Job) -> Result<()> {
        let declared_writes = job.access.as_ref().is_some_and(|access| {
            !access.edit.is_empty() || !access.moved.is_empty() || !access.shared.is_empty()
        });
        ensure!(
            job.merge.is_none()
                && job.changes.is_none()
                && job.work.is_none()
                && job.reviews.is_empty()
                && !declared_writes,
            "job {} is not a read-only job",
            job.id
        );
        Ok(())
    }

    /// The turn checks a conversation turn meets (#249), on an already-read job, except the
    /// round-trip limit: a finished read-only job holding an open conversation, with a session
    /// to resume. Returns the conversation as recorded.
    fn check_open_conversation(job: &Job) -> Result<Conversation> {
        ensure!(
            job.status == Status::Done,
            "{} is {:?}: a conversation turn continues a finished turn",
            job.label(),
            job.status
        );
        let conversation = job
            .conversation
            .with_context(|| format!("{} holds no conversation", job.label()))?;
        ensure!(
            job.holds_conversation_chair(),
            "{} holds no open conversation",
            job.label()
        );
        Self::ensure_read_only(job)?;
        ensure!(
            job.session.is_some(),
            "{} has no session to resume",
            job.label()
        );
        Ok(conversation)
    }

    /// The turn checks a conversation turn meets (#249), on an already-read job: the open
    /// conversation of [`Self::check_open_conversation`] under its round-trip limit.
    fn check_conversation_turn(job: &Job) -> Result<Conversation> {
        let conversation = Self::check_open_conversation(job)?;
        ensure!(
            conversation.round_trips < conversation.limit,
            "{} reached its conversation limit of {} round trips",
            job.label(),
            conversation.limit
        );
        Ok(conversation)
    }

    /// A conversation at its limit with `on_limit = cancel` stops there (#249): a turn past the
    /// limit ends it. Only the limit refuses such a turn; the other checks pass.
    fn stops_at_limit(job: &Job) -> bool {
        Self::check_open_conversation(job).is_ok_and(|conversation| {
            conversation.round_trips >= conversation.limit
                && conversation.on_limit == ConversationOnLimit::Cancel
        })
    }

    /// The conversation a follow-up turn on `selector` would hold back at its round-trip limit
    /// (#249), or `None` when the turn may run. Any other refusal is an error here, before an
    /// approval is asked for the turn.
    pub fn conversation_limit_reached(
        &self,
        selector: &str,
    ) -> Result<Option<LimitedConversation>> {
        let _lock = self.lock()?;
        let id = self
            .resolve_id(selector)
            .or_else(|_| self.resolve(selector))?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
        let conversation = Self::check_open_conversation(&job)?;
        if conversation.round_trips < conversation.limit {
            return Ok(None);
        }
        Ok(Some(LimitedConversation {
            agent: job.agent.clone(),
            account: job.account.clone().unwrap_or_else(|| job.agent.clone()),
            conversation,
        }))
    }

    /// Raises the round-trip limit of a conversation held at its limit by `by` (#249): one
    /// approved `on_limit = ask` card adds the agent's `conversation_round_trips` once. Returns
    /// the new limit.
    pub fn raise_conversation_limit(&self, selector: &str, by: u32) -> Result<u32> {
        let _lock = self.lock()?;
        let id = self
            .resolve_id(selector)
            .or_else(|_| self.resolve(selector))?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
        let conversation = Self::check_open_conversation(&job)?;
        ensure!(
            conversation.round_trips >= conversation.limit,
            "{} is not at its conversation limit",
            job.label()
        );
        let limit = conversation.limit.saturating_add(by);
        job.conversation = Some(Conversation {
            limit,
            ..conversation
        });
        self.save(&job)?;
        Ok(limit)
    }

    /// The checks a conversation turn meets, without running it (#249): the job and its
    /// conversation state, or the refusal. For `dry_run` callers.
    pub fn conversation_turn_check(&self, selector: &str) -> Result<Value> {
        let _lock = self.lock()?;
        let id = self
            .resolve_id(selector)
            .or_else(|_| self.resolve(selector))?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
        let conversation = Self::check_conversation_turn(&job)?;
        Ok(json!({
            "id": job.id,
            "agent": job.agent,
            "status": job.status,
            "conversation": conversation,
            "dry_run": true,
        }))
    }

    /// A follow-up turn of an open conversation (#249): re-run the agent on the same job record
    /// with the job's session, the way [`Jobs::run_review_revision`] does, and keep the chair.
    /// `round_trips` grows by one; a turn that does not finish `done` ends the conversation in
    /// `finish_run`. A turn past the limit with `on_limit = cancel` is refused and ends the
    /// conversation, freeing its chair; with `ask` the caller raises the limit first.
    pub(crate) fn run_conversation_turn(
        &self,
        selector: &str,
        run: impl FnOnce(&str) -> Result<Value>,
    ) -> Result<Value> {
        let (id, log) = {
            let _lock = self.lock()?;
            let id = self
                .resolve_id(selector)
                .or_else(|_| self.resolve(selector))?;
            let mut job = self.read(&id)?;
            self.refresh(&mut job)?;
            let conversation = match Self::check_conversation_turn(&job) {
                Ok(conversation) => conversation,
                Err(error) if Self::stops_at_limit(&job) => {
                    job.end_conversation_because("stopped at its limit");
                    self.save(&job)?;
                    self.note_vault_completion(&mut job);
                    anyhow::bail!("{error}; the conversation is over and its chair is free");
                }
                Err(error) => return Err(error),
            };
            job.conversation = Some(Conversation {
                round_trips: conversation.round_trips + 1,
                ..conversation
            });
            job.status = Status::Running;
            job.finished = None;
            job.plan = None;
            job.phase = None;
            job.pid = process::id();
            job.stamp_process();
            job.seen_at = None;
            job.error = None;
            self.save(&job)?;
            // The first turn's log exists in practice; create it for records that predate it.
            let log = roomia_platform::fs::open_private_append(&self.path(&job.id, "log")?, true)?;
            (job.id, log)
        };
        let result = with_output(&id, log, false, || run(&id));
        self.finish(&id, result.as_ref().map(Value::clone))?;
        result
    }

    /// Clear a finished job from unread results and hide its job line in leader dismiss mode.
    pub fn dismiss(&self, id: &str) -> Result<Value> {
        self.dismiss_as(id, Dismissal::Result)
    }

    /// Dismiss a finished job. [`Dismissal::Result`] is the leader's `job_dismiss`: the result
    /// counts as handled. [`Dismissal::Chair`] is the user's `roomia job dismiss` from the app's
    /// chair tile: the chair shows free, but an unread result stays unread for the leader.
    pub fn dismiss_as(&self, id: &str, what: Dismissal) -> Result<Value> {
        let lock = self.lock()?;
        let id = self.resolve(id)?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
        ensure!(!job.status.pending(), "{} is still running", job.label());
        // The queue reads a dismissed result as a closed job.
        if what == Dismissal::Result && job.status == Status::Blocked {
            self.ensure_not_landing(&id, "dismissed")?;
        }
        job.end_conversation_because("dismissed");
        match what {
            Dismissal::Result => {
                job.dismissed.get_or_insert_with(Utc::now);
                self.save(&job)?;
                if !job.stopping && job.vault.is_some() {
                    self.note_vault_completion(&mut job);
                }
            }
            Dismissal::Chair => {
                job.chair_freed.get_or_insert_with(Utc::now);
                self.save(&job)?;
            }
        }
        drop(lock);
        crate::workspace::build_cache::release_at(self.0.parent().unwrap_or(&self.0), &job.id);
        Ok(json!({"ok": true}))
    }

    fn view(&self, job: &Job, progress_chars: usize) -> Result<Value> {
        let finished = job.finished.unwrap_or_else(Utc::now);
        let started = (job.status != Status::Waiting).then_some(job.started);
        let elapsed = if matches!(job.status, Status::Queued | Status::Waiting) {
            0.0
        } else if let (Status::Merging, Some(merging)) = (job.status, job.merge_started) {
            (merging - job.started).num_milliseconds().max(0) as f64 / 1000.0
        } else {
            (finished - job.started).num_milliseconds().max(0) as f64 / 1000.0
        };
        let progress = if job.handoff {
            let mut text = String::new();
            if job.status == Status::Done {
                push_text(
                    &mut text,
                    &read_handoff_reply(&handoff_result(&self.0, &job.id))?,
                    progress_chars,
                );
            }
            json!({"text": text, "events": 0, "text_events": 0})
        } else {
            let path = self.path(&job.id, "log")?;
            let path_to_reply = self.path(&job.id, "md")?;
            let reply = path_to_reply.is_file().then_some(path_to_reply);
            progress(&path, reply.as_deref(), progress_chars)?
        };
        let mut view = json!({
            "id": job.id, "chair": job.chair, "label": job.label(), "agent": job.agent, "account": job.account, "model": job.model, "effort": job.effort, "task": job.task,
            "started": started, "finished": job.finished, "status": job.status, "pid": job.pid,
            "estimate": job.estimate, "timeout_seconds": job.timeout_seconds, "seen_at": job.seen_at,
            "hard_timeout_seconds": job.hard_timeout_seconds,
            "session": job.session, "error": job.error,
            "elapsed": elapsed, "waiting_on": job.waiting_on,
            "handoff_result": job.handoff.then(|| handoff_result(&self.0, &job.id)),
            "progress": progress, "changes": job.changes, "role": job.role, "violation": job.violation,
            "workspace_warning": job.workspace_warning, "limit_hit": job.limit_hit,
            "limit": (job.status == Status::Running).then(|| self.limit_info(job)).flatten(),
            "overrun": job.overrun, "decision": job.decision,
            "plan_id": job.plan_id, "plan_task": job.plan_task,
            "reason": job.outside_plan_reason,
            "outside_plan_reason": job.outside_plan_reason,
            "model_reason": job.model_reason,
            "above_default_reasons": job.above_default_reasons,
            "parent_session": job.parent_session,
            "merge": job.merge, "merge_seconds": job.merge_seconds,
            "stages": job.stages,
            "blocked_reason": (job.status == Status::Blocked).then(|| job.error.clone()),
        });
        if let Some(phase) = job.phase() {
            view["phase"] = phase.into();
        }
        if let Some(provisional) = job.readable_provisional() {
            view["provisional"] = json!({
                "at": provisional.at,
                "base": provisional.base,
                "commit": provisional.commit,
                "reply": self.path(&job.id, "provisional.md")?,
                "diff": self.path(&job.id, "provisional.diff")?,
                "note": PROVISIONAL_NOTE,
            });
        }
        if let Some(review) = job.reviews.last() {
            view["review"] = json!({"commit": review.commit, "verdict": review.verdict});
        }
        let tags = job.review_tags();
        if !tags.is_empty() {
            view["reviewed"] = json!(tags);
        }
        if let Some(auto) = &job.auto_review {
            view["auto_review"] = json!(auto);
        }
        if job.status == Status::Review
            && let Some(reason) = &job.review_reason
        {
            view["review_reason"] = reason.as_str().into();
        }
        if !job.warnings.is_empty() {
            view["warnings"] = json!(job.warnings);
        }
        if let Some(fresh) = job.fresh_session {
            view["fresh_session"] = json!(fresh);
        }
        if job.partial_work {
            view["partial_work"] = true.into();
        }
        if let Some(worker) = job.worker.as_ref().and_then(WorkerCall::record) {
            view["worker"] = worker;
        }
        if let Some(deviations) = &job.shell_deviations {
            view["shell_deviations"] = json!(deviations);
        }
        if let Some(conversation) = job.conversation {
            view["conversation"] = json!(conversation);
        }
        if !job.parents.is_empty() {
            view["parents"] = json!(job.parents);
        }
        if job.status == Status::Merging
            && let Some(reason) = &job.parent_wait
        {
            view["parent_wait"] = reason.as_str().into();
        }
        add_stop_facts(&mut view, job);
        Ok(view)
    }
}

/// Why a job waits whose conflict resolution holds room commits that a reset took off the branch.
const RESTORES_DISCARDED: &str = "its conflict resolution holds room changes that the room branch \
                                  discarded since, and landing it would bring them back";

/// Why a job whose patch was replayed without a parent waits for the leader, naming the parents
/// that did not land. `None` when it dropped none.
fn without_parents(worktree: &crate::workspace::Worktree) -> Option<String> {
    let dropped = worktree.dropped_parents();
    let names = dropped
        .iter()
        .map(|parent| format!("job {} ({})", parent.job, parent.why));
    (!dropped.is_empty()).then(|| {
        format!(
            "it was written on work that did not land, and its patch was replayed without it: {}",
            first_few(names, dropped.len())
        )
    })
}

/// The first three of `total` items on one short line, and how many more there are.
fn first_few(items: impl Iterator<Item = String>, total: usize) -> String {
    let shown: Vec<String> = items
        .take(3)
        .map(|item| {
            let line = item.split_whitespace().collect::<Vec<_>>().join(" ");
            line.chars().take(60).collect()
        })
        .collect();
    match total.saturating_sub(shown.len()) {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

/// Moves an approved job from review into the merge queue. The wait for the review is not
/// runtime.
fn start_approved_merge(job: &mut Job, approved_at: DateTime<Utc>) {
    let now = Utc::now();
    if let Some(finished) = job.finished.take() {
        job.started += (now - finished).max(chrono::Duration::zero());
    }
    job.merge_started = Some(now);
    job.status = Status::Merging;
    job.phase = Some("queued".into());
    job.stages.record_review_approved(approved_at);
    job.stages.record_entered_merge_queue(now);
}

fn review_verdict(action: ReviewAction, reason: &str) -> Result<ReviewVerdict> {
    let reason = reason.trim();
    ensure!(!reason.is_empty(), "give a reason for the review decision");
    Ok(ReviewVerdict {
        action,
        reason: reason.into(),
        at: Utc::now(),
        log_offset: None,
    })
}

/// The C13 fields of a job view or result: `stop`, `work`, the ask in `message`, and where a
/// `from_saved` job started.
fn add_stop_facts(view: &mut Value, job: &Job) {
    if let Some(stop) = &job.stop {
        view["stop"] = json!(stop);
    }
    if let Some(work) = &job.work {
        view["work"] = json!(work);
    }
    if let Some(message) = stopped_message(job) {
        view["message"] = message.into();
    }
    if let Some(parent) = &job.from_saved {
        view["from_saved"] = parent.clone().into();
        view["chain"] = json!(job.chain);
        view["depth"] = (job.chain.len() + 1).into();
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.is_empty())
}

/// Seconds a job has run: a queued or waiting job shows zero and the merge queue wait does not
/// count.
pub fn elapsed(
    status: Status,
    started: DateTime<Utc>,
    finished: Option<DateTime<Utc>>,
    merge_started: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> i64 {
    if matches!(status, Status::Queued | Status::Waiting) {
        return 0;
    }
    // Waiting in the merge queue does not count toward runtime.
    let end = match (status, merge_started) {
        (Status::Merging, Some(merging)) => merging,
        _ => finished.unwrap_or(now),
    };
    (end - started).num_seconds().max(0)
}

fn project(job: &mut Job, jobs_dir: &Path, now: DateTime<Utc>) -> bool {
    let mut changed = false;
    if job.status == Status::Handoff
        && let Some(finished) = handoff_finished(&handoff_result(jobs_dir, &job.id), job.started)
    {
        job.status = Status::Done;
        job.finished = Some(finished);
        job.stages.record_ended(finished);
        job.stale = true;
        changed = true;
    }
    if job.status == Status::Handoff && now - job.started > HANDOFF_TTL {
        job.status = Status::Failed;
        job.error = Some(HANDOFF_EXPIRED_ERROR.into());
        job.mark_finished(now);
        job.stages.record_ended(now);
        job.stale = true;
        changed = true;
    }
    if (job.status.seated() || job.stopping || job.status == Status::Queued)
        && !runner_alive(jobs_dir, &job.id, job.pid, job.birth_here())
    {
        if job.stopping {
            job.stopping = false;
        } else if job.in_revision() {
            job.interrupt_revision(now);
            job.stale = true;
        } else {
            job.stop_queue_clock(now);
            job.status = Status::Failed;
            job.error = Some("stale job: runner exited without recording a result".into());
            job.mark_finished(now);
            job.stages.record_ended(now);
            job.plan = None;
            job.stale = true;
        }
        changed = true;
    }
    // The process that merges (the runner, or `roomia merge retry`, which takes over `pid`) died.
    // Without this the job stays `merging` until another merge happens to recover its queue
    // entry, and `wait`, plan dispatch and `merge retry` all stall on it.
    if job.status == Status::Merging && !runner_alive(jobs_dir, &job.id, job.pid, job.birth_here())
    {
        job.status = Status::Blocked;
        job.error = Some(MERGE_INTERRUPTED_ERROR.into());
        finish_merge_timing_at(job, now);
        job.stages.record_ended(now);
        job.plan = None;
        job.stale = true;
        changed = true;
    }
    changed |= project_landed_outside(job, jobs_dir, now);
    changed
}

/// Counts one merge queue test run of `job` and, when that ends the rounds, puts the `check`
/// result on its saved result. The caller keeps the returned rounds and saves the job.
fn count_queue_test(
    job: &mut Job,
    policy: &CheckPolicy,
    cannot_resume: Option<&str>,
    run: CheckRun,
) -> (Next, Rounds) {
    let mut rounds = job.fix_rounds.clone().unwrap_or_default();
    if rounds.resumes == 0 {
        let tokens = |name: &str| {
            job.result
                .as_ref()
                .and_then(|result| result[name].as_u64())
                .unwrap_or_default()
        };
        rounds.tokens = tokens("input_tokens").saturating_add(tokens("output_tokens"));
    }
    let limits = Limits {
        max_resumes: policy.max_resumes,
        stop_without_progress: policy.stop_without_progress,
        // The rounds get their own allowance; what the first run used never refuses one.
        budget: policy.token_budget.then(|| fix_allowance(rounds.tokens)),
    };
    let next = rounds.after(&limits, cannot_resume, run);
    if let Next::Ended(outcome) = &next
        && outcome.state != GateState::Skipped
        && let Some(result) = job.result.as_mut().and_then(Value::as_object_mut)
    {
        result.insert("check".into(), outcome.to_value());
    }
    (next, rounds)
}

/// Puts a merge outcome into the job's warning and saved result (`merge`,
/// `worktree_merge_blocked`, the merge part of `warning`), keeping the rest of the warning.
fn apply_merge_result(job: &mut Job, outcome: &MergeOutcome, merge: &Value) -> Result<()> {
    let landed = outcome.state.landed();
    let warning = crate::adapter::merge_warning(outcome);
    let previous_warning = std::mem::replace(&mut job.workspace_warning, warning.clone());
    if let Some(result) = &mut job.result {
        let result = result.as_object_mut().context("missing job result")?;
        let old_warning = result.get("warning").and_then(Value::as_str);
        let remaining = match (old_warning, previous_warning.as_deref()) {
            (Some(old), Some(previous)) if old == previous => None,
            (Some(old), Some(previous)) => Some(
                old.strip_prefix(previous)
                    .and_then(|suffix| suffix.strip_prefix('\n'))
                    .unwrap_or(old),
            ),
            (old, _) => old,
        };
        let warning = match (warning, remaining) {
            (Some(warning), Some(remaining)) => Some(format!("{warning}\n{remaining}")),
            (Some(warning), None) => Some(warning),
            (None, remaining) => remaining.map(str::to_owned),
        };
        result.insert("merge".into(), merge.clone());
        if landed {
            result.remove("worktree_merge_blocked");
        } else {
            result.insert("worktree_merge_blocked".into(), true.into());
        }
        if let Some(warning) = warning {
            result.insert("warning".into(), warning.into());
        } else {
            result.remove("warning");
        }
    }
    Ok(())
}

/// Issue 123: a blocked job whose merge did not land, but whose work the room branch now holds
/// (`landed_outside::detect`, cached by the branch head), reads as done with a
/// `landed_outside` merge outcome. Only jobs with a recorded job head are checked.
fn project_landed_outside(job: &mut Job, jobs_dir: &Path, now: DateTime<Utc>) -> bool {
    if job.status != Status::Blocked || job.merge_landed() {
        return false;
    }
    let Some(previous) = job.merge.clone() else {
        return false;
    };
    let Some(head) = previous["head"].as_str() else {
        return false;
    };
    let Some(room) = jobs_dir.parent().and_then(|dir| Room::open(dir).ok()) else {
        return false;
    };
    let source = serde_json::from_value(previous["source"].clone()).ok();
    let Some(landing) =
        crate::landed_outside::detect(&room, &job.id, head, source.as_ref(), Some(&previous))
    else {
        return false;
    };
    let mut outcome = landing.outcome(head);
    outcome.log = serde_json::from_value(previous["log"].clone()).ok();
    outcome.source = source;
    let merge = outcome.to_value();
    if apply_merge_result(job, &outcome, &merge).is_err() {
        return false;
    }
    job.merge = Some(merge);
    job.status = Status::Done;
    job.stages.record_ended(now);
    job.error = None;
    job.stale = true;
    true
}

/// The error of a merge whose process died; `roomia merge retry` can reopen it, and a queue
/// recovery that finishes it later still records the outcome.
pub(crate) const MERGE_INTERRUPTED_ERROR: &str =
    "merge interrupted: the process merging this job exited; run `roomia merge retry` to land it";

/// The error of a send-back whose process died. Its commit has no approval, so
/// `roomia merge retry` asks for a new leader review instead of landing it.
const REVISION_INTERRUPTED_ERROR: &str = "revision interrupted: the process running the \
    send-back exited; run `roomia merge retry` to bring the checkout back to leader review";

fn finish_merge_timing_at(job: &mut Job, now: DateTime<Utc>) {
    job.mark_finished(now);
    if let (Some(merging), Some(finished)) = (job.merge_started.take(), job.finished) {
        // Time in the merge queue is neither runtime nor an estimate sample.
        let waited = (finished - merging).max(chrono::Duration::zero());
        job.started += waited;
        *job.merge_seconds.get_or_insert(0.0) += waited.num_milliseconds() as f64 / 1000.0;
    }
}

/// How `Worktree::recovery` starts; older records only say a checkout was kept this way.
const RETAINED_PREFIX: &str = "Job worktree retained at ";

fn has_retained_worktree(job: &Job) -> bool {
    job.work.is_some()
        || job
            .workspace_warning
            .as_deref()
            .is_some_and(|warning| warning.starts_with(RETAINED_PREFIX))
}

/// The limit errors: a refusal or stop for quota, a cap or the hard token cap. Without a `stop`
/// record (refused before any work) the job ends `limit_hit`.
pub(crate) fn is_limit(error: &anyhow::Error) -> bool {
    provider_refusal(error).is_some()
        || error.is::<crate::quota::LimitReached>()
        || error.is::<crate::share_watch::ShareReached>()
        || error.is::<crate::roles::HardCapReached>()
}

fn stop_lesson(error: &anyhow::Error) -> Option<&'static str> {
    if error.is::<crate::adapter::CallTimeout>() {
        Some("Agent stopped at the timeout.")
    } else if error.is::<crate::quota::LimitReached>()
        || error.is::<crate::share_watch::ShareReached>()
        || provider_refusal(error).is_some()
    {
        Some("Agent stopped for quota.")
    } else {
        None
    }
}

/// Totals of the `cargo test` summary lines quoted in a reply
/// (`test result: ok. 5 passed; 0 failed; 2 ignored; ...`), so "tests pass" never hides tests
/// that failed or were ignored or skipped (for example inside a sandbox).
pub(crate) fn test_counts(text: &str) -> Option<String> {
    let CargoTestCounts {
        runs,
        passed,
        failed,
        ignored,
    } = cargo_test_counts(text);
    (runs > 0).then(|| {
        format!(
            "{passed} passed, {failed} failed, {ignored} ignored or skipped \
             (from {runs} cargo test summary lines in the reply)"
        )
    })
}

#[derive(Default)]
struct CargoTestCounts {
    runs: usize,
    passed: u64,
    failed: u64,
    ignored: u64,
}

fn cargo_test_counts(text: &str) -> CargoTestCounts {
    let mut totals = CargoTestCounts::default();
    for line in text.lines() {
        let Some((_, summary)) = line.split_once("test result: ") else {
            continue;
        };
        let mut counts = BTreeMap::new();
        for part in summary.split(';') {
            let mut words = part.split_whitespace().rev();
            if let (Some(label), Some(Ok(count))) = (words.next(), words.next().map(str::parse)) {
                counts.insert(label, count);
            }
        }
        if let (Some(p), Some(f)) = (counts.get("passed"), counts.get("failed")) {
            totals.runs += 1;
            totals.passed = totals.passed.saturating_add(*p);
            totals.failed = totals.failed.saturating_add(*f);
            totals.ignored = totals
                .ignored
                .saturating_add(counts.get("ignored").copied().unwrap_or_default());
        }
    }
    totals
}

/// One line saying whether an overrun counted as an estimating mistake or as an error.
fn overrun_line(overrun: &Value) -> String {
    let seconds = |key: &str| overrun[key].as_f64().unwrap_or_default();
    let ran = format!(
        "ran {:.0}s against a {:.0}s limit ({:.1}x)",
        seconds("actual_s"),
        seconds("limit_s"),
        seconds("ratio")
    );
    if overrun["kind"] == "estimate" {
        format!(
            "Overrun, counted as an estimating mistake: {ran}; the next margin for this agent and role grows."
        )
    } else {
        format!("Overrun, counted as an error and not learned from: {ran}.")
    }
}

fn handoff_path(room: &Path, id: &str, extension: &str) -> PathBuf {
    room.join("deliverables")
        .join("handoff")
        .join(format!("{id}.{extension}"))
}

fn handoff_result(jobs_dir: &Path, id: &str) -> PathBuf {
    jobs_dir
        .with_file_name("deliverables")
        .join("handoff")
        .join(format!("{id}.result.md"))
}

fn handoff_finished(path: &Path, started: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(DateTime::<Utc>::from(meta.modified().ok()?).max(started))
}

fn read_handoff_reply(path: &Path) -> Result<String> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "handoff reply must be a regular file"
    );
    let mut file = roomia_platform::fs::open_nofollow(path, OpenOptions::new().read(true))?;
    ensure!(
        file.metadata()?.is_file(),
        "handoff reply must be a regular file"
    );
    let mut reply = String::new();
    file.read_to_string(&mut reply)?;
    Ok(reply)
}

/// Starts `roomia vault garden --auto` detached after a landing queued vault work (issue 184).
/// The pass decides by itself whether anything runs — the day's tokens, the free chairs, its
/// own lock — and the landing never waits on it: a spawn failure only warns.
fn kick_auto_garden(room: &Path) {
    let Some(runner) = runner_path(env::current_exe().ok().as_deref(), env::var_os("PATH")) else {
        return;
    };
    let log = || {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(room.join("vault-garden-auto.log"))
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null())
    };
    let mut command = Command::new(runner);
    command
        .arg("--room")
        .arg(room)
        .args(["vault", "garden", "--auto"])
        .stdin(Stdio::null())
        .stdout(log())
        .stderr(log());
    if let Err(error) =
        detach(&mut command).and_then(|()| command.spawn().map(|_| ()).map_err(anyhow::Error::from))
    {
        eprintln!("Warning: could not start the auto garden after a landing: {error:#}");
    }
}

/// Starts `roomia vault explain --auto` detached after a landing queued changed wiki parts.
/// The landing never waits on it and never fails when it cannot run.
fn kick_auto_wiki(room: &Path) {
    let Some(runner) = runner_path(env::current_exe().ok().as_deref(), env::var_os("PATH")) else {
        return;
    };
    let log = || {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(room.join("vault-wiki-auto.log"))
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null())
    };
    let mut command = Command::new(runner);
    command
        .arg("--room")
        .arg(room)
        .args(["vault", "explain", "--auto"])
        .stdin(Stdio::null())
        .stdout(log())
        .stderr(log());
    if let Err(error) =
        detach(&mut command).and_then(|()| command.spawn().map(|_| ()).map_err(anyhow::Error::from))
    {
        eprintln!("Warning: could not start the wiki refresh after a landing: {error:#}");
    }
}

/// `roomia job-run ID` in a session of its own, with its errors in the job log.
fn runner_command(runner: &Path, room: &Room, id: &str, log: File) -> Result<Command> {
    let mut command = Command::new(runner);
    command
        .arg("--room")
        .arg(room.path())
        .args(["job-run", id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    detach(&mut command)?;
    Ok(command)
}

/// A runner no saved record names yet. Dropping it kills and reaps the process.
struct SpawnedRunner(Option<Child>);

impl SpawnedRunner {
    fn id(&self) -> u32 {
        self.0.as_ref().map_or(0, Child::id)
    }

    /// Lets the runner work on its own. Call it once the record names the runner.
    fn release(mut self) {
        if let Some(mut child) = self.0.take() {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

impl Drop for SpawnedRunner {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The roomia program to run again. `current_exe` ends in ` (deleted)` once the binary has been
/// replaced; the file now at that path is used, else `roomia` on `path`.
#[doc(hidden)]
pub fn runner_path(current: Option<&Path>, path: Option<OsString>) -> Option<PathBuf> {
    let executable = |path: &Path| {
        path.metadata()
            .is_ok_and(|meta| roomia_platform::fs::is_executable(path, &meta))
    };
    if let Some(current) = current {
        let current = current.as_os_str();
        let bytes = roomia_platform::fs::os_str_to_bytes(current);
        let real = match bytes.strip_suffix(b" (deleted)") {
            Some(real) => roomia_platform::fs::path_from_bytes(real).into_owned(),
            None => PathBuf::from(current),
        };
        let real = real.as_path();
        if executable(real) {
            return Some(real.to_owned());
        }
    }
    // Only absolute folders: a relative one would be looked up from wherever roomia runs, which
    // can be a checkout an agent writes.
    env::split_paths(&path?)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| roomia_platform::fs::program_in(&dir, "roomia".as_ref()))
}

fn push_text(text: &mut String, part: &str, limit: usize) {
    if limit == 0 || part.is_empty() {
        return;
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(part);
    if let Some((index, _)) = text.char_indices().rev().nth(limit) {
        let start = index + text[index..].chars().next().unwrap().len_utf8();
        text.drain(..start);
    }
}

fn progress_event(line: &[u8]) -> Option<Value> {
    let event: Value = serde_json::from_slice(line).ok()?;
    (event["type"].is_string()
        || event["conversation_id"].is_string()
        || matches!(event["event"].as_str(), Some("step_update" | "result")))
    .then_some(event)
}

fn progress_text(event: &Value) -> (bool, impl Iterator<Item = &str>) {
    // Claude repeats the streamed answer in its result.
    let result = claude::result_text(event);
    let streamed = result.is_none().then(|| {
        codex::event_text(event)
            .or_else(|| opencode::event_text(event))
            .or_else(|| agy::event_text(event))
            .into_iter()
            .chain(claude::assistant_text(event))
    });
    (
        result.is_some(),
        result.into_iter().chain(streamed.into_iter().flatten()),
    )
}

fn progress(path: &Path, completed_reply: Option<&Path>, limit: usize) -> Result<Value> {
    let mut text = String::new();
    let mut events = 0;
    let mut text_events = 0;
    match File::open(path) {
        Ok(file) => {
            let mut reader = BufReader::new(file);
            let mut line = Vec::new();
            while reader.read_until(b'\n', &mut line)? != 0 {
                if let Some(event) = progress_event(&line) {
                    events += 1;
                    let (replaces, parts) = progress_text(&event);
                    if replaces {
                        text.clear();
                    }
                    let mut has_text = false;
                    for part in parts {
                        push_text(&mut text, part, limit);
                        has_text |= !part.is_empty();
                    }
                    text_events += usize::from(has_text);
                }
                line.clear();
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if limit > 0
        && text.is_empty()
        && let Some(path) = completed_reply
    {
        push_text(&mut text, &fs::read_to_string(path)?, limit);
    }
    Ok(json!({"text": text, "events": events, "text_events": text_events}))
}

/// The last nonempty line of provider progress in the trailing bytes of a job log.
pub(crate) fn progress_tail(path: &Path, max_bytes: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    let mut partial = false;
    if start > 0 {
        // A tail starting just after a newline already begins on a complete record.
        file.seek(SeekFrom::Start(start - 1)).ok()?;
        let mut previous = [0];
        file.read_exact(&mut previous).ok()?;
        partial = previous[0] != b'\n';
    }
    let mut reader = BufReader::new(file.take(len - start));
    let mut line = Vec::new();
    if partial {
        reader.read_until(b'\n', &mut line).ok()?;
        line.clear();
    }

    let mut last = None;
    while reader.read_until(b'\n', &mut line).ok()? != 0 {
        if let Some(event) = progress_event(&line) {
            let (_, parts) = progress_text(&event);
            if let Some(text) = parts
                .flat_map(str::lines)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .last()
            {
                last = Some(text.chars().take(200).collect());
            }
        }
        line.clear();
    }
    last
}

thread_local! {
    static OUTPUT: RefCell<Option<JobOutput>> = const { RefCell::new(None) };
}

struct JobOutput {
    id: String,
    log: File,
    cancellable: bool,
    cli: CliProgress,
    log_error: Option<io::Error>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct CliProgress {
    pub spawned: bool,
    pub succeeded: bool,
    pub replied: bool,
    pub retry_safe: bool,
}

pub(crate) fn update_cli(update: impl FnOnce(&mut CliProgress)) {
    OUTPUT.with_borrow_mut(|output| {
        if let Some(output) = output {
            update(&mut output.cli);
        }
    });
}

pub(crate) fn cli_progress() -> CliProgress {
    OUTPUT.with_borrow(|output| {
        output
            .as_ref()
            .map_or_else(CliProgress::default, |output| output.cli)
    })
}

pub fn fallback_allowed() -> bool {
    cli_progress().retry_safe
}

pub(crate) fn take_log_error() -> Result<()> {
    OUTPUT.with_borrow_mut(|output| {
        match output.as_mut().and_then(|output| output.log_error.take()) {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    })
}

pub(crate) fn observe_cli_output(line: &[u8]) {
    let has_text = match serde_json::from_slice::<Value>(line) {
        Ok(event) => claude::result_text(&event)
            .or_else(|| codex::event_text(&event))
            .or_else(|| opencode::event_text(&event))
            .or_else(|| agy::event_text(&event))
            .into_iter()
            .chain(claude::assistant_text(&event))
            .any(|text| !text.trim().is_empty()),
        Err(_) => line.iter().any(|byte| !byte.is_ascii_whitespace()),
    };
    if has_text {
        update_cli(|cli| cli.replied = true);
    }
}

fn job_seed() -> u32 {
    RandomState::new().hash_one(Utc::now()) as u32 % ID_SPACE
}

#[cfg(test)]
pub(crate) fn with_test_output<T>(
    id: &str,
    log: File,
    cancellable: bool,
    run: impl FnOnce() -> T,
) -> T {
    with_output(id, log, cancellable, run)
}

#[cfg(test)]
#[cfg(unix)]
pub(crate) struct UmaskGuard {
    previous: nix::sys::stat::Mode,
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
#[cfg(unix)]
impl Drop for UmaskGuard {
    fn drop(&mut self) {
        nix::sys::stat::umask(self.previous);
    }
}

/// Sets the process umask to 0 under a lock and restores the previous mask on drop.
#[cfg(test)]
#[cfg(unix)]
pub(crate) fn test_umask_zero() -> UmaskGuard {
    static LOCK: Mutex<()> = Mutex::new(());
    let lock = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let previous = nix::sys::stat::umask(nix::sys::stat::Mode::empty());
    UmaskGuard {
        previous,
        _lock: lock,
    }
}

fn with_output<T>(id: &str, log: File, cancellable: bool, run: impl FnOnce() -> T) -> T {
    let previous = OUTPUT.replace(Some(JobOutput {
        id: id.into(),
        log,
        cancellable,
        cli: CliProgress::default(),
        log_error: None,
    }));
    let result = run();
    OUTPUT.set(previous);
    result
}

pub(crate) fn active() -> bool {
    OUTPUT.with_borrow(Option::is_some)
}

pub(crate) fn current_id() -> Option<String> {
    OUTPUT.with_borrow(|current| current.as_ref().map(|job| job.id.clone()))
}

pub(crate) fn cancellable() -> bool {
    OUTPUT.with_borrow(|current| current.as_ref().is_some_and(|job| job.cancellable))
}

pub(crate) fn output(bytes: &[u8]) {
    OUTPUT.with_borrow_mut(|output| {
        if let Some(output) = output
            && output.log_error.is_none()
            && let Err(error) = output.log.write_all(&redact_secrets(bytes))
        {
            output.log_error = Some(error);
        }
    });
}

/// Hides obvious credentials (Authorization headers, bearer tokens, `sk-` keys) before provider
/// output reaches a job log.
pub(crate) fn redact_secrets(bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    use regex::bytes::Regex;
    static PATTERNS: LazyLock<[(Regex, &str); 3]> = LazyLock::new(|| {
        [
            (
                Regex::new(
                    r#"(?i)(authorization["']?\s*[:=]\s*["']?)(?:(?:bearer|basic|token)\s+)?[^\s"',;]+"#,
                )
                .expect("valid pattern"),
                "${1}[redacted]",
            ),
            (
                Regex::new(r"(?i)\bbearer\s+[A-Za-z0-9._~+/=-]{8,}").expect("valid pattern"),
                "Bearer [redacted]",
            ),
            (
                Regex::new(r"\bsk-[A-Za-z0-9_-]{16,}").expect("valid pattern"),
                "sk-[redacted]",
            ),
        ]
    });
    let mut text = std::borrow::Cow::Borrowed(bytes);
    for (pattern, replacement) in PATTERNS.iter() {
        let changed = match pattern.replace_all(&text, replacement.as_bytes()) {
            std::borrow::Cow::Owned(changed) => Some(changed),
            std::borrow::Cow::Borrowed(_) => None,
        };
        if let Some(changed) = changed {
            text = std::borrow::Cow::Owned(changed);
        }
    }
    text
}

pub fn check_cancelled() -> Result<()> {
    ensure!(!roomia_platform::process::stop_requested(), "job cancelled");
    #[cfg(test)]
    ensure!(!TEST_STOP.get(), "job cancelled");
    Ok(())
}

// A stop request for one test thread: the process flag would cancel its neighbours too.
#[cfg(test)]
thread_local! {
    static TEST_STOP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn cancelled_record(room: &Path, id: &str) -> bool {
    let Ok(bytes) = fs::read(room.join("jobs").join(format!("{id}.json"))) else {
        return false;
    };
    serde_json::from_slice::<Value>(&bytes)
        .is_ok_and(|job| job["status"] == "failed" && job["error"] == CANCELLED_ERROR)
}

/// Whether the leader closed, acknowledged or dismissed the job, see [`Job::closed`].
pub(crate) fn closed_record(room: &Path, id: &str) -> bool {
    let Ok(bytes) = fs::read(room.join("jobs").join(format!("{id}.json"))) else {
        return false;
    };
    serde_json::from_slice::<Job>(&bytes).is_ok_and(|job| job.closed())
}

#[cfg(target_os = "linux")]
pub(crate) fn process_birth(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn process_birth(pid: u32) -> Option<u64> {
    roomia_platform::process::birth(pid)
}

/// How long a runner lock file may exist unlocked before an invisible pid counts as dead: the
/// parent creates the file just before the runner starts and takes the lock.
const RUNNER_START_GRACE: Duration = Duration::from_secs(5);
const RUNNER_LOCK_FORMAT: &[u8] = b"ofd\n";

#[cfg(target_os = "linux")]
use crate::state::exclusive_lock_request as runner_lock_request;

fn runner_lock_held(file: &File) -> bool {
    #[cfg(target_os = "linux")]
    if crate::state::ofd_lock_held(file).unwrap_or(false) {
        return true;
    }

    // Empty files were used by older runners holding a BSD flock; elsewhere every runner
    // holds the advisory lock.
    if !cfg!(target_os = "linux") || file.metadata().is_ok_and(|meta| meta.len() == 0) {
        match file.try_lock_file_shared() {
            Err(TryLockError::WouldBlock) => return true,
            Ok(()) => {
                let _ = file.unlock_file();
            }
            Err(TryLockError::Error(_)) => {}
        }
    }
    false
}

/// `PID 12 (codex)`: a process named for a message that says what blocks an operation.
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn process_name(pid: u32) -> String {
    #[cfg(target_os = "linux")]
    if let Some(name) = roomia_platform::process::exe_name(pid) {
        return format!("PID {pid} ({})", name.trim());
    }
    format!("PID {pid}")
}

/// `PID 12 (roomia), PID 40 (git)`: the processes holding a lock on `file`, or `None` when
/// none can be seen.
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn lock_holder_names(file: &File) -> Option<String> {
    let names: Vec<String> = roomia_platform::lock::holders(file)
        .into_iter()
        .map(process_name)
        .collect();
    (!names.is_empty()).then(|| names.join(", "))
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn check_rename(room: &Path) -> Result<()> {
    #[derive(Deserialize)]
    struct Runner {
        status: Status,
        pid: u32,
        birth: Option<u64>,
        boot: Option<u64>,
    }

    let directory = room.join("jobs");
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let path = entry.path();
        match path.extension().and_then(OsStr::to_str) {
            Some("run") => {
                ensure!(
                    entry.file_type()?.is_file(),
                    "invalid runner lock {}",
                    path.display()
                );
                let file = File::open(&path)?;
                if runner_lock_held(&file) {
                    // Older runners left the file empty and held a BSD flock.
                    let kind = if file.metadata()?.len() == 0 {
                        "legacy runner"
                    } else {
                        "runner"
                    };
                    let holder = lock_holder_names(&file)
                        .unwrap_or_else(|| "a process this user cannot see".into());
                    bail!(
                        "rename job {} is still live: deferred while {kind} {holder} holds it",
                        path.display()
                    );
                }
            }
            Some("json") => {
                use crate::room_locator::journal::FileEdit;
                let runner: Runner = serde_json::from_slice(&FileEdit::read(&path)?)
                    .with_context(|| format!("reading job record {}", path.display()))?;
                let id = path
                    .file_stem()
                    .and_then(OsStr::to_str)
                    .context("invalid job record name")?;
                // A handoff's result is written by a separate app to a path in the room.
                ensure!(
                    runner.status != Status::Handoff,
                    "rename job {id} is still live: deferred while its handoff waits for a \
                     result file in the room"
                );
                let birth = birth_here(runner.birth, runner.boot);
                let live = runner.status.pending()
                    && runner.pid != 0
                    && (runner_alive(&directory, id, runner.pid, birth)
                        || (birth.is_none() && same_process(runner.pid, None)));
                ensure!(
                    !live,
                    "rename job {id} is still live: deferred while its runner {} works",
                    process_name(runner.pid)
                );
            }
            _ => {}
        }
    }
    Ok(())
}

/// Recovery output should link to the patch at the new room path. The external checkout and
/// the job's branch keep their original names.
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn prepare_rename(
    location: &crate::room_locator::RoomLocation,
) -> Result<Vec<crate::room_locator::journal::FileEdit>> {
    use crate::room_locator::journal::FileEdit;

    let mut edits = Vec::new();
    for entry in fs::read_dir(location.recorded_room.join("jobs"))? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let before = FileEdit::read(&path)?;
        let mut record: Value = serde_json::from_slice(&before)?;
        if let Some(patch) = record.pointer_mut("/work/patch").and_then(|value| {
            let before = Path::new(value.as_str()?);
            let after = location.remap_path(before);
            (after != before).then_some((value, after))
        }) {
            *patch.0 = serde_json::to_value(patch.1)?;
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

/// The scoped liveness lock of a handed-off runner — a review revision
/// ([`Jobs::run_handed_off_revision`]) or an approved merge
/// (`merge_queue::run_handed_off_approval`) — at `<id>.handoff-<pid>` in the jobs directory.
/// It is named for the runner's pid so an earlier dead runner's queue entry still reads dead,
/// and it is distinct from `<id>.run`, which the merge queue reads as the sign that every entry
/// of the job is alive.
pub(crate) fn handoff_lock_path(jobs_dir: &Path, id: &str, pid: u32) -> PathBuf {
    jobs_dir.join(format!("{id}.handoff-{pid}"))
}

/// Creates the scoped liveness file before the record names the runner's pid, so a reader in
/// another PID namespace sees the startup grace rather than a dead runner.
fn create_handoff_lock(jobs_dir: &Path, id: &str, pid: u32) -> Result<()> {
    roomia_platform::fs::write_private(&handoff_lock_path(jobs_dir, id, pid), RUNNER_LOCK_FORMAT)
        .context("could not create the handoff liveness lock")
}

/// Marks the handed-off runner `pid` alive on its scoped lock until the file is dropped (or the
/// process exits). `jobs_dir` is the room's `jobs` directory.
#[cfg(target_os = "linux")]
pub(crate) fn hold_handoff_lock(jobs_dir: &Path, id: &str, pid: u32) -> Result<File> {
    use nix::{
        errno::Errno,
        fcntl::{FcntlArg, fcntl},
    };

    let file =
        roomia_platform::fs::open_private_append(&handoff_lock_path(jobs_dir, id, pid), true)?;
    match fcntl(&file, FcntlArg::F_OFD_SETLK(&runner_lock_request())) {
        Ok(_) => Ok(file),
        Err(Errno::EACCES | Errno::EAGAIN) => bail!("job {id} already has a handed-off runner"),
        Err(error) => Err(error.into()),
    }
}

/// Elsewhere an advisory lock on the same file marks the handed-off runner alive.
#[cfg(not(target_os = "linux"))]
pub(crate) fn hold_handoff_lock(jobs_dir: &Path, id: &str, pid: u32) -> Result<File> {
    let file = roomia_platform::fs::create_private(
        OpenOptions::new().create(true).read(true).append(true),
    )
    .open(handoff_lock_path(jobs_dir, id, pid))?;
    match file.try_lock_file() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => bail!("job {id} already has a handed-off runner"),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Waits until no open file description holds the runner lock at `path`. A process that a
/// concurrent test spawns while the lock is held inherits the descriptor (fork copies the fd
/// table) and keeps the lock until it execs or closes it, so the lock can outlive the `File`
/// for a moment.
#[cfg(test)]
pub(crate) fn wait_until_unlocked(path: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while runner_lock_held(&File::open(path)?) {
        ensure!(
            Instant::now() < deadline,
            "{} is still locked",
            path.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Whether a runner lock file is held, or young enough to belong to a runner still starting.
fn runner_file_alive(file: &File) -> bool {
    runner_lock_held(file)
        || file
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age < RUNNER_START_GRACE)
}

/// Whether the runner of job `id` (records in `jobs_dir`) is alive. On Linux, an observer in another
/// PID namespace can use `<id>.run` — or the scoped `<id>.handoff-<pid>` of a handed-off runner —
/// when it cannot verify the runner's PID and birth time.
pub(crate) fn runner_alive(jobs_dir: &Path, id: &str, pid: u32, birth: Option<u64>) -> bool {
    #[cfg(target_os = "linux")]
    if birth.is_some_and(|birth| process_birth(pid) == Some(birth)) {
        return true;
    }
    #[cfg(not(target_os = "linux"))]
    if same_process(pid, birth) {
        return true;
    }
    [
        jobs_dir.join(format!("{id}.run")),
        handoff_lock_path(jobs_dir, id, pid),
    ]
    .into_iter()
    .filter_map(|path| File::open(path).ok())
    .any(|file| runner_file_alive(&file))
}

/// This process, as `Job::leader_call` names it.
fn this_process() -> (u32, Option<u64>) {
    let pid = process::id();
    (pid, process_birth(pid))
}

/// The start time that stands for a process of an earlier boot: no process has it.
const EARLIER_BOOT: u64 = u64::MAX;

/// This boot, as records save it beside a pid and its start time, which repeat after a reboot.
/// `None` where the system names no boot.
pub(crate) fn current_boot() -> Option<u64> {
    static BOOT: OnceLock<Option<u64>> = OnceLock::new();
    *BOOT.get_or_init(|| roomia_platform::crash::boot_id().and_then(|id| parse_boot(&id)))
}

/// The first 64 bits of a boot id written as a UUID.
fn parse_boot(id: &str) -> Option<u64> {
    let digits: String = id
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(16)
        .collect();
    u64::from_str_radix(&digits, 16).ok()
}

/// Whether a record saved in `boot` is from before the last reboot. Records of older versions
/// name no boot and never are.
pub(crate) fn from_earlier_boot(boot: Option<u64>) -> bool {
    boot.zip(current_boot())
        .is_some_and(|(saved, current)| saved != current)
}

/// The saved start time `birth` as this boot reads it, for [`same_process`] and
/// [`runner_alive`].
pub(crate) fn birth_here(birth: Option<u64>, boot: Option<u64>) -> Option<u64> {
    if from_earlier_boot(boot) {
        Some(EARLIER_BOOT)
    } else {
        birth
    }
}

pub(crate) fn same_process(pid: u32, birth: Option<u64>) -> bool {
    if birth == Some(EARLIER_BOOT) {
        return false;
    }
    if let Some(current) = process_birth(pid) {
        return birth.is_none_or(|birth| birth == current);
    }
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        use nix::{errno::Errno, sys::signal::kill, unistd::Pid};
        if fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                Some(
                    stat.rsplit_once(')')?
                        .1
                        .split_whitespace()
                        .next()?
                        .to_owned(),
                )
            })
            .is_some_and(|state| matches!(state.as_str(), "Z" | "X"))
        {
            return false;
        }
        i32::try_from(pid).is_ok_and(|pid| kill(Pid::from_raw(pid), None) != Err(Errno::ESRCH))
    }
    #[cfg(not(target_os = "linux"))]
    {
        roomia_platform::process::is_running(roomia_platform::process::Identity { pid, birth })
    }
}

#[cfg(target_os = "linux")]
fn detach(command: &mut Command) -> Result<()> {
    use std::os::unix::process::CommandExt;
    // setsid is async signal safe between fork and exec.
    unsafe { command.pre_exec(|| nix::unistd::setsid().map(|_| ()).map_err(io::Error::from)) };
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn detach(command: &mut Command) -> Result<()> {
    roomia_platform::process::detach(command);
    Ok(())
}

#[cfg(target_os = "linux")]
fn install_cancel_handler() -> Result<()> {
    crate::platform::linux::install_worker_shutdown()
}

#[cfg(not(target_os = "linux"))]
fn install_cancel_handler() -> Result<()> {
    Ok(roomia_platform::process::install_stop_flag()?)
}

#[cfg(target_os = "linux")]
fn interrupt(job: &Job) -> Result<()> {
    use nix::{
        sys::signal::{Signal, killpg},
        unistd::Pid,
    };
    let pid = job.pid;
    ensure!(pid > 1, "invalid job process group");
    let args = fs::read(format!("/proc/{pid}/cmdline")).context("job runner exited")?;
    let args = args.strip_suffix(b"\0").unwrap_or(&args);
    let mut args = args.rsplit(|byte| *byte == 0);
    ensure!(
        args.next() == Some(job.id.as_bytes())
            && args.next() == Some(b"job-run")
            && process_birth(pid) == job.birth_here(),
        "job runner identity changed"
    );
    // The runner interrupts its active adapter, which kills and reaps the CLI group.
    let group = roomia_platform::process::checked_group(i64::from(pid))?;
    killpg(Pid::from_raw(group), Signal::SIGTERM)?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn interrupt(job: &Job) -> Result<()> {
    use roomia_platform::process::{Identity, Stop, command_line, stop_group};
    let pid = job.pid;
    ensure!(pid > 1, "invalid job process group");
    ensure!(
        job.birth.is_some() && process_birth(pid) == job.birth_here(),
        "job runner identity changed"
    );
    // Where the arguments can be read, they must still name this job's runner.
    if let Some(args) = command_line(pid) {
        let mut args = args.iter().rev();
        ensure!(
            args.next().is_some_and(|arg| arg == job.id.as_str())
                && args.next().is_some_and(|arg| arg == "job-run"),
            "job runner identity changed"
        );
    }
    // The runner interrupts its active adapter, which kills and reaps the CLI group; Windows
    // has no such request, so there the whole tree stops.
    stop_group(
        Identity {
            pid,
            birth: job.birth,
        },
        Stop::Terminate,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_reused_pid_of_an_earlier_boot_is_not_the_saved_process() {
        let pid = process::id();
        let birth = process_birth(pid);
        let current = current_boot().unwrap();
        // The same pid and start time, as a reused id can have after a reboot.
        assert!(same_process(pid, birth_here(birth, Some(current))));
        assert!(!same_process(pid, birth_here(birth, Some(current ^ 1))));
        assert!(!same_process(pid, birth_here(None, Some(current ^ 1))));
        // Records of older versions name no boot and are read as before.
        assert!(same_process(pid, birth_here(birth, None)));
        assert!(same_process(pid, birth_here(None, None)));
    }

    #[test]
    fn a_boot_id_is_saved_as_its_first_64_bits() {
        assert_eq!(
            parse_boot("01234567-89ab-4def-8123-456789abcdef"),
            Some(0x0123_4567_89ab_4def)
        );
        assert_eq!(parse_boot(""), None);
    }

    #[test]
    fn a_brief_adds_only_what_the_call_supplied() {
        let task = "  Fix it.\nKeep the spacing.  \n";
        assert_eq!(Brief::default().prompt(task).as_bytes(), task.as_bytes());
        let blank = Brief {
            goal: Some(" ".into()),
            decided: vec![String::new()],
            done: Some("\n".into()),
            ..Brief::default()
        };
        assert!(blank.is_empty() && !blank.has_goal());
        assert_eq!(blank.prompt(task).as_bytes(), task.as_bytes());

        let brief = Brief {
            goal: Some("Cap the gates".into()),
            decided: vec!["Default 2".into(), "Rejected: a file lock".into()],
            limits: Some("No new files".into()),
            location: Some("merge_queue.rs".into()),
            done: Some("Zero is refused".into()),
        };
        let sections = "Goal: Cap the gates\nDecided:\n- Default 2\n- Rejected: a file lock\n\
                        Limits: No new files\nWhere: merge_queue.rs\nDone when: Zero is refused";
        assert_eq!(brief.prompt(""), sections);
        assert_eq!(
            brief.prompt("Free text"),
            format!("Free text\n\n{sections}")
        );
    }

    #[test]
    fn prompt_parts_partition_unicode_and_legacy_records() -> Result<()> {
        let brief = Brief {
            goal: Some("São Paulo".into()),
            decided: vec!["日本語".into()],
            limits: Some("No secrets".into()),
            ..Brief::default()
        };
        let task = "Tarefa — café";
        let final_prompt = brief.prompt(task);
        let parts = brief.prompt_parts(&final_prompt);
        let mut cursor = 0usize;
        for part in &parts {
            assert_eq!(part.start as usize, cursor, "{part:?}");
            assert!(part.end as usize <= final_prompt.len());
            cursor = part.end as usize;
        }
        assert_eq!(cursor, final_prompt.len());
        assert_eq!(
            &final_prompt.as_bytes()[parts[0].start as usize..parts[0].end as usize],
            "Tarefa — café".as_bytes()
        );

        let mut job = Job::running(
            "legacy".into(),
            "codex",
            &Config::default(),
            "legacy task",
            process::id(),
        );
        let mut value = serde_json::to_value(&job)?;
        value.as_object_mut().unwrap().remove("prompt_parts");
        let legacy: Job = serde_json::from_value(value)?;
        assert_eq!(legacy.task, "legacy task");
        assert!(legacy.prompt_parts.is_none());
        job.prompt_parts = Some(parts);
        let encoded = serde_json::to_string(&job)?;
        assert!(encoded.contains("\"prompt_parts\""));
        assert!(!encoded.contains("São Paulo"));
        Ok(())
    }

    #[test]
    fn job_logs_hide_credentials() {
        let text =
            b"Authorization: Bearer abcdef123456\nkey sk-abcdefghijklmnopqrstuv end\nplain line\n";
        let clean = redact_secrets(text);
        let clean = String::from_utf8_lossy(&clean);
        assert!(!clean.contains("abcdef123456"));
        assert!(!clean.contains("abcdefghijklmnopqrstuv"));
        assert!(clean.contains("plain line"));
        assert!(matches!(
            redact_secrets(b"nothing here"),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    fn history_job(
        jobs: &Jobs,
        id: &str,
        account: Option<&str>,
        session: Option<&str>,
        minute: i64,
    ) -> Result<()> {
        let mut job = Job::running(id.into(), "claude", &Config::default(), id, u32::MAX);
        job.status = Status::Done;
        job.account = account.map(str::to_owned);
        job.session = session.map(str::to_owned);
        job.started = Utc::now() - chrono::Duration::minutes(100 - minute);
        job.finished = Some(job.started + chrono::Duration::minutes(1));
        jobs.save(&job)
    }

    #[test]
    fn job_record_round_trips_declared_access() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let access = JobAccess::declare(
            room.workspace().as_path(),
            vec!["src/main.rs".into()],
            vec!["old.txt".into()],
            vec![],
        )?
        .unwrap();
        let mut job = Job::running("a0001".into(), "claude", &Config::default(), "t", u32::MAX);
        job.access = Some(access.clone());
        jobs.save(&job)?;
        assert_eq!(jobs.read("a0001")?.access, Some(access));
        let raw = fs::read_to_string(jobs.path("a0001", "json")?)?;
        assert!(raw.contains("\"access\""));
        let mut plain = Job::running("a0002".into(), "claude", &Config::default(), "t", u32::MAX);
        plain.access = None;
        jobs.save(&plain)?;
        assert_eq!(jobs.read("a0002")?.access, None);
        let raw = fs::read_to_string(jobs.path("a0002", "json")?)?;
        assert!(!raw.contains("\"access\""));
        Ok(())
    }

    #[test]
    fn session_history_groups_only_the_exact_session() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        history_job(&jobs, "h0001", Some("work"), Some("s1"), 1)?;
        history_job(&jobs, "h0002", Some("work"), Some("s1"), 2)?;
        history_job(&jobs, "h0003", Some("other"), Some("s1"), 3)?;
        history_job(&jobs, "h0004", Some("work"), Some("s2"), 4)?;
        history_job(&jobs, "h0005", Some("work"), Some("s1"), 5)?;
        history_job(&jobs, "h0006", Some("work"), Some(""), 6)?;
        history_job(&jobs, "h0007", Some("work"), Some(""), 7)?;
        history_job(&jobs, "h0008", Some("work"), None, 8)?;
        let ids = |id: &str| -> Result<Vec<String>> {
            Ok(jobs
                .session_history(&room, id)?
                .into_iter()
                .map(|entry| entry.job_id)
                .collect())
        };
        assert_eq!(ids("h0005")?, ["h0001", "h0002", "h0005"]);
        assert_eq!(ids("h0002")?, ["h0001", "h0002"]);
        assert_eq!(ids("h0003")?, ["h0003"]);
        assert_eq!(ids("h0006")?, ["h0006"]);
        assert_eq!(ids("h0007")?, ["h0007"]);
        assert_eq!(ids("h0008")?, ["h0008"]);
        let entry = jobs.session_history(&room, "h0004")?.remove(0);
        assert_eq!(entry.task, "h0004");
        assert_eq!(entry.log_path, jobs.path("h0004", "log")?);
        Ok(())
    }

    #[test]
    fn log_file_finds_the_log_by_id_prefix_and_says_when_there_is_none() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        history_job(&jobs, "h0001", Some("work"), Some("s1"), 1)?;
        let path = jobs.path("h0001", "log")?;
        if path.exists() {
            fs::remove_file(&path)?;
        }
        assert!(jobs.log_file("h0001").is_err());
        fs::write(&path, "line\n")?;
        assert_eq!(jobs.log_file("h00")?, path);
        assert!(jobs.log_file("zzzzz").is_err());
        Ok(())
    }

    #[test]
    fn session_history_sums_costs_and_attaches_revisions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        history_job(&jobs, "h0001", Some("work"), Some("s1"), 1)?;
        let mut job = jobs.read("h0001")?;
        let mut verdict = review_verdict(ReviewAction::SentBack, "tighten it")?;
        verdict.log_offset = Some(42);
        job.reviews.push(ReviewRequest {
            base: "base".into(),
            commit: "commit".into(),
            requested: Utc::now(),
            receipt: None,
            verdict: Some(verdict),
            dropped: None,
            followup: Default::default(),
        });
        jobs.save(&job)?;
        for tokens in [10, 5] {
            room.log_cost(serde_json::from_value(json!({
                "time": Utc::now(), "agent": "claude", "account": "work", "model": null,
                "effort": null, "input_tokens": tokens, "cached_tokens": 1,
                "output_tokens": 2, "seconds": 1.0, "session": "s1", "job": "h0001",
            }))?)?;
        }
        let entry = jobs.session_history(&room, "h0001")?.remove(0);
        assert_eq!(
            entry.usage,
            Usage {
                input_tokens: 15,
                cached_tokens: 2,
                output_tokens: 4
            }
        );
        assert_eq!(entry.revisions.len(), 1);
        assert_eq!(entry.revisions[0].reason, "tighten it");
        assert_eq!(entry.revisions[0].at_offset, Some(42));
        Ok(())
    }

    #[test]
    fn a_snapshot_reads_again_only_what_changed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().to_owned());
        let write = |id: &str, task: &str| {
            let record = json!({
                "id": id, "agent": "codex", "status": "done", "task": task,
                "started": "2026-12-01T10:00:00Z", "finished": "2026-12-01T10:05:00Z", "pid": 0,
            });
            atomic_write(
                &temp.path().join(format!("{id}.json")),
                record.to_string().as_bytes(),
            )
        };
        let tasks = || -> Result<Vec<String>> {
            let mut tasks: Vec<_> = jobs
                .records_cached()?
                .into_iter()
                .map(|job| job.task)
                .collect();
            tasks.sort();
            Ok(tasks)
        };
        write("j1", "one")?;
        write("j2", "two")?;
        assert_eq!(tasks()?, ["one", "two"]);
        // Same size, so only the time and inode tell the records apart.
        write("j1", "ten")?;
        assert_eq!(tasks()?, ["ten", "two"]);
        fs::remove_file(temp.path().join("j2.json"))?;
        assert_eq!(tasks()?, ["ten"]);
        Ok(())
    }

    #[test]
    fn a_merge_retry_keeps_the_first_attempt_in_the_session_note() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let workspace = room.workspace();
        let vault = Vault::at(room.path(), &workspace);
        if !vault.exists() {
            Vault::init(room.path(), &workspace)?;
        }
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let config = Config::default();
        let mut job = Job::running("rt12a".into(), "claude", &config, "Land it", u32::MAX);
        job.status = Status::Blocked;
        job.finished = Some(Utc::now());
        job.error = Some("tests failed: cargo test".into());
        job.vault = Some(JobVault {
            base: None,
            checkout: true,
            changes: Vec::new(),
            checked: None,
            logged_at: None,
            shown: Vec::new(),
            pointer_lines: 0,
            pointer_tokens: 0,
            pointer_stale: 0,
            had_draft: false,
            report_off: false,
            metrics_logged: true,
            retries: 0,
            facts: Vec::new(),
            landed: false,
        });
        jobs.save(&job)?;
        fs::write(
            jobs.path(&job.id, "md")?,
            "Done: Landed it.\nWent wrong: flaky test.\nLeft: nothing\n",
        )?;
        jobs.record_vault_completion(&mut job)?;

        // What `begin_merge_retry` does to the vault record, then a retry that lands.
        next_vault_attempt(&mut job);
        assert!(!serde_json::to_string(&job)?.contains("\"retries\":0"));
        job.status = Status::Done;
        job.error = None;
        job.finished = Some(Utc::now());
        job.merge = Some(json!({"state": "accepted", "from": "a1", "to": "a1"}));
        jobs.save(&job)?;
        jobs.record_vault_completion(&mut job)?;

        let at = job
            .vault
            .as_ref()
            .and_then(|run| run.logged_at)
            .context("logged")?;
        let date = at.format("%Y-%m-%d").to_string();
        let note = fs::read_to_string(
            vault
                .root()
                .join(format!("sessions/{}/Job rt12a ({date}).md", &date[..7])),
        )?;
        let attempts = crate::vault::note::Note::parse(&note);
        assert_eq!(attempts.field("attempts"), Some("2"), "{note}");
        assert_eq!(attempts.field("outcome"), Some("merged"));
        let rows: Vec<&str> = note.lines().filter(|line| line.starts_with("| ")).collect();
        assert_eq!(rows.len(), 3, "{note}");
        assert!(
            rows[1].starts_with("| 1 |")
                && rows[1].contains("| blocked | tests failed: cargo test |")
        );
        assert!(rows[2].starts_with("| 2 |") && rows[2].contains("| merged |"));
        assert!(note.contains("> Land it\n"));
        Ok(())
    }

    #[test]
    fn a_failed_checkout_job_files_its_filled_draft_as_not_landed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let workspace = room.workspace();
        let vault = Vault::at(room.path(), &workspace);
        if !vault.exists() {
            Vault::init(room.path(), &workspace)?;
        }
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let mut job = Job::running("nl004".into(), "claude", &Config::default(), "Fix it", 1);
        job.status = Status::Failed;
        job.finished = Some(Utc::now());
        job.error = Some("the agent errored".into());
        job.vault = Some(JobVault {
            base: None,
            checkout: true,
            changes: Vec::new(),
            checked: None,
            logged_at: None,
            shown: Vec::new(),
            pointer_lines: 0,
            pointer_tokens: 0,
            pointer_stale: 0,
            had_draft: true,
            report_off: false,
            metrics_logged: true,
            retries: 0,
            facts: Vec::new(),
            landed: false,
        });
        jobs.save(&job)?;
        fs::write(
            jobs.path(&job.id, "md")?,
            "Done: tried.\nWent wrong: it failed.\n",
        )?;
        vault.prepare_draft(&job.id)?;
        fs::write(
            vault.root().join(format!(".drafts/{}/note.md", job.id)),
            "---\ntype: trap\nsummary: Retry logic\npaths: auto\n---\nThe retry.\n",
        )?;

        jobs.record_vault_completion(&mut job)?;

        let filed = vault.root().join("knowledge/not-landed-retry-logic.md");
        let note = crate::vault::note::Note::parse(&fs::read_to_string(&filed)?);
        assert_eq!(note.summary(), Some("Not landed: Retry logic"));
        assert!(note.list("tags").contains(&"not-landed"));
        let saved = jobs.read(&job.id)?;
        assert!(
            saved
                .warnings
                .iter()
                .any(|warning| warning.contains("knowledge/not-landed-retry-logic.md")),
            "{:?}",
            saved.warnings
        );
        assert!(
            !vault
                .root()
                .join(format!(".drafts/{}/note.md", job.id))
                .exists()
        );
        Ok(())
    }

    #[test]
    fn a_landed_merge_queues_the_notes_it_made_stale_once() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let workspace = roomia_platform::fs::canonicalize(temp.path())?;
        let git = |args: &[&str]| -> Result<String> {
            let out = crate::test_git(&workspace)
                .args(["-c", "user.name=Test", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()?;
            ensure!(out.status.success(), "git {args:?} failed");
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        };
        let mut body = String::new();
        for number in 0..50 {
            body.push_str(&format!("pub fn old_{number}() {{}}\n"));
        }
        fs::create_dir_all(workspace.join("src"))?;
        fs::write(workspace.join("src/a.rs"), &body)?;
        fs::write(workspace.join(".gitignore"), ".roomia/\n")?;
        git(&["init", "--quiet", "--initial-branch=main"])?;
        git(&["add", "--all"])?;
        git(&["commit", "--quiet", "-m", "Start"])?;
        let base = git(&["rev-parse", "HEAD"])?;
        fs::create_dir_all(workspace.join(".roomia"))?;
        let room = Room::init_with_workspace(workspace.join(".roomia"), Some(&workspace))
            .context("room")?;
        let vault = Vault::init(room.path(), &workspace).context("vault")?;
        fs::write(
            vault.root().join("knowledge/how-a-works.md"),
            format!(
                "---\ntype: how\nsummary: How a works\nwriter: claude2\ncreated: 2026-12-07\n\
                 checked: {base}\npaths:\n  - src/a.rs\n---\nHow a works\n"
            ),
        )?;
        // Committed as its writer, or the vault audit takes it back.
        for args in [
            &["add", "knowledge/how-a-works.md"][..],
            &["commit", "--quiet", "-m", "Note"],
        ] {
            let done = crate::test_git(vault.root())
                .args([
                    "-c",
                    "user.name=claude2",
                    "-c",
                    "user.email=c@example.invalid",
                ])
                .args([
                    "-c",
                    "commit.gpgSign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .status()?;
            ensure!(done.success(), "vault git {args:?} failed");
        }
        for number in 0..40 {
            body.push_str(&format!("pub fn new_{number}() {{}}\n"));
        }
        fs::write(workspace.join("src/a.rs"), &body)?;
        git(&["commit", "--quiet", "-am", "Job work"])?;
        let end = git(&["rev-parse", "HEAD"])?;

        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let mut job = Job::running("ld40a".into(), "claude", &Config::default(), "Grow a", 1);
        job.status = Status::Done;
        job.finished = Some(Utc::now());
        job.merge = Some(json!({"state": "accepted", "from": base, "to": end}));
        job.vault = Some(JobVault {
            base: Some(base.clone()),
            checkout: true,
            changes: Vec::new(),
            checked: None,
            logged_at: None,
            shown: Vec::new(),
            pointer_lines: 0,
            pointer_tokens: 0,
            pointer_stale: 0,
            had_draft: false,
            report_off: false,
            metrics_logged: true,
            retries: 0,
            facts: Vec::new(),
            landed: false,
        });
        jobs.save(&job)?;
        fs::write(jobs.path(&job.id, "md")?, "Done: grew a.\nLeft: nothing\n")?;
        jobs.record_vault_completion(&mut job)?;

        assert!(job.vault.as_ref().is_some_and(|run| run.landed));
        let queue_file = room.path().join("vault-queue.json");
        let queue: Value = serde_json::from_slice(&fs::read(&queue_file).context("queue")?)?;
        assert_eq!(queue[0]["path"], "knowledge/how-a-works.md", "{queue}");
        assert_eq!(queue[0]["job"], "ld40a");
        assert!(
            queue[0]["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("40 lines of src/a.rs changed")),
            "{queue}"
        );

        // A later record of the same job does not run the landing again.
        fs::remove_file(&queue_file)?;
        jobs.record_vault_completion(&mut job)?;
        assert!(!queue_file.exists());
        Ok(())
    }

    #[test]
    fn a_command_outside_expected_shell_is_recorded_and_one_inside_is_not() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir_all(temp.path().join("jobs"))?;
        let config = Config::default();
        let mut job = Job::running("listed".into(), "claude", &config, "task", u32::MAX);
        job.expected_shell = vec!["cargo fmt*".into(), "git log*".into()];
        jobs.save(&job)?;
        jobs.record_shell_commands("listed", &["cargo fmt --all".into(), "git log -1".into()])?;
        let clean = jobs.read("listed")?;
        assert_eq!(clean.shell_deviations, None);
        assert!(
            serde_json::to_value(&clean)?
                .get("shell_deviations")
                .is_none()
        );
        assert!(jobs.view(&clean, 0)?.get("shell_deviations").is_none());

        jobs.record_shell_commands("listed", &["cargo fmt".into(), "rm -rf target".into()])?;
        jobs.record_shell_commands("listed", &["curl example.com".into()])?;
        let job = jobs.read("listed")?;
        let expected = json!({"count": 2, "commands": ["rm -rf target", "curl example.com"]});
        assert_eq!(
            serde_json::to_value(&job)?["expected_shell"][0],
            "cargo fmt*"
        );
        assert_eq!(jobs.view(&job, 0)?["shell_deviations"], expected);

        // shell_free has no list: nothing is compared or recorded.
        let mut free = Job::running("free".into(), "claude", &config, "task", u32::MAX);
        free.shell_free = Some("open investigation".into());
        jobs.save(&free)?;
        jobs.record_shell_commands("free", &["rm -rf target".into()])?;
        let free = jobs.read("free")?;
        assert_eq!(free.shell_deviations, None);
        assert_eq!(
            serde_json::to_value(&free)?["shell_free"],
            "open investigation"
        );
        Ok(())
    }

    #[test]
    fn an_adapter_that_cannot_see_commands_records_nothing() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir_all(temp.path().join("jobs"))?;
        let mut job = Job::running("agy".into(), "agy", &Config::default(), "task", u32::MAX);
        job.expected_shell = vec!["cargo fmt*".into()];
        jobs.save(&job)?;
        // agy's reply shows no commands: the turn carries none, as if observed and clean.
        let turn = crate::adapter::turn(Some("s"), Some("done"), Default::default())?;
        assert!(turn.shell_commands.is_none());
        crate::adapter::record_shell(&jobs, "agy", &turn);
        let job = jobs.read("agy")?;
        let record = serde_json::to_value(&job)?;
        assert!(record.get("shell_deviations").is_none(), "{record}");
        assert!(jobs.view(&job, 0)?.get("shell_deviations").is_none());
        assert!(job.warnings.is_empty());
        Ok(())
    }

    #[test]
    fn parent_session_is_stored_shown_and_optional_in_old_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        let config = Config::default();
        let mut job = Job::running("fixture".into(), "claude", &config, "task", u32::MAX);
        let value = serde_json::to_value(&job)?;
        assert!(value.get("parent_session").is_none());
        assert_eq!(jobs.view(&job, 0)?["parent_session"], Value::Null);

        job.parent_session = non_empty(Some("run-1".into()));
        let value = serde_json::to_value(&job)?;
        assert_eq!(value["parent_session"], "run-1");
        let back: Job = serde_json::from_value(value.clone())?;
        assert_eq!(back.parent_session.as_deref(), Some("run-1"));
        assert_eq!(jobs.view(&job, 0)?["parent_session"], "run-1");

        // A job file written before the field existed still loads.
        let mut old = value;
        old.as_object_mut().unwrap().remove("parent_session");
        let old: Job = serde_json::from_value(old)?;
        assert_eq!(old.parent_session, None);
        // An unset or empty variable leaves the job without a parent.
        assert_eq!(non_empty(None), None);
        assert_eq!(non_empty(Some(String::new())), None);
        Ok(())
    }

    #[test]
    fn snapshot_matches_reconciled_jobs_without_saving() -> Result<()> {
        let now = Utc::now();
        let config = Config::default();
        for (status, stopping, reply, expected, stale) in [
            (Status::Running, false, false, Status::Failed, true),
            (Status::Waiting, false, false, Status::Failed, true),
            (Status::Queued, false, false, Status::Failed, true),
            (Status::Failed, true, false, Status::Failed, false),
            (Status::Handoff, false, true, Status::Done, true),
            (Status::Handoff, false, false, Status::Handoff, false),
            // A merge whose process died is blocked, not left merging until another merge comes.
            (Status::Merging, false, false, Status::Blocked, true),
        ] {
            let temp = tempfile::tempdir()?;
            let jobs = Jobs::at(temp.path().join("jobs"));
            let JobSnapshot {
                visible, unread, ..
            } = jobs.snapshot(now)?;
            assert!(visible.is_empty() && unread.is_empty());
            assert!(!jobs.0.exists());

            let mut job = Job::running("fixture".into(), "claude", &config, "task", u32::MAX);
            job.status = status;
            job.stopping = stopping;
            job.handoff = status == Status::Handoff;
            job.chair = (status.seated() || stopping).then_some(1);
            job.background = Some(true);
            job.started = now - chrono::TimeDelta::minutes(1);
            job.finished = stopping.then_some(job.started);
            job.waiting_on = (status == Status::Waiting).then(|| "another-job".into());
            if reply {
                let result = handoff_result(&jobs.0, &job.id);
                fs::create_dir_all(result.parent().context("missing handoff directory")?)?;
                fs::write(result, "handoff reply")?;
            }
            let path = jobs.path(&job.id, "json")?;
            fs::create_dir(&jobs.0)?;
            let original = serde_json::to_vec(&job)?;
            fs::write(&path, &original)?;

            let JobSnapshot {
                mut visible,
                mut unread,
                ..
            } = jobs.snapshot(now)?;
            assert_eq!(fs::read(&path)?, original);
            for projected in visible.iter().chain(&unread) {
                assert_eq!(projected.status, expected);
                assert_eq!(projected.stale, stale);
                assert!(!projected.stopping);
                if stale && !reply {
                    assert_eq!(projected.finished, Some(now));
                    assert_eq!(projected.stages.ended, Some(now));
                    assert!(projected.waiting_on.is_none());
                    // Neither a lock wait nor a queue wait is runtime.
                    assert_eq!(
                        projected.started,
                        if matches!(status, Status::Waiting | Status::Queued) {
                            now
                        } else {
                            job.started
                        }
                    );
                }
            }

            let before_reconcile = Utc::now();
            jobs.reconcile()?;
            let persisted = jobs.read(&job.id)?;
            assert_eq!(persisted.status, expected);
            assert!(!persisted.stale);
            if stale && !reply {
                let finished = persisted.finished.context("missing stale finish time")?;
                assert!((before_reconcile..=Utc::now()).contains(&finished));
                assert_eq!(persisted.stages.ended, Some(finished));
                // Each path uses its own clock reading for the same transition.
                for projected in visible.iter_mut().chain(&mut unread) {
                    projected.finished = Some(finished);
                    projected.stages.ended = Some(finished);
                    if matches!(status, Status::Waiting | Status::Queued) {
                        projected.started = finished;
                    }
                }
            }
            // The projection-only flag is skipped by serialization.
            assert_eq!(
                serde_json::to_value(visible)?,
                serde_json::to_value(jobs.listed()?)?
            );
            let records = jobs.records()?;
            assert_eq!(
                serde_json::to_value(unread)?,
                serde_json::to_value(Jobs::unread_jobs(&records, Utc::now()))?
            );
        }
        Ok(())
    }

    #[test]
    fn refresh_snapshot_orders_stale_finishes_by_detection_time() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        let config = Config::default();
        fs::create_dir(&jobs.0)?;
        for (id, chair) in [("first", 1), ("second", 2)] {
            let mut job = Job::running(id.into(), "codex", &config, "task", u32::MAX);
            job.chair = Some(chair);
            job.background = Some(true);
            fs::write(jobs.path(id, "json")?, serde_json::to_vec(&job)?)?;
        }
        let (visible, unread, _) = jobs.refresh_snapshot()?;
        assert_eq!(visible.len(), 2);
        assert!(visible[0].finished > visible[1].finished);
        assert_eq!(visible[0].id, unread[0].id);
        assert_eq!(visible[1].id, unread[1].id);
        Ok(())
    }

    #[test]
    fn replacing_chair_six_removes_its_marker_and_preserves_job_history() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("room.toml"), "[room]\nchairs = 6\n")?;
        let capacity = RoomPolicy::load(room.path())?.chairs;
        let jobs = Jobs::new(&room);
        let _lock = jobs.lock()?;
        let config = Config::default();
        let mut done = Job::running("old06".into(), "claude", &config, "", process::id());
        done.chair = Some(6);
        done.started -= chrono::TimeDelta::minutes(1);
        done.finished = Some(Utc::now());
        done.status = Status::Done;
        done.background = Some(true);
        jobs.save(&done)?;
        assert_eq!(jobs.resolve("6F")?, "old06");

        for chair in 1..=5 {
            let name = format!("codex{chair}");
            let mut job = Job::running(name.clone(), &name, &config, "", process::id());
            job.chair = Some(chair);
            jobs.save(&job)?;
        }
        let next = Job::queued("new06".into(), "claude", &config, "", process::id());
        jobs.save(&next)?;
        jobs.schedule(capacity, &Settings::default())?;
        assert_eq!(jobs.resolve("6")?, "new06");
        assert!(
            jobs.resolve("6F")
                .unwrap_err()
                .to_string()
                .contains("use 6")
        );
        assert_eq!(jobs.resolve("old06")?, "old06");
        assert!(!jobs.listed()?.iter().any(|job| job.id == "old06"));

        let mut numeric = Job::running("00006".into(), "agy", &config, "", process::id());
        numeric.status = Status::Failed;
        jobs.save(&numeric)?;
        let ambiguous = jobs.resolve("00006").unwrap_err().to_string();
        assert!(ambiguous.contains("chair 00006") && ambiguous.contains("id 00006"));
        assert_eq!(jobs.resolve("chair 00006")?, "new06");
        assert_eq!(jobs.resolve("id 00006")?, "00006");
        drop(_lock);
        let (_, unread) = jobs.overview_with_unread()?;
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0]["id"], "old06");
        let mut seen = jobs.read("old06")?;
        seen.seen_at = Some(Utc::now());
        jobs.save(&seen)?;
        assert!(jobs.overview_with_unread()?.1.is_empty());
        jobs.unsee(&["old06".to_owned()])?;
        assert_eq!(jobs.overview_with_unread()?.1.len(), 1);
        jobs.mark_seen_for(&["old06".to_owned()], false)?;
        assert_eq!(jobs.overview_with_unread()?.1.len(), 1);
        jobs.mark_seen_for(&["old06".to_owned()], true)?;
        assert!(jobs.overview_with_unread()?.1.is_empty());
        Ok(())
    }

    #[test]
    fn cancelling_a_job_confirms_itself() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir_all(&jobs.0)?;
        let mut job = Job::running("canc1".into(), "codex", &Config::default(), "t", u32::MAX);
        job.status = Status::Queued;
        job.background = Some(true);
        jobs.save(&job)?;
        // A live runner holds the job's lock, or the refresh would call the job stale.
        let runner = fs::File::create(jobs.0.join("canc1.run"))?;
        runner.lock_file()?;
        jobs.cancel_for("canc1", true)?;
        let cancelled = jobs.read("canc1")?;
        assert_eq!(cancelled.status, Status::Failed);
        assert!(cancelled.seen_at.is_some());
        assert!(jobs.overview_with_unread()?.1.is_empty());
        Ok(())
    }

    #[test]
    fn a_handoff_without_a_reply_expires_after_its_ttl() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir_all(&jobs.0)?;
        let config = Config::default();
        for (id, age, expected) in [
            (
                "hand1",
                HANDOFF_TTL + chrono::TimeDelta::minutes(1),
                Status::Failed,
            ),
            (
                "hand2",
                HANDOFF_TTL - chrono::TimeDelta::minutes(1),
                Status::Handoff,
            ),
        ] {
            let mut job = Job::running(id.into(), "gemini", &config, "t", u32::MAX);
            job.status = Status::Handoff;
            job.handoff = true;
            job.chair = None;
            job.started = Utc::now() - age;
            jobs.save(&job)?;
            let snapshot = jobs.snapshot(Utc::now())?;
            let projected = snapshot
                .visible
                .iter()
                .chain(&snapshot.unread)
                .find(|job| job.id == id)
                .context("missing projection")?;
            assert_eq!(projected.status, expected, "{id}");
            jobs.reconcile()?;
            assert_eq!(jobs.read(id)?.status, expected, "{id}");
        }
        let expired = jobs.read("hand1")?;
        assert!(
            expired
                .error
                .as_deref()
                .is_some_and(|e| e.contains("expired"))
        );
        assert!(expired.finished.is_some());
        Ok(())
    }

    fn finished_job(
        jobs: &Jobs,
        id: &str,
        role: Option<&str>,
        estimate: Option<f64>,
        seconds: i64,
        ok: bool,
    ) -> Result<Job> {
        let config = Config {
            role: role.map(str::to_owned),
            estimate,
            ..Config::default()
        };
        let mut job = Job::running(id.into(), "codex", &config, "do the thing", process::id());
        job.started = Utc::now() - chrono::TimeDelta::seconds(seconds);
        fs::create_dir_all(&jobs.0)?;
        jobs.save(&job)?;
        let run = if ok {
            Ok(json!({"text": "done"}))
        } else {
            Err(anyhow::anyhow!("boom"))
        };
        jobs.finish(id, run.as_ref().map(Value::clone))?;
        jobs.read(id)
    }

    #[test]
    fn owed_counts_each_unread_job_once_and_limits_the_ids() -> Result<()> {
        let now = Utc::now();
        let job = |id: &str, status: &str, minutes: i64, seen: bool, background: bool| {
            serde_json::from_value(json!({
                "id": id, "agent": "codex", "status": status, "started": now,
                "finished": now - chrono::TimeDelta::minutes(minutes),
                "seen_at": seen.then_some(now), "background": background,
            }))
        };
        let jobs = [
            job("old", "done", 10, false, true)?,
            job("failed", "failed", 9, false, true)?,
            job("third", "done", 8, false, true)?,
            job("newfail", "failed", 1, false, true)?,
            job("fresh", "done", 4, false, true)?,
            job("read", "failed", 15, true, true)?,
            job("sync", "failed", 15, false, false)?,
            job("pending", "queued", 15, false, true)?,
        ];
        assert_eq!(
            owed_line(&jobs, now).as_deref(),
            Some("5 unread (old,failed,third,…), oldest 10m, 2 failed")
        );
        assert_eq!(owed_line(&jobs[5..], now), None);
        Ok(())
    }

    #[test]
    fn done_after_orange_is_an_estimating_mistake_and_estimates_raise_the_next_margin() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let job = finished_job(&jobs, "slow1", None, Some(1.0), 120, true)?;
        let overrun = job.overrun.context("overrun")?;
        assert_eq!(overrun["kind"], "estimate");
        assert_eq!(overrun["limit_s"], 60.0);
        assert!((overrun["ratio"].as_f64().unwrap() - 2.0).abs() < 0.1);
        assert_eq!(overrun["reason"]["leader_estimate"], 1.0);
        assert_eq!(overrun["reason"]["prompt_chars"], 12);
        assert_eq!(overrun["reason"]["files_changed"], false);
        assert!(overrun_line(&overrun).contains("estimating mistake"));
        for n in 0..4 {
            // The learned factor already raised the margin to ~120s, so run past that.
            finished_job(&jobs, &format!("slow{n}x"), None, Some(1.0), 130, true)?;
        }
        let table = Estimates::load(room.path());
        let series = table.series("codex", None).context("series")?;
        // From the fourth job on, three clean jobs give codex a leader factor (~2.2): its
        // overruns are kept apart, against the scaled estimate.
        assert_eq!((series.explicit.len(), series.scaled.len()), (3, 2));
        assert!(series.median.is_empty());
        let next = crate::estimates::limit(Some(1.0), None, Some(series)).unwrap();
        assert!(next.factor > 1.9 && next.margin_s >= 120.0);
        let history = History::new(&statusline_jobs(room.path()), Utc::now());
        let scaled = history
            .limit("codex", None, None, None, Some(1.0), Some(series))
            .unwrap();
        let scale = scaled.scale.context("agent factor")?;
        assert!((2.0..2.3).contains(&scale), "{scale}");
        assert!((scaled.base_s - 60.0 * scale).abs() < 1e-9);
        let table = crate::estimates::table(room.path());
        assert!(table.contains("codex/-") && table.contains("leader estimate"));
        Ok(())
    }

    #[test]
    fn failed_after_orange_is_an_error_and_leaves_the_factor_alone() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let job = finished_job(&jobs, "dead1", None, Some(1.0), 300, false)?;
        assert_eq!(job.status, Status::Failed);
        let overrun = job.overrun.context("overrun")?;
        assert_eq!(overrun["kind"], "error");
        assert!(overrun_line(&overrun).contains("not learned from"));
        assert!(!room.path().join("estimates.json").exists());
        // A job inside its limit records no overrun.
        assert!(
            finished_job(&jobs, "fine1", None, Some(1.0), 10, true)?
                .overrun
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn failed_jobs_keep_warnings_separate_from_the_error() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let mut job = Job::running("warn1".into(), "codex", &Config::default(), "Task", 1);
        job.chair = Some(1);
        jobs.save(&job)?;
        let warning = "no model list available to verify \"model-x\"";
        jobs.append_warning("warn1", warning.to_owned())?;

        let error = anyhow::anyhow!("provider request failed");
        jobs.finish("warn1", Err(&error))?;

        let job = jobs.read("warn1")?;
        assert_eq!(job.error.as_deref(), Some("provider request failed"));
        assert_eq!(job.warnings, vec![warning.to_owned()]);
        let status = jobs.status(Some("warn1"))?;
        assert_eq!(status["error"], "provider request failed");
        assert_eq!(status["warnings"], json!([warning]));
        let result = jobs.result_with_note("warn1", None)?;
        assert_eq!(result["error"], "provider request failed");
        assert_eq!(result["warnings"], json!([warning]));
        Ok(())
    }

    #[test]
    fn a_late_error_after_the_output_file_was_written_is_done_with_a_note() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let task = "Review it and write to `docs/review.md`.";
        let output = room.workspace().join("docs/review.md");
        fs::create_dir_all(output.parent().context("parent")?)?;
        let start = |id: &str| -> Result<()> {
            let mut job = Job::running(id.into(), "copilot", &Config::default(), task, 1);
            job.started = Utc::now() - chrono::TimeDelta::seconds(5);
            jobs.save(&job)
        };
        let error = anyhow::anyhow!("Copilot reported an error: http_400");

        // Written before the job started: a leftover, so the job still failed.
        fs::write(&output, "old review")?;
        File::options()
            .write(true)
            .open(&output)?
            .set_modified(SystemTime::now() - Duration::from_secs(60))?;
        start("stale")?;
        jobs.finish("stale", Err(&error))?;
        assert_eq!(jobs.read("stale")?.status, Status::Failed);

        // Empty: still failed.
        fs::write(&output, "")?;
        start("empty")?;
        jobs.finish("empty", Err(&error))?;
        assert_eq!(jobs.read("empty")?.status, Status::Failed);

        fs::write(&output, "the review")?;
        start("late")?;
        jobs.save_reply("late", "Wrote the review.")?;
        jobs.finish("late", Err(&error))?;
        let job = jobs.read("late")?;
        assert_eq!(job.status, Status::Done);
        assert_eq!(job.error, None);
        let result = jobs.result("late")?;
        assert_eq!(result["late_error"], "Copilot reported an error: http_400");
        let text = result["text"].as_str().context("text")?;
        assert!(text.contains("docs/review.md and then reported an error: Copilot"));
        assert!(text.ends_with("Wrote the review."));

        // A timeout is not rescued, even with the file in place.
        start("slow")?;
        let timeout = anyhow::Error::new(crate::adapter::CallTimeout::Hard(Duration::from_secs(1)));
        jobs.finish("slow", Err(&timeout))?;
        assert_eq!(jobs.read("slow")?.status, Status::Timeout);
        Ok(())
    }

    #[test]
    fn learned_ratios_are_capped_and_estimates_blend_across_roles() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        finished_job(&jobs, "huge1", None, Some(1.0), 3000, true)?;
        let table = Estimates::load(room.path());
        assert_eq!(
            table.series("codex", None).unwrap().explicit,
            [crate::estimates::MAX_FACTOR]
        );
        for n in 0..3 {
            finished_job(&jobs, &format!("fast{n}"), Some("intern"), None, 10, true)?;
        }
        let late = finished_job(&jobs, "late1", Some("intern"), None, 30, true)?;
        assert_eq!(late.overrun.context("overrun")?["kind"], "estimate");
        // Without an estimate the base is the agent+model+effort blend, whatever the role: the
        // intern jobs set the senior's limit too, but its overruns stay in its own series.
        let senior = finished_job(&jobs, "operator1", Some("senior"), None, 30, true)?;
        assert_eq!(senior.overrun.context("overrun")?["kind"], "estimate");
        let table = Estimates::load(room.path());
        // fast0 had no history; fast1 (role median) and fast2 (blend) are ordinary finishes
        // (ratio 1) and the late one is ~3.
        let ratios = &table.series("codex", Some("intern")).unwrap().median;
        assert_eq!(ratios.len(), 3);
        assert!((ratios[2] - 3.0).abs() < 0.2);
        let senior = &table.series("codex", Some("senior")).unwrap().median;
        assert_eq!(senior.len(), 1);
        Ok(())
    }

    #[test]
    fn a_corrupt_estimates_file_is_ignored_and_replaced() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("estimates.json"), "{not json")?;
        assert!(Estimates::load(room.path()).series("codex", None).is_none());
        let jobs = Jobs::new(&room);
        finished_job(&jobs, "slow1", None, Some(1.0), 120, true)?;
        assert_eq!(
            Estimates::load(room.path())
                .series("codex", None)
                .unwrap()
                .explicit
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn jobs_waiting_for_an_agent_lock_leave_chairs_free() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let _lock = jobs.lock()?;
        let agent_lock = File::create(room.path().join(".codex.lock"))?;
        agent_lock.lock_file()?;
        let config = Config::default();
        let settings = Settings::default();
        jobs.save(&Job::queued(
            "first".into(),
            "codex",
            &config,
            "",
            process::id(),
        ))?;
        jobs.save(&Job::queued(
            "second".into(),
            "claude",
            &config,
            "",
            process::id(),
        ))?;
        jobs.schedule(4, &settings)?;
        assert_eq!(jobs.read("first")?.status, Status::Queued);
        assert_eq!(jobs.read("second")?.chair, Some(1));
        agent_lock.unlock_file()?;
        jobs.schedule(4, &settings)?;
        assert_eq!(jobs.read("first")?.chair, Some(2));
        Ok(())
    }

    fn seated(jobs: &Jobs, id: &str, chair: usize) -> Result<()> {
        let mut job = Job::running(id.into(), "codex", &Config::default(), "", process::id());
        job.chair = Some(chair);
        jobs.save(&job)
    }

    #[test]
    fn automatic_lessons_ignore_garden_jobs() -> Result<()> {
        use crate::vault::garden::{BATCH_REASON_PREFIX, REVIEW_REASON_PREFIX};

        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let now = Utc::now();
        let timeout = crate::adapter::CallTimeout::Hard(Duration::from_secs(10)).into();
        for (index, (id, reason, size)) in [
            ("baseline", None, 10),
            ("garden", Some(BATCH_REASON_PREFIX), 1_000),
            ("review", Some(REVIEW_REASON_PREFIX), 1_000),
            ("ordinary", None, 10),
            ("outlier", None, 100),
        ]
        .into_iter()
        .enumerate()
        {
            seated(&jobs, id, 1)?;
            let mut job = jobs.read(id)?;
            job.outside_plan_reason = reason.map(|prefix| format!("{prefix}fixture"));
            jobs.save(&job)?;
            room.log_cost(crate::room::CostEntry {
                time: now + chrono::TimeDelta::seconds(index as i64),
                agent: "codex".into(),
                account: None,
                role: None,
                model: None,
                effort: None,
                note: None,
                input_tokens: size,
                cached_tokens: 0,
                output_tokens: size,
                seconds: size as f64,
                session: id.into(),
                job: Some(id.into()),
                metrics: Default::default(),
                session_totals: None,
            })?;

            if reason.is_some() {
                jobs.note_attempt_stop(id, &timeout);
                jobs.finish(id, Err(&timeout))?;
            } else {
                jobs.finish(id, Ok(json!({"text": "done"})))?;
            }
        }

        let median = jobs
            .lesson_job("codex", Some("ordinary"))?
            .unwrap()
            .median
            .unwrap();
        assert_eq!(median.earlier_jobs, 1);
        assert_eq!(median.input_ratio, Some(1.0));
        assert_eq!(median.output_ratio, Some(1.0));
        assert_eq!(median.time_ratio, Some(1.0));

        let review = lessons::review(room.path(), "codex", "")?;
        assert_eq!(review.groups.len(), 3);
        for group in review.groups {
            assert_eq!(group.occurrences, 1);
            assert_eq!(group.entries[0].job.as_ref().unwrap().job, "outlier");
        }
        Ok(())
    }

    #[test]
    fn automatic_lessons_record_stops_and_merge_test_outcomes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        for id in ["timeout", "quota", "retried", "conflict", "unverified"] {
            seated(&jobs, id, 1)?;
        }
        let timeout = crate::adapter::CallTimeout::Hard(Duration::from_secs(10)).into();
        jobs.finish("timeout", Err(&timeout))?;
        let quota = crate::share_watch::ShareReached("fixture cap".into(), false).into();
        jobs.finish("quota", Err(&quota))?;

        let red = "test result: FAILED. 1 passed; 1 failed; 0 ignored";
        for (id, outcome, landed) in [
            (
                "retried",
                json!({
                    "state": "accepted", "passed_on_retry": true,
                    "tests": [{"folder": ".", "command": "cargo test", "state": "passed_on_retry",
                               "exit": 0, "retried": true}],
                }),
                true,
            ),
            (
                "conflict",
                json!({"state": "conflict", "conflicts": ["src/lib.rs"]}),
                false,
            ),
            ("unverified", json!({"state": "accepted_unverified"}), true),
        ] {
            jobs.save_reply(id, red)?;
            jobs.enter_merge(id)?;
            jobs.record_merge(id, outcome)?;
            jobs.finish_merge(id, landed, None)?;
            jobs.finish_merge(id, landed, None)?;
        }
        let review = lessons::review(room.path(), "codex", "")?;
        let facts: BTreeMap<_, _> = review
            .groups
            .iter()
            .map(|group| {
                assert_eq!(group.occurrences, 1);
                let entry = &group.entries[0];
                assert!(entry.automatic);
                (
                    entry.text.as_str(),
                    entry.job.as_ref().unwrap().job.as_str(),
                )
            })
            .collect();
        assert_eq!(
            facts,
            BTreeMap::from([
                ("Agent stopped at the timeout.", "timeout"),
                ("Agent stopped for quota.", "quota"),
                ("Merge queue tests passed on retry.", "retried"),
                (
                    "Agent reported failing tests, but the merge queue tests passed.",
                    "retried"
                ),
                ("Merge queue found a conflict.", "conflict"),
            ])
        );
        Ok(())
    }

    #[test]
    fn a_merging_job_frees_its_chair_and_waits_for_one_to_run_again() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("room.toml"), "[room]\nchairs = 1\n")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let schedule =
            || jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default());
        let done = || Ok(json!({"text": "done"}));
        seated(&jobs, "merger", 1)?;
        jobs.enter_merge("merger")?;
        queue(&jobs, "next", "opencode", &Config::default())?;
        schedule()?;
        assert_eq!(jobs.read("next")?.chair, Some(1));

        // Every chair is taken: the job waits, and a freed chair is not handed to a queued job.
        let waiter = Jobs::new(&room);
        thread::scope(|scope| -> Result<()> {
            let wait =
                scope.spawn(move || waiter.take_chair("merger", Status::Merging, |_| Ok(())));
            while jobs.read("merger")?.wants_chair_since.is_none() {
                assert!(!wait.is_finished(), "the wait ended without a chair");
                thread::sleep(Duration::from_millis(10));
            }
            queue(&jobs, "later", "opencode", &Config::default())?;
            jobs.finish("next", done())?;
            schedule()?;
            assert_eq!(jobs.read("later")?.status, Status::Queued);
            wait.join().expect("waiter panicked")
        })?;
        assert_eq!(jobs.read("merger")?.chair, Some(1));
        assert!(jobs.read("merger")?.wants_chair_since.is_none());

        // Given up again, the chair goes to the queue, and back to the job once it is free.
        jobs.unseat_resolver("merger")?;
        schedule()?;
        assert_eq!(jobs.read("later")?.chair, Some(1));
        jobs.finish("later", done())?;
        jobs.finish_merge("merger", true, None)?;
        let merger = jobs.read("merger")?;
        assert_eq!(merger.status, Status::Done);
        // `later` used the chair since, so it is not taken back from that result.
        assert_eq!(merger.chair, None);

        seated(&jobs, "alone", 1)?;
        jobs.enter_merge("alone")?;
        jobs.finish_merge("alone", true, None)?;
        assert_eq!(jobs.read("alone")?.chair, Some(1));
        Ok(())
    }

    /// A job out of the merge queue whose live process has waited `seconds` for a chair.
    fn waits_to_fix(jobs: &Jobs, id: &str, agent: &str, seconds: i64) -> Result<()> {
        let mut job = Job::running(id.into(), agent, &Config::default(), "", process::id());
        job.status = Status::Merging;
        job.phase = Some("waiting for a chair".into());
        job.wants_chair_since = Some(Utc::now() - chrono::TimeDelta::seconds(seconds));
        jobs.save(&job)
    }

    #[test]
    fn a_fix_round_passes_queued_calls_and_fix_rounds_keep_their_order() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("room.toml"), "[room]\nchairs = 1\n")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let schedule =
            || jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default());
        let chair = |id: &str| jobs.free_chair_for(&jobs.read(id)?);
        waits_to_fix(&jobs, "second", "codex", 10)?;
        waits_to_fix(&jobs, "first", "opencode", 20)?;
        queue(&jobs, "new", "claude", &Config::default())?;

        // The chair is free, and only the fix round that waited longest may take it.
        schedule()?;
        assert_eq!(jobs.read("new")?.status, Status::Queued);
        assert_eq!(chair("second")?, None);
        assert_eq!(chair("first")?, Some(1));

        // One that its agent's lock holds back lets the next one go.
        let agent_lock = File::create(room.path().join(".opencode.lock"))?;
        agent_lock.lock_file()?;
        assert_eq!(chair("first")?, None);
        assert_eq!(chair("second")?, Some(1));
        agent_lock.unlock_file()?;
        assert_eq!(chair("second")?, None);

        // A dead process loses its place.
        let mut dead = jobs.read("first")?;
        dead.pid = u32::MAX - 1;
        dead.birth = Some(1);
        jobs.save(&dead)?;
        schedule()?;
        assert_eq!(jobs.read("first")?.status, Status::Blocked);
        assert_eq!(jobs.read("new")?.status, Status::Queued);
        jobs.begin_fix("second", Rounds::default())?;
        schedule()?;
        let second = jobs.read("second")?;
        assert_eq!((second.status, second.chair), (Status::Running, Some(1)));
        assert!(second.wants_chair_since.is_none());
        assert_eq!(jobs.read("new")?.status, Status::Queued);
        Ok(())
    }

    #[test]
    fn a_fix_round_that_waits_for_files_keeps_no_chair_from_others() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("room.toml"), "[room]\nchairs = 2\n")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let schedule =
            || jobs.schedule_with(2, &Settings::default(), &BTreeMap::new(), Memory::default());
        seated(&jobs, "editor", 1)?;
        waits_to_fix(&jobs, "fix", "opencode", 20)?;
        for id in ["editor", "fix"] {
            let mut job = jobs.read(id)?;
            job.access = Some(JobAccess {
                edit: vec!["a.rs".into()],
                ..JobAccess::default()
            });
            jobs.save(&job)?;
        }
        queue(&jobs, "new", "claude", &Config::default())?;
        assert_eq!(jobs.free_chair_for(&jobs.read("fix")?)?, None);
        schedule()?;
        assert_eq!(jobs.read("new")?.chair, Some(2));

        // The files are free again: the next chair is the fix round's.
        jobs.finish("editor", Ok(json!({"text": "done"})))?;
        queue(&jobs, "later", "claude", &Config::default())?;
        schedule()?;
        assert_eq!(jobs.read("later")?.status, Status::Queued);
        assert_eq!(jobs.free_chair_for(&jobs.read("fix")?)?, Some(1));
        Ok(())
    }

    #[test]
    fn a_new_call_waits_at_the_cap_of_unfinished_jobs_until_one_ends() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("room.toml"), "[room]\nchairs = 2\n")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let schedule =
            || jobs.schedule_with(2, &Settings::default(), &BTreeMap::new(), Memory::default());
        for n in 1..MAX_UNFINISHED {
            let id = format!("merge{n}");
            seated(&jobs, &id, 1)?;
            jobs.enter_merge(&id)?;
        }
        // Jobs that wait for the leader or have ended do not count.
        for (id, status) in [
            ("review", Status::Review),
            ("blocked", Status::Blocked),
            ("done", Status::Done),
        ] {
            let mut job = Job::running(id.into(), "codex", &Config::default(), "", process::id());
            job.status = status;
            jobs.save(&job)?;
        }
        queue(&jobs, "eighth", "opencode", &Config::default())?;
        schedule()?;
        assert_eq!(jobs.read("eighth")?.chair, Some(1));

        // Chair 2 is free, but the room is at the cap, and both status views say so.
        queue(&jobs, "new", "opencode", &Config::default())?;
        schedule()?;
        let new = jobs.read("new")?;
        assert_eq!(new.status, Status::Queued);
        let reason = new.phase().context("the cap is not shown")?.to_owned();
        assert!(reason.contains("cap of 8 unfinished jobs"), "{reason}");
        assert_eq!(jobs.status(Some("id new"))?["phase"], reason);
        let overview = jobs.overview()?;
        let shown = overview.iter().find(|job| job["id"] == "new");
        assert_eq!(shown.context("new is not listed")?["phase"], reason);

        // A send-back passes the cap.
        let mut sent_back = Job::queued(
            "sentback".into(),
            "opencode",
            &Config::default(),
            "",
            process::id(),
        );
        sent_back.uncapped = true;
        jobs.save(&sent_back)?;
        schedule()?;
        assert_eq!(jobs.read("sentback")?.chair, Some(2));
        jobs.finish("sentback", Ok(json!({"text": "done"})))?;

        // So does a fix round. The new call starts when that job has ended.
        jobs.begin_fix("merge1", Rounds::default())?;
        assert_eq!(jobs.read("merge1")?.chair, Some(2));
        schedule()?;
        assert_eq!(jobs.read("new")?.phase(), Some(reason.as_str()));
        jobs.finish("merge1", Ok(json!({"text": "done"})))?;
        schedule()?;
        let new = jobs.read("new")?;
        assert_eq!((new.status, new.chair), (Status::Running, Some(2)));
        assert_eq!(new.phase(), None);
        Ok(())
    }

    #[test]
    fn merge_phase_text_stays_visible_without_a_chair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        seated(&jobs, "working", 1)?;
        queue(&jobs, "next", "opencode", &Config::default())?;

        jobs.set_phase("working", "fixing round 2 (1200 tokens spent)")?;
        let overview = jobs.overview()?;
        assert_eq!(overview[0]["label"], "chair 1");
        assert_eq!(overview[0]["phase"], "fixing round 2 (1200 tokens spent)");

        jobs.enter_merge("working")?;
        jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        let working = jobs.read("working")?;
        assert!(!working.has_seat());
        assert_eq!(working.chair, None);
        assert_eq!(working.phase(), Some("queued"));
        assert_eq!(jobs.read("next")?.chair, Some(1));
        for phase in ["queued behind abcde", "testing crates/core", "merging"] {
            jobs.set_phase("working", phase)?;
            let view = jobs.status(Some("id working"))?;
            assert_eq!(view["label"], "merging");
            assert_eq!(view["phase"], phase);
            assert!(view["chair"].is_null(), "{view}");
        }

        jobs.finish_merge("working", false, Some("conflict in a.rs".into()))?;
        let blocked = jobs.status(Some("working"))?;
        assert_eq!(blocked["blocked_reason"], "conflict in a.rs");
        assert!(blocked.get("phase").is_none());
        jobs.schedule(1, &Settings::default())?;
        let next = jobs.read("next")?;
        assert_eq!(next.status, Status::Running);
        assert_eq!(next.chair, Some(1));
        Ok(())
    }

    /// A job that ended blocked or parked on `chair`, with a session the retry can resume.
    fn blocked(jobs: &Jobs, id: &str, chair: usize) -> Result<()> {
        let mut job = Job::running(id.into(), "codex", &Config::default(), "", process::id());
        job.chair = Some(chair);
        job.status = Status::Blocked;
        job.session = Some("session".into());
        job.finished = Some(Utc::now());
        jobs.save(&job)
    }

    #[test]
    fn a_blocked_job_keeps_its_chair_until_accepted_or_refused() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        blocked(&jobs, "held", 1)?;
        let held = jobs.read("held")?;
        assert!(held.holds_merge_chair() && held.occupies_chair() && held.has_seat());
        assert_eq!(
            jobs.free_chairs()?,
            RoomPolicy::load(room.path())?.chairs - 1
        );
        // A queued job is not handed the held chair.
        queue(&jobs, "next", "opencode", &Config::default())?;
        jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        assert_eq!(jobs.read("next")?.status, Status::Queued);
        assert_eq!(jobs.read("held")?.chair, Some(1));
        // With a second chair the queued job takes the free one, not chair 1.
        jobs.schedule_with(2, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        assert_eq!(jobs.read("next")?.chair, Some(2));
        // The retry's gate run holds it as well.
        let mut retry = jobs.read("held")?;
        retry.status = Status::Merging;
        retry.phase = Some("testing crates/core".into());
        assert!(retry.holds_merge_chair());
        // Accepted or failed work frees it.
        for status in [Status::Done, Status::Failed] {
            let mut job = jobs.read("held")?;
            job.status = status;
            assert!(
                !job.holds_merge_chair() && !job.occupies_chair(),
                "{status:?}"
            );
        }
        // So does work the leader refused.
        let mut refused = jobs.read("held")?;
        refused.reviews.push(ReviewRequest {
            base: "base".into(),
            commit: "commit".into(),
            requested: Utc::now(),
            receipt: None,
            verdict: Some(ReviewVerdict {
                action: ReviewAction::Rejected,
                reason: "no".into(),
                at: Utc::now(),
                log_offset: None,
            }),
            dropped: None,
            followup: Default::default(),
        });
        assert!(!refused.holds_merge_chair());
        Ok(())
    }

    #[test]
    fn a_dismissed_or_sessionless_blocked_job_frees_its_chair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        blocked(&jobs, "held", 1)?;
        jobs.dismiss_as("held", Dismissal::Chair)?;
        assert!(!jobs.read("held")?.holds_merge_chair());
        blocked(&jobs, "held", 1)?;
        jobs.dismiss_as("held", Dismissal::Result)?;
        assert!(!jobs.read("held")?.holds_merge_chair());
        blocked(&jobs, "held", 1)?;
        let mut dead = jobs.read("held")?;
        dead.session = None;
        jobs.save(&dead)?;
        assert!(!jobs.read("held")?.occupies_chair());
        queue(&jobs, "next", "opencode", &Config::default())?;
        jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        assert_eq!(jobs.read("next")?.chair, Some(1));
        Ok(())
    }

    #[test]
    fn a_retry_gets_its_own_chair_back_or_any_free_one() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        // The default depends on the machine's memory, and a CI runner can get only one.
        fs::write(room.path().join("room.toml"), "[room]\nchairs = 3\n")?;
        let capacity = RoomPolicy::load(room.path())?.chairs;
        blocked(&jobs, "held", 2)?;
        assert_eq!(jobs.retry_chair(&jobs.read("held")?)?, Some(2));
        // An older record that lost its chair to a job seated there since takes a free one.
        let mut lost = jobs.read("held")?;
        lost.started = Utc::now() - chrono::TimeDelta::seconds(60);
        seated(&jobs, "taker", 2)?;
        assert_eq!(jobs.retry_chair(&lost)?, Some(1));
        // With every chair busy the retry waits as a gate run with no chair, not an error.
        for chair in 1..=capacity {
            if chair != 2 {
                seated(&jobs, &format!("busy{chair}"), chair)?;
            }
        }
        assert_eq!(jobs.retry_chair(&lost)?, None);
        Ok(())
    }

    /// Issue 108: a merging record that still names its chair (a retry by an older roomia) was
    /// hidden once a later job used and left that chair, so readers lost a job on its way to
    /// the branch.
    #[test]
    fn a_merging_job_stays_listed_when_its_old_chair_was_reused() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        seated(&jobs, "retry", 1)?;
        let mut retry = jobs.read("retry")?;
        retry.status = Status::Merging;
        retry.merge_started = Some(Utc::now());
        jobs.save(&retry)?;
        seated(&jobs, "later", 1)?;
        jobs.enter_merge("later")?;
        let mut later = jobs.read("later")?;
        later.status = Status::Done;
        later.merge_started = None;
        jobs.save(&later)?;
        let ids: Vec<String> = Jobs::visible(jobs.records()?)
            .into_iter()
            .map(|job| job.id)
            .collect();
        assert!(ids.contains(&"retry".to_owned()), "{ids:?}");
        Ok(())
    }

    #[test]
    fn finish_from_merging_gives_done_or_blocked_and_keeps_the_merge_record() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        for id in ["good", "bad", "refused"] {
            seated(&jobs, id, 1)?;
            jobs.enter_merge(id)?;
            assert_eq!(jobs.read(id)?.status, Status::Merging);
        }
        jobs.record_merge("good", json!({"state": "accepted"}))?;
        jobs.finish("good", Ok(json!({"text": "done"})))?;
        let good = jobs.read("good")?;
        assert_eq!(good.status, Status::Done);
        assert_eq!(good.merge, Some(json!({"state": "accepted"})));

        let error = anyhow::anyhow!("tests failed");
        jobs.finish("bad", Err(&error))?;
        let bad = jobs.read("bad")?;
        assert_eq!(bad.status, Status::Blocked);
        assert_eq!(bad.error.as_deref(), Some("tests failed"));
        assert!(!bad.status.pending());

        jobs.record_merge(
            "refused",
            json!({"state": "blocked", "reason": "conflict in a.rs"}),
        )?;
        jobs.finish("refused", Ok(json!({"text": "done"})))?;
        let refused = jobs.read("refused")?;
        assert_eq!(refused.status, Status::Blocked);
        let view = jobs.view(&refused, 100)?;
        assert_eq!(view["blocked_reason"], "conflict in a.rs");
        assert_eq!(view["merge"]["state"], "blocked");
        Ok(())
    }

    /// The process of a merging job can die between the recorded landing and `finish_merge`, when
    /// its queue entry is already gone and no recovery comes by.
    #[test]
    fn a_recorded_landing_ends_the_job_without_its_own_process() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        for (id, state, status) in [
            ("landed", "accepted", Status::Done),
            ("untested", "accepted_unverified", Status::Done),
            ("failed", "tests_failed", Status::Merging),
        ] {
            seated(&jobs, id, 1)?;
            jobs.enter_merge(id)?;
            jobs.record_merge(id, json!({"state": state}))?;
            assert_eq!(jobs.read(id)?.status, status, "{id}");
        }

        let mut dead = jobs.read("landed")?;
        dead.pid = u32::MAX;
        jobs.save(&dead)?;
        jobs.reconcile()?;

        let landed = jobs.read("landed")?;
        assert_eq!(landed.status, Status::Done);
        assert_eq!(landed.error, None);
        assert!(landed.finished.is_some());
        Ok(())
    }

    /// The owner of a batch saw the job's process alive and then recorded the landing as not
    /// recovered. The process died in between, and a refresh noticed that first.
    #[test]
    fn a_landing_completes_a_job_a_refresh_blocked_as_interrupted() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        for (id, state, status) in [
            ("landed", "accepted", Status::Done),
            ("failed", "tests_failed", Status::Blocked),
        ] {
            seated(&jobs, id, 1)?;
            jobs.enter_merge(id)?;
            let mut job = jobs.read(id)?;
            job.pid = u32::MAX;
            jobs.save(&job)?;
            jobs.reconcile()?;
            let blocked = jobs.read(id)?;
            assert_eq!(blocked.status, Status::Blocked);
            assert_eq!(blocked.error.as_deref(), Some(MERGE_INTERRUPTED_ERROR));

            jobs.record_merge(id, json!({"state": state}))?;

            let job = jobs.read(id)?;
            assert_eq!(job.status, status, "{id}");
            assert_eq!(job.error.is_none(), status == Status::Done, "{id}");
        }
        Ok(())
    }

    #[test]
    fn recovery_finishes_a_dead_runners_job_with_its_saved_reply() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        for (id, state, status) in [
            ("landed", "accepted", "done"),
            ("conflict", "conflict", "blocked"),
        ] {
            seated(&jobs, id, 1)?;
            jobs.save_reply(id, "agent reply")?;
            jobs.save_merge_result(id, json!({"text": "agent reply", "agent": "codex"}))?;
            jobs.enter_merge(id)?;
            let mut job = jobs.read(id)?;
            job.pid = u32::MAX;
            jobs.save(&job)?;
            let merge = json!({"state": state, "reason": "merge outcome", "recovered": true});
            jobs.record_merge(id, merge.clone())?;
            let view = jobs.status(Some(id))?;
            assert_eq!(view["status"], status);
            assert!(view["merge_seconds"].is_number());
            let result = jobs.result(id)?;
            assert_eq!(result["text"], "agent reply");
            assert_eq!(result["merge"], merge);
            if status == "blocked" {
                assert_eq!(view["blocked_reason"], "merge outcome");
                assert_eq!(result["worktree_merge_blocked"], true);
            }
        }
        Ok(())
    }

    #[test]
    fn merge_wait_is_not_runtime_overrun_or_estimate() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let config = Config {
            estimate: Some(1.0),
            ..Config::default()
        };
        let mut job = Job::running("slow".into(), "codex", &config, "", process::id());
        job.chair = Some(1);
        job.started = Utc::now() - chrono::TimeDelta::seconds(1000);
        jobs.save(&job)?;
        // The agent ran for 10 s, then the job sat in the merge queue for 990 s.
        job.status = Status::Merging;
        job.chair = None;
        job.merge_started = Some(job.started + chrono::TimeDelta::seconds(10));
        jobs.save(&job)?;
        let summary = statusline_jobs(room.path());
        assert_eq!(summary[0].elapsed(Utc::now()), 10);
        assert!(!crate::statusline::overdue(&summary[0], None, Utc::now()));
        jobs.finish("slow", Ok(json!({"text": "done"})))?;
        let done = jobs.read("slow")?;
        assert_eq!(done.status, Status::Done);
        assert!(done.overrun.is_none(), "{:?}", done.overrun);
        let runtime = (done.finished.unwrap() - done.started).num_seconds();
        assert_eq!(runtime, 10);
        assert!((done.merge_seconds.unwrap() - 990.0).abs() < 2.0);
        // The estimate sample is 10 s against a 1 s estimate, not 1000 s.
        let table = Estimates::load(room.path());
        let ratio = table.series("codex", None).unwrap().explicit[0];
        assert!(ratio < 20.0, "ratio {ratio}");
        Ok(())
    }

    #[test]
    fn new_statuses_have_labels_markers_and_order() {
        assert_eq!(Status::Merging.label(None), "merging");
        assert_eq!(Status::Blocked.label(None), "blocked");
        assert_eq!(Status::Blocked.label(Some(2)), "chair 2 (blocked)");
        assert_eq!(Status::Merging.marker(2), "2M");
        assert_eq!(Status::Blocked.marker(2), "2X");
        assert_eq!(Status::Merging.display_order(), 0);
        assert_eq!(Status::Blocked.display_order(), 2);
        assert!(!Status::Blocked.pending());
    }

    #[test]
    fn old_job_json_without_merge_fields_still_loads() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let job = Job::running("old".into(), "codex", &Config::default(), "", process::id());
        let mut value = serde_json::to_value(&job)?;
        assert!(value.get("merge").is_none());
        value.as_object_mut().unwrap().remove("merge_started");
        fs::write(jobs.path("old", "json")?, serde_json::to_vec(&value)?)?;
        let loaded = jobs.read("old")?;
        assert!(loaded.merge.is_none());
        assert_eq!(statusline_jobs(room.path()).len(), 1);
        Ok(())
    }

    fn queue(jobs: &Jobs, id: &str, agent: &str, config: &Config) -> Result<()> {
        jobs.save(&Job::queued(id.into(), agent, config, "", process::id()))
    }

    #[test]
    fn schedule_rereads_only_changed_records_and_keeps_chair_order() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let config = Config::default();
        let _lock = jobs.lock()?;
        queue(&jobs, "aaa", "codex", &config)?;
        queue(&jobs, "bbb", "codex", &config)?;
        let path = jobs.path("aaa", "json")?;
        let before = jobs.records_cached()?;
        // Same length and mtime, new content in place: an unchanged stamp is not reread.
        let original = fs::read_to_string(&path)?;
        let modified = fs::metadata(&path)?.modified()?;
        let tampered = original.replacen("\"aaa\"", "\"zzz\"", 1);
        assert_eq!(tampered.len(), original.len());
        fs::write(&path, &tampered)?;
        let file = OpenOptions::new().write(true).open(&path)?;
        file.set_modified(modified)?;
        let cached = jobs.records_cached()?;
        assert_eq!(
            cached.iter().map(|job| &job.id).collect::<Vec<_>>(),
            before.iter().map(|job| &job.id).collect::<Vec<_>>()
        );
        assert!(cached.iter().any(|job| job.id == "aaa"));
        // A changed record is read again (here it no longer matches its name and is skipped).
        file.set_modified(modified + Duration::from_secs(5))?;
        let changed = jobs.records_cached()?;
        assert!(changed.iter().all(|job| job.id != "aaa"));
        fs::write(&path, &original)?;
        // Chair order follows start time then id, whatever the cache holds.
        let mut first = jobs.read("aaa")?;
        first.started = Utc::now() - chrono::TimeDelta::seconds(10);
        jobs.save(&first)?;
        jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        assert_eq!(jobs.read("aaa")?.status, Status::Running);
        assert_eq!(jobs.read("bbb")?.status, Status::Queued);
        // A removed record leaves the result.
        fs::remove_file(jobs.path("bbb", "json")?)?;
        assert!(jobs.records_cached()?.iter().all(|job| job.id != "bbb"));
        Ok(())
    }

    #[test]
    fn schedule_holds_a_job_behind_an_earlier_one_on_the_same_file() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let config = Config::default();
        let _lock = jobs.lock()?;
        let start = Utc::now() - chrono::TimeDelta::seconds(30);
        for (n, (id, edit)) in [("aaa", "a.rs"), ("bbb", "a.rs"), ("ccc", "c.rs")]
            .into_iter()
            .enumerate()
        {
            queue(&jobs, id, "codex", &config)?;
            let mut job = jobs.read(id)?;
            job.started = start + chrono::TimeDelta::seconds(n as i64);
            job.access = Some(JobAccess {
                edit: vec![edit.into()],
                ..JobAccess::default()
            });
            jobs.save(&job)?;
        }
        // Two chairs: bbb would fit, but aaa is ahead of it on a.rs; ccc passes both.
        jobs.schedule_with(2, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        assert_eq!(jobs.read("aaa")?.status, Status::Running);
        let held = jobs.read("bbb")?;
        assert_eq!(held.status, Status::Queued);
        let wait = held.file_wait.expect("bbb names what it waits for");
        assert_eq!(
            (wait.job.as_str(), wait.paths),
            ("aaa", vec!["a.rs".into()])
        );
        let passed = jobs.read("ccc")?;
        assert_eq!(passed.status, Status::Running);
        assert!(passed.file_wait.is_none());
        Ok(())
    }

    #[test]
    fn schedule_waits_on_files_only_when_a_job_writes_the_room_checkout() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let config = Config::default();
        let _lock = jobs.lock()?;
        let start = Utc::now() - chrono::TimeDelta::seconds(30);
        for (n, (id, isolated)) in [("aaa", true), ("bbb", true), ("ccc", false)]
            .into_iter()
            .enumerate()
        {
            queue(&jobs, id, "codex", &config)?;
            let mut job = jobs.read(id)?;
            job.started = start + chrono::TimeDelta::seconds(n as i64);
            job.isolated = isolated;
            job.access = Some(JobAccess {
                edit: vec!["a.rs".into()],
                ..JobAccess::default()
            });
            jobs.save(&job)?;
        }
        jobs.schedule_with(3, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        assert_eq!(jobs.read("aaa")?.status, Status::Running);
        assert_eq!(jobs.read("bbb")?.status, Status::Running);
        let held = jobs.read("ccc")?;
        assert_eq!(held.status, Status::Queued);
        assert_eq!(
            held.file_wait.as_ref().map(|wait| wait.job.as_str()),
            Some("aaa")
        );
        Ok(())
    }

    #[test]
    fn schedule_clears_file_wait_when_the_job_only_waits_for_a_chair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let config = Config::default();
        let _lock = jobs.lock()?;
        let start = Utc::now() - chrono::TimeDelta::seconds(30);
        for (n, id) in ["aaa", "bbb"].into_iter().enumerate() {
            queue(&jobs, id, "codex", &config)?;
            let mut job = jobs.read(id)?;
            job.started = start + chrono::TimeDelta::seconds(n as i64);
            job.access = Some(JobAccess {
                edit: vec!["a.rs".into()],
                ..JobAccess::default()
            });
            jobs.save(&job)?;
        }
        // One chair: aaa runs and bbb waits on its file.
        jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        assert_eq!(jobs.read("aaa")?.status, Status::Running);
        let held = jobs.read("bbb")?;
        assert_eq!(held.status, Status::Queued);
        assert_eq!(
            held.file_wait.as_ref().map(|wait| wait.job.as_str()),
            Some("aaa")
        );
        // aaa finishes and another job takes the only chair: bbb still waits, but no
        // longer on files.
        let mut done = jobs.read("aaa")?;
        done.status = Status::Done;
        done.finished = Some(Utc::now());
        jobs.save(&done)?;
        seated(&jobs, "holder", 1)?;
        jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        let held = jobs.read("bbb")?;
        assert_eq!(held.status, Status::Queued);
        assert!(held.file_wait.is_none());
        Ok(())
    }

    #[test]
    fn queued_job_sleeps_with_backoff_before_taking_a_chair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let mut config = Config::default();
        config.sessions.continuation = Continue::Latest(true);
        let running = File::create(room.path().join(".codex.lock"))?;
        running.lock_file_shared()?;
        {
            let _lock = jobs.lock()?;
            queue(&jobs, "waiting", "codex", &config)?;
        }
        let mut delays = [200, 400, 800, 1600, 2000, 2000].into_iter();
        jobs.await_chair_with("waiting", |delay| {
            assert_eq!(delay, Duration::from_millis(delays.next().unwrap()));
            jobs.open_directory().unwrap().try_lock_file().unwrap();
            if delays.len() == 0 {
                running.unlock_file().unwrap();
            }
        })?;
        assert_eq!(delays.len(), 0);
        assert_eq!(jobs.read("waiting")?.status, Status::Running);
        Ok(())
    }

    /// A job that keeps `chair` until the leader acts: in review, or blocked with a session.
    fn held_for_leader(
        jobs: &Jobs,
        id: &str,
        agent: &str,
        chair: usize,
        status: Status,
    ) -> Result<()> {
        let mut job = Job::running(id.into(), agent, &Config::default(), "", process::id());
        job.chair = Some(chair);
        job.status = status;
        job.phase = (status == Status::Review).then(|| REVIEW_PHASE.into());
        job.session = Some("session".into());
        job.finished = Some(Utc::now());
        jobs.save(&job)
    }

    #[test]
    fn a_wait_ends_when_only_the_leader_who_waits_could_free_a_chair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        // No memory limit: the last call here must be seated on a busy machine too.
        fs::write(
            room.path().join("room.toml"),
            "[room]\nchairs = 2\nmin_free_mem = \"0\"\n",
        )?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        held_for_leader(&jobs, "review1", "codex", 1, Status::Review)?;
        held_for_leader(&jobs, "blocked1", "opencode", 2, Status::Blocked)?;

        // The leader's foreground call names both jobs and ends as failed.
        let error = jobs
            .run_sync_with(
                "claude",
                &Config::default(),
                "",
                |_| -> Result<()> { panic!("the call got a chair") },
                |()| Value::Null,
                Submission {
                    leader_waits: true,
                    ..Submission::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "review1 (codex, waiting for leader review), blocked1 (opencode, blocked)"
            ),
            "{error}"
        );
        let call = jobs
            .records()?
            .into_iter()
            .find(|job| job.agent == "claude")
            .context("missing call")?;
        assert_eq!(call.status, Status::Failed);

        // Nobody waits for a background call, and the process that waited for the other died: the
        // leader can act, so both keep waiting (#349).
        for (id, leader_call) in [
            ("detached", None),
            ("orphan", Some((u32::MAX - 1, Some(1)))),
        ] {
            queue(&jobs, id, "claude", &Config::default())?;
            let mut job = jobs.read(id)?;
            job.leader_call = leader_call;
            jobs.save(&job)?;
            let mut sleeps = 0;
            let error = jobs
                .await_chair_with(id, |_| {
                    sleeps += 1;
                    TEST_STOP.set(sleeps == 3);
                })
                .unwrap_err();
            TEST_STOP.set(false);
            assert_eq!((sleeps, error.to_string().as_str()), (3, "job cancelled"));
            fs::remove_file(jobs.path(id, "json")?)?;
        }

        // A running job frees its chair by itself, so the foreground call waits for it.
        fs::remove_file(jobs.path("blocked1", "json")?)?;
        seated(&jobs, "busy", 2)?;
        queue(&jobs, "waits", "claude", &Config::default())?;
        let mut job = jobs.read("waits")?;
        job.leader_call = Some(this_process());
        jobs.save(&job)?;
        let mut sleeps = 0;
        jobs.await_chair_with("waits", |_| {
            sleeps += 1;
            if sleeps == 2 {
                jobs.finish("busy", Ok(json!({"text": "done"}))).unwrap();
            }
        })?;
        assert_eq!(sleeps, 2);
        assert_eq!(jobs.read("waits")?.chair, Some(2));
        Ok(())
    }

    #[test]
    fn a_wait_ends_when_the_leader_holds_up_every_chair_of_the_agent() -> Result<()> {
        fn never_sleeps(_: Duration) {
            panic!("the wait went on");
        }
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        // Both defaults depend on the machine, and two chairs must stay free to take here.
        fs::write(
            room.path().join("room.toml"),
            "[room]\nchairs = 4\nmin_free_mem = \"0\"\n",
        )?;
        fs::write(room.path().join("routing.toml"), "[codex]\nchairs = 1\n")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        held_for_leader(&jobs, "review1", "codex", 1, Status::Review)?;
        held_for_leader(&jobs, "blocked1", "opencode", 2, Status::Blocked)?;
        let foreground = |id: &str, agent: &str, continues: bool| -> Result<()> {
            queue(&jobs, id, agent, &Config::default())?;
            let mut job = jobs.read(id)?;
            job.continues = continues;
            job.leader_call = Some(this_process());
            jobs.save(&job)
        };

        // Two chairs are free, but not for codex or a call that continues an opencode session.
        for (id, agent, continues, holder, other) in [
            ("capped", "codex", false, "review1", "blocked1"),
            ("resumes", "opencode", true, "blocked1", "review1"),
        ] {
            foreground(id, agent, continues)?;
            let error = jobs
                .await_chair_with(id, never_sleeps)
                .unwrap_err()
                .to_string();
            assert!(error.contains(holder) && !error.contains(other), "{error}");
            fs::remove_file(jobs.path(id, "json")?)?;
        }
        foreground("free", "claude", false)?;
        jobs.await_chair_with("free", never_sleeps)?;

        // A call that falls back to the capped agent goes back to the queue and stops there.
        let error = jobs
            .attempt("free", "codex", &Config::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("review1"), "{error}");
        Ok(())
    }

    #[test]
    fn a_merge_or_send_back_the_leader_waits_for_ends_its_wait_for_a_chair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("room.toml"), "[room]\nchairs = 1\n")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        seated(&jobs, "merger", 1)?;
        jobs.enter_merge("merger")?;
        let mut merger = jobs.read("merger")?;
        merger.leader_call = Some(this_process());
        jobs.save(&merger)?;
        held_for_leader(&jobs, "holder", "opencode", 1, Status::Review)?;

        let error = jobs
            .begin_fix("merger", Rounds::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("holder (opencode"), "{error}");
        let merger = jobs.read("merger")?;
        assert_eq!((merger.status, merger.chair), (Status::Merging, None));
        assert!(merger.wants_chair_since.is_none());

        // `roomia merge send-back` waits in the foreground; the review stays open.
        held_for_leader(&jobs, "sent", "codex", 1, Status::Review)?;
        let mut sent = jobs.read("sent")?;
        sent.chair = None;
        jobs.save(&sent)?;
        let error = jobs
            .run_review_revision("id sent", "Again", |_| panic!("the revision got a chair"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("holder (opencode"), "{error}");
        assert_eq!(jobs.read("sent")?.status, Status::Review);
        Ok(())
    }

    #[test]
    fn a_queued_job_that_is_cancelled_or_abandoned_records_no_runtime() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let hour_ago = Utc::now() - chrono::TimeDelta::hours(1);
        for id in ["cancelled", "abandoned"] {
            let mut job = Job::queued(id.into(), "codex", &Config::default(), "", process::id());
            job.started = hour_ago;
            if id == "abandoned" {
                // The process that waited for the chair died.
                job.pid = u32::MAX - 1;
                job.birth = Some(1);
            }
            jobs.save(&job)?;
        }
        assert_eq!(statusline_jobs(room.path()).len(), 2);
        for job in statusline_jobs(room.path()) {
            assert_eq!(job.elapsed(Utc::now()), 0, "{}", job.id);
        }

        jobs.cancel("id cancelled")?;
        jobs.status(Some("id abandoned"))?;
        for id in ["cancelled", "abandoned"] {
            let job = jobs.read(id)?;
            assert_eq!(job.status, Status::Failed, "{id}");
            assert_eq!(job.finished, Some(job.started), "{id}");
            assert!(job.overrun.is_none(), "{id}: {:?}", job.overrun);
        }
        Ok(())
    }

    #[test]
    fn queued_job_stops_waiting_when_cancelled_during_the_wait() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let mut config = Config::default();
        config.sessions.continuation = Continue::Latest(true);
        let running = File::create(room.path().join(".codex.lock"))?;
        running.lock_file_shared()?;
        {
            let _lock = jobs.lock()?;
            queue(&jobs, "waiting", "codex", &config)?;
        }
        let mut sleeps = 0;
        let error = jobs
            .await_chair_with("waiting", |_| {
                sleeps += 1;
                TEST_STOP.set(true);
            })
            .unwrap_err();
        TEST_STOP.set(false);
        assert_eq!(error.to_string(), "job cancelled");
        assert_eq!(sleeps, 1);
        Ok(())
    }

    #[test]
    fn fresh_jobs_of_one_agent_sit_together_up_to_its_cap() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let _lock = jobs.lock()?;
        let config = Config::default();
        for id in ["a1", "a2", "a3"] {
            queue(&jobs, id, "codex", &config)?;
        }
        // A fresh call holds the agent lock shared for its run; it does not stop the others.
        let running = File::create(room.path().join(".codex.lock"))?;
        running.lock_file_shared()?;
        jobs.schedule(4, &Settings::default())?;
        for (id, chair) in [("a1", 1), ("a2", 2), ("a3", 3)] {
            assert_eq!(jobs.read(id)?.chair, Some(chair));
        }

        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("routing.toml"), "[codex]\nchairs = 2\n")?;
        let settings = Settings::load(room.path())?;
        assert_eq!(settings.chairs("codex"), Some(2));
        let jobs = Jobs::new(&room);
        let _lock = jobs.lock()?;
        for id in ["b1", "b2", "b3"] {
            queue(&jobs, id, "codex", &config)?;
        }
        queue(&jobs, "b4", "claude", &config)?;
        jobs.schedule(4, &settings)?;
        assert_eq!(jobs.read("b1")?.chair, Some(1));
        assert_eq!(jobs.read("b2")?.chair, Some(2));
        assert_eq!(jobs.read("b3")?.status, Status::Queued);
        assert_eq!(jobs.read("b4")?.chair, Some(3));
        Ok(())
    }

    #[test]
    fn a_continuing_job_waits_for_the_agents_running_jobs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let _lock = jobs.lock()?;
        let fresh = Config::default();
        let mut resume = Config::default();
        resume.sessions.continuation = Continue::Latest(true);
        let settings = Settings::default();

        // A fresh call still in its adapter (its job record already gone) holds the agent
        // lock shared: a continuing job must not resume a session that call may be writing.
        let running = File::create(room.path().join(".codex.lock"))?;
        running.lock_file_shared()?;
        queue(&jobs, "c1", "codex", &resume)?;
        queue(&jobs, "c2", "codex", &fresh)?;
        queue(&jobs, "c3", "claude", &fresh)?;
        jobs.schedule(4, &settings)?;
        assert!(jobs.read("c1")?.continues);
        assert_eq!(jobs.read("c1")?.status, Status::Queued);
        // The agent's later fresh job does not pass the standing one; other agents do.
        assert_eq!(jobs.read("c2")?.status, Status::Queued);
        assert_eq!(jobs.read("c3")?.chair, Some(1));
        running.unlock_file()?;
        jobs.schedule(4, &settings)?;
        assert_eq!(jobs.read("c1")?.chair, Some(2));
        // Fresh calls may run beside the continuing one once it has picked its session.
        assert_eq!(jobs.read("c2")?.chair, Some(3));

        // A seated job of the agent keeps a continuing job standing too.
        queue(&jobs, "c4", "codex", &resume)?;
        jobs.schedule(4, &settings)?;
        assert_eq!(jobs.read("c4")?.status, Status::Queued);
        Ok(())
    }

    #[test]
    fn concurrent_jobs_of_one_agent_keep_their_sessions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let config = Config::default();
        drop(jobs.lock()?);
        for id in ["d1", "d2"] {
            jobs.save(&Job::running(
                id.into(),
                "codex",
                &config,
                "",
                process::id(),
            ))?;
        }
        thread::scope(|scope| {
            for (id, session) in [("d1", "s1"), ("d2", "s2")] {
                let (jobs, room) = (&jobs, &room);
                scope.spawn(move || {
                    for _ in 0..20 {
                        jobs.record_session(id, session).unwrap();
                        room.set_session("codex", session).unwrap();
                    }
                });
            }
        });
        assert_eq!(jobs.read("d1")?.session.as_deref(), Some("s1"));
        assert_eq!(jobs.read("d2")?.session.as_deref(), Some("s2"));
        let latest = room.read_session("codex")?;
        assert!(matches!(latest.as_deref(), Some("s1" | "s2")));
        // `continue: true` resumes the session recorded last.
        jobs.record_session("d1", "s3")?;
        let (_, newest) = jobs
            .latest_session(
                "codex",
                Some("codex"),
                config.account_dir("codex").as_deref(),
                &[],
            )?
            .unwrap();
        assert_eq!(newest, "s3");
        Ok(())
    }

    /// Comms C12: below `[room] min_free_mem` no second chair is taken; the first job of an idle
    /// room still starts, and the queue moves once memory is back.
    #[test]
    fn low_memory_holds_further_chairs_but_never_the_first() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let jobs = Jobs::new(&room);
        drop(jobs.lock()?);
        let config = Config::default();
        let settings = Settings::default();
        let caps = BTreeMap::new();
        let queue = |id: &str, agent: &str| {
            jobs.save(&Job::queued(id.into(), agent, &config, "", process::id()))
        };
        let short = Memory {
            min_free: Some(4 << 30),
            available: Some(1 << 30),
        };
        queue("first", "codex")?;
        queue("second", "claude")?;
        jobs.schedule_with(4, &settings, &caps, short)?;
        assert_eq!(jobs.read("first")?.status, Status::Running);
        assert_eq!(jobs.read("second")?.status, Status::Queued);
        // Unknown memory never blocks; neither does a room without the setting.
        let unknown = Memory {
            min_free: Some(4 << 30),
            available: None,
        };
        assert!(!unknown.short() && !Memory::default().short());
        let plenty = Memory {
            min_free: Some(4 << 30),
            available: Some(8 << 30),
        };
        jobs.schedule_with(4, &settings, &caps, plenty)?;
        assert_eq!(jobs.read("second")?.status, Status::Running);
        Ok(())
    }

    #[test]
    fn min_free_mem_reads_sizes_with_units() -> Result<()> {
        assert_eq!(
            RoomPolicy::parse("[room]\nmin_free_mem = \"4G\"\n")?.min_free_mem,
            Some(4 << 30)
        );
        assert_eq!(crate::call_policy::parse_memory("512MiB")?, 512 << 20);
        assert_eq!(crate::call_policy::parse_memory("1.5g")?, 3 << 29);
        assert!(RoomPolicy::parse("[room]\nmin_free_mem = \"4\"\n").is_err());
        assert!(RoomPolicy::parse("[room]\nmin_free_mem = 4\n").is_err());
        // Unset: a quarter of the RAM (nothing where RAM is unreadable); "0" is no limit.
        assert_eq!(
            RoomPolicy::parse("")?.min_free_mem,
            crate::platform::total_memory().map(crate::call_policy::auto_min_free_mem)
        );
        assert_eq!(
            RoomPolicy::parse("[room]\nmin_free_mem = \"0\"\n")?.min_free_mem,
            Some(0)
        );
        Ok(())
    }

    #[test]
    fn a_global_chair_cap_keeps_the_second_rooms_job_standing_until_the_first_finishes()
    -> Result<()> {
        let (first_dir, second_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let (first, second) = (
            Room::init(first_dir.path())?,
            Room::init(second_dir.path())?,
        );
        let (one, two) = (Jobs::new(&first), Jobs::new(&second));
        drop((one.lock()?, two.lock()?));
        let config = Config::default();
        let settings = Settings::default();
        let caps = BTreeMap::from([("codex".to_owned(), 1)]);
        let queue = |jobs: &Jobs, id: &str| {
            jobs.save(&Job::queued(id.into(), "codex", &config, "", process::id()))
        };
        queue(&one, "first")?;
        one.schedule_with(4, &settings, &caps, Memory::default())?;
        assert_eq!(one.read("first")?.status, Status::Running);
        queue(&two, "second")?;
        two.schedule_with(4, &settings, &caps, Memory::default())?;
        assert_eq!(two.read("second")?.status, Status::Queued);
        // Without the section, or for another agent, the room is not held back.
        two.schedule_with(4, &settings, &BTreeMap::new(), Memory::default())?;
        assert_eq!(two.read("second")?.status, Status::Running);
        let mut job = two.read("second")?;
        job.status = Status::Queued;
        job.chair = None;
        two.save(&job)?;
        let mut done = one.read("first")?;
        done.status = Status::Done;
        done.finished = Some(Utc::now());
        one.save(&done)?;
        two.schedule_with(4, &settings, &caps, Memory::default())?;
        assert_eq!(two.read("second")?.status, Status::Running);
        Ok(())
    }

    #[test]
    fn a_result_states_passed_failed_and_ignored_tests_quoted_in_the_reply() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        for (id, reply) in [
            (
                "ran",
                "All tests pass.\n```\ntest result: ok. 197 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 3.02s\n\
                 test result: FAILED. 48 passed; 8 failed; 3 ignored; 0 measured; 0 filtered out\n```\n",
            ),
            ("claimed", "All tests pass."),
        ] {
            let mut job = Job::running(id.into(), "codex", &Config::default(), "", process::id());
            job.status = Status::Done;
            job.finished = Some(Utc::now());
            job.result = Some(json!({"agent": "codex"}));
            jobs.save(&job)?;
            jobs.save_reply(id, reply)?;
        }
        assert_eq!(
            jobs.result("id ran")?["tests"],
            "245 passed, 8 failed, 4 ignored or skipped (from 2 cargo test summary lines in the reply)"
        );
        assert!(jobs.result("id claimed")?.get("tests").is_none());
        Ok(())
    }

    #[test]
    fn a_fallback_must_take_the_global_lock_before_claiming_a_capped_agent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = Room::init(dir.path().join("first"))?;
        let second = Room::init(dir.path().join("second"))?;
        let (one, two) = (Jobs::new(&first), Jobs::new(&second));
        fs::create_dir_all(&one.0)?;
        fs::create_dir_all(&two.0)?;
        let config = Config::default();
        let caps = BTreeMap::from([("codex".to_owned(), 1)]);
        let mut job = Job::running("first".into(), "opencode", &config, "", process::id());
        job.chair = Some(1);
        one.save(&job)?;

        // Make the lock impossible to acquire. A fallback must not publish a seat without it.
        let lock_path = crate::state::base_path()?.join("rooms/.chairs.lock");
        fs::create_dir(&lock_path)?;
        assert!(one.attempt_with("first", "codex", &config, &caps).is_err());
        assert_eq!(one.read("first")?.agent, "opencode");
        fs::remove_dir(lock_path)?;

        assert_eq!(one.attempt_with("first", "codex", &config, &caps)?, Some(1));
        two.save(&Job::queued(
            "second".into(),
            "codex",
            &config,
            "",
            process::id(),
        ))?;
        two.schedule_with(4, &Settings::default(), &caps, Memory::default())?;
        assert_eq!(two.read("second")?.status, Status::Queued);
        Ok(())
    }

    #[test]
    fn a_stale_statusline_snapshot_cannot_restore_a_finished_sync_jobs_seat() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        jobs.save(&Job::running(
            "sync".into(),
            "codex",
            &Config::default(),
            "",
            process::id(),
        ))?;
        let snapshot = statusline_jobs(room.path());
        assert_eq!(snapshot[0].status, Status::Running);

        jobs.finish("sync", Ok(json!({"text": "done"})))?;
        assert_eq!(jobs.read("sync")?.status, Status::Done);
        assert_eq!(registry::seated_elsewhere(dir.path(), "codex"), 0);
        registry::register_pending(room.path(), &snapshot, Utc::now());
        assert_eq!(registry::seated_elsewhere(dir.path(), "codex"), 0);
        let later = Utc::now() + chrono::TimeDelta::days(1);
        assert!(registry::other_rooms(dir.path(), later, |_| chrono::TimeDelta::zero()).is_empty());
        Ok(())
    }

    #[test]
    fn a_cancelled_call_holds_its_global_chair_until_the_runner_finishes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = Room::init(dir.path().join("first"))?;
        let second = Room::init(dir.path().join("second"))?;
        let (one, two) = (Jobs::new(&first), Jobs::new(&second));
        fs::create_dir_all(&one.0)?;
        fs::create_dir_all(&two.0)?;
        let config = Config::default();
        let settings = Settings::default();
        let caps = BTreeMap::from([("codex".to_owned(), 1)]);
        let mut job = Job::running("first".into(), "codex", &config, "", process::id());
        job.chair = Some(1);
        one.save(&job)?;

        // Cancellation has been saved, but the runner has yet to reap its adapter.
        job.status = Status::Failed;
        job.error = Some("cancelled".into());
        job.finished = Some(Utc::now());
        job.stopping = true;
        one.save(&job)?;
        two.save(&Job::queued(
            "second".into(),
            "codex",
            &config,
            "",
            process::id(),
        ))?;
        two.schedule_with(4, &settings, &caps, Memory::default())?;
        assert_eq!(two.read("second")?.status, Status::Queued);

        one.finish("first", Err(&anyhow::anyhow!("job cancelled")))?;
        assert_eq!(one.read("first")?.status, Status::Failed);
        two.schedule_with(4, &settings, &caps, Memory::default())?;
        assert_eq!(two.read("second")?.status, Status::Running);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn runner_regression_cancel_before_loading_the_plan_releases_the_chair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path().join("room"))?;
        let jobs = Jobs::new(&room);
        let id = "startup";
        drop(jobs.lock()?);
        fs::write(jobs.path(id, "run")?, RUNNER_LOCK_FORMAT)?;
        let mut job = Job::running(id.into(), "codex", &Config::default(), "", process::id());
        job.chair = Some(1);
        // The runner has installed its SIGTERM handler, and cancel saved before it loaded the job.
        job.status = Status::Failed;
        job.error = Some("cancelled".into());
        job.finished = Some(Utc::now());
        job.stopping = true;
        jobs.save(&job)?;
        assert_eq!(registry::seated_elsewhere(temp.path(), "codex"), 1);

        jobs.run(id, |_, _| panic!("cancelled job started its adapter"))?;

        let job = jobs.read(id)?;
        assert!(!job.stopping);
        assert_eq!(job.status, Status::Failed);
        assert_eq!(job.error.as_deref(), Some("cancelled"));
        assert_eq!(registry::seated_elsewhere(temp.path(), "codex"), 0);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn runner_regression_failed_start_schedule_discards_the_job_and_lock() -> Result<()> {
        use nix::{
            errno::Errno,
            sys::wait::{WaitPidFlag, waitpid},
        };

        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        // Opening the agent lock fails during scheduling, after start spawned and saved the job.
        std::os::unix::fs::symlink(".codex.lock", room.path().join(".codex.lock"))?;
        let error = jobs
            .start(&room, "codex", &Config::default(), "", json!({}))
            .unwrap_err();
        assert!(
            error.chain().any(|cause| {
                cause
                    .downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error)
                    == Some(nix::libc::ELOOP)
            }),
            "unexpected launch error: {error:#}"
        );

        // The runner may already have exited. Require that start reaped it, and
        // restrict the check to this thread's children so parallel tests are unaffected.
        assert_eq!(
            waitpid(None, Some(WaitPidFlag::__WNOTHREAD)),
            Err(Errno::ECHILD)
        );

        let leftovers = fs::read_dir(&jobs.0)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()?;
        assert!(
            leftovers
                .iter()
                .all(|path| path.extension() == Some(OsStr::new("log"))),
            "{leftovers:?}"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn runner_regression_an_unverifiable_reused_pid_does_not_hold_a_seat() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path().join("room"))?;
        let jobs = Jobs::new(&room);
        drop(jobs.lock()?);
        let id = "reused";
        let path = jobs.path(id, "run")?;
        fs::write(&path, RUNNER_LOCK_FORMAT)?;
        let runner = jobs.hold_runner_lock(id)?;
        runner.set_modified(SystemTime::now() - Duration::from_secs(60))?;
        // This PID exists, but there is no saved birth time tying it to the original runner.
        let mut job = Job::running(id.into(), "codex", &Config::default(), "", process::id());
        job.birth = None;
        job.chair = Some(1);
        jobs.save(&job)?;
        assert_eq!(registry::seated_elsewhere(temp.path(), "codex"), 1);

        // Release the lock explicitly so an unrelated test's fork cannot delay the release.
        let mut request = runner_lock_request();
        request.l_type = nix::libc::F_UNLCK as _;
        nix::fcntl::fcntl(&runner, nix::fcntl::FcntlArg::F_OFD_SETLK(&request))?;
        assert_eq!(registry::seated_elsewhere(temp.path(), "codex"), 0);
        jobs.refresh(&mut job)?;
        assert_eq!(job.status, Status::Failed);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn runner_regression_a_sync_job_survives_a_pid_namespace_observer() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let id = jobs.run_sync(
            "codex",
            &Config::default(),
            "",
            |id| {
                // Simulate a status reader in a namespace where this runner's PID is invisible.
                let mut job = jobs.read(id)?;
                job.pid = u32::MAX - 1;
                jobs.save(&job)?;
                if let Ok(file) = File::options().write(true).open(jobs.path(id, "run")?) {
                    file.set_modified(SystemTime::now() - Duration::from_secs(60))?;
                }
                assert_eq!(jobs.status(Some(&format!("id {id}")))?["status"], "running");
                Ok(id.to_owned())
            },
            |_| json!({"text": "done"}),
        )?;
        assert_eq!(jobs.read(&id)?.status, Status::Done);
        Ok(())
    }

    #[test]
    fn a_dead_process_in_another_room_does_not_hold_a_global_chair() -> Result<()> {
        let (first_dir, second_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let (first, second) = (
            Room::init(first_dir.path())?,
            Room::init(second_dir.path())?,
        );
        let (one, two) = (Jobs::new(&first), Jobs::new(&second));
        drop((one.lock()?, two.lock()?));
        let config = Config::default();
        let settings = Settings::default();
        let caps = BTreeMap::from([("codex".to_owned(), 1)]);
        // The other room's runner died while the job still says running.
        one.save(&Job::running(
            "ghost".into(),
            "codex",
            &config,
            "",
            process::id(),
        ))?;
        let dead = u32::MAX - 1;
        let mut ghost = one.read("ghost")?;
        ghost.pid = dead;
        ghost.birth = None;
        one.save(&ghost)?;
        two.save(&Job::queued(
            "second".into(),
            "codex",
            &config,
            "",
            process::id(),
        ))?;
        two.schedule_with(4, &settings, &caps, Memory::default())?;
        assert_eq!(two.read("second")?.status, Status::Running);
        Ok(())
    }

    fn dead_pid_job(jobs: &Jobs, id: &str) -> Result<()> {
        let mut job = Job::running(id.into(), "codex", &Config::default(), "", process::id());
        // A pid this observer cannot resolve: dead, or alive in another pid namespace.
        job.pid = u32::MAX - 1;
        job.birth = Some(1);
        jobs.save(&job)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_liveness_probe_cannot_exclude_the_starting_runner() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let path = jobs.path("start", "run")?;
        fs::write(&path, RUNNER_LOCK_FORMAT)?;
        assert!(runner_alive(&jobs.0, "start", u32::MAX - 1, Some(1)));

        // Pause an old-style probe after it has acquired its shared lock.
        let probe = File::open(&path)?;
        probe.try_lock_file_shared()?;
        let runner = jobs.hold_runner_lock("start")?;
        assert!(jobs.hold_runner_lock("start").is_err());

        File::options()
            .write(true)
            .open(&path)?
            .set_modified(SystemTime::now() - Duration::from_secs(60))?;
        assert!(runner_alive(&jobs.0, "start", u32::MAX - 1, Some(1)));
        drop(runner);
        wait_until_unlocked(&path)?;
        assert!(!runner_alive(&jobs.0, "start", u32::MAX - 1, Some(1)));
        Ok(())
    }

    #[test]
    fn a_live_runner_in_another_pid_namespace_is_not_marked_stale() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        dead_pid_job(&jobs, "live1")?;
        // The runner holds its lock; the observer cannot see its pid, as from inside a sandbox.
        let runner = jobs.hold_runner_lock("live1")?;
        assert!(jobs.hold_runner_lock("live1").is_err());
        // A duplicate owns the same open file description, just like a descriptor inherited
        // across fork. Keep only that descriptor open while checking liveness.
        let inherited = runner.try_clone()?;
        drop(runner);
        let mut job = jobs.read("live1")?;
        jobs.refresh(&mut job)?;
        assert_eq!(job.status, Status::Running);
        assert_eq!(jobs.status(Some("live1"))?["status"], "running");
        assert_eq!(jobs.listed()?[0].status, Status::Running);
        assert_eq!(statusline_jobs(room.path())[0].status, Status::Running);
        assert_eq!(jobs.read("live1")?.status, Status::Running);
        // The runner dies (the lock goes with it): now it is stale, once the start grace is over.
        drop(inherited);
        let run = jobs.path("live1", "run")?;
        wait_until_unlocked(&run)?;
        File::options()
            .write(true)
            .open(&run)?
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))?;
        assert_eq!(statusline_jobs(room.path())[0].status, Status::Failed);
        jobs.refresh(&mut job)?;
        assert_eq!(job.status, Status::Failed);
        assert_eq!(
            jobs.read("live1")?.error.as_deref(),
            Some("stale job: runner exited without recording a result")
        );
        Ok(())
    }

    #[test]
    fn a_live_handed_off_runner_in_another_pid_namespace_is_not_marked_stale() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        // A revision runner and an approved-merge runner whose pids this observer cannot
        // verify, as from inside another PID namespace. Neither holds `.run`.
        let (revision_pid, merge_pid) = (u32::MAX - 1, u32::MAX - 2);
        decided(
            &jobs,
            "rev",
            ReviewAction::SentBack,
            Status::Running,
            revision_pid,
        )?;
        decided(
            &jobs,
            "appr",
            ReviewAction::Approved,
            Status::Merging,
            merge_pid,
        )?;
        let revision = hold_handoff_lock(&jobs.0, "rev", revision_pid)?;
        let approval = hold_handoff_lock(&jobs.0, "appr", merge_pid)?;
        for (id, status) in [("rev", Status::Running), ("appr", Status::Merging)] {
            let mut job = jobs.read(id)?;
            jobs.refresh(&mut job)?;
            assert_eq!(job.status, status, "{id}");
        }
        // The runners die: the locks go, and past the start grace both read dead again.
        drop(revision);
        drop(approval);
        for (id, pid, error) in [
            ("rev", revision_pid, REVISION_INTERRUPTED_ERROR),
            ("appr", merge_pid, MERGE_INTERRUPTED_ERROR),
        ] {
            let path = handoff_lock_path(&jobs.0, id, pid);
            wait_until_unlocked(&path)?;
            File::options()
                .write(true)
                .open(&path)?
                .set_modified(SystemTime::now() - Duration::from_secs(60))?;
            let mut job = jobs.read(id)?;
            jobs.refresh(&mut job)?;
            assert_eq!(job.status, Status::Blocked, "{id}");
            assert_eq!(jobs.read(id)?.error.as_deref(), Some(error), "{id}");
        }
        Ok(())
    }

    #[test]
    fn a_runner_that_never_started_is_stale_after_the_grace_and_a_new_one_is_not() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        for id in ["fresh", "nofile"] {
            dead_pid_job(&jobs, id)?;
        }
        // Created by `start` an instant before the runner locks it.
        File::create(jobs.path("fresh", "run")?)?;
        for (id, expected) in [("fresh", Status::Running), ("nofile", Status::Failed)] {
            let mut job = jobs.read(id)?;
            jobs.refresh(&mut job)?;
            assert_eq!(job.status, expected, "{id}");
        }
        Ok(())
    }

    #[test]
    fn an_existing_runner_using_flock_is_still_visible() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let legacy = File::create(jobs.path("legacy", "run")?)?;
        legacy.set_modified(SystemTime::now() - Duration::from_secs(60))?;
        legacy.try_lock_file()?;
        assert!(runner_alive(&jobs.0, "legacy", u32::MAX - 1, Some(1)));
        drop(legacy);
        wait_until_unlocked(&jobs.path("legacy", "run")?)?;
        assert!(!runner_alive(&jobs.0, "legacy", u32::MAX - 1, Some(1)));
        Ok(())
    }

    #[test]
    fn a_runner_finishing_after_its_job_failed_changes_nothing_and_holds_no_seat() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let elsewhere = tempfile::tempdir()?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        dead_pid_job(&jobs, "late1")?;
        let mut job = jobs.read("late1")?;
        jobs.refresh(&mut job)?;
        assert_eq!(job.status, Status::Failed);
        assert_eq!(registry::seated_elsewhere(elsewhere.path(), "codex"), 0);
        let before = fs::read(jobs.path("late1", "json")?)?;
        // The runner was in fact alive and now reports a result.
        jobs.finish("late1", Ok(json!({"text": "garbage"})))?;
        jobs.finish("late1", Err(&anyhow::anyhow!("boom")))?;
        assert_eq!(fs::read(jobs.path("late1", "json")?)?, before);
        assert!(!jobs.path("late1", "md")?.exists());
        // Notes the runner still writes (session, changes) keep it failed and unseated.
        jobs.record_session("late1", "sess")?;
        jobs.record_call("late1", None, Some("a.txt".into()), None, None)?;
        let job = jobs.read("late1")?;
        assert_eq!(job.status, Status::Failed);
        assert!(job.result.is_none());
        assert_eq!(registry::seated_elsewhere(elsewhere.path(), "codex"), 0);
        Ok(())
    }

    #[test]
    fn a_reported_session_is_saved_while_the_call_is_still_running() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let config = Config::default();
        jobs.save(&Job::running(
            "abcde".into(),
            "codex",
            &config,
            "fixture",
            process::id(),
        ))?;
        let mut run = crate::adapter::SessionRun {
            save_to: Some((Jobs::new(&room), "abcde".into())),
            ..Default::default()
        };
        run.observe(
            &json!({"type":"thread.started","thread_id":""}),
            "thread_id",
        );
        assert_eq!(jobs.read("abcde")?.session, None);
        run.observe(
            &json!({"type":"thread.started","thread_id":"t-1"}),
            "thread_id",
        );
        let job = jobs.read("abcde")?;
        assert_eq!(job.status, Status::Running);
        assert_eq!(job.session.as_deref(), Some("t-1"));
        // Even when the call then times out, the job can be continued from that session.
        let timeout = anyhow::Error::from(crate::adapter::CallTimeout::Hard(
            std::time::Duration::from_secs(1),
        ));
        jobs.finish("abcde", Err(&timeout))?;
        let job = jobs.read("abcde")?;
        assert_eq!(job.status, Status::Timeout);
        assert_eq!(job.session.as_deref(), Some("t-1"));
        assert_eq!(
            jobs.session_job_with_costs("abcde", None, &[])?.session,
            "t-1"
        );
        Ok(())
    }

    #[test]
    fn scans_skip_corrupt_job_records_and_prefixes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let config = Config::default();
        let mut job = Job::running("abcde".into(), "codex", &config, "fixture", process::id());
        job.session = Some("session".into());
        jobs.save(&job)?;
        fs::write(jobs.path("abc", "json")?, "broken")?;
        fs::write(jobs.path("abcf", "json")?, "{garbage")?;
        assert_eq!(jobs.status(None)?["jobs"].as_array().unwrap().len(), 1);
        assert_eq!(statusline_jobs(room.path()).len(), 1);
        assert_eq!(
            jobs.latest_session("codex", None, config.account_dir("codex").as_deref(), &[])?
                .unwrap()
                .1,
            "session"
        );
        assert_eq!(
            jobs.session_job_with_costs("abc", None, &[])?.session,
            "session"
        );
        assert!(jobs.session_job_with_costs("abcf", None, &[]).is_err());
        Ok(())
    }

    #[test]
    #[cfg_attr(
        not(unix),
        ignore = "the execute bit and a \" (deleted)\" executable are Unix ideas"
    )]
    fn resolves_replaced_executable_or_searches_path() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let replacement = dir.path().join("installed-roomia");
        let deleted = dir.path().join("installed-roomia (deleted)");
        let fallback_dir = dir.path().join("bin");
        fs::create_dir(&fallback_dir)?;
        let fallback = fallback_dir.join("roomia");
        fs::write(&fallback, "")?;
        let path = Some(fallback_dir.into_os_string());
        assert_eq!(runner_path(Some(&deleted), path.clone()), None);
        roomia_platform::fs::set_mode(&fallback, 0o700)?;
        assert_eq!(
            runner_path(Some(&deleted), path.clone()),
            Some(fallback.clone())
        );
        assert_eq!(runner_path(None, path.clone()), Some(fallback));
        fs::write(&replacement, "")?;
        roomia_platform::fs::set_mode(&replacement, 0o700)?;
        assert_eq!(runner_path(Some(&deleted), path), Some(replacement));
        Ok(())
    }

    #[test]
    fn reserves_short_ids_and_resolves_only_unique_prefixes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let jobs = Jobs::at(dir.path().into());
        fs::write(jobs.path("00000", "json")?, "")?;
        let (id, _log) = jobs.reserve_id(0)?;
        assert_eq!(id, "00001");
        let (id, _log) = jobs.reserve_id(0)?;
        assert_eq!(id, "00002");

        let save = |id: &str| {
            jobs.save(&Job::running(
                id.into(),
                "codex",
                &Config::default(),
                "fixture",
                process::id(),
            ))
        };
        save("j7f3k")?;
        assert_eq!(jobs.resolve("j7f")?, "j7f3k");
        save("j7f4k")?;
        assert!(
            jobs.resolve("j7f")
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        assert_eq!(jobs.resolve("j7f3k")?, "j7f3k");
        assert!(jobs.resolve("missing").is_err());
        assert!(jobs.resolve("../job").is_err());
        Ok(())
    }

    #[test]
    fn counts_events_and_limits_extracted_text_by_characters() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("job.log");
        fs::write(
            &path,
            format!(
                "{}\n{}\n{}\n{}\n{}\n{}\nplain stderr\n",
                json!({"type":"assistant","message":{"content":[{"type":"text","text":"Claude"},{"type":"tool_use","id":"tool payload"}]}}),
                json!({"type":"result","result":"Claude result"}),
                json!({"conversation_id":"agy-id","response":"Agy"}),
                json!({"type":"text","part":{"text":"OpenCode"}}),
                json!({"type":"item.completed","item":{"type":"agent_message","text":"Codex"}}),
                json!({"type":"item.completed","item":{"type":"command_execution","aggregated_output":"command payload"}}),
            ),
        )?;
        let view = progress(&path, None, DEFAULT_PROGRESS_CHARS)?;
        assert_eq!(
            view,
            json!({"text":"Claude result\nAgy\nOpenCode\nCodex","events":6,"text_events":5})
        );
        assert_eq!(progress_tail(&path, u64::MAX).as_deref(), Some("Codex"));
        assert_eq!(progress_tail(&path, 0), None);
        let large = format!("discarded{}", "é".repeat(399));
        let mut log = OpenOptions::new().append(true).open(&path)?;
        writeln!(
            log,
            "{}",
            json!({"type":"text","part":{"text":format!("{large}✓")}})
        )?;
        let view = progress(&path, None, DEFAULT_PROGRESS_CHARS)?;
        assert_eq!(view["text"], format!("{}✓", "é".repeat(399)));
        assert_eq!(progress(&path, None, 2)?["text"], "é✓");
        assert_eq!(progress(&path, None, 0)?["text"], "");
        assert_eq!(view["events"], 7);
        let event = json!({"type":"text","part":{"text":format!("heading\n  {large}✓  \n \t")}});
        let entry = format!("{event}\n");
        log.write_all(entry.as_bytes())?;
        let bytes = entry.len() as u64;
        assert_eq!(
            progress_tail(&path, bytes),
            Some(format!("discarded{}", "é".repeat(191)))
        );
        assert_eq!(progress_tail(&path, bytes - 1), None);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn poll_replies_are_per_job_and_change_with_new_output() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let jobs = Jobs::at(dir.path().into());
        let mut job = Job::running(
            "test1".into(),
            "codex",
            &Config::default(),
            "Task",
            process::id(),
        );
        job.started -= chrono::TimeDelta::minutes(4);
        jobs.save(&job)?;
        let mut polls = JobPolls::default();
        assert_eq!(
            jobs.poll_status(Some("test"), 5, &mut polls)?["progress"]["text"],
            ""
        );
        assert_eq!(
            jobs.poll_status(Some("test1"), 5, &mut polls)?["message"],
            "running 4m, no new output"
        );
        fs::write(
            jobs.path("test1", "log")?,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"First update"}}"#,
        )?;
        assert_eq!(
            jobs.poll_status(Some("test1"), 5, &mut polls)?["progress"]["text"],
            "pdate"
        );
        assert_eq!(
            jobs.poll_status(None, 5, &mut polls)?["jobs"][0],
            json!({"id": "test1", "chair": null, "label": "running",
                "status": "running", "message": "running 4m, no new output"})
        );
        assert_eq!(
            jobs.poll_status(Some("test1"), 6, &mut polls)?["progress"]["text"],
            "update"
        );
        job.status = Status::Timeout;
        jobs.save(&job)?;
        assert_eq!(
            jobs.poll_status(Some("test1"), 6, &mut polls)?["status"],
            "timeout"
        );
        Ok(())
    }

    /// A job in `status` whose last review ended with `action`, run by `pid`.
    fn decided(
        jobs: &Jobs,
        id: &str,
        action: ReviewAction,
        status: Status,
        pid: u32,
    ) -> Result<()> {
        let mut job = Job::running(id.into(), "codex", &Config::default(), "", pid);
        job.status = status;
        job.reviews.push(ReviewRequest {
            base: "base".into(),
            commit: "commit".into(),
            requested: Utc::now() - chrono::TimeDelta::minutes(1),
            receipt: None,
            verdict: Some(review_verdict(action, "tighten it")?),
            dropped: None,
            followup: Default::default(),
        });
        jobs.save(&job)
    }

    #[test]
    fn only_the_recorded_process_carries_out_a_review_decision() -> Result<()> {
        use ReviewAction::{Approved, SentBack};

        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir(&jobs.0)?;
        let own = process::id();
        let merge = Some(ReviewWork::Merge);
        let revision = || Some(ReviewWork::Revision("tighten it".into()));
        for (id, action, status, pid, expected) in [
            ("a1", Approved, Status::Merging, own, merge),
            ("a2", Approved, Status::Merging, u32::MAX, None),
            ("a3", Approved, Status::Done, own, None),
            ("s1", SentBack, Status::Running, own, revision()),
            ("s2", SentBack, Status::Queued, own, revision()),
            ("s3", SentBack, Status::Running, u32::MAX, None),
        ] {
            decided(&jobs, id, action, status, pid)?;
            assert_eq!(jobs.review_work(id)?, expected, "{id}");
        }
        Ok(())
    }

    #[test]
    fn a_revision_whose_process_died_is_blocked_for_a_retry() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir(&jobs.0)?;
        for (id, status) in [("seated", Status::Running), ("waiting", Status::Queued)] {
            decided(&jobs, id, ReviewAction::SentBack, status, u32::MAX)?;
            let mut job = jobs.read(id)?;
            jobs.refresh(&mut job)?;
            let blocked = jobs.read(id)?;
            assert_eq!(blocked.status, Status::Blocked, "{id}");
            assert_eq!(blocked.error.as_deref(), Some(REVISION_INTERRUPTED_ERROR));
            assert!(blocked.finished.is_some());
        }
        Ok(())
    }

    #[test]
    fn a_send_back_that_gets_no_chair_returns_to_review() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir(&jobs.0)?;
        decided(
            &jobs,
            "late",
            ReviewAction::SentBack,
            Status::Queued,
            process::id(),
        )?;
        let mut job = jobs.read("late")?;
        let requested = job.reviews[0].requested;
        job.started = Utc::now() - chrono::TimeDelta::hours(1);
        jobs.save(&job)?;
        jobs.reopen_review("late", &anyhow::anyhow!("no chair"))?;
        let late = jobs.read("late")?;
        // The hour it waited for a chair is not runtime (#349).
        assert_eq!(late.finished, Some(late.started));
        assert_eq!(late.status, Status::Review);
        assert_eq!(late.phase(), Some(REVIEW_PHASE));
        assert!(late.reviews[0].verdict.is_none());
        assert!(late.reviews[0].requested > requested);
        assert!(late.warnings[0].contains("no chair"));

        // One cancelled in the queue stays cancelled.
        decided(
            &jobs,
            "gone",
            ReviewAction::SentBack,
            Status::Failed,
            process::id(),
        )?;
        jobs.reopen_review("gone", &anyhow::anyhow!("cancelled"))?;
        assert_eq!(jobs.read("gone")?.status, Status::Failed);
        Ok(())
    }

    #[test]
    fn a_finished_revision_leaves_the_next_decision_alone() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir(&jobs.0)?;
        // Approved again, by another process, before the revision's process ended.
        decided(
            &jobs,
            "quick",
            ReviewAction::Approved,
            Status::Merging,
            u32::MAX,
        )?;
        jobs.finish_run("quick", Ok(json!({"text": "done"})), true)?;
        assert_eq!(jobs.read("quick")?.status, Status::Merging);
        Ok(())
    }

    #[test]
    fn a_merge_whose_process_died_is_blocked_and_a_later_recovery_still_lands_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir(&jobs.0)?;
        let config = Config::default();
        let now = Utc::now();

        let mut live = Job::running("live1".into(), "claude", &config, "task", process::id());
        live.status = Status::Merging;
        live.merge_started = Some(now);
        jobs.save(&live)?;

        let mut dead = Job::running("dead1".into(), "claude", &config, "task", u32::MAX);
        dead.status = Status::Merging;
        dead.background = Some(true);
        dead.started = now - chrono::TimeDelta::minutes(5);
        dead.merge_started = Some(now - chrono::TimeDelta::minutes(2));
        jobs.save(&dead)?;

        let summaries = statusline_jobs(temp.path());
        let status = |id: &str| {
            summaries
                .iter()
                .find(|job| job.id == id)
                .map(|job| job.status)
        };
        assert_eq!(status("live1"), Some(Status::Merging));
        assert_eq!(status("dead1"), Some(Status::Blocked));

        jobs.reconcile()?;
        assert_eq!(jobs.read("live1")?.status, Status::Merging);
        let blocked = jobs.read("dead1")?;
        assert_eq!(blocked.status, Status::Blocked);
        assert_eq!(blocked.error.as_deref(), Some(MERGE_INTERRUPTED_ERROR));
        assert!(blocked.finished.is_some());
        assert!(blocked.merge_started.is_none());
        // Time in the merge queue is not runtime.
        assert!(blocked.started >= now - chrono::TimeDelta::minutes(3));

        // Another queue process recovers the dead entry and lands it.
        jobs.record_merge("dead1", json!({"state": "accepted", "recovered": true}))?;
        let landed = jobs.read("dead1")?;
        assert_eq!(landed.status, Status::Done);
        assert_eq!(landed.error, None);
        assert!(landed.merge_landed());

        // A recovered outcome does not reopen a job blocked for another reason.
        let mut other = Job::running("other1".into(), "claude", &config, "task", u32::MAX);
        other.status = Status::Blocked;
        other.error = Some("merge blocked".into());
        other.finished = Some(now);
        jobs.save(&other)?;
        jobs.record_merge("other1", json!({"state": "accepted", "recovered": true}))?;
        assert_eq!(jobs.read("other1")?.status, Status::Blocked);
        Ok(())
    }

    #[test]
    fn a_result_unseen_for_two_days_stays_unread_and_is_labelled_old() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let config = Config::default();
        let now = Utc::now();
        let finished = |id: &str, ago: chrono::TimeDelta| {
            let mut job = Job::running(id.into(), "claude", &config, "task", u32::MAX);
            job.status = Status::Done;
            job.background = Some(true);
            job.started = now - ago - chrono::TimeDelta::minutes(1);
            job.finished = Some(now - ago);
            job
        };
        let old = finished("old01", chrono::TimeDelta::days(2));
        let fresh = finished("new01", chrono::TimeDelta::hours(1));
        assert!(old.unread_at(now));
        assert!(fresh.unread_at(now));
        let mut seen = finished("seen1", chrono::TimeDelta::days(2));
        seen.seen_at = Some(now);
        assert!(!seen.unread_at(now));

        let summaries = [&old, &fresh]
            .into_iter()
            .map(|job| -> Result<JobSummary> {
                Ok(serde_json::from_value(serde_json::to_value(job)?)?)
            })
            .collect::<Result<Vec<_>>>()?;
        assert!(summaries.iter().all(JobSummary::unread_finish));
        let line = owed_line(&summaries, now).context("missing owed line")?;
        assert!(line.starts_with("2 unread (old01,new01)"), "{line}");

        let records = [old.clone(), fresh.clone()];
        let unread = Jobs::unread_jobs(&records, now);
        assert_eq!(unread.len(), 2);

        fs::create_dir_all(&jobs.0)?;
        jobs.save(&old)?;
        jobs.save(&fresh)?;
        let views = crate::view::unread_jobs(
            &room,
            &crate::view::Options {
                now,
                mode: crate::view::Mode::ReadOnly,
                progress_bytes: 0,
            },
        )?;
        let entries: Vec<_> = views
            .iter()
            .map(|view| (view.id.as_str(), crate::view::json::unread_entry(view, now)))
            .collect();
        assert_eq!(entries.len(), 2);
        for (id, entry) in entries {
            match id {
                "old01" => assert_eq!(entry["old"], true),
                _ => assert!(entry.get("old").is_none(), "{entry}"),
            }
        }
        Ok(())
    }

    #[test]
    fn a_landed_merge_follows_merge_state_landed() {
        let mut job = Job::running("merge1".into(), "claude", &Config::default(), "", u32::MAX);
        for state in [
            MergeState::Accepted,
            MergeState::AcceptedUnverified,
            MergeState::Conflict,
            MergeState::TestsFailed,
            MergeState::Parked,
            MergeState::Cancelled,
            MergeState::NotImplemented,
            MergeState::Blocked,
        ] {
            job.merge = Some(json!({"state": state.as_str(), "from": "a", "to": "b"}));
            assert_eq!(job.merge_landed(), state.landed(), "{}", state.as_str());
        }
        job.merge = None;
        assert!(!job.merge_landed());
    }

    // C13: jobs stopped at a limit.

    fn sample_stop(at: DateTime<Utc>) -> Stop {
        Stop {
            kind: StopKind::CapGuard,
            account: "claude3".into(),
            limit: "claude3 5h window cap (budgets.toml)".into(),
            reading: "claude3 is rising about 9.3 points a minute and would cross its cap \
                      before the next reading"
                .into(),
            at,
            before_or_after: BeforeOrAfter::After,
            kept_deliverables: None,
        }
    }

    fn sample_work(project: &Path, id: &str, files: usize) -> SavedWork {
        SavedWork {
            branch: Some(format!("roomia/job/{id}")),
            commit: Some(format!("a1b2c3d{}", "0".repeat(33))),
            base: format!("522fac7{}", "0".repeat(33)),
            patch: Some(project.join(format!(".roomia/saved/{id}.patch"))),
            worktree: PathBuf::from(format!("/var/roomia/worktrees/{id}")),
            files: (1..=files).map(|n| format!("src/f{n}.rs")).collect(),
            diff_stat: "+214 -38".into(),
            last_progress: Some("wiring the parser into view.rs".into()),
            tokens: 6_900_000,
            seconds: 900.0,
            depth: 1,
            ..SavedWork::default()
        }
    }

    #[test]
    fn stopped_message_has_facts_only() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = roomia_platform::fs::canonicalize(temp.path())?;
        let room = Room::init(&project)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let at = DateTime::parse_from_rfc3339("2026-12-09T13:19:00Z")?.with_timezone(&Utc);
        let mut job = Job::running("660de".into(), "claude3", &Config::default(), "T51", 1);
        job.background = Some(true);
        job.stop = Some(sample_stop(at));
        job.work = Some(sample_work(&project, "660de", 6));
        job.status = Status::StoppedAtLimit;
        job.finished = Some(at);
        job.error = Some("claude3 is rising".into());

        let message = stopped_message(&job).context("message")?;
        let local = at.with_timezone(&Local).format("%Y-%m-%d %H:%M");
        assert_eq!(
            message,
            format!(
                "Job 660de (claude3, T51) was stopped at a limit.\n\
                 Limit: claude3 5h window cap (budgets.toml) on claude3. Reading: \"claude3 is \
                 rising about 9.3 points a minute and would cross its cap before the next \
                 reading\". Stopped {local}.\n\
                 Work saved: branch roomia/job/660de at a1b2c3d (base 522fac7); patch \
                 .roomia/saved/660de.patch; worktree /var/roomia/worktrees/660de.\n\
                 Changed: 6 files, +214 -38. Build: unknown. Not committed: none.\n\
                 Last progress: \"wiring the parser into view.rs\". Used 6.9M tokens in 15 min.\n\
                 What should happen to the rest of this task? You decide within the limits \
                 already configured."
            )
        );
        // Facts only: no other agent, no advice.
        let lower = message.to_lowercase();
        for word in [
            "recommend",
            "try",
            "should use",
            "codex",
            "gemini",
            "devin",
            "opencode",
            "owner",
        ] {
            assert!(!lower.contains(word), "{word}: {message}");
        }

        // The record keeps its names on disk, and the event carries the short line and the ask.
        jobs.save(&job)?;
        let saved: Value = serde_json::from_slice(&fs::read(jobs.path("660de", "json")?)?)?;
        assert_eq!(saved["status"], "stopped_at_limit");
        assert_eq!(saved["stop"]["kind"], "cap_guard");
        assert_eq!(saved["stop"]["before_or_after"], "after");
        assert_eq!(saved["work"]["build"], "unknown");
        let event = job.event().context("event")?;
        assert_eq!(event.kind, events::Kind::StoppedAtLimit);
        assert_eq!(
            event.line,
            "660de: stopped at limit (saved: roomia/job/660de)"
        );
        assert_eq!(event.text.as_deref(), Some(message.as_str()));
        assert_eq!(Status::StoppedAtLimit.label(None), "stopped at limit");
        assert_eq!(
            Status::StoppedAtLimit.label(Some(3)),
            "chair 3 (stopped at limit)"
        );

        // Stopped before the limit, nothing to save.
        job.stop.as_mut().unwrap().before_or_after = BeforeOrAfter::Before;
        job.work = Some(SavedWork {
            files: Vec::new(),
            diff_stat: "+0 -0".into(),
            branch: None,
            commit: None,
            patch: None,
            ..sample_work(&project, "660de", 0)
        });
        let message = stopped_message(&job).context("message")?;
        assert!(message.starts_with("Job 660de (claude3, T51) stopped before a limit."));
        assert!(
            message.contains("Work saved: nothing to commit; worktree"),
            "{message}"
        );
        assert!(message.contains("Changed: 0 files, +0 -0."), "{message}");
        assert_eq!(
            job.event().context("event")?.line,
            "660de: stopped at limit (nothing saved)"
        );
        Ok(())
    }

    #[test]
    fn chain_depth_recorded() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = roomia_platform::fs::canonicalize(temp.path())?;
        let room = Room::init(&project)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let at = Utc::now();
        for id in ["a1", "b2", "c3"] {
            let job = Job::running(id.into(), "codex", &Config::default(), "task", 1);
            jobs.save(&job)?;
        }
        jobs.record_stop("a1", sample_stop(at), Some(sample_work(&project, "a1", 2)))?;
        assert!(jobs.stopped_at_limit("a1"));
        assert!(!jobs.stopped_at_limit("b2"));
        assert_eq!(jobs.read("a1")?.work.unwrap().depth, 1);
        // `continue` alone: the clean checkout is said out loud.
        assert_eq!(
            jobs.unused_saved_work("a1").as_deref(),
            Some(
                "Your checkout starts from a clean checkout; job a1 has saved work on \
                 roomia/job/a1."
            )
        );
        assert_eq!(jobs.unused_saved_work("b2"), None);

        let work = jobs.record_from_saved("b2", "a1")?;
        assert_eq!(work.files, ["src/f1.rs", "src/f2.rs"]);
        jobs.record_stop("b2", sample_stop(at), Some(sample_work(&project, "b2", 1)))?;
        jobs.record_from_saved("c3", "b2")?;
        jobs.record_stop("c3", sample_stop(at), Some(sample_work(&project, "c3", 1)))?;

        let c3 = jobs.read("c3")?;
        assert_eq!(c3.from_saved.as_deref(), Some("b2"));
        assert_eq!(c3.chain, ["a1", "b2"]);
        let work = c3.work.as_ref().unwrap();
        assert_eq!(
            (work.chain.as_slice(), work.depth),
            (&["a1".to_owned(), "b2".to_owned()][..], 3)
        );
        let message = stopped_message(&c3).unwrap();
        assert!(
            message.contains("in 15 min.\nThis is step 3 of chain a1 > b2 > c3.\nWhat should"),
            "{message}"
        );
        let mut view = json!({});
        add_stop_facts(&mut view, &c3);
        assert_eq!(view["depth"], 3);
        assert_eq!(view["chain"], json!(["a1", "b2"]));
        assert_eq!(view["message"], message.as_str());
        Ok(())
    }

    #[test]
    fn from_saved_without_work_refuses() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = roomia_platform::fs::canonicalize(temp.path())?;
        let room = Room::init(&project)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let refused = |selector: &str| {
            jobs.saved_start(&room, selector)
                .err()
                .map(|error| format!("{error:#}"))
                .unwrap_or_default()
        };
        assert!(refused("nosuch").contains("job nosuch has no saved work"));
        let job = Job::running("plain".into(), "codex", &Config::default(), "task", 1);
        jobs.save(&job)?;
        assert!(refused("plain").contains("job plain has no saved work"));
        assert!(jobs.record_from_saved("plain", "plain").is_err());
        // A record that names a branch Git does not have is refused too.
        jobs.record_stop(
            "plain",
            sample_stop(Utc::now()),
            Some(sample_work(&project, "plain", 1)),
        )?;
        assert!(refused("plain").contains("job plain has no saved work"));
        Ok(())
    }

    /// The leader's own account hit the cap: the stop is still saved and recorded, and the ask
    /// waits unread in the event log for the next leader session; nothing marks it seen.
    #[test]
    fn leader_account_stop_still_saved() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = roomia_platform::fs::canonicalize(temp.path())?;
        let room = Room::init(&project)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let mut job = Job::running("lead1".into(), "claude", &Config::default(), "task", 1);
        job.background = Some(true);
        jobs.save(&job)?;
        jobs.record_workspace_warning("lead1", Some("Job worktree retained at /x\nsteps".into()))?;
        jobs.record_stop(
            "lead1",
            sample_stop(Utc::now()),
            Some(sample_work(&project, "lead1", 2)),
        )?;
        let cap = crate::share_watch::ShareReached(
            "claude crossed its cap during the job: 5h".into(),
            false,
        )
        .into();
        jobs.finish("lead1", Err(&cap))?;

        let job = jobs.read("lead1")?;
        assert_eq!(job.status, Status::StoppedAtLimit);
        assert!(!job.limit_hit && job.partial_work);
        assert_eq!(job.workspace_warning, None);
        assert!(job.unread_at(Utc::now()));
        let inbox = jobs.inbox(true)?;
        let text = serde_json::to_string(&inbox.unread)?;
        assert!(text.contains("\"kind\":\"stopped_at_limit\""), "{text}");
        assert!(
            text.contains("lead1: stopped at limit (saved: roomia/job/lead1)"),
            "{text}"
        );
        assert!(
            text.contains("What should happen to the rest of this task?"),
            "{text}"
        );
        // Reading the inbox does not deliver it; only a written reply moves the cursor.
        assert_eq!(events::cursor(room.path()), 0);
        assert!(jobs.read("lead1")?.seen_at.is_none());
        // The result the leader reads is the ask.
        let error = jobs.result("lead1").unwrap_err().to_string();
        assert!(
            error.starts_with("Job lead1 (claude, task) was stopped at a limit."),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn nested_agy_result_is_visible_in_progress() {
        let event = progress_event(
            br#"{"event":"result","result":{"conversation_id":"id","response":"reply"}}"#,
        )
        .unwrap();
        assert_eq!(progress_text(&event).1.collect::<Vec<_>>(), ["reply"]);
    }

    #[test]
    fn copilot_exhaustion_preserves_work_but_a_room_cap_is_not_a_provider_stop() {
        let error = anyhow::Error::new(crate::adapters::copilot::QuotaRefused("credits".into()))
            .context("checkout");
        assert!(Stop::from_error(&error, "copilot", false).is_none());
        let stop = Stop::from_error(&error, "copilot", true).unwrap();
        assert_eq!(stop.kind, StopKind::ProviderWindow);
        assert!(stop.reading.contains("credits"));
        let room = anyhow::Error::new(crate::quota::LimitReached("room cap".into()));
        assert!(Stop::from_error(&room, "copilot", true).is_none());
    }

    #[test]
    fn share_reached_without_a_stop_record_stays_limit_hit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        seated(&jobs, "early", 1)?;
        let cap = crate::share_watch::ShareReached("cap".into(), true).into();
        jobs.finish("early", Err(&cap))?;
        let job = jobs.read("early")?;
        assert_eq!(job.status, Status::LimitHit);
        assert!(job.stop.is_none() && job.limit_hit);
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn fence_cost(job: &str, tokens: u64) -> crate::room::CostEntry {
        crate::room::CostEntry {
            role: None,
            time: Utc::now(),
            agent: "codex".into(),
            account: None,
            model: None,
            effort: None,
            note: None,
            input_tokens: tokens,
            cached_tokens: tokens / 2,
            output_tokens: tokens / 10,
            seconds: 1.5,
            session: format!("session-{job}"),
            job: Some(job.into()),
            metrics: Default::default(),
            session_totals: None,
        }
    }

    /// A room at `path`, enrolled so its jobs handles fence by UUID as well as by directory.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn enrolled_room(path: &Path) -> Result<(Room, crate::room::RoomId)> {
        fs::create_dir(path)?;
        Room::init(path)?.enroll()?;
        fs::create_dir_all(path.join("jobs"))?;
        let room = Room::open(path)?;
        let id = room.id()?.context("room was not enrolled")?;
        Ok((room, id))
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_runner_holding_the_old_path_cannot_write_into_a_room_that_reuses_it() -> Result<()> {
        use crate::room::RoomMoved;

        let temp = tempfile::tempdir()?;
        let _state = crate::state::test_state::StateHome::set(temp.path().join("state"));
        let old = temp.path().join("old");
        let moved = temp.path().join("moved");
        let (runner_room, first) = enrolled_room(&old)?;
        let runner = Jobs::new(&runner_room);
        let mut job = Job::running("race1".into(), "codex", &Config::default(), "t", u32::MAX);
        job.chair = Some(1);
        runner.save(&job)?;
        runner_room.log_cost(fence_cost("race1", 100))?;

        // The race in a fixed order: the runner holds the jobs lock, the room moves away, a new
        // room with its own UUID takes the old path, and only then does the runner write.
        let held = runner.lock()?;
        fs::rename(&old, &moved)?;
        fs::create_dir(&old)?;
        for (name, text) in [
            ("sessions.json", "{}\n"),
            ("minutes.md", ""),
            ("costs.log", ""),
            (
                crate::room_identity::MARKER,
                "1 123e4567-e89b-42d3-a456-426614174000\n",
            ),
        ] {
            fs::write(old.join(name), text)?;
        }
        job.phase = Some("late write".into());
        let error = runner.save(&job).unwrap_err();
        assert!(error.is::<RoomMoved>(), "{error:#}");
        drop(held);
        let Err(error) = runner.lock() else {
            bail!("the runner locked the jobs of a room that reuses its old path");
        };
        assert!(error.is::<RoomMoved>(), "{error:#}");
        let error = runner_room.log_cost(fence_cost("race1", 7)).unwrap_err();
        assert!(error.is::<RoomMoved>(), "{error:#}");
        let error = runner_room.append_minutes("runner", "late").unwrap_err();
        assert!(error.is::<RoomMoved>(), "{error:#}");

        // Event appends and vault writes are refused the same way.
        let event = |key: &str| -> Result<crate::events::Event> {
            Ok(serde_json::from_value(serde_json::json!({
                "at": Utc::now(),
                "kind": "finished",
                "key": key,
                "line": "late",
            }))?)
        };
        let error =
            crate::events::append_fenced(&old, &runner.1, [event("job:race1")?]).unwrap_err();
        assert!(error.is::<RoomMoved>(), "{error:#}");
        let vault = Vault::at(&old, &old).fenced(runner.1.clone());
        let error = vault.audit_before_job("race1").unwrap_err();
        assert!(error.is::<RoomMoved>(), "{error:#}");
        assert!(!old.join("events.jsonl").exists());

        // Nothing reached the room that reused the path.
        assert!(!old.join("jobs").exists());
        assert_eq!(fs::read_to_string(old.join("costs.log"))?, "");
        assert_eq!(fs::read_to_string(old.join("minutes.md"))?, "");

        // The moved room keeps the record, and a handle opened there writes normally.
        let room = Room::open(&moved)?;
        assert_eq!(room.id()?, Some(first));
        let jobs = Jobs::new(&room);
        let kept = jobs.read("race1")?;
        assert_eq!((kept.chair, kept.phase), (Some(1), None));
        assert_eq!(room.cost_history()?.len(), 1);

        // Same directory, another UUID (a directory whose inode was reused): refused as well.
        let marker = moved.join(crate::room_identity::MARKER);
        let saved = fs::read(&marker)?;
        fs::write(&marker, "1 123e4567-e89b-42d3-a456-426614174000\n")?;
        let Err(error) = jobs.lock() else {
            bail!("a room with another UUID at the same directory was locked");
        };
        assert!(error.is::<RoomMoved>(), "{error:#}");
        fs::write(&marker, saved)?;
        jobs.save(&job)?;
        assert_eq!(jobs.read("race1")?.phase.as_deref(), Some("late write"));
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn cancel_and_retry_keep_working_after_the_room_moves() -> Result<()> {
        use crate::room::RoomMoved;

        let temp = tempfile::tempdir()?;
        let _state = crate::state::test_state::StateHome::set(temp.path().join("state"));
        let old = temp.path().join("old");
        let moved = temp.path().join("moved");
        let (before_room, _) = enrolled_room(&old)?;
        let before = Jobs::new(&before_room);
        let mut queued = Job::running("canc2".into(), "codex", &Config::default(), "t", u32::MAX);
        queued.status = Status::Queued;
        queued.background = Some(true);
        before.save(&queued)?;
        // The runner's lock belongs to its open file description, so it moves with the room.
        let runner = fs::File::create(before.0.join("canc2.run"))?;
        runner.lock_file()?;
        let mut failed = Job::running("retr1".into(), "codex", &Config::default(), "t", u32::MAX);
        failed.status = Status::Failed;
        failed.finished = Some(Utc::now());
        failed.error = Some("timed out after 600 s".into());
        failed.session = Some("session-retr1".into());
        before.save(&failed)?;

        fs::rename(&old, &moved)?;
        let room = Room::open(&moved)?;
        let jobs = Jobs::new(&room);
        jobs.cancel_for("canc2", true)?;
        let cancelled = jobs.read("canc2")?;
        assert_eq!(cancelled.status, Status::Failed);
        assert_eq!(cancelled.error.as_deref(), Some(CANCELLED_ERROR));
        let (id, brief) = jobs.continuation("retr1")?;
        assert_eq!(id, "retr1");
        assert!(brief.contains("timed out after 600 s"), "{brief}");

        // The runner's handle from before the move neither finishes the job at the old path
        // nor recreates the old directory to write there.
        let error = before.finish("canc2", Ok(json!({}))).unwrap_err();
        assert!(error.is::<RoomMoved>(), "{error:#}");
        assert!(!old.exists());
        assert_eq!(jobs.read("canc2")?.error.as_deref(), Some(CANCELLED_ERROR));
        drop(runner);
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn chair_and_cost_totals_are_the_same_before_and_after_a_move() -> Result<()> {
        type Totals = (Vec<(String, Option<usize>, Status)>, usize, u64, u64, u64);
        fn totals(room: &Room) -> Result<Totals> {
            let mut chairs: Vec<_> = Jobs::new(room)
                .records()?
                .into_iter()
                .map(|job| (job.id, job.chair, job.status))
                .collect();
            chairs.sort_by(|a, b| a.0.cmp(&b.0));
            let costs = room.cost_history()?;
            Ok((
                chairs,
                costs.len(),
                costs.iter().map(|entry| entry.input_tokens).sum(),
                costs.iter().map(|entry| entry.cached_tokens).sum(),
                costs.iter().map(|entry| entry.output_tokens).sum(),
            ))
        }

        let temp = tempfile::tempdir()?;
        let _state = crate::state::test_state::StateHome::set(temp.path().join("state"));
        let old = temp.path().join("old");
        let moved = temp.path().join("moved");
        let (room, _) = enrolled_room(&old)?;
        let jobs = Jobs::new(&room);
        for (index, id) in ["tot1a", "tot2b", "tot3c"].into_iter().enumerate() {
            let mut job = Job::running(id.into(), "codex", &Config::default(), "t", u32::MAX);
            job.status = Status::Done;
            job.chair = Some(index + 1);
            job.finished = Some(Utc::now());
            jobs.save(&job)?;
            room.log_cost(fence_cost(id, 1_000 * (index as u64 + 1)))?;
        }
        let before = totals(&room)?;
        assert_eq!(before.1, 3);

        fs::rename(&old, &moved)?;
        let after_room = Room::open(&moved)?;
        assert_eq!(totals(&after_room)?, before);
        // A late cost from the handle opened before the move is refused, not split off.
        assert!(room.log_cost(fence_cost("tot3c", 5)).is_err());
        assert_eq!(totals(&after_room)?, before);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn job_logs_and_provider_output_are_private_even_with_zero_umask() -> Result<()> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let _umask = test_umask_zero();
        let temp = tempfile::tempdir()?;
        let _state = crate::state::test_state::StateHome::set(temp.path().join("state"));
        let room = Room::init(temp.path().join("room"))?;
        let jobs = Jobs::new(&room);
        assert!(!room.path().join("jobs").exists());

        // Production sync path: creates `jobs/`, `<id>.log`, `<id>.json`, `<id>.md`, and writes
        // raw provider stdout and stderr through `adapter::spawn` -> `jobs::output`.
        let id = jobs.run_sync(
            "codex",
            &Config::default(),
            "privacy check",
            |id| {
                let mut cmd = Command::new("/bin/sh");
                cmd.args([
                    "-c",
                    "printf 'provider stdout\\n'; printf 'provider stderr\\n' >&2",
                ]);
                let output = crate::adapter::spawn(cmd, Duration::from_secs(5), |_| Ok(()))?;
                assert!(output.status.success());
                Ok(id.to_owned())
            },
            |_| json!({"text": "provider reply", "agent": "codex"}),
        )?;

        assert_eq!(
            fs::metadata(room.path().join("jobs"))?.mode() & 0o777,
            0o700
        );
        let log_path = jobs.path(&id, "log")?;
        assert_eq!(fs::metadata(&log_path)?.mode() & 0o777, 0o600);
        let log_text = fs::read_to_string(&log_path)?;
        assert!(log_text.contains("provider stdout"), "{log_text}");
        assert!(log_text.contains("provider stderr"), "{log_text}");
        assert_eq!(fs::metadata(jobs.path(&id, "json")?)?.mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(jobs.path(&id, "md")?)?.mode() & 0o777, 0o600);

        // Unfenced path (`create_private_dir`) creates its folder with mode 0700 too.
        let unfenced_dir = temp.path().join("unfenced/jobs");
        let unfenced = Jobs::at(unfenced_dir.clone());
        drop(unfenced.lock()?);
        assert_eq!(fs::metadata(&unfenced_dir)?.mode() & 0o777, 0o700);

        // Existing 0644 job log is tightened to 0600 when opened for append via `Jobs::run`.
        let existing_id = "wide1";
        let existing_log = jobs.path(existing_id, "log")?;
        fs::write(&existing_log, "older output\n")?;
        fs::set_permissions(&existing_log, fs::Permissions::from_mode(0o644))?;
        assert_eq!(fs::metadata(&existing_log)?.mode() & 0o777, 0o644);
        let mut job = Job::running(
            existing_id.into(),
            "codex",
            &Config::default(),
            "append privacy check",
            process::id(),
        );
        job.chair = Some(1);
        job.plan = Some(json!({}));
        jobs.save(&job)?;

        jobs.run(existing_id, |_, _| {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "printf 'appended provider output\\n'"]);
            let output = crate::adapter::spawn(cmd, Duration::from_secs(5), |_| Ok(()))?;
            assert!(output.status.success());
            Ok(json!({"text": "done", "agent": "codex"}))
        })?;

        assert_eq!(fs::metadata(&existing_log)?.mode() & 0o777, 0o600);
        let appended = fs::read_to_string(&existing_log)?;
        assert!(appended.contains("older output\n"), "{appended}");
        assert!(
            appended.contains("appended provider output\n"),
            "{appended}"
        );
        assert_eq!(
            fs::metadata(jobs.path(existing_id, "run")?)?.mode() & 0o777,
            0o600
        );
        Ok(())
    }

    #[test]
    fn lend_chair_returns_the_chair_when_the_borrower_cannot_be_saved() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let _lock = jobs.lock()?;
        seated(&jobs, "holder", 2)?;
        // `save` rejects this id, so the lender is written but the borrower's write fails and
        // the chair has to go back to the lender.
        let mut borrower = Job::queued(
            "bad id".into(),
            "codex",
            &Config::default(),
            "",
            process::id(),
        );
        let error = jobs.lend_chair("holder", &mut borrower).unwrap_err();
        assert!(error.to_string().contains("invalid job id"), "{error:#}");
        assert!(borrower.chair.is_none());
        let lender = jobs.read("holder")?;
        assert_eq!(lender.chair, Some(2));
        assert_eq!(lender.status, Status::Running);
        Ok(())
    }

    /// A finished read-only job holding chair 1 and a session: the record a conversation opens
    /// on and its follow-up turns run against (#249).
    fn conversation_job(jobs: &Jobs, id: &str) -> Result<()> {
        let mut job = Job::running(id.into(), "claude", &Config::default(), "task", u32::MAX);
        job.status = Status::Done;
        job.chair = Some(1);
        job.session = Some("session-1".into());
        job.finished = Some(Utc::now());
        jobs.save(&job)
    }

    fn conversation_reply() -> Value {
        json!({"text": "next reply", "agent": "claude", "session_id": "session-1"})
    }

    #[test]
    fn a_conversation_opens_and_a_second_turn_keeps_the_chair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        conversation_job(&jobs, "cv0001")?;

        jobs.hold_conversation("cv0001", 3, ConversationOnLimit::Cancel)?;
        let job = jobs.read("cv0001")?;
        assert_eq!(
            job.conversation,
            Some(Conversation {
                round_trips: 1,
                limit: 3,
                on_limit: ConversationOnLimit::Cancel,
            })
        );
        assert!(job.holds_conversation_chair());
        assert!(job.occupies_chair());

        jobs.run_conversation_turn("cv0001", |_| Ok(conversation_reply()))?;
        let job = jobs.read("cv0001")?;
        assert_eq!(job.status, Status::Done);
        assert_eq!(job.chair, Some(1));
        assert!(job.holds_conversation_chair());
        assert_eq!(job.conversation.map(|c| c.round_trips), Some(2));
        assert!(job.seen_at.is_none());
        assert_eq!(
            fs::read_to_string(jobs.path("cv0001", "md")?)?,
            "next reply"
        );
        Ok(())
    }

    #[test]
    fn a_conversation_turn_refuses_a_job_without_one() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        conversation_job(&jobs, "cv0002")?;

        let error = jobs
            .run_conversation_turn("cv0002", |_| Ok(conversation_reply()))
            .unwrap_err();
        assert!(
            error.to_string().contains("holds no conversation"),
            "{error:#}"
        );
        assert_eq!(jobs.read("cv0002")?.status, Status::Done);
        Ok(())
    }

    #[test]
    fn a_conversation_turn_refuses_a_write_job() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        conversation_job(&jobs, "cv0003")?;
        // Declared writes make the record a write job, which cannot hold a conversation.
        let access = JobAccess::declare(
            room.workspace().as_path(),
            vec!["src/main.rs".into()],
            vec![],
            vec![],
        )?
        .unwrap();
        let mut job = jobs.read("cv0003")?;
        job.access = Some(access);
        job.conversation = Some(Conversation {
            round_trips: 1,
            limit: 3,
            on_limit: ConversationOnLimit::Cancel,
        });
        jobs.save(&job)?;

        // `hold_conversation` refuses the write job outright; a turn on a record that somehow
        // holds both is refused the same way.
        let held = jobs
            .hold_conversation("cv0003", 3, ConversationOnLimit::Cancel)
            .unwrap_err();
        assert!(held.to_string().contains("not a read-only job"), "{held:#}");
        let error = jobs
            .run_conversation_turn("cv0003", |_| Ok(conversation_reply()))
            .unwrap_err();
        assert!(
            error.to_string().contains("not a read-only job"),
            "{error:#}"
        );
        Ok(())
    }

    #[test]
    fn a_conversation_turn_refuses_at_the_limit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        conversation_job(&jobs, "cv0004")?;

        // With `ask` the limit refuses the turn until the approval raises it (#249).
        jobs.hold_conversation("cv0004", 1, ConversationOnLimit::Ask)?;
        let error = jobs
            .run_conversation_turn("cv0004", |_| Ok(conversation_reply()))
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("limit of 1 round trips"), "{message}");
        // The refused turn changed nothing: the conversation stays open at its limit.
        let job = jobs.read("cv0004")?;
        assert_eq!(job.status, Status::Done);
        assert_eq!(job.conversation.map(|c| c.round_trips), Some(1));
        assert!(job.holds_conversation_chair());
        Ok(())
    }

    #[test]
    fn a_turn_past_the_limit_with_cancel_ends_the_conversation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        conversation_job(&jobs, "cv0007")?;
        jobs.hold_conversation("cv0007", 1, ConversationOnLimit::Cancel)?;

        let error = jobs
            .run_conversation_turn("cv0007", |_| Ok(conversation_reply()))
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("limit of 1 round trips"), "{message}");
        assert!(message.contains("conversation is over"), "{message}");
        // The conversation ended and its chair is free; the finished job keeps its result.
        let job = jobs.read("cv0007")?;
        assert_eq!(job.status, Status::Done);
        assert!(job.conversation.is_none());
        assert!(!job.occupies_chair());
        assert_eq!(
            job.conversation_end.as_deref(),
            Some("1 of 1 round trips, ended: stopped at its limit")
        );
        Ok(())
    }

    #[test]
    fn dismissing_a_conversation_keeps_its_round_trips_for_the_vault_note() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        conversation_job(&jobs, "cv0005")?;
        jobs.hold_conversation("cv0005", 8, ConversationOnLimit::Cancel)?;
        jobs.dismiss("cv0005")?;
        let job = jobs.read("cv0005")?;
        assert!(job.conversation.is_none());
        assert_eq!(
            job.conversation_end.as_deref(),
            Some("1 of 8 round trips, ended: dismissed")
        );
        Ok(())
    }

    #[test]
    fn an_approved_limit_is_raised_once_by_the_original_amount() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        conversation_job(&jobs, "cv0006")?;
        jobs.hold_conversation("cv0006", 1, ConversationOnLimit::Ask)?;

        // The opening turn is round trip 1 of 1, so the next turn is held back until approved.
        let limited = jobs
            .conversation_limit_reached("cv0006")?
            .expect("at the limit");
        assert_eq!(limited.agent, "claude");
        assert_eq!(limited.conversation.limit, 1);
        jobs.run_conversation_turn("cv0006", |_| Ok(conversation_reply()))
            .expect_err("the turn is refused until the limit is raised");
        assert_eq!(jobs.raise_conversation_limit("cv0006", 1)?, 2);
        assert_eq!(jobs.read("cv0006")?.conversation.map(|c| c.limit), Some(2));

        // The raised limit lets one more turn run; the next one is at the limit again.
        assert!(jobs.conversation_limit_reached("cv0006")?.is_none());
        jobs.run_conversation_turn("cv0006", |_| Ok(conversation_reply()))?;
        let job = jobs.read("cv0006")?;
        assert_eq!(
            job.conversation,
            Some(Conversation {
                round_trips: 2,
                limit: 2,
                on_limit: ConversationOnLimit::Ask,
            })
        );
        assert!(jobs.conversation_limit_reached("cv0006")?.is_some());
        Ok(())
    }

    #[test]
    fn a_failed_conversation_turn_ends_the_conversation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        conversation_job(&jobs, "cv0005")?;
        jobs.hold_conversation("cv0005", 3, ConversationOnLimit::Cancel)?;

        let error = jobs
            .run_conversation_turn("cv0005", |_| anyhow::bail!("the agent errored"))
            .unwrap_err();
        assert!(error.to_string().contains("the agent errored"), "{error:#}");
        let job = jobs.read("cv0005")?;
        assert_eq!(job.status, Status::Failed);
        assert!(job.conversation.is_none());
        assert!(!job.holds_conversation_chair());
        Ok(())
    }

    fn review_room(
        temp: &tempfile::TempDir,
    ) -> Result<(Room, crate::state::test_state::StateHome)> {
        let dir = roomia_platform::fs::canonicalize(temp.path())?;
        let state = crate::state::test_state::StateHome::set(dir.join("state"));
        let project = dir.join("project");
        fs::create_dir(&project)?;
        let git = |args: &[&str]| -> Result<()> {
            let out = crate::test_git(&project)
                .args(["-c", "user.name=Test", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()?;
            ensure!(out.status.success(), "git {args:?} failed");
            Ok(())
        };
        fs::write(project.join(".gitignore"), ".roomia/\n")?;
        fs::write(project.join("seed.txt"), "seed\n")?;
        git(&["init", "--quiet", "--initial-branch=main"])?;
        git(&["add", "--all"])?;
        git(&["commit", "--quiet", "-m", "Start"])?;
        fs::create_dir_all(project.join(".roomia"))?;
        let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
        Ok((room, state))
    }

    fn pending_edit(room: &Room, id: &str, body: &str) -> Result<PendingMerge> {
        let worktree = crate::workspace::Worktree::create(room, id)?;
        fs::write(worktree.path.join("seed.txt"), body)?;
        let head = worktree.seal(id, &[])?;
        Ok(PendingMerge::new(worktree, head))
    }

    /// A junior job that declared `seed.txt`, changed by `setup`, in the merge queue with a
    /// checkout that wrote `files`.
    fn sealed_job(
        room: &Room,
        id: &str,
        files: &[&str],
        setup: fn(&mut Job),
    ) -> Result<PendingMerge> {
        let jobs = Jobs::new(room);
        seated(&jobs, id, 1)?;
        let mut job = jobs.read(id)?;
        job.role = Some("junior".into());
        job.access = Some(JobAccess {
            edit: vec!["seed.txt".into()],
            ..JobAccess::default()
        });
        setup(&mut job);
        jobs.save(&job)?;
        jobs.enter_merge(id)?;
        let worktree = crate::workspace::Worktree::create(room, id)?;
        for file in files {
            let path = worktree.path.join(file);
            fs::create_dir_all(path.parent().context("parent")?)?;
            fs::write(path, "changed\n")?;
        }
        let head = worktree.seal(id, &job.paths)?;
        Ok(PendingMerge::new(worktree, head))
    }

    /// Why the job waits for review, or `None` when it goes to the queue.
    fn waits(jobs: &Jobs, id: &str, pending: &PendingMerge) -> Result<Option<String>> {
        Ok(jobs
            .request_merge_review(id, pending, None)?
            .then(|| jobs.review_reason_of(id).unwrap_or_default()))
    }

    #[test]
    fn a_send_back_that_stops_leaves_the_reviewed_commit_for_from_saved() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let idle = crate::adapter::CallTimeout::Idle(Duration::from_secs(600));
        let timeout = anyhow::Error::new(idle);
        let failure = anyhow::anyhow!("the agent errored");
        // ID, how the revision ends: an error, or none for a cancel.
        for (id, error) in [
            ("sbtime", Some(&timeout)),
            ("sbfail", Some(&failure)),
            ("sbstop", None),
        ] {
            let pending = pending_edit(&room, id, id)?;
            let mut job = Job::running(id.into(), "codex", &Config::default(), "", process::id());
            job.reviews.push(ReviewRequest {
                base: pending.worktree.review_base().into(),
                commit: pending.head.clone(),
                requested: Utc::now(),
                receipt: None,
                verdict: Some(review_verdict(ReviewAction::SentBack, "tighten it")?),
                dropped: None,
                followup: Default::default(),
            });
            jobs.save(&job)?;
            // Still revising: nothing is saved yet.
            assert!(jobs.saved_start(&room, id).is_err(), "{id}");
            match error {
                Some(error) => jobs.finish_run(id, Err(error), true)?,
                None => {
                    job.status = Status::Failed;
                    job.error = Some(CANCELLED_ERROR.into());
                    jobs.save(&job)?;
                }
            }

            let start = jobs.saved_start(&room, id)?;
            assert_eq!(start.commit, pending.head, "{id}");
            assert_eq!(start.base, pending.worktree.review_base(), "{id}");
            let work = jobs.read(id)?.work.context("saved work")?;
            assert_eq!(work.files, ["seed.txt"], "{id}");
            let child =
                crate::workspace::Worktree::create_from(&room, &format!("{id}c"), Some(&start))?;
            assert_eq!(fs::read_to_string(child.path.join("seed.txt"))?, id);
        }
        Ok(())
    }

    fn senior(job: &mut Job) {
        job.role = Some("senior".into());
        job.expected_shell = vec!["cargo fmt*".into()];
    }

    #[test]
    fn a_job_waits_for_review_only_when_it_left_what_it_declared() -> Result<()> {
        type Case = (
            &'static str,
            &'static [&'static str],
            fn(&mut Job),
            Option<&'static str>,
            Option<&'static str>,
        );
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        // ID, files written, what the job declared, a command it ran, why it waits.
        let cases: [Case; 11] = [
            ("inside", &["seed.txt"], |_| {}, None, None),
            (
                "deliver",
                &["seed.txt", "deliverables/report.md"],
                |_| {},
                None,
                None,
            ),
            ("idle", &[], |job| job.access = None, None, None),
            (
                "tracked",
                &[".gitignore"],
                |_| {},
                None,
                Some("outside the declaration: .gitignore"),
            ),
            (
                "leftover",
                &["extra.txt"],
                |_| {},
                None,
                Some("outside the declaration: extra.txt"),
            ),
            (
                "bare",
                &["seed.txt"],
                |job| job.access = None,
                None,
                Some("no declared files"),
            ),
            (
                "folder",
                &["src/new.rs"],
                |job| {
                    job.access = None;
                    job.paths = vec!["src/".into()];
                },
                None,
                None,
            ),
            (
                "listed",
                &["seed.txt"],
                senior,
                Some("cargo fmt --all"),
                None,
            ),
            (
                "strayed",
                &["seed.txt"],
                senior,
                Some("rm -rf target"),
                Some("outside expected_shell: rm -rf target"),
            ),
            (
                "unseen",
                &["seed.txt"],
                senior,
                None,
                Some("did not see its commands (codex)"),
            ),
            (
                "free",
                &["seed.txt"],
                |job| {
                    job.role = Some("senior".into());
                    job.shell_free = Some("bisect a failure".into());
                },
                Some("git log"),
                Some("shell_free"),
            ),
        ];
        for (id, files, setup, command, why) in cases {
            let pending = sealed_job(&room, id, files, setup)?;
            if let Some(command) = command {
                jobs.record_shell_commands(id, &[command.into()])?;
            }
            let found = waits(&jobs, id, &pending)?;
            match why {
                Some(why) => assert!(
                    found.as_deref().is_some_and(|found| found.contains(why)),
                    "{id}: {found:?}"
                ),
                None => assert_eq!(found, None, "{id}"),
            }
        }
        Ok(())
    }

    #[test]
    fn a_job_that_stayed_inside_lands_without_review() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        crate::trust::set(room.path().parent().context("project")?, true)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;

        let pending = sealed_job(&room, "inside", &["seed.txt"], |_| {})?;
        let outcome = crate::merge_queue::process(&room, &jobs, "inside", pending);

        assert!(outcome.state.landed(), "{outcome:?}");
        let job = jobs.read("inside")?;
        assert!(job.reviews.is_empty());
        assert!(job.stages.entered_merge_queue.is_some());
        Ok(())
    }

    /// A running junior job that declared `seed.txt` and `own.txt`.
    fn declares_both(jobs: &Jobs, id: &str) -> Result<()> {
        seated(jobs, id, 2)?;
        let mut job = jobs.read(id)?;
        job.role = Some("junior".into());
        job.access = Some(JobAccess {
            edit: vec!["seed.txt".into(), "own.txt".into()],
            ..JobAccess::default()
        });
        jobs.save(&job)
    }

    /// A job started from the pending work on its files, as a call starts it, whose checkout
    /// wrote only `file`.
    fn child_job(room: &Room, id: &str, file: &str) -> Result<PendingMerge> {
        let jobs = Jobs::new(room);
        declares_both(&jobs, id)?;
        let parents = jobs.pin_parents(room, id)?;
        let worktree = crate::workspace::Worktree::create_with(room, id, None, &parents)?;
        jobs.record_parents(id, worktree.parents())?;
        fs::write(worktree.path.join(file), "child\n")?;
        let head = worktree.seal(id, &[])?;
        jobs.enter_merge(id)?;
        Ok(PendingMerge::new(worktree, head))
    }

    /// The job once its phase contains `text`; an error after a minute without it.
    fn job_in_phase(jobs: &Jobs, id: &str, text: &str) -> Result<Job> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let job = jobs.read(id)?;
            let reached = job
                .phase
                .as_deref()
                .is_some_and(|phase| phase.contains(text));
            if reached {
                return Ok(job);
            }
            ensure!(
                Instant::now() < deadline,
                "{id} never showed {text:?}, only {:?}",
                job.phase
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Marks the job cancelled whatever its state, which ends every wait of its merge.
    fn stop_merge(jobs: &Jobs, id: &str) -> Result<()> {
        let _lock = jobs.lock()?;
        let mut job = jobs.read(id)?;
        job.status = Status::Failed;
        job.error = Some(CANCELLED_ERROR.into());
        jobs.save(&job)
    }

    /// Merges job `id` while another thread runs `act`. The merge waits for a parent without a
    /// limit, so it is stopped when `act` fails, and after two minutes in any case.
    fn merge_while<T: Send>(
        room: &Room,
        id: &str,
        pending: PendingMerge,
        act: impl FnOnce() -> Result<T> + Send,
    ) -> Result<(MergeOutcome, T)> {
        let jobs = &Jobs::new(room);
        thread::scope(|scope| {
            // Dropped once the merge is over, also by a panic, which ends the deadline's thread.
            let (running, over) = std::sync::mpsc::channel::<()>();
            scope.spawn(move || {
                let limit = Duration::from_secs(120);
                if over.recv_timeout(limit) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                    stop_merge(jobs, id).expect("stopping the merge at its deadline");
                }
            });
            let acting = scope.spawn(move || {
                let acted = act();
                if acted.is_err() {
                    stop_merge(jobs, id).expect("stopping the merge after a failure");
                }
                acted
            });
            let outcome = crate::merge_queue::process(room, jobs, id, pending);
            drop(running);
            Ok((outcome, acting.join().expect("acting thread")?))
        })
    }

    fn project_git(room: &Room, args: &[&str]) -> Result<String> {
        let out = crate::test_git(&room.workspace()).args(args).output()?;
        ensure!(out.status.success(), "git {args:?} failed");
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    }

    #[test]
    fn a_job_starts_from_pending_work_on_its_files_and_lands_after_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let project = room.workspace();
        crate::trust::set(&project, true)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let start = project_git(&room, &["rev-parse", "HEAD"])?;

        let parent = sealed_job(&room, "parent", &["seed.txt"], |_| {})?;
        let child = child_job(&room, "child", "own.txt")?;
        let checkout = child.worktree.path.clone();
        assert_eq!(fs::read_to_string(checkout.join("seed.txt"))?, "changed\n");
        let job = jobs.read("child")?;
        assert_eq!(job.parents.len(), 1);
        assert_eq!(job.parents[0].job, "parent");
        assert_eq!(job.parents[0].commit, parent.head);
        assert_eq!(jobs.view(&job, 100)?["parents"][0]["job"], "parent");

        // Its own diff leaves the parent's file out, so it needs no review for it.
        assert_eq!(
            child.worktree.sealed_paths(&child.head)?,
            [PathBuf::from("own.txt")]
        );
        let base = child.worktree.review_base();
        let diff = child.worktree.review_diff(base, &child.head)?;
        assert!(
            diff.contains("own.txt") && !diff.contains("seed.txt"),
            "{diff}"
        );
        assert_eq!(waits(&jobs, "child", &child)?, None);

        // The parent lands only once the child waits for it.
        let (outcome, (job, head)) = merge_while(&room, "child", child, || {
            let job = job_in_phase(&jobs, "child", "waiting for job parent")?;
            let head = project_git(&room, &["rev-parse", "HEAD"])?;
            project_git(&room, &["merge", "--quiet", "--ff-only", &parent.head])?;
            Ok((job, head))
        })?;
        assert!(job.parent_wait.is_some(), "{:?}", job.phase);
        assert!(!job.unfinished() && !job.holds_files());
        assert_eq!(head, start, "the child landed before its parent");
        assert!(outcome.state.landed(), "{outcome:?}");
        assert_eq!(fs::read_to_string(project.join("seed.txt"))?, "changed\n");
        assert_eq!(fs::read_to_string(project.join("own.txt"))?, "child\n");
        assert!(jobs.read("child")?.parent_wait.is_none());
        Ok(())
    }

    /// A child of two pending jobs starts from a merge of their commits that the room branch
    /// never gets, so the fork from the room branch alone would count a parent's file as its own.
    #[test]
    fn each_landed_job_lists_only_its_own_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        crate::trust::set(&room.workspace(), true)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;

        let first = sealed_job(&room, "first", &["seed.txt"], |_| {})?;
        let second = sealed_job(&room, "second", &["extra.txt"], |job| {
            job.access = Some(JobAccess {
                edit: vec!["extra.txt".into()],
                ..JobAccess::default()
            });
        })?;
        seated(&jobs, "child", 2)?;
        let mut job = jobs.read("child")?;
        job.role = Some("junior".into());
        job.access = Some(JobAccess {
            edit: vec!["seed.txt".into(), "extra.txt".into(), "own.txt".into()],
            ..JobAccess::default()
        });
        jobs.save(&job)?;
        let parents = jobs.pin_parents(&room, "child")?;
        assert_eq!(parents.len(), 2);
        let worktree = crate::workspace::Worktree::create_with(&room, "child", None, &parents)?;
        jobs.record_parents("child", worktree.parents())?;
        fs::write(worktree.path.join("own.txt"), "child\n")?;
        let head = worktree.seal("child", &[])?;
        jobs.enter_merge("child")?;
        let child = PendingMerge::new(worktree, head);

        for (id, pending) in [("first", first), ("second", second), ("child", child)] {
            let outcome = crate::merge_queue::process(&room, &jobs, id, pending);
            assert!(outcome.state.landed(), "{id}: {outcome:?}");
        }

        for (id, own) in [
            ("first", "seed.txt"),
            ("second", "extra.txt"),
            ("child", "own.txt"),
        ] {
            let changes = reviewed::findings(&room, id, Utc::now())?
                .changes
                .context("changes")?
                .map_err(anyhow::Error::msg)?;
            let paths: Vec<&str> = changes.iter().map(|file| file.path.as_str()).collect();
            assert_eq!(paths, [own], "{id}");

            let shown = jobs.show_diff(&room, &format!("id {id}"))?;
            let diff = shown["diff"].as_str().context("diff")?;
            for file in ["seed.txt", "extra.txt", "own.txt"] {
                assert_eq!(diff.contains(file), file == own, "{id}: {diff}");
            }
        }
        Ok(())
    }

    #[test]
    fn a_diff_reply_names_the_risk_before_the_diff() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        crate::trust::set(&room.workspace(), true)?;
        set_review_mode(&room, "always")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        // A new file is sealed only when the job declared it.
        let risky = sealed_job(&room, "risky", &["app.toml"], |job| {
            job.access = Some(JobAccess {
                edit: vec!["app.toml".into()],
                ..JobAccess::default()
            });
        })?;
        let plain = sealed_job(&room, "plain", &["seed.txt"], |_| {})?;
        for (id, pending) in [("risky", &risky), ("plain", &plain)] {
            assert!(waits(&jobs, id, pending)?.is_some(), "{id}");
        }

        let shown = jobs.show_diff(&room, "id risky")?;
        assert_eq!(shown["change_risk"], "configuration: app.toml");
        let text = serde_json::to_string(&shown)?;
        assert!(
            text.find("\"change_risk\"") < text.find("\"diff\""),
            "{text}"
        );
        let other = jobs.show_diff(&room, "id plain")?;
        assert!(other.get("change_risk").is_none(), "{other}");

        // A landed job's diff comes from the project and says the same.
        let receipt = shown["receipt"].as_str().context("receipt")?;
        let (_, pending, _) = jobs.approve_review(&room, "risky", receipt, "fine")?;
        let (outcome, ()) = merge_while(&room, "risky", pending, || Ok(()))?;
        assert!(outcome.state.landed(), "{outcome:?}");
        let landed = jobs.show_diff(&room, "id risky")?;
        assert_eq!(landed["waiting"], false);
        assert_eq!(landed["change_risk"], "configuration: app.toml");
        Ok(())
    }

    fn set_review_mode(room: &Room, mode: &str) -> Result<()> {
        let path = room.path().join("room.toml");
        let mut table: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
        table
            .entry("merge")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
            .context("[merge] is a table")?
            .insert("review".into(), mode.into());
        fs::write(path, toml::to_string(&table)?)?;
        Ok(())
    }

    #[test]
    fn a_child_of_a_rejected_parent_is_replayed_without_it_and_reviewed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let project = room.workspace();
        crate::trust::set(&project, true)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let start = project_git(&room, &["rev-parse", "HEAD"])?;

        let parent = sealed_job(&room, "parent", &["seed.txt", ".gitignore"], |_| {})?;
        assert!(waits(&jobs, "parent", &parent)?.is_some());
        let child = child_job(&room, "child", "own.txt")?;
        assert_eq!(jobs.read("child")?.parents.len(), 1);
        jobs.reject_review(&room, "parent", "not wanted")?;

        // Neither the rejected work nor the child that stands on it is a start for new jobs.
        declares_both(&jobs, "other")?;
        assert!(jobs.pin_parents(&room, "other")?.is_empty());

        // The review is asked for even in a room that reviews nothing.
        set_review_mode(&room, "none")?;
        let sealed = child.head.clone();
        let (outcome, ()) = merge_while(&room, "child", child, || Ok(()))?;
        assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
        let job = jobs.read("child")?;
        assert_eq!(job.status, Status::Review);
        assert!(job.parents.is_empty() && job.parent_wait.is_none());
        let why = job.review_reason.context("a review reason")?;
        assert!(why.contains("job parent (the leader rejected it)"), "{why}");
        assert_eq!(project_git(&room, &["rev-parse", "HEAD"])?, start);

        // The checkout holds the child's change on the room branch, and nothing of the parent.
        let kept = crate::workspace::Worktree::load(&room, "child")?;
        assert_eq!(kept.base(), start);
        assert!(kept.parents().is_empty());
        let replayed = kept.sealed_head()?;
        assert_ne!(replayed, sealed);
        assert_eq!(kept.sealed_paths(&replayed)?, [PathBuf::from("own.txt")]);
        assert_eq!(fs::read_to_string(kept.path.join("seed.txt"))?, "seed\n");
        assert_eq!(fs::read_to_string(kept.path.join("own.txt"))?, "child\n");

        let review = jobs.review_diff(&room, "child")?;
        let diff = review["diff"].as_str().context("diff")?;
        assert!(
            diff.contains("own.txt") && !diff.contains("seed.txt"),
            "{diff}"
        );
        let receipt = review["receipt"].as_str().context("receipt")?;
        let (_, pending, _) = jobs.approve_review(&room, "child", receipt, "fine without it")?;
        let (outcome, ()) = merge_while(&room, "child", pending, || Ok(()))?;
        assert!(outcome.state.landed(), "{outcome:?}");
        assert_eq!(fs::read_to_string(project.join("seed.txt"))?, "seed\n");
        assert_eq!(fs::read_to_string(project.join("own.txt"))?, "child\n");
        Ok(())
    }

    #[test]
    fn a_child_is_replayed_on_a_parent_that_landed_with_other_contents() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let project = room.workspace();
        crate::trust::set(&project, true)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let start = project_git(&room, &["rev-parse", "HEAD"])?;

        let parent = sealed_job(&room, "parent", &["seed.txt"], |_| {})?;
        let child = child_job(&room, "child", "own.txt")?;
        fs::write(project.join("seed.txt"), "fixed\n")?;
        project_git(
            &room,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "--quiet",
                "-am",
                "Fix the parent",
            ],
        )?;
        let fixed = project_git(&room, &["rev-parse", "HEAD"])?;
        let mut job = jobs.read("parent")?;
        job.status = Status::Done;
        job.merge = Some(
            MergeOutcome {
                state: MergeState::Accepted,
                from: Some(start),
                to: Some(fixed.clone()),
                ..MergeOutcome::default()
            }
            .to_value(),
        );
        jobs.save(&job)?;

        let (outcome, ()) = merge_while(&room, "child", child, || Ok(()))?;
        assert!(outcome.state.landed(), "{outcome:?}");
        assert!(jobs.read("child")?.reviews.is_empty());
        assert_eq!(fs::read_to_string(project.join("seed.txt"))?, "fixed\n");
        assert_eq!(fs::read_to_string(project.join("own.txt"))?, "child\n");
        // Only the replayed commit went on top; the parent's old one is not in the history.
        assert_eq!(project_git(&room, &["rev-parse", "HEAD^"])?, fixed);
        let old = ["merge-base", "--is-ancestor", &parent.head, "HEAD"];
        assert!(project_git(&room, &old).is_err());
        Ok(())
    }

    #[test]
    fn a_child_whose_patch_needs_its_cancelled_parent_ends_blocked() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        crate::trust::set(&room.workspace(), true)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let start = project_git(&room, &["rev-parse", "HEAD"])?;

        let _parent = sealed_job(&room, "parent", &["seed.txt"], |_| {})?;
        // It rewrites the line the parent wrote, which the room branch never got.
        let child = child_job(&room, "child", "seed.txt")?;
        let sealed = child.head.clone();
        jobs.cancel("id parent")?;

        let (outcome, ()) = merge_while(&room, "child", child, || Ok(()))?;
        assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
        assert_eq!(outcome.conflicts, ["seed.txt"]);
        let reason = outcome.reason.context("a reason")?;
        assert!(reason.contains("job parent"), "{reason}");
        assert_eq!(project_git(&room, &["rev-parse", "HEAD"])?, start);
        let kept = crate::workspace::Worktree::load(&room, "child")?;
        assert_eq!(kept.sealed_head()?, sealed);
        assert_eq!(kept.parents().len(), 1);
        assert_eq!(fs::read_to_string(kept.path.join("seed.txt"))?, "child\n");
        jobs.finish_merge("child", false, Some(reason))?;
        assert_eq!(jobs.read("child")?.status, Status::Blocked);
        Ok(())
    }

    #[test]
    fn a_blocked_parent_keeps_its_child_waiting() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        crate::trust::set(&room.workspace(), true)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let start = project_git(&room, &["rev-parse", "HEAD"])?;

        let _parent = sealed_job(&room, "parent", &["seed.txt"], |_| {})?;
        let child = child_job(&room, "child", "own.txt")?;
        jobs.finish_merge("parent", false, Some("the tests failed".into()))?;

        // Nothing else ends the wait, so the test cancels the child.
        let (outcome, job) = merge_while(&room, "child", child, || {
            let job = job_in_phase(&jobs, "child", "it is blocked")?;
            jobs.cancel("id child")?;
            Ok(job)
        })?;
        let reason = "waiting for job parent: it is blocked";
        assert_eq!(job.phase.as_deref(), Some(reason));
        assert_eq!(jobs.view(&job, 100)?["parent_wait"], reason);
        assert_eq!(outcome.state, MergeState::Cancelled, "{outcome:?}");
        assert_eq!(project_git(&room, &["rev-parse", "HEAD"])?, start);
        // The child's work stays, and the recovery steps name what its branch also holds.
        let kept = crate::workspace::Worktree::load(&room, "child")?;
        assert_eq!(fs::read_to_string(kept.path.join("own.txt"))?, "child\n");
        assert!(kept.recovery().contains("the work of job parent"));
        Ok(())
    }

    #[test]
    fn review_mode_and_an_approval_decide_the_rest() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let review = |mode: &str| set_review_mode(&room, mode);
        // Approves the job's first review and returns the checkout.
        let approve = |id: &str| -> Result<PendingMerge> {
            let pending = sealed_job(&room, id, &[".gitignore"], |_| {})?;
            assert!(waits(&jobs, id, &pending)?.is_some());
            let receipt = jobs.review_diff(&room, id)?["receipt"]
                .as_str()
                .context("receipt")?
                .to_owned();
            let (_, pending, _) = jobs.approve_review(&room, id, &receipt, "looks good")?;
            assert_eq!(waits(&jobs, id, &pending)?, None);
            Ok(pending)
        };
        let commit = |id: &str, pending: &mut PendingMerge, file: &str| -> Result<()> {
            fs::write(pending.worktree.path.join(file), "again\n")?;
            pending.head = pending.worktree.seal(id, &[])?;
            Ok(())
        };

        review("none")?;
        let pending = sealed_job(&room, "off", &["seed.txt"], |job| job.access = None)?;
        assert_eq!(waits(&jobs, "off", &pending)?, None);
        review("always")?;
        let pending = sealed_job(&room, "all", &["seed.txt"], |_| {})?;
        assert_eq!(
            waits(&jobs, "all", &pending)?.as_deref(),
            Some("review is set to always")
        );
        review("leader")?;

        let mut pending = approve("edited")?;
        commit("edited", &mut pending, "seed.txt")?;
        assert_eq!(
            waits(&jobs, "edited", &pending)?.as_deref(),
            Some("the commit changed after the approval")
        );

        let mut pending = approve("fixed")?;
        commit("fixed", &mut pending, "seed.txt")?;
        jobs.note_fix_head("fixed", &pending.head)?;
        assert_eq!(waits(&jobs, "fixed", &pending)?, None);
        commit("fixed", &mut pending, ".gitignore")?;
        jobs.note_fix_head("fixed", &pending.head)?;
        let why = waits(&jobs, "fixed", &pending)?.context("a review")?;
        assert!(why.contains("fix round"), "{why}");
        assert!(why.contains(".gitignore"), "{why}");
        assert_eq!(jobs.view(&jobs.read("fixed")?, 100)?["review_reason"], why);
        Ok(())
    }

    #[test]
    fn a_long_list_of_names_stays_on_one_short_line() {
        let names = ["a", "b\nc", "d", "e", "f"].map(str::to_owned);
        assert_eq!(first_few(names.into_iter(), 5), "a, b c, d and 2 more");
    }

    #[test]
    fn stage_timestamps_record_every_stage_once_and_expose_them_in_view() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let id = "st001";

        let mut job = Job::queued(
            id.into(),
            "codex",
            &Config::default(),
            "add timestamps",
            process::id(),
        );
        let called = job.stages.called.context("called")?;
        assert!(job.stages.agent_started.is_none());
        assert!(job.stages.ended.is_none());
        job.chair = Some(1);
        job.status = Status::Running;
        jobs.save(&job)?;

        jobs.start_workspace_run(id)?;
        let after_start = jobs.read(id)?;
        let agent_started = after_start.stages.agent_started.context("agent_started")?;
        assert_eq!(after_start.stages.called, Some(called));
        assert!(agent_started >= called);
        assert!(after_start.stages.agent_finished.is_none());

        jobs.save_reply(id, "done")?;
        let after_reply = jobs.read(id)?;
        let agent_finished = after_reply
            .stages
            .agent_finished
            .context("agent_finished")?;
        assert!(agent_finished >= agent_started);

        jobs.save_merge_result(id, json!({"text": "done", "agent": "codex"}))?;

        // Default room policy requires leader review, so `enter_merge` does not mark the merge
        // queue entered before review approval.
        jobs.enter_merge(id)?;
        assert!(jobs.read(id)?.stages.entered_merge_queue.is_none());

        let pending = pending_edit(&room, id, "edited\n")?;
        assert!(jobs.request_merge_review(id, &pending, None)?);
        let in_review = jobs.read(id)?;
        let waiting_for_review = in_review
            .stages
            .waiting_for_review
            .context("waiting_for_review")?;
        assert!(waiting_for_review >= agent_finished);
        assert!(in_review.stages.review_approved.is_none());
        assert!(in_review.stages.entered_merge_queue.is_none());
        assert!(in_review.stages.ended.is_none());

        let diff = jobs.review_diff(&room, id)?;
        let receipt = diff["receipt"].as_str().context("receipt")?;
        let _ = jobs.approve_review(&room, id, receipt, "looks good")?;
        let approved = jobs.read(id)?;
        let review_approved = approved.stages.review_approved.context("review_approved")?;
        let entered_merge_queue = approved
            .stages
            .entered_merge_queue
            .context("entered_merge_queue")?;
        assert!(review_approved >= waiting_for_review);
        assert!(entered_merge_queue >= review_approved);
        assert!(approved.stages.ended.is_none());

        jobs.finish_merge(id, true, None)?;
        let done = jobs.read(id)?;
        let ended = done.stages.ended.context("ended")?;
        assert!(ended >= entered_merge_queue);
        assert_eq!(done.stages.called, Some(called));
        assert_eq!(done.stages.agent_started, Some(agent_started));
        assert_eq!(done.stages.agent_finished, Some(agent_finished));
        assert_eq!(done.stages.waiting_for_review, Some(waiting_for_review));
        assert_eq!(done.stages.review_approved, Some(review_approved));
        assert_eq!(done.stages.entered_merge_queue, Some(entered_merge_queue));

        let view = jobs.view(&done, 100)?;
        assert_eq!(view["stages"]["called"], json!(called));
        assert_eq!(view["stages"]["agent_started"], json!(agent_started));
        assert_eq!(view["stages"]["agent_finished"], json!(agent_finished));
        assert_eq!(
            view["stages"]["waiting_for_review"],
            json!(waiting_for_review)
        );
        assert_eq!(view["stages"]["review_approved"], json!(review_approved));
        assert_eq!(
            view["stages"]["entered_merge_queue"],
            json!(entered_merge_queue)
        );
        assert_eq!(view["stages"]["ended"], json!(ended));
        Ok(())
    }

    /// A background job in chair 1 whose agent stopped with `reply` and one edit (#350).
    fn stopped_agent(room: &Room, jobs: &Jobs, id: &str, background: bool) -> Result<PendingMerge> {
        fs::create_dir_all(&jobs.0)?;
        let mut job = Job::queued(
            id.into(),
            "codex",
            &Config::default(),
            "edit the seed",
            process::id(),
        );
        job.chair = Some(1);
        job.status = Status::Running;
        job.background = Some(background);
        jobs.save(&job)?;
        jobs.save_reply(id, "Done: edited seed.txt")?;
        let pending = pending_edit(room, id, "edited\n")?;
        let base = pending.worktree.review_base();
        let diff = pending.worktree.review_diff(base, &pending.head)?;
        jobs.record_provisional(id, "Done: edited seed.txt", base, &pending.head, &diff)?;
        Ok(pending)
    }

    fn kinds(inbox: &Inbox) -> Vec<events::Kind> {
        inbox.unread.iter().map(|event| event.kind).collect()
    }

    #[test]
    fn a_review_goes_to_the_leader_and_a_rejection_offers_next_steps() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        let id = "nx001";
        let pending = stopped_agent(&room, &jobs, id, true)?;
        jobs.save_merge_result(id, json!({"agent": "codex"}))?;
        jobs.enter_merge(id)?;
        assert!(jobs.request_merge_review(id, &pending, None)?);
        crate::leader_mail::read_text(room.path())?;
        let state = |jobs: &Jobs| -> Result<ReviewState> {
            let record = fs::read(jobs.path(id, "json")?)?;
            review_state(&record, jobs.read(id)?.status).context("state")
        };

        assert!(
            jobs.choose_next_step(&room, id, NextStep::Redo).is_err(),
            "nothing was rejected yet"
        );
        jobs.ask_leader_review(&room, id, "check the\nseed")?;
        let mail = crate::leader_mail::read_text(room.path())?;
        assert!(
            mail.contains("The user asks you to review job nx001"),
            "{mail}"
        );
        assert!(mail.contains("Their reason: check the seed"), "{mail}");
        assert!(state(&jobs)?.asked_leader);
        assert!(jobs.ask_leader_review(&room, id, "").is_err());

        let reply = jobs.reject_review_by(&room, Reviewer::User, id, "no tests")?;
        assert_eq!(reply["next_steps"].as_array().context("steps")?.len(), 5);
        assert_eq!(state(&jobs)?.rejected_by, Some(Reviewer::User));
        crate::leader_mail::read_text(room.path())?;

        jobs.choose_next_step(&room, id, NextStep::Later)?;
        assert!(!crate::leader_mail::has_unread(room.path()));
        jobs.choose_next_step(&room, id, NextStep::Redo)?;
        let mail = crate::leader_mail::read_text(room.path())?;
        assert!(mail.contains("call_agent codex with from_saved"), "{mail}");
        assert!(mail.contains("Notes: no tests"), "{mail}");
        assert_eq!(state(&jobs)?.next_step, Some(NextStep::Redo));
        assert!(jobs.choose_next_step(&room, id, NextStep::Effort).is_err());

        assert_eq!(reviewed::next_steps(id, "codex", Reviewer::Leader).len(), 4);
        Ok(())
    }

    #[test]
    fn a_provisional_result_is_readable_but_neither_unread_reviewed_nor_done() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        let id = "pv001";
        let pending = stopped_agent(&room, &jobs, id, true)?;

        let inbox = jobs.inbox(true)?;
        assert_eq!(kinds(&inbox), [events::Kind::Provisional]);
        assert!(jobs.owed().is_none());
        assert!(crate::leader_mail::has_unread(room.path()));
        assert!(!crate::leader_mail::gates_calls(room.path()));

        let result = jobs.peek_result_with_note(id, None)?;
        assert_eq!(result["provisional"], true);
        assert_eq!(result["text"], "Done: edited seed.txt");
        assert_eq!(result["commit"], json!(pending.head));
        assert!(result["diff"].as_str().context("diff")?.contains("+edited"));
        jobs.mark_selected_seen(id)?;
        assert!(jobs.read(id)?.seen_at.is_none());
        assert!(jobs.view(&jobs.read(id)?, 100)?["provisional"].is_object());
        // Not reviewed: no receipt before the job waits for review.
        assert!(jobs.review_diff(&room, id).is_err());
        // Not done: only the wait that asks for the provisional result returns.
        assert!(jobs.wait_finish(id, Some(Duration::ZERO)).is_err());
        let early = jobs.wait_provisional(id, Some(Duration::ZERO))?;
        assert_eq!(early["provisional"], true);
        assert_eq!(early["status"], "running");
        assert!(jobs.dismiss(id).is_err());

        jobs.save_merge_result(id, json!({"agent": "codex"}))?;
        jobs.enter_merge(id)?;
        assert_eq!(jobs.peek_result_with_note(id, None)?["provisional"], true);
        assert!(jobs.request_merge_review(id, &pending, None)?);
        let in_review = jobs.peek_result_with_note(id, None)?;
        assert!(in_review["provisional"].is_null());
        assert_eq!(kinds(&jobs.inbox(true)?), [events::Kind::Review]);

        let receipt = jobs.review_diff(&room, id)?["receipt"]
            .as_str()
            .context("receipt")?
            .to_owned();
        let _ = jobs.approve_review(&room, id, &receipt, "looks good")?;
        jobs.finish_merge(id, true, None)?;
        // The landing notice is still owed to the leader.
        assert_eq!(kinds(&jobs.inbox(true)?), [events::Kind::Finished]);
        assert!(jobs.read(id)?.seen_at.is_none());
        assert!(crate::leader_mail::gates_calls(room.path()));
        Ok(())
    }

    #[test]
    fn a_job_the_leader_waits_on_logs_no_provisional_notice() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        stopped_agent(&room, &jobs, "pv002", false)?;
        assert!(jobs.inbox(true)?.unread.is_empty());
        assert!(!crate::leader_mail::has_unread(room.path()));
        assert_eq!(
            jobs.peek_result_with_note("pv002", None)?["provisional"],
            true
        );
        Ok(())
    }

    #[test]
    fn stage_timestamps_record_the_seal_and_the_merge_gate_commands() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        let id = "st010";
        let pending = stopped_agent(&room, &jobs, id, true)?;
        let sealed = jobs.read(id)?.stages.commit_sealed.context("sealed")?;
        // A fix round seals again; the first time stays.
        jobs.record_provisional(id, "again", "base", &pending.head, "")?;
        assert_eq!(jobs.read(id)?.stages.commit_sealed, Some(sealed));

        // Not merging yet: a command is no merge gate command.
        let here = Path::new("");
        jobs.record_test_command_started(id, here, "cargo test", true)?;
        assert!(jobs.read(id)?.stages.test_commands.is_empty());

        jobs.enter_merge(id)?;
        jobs.record_test_command_started(id, here, "cargo test", false)?;
        assert!(jobs.read(id)?.stages.gate_memory_granted.is_none());
        jobs.record_test_command_finished(id, here, "cargo test")?;
        jobs.record_test_command_started(id, here, "cargo clippy", true)?;
        let granted = jobs.read(id)?.stages.gate_memory_granted;
        assert!(granted.is_some());
        jobs.record_test_command_started(id, here, "cargo test", true)?;
        jobs.record_test_command_finished(id, here, "cargo test")?;

        let job = jobs.read(id)?;
        assert_eq!(job.stages.gate_memory_granted, granted);
        let runs = &job.stages.test_commands;
        let commands: Vec<_> = runs.iter().map(|run| run.command.as_str()).collect();
        assert_eq!(commands, ["cargo test", "cargo clippy", "cargo test"]);
        assert!(runs[0].finished.is_some_and(|end| end >= runs[0].started));
        assert!(runs[1].finished.is_none());
        assert!(runs[2].finished.is_some());

        let view = jobs.view(&job, 100)?;
        assert_eq!(view["stages"]["commit_sealed"], json!(sealed));
        assert_eq!(view["stages"]["gate_memory_granted"], json!(granted));
        assert_eq!(view["stages"]["test_commands"], json!(runs));
        Ok(())
    }

    #[test]
    fn stage_times_of_an_older_record_still_load() -> Result<()> {
        let stages: StageTimes = serde_json::from_value(json!({
            "called": "2026-12-01T10:00:00Z",
            "check_gate_finished": "2026-12-01T10:05:00Z",
        }))?;
        assert!(stages.called.is_some());
        assert!(stages.check_gate_finished.is_some());
        assert!(stages.commit_sealed.is_none());
        assert!(stages.gate_memory_granted.is_none());
        assert!(stages.test_commands.is_empty());
        Ok(())
    }

    #[test]
    fn stage_timestamps_never_move_on_repeats_or_merge_timing() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let base = Utc::now() - chrono::TimeDelta::seconds(600);
        let id = "st002";

        let mut job = Job::running(id.into(), "codex", &Config::default(), "t", process::id());
        job.chair = Some(1);
        job.started = base;
        job.stages = StageTimes {
            called: Some(base - chrono::TimeDelta::seconds(30)),
            agent_started: Some(base),
            agent_finished: Some(base + chrono::TimeDelta::seconds(10)),
            check_gate_finished: Some(base + chrono::TimeDelta::seconds(20)),
            waiting_for_review: Some(base + chrono::TimeDelta::seconds(30)),
            review_approved: Some(base + chrono::TimeDelta::seconds(90)),
            entered_merge_queue: Some(base + chrono::TimeDelta::seconds(91)),
            commit_sealed: Some(base + chrono::TimeDelta::seconds(25)),
            gate_memory_granted: Some(base + chrono::TimeDelta::seconds(92)),
            test_commands: Vec::new(),
            ended: None,
        };
        let original = job.stages.clone();
        jobs.save(&job)?;

        // Repeating earlier stage hooks leaves the fixed timestamps unchanged.
        jobs.start_workspace_run(id)?;
        jobs.save_reply(id, "second reply")?;
        jobs.record_call(id, Some("s1"), None, None, None)?;
        jobs.save_merge_result(id, json!({"text": "second reply", "agent": "codex"}))?;
        let after_repeats = jobs.read(id)?;
        assert_eq!(after_repeats.stages, original);

        // `finish_merge_timing_at` still shifts `started` and adds `merge_seconds`, without
        // moving `stages.called` or `stages.agent_started` or setting `stages.ended`.
        let mut merging = after_repeats;
        merging.started = base;
        merging.status = Status::Merging;
        merging.merge_started = Some(base + chrono::TimeDelta::seconds(10));
        let end = base + chrono::TimeDelta::seconds(410);
        finish_merge_timing_at(&mut merging, end);
        assert_eq!(
            (merging.finished.unwrap() - merging.started).num_seconds(),
            10
        );
        assert!((merging.merge_seconds.unwrap() - 400.0).abs() < 1.0);
        assert_eq!(merging.stages, original);

        // Once ended, a second finish does not move `ended`.
        let first_end = base + chrono::TimeDelta::seconds(500);
        merging.stages.record_ended(first_end);
        merging
            .stages
            .record_ended(end + chrono::TimeDelta::seconds(999));
        assert_eq!(merging.stages.ended, Some(first_end));
        Ok(())
    }

    #[test]
    fn stage_timestamps_leave_unvisited_stages_empty() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;

        // 1. Cancelled while queued: only `called` and `ended`.
        let queued = Job::queued(
            "st003".into(),
            "codex",
            &Config::default(),
            "q",
            process::id(),
        );
        jobs.save(&queued)?;
        jobs.cancel("st003")?;
        let cancelled = jobs.read("st003")?;
        assert!(cancelled.stages.called.is_some());
        assert!(cancelled.stages.ended.is_some());
        assert!(cancelled.stages.agent_started.is_none());
        assert!(cancelled.stages.agent_finished.is_none());
        assert!(cancelled.stages.waiting_for_review.is_none());
        assert!(cancelled.stages.review_approved.is_none());
        assert!(cancelled.stages.entered_merge_queue.is_none());
        let cancelled_view = jobs.view(&cancelled, 100)?;
        assert!(cancelled_view["stages"].get("agent_started").is_none());
        assert!(
            cancelled_view["stages"]
                .get("entered_merge_queue")
                .is_none()
        );

        // 2. Read-only job: no review or merge queue.
        seated(&jobs, "st004", 1)?;
        jobs.start_workspace_run("st004")?;
        jobs.save_reply("st004", "answer")?;
        jobs.finish("st004", Ok(json!({"text": "answer", "agent": "codex"})))?;
        let read_only = jobs.read("st004")?;
        assert!(read_only.stages.called.is_some());
        assert!(read_only.stages.agent_started.is_some());
        assert!(read_only.stages.agent_finished.is_some());
        assert!(read_only.stages.ended.is_some());
        assert!(read_only.stages.waiting_for_review.is_none());
        assert!(read_only.stages.review_approved.is_none());
        assert!(read_only.stages.entered_merge_queue.is_none());

        // 3. Rejected in leader review: never approved and never entered the merge queue.
        seated(&jobs, "st005", 1)?;
        jobs.start_workspace_run("st005")?;
        jobs.save_reply("st005", "draft")?;
        jobs.enter_merge("st005")?;
        let pending = pending_edit(&room, "st005", "rejected\n")?;
        assert!(jobs.request_merge_review("st005", &pending, None)?);
        jobs.reject_review(&room, "st005", "not wanted")?;
        let rejected = jobs.read("st005")?;
        assert!(rejected.stages.waiting_for_review.is_some());
        assert!(rejected.stages.ended.is_some());
        assert!(rejected.stages.review_approved.is_none());
        assert!(rejected.stages.entered_merge_queue.is_none());

        // 4. Leader-review room skipping review (no edits): `set_phase` while merging marks the
        // merge queue entered without review timestamps.
        seated(&jobs, "st006", 1)?;
        jobs.save_merge_result("st006", json!({"text": "ok", "agent": "codex"}))?;
        jobs.enter_merge("st006")?;
        assert!(jobs.read("st006")?.stages.entered_merge_queue.is_none());
        jobs.set_phase("st006", "merging")?;
        jobs.finish_merge("st006", true, None)?;
        let skipped_review = jobs.read("st006")?;
        assert!(skipped_review.stages.waiting_for_review.is_none());
        assert!(skipped_review.stages.review_approved.is_none());
        assert!(skipped_review.stages.entered_merge_queue.is_some());
        assert!(skipped_review.stages.ended.is_some());

        // 5. Refused before work (`LimitHit`): `agent_finished` stays empty while `ended` is set.
        seated(&jobs, "st007", 1)?;
        jobs.start_workspace_run("st007")?;
        let limit = anyhow::Error::new(crate::quota::LimitReached("quota cap reached".into()));
        jobs.finish("st007", Err(&limit))?;
        let limited = jobs.read("st007")?;
        assert_eq!(limited.status, Status::LimitHit);
        assert!(limited.stages.agent_finished.is_none());
        assert!(limited.stages.ended.is_some());

        // 6. Room with `merge.review = "none"`: `enter_merge` records `entered_merge_queue`.
        let no_review_temp = tempfile::tempdir()?;
        let no_review_room = Room::init(no_review_temp.path())?;
        fs::write(
            no_review_room.path().join("room.toml"),
            "[merge]\nreview = \"none\"\n",
        )?;
        let no_review_jobs = Jobs::new(&no_review_room);
        fs::create_dir_all(&no_review_jobs.0)?;
        seated(&no_review_jobs, "st008", 1)?;
        no_review_jobs.enter_merge("st008")?;
        no_review_jobs.finish_merge("st008", true, None)?;
        let direct = no_review_jobs.read("st008")?;
        assert!(direct.stages.entered_merge_queue.is_some());
        assert!(direct.stages.ended.is_some());
        assert!(direct.stages.waiting_for_review.is_none());
        assert!(direct.stages.review_approved.is_none());
        Ok(())
    }

    #[test]
    fn old_job_json_without_stages_still_loads() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let job = Job::running(
            "oldst".into(),
            "codex",
            &Config::default(),
            "",
            process::id(),
        );
        let mut value = serde_json::to_value(&job)?;
        assert!(value.get("stages").is_some());
        value.as_object_mut().unwrap().remove("stages");
        fs::write(jobs.path("oldst", "json")?, serde_json::to_vec(&value)?)?;
        let loaded = jobs.read("oldst")?;
        assert!(loaded.stages.is_empty());
        assert_eq!(statusline_jobs(room.path()).len(), 1);
        let view = jobs.view(&loaded, 100)?;
        assert_eq!(view["stages"], json!({}));
        Ok(())
    }
}

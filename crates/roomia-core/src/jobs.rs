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
mod chairs;
mod conversation;
mod history;
mod inbox;
mod job;
mod job_log;
mod landing;
mod record;
mod review;
mod review_policy;
mod reviewed;
mod run;
mod schedule;
mod status;
mod store;
mod submit;
mod summary;
#[cfg(test)]
mod test_support;
mod vault_facts;
mod wait;

pub use auto_review::{AutoReview, BulkDone, BulkReview};
use conversation::running_turn;
pub use history::{JobModel, SessionJob};
pub(crate) use inbox::JobSnapshot;
pub use inbox::{Inbox, InboxPoll};
#[cfg(test)]
#[cfg(unix)]
pub(crate) use job_log::test_umask_zero;
#[cfg(test)]
pub(crate) use job_log::with_test_output;
use job_log::*;
pub(crate) use job_log::{
    CliProgress, active, agent_ceiling, cancellable, cancelled_record, cli_progress, closed_record,
    current_id, observe_cli_output, output, progress_tail, record_ceiling, take_log_error,
    update_cli,
};
pub use job_log::{check_cancelled, fallback_allowed, redact_secrets};
pub(crate) use landing::MERGE_INTERRUPTED_ERROR;
use landing::*;
use record::*;
pub use record::{
    BeforeOrAfter, Conversation, Dismissal, FreshSession, LimitedConversation, REVIEW_PHASE,
    ReviewWork, StageTimes, Status, Stop, StopKind, TestCommandTime,
};
pub(crate) use record::{
    ParentState, PreparedVault, REVIEW_HINT, Repair, RepairAnswer, tokens_short,
};
use review::*;
use review_policy::*;
pub use reviewed::{
    Decision, Findings, NextStep, NoDiff, ReviewState, ReviewTags, Reviewer, Verdict, findings,
    review_state, standing_revert,
};
#[cfg(test)]
pub(crate) use run::is_limit;
pub(crate) use run::test_counts;
use run::*;
use schedule::*;
pub use status::elapsed;
use status::*;
pub(crate) use submit::PromptPart;
use submit::*;
pub use submit::{Brief, Submission, runner_path};
use summary::*;
pub use summary::{
    JobPolls, JobSummary, brief_output_path, retain_chair_markers, running_runners, session_ids,
    statusline_jobs,
};
#[cfg(test)]
use test_support::*;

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
const MAX_UNFINISHED: usize = 20;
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
    /// Best-effort enforcement can differ between the agent and the merge gate.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    memory_ceiling: BTreeMap<String, String>,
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
    /// The call the user's approval or a written reason let run above the agent's highest role.
    /// A send-back of the same call needs no new one (#416, #429).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    role_approval: Option<RoleApproval>,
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
    /// The fix round the job still has to go through or is in (#339).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repair: Option<Repair>,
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
    /// The job was launched for a meeting guest (#319): whatever it changed waits for an
    /// explicit review, whatever the room's review settings say.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    meeting_guest: bool,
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
    /// When the user sent this landed job to the leader as overdue for review (#255). A job
    /// waiting for review keeps that on its review request instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    leader_asked: Option<DateTime<Utc>>,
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

/// The `jobs` directory of one room. A handle made by [`Jobs::new`] is fenced to that room: a
/// runner that keeps it across a move cannot write into a new room that reuses the old path.
#[derive(Clone)]
pub struct Jobs(PathBuf, RoomFence);

/// Stable job IDs and shared locks held until the caller finishes delivering a wait.
pub struct JobWait {
    ids: Vec<String>,
    _locks: Vec<File>,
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

impl Jobs {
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
}

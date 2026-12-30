//! Typed snapshots of room state for readers and refresh callers.

use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::{
    access::{FileWait, JobAccess},
    accounts,
    adapter::{Effort, Usage},
    adapters::local::{Local, LocalSetup, LocalStatus},
    call_policy::RoomPolicy,
    instances::{self, Agent, Instance},
    jobs::{Jobs, Status},
    leader_usage, merge_queue,
    names::Names,
    posture::Rules,
    profile::{custom, leader},
    quota::{FreeAllowance, Quota},
    room::Room,
    route::Settings,
    trust, worker,
};

mod index;
pub mod json;
mod plans;
mod watch;

pub use crate::{
    adapters::opencode::ModelClasses,
    jobs::Conversation,
    landed_outside::{OutsideKind, OutsideLanding},
    merge_queue::{
        MergeQueueView, OutsideMerge, ParkedMerge, QueueHead, QueuedMerge, QueuedState, job_changes,
    },
    workspace::{ChangedFile, Holds, Parent},
};
pub use index::{RoomEntry, RoomsIndex, RunningLeader};
pub use plans::saved_plans;
pub use watch::{WatchSet, index_watch_paths, watch_paths};

/// Whether a view only reads disk state or also reconciles it and runs live probes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Mode {
    /// Use disk state without writing, starting child processes or opening sockets.
    ReadOnly,
    /// Reconcile state and run the usual live probes.
    Refresh,
}

/// How a view is built: its mode, reference time and log bytes read per running job.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Options {
    pub mode: Mode,
    /// Time for read-only job projection and quota readings. Refresh records live job events.
    pub now: DateTime<Utc>,
    /// Maximum number of bytes to read from each running job's log. Zero skips progress.
    pub progress_bytes: usize,
}

/// A snapshot of one room, from its paths and chairs to jobs, quotas and live runtime.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RoomView {
    pub room: PathBuf,
    pub workspace: PathBuf,
    pub project: String,
    pub trusted: bool,
    pub installed_agents: Vec<String>,
    pub sessions: BTreeMap<String, String>,
    pub chairs: Chairs,
    pub profile: Option<Result<ProfileView, String>>,
    pub jobs: Vec<JobView>,
    /// Reasons on visible or unread jobs that were explicitly called outside a plan.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub outside_plan_reasons: BTreeMap<String, String>,
    /// The most recently finished job of each chair number (by finish time), for readers that
    /// keep a result in its chair until another job takes it. Not part of the JSON output.
    #[serde(skip)]
    pub chair_results: Vec<JobView>,
    pub unread: Vec<JobView>,
    pub merge_queue: Result<MergeQueueView, String>,
    pub quotas: Vec<AccountQuota>,
    pub leader: Option<LeaderView>,
    pub leader_issue: Option<String>,
    /// The leader's own recorded session tokens and observed quota use in this room.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leader_usage: Option<leader_usage::RoomUsage>,
    /// Accounts and instances a read-only view left out because they could not be resolved
    /// (for example, a config folder that is gone). Always empty in refresh mode, which fails
    /// instead.
    pub account_issues: Vec<AccountIssue>,
    pub local: Option<LocalView>,
    pub worker: Option<WorkerView>,
}

/// An account or instance a read-only view could not resolve, with the reason.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AccountIssue {
    /// The account or instance, as the user named it.
    pub account: String,
    pub error: String,
}

/// How many chairs the room has and how many are busy.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Chairs {
    pub total: usize,
    pub busy: usize,
}

/// One job as readers see it, with its chair, agent, status, times and progress.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct JobView {
    pub id: String,
    pub chair: Option<usize>,
    pub label: String,
    pub agent: String,
    pub account: Option<String>,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_reason: Option<String>,
    pub effort: Option<Effort>,
    pub role: Option<String>,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    pub waiting_on: Option<String>,
    pub task: String,
    /// Full task text for in-process readers. Serialized snapshots use the task summary.
    #[serde(skip)]
    pub full_task: String,
    /// The checkout of a seated job when it has its own worktree.
    #[serde(skip)]
    pub checkout: Option<PathBuf>,
    pub started: DateTime<Utc>,
    pub finished: Option<DateTime<Utc>>,
    pub merge_started: Option<DateTime<Utc>>,
    pub estimate_minutes: Option<f64>,
    pub handoff: bool,
    pub unread: bool,
    /// The user cleared this finished job from its chair tile (`roomia job dismiss`). The
    /// result may still be unread; only the chair shows free.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub chair_freed: bool,
    /// The projected status differs from the record on disk.
    pub stale: bool,
    pub progress: Option<String>,
    /// Why the job failed, for in-process readers.
    #[serde(skip)]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// The ask to the leader of a job stopped at a limit (C13): the facts of the stop, where
    /// the work is saved, and the question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Quota readings around each adapter attempt, for in-process readers.
    #[serde(skip)]
    pub quota_attempts: Vec<QuotaAttemptView>,
    /// The job's work reached the branch outside the merge queue (issue 123): the commit, its
    /// time and author, whether the gate was skipped, and the job's files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed_outside: Option<OutsideLanding>,
    /// Shell commands outside the call's `expected_shell`; none for an agent whose commands
    /// are not seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_deviations: Option<crate::expected_shell::ShellDeviations>,
    /// The file access the call declared (#227); absent when it declared none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<JobAccess>,
    /// A queued job waiting only for the files of another job (#227).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_wait: Option<FileWait>,
    /// The pending jobs whose sealed commits the job's checkout started from, oldest first; it
    /// lands after them (#350).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parents: Vec<Parent>,
    /// Multi-turn conversation holding the job's chair between turns (#249).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<Conversation>,
    /// The prompt provenance the job's record kept (Memory 3.6): one entry per part of the
    /// prompt sent. For in-process readers; the text itself is never stored, so none is shown.
    #[serde(skip)]
    pub prompt_parts: Option<Vec<PromptPartView>>,
}

/// One job of a conversation: a session continued over several jobs reads as one history.
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryEntry {
    pub job_id: String,
    /// The original task, before workspace instructions are appended (`JobView::full_task`).
    pub task: String,
    /// The job's log; it may not exist yet.
    pub log_path: PathBuf,
    pub started: DateTime<Utc>,
    pub finished: Option<DateTime<Utc>>,
    /// Tokens of the job's recorded calls. A Codex call counts what it added to the session.
    pub usage: Usage,
    pub revisions: Vec<Revision>,
}

impl HistoryEntry {
    /// Reads this turn's recorded metadata on demand. Older jobs and jobs still
    /// waiting for a prompt return `None`. The original task stays in `self.task`.
    pub fn prompt_provenance(&self, room: &Room) -> Result<Option<crate::chat::PromptProvenance>> {
        Ok(Jobs::new(room)
            .recorded_prompt_parts(&self.job_id)?
            .map(crate::chat::PromptProvenance::from_parts))
    }
}

/// The whole of one exact session, as [`session_thread`] resolves it.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionThread {
    /// Every job of the session, oldest first, including those after the selected one.
    pub jobs: Vec<HistoryEntry>,
    /// The saved chat threads named by those jobs, in the jobs' order, each with its turns as
    /// saved. Empty when nothing was appended to any of them.
    pub threads: Vec<crate::thread::Thread>,
}

/// A review send-back, which resumes the session and appends to the same log.
#[derive(Clone, Debug, PartialEq)]
pub struct Revision {
    pub at: DateTime<Utc>,
    /// The log's byte length when the revision began, when it was recorded.
    pub at_offset: Option<u64>,
    pub reason: String,
}

/// One part of the prompt a job was sent, as its record keeps it: which section it was,
/// who wrote it and how many bytes of prompt text it covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptPartView {
    /// The section's name in the record, such as `brief_goal`.
    pub name: String,
    /// Who wrote it: `caller`, `room`, `roomia`, `job` or `vault`.
    pub author: String,
    /// Bytes of prompt text the part covers; a backwards range in the record reads as zero.
    pub bytes: u64,
}

impl From<crate::jobs::PromptPart> for PromptPartView {
    fn from(part: crate::jobs::PromptPart) -> Self {
        Self {
            name: part.name,
            author: part.author,
            bytes: part.end.saturating_sub(part.start),
        }
    }
}

/// One adapter attempt of a job with the account-wide usage read before and after it.
#[derive(Clone, Debug, PartialEq)]
pub struct QuotaAttemptView {
    pub account: String,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub started: DateTime<Utc>,
    pub finished: Option<DateTime<Utc>>,
    pub five_hour: Option<UsageChange>,
    pub weekly: Option<UsageChange>,
}

/// Percent of a quota window used when an attempt started and, once read, when it ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UsageChange {
    pub before: f32,
    pub after: Option<f32>,
}

impl JobView {
    /// Whether this job holds its chair for an open conversation (#249).
    pub fn holds_conversation_chair(&self) -> bool {
        self.conversation.is_some() && self.chair.is_some() && !self.chair_freed
    }

    /// The job's elapsed seconds at `now`, as the status line counts them.
    pub fn elapsed(&self, now: DateTime<Utc>) -> i64 {
        crate::jobs::elapsed(
            self.status,
            self.started,
            self.finished,
            self.merge_started,
            now,
        )
    }
}

/// The room's profile name and label, and the settings that differ or changed by the leader.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ProfileView {
    pub name: String,
    pub label: String,
    pub custom: bool,
    pub differs: Vec<String>,
    pub leader_may_change: Vec<String>,
    pub changed_by_leader: Vec<String>,
}

/// One account's quota and the agents that share it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AccountQuota {
    pub account: String,
    pub agents: Vec<String>,
    #[serde(skip)]
    pub adapter: crate::instances::Agent,
    #[serde(serialize_with = "json::quota_ser")]
    pub quota: Quota,
    /// OpenCode's free plan right now, for in-process readers; not part of the JSON output.
    #[serde(skip)]
    pub free_allowance: Option<FreeAllowance>,
    /// OpenCode only: provider class, cooldown and learned capacity for in-process readers.
    #[serde(skip)]
    pub providers: Vec<crate::quota::ProviderStatus>,
}

impl AccountQuota {
    /// Builds the view from an account quota group, showing each id under its user-visible name.
    pub fn with_names(group: instances::AccountQuota, names: &Names) -> Self {
        Self {
            account: names.show(&group.quota.agent).to_owned(),
            agents: group
                .agents
                .iter()
                .map(|id| names.show(id).to_owned())
                .collect(),
            adapter: group.adapter,
            quota: group.quota,
            free_allowance: group.free_allowance,
            providers: group.providers,
        }
    }
}

/// The room's configured leader: its account, adapter and where the choice came from.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LeaderView {
    pub account: String,
    pub adapter: String,
    pub source: LeaderSource,
}

/// How the room's leader was chosen; today only from configuration.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub enum LeaderSource {
    Configured,
}

/// Readiness, busy state and server status of the local model.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LocalView {
    pub ready: bool,
    pub reason: String,
    pub busy: bool,
    pub slots_processing: Option<bool>,
    pub server_online: bool,
    /// Roomia's own setup check (server, OpenCode `local` provider, power); `None` when the
    /// helper command decides and `reason` is its words.
    pub setup: Option<LocalSetup>,
}

/// Whether the background worker is running and how many jobs it has queued.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WorkerView {
    pub running: bool,
    pub queued: usize,
}

impl From<LocalStatus> for LocalView {
    fn from(status: LocalStatus) -> Self {
        Self {
            ready: status.ready,
            reason: status.reason,
            busy: status.busy.is_busy(),
            slots_processing: status.busy.slots_processing,
            server_online: status.server_online,
            setup: status.setup,
        }
    }
}

impl RoomView {
    /// Builds the room snapshot in the requested mode, failing in refresh mode when a file or account cannot be read.
    pub fn build(room: &Room, options: &Options) -> Result<Self> {
        let Options { mode, now, .. } = *options;
        let path = room.path();
        let workspace = room.workspace();
        let settings = Settings::load(path)?;
        let names = Names::load();
        // A reader shows the rest of the room when one account cannot be resolved; refresh
        // callers keep failing so the problem is not silently routed around.
        let mut skipped = Vec::new();
        let (agents, quota_agents) = match mode {
            Mode::ReadOnly => (
                instances::all_or_skip(room, &settings, &mut skipped),
                instances::quota_instances_or_skip(path, &settings, &mut skipped),
            ),
            Mode::Refresh => (
                instances::all(room, &settings)?,
                instances::quota_instances(path, &settings, None)?,
            ),
        };
        let account_issues = skipped
            .into_iter()
            .map(|entry| AccountIssue {
                account: names.show(&entry.name).to_owned(),
                error: entry.error,
            })
            .collect();
        let installed_agents = agents
            .iter()
            .filter(|agent| agent.installed_in_mode(&workspace, mode))
            .map(|agent| agent.name().to_owned())
            .collect();

        let records = Jobs::new(room);
        let (jobs, unread, chair_results, merges) = match mode {
            Mode::ReadOnly => {
                let snapshot = records.snapshot(now)?;
                (
                    snapshot.visible,
                    snapshot.unread,
                    snapshot.chair_results,
                    Some(snapshot.merges),
                )
            }
            Mode::Refresh => {
                let (jobs, unread, chair_results) = records.refresh_snapshot()?;
                (jobs, unread, chair_results, None)
            }
        };
        let (local, worker) = runtime(room, &agents, mode);
        let sessions = room.sessions()?;
        let seats = RoomPolicy::load(path)?.chairs;
        let profile = profile_view(room, mode);
        let merge_queue =
            merge_queue::snapshot_with_records(room, merges).map_err(|error| format!("{error:#}"));
        if mode == Mode::Refresh {
            instances::learn_opencode_providers(&settings, &quota_agents, false);
        }
        let quotas = instances::quotas_at(path, &settings, &quota_agents, mode, now)
            .into_iter()
            .map(|group| AccountQuota::with_names(group, &names))
            .collect();

        let home = env::var_os("HOME").map(PathBuf::from);
        let rules = Rules::load(home.as_deref(), path);
        let (leader, leader_issue) = match instances::configured_leader(path, &settings, &rules) {
            Ok(instance) => (
                instance.map(|instance| LeaderView {
                    account: names.show(instance.account_name()).to_owned(),
                    adapter: instance.adapter().name().to_owned(),
                    source: LeaderSource::Configured,
                }),
                None,
            ),
            Err(error) => (None, Some(format!("{error:#}"))),
        };
        // Without HOME, `path` still resolves an absolute XDG_CACHE_HOME.
        let leader_usage = leader_usage::for_room(
            home.as_deref().unwrap_or_else(|| Path::new("")),
            path,
            now,
            None,
        );
        let busy = jobs.iter().filter(|job| job.has_seat()).count();
        let project = project_name(&workspace);
        let outside_plan_reasons = jobs
            .iter()
            .chain(&unread)
            .filter_map(|job| job.outside_plan_reason())
            .map(|(id, reason)| (id.to_owned(), reason.to_owned()))
            .collect();
        Ok(Self {
            room: path.to_owned(),
            workspace,
            project,
            trusted: trust::is_trusted(room)?,
            installed_agents,
            sessions,
            chairs: Chairs { total: seats, busy },
            profile,
            outside_plan_reasons,
            jobs: jobs
                .into_iter()
                .map(|job| records.view_job(room, job, &names, options))
                .collect(),
            chair_results: chair_results
                .into_iter()
                .map(|job| records.view_job(room, job, &names, options))
                .collect(),
            unread: unread
                .into_iter()
                .map(|job| records.view_job(room, job, &names, options))
                .collect(),
            merge_queue,
            quotas,
            leader,
            leader_issue,
            leader_usage,
            account_issues,
            local: local.map(LocalView::from),
            worker: worker.map(|status| WorkerView {
                running: status.running,
                queued: status.queued,
            }),
        })
    }
}

/// Saves external landings found in a read-only room view once the jobs lock is available.
pub fn reconcile_outside_landings(room: &Room, queue: &MergeQueueView) -> Result<()> {
    let all = [
        queue.landed_outside.as_slice(),
        queue.acknowledged_outside.as_slice(),
    ]
    .concat();
    Jobs::new(room).reconcile_outside(&all)?;
    merge_queue::reconcile_dead_outside(room, &all)
}

/// Read just the unread jobs, without loading room status, quota, or account state.
pub fn unread_jobs(room: &Room, options: &Options) -> Result<Vec<JobView>> {
    let records = Jobs::new(room);
    let unread = match options.mode {
        Mode::ReadOnly => records.snapshot(options.now)?.unread,
        Mode::Refresh => records.refresh_snapshot()?.1,
    };
    let names = Names::load();
    Ok(unread
        .into_iter()
        .map(|job| records.view_job(room, job, &names, options))
        .collect())
}

/// Every job of the room, newest first, read-only: no lock, no writes, no progress tails. A
/// seated or queued job whose runner is gone reads as failed, as in `RoomView::build`.
pub fn job_history(room: &Room, now: DateTime<Utc>) -> Result<Vec<JobView>> {
    job_history_limited(room, now, usize::MAX)
}

/// The newest `limit` jobs of the room, newest first, read-only, like `job_history`; only the
/// first `limit` records are projected.
pub fn job_history_limited(room: &Room, now: DateTime<Utc>, limit: usize) -> Result<Vec<JobView>> {
    let records = Jobs::new(room);
    let names = Names::load();
    let options = history_options(now);
    Ok(records
        .history_limited(now, limit)?
        .into_iter()
        .map(|job| records.view_job(room, job, &names, &options))
        .collect())
}

/// One job, read-only, projected like `job_history`.
pub fn job_view(room: &Room, id: &str, now: DateTime<Utc>) -> Result<JobView> {
    let records = Jobs::new(room);
    let job = records.projected(id, now)?;
    Ok(records.view_job(room, job, &Names::load(), &history_options(now)))
}

/// Every job of the selected job's exact session up to it, oldest first. A job with no session
/// (or an empty id) returns only itself. Read-only.
pub fn session_history(room: &Room, job_id: &str) -> Result<Vec<HistoryEntry>> {
    Jobs::new(room).session_history(room, job_id)
}

/// Every job of the selected job's exact session, later ones included, and their saved chat
/// threads. A job with no session (or an empty id) returns only itself. Read-only.
pub fn session_thread(room: &Room, job_id: &str) -> Result<SessionThread> {
    Jobs::new(room).session_thread(room, job_id)
}

/// The path of a job's file with this extension (`md` for the final reply, `log` for the raw
/// output). The id is checked; the file may not exist.
pub fn job_file(room: &Room, id: &str, extension: &str) -> Result<PathBuf> {
    Jobs::new(room).path(id, extension)
}

fn history_options(now: DateTime<Utc>) -> Options {
    Options {
        mode: Mode::ReadOnly,
        now,
        progress_bytes: 0,
    }
}

fn project_name(workspace: &Path) -> String {
    workspace
        .file_name()
        .unwrap_or(workspace.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// The room's profile view, or `None` when it has no profile; a failure is returned as text.
pub fn profile_view(room: &Room, mode: Mode) -> Option<Result<ProfileView, String>> {
    match profile_view_inner(room, mode) {
        Ok(profile) => profile.map(Ok),
        Err(error) => Some(Err(format!("{error:#}"))),
    }
}

fn profile_view_inner(room: &Room, mode: Mode) -> Result<Option<ProfileView>> {
    let path = room.path();
    let Some(profile) = leader::room_profile_of(path)? else {
        return Ok(None);
    };
    let difference = custom::compare(path, &profile, accounts::account_dir)?;
    if mode == Mode::Refresh {
        let _ = custom::record(path, &difference);
    }
    Ok(Some(ProfileView {
        name: profile.name,
        label: difference.label(),
        custom: difference.is_custom(),
        differs: difference
            .custom
            .iter()
            .map(custom::Setting::name)
            .collect(),
        leader_may_change: profile.leader_may_change,
        changed_by_leader: difference
            .leader
            .iter()
            .map(custom::Setting::name)
            .collect(),
    }))
}

/// The local model status in refresh mode and the background worker status.
pub fn runtime(
    room: &Room,
    agents: &[Instance],
    mode: Mode,
) -> (Option<LocalStatus>, Option<worker::Status>) {
    let local = (mode == Mode::Refresh)
        .then(|| local_status(room, agents))
        .flatten();
    (local, worker::status(room).ok())
}

fn local_status(room: &Room, agents: &[Instance]) -> Option<LocalStatus> {
    agents
        .iter()
        .any(|agent| agent.adapter() == Agent::Local && agent.installed(room))
        .then(|| Local::default().status(room).ok())
        .flatten()
}

/// The local model's readiness on its own, for a read-only reader that wants it anyway. It asks
/// the local helper (`ok`, `status`) and the server's `/slots`, so call it off the UI thread.
/// `None` when the room has no installed local agent.
pub fn local_view(room: &Room) -> Option<LocalView> {
    let settings = Settings::load(room.path()).ok()?;
    let agents = instances::all_or_skip(room, &settings, &mut Vec::new());
    local_status(room, &agents).map(LocalView::from)
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::process::{self, Command};

    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    use chrono::TimeDelta;
    #[cfg(unix)]
    use serde_json::Value;
    use serde_json::json;

    use super::*;
    use crate::jobs::Job;

    #[cfg(unix)]
    #[test]
    fn builds_room_views_in_both_modes() -> Result<()> {
        // Give both modes isolated config and caches without changing this test process's environment.
        let root = if let Some(root) = env::var_os("ROOMIA_VIEW_FIXTURE") {
            PathBuf::from(root)
        } else {
            let root = tempfile::tempdir()?;
            let output = Command::new(env::current_exe()?)
                .args(["--exact", "view::tests::builds_room_views_in_both_modes"])
                .env_clear()
                .env("ROOMIA_VIEW_FIXTURE", root.path())
                .env("HOME", root.path().join("home"))
                .env("XDG_STATE_HOME", root.path().join("state"))
                .env("PATH", root.path().join("bin"))
                .env("ROOMIA_LEADER", "cursor")
                .output()?;
            anyhow::ensure!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        };
        let workspace = root.join("project");
        fs::create_dir(&workspace)?;
        let alias = root.join("project-link");
        symlink(&workspace, &alias)?;
        let room_path = root.join("room");
        let jobs_dir = room_path.join("jobs");
        fs::create_dir_all(&jobs_dir)?;
        fs::write(room_path.join("sessions.json"), r#"{"codex":"session-1"}"#)?;
        fs::write(
            room_path.join("room.toml"),
            format!(
                "workspace = {:?}\n[room]\nchairs = 4\n[profile]\nname = \"fixture\"\n[posture]\nleader = \"codex\"\n",
                alias
            ),
        )?;
        fs::write(
            room_path.join("routing.toml"),
            "[review]\nadapter = \"codex\"\n",
        )?;
        let config = root.join("home/.config/roomia");
        fs::create_dir_all(config.join("profiles"))?;
        fs::write(
            config.join("names.json"),
            r#"{"codex":"primary","review":"reviewer"}"#,
        )?;
        fs::write(config.join("profiles/fixture.toml"), "[room]\nchairs = 2\n")?;
        let room = Room::open(room_path)?;

        let now = Utc::now();
        let started = now - TimeDelta::minutes(10);
        let finished = now - TimeDelta::minutes(5);
        let pid = process::id();
        for (id, status, chair) in [
            ("active", Status::Running, Some(1)),
            ("queued", Status::Queued, None),
            ("testing", Status::Merging, Some(2)),
            ("parked", Status::Blocked, Some(3)),
            ("dead", Status::Running, Some(4)),
        ] {
            let mut job = json!({
                "id": id, "status": status, "chair": chair, "agent": "codex", "account": "codex",
                "task": "Do the work\nMore detail", "started": started,
                "pid": if id == "dead" { u32::MAX } else { pid },
                "birth": crate::jobs::process_birth(pid),
            });
            if id == "active" {
                job["shell_deviations"] = json!({"count": 3, "commands": ["rm -rf target"]});
            }
            if id == "testing" {
                job["merge_started"] = json!(finished);
            }
            if id == "parked" {
                job["merge"] = json!({"state": "parked", "reason": "dirty checkout"});
                job["finished"] = json!(finished);
            }
            fs::write(
                jobs_dir.join(format!("{id}.json")),
                serde_json::to_vec(&job)?,
            )?;
            if cfg!(not(target_os = "linux")) && id != "dead" {
                fs::write(jobs_dir.join(format!("{id}.run")), b"")?;
            }
        }
        fs::write(
            jobs_dir.join("active.log"),
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"Working on it"}}"#,
        )?;
        let queue = crate::state::base_path()?.join("workspaces").join(format!(
            "{}.queue",
            crate::state::path_digest(&roomia_platform::fs::canonicalize(&workspace)?)
        ));
        fs::create_dir_all(&queue)?;
        fs::write(
            queue.join("01-testing.json"),
            serde_json::to_vec(&json!({
                "room": room.path(), "id": "testing", "pid": pid,
                "birth": crate::jobs::process_birth(pid), "state": "testing", "head": "candidate",
            }))?,
        )?;

        let mut options = Options {
            mode: Mode::ReadOnly,
            now,
            progress_bytes: 4096,
        };
        let view = RoomView::build(&room, &options)?;
        let job = |id| view.jobs.iter().find(|job| job.id == id).unwrap();
        assert_eq!(view.workspace, alias);
        assert_eq!(view.project, "project-link");
        assert_eq!(view.chairs, Chairs { total: 4, busy: 1 });
        assert_eq!(view.sessions["codex"], "session-1");
        assert_eq!(view.leader.as_ref().unwrap().account, "primary");
        assert_eq!(job("active").progress.as_deref(), Some("Working on it"));
        assert_eq!(job("active").task, "Do the work");
        assert_eq!(job("active").full_task, "Do the work\nMore detail");
        assert!(job("active").checkout.is_none());
        let found = job("active").shell_deviations.as_ref().unwrap();
        assert_eq!((found.count, found.commands.len()), (3, 1));
        assert_eq!(job("queued").shell_deviations, None);
        assert_eq!(job("active").account.as_deref(), Some("primary"));
        assert_eq!(job("queued").status, Status::Queued);
        assert_eq!(job("testing").elapsed(now), 300);
        assert_eq!(job("parked").status, Status::Blocked);
        assert!(job("dead").stale);
        assert_eq!(job("dead").status, Status::Failed);
        assert_eq!(
            view.unread
                .iter()
                .map(|job| job.id.as_str())
                .collect::<Vec<_>>(),
            ["dead", "parked"]
        );
        let profile = view.profile.as_ref().unwrap().as_ref().unwrap();
        assert!(profile.custom);
        assert!(profile.differs.iter().any(|name| name == "room.chairs"));
        let quota = view
            .quotas
            .iter()
            .find(|group| group.account == "primary")
            .unwrap();
        assert_eq!(quota.agents, ["primary", "reviewer"]);
        assert!(!room.path().join(custom::FILE).exists());

        let compact = json::status_fields(&view, true, now);
        let full = json::status_fields(&view, false, now);
        assert_eq!(compact["jobs"].as_array().unwrap().len(), 3);
        assert_eq!(full["jobs"].as_array().unwrap().len(), 5);
        assert_eq!(
            full["merge_queue"],
            json!({
                "length": 1, "testing": {"id": "testing", "room": room.path()},
                "parked": [{"id": "parked", "reason": "dirty checkout"}],
                "landed_outside_count": 0, "job_records": 5, "landed_outside_share": 0.0,
            })
        );
        let queue = view.merge_queue.as_ref().unwrap();
        assert_eq!(
            queue.entries,
            [QueuedMerge {
                id: "testing".into(),
                room: room.path().to_owned(),
                state: QueuedState::Testing,
                head: "candidate".into(),
                batch: false,
            }]
        );
        // The fixture workspace is not a Git checkout.
        assert_eq!(queue.branch, None);
        let serialized = serde_json::to_value(&view)?;
        assert_eq!(serialized["profile"]["Ok"]["name"], "fixture");
        assert!(serialized.get("chair_results").is_none());
        for job in serialized["jobs"].as_array().unwrap() {
            assert!(job.get("full_task").is_none());
            assert!(job.get("checkout").is_none());
        }

        let dead_path = jobs_dir.join("dead.json");
        let read_dead = || -> Result<Value> { Ok(serde_json::from_slice(&fs::read(&dead_path)?)?) };
        assert_eq!(read_dead()?["status"], "running");
        options.mode = Mode::Refresh;
        options.progress_bytes = 0;
        let refreshed = RoomView::build(&room, &options)?;
        assert_eq!(read_dead()?["status"], "failed");
        let finished: DateTime<Utc> = serde_json::from_value(read_dead()?["finished"].clone())?;
        assert!((now..=Utc::now()).contains(&finished));
        assert!(room.path().join(custom::FILE).is_file());
        assert!(
            refreshed
                .jobs
                .iter()
                .all(|job| !job.stale && job.progress.is_none())
        );
        assert_eq!(
            json::status_fields(&refreshed, false, now)["jobs"],
            full["jobs"]
        );
        Ok(())
    }

    #[test]
    fn chat_provenance_belongs_to_each_turn_and_keeps_the_task_separate() -> Result<()> {
        let root = crate::canonical_tempdir()?;
        let workspace = root.path().join("project");
        let path = workspace.join(".roomia");
        let jobs = path.join("jobs");
        fs::create_dir_all(&jobs)?;
        fs::write(path.join("sessions.json"), "{}")?;
        fs::write(
            path.join("room.toml"),
            format!("workspace = {workspace:?}\n[room]\nchairs = 2\n"),
        )?;
        let room = Room::open(&path)?;
        let now = Utc::now();
        for (id, started) in [("old", now - TimeDelta::minutes(1)), ("new", now)] {
            let mut record = json!({
                "id": id, "agent": "codex", "session": "same", "status": "done",
                "task": "café", "started": started, "pid": 0
            });
            if id == "new" {
                record["prompt_parts"] = json!([
                    {"name":"previous_session","author":"job","start":0,"end":4},
                    {"name":"task","author":"caller","start":4,"end":9},
                    {"name":"brief_goal","author":"caller","start":9,"end":20},
                    {"name":"call_options","author":"room","start":20,"end":32},
                    {"name":"worktree","author":"roomia","start":32,"end":50,"text":"private context"}
                ]);
            }
            fs::write(
                jobs.join(format!("{id}.json")),
                serde_json::to_vec(&record)?,
            )?;
        }
        let turns = session_history(&room, "new")?;
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].prompt_provenance(&room)?, None);
        assert_eq!(turns[1].task, "café");
        let parts = turns[1].prompt_provenance(&room)?.unwrap();
        let part = |name: &str, author: &str, bytes| PromptPartView {
            name: name.into(),
            author: author.into(),
            bytes,
        };
        assert_eq!(
            parts.caller,
            [part("task", "caller", 5), part("brief_goal", "caller", 11)]
        );
        assert_eq!(
            parts.additions,
            [
                part("previous_session", "job", 4),
                part("call_options", "room", 12),
                part("worktree", "roomia", 18),
            ]
        );
        Ok(())
    }

    #[test]
    fn job_history_lists_every_job_newest_first_without_writing() -> Result<()> {
        let root = crate::canonical_tempdir()?;
        let workspace = root.path().join("project");
        let room_path = workspace.join(".roomia");
        let jobs_dir = room_path.join("jobs");
        fs::create_dir_all(&jobs_dir)?;
        fs::write(room_path.join("sessions.json"), "{}")?;
        fs::write(
            room_path.join("room.toml"),
            format!("workspace = {workspace:?}\n[room]\nchairs = 2\n"),
        )?;
        let room = Room::open(&room_path)?;
        let now = Utc::now();
        let at = |minutes| now - TimeDelta::minutes(minutes);
        let records = [
            json!({
                "id": "old", "status": "done", "chair": 1, "agent": "codex",
                "account": "history-account", "model": "m1", "effort": "high", "estimate": 4.0,
                "task": "First line\nSecond line", "started": at(60), "finished": at(50),
                "pid": 0, "error": null,
                "quota_attempts": [{
                    "agent": "codex", "account": "history-account", "config_dir": null,
                    "model": "m1", "effort": "high", "started": at(60), "finished": at(50),
                    "before": {"at": at(61), "window": "5 h", "used": 10.0},
                    "after": {"at": at(50), "window": "5 h", "used": 14.5},
                }],
            }),
            json!({
                "id": "mid", "status": "limit_hit", "chair": null, "agent": "claude",
                "task": "Hit the limit", "started": at(30), "finished": at(29), "pid": 0,
                "error": "five-hour limit reached", "dismissed": at(20),
            }),
            json!({
                "id": "dead", "status": "running", "chair": 2, "agent": "claude",
                "task": "Runner is gone", "started": at(10), "pid": u32::MAX,
            }),
            json!({
                "id": "dead-b", "status": "queued", "agent": "claude",
                "task": "Same start, sorted by id", "started": at(10), "pid": u32::MAX,
            }),
        ];
        for record in &records {
            fs::write(
                jobs_dir.join(format!("{}.json", record["id"].as_str().unwrap())),
                serde_json::to_vec(record)?,
            )?;
        }
        fs::write(jobs_dir.join("old.md"), "Final reply")?;
        let before: Vec<_> = fs::read_dir(&jobs_dir)?
            .map(|entry| {
                let path = entry.unwrap().path();
                let bytes = fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect();

        let history = job_history(&room, now)?;
        let ids: Vec<_> = history.iter().map(|job| job.id.as_str()).collect();
        assert_eq!(ids, ["dead", "dead-b", "mid", "old"]);
        let old = &history[3];
        assert_eq!(old.full_task, "First line\nSecond line");
        assert_eq!(old.task, "First line");
        assert_eq!(old.finished, Some(at(50)));
        assert_eq!(old.estimate_minutes, Some(4.0));
        assert_eq!(old.effort, Some(Effort::High));
        assert_eq!(old.error, None);
        assert_eq!(
            old.quota_attempts,
            [QuotaAttemptView {
                account: "history-account".into(),
                model: Some("m1".into()),
                effort: Some(Effort::High),
                started: at(60),
                finished: Some(at(50)),
                five_hour: Some(UsageChange {
                    before: 10.0,
                    after: Some(14.5)
                }),
                weekly: None,
            }]
        );
        let mid = &history[2];
        assert_eq!(mid.status, Status::LimitHit);
        assert_eq!(mid.error.as_deref(), Some("five-hour limit reached"));
        // A dead runner reads as failed, as in the room view, while its file is left alone.
        assert_eq!(history[0].status, Status::Failed);
        assert!(history[0].stale);
        assert_eq!(history[1].status, Status::Failed);

        let one = job_view(&room, "mid", now)?;
        assert_eq!(&one, mid);
        assert!(job_view(&room, "../x", now).is_err());
        assert_eq!(job_file(&room, "old", "md")?, jobs_dir.join("old.md"));
        assert!(job_file(&room, "a/b", "md").is_err());

        let serialized = serde_json::to_value(old)?;
        assert!(serialized.get("error").is_none());
        assert!(serialized.get("quota_attempts").is_none());
        let after: Vec<_> = fs::read_dir(&jobs_dir)?
            .map(|entry| {
                let path = entry.unwrap().path();
                let bytes = fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect();
        let sorted = |mut files: Vec<(PathBuf, Vec<u8>)>| {
            files.sort();
            files
        };
        assert_eq!(sorted(after), sorted(before));
        Ok(())
    }

    #[test]
    fn job_history_limited_keeps_the_newest_prefix() -> Result<()> {
        let root = crate::canonical_tempdir()?;
        let workspace = root.path().join("project");
        let room_path = workspace.join(".roomia");
        let jobs_dir = room_path.join("jobs");
        fs::create_dir_all(&jobs_dir)?;
        fs::write(room_path.join("sessions.json"), "{}")?;
        fs::write(
            room_path.join("room.toml"),
            format!("workspace = {workspace:?}\n[room]\nchairs = 2\n"),
        )?;
        let room = Room::open(&room_path)?;
        let now = Utc::now();
        let at = |minutes| now - TimeDelta::minutes(minutes);
        for (id, minutes) in [("a", 40), ("b", 30), ("c", 20), ("d", 10)] {
            let record = json!({
                "id": id, "status": "done", "agent": "codex", "task": id,
                "started": at(minutes), "finished": at(minutes - 1), "pid": 0,
            });
            fs::write(
                jobs_dir.join(format!("{id}.json")),
                serde_json::to_vec(&record)?,
            )?;
        }
        let full = job_history(&room, now)?;
        let ids: Vec<_> = full.iter().map(|job| job.id.as_str()).collect();
        assert_eq!(ids, ["d", "c", "b", "a"]);
        for limit in 0..=5 {
            let limited = job_history_limited(&room, now, limit)?;
            assert_eq!(
                limited,
                full[..limit.min(full.len())].to_vec(),
                "limit {limit}"
            );
        }
        Ok(())
    }

    #[test]
    fn chair_results_keep_the_latest_finish_of_each_chair() -> Result<()> {
        let root = tempfile::tempdir()?;
        let workspace = root.path().join("project");
        let room_path = workspace.join(".roomia");
        let jobs_dir = room_path.join("jobs");
        fs::create_dir_all(&jobs_dir)?;
        fs::write(room_path.join("sessions.json"), "{}")?;
        fs::write(
            room_path.join("room.toml"),
            format!("workspace = {workspace:?}\n[room]\nchairs = 2\n"),
        )?;
        let room = Room::open(&room_path)?;
        let now = Utc::now();
        let at = |minutes| now - TimeDelta::minutes(minutes);
        let record = |id: &str, status: &str, chair: Option<usize>, started, finished| {
            json!({
                "id": id, "status": status, "chair": chair, "agent": "codex", "task": id,
                "started": started, "finished": finished, "pid": 0, "seen_at": at(1),
            })
        };
        let records = [
            // Started later but finished first: finish time decides.
            record("early-finish", "done", Some(1), at(40), Some(at(30))),
            record("late-finish", "failed", Some(1), at(50), Some(at(20))),
            record("other", "timeout", Some(2), at(30), Some(at(25))),
            record("loose", "done", None, at(10), Some(at(5))),
        ];
        for record in &records {
            fs::write(
                jobs_dir.join(format!("{}.json", record["id"].as_str().unwrap())),
                serde_json::to_vec(record)?,
            )?;
        }
        let records = Jobs::new(&room);
        let names = Names::load();
        let results: Vec<_> = records
            .snapshot(now)?
            .chair_results
            .into_iter()
            .map(|job| records.view_job(&room, job, &names, &history_options(now)))
            .map(|job| (job.chair, job.id))
            .collect();
        assert_eq!(
            results,
            [(Some(1), "late-finish".into()), (Some(2), "other".into())]
        );
        Ok(())
    }

    #[test]
    fn dismissed_latest_assignment_leaves_visible_and_chair_results() -> Result<()> {
        let root = tempfile::tempdir()?;
        let workspace = root.path().join("project");
        let room_path = workspace.join(".roomia");
        let jobs_dir = room_path.join("jobs");
        fs::create_dir_all(&jobs_dir)?;
        fs::write(room_path.join("sessions.json"), "{}")?;
        fs::write(
            room_path.join("room.toml"),
            format!("workspace = {workspace:?}\n[room]\nchairs = 1\n"),
        )?;
        let room = Room::open(&room_path)?;
        let now = Utc::now();
        let at = |minutes| now - TimeDelta::minutes(minutes);
        let records = [
            // Started earlier but finished last: the chair's latest result.
            json!({
                "id": "later", "status": "done", "chair": 1, "agent": "codex",
                "task": "later", "started": at(45), "finished": at(10), "pid": 0,
                "seen_at": at(1),
            }),
            // The chair's latest assignment, finished and dismissed: no card, no line.
            json!({
                "id": "dismissed", "status": "failed", "chair": 1, "agent": "codex",
                "task": "dismissed", "started": at(30), "finished": at(20),
                "dismissed": at(5), "pid": 0, "seen_at": at(1),
            }),
        ];
        for record in &records {
            fs::write(
                jobs_dir.join(format!("{}.json", record["id"].as_str().unwrap())),
                serde_json::to_vec(record)?,
            )?;
        }

        let records = Jobs::new(&room);
        let names = Names::load();
        let ids = |jobs: Vec<Job>| -> Result<Vec<String>> {
            jobs.into_iter()
                .map(|job| records.view_job(&room, job, &names, &history_options(now)))
                .map(|job| Ok(job.id))
                .collect()
        };
        let snapshot = records.snapshot(now)?;
        assert!(!ids(snapshot.visible)?.contains(&"dismissed".into()));
        assert_eq!(ids(snapshot.chair_results)?, ["later"]);
        Ok(())
    }

    #[test]
    fn dismissed_latest_chair_result_does_not_restore_an_older_card() -> Result<()> {
        let root = tempfile::tempdir()?;
        let workspace = root.path().join("project");
        let room_path = workspace.join(".roomia");
        let jobs_dir = room_path.join("jobs");
        fs::create_dir_all(&jobs_dir)?;
        fs::write(room_path.join("sessions.json"), "{}")?;
        fs::write(
            room_path.join("room.toml"),
            format!("workspace = {workspace:?}\n[room]\nchairs = 1\n"),
        )?;
        let room = Room::open(&room_path)?;
        let now = Utc::now();
        let at = |minutes| now - TimeDelta::minutes(minutes);
        let records = [
            json!({
                "id": "older", "status": "done", "chair": 1, "agent": "codex",
                "task": "older", "started": at(30), "finished": at(20), "pid": 0,
                "seen_at": at(1),
            }),
            json!({
                "id": "dismissed-latest", "status": "failed", "chair": 1, "agent": "codex",
                "task": "dismissed-latest", "started": at(15), "finished": at(10),
                "dismissed": at(5), "pid": 0, "seen_at": at(1),
            }),
        ];
        for record in &records {
            fs::write(
                jobs_dir.join(format!("{}.json", record["id"].as_str().unwrap())),
                serde_json::to_vec(record)?,
            )?;
        }

        assert!(Jobs::new(&room).snapshot(now)?.chair_results.is_empty());
        Ok(())
    }
}

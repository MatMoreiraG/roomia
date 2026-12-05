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
    accounts,
    adapter::Effort,
    adapters::local::{Local, LocalStatus},
    call_policy::RoomPolicy,
    instances::{self, Agent, Instance},
    jobs::{Jobs, Status},
    merge_queue,
    names::Names,
    posture::Rules,
    profile::{custom, leader},
    quota::Quota,
    room::Room,
    route::Settings,
    trust, worker,
};

mod index;
pub mod json;
mod watch;

pub use crate::merge_queue::{MergeQueueView, ParkedMerge, QueueHead};
pub use index::{RoomEntry, RoomsIndex, RunningLeader};
pub use watch::{WatchSet, index_watch_paths, watch_paths};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Mode {
    /// Use disk state without writing, starting child processes or opening sockets.
    ReadOnly,
    /// Reconcile state and run the usual live probes.
    Refresh,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Options {
    pub mode: Mode,
    /// Time for read-only job projection and quota readings. Refresh records live job events.
    pub now: DateTime<Utc>,
    /// Maximum number of bytes to read from each running job's log. Zero skips progress.
    pub progress_bytes: usize,
}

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
    pub unread: Vec<JobView>,
    pub merge_queue: Result<MergeQueueView, String>,
    pub quotas: Vec<AccountQuota>,
    pub leader: Option<LeaderView>,
    pub leader_issue: Option<String>,
    /// Accounts and instances a read-only view left out because they could not be resolved
    /// (for example, a config folder that is gone). Always empty in refresh mode, which fails
    /// instead.
    pub account_issues: Vec<AccountIssue>,
    pub local: Option<LocalView>,
    pub worker: Option<WorkerView>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AccountIssue {
    /// The account or instance, as the user named it.
    pub account: String,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Chairs {
    pub total: usize,
    pub busy: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct JobView {
    pub id: String,
    pub chair: Option<usize>,
    pub label: String,
    pub agent: String,
    pub account: Option<String>,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub role: Option<String>,
    pub status: Status,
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
    /// The projected status differs from the record on disk.
    pub stale: bool,
    pub progress: Option<String>,
}

impl JobView {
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

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ProfileView {
    pub name: String,
    pub label: String,
    pub custom: bool,
    pub differs: Vec<String>,
    pub leader_may_change: Vec<String>,
    pub changed_by_leader: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AccountQuota {
    pub account: String,
    pub agents: Vec<String>,
    #[serde(skip)]
    pub adapter: crate::instances::Agent,
    #[serde(serialize_with = "json::quota_ser")]
    pub quota: Quota,
}

impl AccountQuota {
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
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LeaderView {
    pub account: String,
    pub adapter: String,
    pub source: LeaderSource,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub enum LeaderSource {
    Configured,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LocalView {
    pub ready: bool,
    pub reason: String,
    pub busy: bool,
    pub slots_processing: Option<bool>,
    pub server_online: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WorkerView {
    pub running: bool,
    pub queued: usize,
}

impl RoomView {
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
        let (jobs, unread, parked) = match mode {
            Mode::ReadOnly => {
                let snapshot = records.snapshot(now)?;
                (snapshot.visible, snapshot.unread, Some(snapshot.parked))
            }
            Mode::Refresh => {
                let (jobs, unread) = records.refresh_snapshot()?;
                (jobs, unread, None)
            }
        };
        let (local, worker) = runtime(room, &agents, mode);
        let sessions = room.sessions()?;
        let seats = RoomPolicy::load(path)?.chairs;
        let profile = profile_view(room, mode);
        let merge_queue =
            merge_queue::snapshot_with_parked(room, parked).map_err(|error| format!("{error:#}"));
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
        let busy = jobs.iter().filter(|job| job.has_seat()).count();
        let project = project_name(&workspace);
        Ok(Self {
            room: path.to_owned(),
            workspace,
            project,
            trusted: trust::is_trusted(room)?,
            installed_agents,
            sessions,
            chairs: Chairs { total: seats, busy },
            profile,
            jobs: jobs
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
            account_issues,
            local: local.map(|status| LocalView {
                ready: status.ready,
                reason: status.reason,
                busy: status.busy.is_busy(),
                slots_processing: status.busy.slots_processing,
                server_online: status.server_online,
            }),
            worker: worker.map(|status| WorkerView {
                running: status.running,
                queued: status.queued,
            }),
        })
    }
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

fn project_name(workspace: &Path) -> String {
    workspace
        .file_name()
        .unwrap_or(workspace.as_os_str())
        .to_string_lossy()
        .into_owned()
}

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

pub fn runtime(
    room: &Room,
    agents: &[Instance],
    mode: Mode,
) -> (Option<LocalStatus>, Option<worker::Status>) {
    let local = (mode == Mode::Refresh
        && agents
            .iter()
            .any(|agent| agent.adapter() == Agent::Local && agent.installed(room)))
    .then(|| Local::default().status(room).ok())
    .flatten();
    (local, worker::status(room).ok())
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::symlink,
        process::{self, Command},
    };

    use chrono::TimeDelta;
    use serde_json::{Value, json};

    use super::*;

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
            crate::state::path_digest(&workspace.canonicalize()?)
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
            })
        );
        let serialized = serde_json::to_value(&view)?;
        assert_eq!(serialized["profile"]["Ok"]["name"], "fixture");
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
}

//! The app's reads of roomia state. Each one is a plain blocking function: the views run them on
//! background threads, never on the UI thread. They use core's read-only paths only, so they never
//! write to a room or the registry. The one process they run is the local model's readiness check
//! (`view::local_view`), which only reads the power, lid and temperature state.

use std::{
    cell::Cell,
    fs::File,
    io::Read,
    path::Path,
    time::{Duration, Instant, SystemTime},
};

use chrono::{DateTime, Utc};
use roomia_core::{
    accounts, leaders,
    names::Names,
    room::Room,
    view::{self, Mode, Options, RoomEntry, RoomView, RoomsIndex},
};

use super::{
    existing, leader,
    leader_status::LeaderStatus,
    plans::{JobFacts, PlanSummary, TaskState},
    room::RoomDetails,
    settings::RoomRead,
};

/// A plan with no running or queued task and no activity for this long is no longer current.
const PLAN_STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// Read the rooms index and measure how long it took.
pub fn rooms(include_temporary: bool) -> (Result<Vec<RoomEntry>, String>, Duration) {
    let start = Instant::now();
    let rooms = RoomsIndex::read_with_temporary(include_temporary)
        .map(|index| index.rooms)
        .map_err(|error| format!("could not read the rooms registry: {error:#}"));
    (rooms, start.elapsed())
}

/// One room's details from a read-only `RoomView`, with the leaders that run for it outside this
/// window (`own` are the shells of this window's leader terminals).
pub fn room(path: &Path, own: &[u32], settings: RoomRead) -> Result<RoomDetails, String> {
    if !path.exists() {
        return Err(format!(
            "The room folder {} no longer exists.",
            path.display()
        ));
    }
    let room = Room::open(path).map_err(|error| format!("{error:#}"))?;
    let now = Utc::now();
    let options = Options {
        mode: Mode::ReadOnly,
        now,
        progress_bytes: settings.progress_bytes,
    };
    let mut view = RoomView::build(&room, &options).map_err(|error| format!("{error:#}"))?;
    // A read-only view leaves this empty; the quota card shows the local agent from it.
    view.local = view::local_view(&room);
    let mut details = RoomDetails::from_view(&view, now, settings.near_cap_points);
    details.plan = latest_plan(&room, now);
    // Registered accounts come from the accounts file only; none of their folders is opened.
    let names = Names::load();
    let registered: Vec<(String, String)> = accounts::all()
        .into_iter()
        .map(|account| (names.show(&account.name).to_owned(), account.service))
        .collect();
    details.lead_choices =
        leader::lead_choices(&details.leader, &view.installed_agents, &registered);
    let routing = roomia_core::route::Settings::load(&view.room)
        .map_err(|error| format!("could not read leader model settings: {error:#}"))?;
    for choice in &mut details.lead_choices {
        choice.model = routing
            .model(&choice.account)
            .or_else(|| routing.model(&choice.program))
            .map(str::to_owned);
    }
    if let Ok(dir) = leaders::directory() {
        details.existing = existing::read(&dir, &view.room, &existing::own_processes(own));
        if details.existing.is_empty() {
            details.last_session = leaders::last_session(&dir, &view.room);
        }
    }
    Ok(details)
}

/// The newest saved plan, with each dispatched task's job read on its own (no full history).
fn latest_plan(room: &Room, now: DateTime<Utc>) -> Result<Option<PlanSummary>, String> {
    let plans = view::saved_plans(room).map_err(|error| format!("{error:#}"))?;
    let Some(plan) = plans.first() else {
        return Ok(None);
    };
    // The plan file's time is the fallback; a job's latest timestamp is newer activity.
    let activity = Cell::new(plan_file_time(room, &plan.id).unwrap_or(plan.created));
    let job = |id: &str| {
        let job = view::job_view(room, id, now).ok()?;
        let at = job.finished.unwrap_or(job.started);
        activity.set(activity.get().max(at));
        Some(JobFacts::of(&job))
    };
    let summary = PlanSummary::build(plan, job);
    if is_stale(&summary, activity.get(), now) {
        return Ok(None);
    }
    Ok(Some(summary))
}

/// The modification time of a saved plan file, or `None` when it cannot be read.
fn plan_file_time(room: &Room, id: &str) -> Option<DateTime<Utc>> {
    let path = room.path().join("plans").join(format!("{id}.json"));
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.into())
}

/// A plan is stale when no task is running or queued and its last activity is over a day old.
fn is_stale(plan: &PlanSummary, last_activity: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    let active = plan
        .tasks
        .iter()
        .any(|task| matches!(task.state, TaskState::Running | TaskState::Queued));
    if active {
        return false;
    }
    now.signed_duration_since(last_activity)
        .to_std()
        .is_ok_and(|age| age >= PLAN_STALE_AFTER)
}

/// Read the same file whose modification time we checked, even if a hook replaces its path.
pub fn leader_status(path: &Path, started: SystemTime) -> Option<LeaderStatus> {
    let mut file = File::open(path).ok()?;
    if file.metadata().ok()?.modified().ok()? < started {
        return None;
    }
    let mut json = Vec::new();
    file.read_to_end(&mut json).ok()?;
    LeaderStatus::parse(&json)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, fs, path::PathBuf};

    use roomia_core::jobs::Status;

    use super::*;
    use crate::state::plans::tests::{facts, plan, task};

    #[test]
    fn an_old_quiet_plan_is_stale() {
        let now = Utc::now();
        let two_days_ago = now - chrono::Duration::days(2);
        let quiet = PlanSummary::build(&plan("p1", vec![task(1, Some("j"))]), |_| {
            Some(facts(Status::Done))
        });
        assert!(is_stale(&quiet, two_days_ago, now));

        let running = PlanSummary::build(&plan("p2", vec![task(1, Some("j"))]), |_| {
            Some(facts(Status::Running))
        });
        assert!(!is_stale(&running, two_days_ago, now));

        let queued = PlanSummary::build(&plan("p3", vec![task(1, None)]), |_| None);
        assert!(!is_stale(&queued, two_days_ago, now));

        assert!(!is_stale(&quiet, now - chrono::Duration::hours(1), now));
    }

    #[test]
    fn leader_status_waits_for_a_record_from_this_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.json");
        let started = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        assert_eq!(leader_status(&path, started), None);
        fs::write(&path, b"").unwrap();
        assert_eq!(leader_status(&path, started), None);
        fs::write(&path, br#"{"model":{"display_name":"Opus"}}"#).unwrap();
        File::open(&path)
            .unwrap()
            .set_modified(started - Duration::from_secs(1))
            .unwrap();
        assert_eq!(leader_status(&path, started), None);
        File::open(&path)
            .unwrap()
            .set_modified(started + Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            leader_status(&path, started).unwrap().model.as_deref(),
            Some("Opus")
        );
    }

    /// Every file and folder under `root` with its size, modification time and bytes.
    fn tree(root: &Path) -> BTreeMap<PathBuf, (u64, SystemTime, Vec<u8>)> {
        let mut found = BTreeMap::new();
        let mut stack = vec![root.to_owned()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = fs::symlink_metadata(&path).unwrap();
                let bytes = if meta.is_file() {
                    fs::read(&path).unwrap()
                } else {
                    stack.push(path.clone());
                    Vec::new()
                };
                found.insert(path, (meta.len(), meta.modified().unwrap(), bytes));
            }
        }
        found
    }

    /// Reruns one test of this binary with a private home, config, state and cache, so it reads no
    /// user files and its environment changes do not reach other tests.
    fn isolated(test: &str, dir: &Path) -> bool {
        if std::env::var_os("ROOMIA_APP_ISOLATED").is_some() {
            return false;
        }
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env_clear()
            .env("ROOMIA_APP_ISOLATED", "1")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("PATH", dir.join("bin"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    #[test]
    fn reading_a_room_leaves_its_folder_untouched() {
        let dir = tempfile::tempdir().unwrap();
        if isolated(
            "state::read::tests::reading_a_room_leaves_its_folder_untouched",
            dir.path(),
        ) {
            return;
        }
        let room = dir.path().join("project/.roomia");
        let jobs = room.join("jobs");
        fs::create_dir_all(&jobs).unwrap();
        fs::write(room.join("sessions.json"), "{}").unwrap();
        let workspace = dir.path().join("project");
        fs::write(
            room.join("room.toml"),
            format!(
                "workspace = {workspace:?}\n[room]\nchairs = 2\n[posture]\nleader = \"codex\"\n"
            ),
        )
        .unwrap();
        // A job record whose runner is gone: a refreshing read would mark it failed.
        fs::write(
            jobs.join("j1.json"),
            r#"{"id":"j1","status":"running","chair":1,"agent":"codex","task":"Fix it",
                "started":"2026-12-01T10:00:00Z","pid":4294967295}"#,
        )
        .unwrap();
        // The private home holds the registry and caches; it must stay as it is too.
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let before = (tree(dir.path()), tree(&home));

        let details = room_details_or_panic(&room);
        assert_eq!(details.name, "project");
        assert_eq!(details.chairs_total, 2);
        assert_eq!(
            details.leader,
            super::super::room::Leader::Configured {
                account: "codex".into(),
                program: "codex".into()
            }
        );
        // The read projects the dead runner's job as failed, so it is not unfinished, while its
        // file still says running (the tree comparison below).
        assert!(details.jobs.is_empty());
        assert_eq!(details.chairs_busy, 0);
        assert_eq!(details.unread, 1);
        let (entries, _) = rooms(false);
        assert!(entries.is_ok());
        assert_eq!((tree(dir.path()), tree(&home)), before);
    }

    fn room_details_or_panic(path: &Path) -> RoomDetails {
        match room(path, &[], RoomRead::default()) {
            Ok(details) => details,
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    fn a_missing_folder_is_reported_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone/.roomia");
        let error = room(&gone, &[], RoomRead::default()).unwrap_err();
        assert!(error.contains("no longer exists"), "{error}");
        assert!(!dir.path().join("gone").exists());
    }

    #[test]
    fn saved_session_launch_uses_the_original_folder_and_codex_picker() {
        let temp = tempfile::tempdir().unwrap();
        if isolated(
            "state::read::tests::saved_session_launch_uses_the_original_folder_and_codex_picker",
            temp.path(),
        ) {
            return;
        }
        let project = temp.path().join("project");
        let original = temp.path().join("other folder");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&original).unwrap();
        let fixture = Room::init_with_workspace(project.join(".roomia"), Some(&project)).unwrap();
        let dir = leaders::directory().unwrap();
        let record = leaders::Record {
            room: fixture.path().to_owned(),
            account: "codex".into(),
            program: "codex".into(),
            pid: 0,
            birth: None,
            wrapper: 0,
            run: leaders::new_run_id(),
            session: None,
            transcript: None,
            workspace: original.clone(),
            started: Utc::now(),
            resumed: None,
            fork: false,
        };
        leaders::remember_start(&dir, &record, None).unwrap();
        let saved = room_details_or_panic(fixture.path()).last_session.unwrap();
        let fake = temp.path().join("roomia");
        let launch = leader::Launch::resume_last(fake.clone(), &saved).unwrap();
        assert_eq!(launch.roomia, fake);
        assert_eq!(launch.room, fixture.path());
        assert_eq!(launch.account, "codex");
        assert_eq!(launch.args, ["--resume"]);
        assert_eq!(launch.workspace, original);
        fs::remove_dir(&original).unwrap();
        let error = leader::Launch::resume_last(fake, &saved).unwrap_err();
        assert!(error.to_string().contains("starting folder"));
    }
}

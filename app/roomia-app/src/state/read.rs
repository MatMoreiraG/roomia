//! The app's reads of roomia state. Each one is a plain blocking function: the views run them on
//! background threads, never on the UI thread. Room refresh also saves any parked jobs whose
//! work has reached the target branch outside the queue.

use std::{
    fs::File,
    io::Read,
    path::Path,
    time::{Duration, Instant, SystemTime},
};

use chrono::Utc;
use roomia_core::{
    accounts, leaders,
    names::Names,
    room::Room,
    view::{self, Mode, Options, RoomEntry, RoomView, RoomsIndex},
};

use super::{existing, leader, leader_status::LeaderStatus, room::RoomDetails, settings::RoomRead};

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
    if let Ok(queue) = &view.merge_queue
        && let Err(error) = view::reconcile_outside_landings(&room, queue)
    {
        eprintln!("could not record landings outside the merge queue: {error:#}");
    }
    // A read-only view leaves this empty; the quota card shows the local agent from it.
    view.local = view::local_view(&room);
    let mut details = RoomDetails::from_view(&view, now, settings.near_cap_points);
    if let Ok(costs) = room.cost_history() {
        let free = super::free_tokens::free_names(&view.quotas);
        details.free_tokens = super::free_tokens::by_agent(&costs, &free);
    }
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
    let call_defaults = roomia_core::settings::SettingsFile::load_default()
        .map(|file| file.settings().call_defaults.clone())
        .unwrap_or_default();
    for choice in &mut details.lead_choices {
        choice.model = routing
            .default_model(&choice.account, &call_defaults)
            .or_else(|| routing.default_model(&choice.program, &call_defaults))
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

    use super::*;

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

    /// This process's start time (`/proc/self/stat` field 22), as core records a runner's birth.
    fn own_birth() -> u64 {
        let stat = fs::read_to_string("/proc/self/stat").unwrap();
        let fields: Vec<&str> = stat
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .collect();
        fields[19].parse().unwrap()
    }

    /// Issue 108: a job in `merging`, under test at the head of the workspace queue, with a second
    /// one waiting behind it, as the merge queue writes them. The card must name them.
    #[test]
    fn a_merging_job_shows_on_the_merge_queue_card() {
        let dir = tempfile::tempdir().unwrap();
        if isolated(
            "state::read::tests::a_merging_job_shows_on_the_merge_queue_card",
            dir.path(),
        ) {
            return;
        }
        let workspace = dir.path().join("project");
        let room_path = workspace.join(".roomia");
        let jobs = room_path.join("jobs");
        fs::create_dir_all(&jobs).unwrap();
        fs::write(room_path.join("sessions.json"), "{}").unwrap();
        fs::write(
            room_path.join("room.toml"),
            format!("workspace = {workspace:?}\n[room]\nchairs = 2\n"),
        )
        .unwrap();
        let room = Room::open(&room_path).unwrap();
        let (pid, birth) = (std::process::id(), own_birth());
        let started = Utc::now() - chrono::Duration::minutes(10);
        let merging = Utc::now() - chrono::Duration::minutes(2);
        for (id, title) in [("m1", "Fix the panel"), ("m2", "Tidy the board")] {
            let record = serde_json::json!({
                "id": id, "status": "merging", "chair": null, "vacated_chairs": {"1": started},
                "agent": "codex", "account": "codex", "model": "gpt-9", "task": title,
                "started": started, "merge_started": merging, "pid": pid, "birth": birth,
            });
            fs::write(
                jobs.join(format!("{id}.json")),
                serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
        }
        // The queue folder of the room's workspace, as the merge queue names it.
        let queue = view::watch_paths(&room)
            .dirs
            .into_iter()
            .find(|dir| dir.extension().is_some_and(|ext| ext == "queue"))
            .unwrap();
        fs::create_dir_all(&queue).unwrap();
        for (seq, id, state) in [(1, "m1", "testing"), (2, "m2", "queued")] {
            let entry = serde_json::json!({
                "room": room.path(), "id": id, "pid": pid, "birth": birth, "state": state,
                "head": "0123456789abcdef0123456789abcdef01234567",
            });
            fs::write(
                queue.join(format!("{seq:020}-digest-{id}.json")),
                serde_json::to_vec(&entry).unwrap(),
            )
            .unwrap();
        }

        let details = room_details_or_panic(room.path());
        let merge = &details.merge;
        assert_eq!(merge.error, None);
        assert_ne!(merge.line(), "empty", "{merge:?}");
        assert_eq!(merge.head().map(|entry| entry.id.as_str()), Some("m1"));
        assert_eq!(merge.waiting(), 1);
    }

    /// Issue 108, the input that hid the job: `roomia merge retry` of a job blocked in its chair
    /// (by the check gate) put it back in `merging` still holding chair 1, and a later job used
    /// chair 1 and left it. Core's visible list then dropped the merging job, so the card had
    /// nothing of this room to name (seen live on job sxveh, 2026-12-07).
    #[test]
    fn a_retried_merge_that_kept_its_chair_shows_on_the_card() {
        let dir = tempfile::tempdir().unwrap();
        if isolated(
            "state::read::tests::a_retried_merge_that_kept_its_chair_shows_on_the_card",
            dir.path(),
        ) {
            return;
        }
        let workspace = dir.path().join("project");
        let room_path = workspace.join(".roomia");
        let jobs = room_path.join("jobs");
        fs::create_dir_all(&jobs).unwrap();
        fs::write(room_path.join("sessions.json"), "{}").unwrap();
        fs::write(
            room_path.join("room.toml"),
            format!("workspace = {workspace:?}\n[room]\nchairs = 2\n"),
        )
        .unwrap();
        let room = Room::open(&room_path).unwrap();
        let (pid, birth) = (std::process::id(), own_birth());
        let at = |minutes| Utc::now() - chrono::Duration::minutes(minutes);
        let records = [
            serde_json::json!({
                "id": "retry", "status": "merging", "chair": 1, "agent": "codex",
                "account": "codex", "task": "Fix the panel", "started": at(20),
                "merge_started": at(2), "pid": pid, "birth": birth,
            }),
            serde_json::json!({
                "id": "later", "status": "done", "chair": null, "vacated_chairs": {"1": at(10)},
                "agent": "codex", "task": "Later job", "started": at(9), "finished": at(5),
                "pid": 0,
            }),
        ];
        for record in &records {
            fs::write(
                jobs.join(format!("{}.json", record["id"].as_str().unwrap())),
                serde_json::to_vec(record).unwrap(),
            )
            .unwrap();
        }
        let queue = view::watch_paths(&room)
            .dirs
            .into_iter()
            .find(|dir| dir.extension().is_some_and(|ext| ext == "queue"))
            .unwrap();
        fs::create_dir_all(&queue).unwrap();
        let entry = serde_json::json!({
            "room": room.path(), "id": "retry", "pid": pid, "birth": birth, "state": "testing",
            "head": "0123456789abcdef0123456789abcdef01234567",
        });
        fs::write(
            queue.join(format!("{:020}-digest-retry.json", 7)),
            serde_json::to_vec(&entry).unwrap(),
        )
        .unwrap();

        let details = room_details_or_panic(room.path());
        let merge = &details.merge;
        assert_eq!(
            merge.head().map(|entry| entry.title.as_str()),
            Some("Fix the panel"),
            "{merge:?}"
        );
        assert_eq!(merge.other_rooms, 0, "{merge:?}");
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

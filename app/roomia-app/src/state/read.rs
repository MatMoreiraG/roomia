//! The app's reads of roomia state. Each one is a plain blocking function: the views run them on
//! background threads, never on the UI thread. Room refresh also saves any parked jobs whose
//! work has reached the target branch outside the queue.

use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use chrono::Utc;
use roomia_core::{
    accounts, leaders,
    names::Names,
    registry::RoomPaths,
    room::Room,
    view::{self, Mode, Options, RoomEntry, RoomView, RoomsIndex},
};

use super::{
    existing, leader,
    leader_status::LeaderStatus,
    reload::{LastRead, Signals},
    room::RoomDetails,
    settings::RoomRead,
};

/// Read the rooms index and measure how long it took.
pub fn rooms(include_temporary: bool) -> (Result<Vec<RoomEntry>, String>, Duration) {
    rooms_with_paths(include_temporary, &RoomPaths::read())
}

pub fn rooms_with_paths(
    include_temporary: bool,
    paths: &RoomPaths,
) -> (Result<Vec<RoomEntry>, String>, Duration) {
    let start = Instant::now();
    let rooms = RoomsIndex::read_located(include_temporary, paths)
        .map(|index| index.rooms)
        .map_err(|error| format!("could not read the rooms registry: {error:#}"));
    (rooms, start.elapsed())
}

/// One room's details from a read-only `RoomView`, with the leaders that run for it outside this
/// window (`own` are the shells of this window's leader terminals).
pub fn room(path: &Path, own: &[u32], settings: RoomRead) -> Result<RoomDetails, String> {
    room_inner(path, own, settings, true)
}

/// Strictly read-only room read for headless snapshots: never reconciles landings or writes to
/// the room.
#[cfg(feature = "snapshots")]
pub fn room_readonly(path: &Path, settings: RoomRead) -> Result<RoomDetails, String> {
    room_inner(path, &[], settings, false)
}

fn room_inner(
    path: &Path,
    own: &[u32],
    settings: RoomRead,
    reconcile_landings: bool,
) -> Result<RoomDetails, String> {
    let paths = RoomPaths::read();
    let (room, moved) = open_room_with_location(path, &paths)?;
    let now = Utc::now();
    let options = Options {
        mode: Mode::ReadOnly,
        now,
        progress_bytes: settings.progress_bytes,
    };
    let mut view = RoomView::build(&room, &options).map_err(|error| format!("{error:#}"))?;
    if reconcile_landings
        && !moved
        && let Ok(queue) = &view.merge_queue
        && let Err(error) = view::reconcile_outside_landings(&room, queue)
    {
        eprintln!("could not record landings outside the merge queue: {error:#}");
    }
    // A read-only view leaves this empty; the quota card shows the local agent from it.
    view.local = view::local_view(&room);
    let mut details = RoomDetails::from_view(&view, now);
    details.leader_view = std::fs::read_to_string(view.room.join("room.toml"))
        .ok()
        .and_then(|text| roomia_core::settings::room_leader_view(&text));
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
    let general = roomia_core::settings::SettingsFile::load_default()
        .map(|file| file.settings().clone())
        .unwrap_or_default();
    for choice in &mut details.lead_choices {
        choice.model = routing
            .default_model(&choice.account, &general)
            .or_else(|| routing.default_model(&choice.program, &general))
            .map(str::to_owned);
    }
    if let Ok(dir) = leaders::directory() {
        details.existing = existing::read(&dir, &view.room, &existing::own_processes(own), &paths);
        if details.existing.is_empty() {
            details.last_session = leaders::last_session_located(&dir, &view.room, &paths);
        }
    }
    Ok(details)
}

/// [`room`], or `None` when `last` shows that nothing it reads has changed. With the details comes
/// what the next call takes as `last`.
pub fn room_if_changed(
    path: &Path,
    own: &[u32],
    settings: RoomRead,
    last: Option<&LastRead>,
    now: Instant,
) -> Option<(Result<RoomDetails, String>, Option<LastRead>)> {
    if last.is_some_and(|last| last.still_holds(own, settings, now)) {
        return None;
    }
    let signals = watched(path).map(|paths| Signals::take(paths, own, settings));
    let details = room(path, own, settings);
    let last = match (&details, signals) {
        (Ok(details), Some(signals)) => Some(LastRead::new(signals, details, now)),
        _ => None,
    };
    Some((details, last))
}

/// The files and folders [`room`] takes its state from.
fn watched(path: &Path) -> Option<Vec<PathBuf>> {
    let room = open_room(path, &RoomPaths::read()).ok()?;
    let set = view::watch_paths(&room);
    let mut paths = [set.dirs, set.files, set.poll].concat();
    // Appended in place, which leaves the room folder's time as it was.
    paths.extend(["events.jsonl", "costs.log"].map(|name| room.path().join(name)));
    paths.extend(leaders::directory().ok());
    Some(paths)
}

/// Open a current selection, or follow its saved path if the directory moved between reads.
pub fn open_room(path: &Path, paths: &RoomPaths) -> Result<Room, String> {
    open_room_with_location(path, paths).map(|(room, _)| room)
}

fn open_room_with_location(path: &Path, paths: &RoomPaths) -> Result<(Room, bool), String> {
    let location = if path.join("sessions.json").is_file() {
        paths.current(path)
    } else {
        paths.saved(path).map_err(|error| format!("{error:#}"))?
    };
    if let Some(location) = location {
        return Room::open_located(&location)
            .map(|room| (room, location.moved()))
            .map_err(|error| format!("{error:#}"));
    }
    if !path.exists() {
        return Err(format!(
            "The room folder {} no longer exists.",
            path.display()
        ));
    }
    Room::open(path)
        .map(|room| (room, false))
        .map_err(|error| format!("{error:#}"))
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
    use std::{collections::BTreeMap, fs};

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
        // Windows sets a time only through a handle opened for writing.
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(started - Duration::from_secs(1))
            .unwrap();
        assert_eq!(leader_status(&path, started), None);
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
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
            .env("XDG_DATA_HOME", home.join(".local/share"))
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

    /// Links the real Git into the fixture's PATH (Unix links).
    #[cfg(unix)]
    fn isolated_rename(test: &str, dir: &Path) -> bool {
        if std::env::var_os("ROOMIA_APP_ISOLATED").is_some() {
            return false;
        }
        let path = std::env::var_os("PATH").unwrap();
        let git = std::env::split_paths(&path)
            .map(|path| path.join("git"))
            .find(|path| path.is_file())
            .expect("rename fixtures need Git to check the room marker");
        fs::create_dir(dir.join("bin")).unwrap();
        std::os::unix::fs::symlink(git.canonicalize().unwrap(), dir.join("bin/git")).unwrap();
        isolated(test, dir)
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

    /// This process's start time, as core records a runner's birth.
    fn own_birth() -> u64 {
        roomia_platform::process::birth(std::process::id()).unwrap()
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
        // A merging job keeps its chair until it is accepted, blocked, failed or dismissed.
        for (id, chair, title, phase) in [
            ("m1", 1, "Fix the panel", "testing crates/x"),
            ("m2", 2, "Tidy the board", "queued behind m1"),
        ] {
            let record = serde_json::json!({
                "id": id, "status": "merging", "chair": chair, "phase": phase,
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
        assert!(merge.has_items(), "{merge:?}");
        assert_eq!(merge.head().map(|entry| entry.id.as_str()), Some("m1"));
        assert_eq!(merge.waiting(), 1);
        let phases: Vec<_> = merge
            .entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry.phase.as_deref()))
            .collect();
        assert_eq!(
            phases,
            [
                ("m1", Some("testing crates/x")),
                ("m2", Some("queued behind m1"))
            ]
        );
        // Both chairs are held by their merging job, with its agent and phase text.
        let chairs: Vec<_> = details
            .chairs
            .iter()
            .map(|chair| {
                let job = chair.job.as_ref().unwrap();
                (
                    chair.number,
                    job.id.as_str(),
                    job.agent.as_str(),
                    job.state_text(),
                )
            })
            .collect();
        assert_eq!(
            chairs,
            [
                (1, "m1", "codex", "testing"),
                (2, "m2", "codex", "queued behind m1")
            ]
        );
        assert_eq!(details.chairs_busy, 2);
    }

    /// Issue 108, the input that hid the job: `roomia merge retry` of a job blocked in its chair
    /// (by a failed check) put it back in `merging` still holding chair 1, and a later job used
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

    /// Issue 161: a retried merge holds no chair, so the card names it apart; a spend notice in
    /// the event log is not an unread job result.
    #[test]
    fn a_job_without_a_chair_and_spend_notices_stay_out_of_the_counts() {
        let dir = tempfile::tempdir().unwrap();
        if isolated(
            "state::read::tests::a_job_without_a_chair_and_spend_notices_stay_out_of_the_counts",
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
        let merging = Utc::now() - chrono::Duration::minutes(3);
        let record = serde_json::json!({
            "id": "gated", "status": "merging", "chair": null, "phase": "testing crates/x",
            "agent": "codex", "task": "Fix the panel", "started": merging,
            "merge_started": merging, "pid": std::process::id(), "birth": own_birth(),
        });
        fs::write(jobs.join("gated.json"), record.to_string()).unwrap();
        let rise = roomia_core::spend::Unexplained {
            account: "codex".into(),
            window: "5 h".into(),
            from: merging,
            to: Utc::now(),
            before: 1.0,
            after: 9.0,
        };
        let notices = roomia_core::events::spend(&[&rise], str::to_owned);
        let added = roomia_core::events::append(room.path(), notices).unwrap();
        assert_eq!(added.len(), 1);

        let details = room_details_or_panic(room.path());
        assert_eq!(details.chairs_busy, 0);
        assert_eq!(details.unread, 0);
    }

    fn room_details_or_panic(path: &Path) -> RoomDetails {
        match room(path, &[], RoomRead::default()) {
            Ok(details) => details,
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    fn an_untouched_room_is_not_read_twice() {
        let dir = tempfile::tempdir().unwrap();
        if isolated(
            "state::read::tests::an_untouched_room_is_not_read_twice",
            dir.path(),
        ) {
            return;
        }
        let room = Room::init(dir.path().join("project/.roomia")).unwrap();
        let (now, settings) = (Instant::now(), RoomRead::default());
        let read = |last: Option<&LastRead>| room_if_changed(room.path(), &[], settings, last, now);
        let (details, last) = read(None).unwrap();
        details.unwrap();
        let last = last.unwrap();
        assert!(read(Some(&last)).is_none());
        fs::write(room.path().join("board.md"), "a new board line\n").unwrap();
        assert!(read(Some(&last)).is_some());
    }

    #[test]
    fn a_missing_folder_is_reported_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone/.roomia");
        let error = room(&gone, &[], RoomRead::default()).unwrap_err();
        assert!(error.contains("no longer exists"), "{error}");
        assert!(!dir.path().join("gone").exists());
    }

    #[cfg(unix)]
    #[test]
    fn external_rename_keeps_the_room_and_its_app_state() {
        use crate::state::{job_read, panes, settings};

        let temp = tempfile::tempdir().unwrap();
        // Recorded paths are real paths (`/private/var` on macOS).
        let base = roomia_platform::fs::canonicalize(temp.path()).unwrap();
        if isolated_rename(
            "state::read::tests::external_rename_keeps_the_room_and_its_app_state",
            base.as_path(),
        ) {
            return;
        }
        let old_project = base.as_path().join("old-project");
        fs::create_dir(&old_project).unwrap();
        let fixture =
            Room::init_with_workspace(old_project.join(".roomia"), Some(&old_project)).unwrap();
        fixture.enroll().unwrap();
        let old = fixture.path().to_owned();
        let now = Utc::now();
        roomia_core::registry::register_room(&old, now).unwrap();
        fs::create_dir(old.join("jobs")).unwrap();
        fs::write(
            old.join("jobs/done1.json"),
            serde_json::json!({
                "id": "done1", "agent": "codex", "status": "done", "task": "Before rename",
                "started": now, "finished": now, "pid": 0,
            })
            .to_string(),
        )
        .unwrap();
        let state = leaders::directory().unwrap().parent().unwrap().to_owned();
        fs::write(state.join("app-last-room"), format!("{}\n", old.display())).unwrap();
        let mut settings = roomia_core::settings::Settings::default();
        settings.startup.room = "last".to_owned();
        let layout_path = state.join("layout.toml");
        let other = Room::init(base.as_path().join("other")).unwrap();
        let hidden = Room::init(base.as_path().join("hidden")).unwrap();
        let mut layout = panes::Layout::single(other.path().to_owned());
        assert!(layout.open(hidden.path().to_owned(), 1));
        assert!(layout.minimize(1));
        assert!(layout.open(old.clone(), 1));
        assert!(layout.focus_room(&old));
        layout.ratios = vec![0.65, 0.35];
        fs::write(&layout_path, toml::to_string(&layout).unwrap()).unwrap();

        let leaders_dir = leaders::directory().unwrap();
        let record = leaders::Record {
            room: old.clone(),
            account: "codex".into(),
            program: "codex".into(),
            pid: 0,
            birth: None,
            wrapper: 0,
            run: leaders::new_run_id(),
            session: Some("session-before-move".into()),
            transcript: None,
            workspace: old_project.clone(),
            started: now,
            resumed: None,
            fork: false,
            picked: false,
            room_id: None,
        };
        leaders::remember_start(&leaders_dir, &record, None).unwrap();
        let project = base.as_path().join("renamed-project");
        fs::rename(&old_project, &project).unwrap();
        let new = project.join(".roomia");
        let (entries, _) = rooms(false);
        let entries = entries.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].room, new);
        assert!(entries[0].exists);
        assert_eq!(entries[0].project.as_deref(), Some("renamed-project"));
        assert_eq!(entries[0].last_event, Some(now));
        assert_eq!(settings::startup_room(None, &settings), Some(new.clone()));
        let loaded = panes::load(&layout_path).unwrap();
        assert_eq!(loaded.panes[loaded.focused].room, new);
        assert_eq!(loaded.ratios, layout.ratios);
        assert_eq!(loaded.minimized, layout.minimized);
        let jobs = job_read::history(&old).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].title, "Before rename");
        let details = room_details_or_panic(&old);
        assert_eq!(details.workspace, project);
        let saved = details.last_session.unwrap();
        assert_eq!(saved.room, new);
        assert_eq!(saved.workspace, project);
        assert_eq!(saved.session, record.session);

        #[cfg(target_os = "linux")]
        {
            let mut child = std::process::Command::new("/bin/sleep")
                .arg("30")
                .env(leaders::RUN_VAR, &record.run)
                .spawn()
                .unwrap();
            let mut record = record;
            record.pid = child.id();
            record.birth = leaders::birth(record.pid);
            leaders::write(&leaders_dir, &record).unwrap();
            assert!(leaders::wait_started(
                record.pid,
                record.birth,
                &record.run,
                Duration::from_secs(1)
            ));
            let (entries, _) = rooms(false);
            let details = room_details_or_panic(&new);
            child.kill().unwrap();
            child.wait().unwrap();
            let entries = entries.unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].leaders[0].pid, record.pid);
            assert_eq!(details.existing[0].record.room, new);
            assert_eq!(details.existing[0].record.workspace, project);
            assert!(details.last_session.is_none());
        }
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn saved_room_ids_follow_a_second_managed_rename() {
        use crate::state::{panes, settings};

        let temp = tempfile::tempdir().unwrap();
        if isolated_rename(
            "state::read::tests::saved_room_ids_follow_a_second_managed_rename",
            temp.path(),
        ) {
            return;
        }
        let fixture = Room::init(temp.path().join("first")).unwrap();
        fixture.enroll().unwrap();
        let now = Utc::now();
        roomia_core::registry::register_room(fixture.path(), now).unwrap();
        let middle = roomia_core::room_locator::rename(&fixture, "middle")
            .unwrap()
            .workspace;
        settings::remember_room(&middle).unwrap();
        let layout_path = temp.path().join("layout.toml");
        panes::save(&layout_path, &panes::Layout::single(middle.clone())).unwrap();
        let pane_rooms = std::slice::from_ref(&middle);
        let mut pane_ids = std::collections::HashMap::new();
        assert!(
            panes::resolve_open_rooms(pane_rooms, &RoomPaths::read(), &mut pane_ids).is_empty()
        );
        let new = roomia_core::room_locator::rename(&Room::open(&middle).unwrap(), "final")
            .unwrap()
            .workspace;
        fs::create_dir(&middle).unwrap();
        fs::write(middle.join("sessions.json"), "{}\n").unwrap();
        let moved = panes::resolve_open_rooms(pane_rooms, &RoomPaths::read(), &mut pane_ids);
        assert_eq!(moved.get(&middle), Some(&Some(new.clone())));
        let mut settings = roomia_core::settings::Settings::default();
        settings.startup.room = "last".to_owned();
        assert_eq!(settings::startup_room(None, &settings), Some(new.clone()));
        assert_eq!(panes::load(&layout_path).unwrap().panes[0].room, new);
        let entries = rooms(false).0.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].room, new);
        assert_eq!(entries[0].last_event, Some(now));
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
            picked: false,
            room_id: None,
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

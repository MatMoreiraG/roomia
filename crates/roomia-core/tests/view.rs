#[cfg(unix)]
use roomia_platform::fs::FileLock as _;
#[cfg(unix)]
use std::{collections::BTreeMap, fs::FileType, time::SystemTime};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use anyhow::{Context, Result, ensure};
#[cfg(unix)]
use chrono::TimeDelta;
use chrono::Utc;
#[cfg(unix)]
use roomia_core::{
    jobs::Status,
    quota::Reading,
    view::{RoomsIndex, index_watch_paths, watch_paths},
};
use roomia_core::{
    room::Room,
    view::{Mode, Options, RoomView},
};
#[cfg(unix)]
use serde_json::Value;
use serde_json::json;

#[cfg(unix)]
#[test]
fn snapshots_leave_state_and_processes_untouched() -> Result<()> {
    const FIXTURE: &str = "ROOMIA_READ_ONLY_FIXTURE";
    if let Some(root) = env::var_os(FIXTURE) {
        return check_read_only(Path::new(&root));
    }

    let root = tempfile::tempdir()?;
    let output = Command::new(env::current_exe()?)
        .args(["--exact", "snapshots_leave_state_and_processes_untouched"])
        .env_clear()
        .env(FIXTURE, root.path())
        .env("HOME", root.path().join("home"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("PATH", root.path().join("bin"))
        .env("ROOMIA_LOCAL_CTL", "local_ctl")
        .env("TMPDIR", root.path())
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[cfg(unix)]
fn check_read_only(root: &Path) -> Result<()> {
    let now = Utc::now();
    let earlier = now - TimeDelta::hours(1);
    let options = Options {
        mode: Mode::ReadOnly,
        now,
        progress_bytes: 65_536,
    };
    let binary_dir = root.join("bin");
    fs::create_dir(&binary_dir)?;
    for name in ["gh", "opencode", "agent", "devin", "local_ctl"] {
        let script = binary_dir.join(name);
        fs::write(
            &script,
            format!("#!/bin/sh\n: > \"$HOME/spawned-{name}\"\n"),
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        // `gh` is a system helper, looked up in the install folders: HOME's ~/.local/bin is one.
        if name == "gh" {
            let helpers = root.join("home/.local/bin");
            fs::create_dir_all(&helpers)?;
            fs::copy(&script, helpers.join(name))?;
        }
    }

    let config = root.join("home/.config/roomia");
    fs::create_dir_all(config.join("profiles"))?;
    fs::write(config.join("profiles/fixture.toml"), "[room]\nchairs = 2\n")?;
    let cache = root.join("cache/roomia");
    let account_cache = cache.join("accounts/fixture");
    fs::create_dir_all(&account_cache)?;
    fs::write(
        cache.join("copilot-quota.json"),
        serde_json::to_vec(&json!({
            "attempted_at": earlier, "read_at": earlier, "snapshot": {
                "sku": "free", "entitlement": 200.0, "remaining": 150.0,
                "unlimited": false, "overage_permitted": false, "overage_count": 0.0,
                "reset": now + TimeDelta::days(1), "verified": true
            }
        }))?,
    )?;
    fs::write(
        cache.join("opencode-quota.json"),
        serde_json::to_vec(&json!({
            "hit_at": earlier, "allowance_at": earlier, "stats_since": earlier.date_naive(),
            "tokens_at_hit": 1_000, "allowances": [2_000],
            "usage": {"read_at": now, "tokens": 1_500}
        }))?,
    )?;

    // Use pre-enrollment rooms to exercise snapshots with no state directory at all.
    let legacy_room = |name: &str| -> Result<Room> {
        let path = root.join(name);
        fs::create_dir(&path)?;
        fs::write(path.join("sessions.json"), "{}\n")?;
        Room::open(path)
    };
    let room = legacy_room("room")?;
    let empty = legacy_room("empty")?;
    let alternate_config = room.path().join("alternate-config");
    fs::create_dir(&alternate_config)?;
    fs::write(
        room.path().join("room.toml"),
        "[room]\nchairs = 3\n[profile]\nname = 'fixture'\n",
    )?;
    fs::write(
        room.path().join("routing.toml"),
        "[copilot]\n[opencode]\n[cursor]\n[devin]\n[local]\n[alternate]\nadapter = 'codex'\nconfig_dir = 'alternate-config'\n",
    )?;
    let jobs = room.path().join("jobs");
    fs::create_dir(&jobs)?;
    let backlog = room.path().join("backlog");
    fs::create_dir(&backlog)?;
    fs::write(backlog.join("task.md"), "Check the output")?;
    let worker_lock = fs::File::create(backlog.join(".worker.lock"))?;
    worker_lock.lock_file()?;
    for (id, status, chair, handoff) in [
        ("stale", "running", Some(1), false),
        ("handoff", "handoff", None, true),
    ] {
        fs::write(
            jobs.join(format!("{id}.json")),
            serde_json::to_vec(&json!({
                "id": id, "status": status, "chair": chair, "agent": "codex",
                "task": "Check the output", "started": earlier, "pid": u32::MAX - 1,
                "handoff": handoff,
            }))?,
        )?;
    }
    fs::write(
        jobs.join("parked.json"),
        serde_json::to_vec(&json!({
            "id": "parked", "status": "blocked", "agent": "codex", "pid": 0,
            "task": "Check the output", "started": earlier, "finished": earlier,
            "merge": {"state": "parked", "reason": "fixture reason"},
        }))?,
    )?;
    let handoffs = room.path().join("deliverables/handoff");
    fs::create_dir_all(&handoffs)?;
    fs::write(handoffs.join("handoff.result.md"), "Result")?;

    let before = tree(root)?;
    assert!(RoomView::build(&empty, &options)?.jobs.is_empty());
    let view = RoomView::build(&room, &options)?;
    assert!(RoomsIndex::read()?.rooms.is_empty());
    let paths = watch_paths(&room);
    let state = root.join("state/roomia");
    assert!(paths.dirs.contains(&jobs));
    assert!(paths.dirs.contains(&handoffs));
    assert!(paths.dirs.contains(&room.path().join("mail/leader")));
    assert!(paths.dirs.contains(&account_cache));
    assert!(paths.dirs.iter().any(|dir| {
        dir.starts_with(state.join("workspaces"))
            && dir.extension().is_some_and(|ext| ext == "queue")
    }));
    assert!(paths.files.contains(&config.join("accounts.json")));
    assert!(paths.files.contains(&room.path().join("board.md")));
    assert!(paths.files.contains(&state.join("trusted.json")));
    assert!(paths.poll.contains(&backlog.join(".worker.lock")));
    assert!(paths.poll.contains(&root.join("home/.codex/sessions")));
    assert!(paths.poll.contains(&alternate_config.join("sessions")));
    let index = index_watch_paths();
    assert_eq!(index.dirs, [state.join("rooms")]);
    assert_eq!(index.poll, index.dirs);
    assert_eq!(tree(root)?, before);
    assert!(!root.join("state").exists());
    assert!(!empty.path().join("jobs").exists());
    assert!(!room.path().join("profile-custom.toml").exists());

    for (id, status, recorded) in [
        ("stale", Status::Failed, "running"),
        ("handoff", Status::Done, "handoff"),
    ] {
        let job = view.jobs.iter().find(|job| job.id == id).unwrap();
        assert_eq!(job.status, status);
        assert!(job.stale && job.unread);
        let record: Value = serde_json::from_slice(&fs::read(jobs.join(format!("{id}.json")))?)?;
        assert_eq!(record["status"], recorded);
        assert!(record["finished"].is_null());
    }
    let profile = view.profile.unwrap().unwrap();
    assert!(profile.custom);
    let parked = view.merge_queue.unwrap().parked;
    assert_eq!(parked.len(), 1);
    assert_eq!(parked[0].id, "parked");
    assert_eq!(parked[0].reason, "fixture reason");
    for name in ["cursor", "devin", "local", "opencode"] {
        assert!(
            view.installed_agents.iter().any(|agent| agent == name),
            "{name}"
        );
    }
    assert!(view.local.is_none());
    assert_eq!(view.worker.unwrap().queued, 1);
    for account in ["copilot", "opencode"] {
        let quota = &view
            .quotas
            .iter()
            .find(|group| group.account == account)
            .unwrap()
            .quota;
        assert_eq!(quota.windows[0].used, Reading::Estimate(25.0));
    }
    Ok(())
}

#[test]
fn a_missing_account_folder_marks_only_that_account() -> Result<()> {
    const FIXTURE: &str = "ROOMIA_MISSING_ACCOUNT_FIXTURE";
    if let Some(root) = env::var_os(FIXTURE) {
        return check_missing_account(Path::new(&root));
    }

    let root = tempfile::tempdir()?;
    let output = Command::new(env::current_exe()?)
        .args([
            "--exact",
            "a_missing_account_folder_marks_only_that_account",
        ])
        .env_clear()
        .env(FIXTURE, root.path())
        .env("HOME", root.path().join("home"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("PATH", root.path().join("bin"))
        .env("TMPDIR", root.path())
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn check_missing_account(root: &Path) -> Result<()> {
    let config = root.join("home/.config/roomia");
    let present = config.join("accounts/present");
    fs::create_dir_all(&present)?;
    let gone = config.join("accounts/gone");
    fs::write(
        config.join("accounts.json"),
        serde_json::to_vec(&json!({
            "present": {"service": "claude", "dir": present},
            "gone": {"service": "claude", "dir": gone},
        }))?,
    )?;
    fs::write(config.join("names.json"), r#"{"gone":"old-work"}"#)?;
    let room = Room::init(root.join("room"))?;
    fs::write(
        room.path().join("room.toml"),
        "[room]\nchairs = 2\n[posture]\nleader = 'present'\n",
    )?;
    let mut options = Options {
        mode: Mode::ReadOnly,
        now: Utc::now(),
        progress_bytes: 0,
    };

    let view = RoomView::build(&room, &options)?;
    assert_eq!(view.account_issues.len(), 1, "{:?}", view.account_issues);
    let issue = &view.account_issues[0];
    assert_eq!(issue.account, "old-work");
    assert!(issue.error.contains("config_dir"), "{}", issue.error);
    assert!(view.quotas.iter().any(|group| group.account == "present"));
    assert!(!view.quotas.iter().any(|group| group.account == "old-work"));
    assert_eq!(view.leader.as_ref().unwrap().account, "present");
    assert_eq!(view.chairs.total, 2);

    // A leader on the missing account is reported as the leader's issue, the room still reads.
    fs::write(
        room.path().join("room.toml"),
        "[room]\nchairs = 2\n[posture]\nleader = 'gone'\n",
    )?;
    let view = RoomView::build(&room, &options)?;
    assert!(view.leader.is_none());
    assert!(view.leader_issue.as_deref().unwrap().contains("config_dir"));
    assert_eq!(view.account_issues.len(), 1);
    assert!(!gone.exists());

    // Refresh callers still fail, as before.
    options.mode = Mode::Refresh;
    assert!(RoomView::build(&room, &options).is_err());
    Ok(())
}

#[cfg(unix)]
fn tree(root: &Path) -> Result<BTreeMap<PathBuf, (FileType, u64, SystemTime)>> {
    fn walk(
        path: &Path,
        entries: &mut BTreeMap<PathBuf, (FileType, u64, SystemTime)>,
    ) -> Result<()> {
        let metadata = fs::symlink_metadata(path)?;
        entries.insert(
            path.to_owned(),
            (metadata.file_type(), metadata.len(), metadata.modified()?),
        );
        if metadata.is_dir() {
            for child in fs::read_dir(path)? {
                walk(&child?.path(), entries)?;
            }
        }
        Ok(())
    }

    let mut entries = BTreeMap::new();
    walk(root, &mut entries)?;
    Ok(entries)
}

#[test]
#[ignore = "measures snapshot time on an existing room"]
fn snapshot_time_on_this_repo() -> Result<()> {
    let path = env::var_os("ROOMIA_SNAPSHOT_ROOM")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.roomia"));
    let room = Room::open(path).context("set ROOMIA_SNAPSHOT_ROOM to an initialized room")?;
    let mut times = Vec::with_capacity(50);
    for _ in 0..50 {
        let start = Instant::now();
        RoomView::build(
            &room,
            &Options {
                mode: Mode::ReadOnly,
                now: Utc::now(),
                progress_bytes: 65_536,
            },
        )?;
        times.push(start.elapsed());
    }
    times.sort_unstable();
    println!("50 snapshots: p50 {:?}, p95 {:?}", times[24], times[47]);
    Ok(())
}

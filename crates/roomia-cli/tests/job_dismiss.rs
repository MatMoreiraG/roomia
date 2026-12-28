//! `roomia job dismiss ID`, which the app's chair tile runs: it frees the chair a finished job
//! still shows in and leaves an unread result unread for the leader. Also `roomia job cancel
//! --all`, the CLI side of the app's "Cancel jobs and close".

use std::{fs, process::Command};

use anyhow::{Result, ensure};
use chrono::{TimeDelta, Utc};
use roomia_core::{
    TestStateHome,
    room::Room,
    view::{self, Mode, Options, RoomView},
};
use serde_json::json;

fn options() -> Options {
    Options {
        mode: Mode::ReadOnly,
        now: Utc::now(),
        progress_bytes: 0,
    }
}

fn roomia(root: &std::path::Path, room: &Room, args: &[&str]) -> Result<std::process::Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_roomia"))
        .arg("--room")
        .arg(room.path())
        .args(args)
        .env_clear()
        .envs(std::env::var_os("ROOMIA_CALLS_RUNNER").map(|value| ("ROOMIA_CALLS_RUNNER", value)))
        .env("HOME", root.join("home"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("PATH", root.join("bin"))
        .output()?)
}

#[test]
fn job_dismiss_frees_the_chair_and_keeps_the_result_unread() -> Result<()> {
    let root = tempfile::tempdir()?;
    let _state = TestStateHome::set(root.path().join("state"));
    let project = root.path().join("project");
    fs::create_dir(&project)?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
    let jobs = room.path().join("jobs");
    fs::create_dir_all(&jobs)?;
    let now = Utc::now();
    // A background result nobody has read, still shown in chair 1.
    fs::write(
        jobs.join("ab12c.json"),
        serde_json::to_vec(&json!({
            "id": "ab12c", "status": "done", "chair": 1, "agent": "codex", "task": "Review",
            "started": now - TimeDelta::minutes(10), "finished": now - TimeDelta::minutes(2),
            "pid": 0,
        }))?,
    )?;
    let before = RoomView::build(&room, &options())?;
    assert_eq!(before.chair_results.len(), 1);
    assert_eq!(view::unread_jobs(&room, &options())?.len(), 1);

    let output = roomia(root.path(), &room, &["job", "dismiss", "ab12c"])?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let record: serde_json::Value = serde_json::from_slice(&fs::read(jobs.join("ab12c.json"))?)?;
    assert!(record["chair_freed"].is_string());
    // Not the leader's dismissal and not a read.
    assert!(record.get("dismissed").is_none() && record.get("seen_at").is_none());

    let after = RoomView::build(&room, &options())?;
    assert!(after.chair_results.is_empty(), "the chair is free");
    let unread = view::unread_jobs(&room, &options())?;
    assert_eq!(unread.len(), 1, "the leader still has the result to read");
    assert_eq!(unread[0].id, "ab12c");
    // The leader's job list keeps it, marked so the app leaves the chair free.
    let listed = after.jobs.iter().find(|job| job.id == "ab12c");
    assert!(listed.is_none_or(|job| job.chair_freed));
    Ok(())
}

#[test]
fn job_cancel_all_cancels_queued_jobs_and_keeps_finished_ones() -> Result<()> {
    let root = tempfile::tempdir()?;
    let _state = TestStateHome::set(root.path().join("state"));
    let project = root.path().join("project");
    fs::create_dir(&project)?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
    let jobs = room.path().join("jobs");
    fs::create_dir_all(&jobs)?;
    let now = Utc::now();
    let write = |id: &str, status: &str| -> Result<()> {
        let record = json!({
            "id": id, "status": status, "agent": "codex", "task": "Work",
            "started": now, "pid": 0,
        });
        fs::write(
            jobs.join(format!("{id}.json")),
            serde_json::to_vec(&record)?,
        )?;
        Ok(())
    };
    // Held locks stand for the runners of the queued jobs, so they do not read as stale.
    let mut runners = Vec::new();
    for id in ["qa12b", "qc34d"] {
        write(id, "queued")?;
        let runner = fs::File::create(jobs.join(format!("{id}.run")))?;
        roomia_platform::fs::FileLock::lock_file(&runner)?;
        runners.push(runner);
    }
    write("dn56e", "done")?;
    let status = |id: &str| -> Result<serde_json::Value> {
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(jobs.join(format!("{id}.json")))?)?;
        Ok(record["status"].clone())
    };

    // `--all` belongs to `cancel` and takes no id; `cancel` alone still needs one.
    for args in [
        &["job", "cancel"][..],
        &["job", "cancel", "qa12b", "--all"],
        &["job", "qa12b", "--all"],
    ] {
        let output = roomia(root.path(), &room, args)?;
        assert!(!output.status.success(), "{args:?}");
    }
    assert_eq!(status("qa12b")?, "queued");

    let output = roomia(root.path(), &room, &["job", "cancel", "--all"])?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(status("qa12b")?, "failed");
    assert_eq!(status("qc34d")?, "failed");
    assert_eq!(status("dn56e")?, "done");

    let output = roomia(root.path(), &room, &["job", "cancel", "--all"])?;
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("No running"));
    Ok(())
}

#[test]
fn job_dismiss_needs_an_id() -> Result<()> {
    let root = tempfile::tempdir()?;
    let _state = TestStateHome::set(root.path().join("state"));
    let project = root.path().join("project");
    fs::create_dir(&project)?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
    let output = roomia(root.path(), &room, &["job", "dismiss"])?;
    assert!(!output.status.success());
    Ok(())
}

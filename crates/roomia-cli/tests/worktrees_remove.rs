//! `roomia worktrees remove JOB_ID` against a temp room with a retained job checkout.
#![cfg(unix)]

use roomia_core::platform::os::fs::FileLock as _;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use anyhow::{Result, ensure};
use roomia_core::{TestStateHome, room::Room, workspace};

fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let status = Command::new("git")
        .current_dir(dir)
        .env(
            "GIT_CONFIG_GLOBAL",
            roomia_core::platform::os::dirs::null_device(),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=Test", "-c", "user.email=test@localhost"])
        .args(args)
        .status()?;
    ensure!(status.success(), "git {args:?} failed");
    Ok(())
}

fn roomia(root: &Path, room: &Room, args: &[&str], answer: &str) -> Result<Output> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_roomia"))
        .arg("--room")
        .arg(room.path())
        .args(args)
        .env_clear()
        .envs(std::env::var_os("ROOMIA_CALLS_RUNNER").map(|value| ("ROOMIA_CALLS_RUNNER", value)))
        .envs(std::env::var_os("PATH").map(|value| ("PATH", value)))
        .env("HOME", root.join("home"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // A refused command may exit before it reads the answer.
    let _ = child.stdin.take().unwrap().write_all(answer.as_bytes());
    Ok(child.wait_with_output()?)
}

#[test]
fn remove_deletes_a_retained_checkout_only_after_confirmation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let _state =
        TestStateHome::set(roomia_core::platform::os::fs::canonicalize(root.path())?.join("state"));
    let project = root.path().join("project");
    fs::create_dir(&project)?;
    git(&project, &["init", "-q", "-b", "main"])?;
    fs::write(project.join(".gitignore"), ".roomia/\n")?;
    git(&project, &["add", ".gitignore"])?;
    git(&project, &["commit", "-q", "-m", "Start"])?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;

    let checkout = workspace::retain_test_checkout(&room, "ab12c")?;
    let job_dir = checkout.parent().unwrap().to_owned();
    fs::write(checkout.join("work.txt"), "work\n")?;
    git(&checkout, &["add", "work.txt"])?;
    git(&checkout, &["commit", "-q", "-m", "Work nobody merged"])?;
    let pins = || -> Result<String> {
        let output = Command::new("git")
            .current_dir(&project)
            .args(["for-each-ref", "refs/roomia/worktrees/"])
            .output()?;
        Ok(String::from_utf8(output.stdout)?)
    };
    assert!(!pins()?.is_empty());

    let remove = ["worktrees", "remove", "ab12c"];
    let record = room.path().join("jobs/ab12c.json");
    fs::create_dir_all(record.parent().unwrap())?;
    // A held runner lock is what marks the job's runner as alive.
    let runner = fs::File::create(record.with_extension("run"))?;
    runner.lock_file()?;
    fs::write(
        &record,
        serde_json::to_vec(&serde_json::json!({
            "id": "ab12c", "status": "queued", "agent": "codex", "task": "Work",
            "started": chrono::Utc::now(), "pid": std::process::id(),
        }))?,
    )?;
    let refused = roomia(
        root.path(),
        &room,
        &["worktrees", "remove", "ab12c", "--yes"],
        "",
    )?;
    assert!(!refused.status.success());
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(error.contains("still queued"), "{error}");
    assert!(checkout.is_dir());
    fs::remove_file(&record)?;
    drop(runner);

    let declined = roomia(root.path(), &room, &remove, "n\n")?;
    assert!(!declined.status.success());
    let text = String::from_utf8_lossy(&declined.stdout);
    assert!(text.contains(&checkout.display().to_string()), "{text}");
    assert!(text.contains("refs/roomia/worktrees/"), "{text}");
    assert!(text.contains("never landed (1)"), "{text}");
    assert!(text.contains("Work nobody merged"), "{text}");
    assert!(checkout.is_dir() && !pins()?.is_empty());

    let confirmed = roomia(root.path(), &room, &remove, "y\n")?;
    ensure!(
        confirmed.status.success(),
        "{}",
        String::from_utf8_lossy(&confirmed.stderr)
    );
    assert!(!job_dir.exists());
    assert!(pins()?.is_empty());

    let again = roomia(root.path(), &room, &remove, "y\n")?;
    assert!(!again.status.success());
    Ok(())
}

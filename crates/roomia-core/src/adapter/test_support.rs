use super::*;
use crate::adapter::Config;
use crate::worker_folders::WorkerCall;
use serde_json::Value;
use std::ffi::OsStr;

pub(super) fn init_git_repo(dir: &Path) -> Result<()> {
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.name", "Test"][..],
        &["config", "user.email", "test@example.com"][..],
    ] {
        let status = Command::new("git").args(args).current_dir(dir).status()?;
        anyhow::ensure!(status.success(), "git {args:?} failed");
    }
    fs::write(dir.join("README.md"), "hello\n")?;
    for args in [&["add", "README.md"][..], &["commit", "-m", "initial"][..]] {
        let status = Command::new("git").args(args).current_dir(dir).status()?;
        anyhow::ensure!(status.success(), "git {args:?} failed");
    }
    Ok(())
}

/// A Git project with one commit and its room, for calls that run in a job checkout.
pub(super) fn git_room() -> Result<(tempfile::TempDir, Room, PathBuf)> {
    let temp = tempfile::tempdir()?;
    let project = roomia_platform::fs::canonicalize(temp.path())?.join("project");
    fs::create_dir(&project)?;
    fs::write(project.join("seed"), "seed\n")?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "seed"],
        &["commit", "-qm", "base"],
    ] {
        let output = crate::test_git(&project)
            .current_dir(&project)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@localhost")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@localhost")
            .args(args)
            .output()?;
        anyhow::ensure!(output.status.success(), "git {args:?} failed");
    }
    let room = Room::init(&project)?;
    Ok((temp, room, project))
}

/// The record of the only job in the room, as written.
pub(super) fn only_job(room: &Room) -> Result<Value> {
    let mut records = fs::read_dir(room.path().join("jobs"))?
        .map(|entry| Ok(entry?.path()))
        .collect::<Result<Vec<_>>>()?;
    records.retain(|path| path.extension() == Some(OsStr::new("json")));
    anyhow::ensure!(records.len() == 1, "jobs: {records:?}");
    Ok(serde_json::from_slice(&fs::read(&records[0])?)?)
}

pub(super) fn git_out(project: &Path, args: &[&str]) -> Result<String> {
    let output = crate::test_git(project)
        .current_dir(project)
        .args(args)
        .output()?;
    anyhow::ensure!(output.status.success(), "git {args:?} failed");
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

pub(super) fn checkout_config(temp: &tempfile::TempDir) -> Config {
    Config {
        home: temp.path().to_path_buf(),
        worktree: Some(true),
        ..Config::default()
    }
}

pub(super) fn job_record(room: &Room, id: &str) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(
        room.path().join(format!("jobs/{id}.json")),
    )?)?)
}

pub(super) fn worker_config(login: &Path) -> Config {
    Config {
        worker: Some(WorkerCall {
            login: Some(login.to_owned()),
            args: vec!["--worker-option".into()],
            ..WorkerCall::default()
        }),
        ..Config::default()
    }
}

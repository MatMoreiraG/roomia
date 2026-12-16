//! `roomia init` on a folder with no git repository: one clear error, no room files, and no
//! `git init` run by roomia.

use std::{fs, process::Command};

use anyhow::Result;

#[test]
fn init_without_git_explains_and_creates_nothing() -> Result<()> {
    let root = tempfile::Builder::new()
        .prefix("roomia-no-git-")
        .tempdir_in(if cfg!(unix) {
            std::path::PathBuf::from("/var/tmp")
        } else {
            std::env::temp_dir()
        })?;
    let project = root.path().join("project");
    fs::create_dir_all(&project)?;
    fs::write(project.join("main.txt"), "hello")?;

    let output = Command::new(env!("CARGO_BIN_EXE_roomia"))
        .arg("init")
        .current_dir(&project)
        .env_clear()
        .env("HOME", root.path().join("home"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("GIT_CEILING_DIRECTORIES", root.path())
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output()?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "init succeeded: {stderr}");
    assert!(stderr.contains("is not a git repository"), "{stderr}");
    assert!(stderr.contains("one worktree") || stderr.contains("own git worktree"));
    assert!(
        stderr.contains("git init && git add -A && git commit -m \"first commit\""),
        "{stderr}"
    );
    assert!(!project.join(".roomia").exists(), "room files were created");
    assert!(!project.join(".git").exists(), "roomia ran git init");
    Ok(())
}

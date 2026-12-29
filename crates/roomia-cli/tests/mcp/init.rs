use super::*;

/// The fixture PATH holds no git; `init` needs it to check the workspace.
fn real_path() -> std::ffi::OsString {
    std::env::var_os("PATH").unwrap_or_default()
}

/// roomia never runs `git init`, so a fixture that is initialized needs a repository first.
fn git_init(dir: &Path) -> Result<()> {
    anyhow::ensure!(
        Command::new("git")
            .arg("init")
            .arg("--quiet")
            .arg(dir)
            .status()?
            .success()
    );
    Ok(())
}

#[test]
fn init_without_a_room_creates_dot_roomia_working_on_the_project() -> Result<()> {
    let dir = fixture_dir()?;
    git_init(dir.path())?;
    let init = || {
        roomia_command(dir.path())
            .env("PATH", real_path())
            .current_dir(dir.path())
            .stdin(std::process::Stdio::null())
            .arg("init")
            .output()
    };
    assert!(init()?.status.success());
    assert!(!dir.path().join("room").exists());
    let room = Room::open(dir.path().join(".roomia"))?;
    assert_eq!(
        room.workspace(),
        roomia_core::platform::os::fs::canonicalize(dir.path())?
    );
    // An existing `./room` is re-initialized instead.
    let legacy = Room::init(dir.path().join("room"))?;
    fs::remove_file(legacy.path().join("minutes.md"))?;
    assert!(init()?.status.success());
    assert!(legacy.path().join("minutes.md").is_file());
    Ok(())
}

#[test]
fn init_records_canonical_workspace_and_status_reports_it() -> Result<()> {
    let dir = fixture_dir()?;
    let workspace = dir.path().join("project");
    fs::create_dir(&workspace)?;
    git_init(&workspace)?;
    assert!(
        roomia_command(dir.path())
            .current_dir(dir.path())
            .env("PATH", real_path())
            .args(["--room", "room", "init", "--workspace", "./project"])
            .status()?
            .success()
    );

    let room = Room::open(dir.path().join("room"))?;
    assert_eq!(
        room.workspace(),
        roomia_core::platform::os::fs::canonicalize(&workspace)?
    );
    assert!(room.path().join("room.toml").is_file());
    let response = transcript(
        &room,
        dir.path(),
        &[tool(1, "room_status", json!({}))],
        false,
    )?;
    assert_eq!(data(&response[0])["workspace"], json!(room.workspace()));
    Ok(())
}

#[test]
fn init_creates_missing_room_parents() -> Result<()> {
    let dir = fixture_dir()?;
    git_init(dir.path())?;
    let path = dir.path().join("x/y/room");
    assert!(
        roomia_command(dir.path())
            .env("PATH", real_path())
            .arg("--room")
            .arg(&path)
            .arg("init")
            .status()?
            .success()
    );
    let room = Room::open(path)?;
    assert_eq!(room.workspace(), room.path());
    Ok(())
}

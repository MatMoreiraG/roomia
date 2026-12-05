use std::{fs, process::Command};

use anyhow::{Result, ensure};
use roomia_core::{lessons, room::Room};
use serde_json::{Value, json};

#[test]
fn status_json_reads_the_room_and_registry_without_consuming_notices() -> Result<()> {
    let root = tempfile::tempdir()?;
    let project = root.path().join("project");
    fs::create_dir(&project)?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
    let config = room.path().join("room.toml");
    let settings = fs::read_to_string(&config)?;
    fs::write(config, format!("{settings}\n[lessons]\nmax_lines = 1\n"))?;
    lessons::append(
        room.path(),
        "codex",
        lessons::Entry {
            date: chrono::Utc::now().date_naive(),
            job: None,
            text: "Check the output".into(),
            automatic: false,
        },
    )?;
    let log = room.path().join("agents/codex.lessons.log");
    let before = fs::read(&log)?;
    let state = root.path().join("state");
    let registry = state.join("roomia/rooms");
    fs::create_dir_all(&registry)?;
    fs::write(
        registry.join("room.json"),
        serde_json::to_vec(&json!({"room": room.path(), "updated": null}))?,
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_roomia"))
        .args(["status", "--json"])
        .current_dir(&project)
        .env_clear()
        .env("HOME", root.path().join("home"))
        .env("XDG_STATE_HOME", &state)
        .env("PATH", root.path().join("bin"))
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let status: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(status["room"]["workspace"], json!(project));
    assert_eq!(status["room"]["jobs"], json!([]));
    assert_eq!(status["room"]["local"], Value::Null);
    assert_eq!(
        status["rooms"]["rooms"],
        json!([{
            "room": room.path(), "project": "project", "exists": true,
            "last_event": null, "live_jobs": 0, "chairs_busy": 0, "leaders": [],
        }])
    );
    assert!(output.stderr.is_empty());
    assert_eq!(fs::read(log)?, before);
    assert!(!room.path().join("jobs").exists());
    Ok(())
}

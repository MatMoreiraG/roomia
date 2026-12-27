use std::{fs, process::Command};

use anyhow::{Result, ensure};
use roomia_core::{TestStateHome, room::Room};
use serde_json::{Value, json};

#[test]
fn rooms_lists_each_room_and_json_prints_the_index() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let project = root.path().join("project");
    fs::create_dir(&project)?;
    let state = root.path().join("state");
    let _state = TestStateHome::set(state.clone());
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
    let registry = state.join("roomia/rooms");
    fs::create_dir_all(&registry)?;
    fs::write(
        registry.join("room.json"),
        serde_json::to_vec(&json!({
            "room": room.path(), "updated": null, "spend_5h": 3_300_000,
        }))?,
    )?;

    let run = |args: &[&str]| -> Result<(bool, String)> {
        let output = Command::new(env!("CARGO_BIN_EXE_roomia"))
            .arg("--room")
            .arg(room.path())
            .args(args)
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
        Ok((output.status.success(), String::from_utf8(output.stdout)?))
    };

    let (_, text) = run(&["rooms"])?;
    let line = text.lines().next().expect("one line per room");
    assert!(line.starts_with("project  0/"), "{line}");
    assert!(line.contains(" chairs  3.3M tok"), "{line}");
    assert!(line.ends_with(" tok"), "{line}");

    let (_, json_out) = run(&["rooms", "--json"])?;
    let index: Value = serde_json::from_str(&json_out)?;
    assert_eq!(index["rooms"][0]["room"], json!(room.path()));
    assert_eq!(index["rooms"][0]["spend_5h"], json!(3_300_000));
    Ok(())
}

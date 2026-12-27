use std::{fs, process::Command};

use anyhow::{Result, ensure};
use roomia_core::{TestStateHome, jobs::Jobs, lessons, room::Room};
use serde_json::{Value, json};

#[test]
fn cli_version_has_prototype_label_and_short_hash_when_available() -> Result<()> {
    let binary = env!("CARGO_BIN_EXE_roomia");
    let long = Command::new(binary).arg("--version").output()?;
    let short = Command::new(binary).arg("-V").output()?;
    ensure!(long.status.success() && short.status.success());
    assert_eq!(long.stdout, short.stdout);
    let version = String::from_utf8(long.stdout)?;
    let version = version.trim();
    let expected = format!(
        "roomia {} ({})",
        env!("CARGO_PKG_VERSION"),
        roomia_core::stage::CURRENT.label()
    );
    let suffix = version
        .strip_prefix(&expected)
        .expect("the CLI prints the requested version");
    if !suffix.is_empty() {
        assert_eq!(suffix.split_whitespace().count(), 1);
        assert!(suffix.trim().len() >= 7);
        assert!(suffix.trim().bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
    Ok(())
}

#[test]
fn status_json_reads_the_room_and_registry_without_consuming_notices() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let project = root.path().join("project");
    fs::create_dir(&project)?;
    let state = root.path().join("state");
    let _state = TestStateHome::set(state.clone());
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
        status["room"]["mail"],
        json!({"unread": null, "acknowledged": 0})
    );
    assert_eq!(
        status["rooms"]["rooms"],
        json!([{
            "room": room.path(), "project": "project", "exists": true, "temporary": false,
            "last_event": null, "live_jobs": 0, "chairs_busy": 0, "agents": [], "spend_5h": 0, "leaders": [],
        }])
    );
    assert!(output.stderr.is_empty());
    assert_eq!(fs::read(log)?, before);
    assert!(!room.path().join("jobs").exists());
    Ok(())
}

#[test]
fn temporary_rooms_are_opt_in_and_pruning_requires_confirmation() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let state = root.path().join("state");
    let _state = TestStateHome::set(state.clone());
    let regular = Room::init(root.path().join("regular"))?;
    let scratch = Room::init(root.path().join("scratch"))?;
    // `init` needs the workspace (here the room folder) to be a repository, and git on PATH.
    ensure!(
        Command::new("git")
            .args(["init", "--quiet"])
            .arg(scratch.path())
            .status()?
            .success()
    );
    for room in [&regular, &scratch] {
        Jobs::new(room).gemini_handoff(room, "Fixture task")?;
    }
    let run = |room: &Room, args: &[&str]| -> Result<String> {
        let output = Command::new(env!("CARGO_BIN_EXE_roomia"))
            .arg("--room")
            .arg(room.path())
            .args(args)
            .current_dir(root.path())
            .env_clear()
            .env("HOME", root.path().join("home"))
            .env("XDG_STATE_HOME", &state)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    };
    run(&scratch, &["init", "--temporary"])?;
    let list = |args: &[&str]| -> Result<Vec<Value>> {
        let output: Value = serde_json::from_str(&run(&regular, args)?)?;
        Ok(output["rooms"]["rooms"].as_array().unwrap().clone())
    };
    assert_eq!(list(&["status", "--json"])?.len(), 1);
    let all = list(&["status", "--json", "--all"])?;
    assert_eq!(all.len(), 2);
    assert_eq!(all[1]["room"], json!(scratch.path()));
    assert_eq!(all[1]["temporary"], true);

    fs::remove_dir_all(scratch.path())?;
    assert!(run(&regular, &["rooms", "prune"])?.contains("Would remove registry entry"));
    assert_eq!(list(&["status", "--json", "--all"])?.len(), 2);
    assert!(run(&regular, &["rooms", "prune", "--confirm"])?.contains("Removed registry entry"));
    assert_eq!(list(&["status", "--json", "--all"])?.len(), 1);
    assert!(regular.path().join("sessions.json").exists());
    Ok(())
}

use std::{fs, path::Path, process::Command};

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
fn a_new_user_is_told_where_to_start() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let bare = roomia_in(root.path(), &[])?;
    let text = String::from_utf8(bare.stderr)?;
    assert!(!bare.status.success());
    assert!(text.contains("Start here:"), "{text}");
    assert!(text.contains("roomia init"), "{text}");

    for args in [&["status"][..], &["room", "get"]] {
        let output = roomia_in(root.path(), args)?;
        let text = String::from_utf8(output.stderr)?;
        assert!(!output.status.success());
        assert!(
            text.contains("there is no room here: run `roomia init`"),
            "{args:?}: {text}"
        );
    }
    Ok(())
}

#[test]
fn room_get_without_a_key_lists_the_keys() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let _state = TestStateHome::set(root.path().join("state"));
    Room::init(root.path().join(".roomia"))?;
    let listed = succeed(root.path(), &["room", "get"])?;
    assert!(listed.contains("room.chairs = "), "{listed}");
    Ok(())
}

#[test]
fn a_called_job_cannot_trust_a_folder() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let state = root.path().join("state");
    let _state = TestStateHome::set(state.clone());
    // `ROOMIA_JOB` marks an agent session even when the test itself runs in a user's terminal.
    let output = Command::new(env!("CARGO_BIN_EXE_roomia"))
        .arg("trust")
        .current_dir(root.path())
        .env_clear()
        .env("HOME", root.path().join("home"))
        .env("XDG_STATE_HOME", &state)
        .env("ROOMIA_JOB", "fixture")
        .output()?;
    let text = String::from_utf8(output.stderr)?;
    assert!(!output.status.success());
    assert!(text.contains("only the user can run this"), "{text}");
    assert!(roomia_core::trust::entries()?.is_empty());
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
fn rooms_add_lists_an_existing_room_and_delete_only_forgets_it() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let state = root.path().join("state");
    let _state = TestStateHome::set(state.clone());
    let project = root.path().join("project");
    fs::create_dir(&project)?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
    let empty = root.path().join("empty");
    fs::create_dir(&empty)?;
    let run = |args: &[&str]| -> Result<std::process::Output> {
        Ok(Command::new(env!("CARGO_BIN_EXE_roomia"))
            .args(args)
            .current_dir(root.path())
            .env_clear()
            .env("HOME", root.path().join("home"))
            .env("XDG_STATE_HOME", &state)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .output()?)
    };
    let listed = || -> Result<usize> {
        let output = run(&["rooms", "--json", "--all"])?;
        let index: Value = serde_json::from_slice(&output.stdout)?;
        Ok(index["rooms"].as_array().unwrap().len())
    };

    assert!(!run(&["rooms", "add", "empty"])?.status.success());
    assert_eq!(fs::read_dir(&empty)?.count(), 0);
    let output = run(&["rooms", "add", "project"])?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(listed()?, 1);

    // With no part named nothing happens.
    let output = run(&["rooms", "delete", "project"])?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--forget-only"));
    assert_eq!(listed()?, 1);

    // A queued job, with a held lock standing for its runner, keeps the room listed.
    let jobs = room.path().join("jobs");
    fs::create_dir_all(&jobs)?;
    let record = json!({
        "id": "qa12b", "status": "queued", "agent": "codex", "task": "Work",
        "started": chrono::Utc::now(), "pid": 0,
    });
    fs::write(jobs.join("qa12b.json"), serde_json::to_vec(&record)?)?;
    let runner = fs::File::create(jobs.join("qa12b.run"))?;
    roomia_platform::fs::FileLock::lock_file(&runner)?;
    let output = run(&["rooms", "delete", "project", "--forget-only"])?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("job(s)"));
    assert_eq!(listed()?, 1);
    drop(runner);
    fs::remove_file(jobs.join("qa12b.json"))?;

    let output = run(&["rooms", "delete", "project", "--forget-only"])?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(listed()?, 0);
    assert!(room.path().join("sessions.json").is_file());
    Ok(())
}

/// Runs the CLI in `root` with its state in `root/state` and no user environment.
fn roomia_in(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_roomia"))
        .args(args)
        .current_dir(root)
        .env_clear()
        .env("HOME", root.join("home"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output()?)
}

fn succeed(root: &Path, args: &[&str]) -> Result<String> {
    let output = roomia_in(root, args)?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn put(path: &Path, text: &str) -> Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, text)?;
    Ok(())
}

#[test]
fn rooms_delete_changes_nothing_without_yes_and_removes_only_the_named_parts() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let root = root.path();
    let _state = TestStateHome::set(root.join("state"));
    let project = root.join("project");
    put(&project.join("src/main.rs"), "code")?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
    let inside = room.path();
    succeed(root, &["rooms", "add", "project"])?;
    let now = chrono::Utc::now();
    let record = json!({
        "id": "done1", "status": "done", "agent": "codex", "task": "Earlier",
        "started": now, "finished": now, "pid": 0,
    });
    put(&inside.join("jobs/done1.json"), &record.to_string())?;
    put(&inside.join("vault/notes/a.md"), "# a\n")?;
    put(&inside.join("minutes.md"), "minutes\n")?;
    put(&inside.join("deliverables/report.md"), "report\n")?;
    put(&inside.join("routing.toml"), "")?;
    let key = roomia_core::registry::RoomPaths::read()
        .current(inside)
        .expect("the added room has a location")
        .room_key;
    let worktrees = root.join("state").join("roomia").join("worktrees");
    let checkout = worktrees.join(format!("{key}-done1"));
    put(&checkout.join("src/main.rs"), "checkout")?;
    let config = fs::read(inside.join("room.toml"))?;
    let kept = [
        inside.join("jobs/done1.json"),
        inside.join("vault/notes/a.md"),
        inside.join("minutes.md"),
        inside.join("deliverables/report.md"),
        inside.join("routing.toml"),
        checkout.join("src/main.rs"),
        project.join("src/main.rs"),
    ];
    let listed = || -> Result<usize> {
        let index: Value = serde_json::from_str(&succeed(root, &["rooms", "--json", "--all"])?)?;
        Ok(index["rooms"].as_array().unwrap().len())
    };

    // No --yes: every named part is printed and stays.
    let printed = succeed(
        root,
        &[
            "rooms",
            "delete",
            "project",
            "--list-entry",
            "--settings",
            "--sessions",
            "--jobs",
            "--vault",
        ],
    )?;
    for part in [
        "--list-entry:",
        "--settings:",
        "--sessions:",
        "--jobs:",
        "--vault:",
        "Nothing was changed",
    ] {
        assert!(printed.contains(part), "{part}: {printed}");
    }
    assert!(
        printed.contains(&checkout.display().to_string()),
        "{printed}"
    );
    for path in &kept {
        assert!(path.is_file(), "{}", path.display());
    }
    assert_eq!(fs::read(inside.join("room.toml"))?, config);
    assert_eq!(listed()?, 1);

    // --forget-only never goes with a data flag, and a worker cannot delete.
    let output = roomia_in(
        root,
        &[
            "rooms",
            "delete",
            "project",
            "--forget-only",
            "--vault",
            "--yes",
        ],
    )?;
    assert!(!output.status.success());
    let output = Command::new(env!("CARGO_BIN_EXE_roomia"))
        .args(["rooms", "delete", "project", "--vault", "--yes"])
        .current_dir(root)
        .env_clear()
        .env("HOME", root.join("home"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("ROOMIA_ROLE", "worker")
        .output()?;
    assert!(!output.status.success());
    assert!(inside.join("vault/notes/a.md").is_file());

    succeed(root, &["rooms", "delete", "project", "--vault", "--yes"])?;
    for name in ["vault", "minutes.md", "deliverables"] {
        assert!(!inside.join(name).exists(), "{name}");
    }
    assert!(inside.join("jobs/done1.json").is_file());
    assert!(inside.join("routing.toml").is_file());
    assert!(checkout.is_dir());

    succeed(root, &["rooms", "delete", "project", "--jobs", "--yes"])?;
    assert!(!inside.join("jobs").exists());
    assert!(!checkout.exists());
    assert!(inside.join("routing.toml").is_file());
    assert_eq!(listed()?, 1);
    assert_eq!(fs::read_to_string(project.join("src/main.rs"))?, "code");
    Ok(())
}

#[test]
fn rooms_delete_refuses_a_room_inside_the_project_outside_dot_roomia() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let root = root.path();
    let _state = TestStateHome::set(root.join("state"));
    let project = root.join("project");
    put(&project.join("src/main.rs"), "code")?;
    let room = Room::init_with_workspace(project.join("room"), Some(&project))?;
    let note = room.path().join("vault/note.md");
    put(&note, "keep")?;
    succeed(root, &["rooms", "add", "project"])?;

    // Refused with and without --yes, and no part of the choice goes.
    let args = [
        "rooms",
        "delete",
        "project",
        "--list-entry",
        "--sessions",
        "--vault",
        "--yes",
    ];
    for args in [&args[..], &args[..args.len() - 1]] {
        let output = roomia_in(root, args)?;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("outside .roomia"));
    }
    assert!(note.is_file());
    let index: Value = serde_json::from_str(&succeed(root, &["rooms", "--json", "--all"])?)?;
    assert_eq!(index["rooms"].as_array().unwrap().len(), 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn rooms_delete_removes_a_link_and_never_what_it_points_to() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let root = root.path();
    let _state = TestStateHome::set(root.join("state"));
    let project = root.join("project");
    put(&project.join("src/main.rs"), "code")?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
    let outside = root.join("outside");
    put(&outside.join("keep.md"), "keep")?;
    let vault = room.path().join("vault");
    if vault.exists() {
        fs::remove_dir_all(&vault)?;
    }
    std::os::unix::fs::symlink(&outside, &vault)?;

    let printed = succeed(root, &["rooms", "delete", "project", "--vault"])?;
    assert!(printed.contains("(a link"), "{printed}");
    assert!(vault.is_symlink());
    succeed(root, &["rooms", "delete", "project", "--vault", "--yes"])?;
    assert!(fs::symlink_metadata(&vault).is_err());
    assert_eq!(fs::read_to_string(outside.join("keep.md"))?, "keep");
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

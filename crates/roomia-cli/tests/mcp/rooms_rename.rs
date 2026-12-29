use super::*;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn rooms_rename_replays_claude_local_channel_and_restores_it_on_failure() -> Result<()> {
    let fixture = WorktreeFixture::new(false, "required")?;
    let root = roomia_core::platform::os::fs::canonicalize(fixture.root.path())?;
    let project = roomia_core::platform::os::fs::canonicalize(fixture.room.workspace())?;
    let room = roomia_core::platform::os::fs::canonicalize(fixture.room.path())?;
    let leader = project.join("leader folder");
    fs::create_dir(&leader)?;
    let room_id = fixture.room.enroll()?.to_string();
    let leaders = roomia_core::leaders::directory()?;
    roomia_core::leaders::remember_start(
        &leaders,
        &roomia_core::leaders::Record {
            room: room.clone(),
            account: "claude".into(),
            program: "claude".into(),
            pid: 0,
            birth: None,
            wrapper: 0,
            run: "claude-run".into(),
            session: Some("claude-session".into()),
            transcript: None,
            workspace: leader.clone(),
            started: Utc::now(),
            resumed: None,
            fork: false,
            picked: false,
            room_id: Some(room_id),
        },
        None,
    )?;

    let config = root.join("claude-config");
    fs::create_dir_all(config.join("plugins"))?;
    let plugin_id = "roomia@roomia-local";
    let local = json!({"scope": "local", "projectPath": leader, "installPath": "/cache/roomia"});
    let other = json!({"scope": "user", "installPath": "/cache/roomia"});
    let registry = config.join("plugins/installed_plugins.json");
    fs::write(
        &registry,
        serde_json::to_vec(&json!({
            "version": 2, "plugins": {(plugin_id): [other, local]}
        }))?,
    )?;
    let settings = Path::new(".claude/settings.local.json");
    fs::create_dir(leader.join(".claude"))?;
    let settings_bytes = br#"{"enabledPlugins":{"roomia@roomia-local":false,"other@local":true}}"#;
    fs::write(leader.join(settings), settings_bytes)?;

    let old_channel = config.join("channel-chair project");
    let new_channel = config.join("channel-renamed project");
    let old_entry = json!({
        "type": "stdio", "command": env!("CARGO_BIN_EXE_roomia"),
        "args": ["--room", room.to_str().unwrap(), "mcp", "--claude-channel"],
        "env": {"ROOMIA_LEADER": "claude"},
    });
    fs::write(&old_channel, serde_json::to_vec(&old_entry)?)?;
    let claude = root.join("fake-claude");
    write_fixture_script(
        &claude,
        r#"#!/bin/sh
set -eu
project=${PWD%/*}
entry="$CLAUDE_CONFIG_DIR/channel-${project##*/}"
test "$1" = mcp
case "$2" in
get)
    if [ ! -f "$entry" ]; then
        echo 'No MCP server found'
        exit 1
    fi
    command=$(/bin/sed -n 's/.*"command":"\([^"]*\)".*/\1/p' "$entry")
    room=$(/bin/sed -n 's/.*"args":\["--room","\([^"]*\)".*/\1/p' "$entry")
    printf 'roomia:\n  Scope: Local config\n  Type: stdio\n  Command: %s\n' "$command"
    printf '  Args: --room %s mcp --claude-channel\n  Environment:\n    ROOMIA_LEADER=claude\n' "$room"
    ;;
remove)
    /bin/rm "$entry"
    # Occupy the target only after rename preflight, forcing rollback of Claude state.
    if [ -f "$CLAUDE_CONFIG_DIR/collide" ]; then
        /bin/mkdir "$HOME/renamed project"
    fi
    ;;
add-json)
    test ! -e "$entry"
    printf '%s' "$6" > "$entry"
    if [ -f "$CLAUDE_CONFIG_DIR/interrupt" ]; then
        # Simulate the caller losing the result after Claude persisted the new entry.
        /bin/rm "$CLAUDE_CONFIG_DIR/interrupt"
        exit 1
    fi
    ;;
*) exit 2 ;;
esac
"#,
    )?;

    let command = || {
        let mut cmd = fixture.command();
        cmd.env("ROOMIA_PRIMARY_CLAUDE_DIR", &config)
            .env("ROOMIA_ACCOUNT_CLI_CLAUDE", &claude);
        cmd
    };
    let read_json =
        |path: &Path| -> Result<Value> { Ok(serde_json::from_slice(&fs::read(path)?)?) };
    let collide = config.join("collide");
    fs::write(&collide, "")?;
    let output = command()
        .args(["rooms", "rename", "renamed project"])
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("atomic workspace rename failed"),
        "{stderr}"
    );
    assert_eq!(read_json(&old_channel)?, old_entry);
    assert_eq!(
        read_json(&registry)?["plugins"][plugin_id],
        json!([other, local])
    );
    assert_eq!(fs::read(leader.join(settings))?, settings_bytes);
    assert!(!new_channel.exists());

    let renamed = root.join("renamed project");
    fs::remove_dir(&renamed)?;
    fs::remove_file(&collide)?;
    let operation = stderr
        .split_once("rename ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .context("missing pending rename operation")?;
    assert_eq!(operation.len(), 32, "{stderr}");
    // Fail the first forward repair after the MCP entry was written, then replay it.
    fs::write(config.join("interrupt"), "")?;
    let recover = || {
        command()
            .args(["rooms", "recover-rename", operation])
            .output()
    };
    let output = recover()?;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("committed with provider state pending")
    );
    let output = recover()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!old_channel.exists());
    let mut new_entry = old_entry;
    new_entry["args"][1] = json!(renamed.join(".roomia"));
    assert_eq!(read_json(&new_channel)?, new_entry);
    let mut moved_plugin = local;
    let new_leader = renamed.join("leader folder");
    moved_plugin["projectPath"] = json!(new_leader);
    assert_eq!(
        read_json(&registry)?["plugins"][plugin_id],
        json!([other, moved_plugin])
    );
    assert_eq!(fs::read(new_leader.join(settings))?, settings_bytes);
    Ok(())
}

/// `roomia rooms rename` on a real Git project: the blocked job's retained checkout, the merge
/// queue that lands it, the saved leader sessions and the trust record all resolve under the
/// new name, and `status`, `prune` and `relink` find the room there.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn rooms_rename_keeps_the_worktree_queue_leader_history_and_trust() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "required")?;
    let root = roomia_core::platform::os::fs::canonicalize(fixture.root.path())?;
    let project = roomia_core::platform::os::fs::canonicalize(fixture.room.workspace())?;
    let room = roomia_core::platform::os::fs::canonicalize(fixture.room.path())?;
    let pass = root.join("tests-pass");
    fixture.set_tests(&format!("test -e '{}'", pass.display()))?;
    let job = fixture.call(&["chair-a", "dirty", "--background"])?;
    let result = fixture.wait(&job)?;
    assert_eq!(result["status"], "blocked", "{result}");
    let id = job["id"].as_str().context("missing job id")?.to_owned();

    // One leader started in the project, one in a shell folder outside it.
    let room_id = fixture.room.enroll()?.to_string();
    let leaders = roomia_core::leaders::directory()?;
    for (account, folder) in [("claude", &project), ("codex", &root)] {
        let record = roomia_core::leaders::Record {
            room: room.clone(),
            account: account.into(),
            program: account.into(),
            pid: 0,
            birth: None,
            wrapper: 0,
            run: format!("{account}-run"),
            session: Some(format!("{account}-session")),
            transcript: None,
            workspace: folder.clone(),
            started: Utc::now(),
            resumed: None,
            fork: false,
            picked: false,
            room_id: Some(room_id.clone()),
        };
        roomia_core::leaders::remember_start(&leaders, &record, None)?;
    }
    assert!(roomia_core::trust::entries()?.contains(&project));

    // The detached runner can still hold its locks for a moment after the job finished.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let output = loop {
        let output = fixture
            .command()
            .args(["rooms", "rename", "renamed project"])
            .output()?;
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if output.status.success()
            || !(stderr.contains("still live") || stderr.contains("busy"))
            || std::time::Instant::now() >= deadline
        {
            break output;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    anyhow::ensure!(
        output.status.success(),
        "rooms rename: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let renamed = root.join("renamed project");
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout.contains(&format!("Renamed workspace to {}", renamed.display())),
        "{stdout}"
    );
    assert!(
        !stdout.contains("Retained worktree records repaired: 0"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Saved leader sessions moved: 2"),
        "{stdout}"
    );
    assert!(!project.exists());
    let moved = Room::open(renamed.join(".roomia"))?;
    assert_eq!(
        roomia_core::platform::os::fs::canonicalize(moved.workspace())?,
        renamed
    );

    // Worktree: the retained checkout is found from the new room.
    let leftovers = roomia_core::workspace::list_leftovers(&moved)?;
    assert!(leftovers.iter().any(|leftover| leftover.id == id));
    // Queue: the retry lands the kept checkout through the workspace queue at the new path.
    fs::write(&pass, "")?;
    let output = cli(&moved, &root)
        .args(["merge", "retry", id.as_str()])
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "merge retry: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let retried: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(retried["merge"]["state"], "accepted", "{retried}");
    assert_eq!(fs::read_to_string(renamed.join("saved"))?, "job change\n");

    // Leader history: run and session ids kept; only the folder inside the project moved.
    let mut sessions: Vec<_> = roomia_core::leaders::sessions_for(&leaders, moved.path())
        .into_iter()
        .map(|saved| {
            (
                saved.account.clone(),
                saved.run().to_owned(),
                saved.session.clone(),
                saved.workspace.clone(),
            )
        })
        .collect();
    sessions.sort();
    assert_eq!(
        sessions,
        [
            (
                "claude".to_owned(),
                "claude-run".to_owned(),
                Some("claude-session".to_owned()),
                renamed.clone(),
            ),
            (
                "codex".to_owned(),
                "codex-run".to_owned(),
                Some("codex-session".to_owned()),
                root.clone(),
            ),
        ]
    );
    let old_sessions = roomia_core::leaders::sessions_for(&leaders, &room);
    assert!(old_sessions.is_empty());

    // Trust moved with the project; the old name keeps none.
    let trusted = roomia_core::trust::entries()?;
    assert!(
        trusted.contains(&renamed) && !trusted.contains(&project),
        "{trusted:?}"
    );

    // Status, prune and relink use the same discovery and find the room at its new folder.
    let output = cli(&moved, &root)
        .args(["status", "--json", "--all"])
        .output()?;
    anyhow::ensure!(output.status.success());
    let status: Value = serde_json::from_slice(&output.stdout)?;
    let rooms = status["rooms"]["rooms"]
        .as_array()
        .context("missing rooms")?;
    assert!(
        rooms
            .iter()
            .any(|entry| entry["room"] == json!(moved.path()) && entry["exists"] == true),
        "{status}"
    );
    assert!(
        rooms.iter().all(|entry| entry["room"] != json!(room)),
        "{status}"
    );
    let output = cli(&moved, &root).args(["rooms", "prune"]).output()?;
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout.contains("No registry entries with missing room folders"),
        "{stdout}"
    );
    let output = cli(&moved, &root).args(["rooms", "relink"]).output()?;
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout.contains(&format!("is registered at {}", moved.path().display())),
        "{stdout}"
    );
    Ok(())
}

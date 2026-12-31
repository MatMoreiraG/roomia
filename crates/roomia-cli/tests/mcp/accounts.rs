use super::*;

#[test]
fn quota_reads_the_primary_codex_home_not_the_sessions() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path().join("home");
    fs::create_dir(&home)?;
    let codex = dir.path().join("custom-codex");
    let sessions = codex.join("sessions");
    fs::create_dir_all(&sessions)?;
    fs::write(
        sessions.join("rollout-fixture.jsonl"),
        json!({
            "timestamp": Utc::now(), "rate_limits": {"primary": {"used_percent": 48}}
        })
        .to_string(),
    )?;
    let codex_line = |variable: &str| -> Result<bool> {
        let output = roomia_command(&home)
            .env(variable, &codex)
            .args(["--room", "absent-room", "quota"])
            .output()?;
        assert!(output.status.success());
        Ok(String::from_utf8(output.stdout)?
            .lines()
            .any(|line| line.starts_with("codex") && line.contains("48%")))
    };
    // A session's CODEX_HOME may be another account's: the built-in codex stays the primary.
    assert!(!codex_line("CODEX_HOME")?);
    // A main login moved elsewhere is declared explicitly.
    assert!(codex_line("ROOMIA_PRIMARY_CODEX_DIR")?);
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn concurrent_instances_keep_separate_locks_sessions_and_costs() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    trust_fixture(&room, home)?;
    for name in ["codex2", "codex3"] {
        fs::create_dir(home.join(name))?;
    }
    for (name, used) in [(".codex", 12), ("codex2", 32), ("codex3", 63)] {
        let sessions = home.join(name).join("sessions");
        fs::create_dir_all(&sessions)?;
        fs::write(
            sessions.join("rollout-fixture.jsonl"),
            json!({
                "timestamp": Utc::now(), "rate_limits": {"primary": {"used_percent": used}}
            })
            .to_string(),
        )?;
    }
    fs::write(
        room.path().join("routing.toml"),
        // Senior calls share the workspace lock by default, and these two must run together.
        "[codex2]\nadapter = 'codex'\nconfig_dir = '~/codex2'\nsandbox = 'off'\nrole = 'senior'\n\
         [codex3]\nadapter = 'codex'\nconfig_dir = '~/codex3'\nsandbox = 'off'\nrole = 'senior'\n",
    )?;
    confirm_fixture_senior(&room, home)?;
    let fake = home.join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
case "$CODEX_HOME" in
    "$HOME/codex2") name=codex2 ;;
    "$HOME/codex3") name=codex3 ;;
    *) exit 2 ;;
esac
test "$ROOMIA_DELEGATE" = "0" || exit 3
printf '%s\n' "$@" > "$CODEX_HOME/args"
: > "$CODEX_HOME/started"
for attempt in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
    if [ -f "$HOME/codex2/started" ] && [ -f "$HOME/codex3/started" ]; then
        printf '{"type":"thread.started","thread_id":"session-%s"}\n' "$name"
        printf '{"type":"item.completed","item":{"type":"agent_message","text":"%s"}}\n' "$name"
        printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":14,"output_tokens":4}}'
        exit 0
    fi
    /bin/sleep 0.1
done
exit 4
"#,
    )?;
    roomia_core::make_test_program(&fake)?;
    let start = cli(&room, home)
        .args(UNNAMED_CALL)
        .args(["--model=second-model", "--model-reason=Fixture."])
        .args(["codex2", "second", "--background"])
        .output()?;
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    let background: Value = serde_json::from_slice(&start.stdout)?;
    assert_eq!(background["agent"], "codex2");
    assert_eq!(background["account"], "codex2");
    let id = background["id"].as_str().unwrap();
    let result = cli(&room, home)
        .args(OUTSIDE_CALL)
        .args(["codex3", "third"])
        .output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let result = cli(&room, home)
        .args(["job", "wait", id, "--timeout", "5s"])
        .output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(room.session("codex2").as_deref(), Some("session-codex2"));
    assert_eq!(room.session("codex3").as_deref(), Some("session-codex3"));
    assert_eq!(room.session("codex"), None);
    for name in ["codex2", "codex3"] {
        assert!(room.path().join(format!(".{name}.lock")).is_file());
        let entry = room
            .cost_history()?
            .into_iter()
            .find(|entry| entry.agent == name)
            .unwrap();
        assert_eq!(entry.account.as_deref(), Some(name));
        let job: Value = serde_json::from_slice(&fs::read(
            room.path()
                .join("jobs")
                .join(format!("{}.json", entry.job.unwrap())),
        )?)?;
        assert_eq!(job["account"], name);
        assert_eq!(job["agent"], name);
    }
    assert!(!room.path().join(".codex.lock").exists());
    assert!(fs::read_to_string(home.join("codex2/args"))?.contains("-m\nsecond-model\n"));
    let mismatch = cli(&room, home)
        .args(OUTSIDE_CALL)
        .args(["codex3", "wrong instance", "--continue", id])
        .output()?;
    assert!(!mismatch.status.success());
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("belongs to codex2"));
    let resumed = cli(&room, home)
        .args(UNNAMED_CALL)
        .args(["auto", "same instance", "--continue", id])
        .output()?;
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert!(fs::read_to_string(home.join("codex2/args"))?.contains("resume\nsession-codex2\n"));
    let readings = transcript(&room, home, &[tool(1, "quota", json!({}))], false)?;
    let readings = data(&readings[0]);
    let quotas = readings["quotas"].as_array().unwrap();
    for (name, used) in [("codex", 12.0), ("codex2", 32.0), ("codex3", 63.0)] {
        let quota = quotas.iter().find(|quota| quota["agent"] == name).unwrap();
        assert_eq!(quota["windows"][0]["used"]["used_percent"], used);
    }
    Ok(())
}

#[test]
fn untrusted_codex_review_refuses_an_unregistered_config_dir() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    fs::create_dir(home.join("other"))?;
    fs::write(
        room.path().join("routing.toml"),
        "[reviewer]\nadapter = 'codex'\nconfig_dir = '~/other'\n",
    )?;
    let review = || {
        cli(&room, home)
            .args(OUTSIDE_CALL)
            .args(["reviewer", "Review the code", "--read-only", "--dry-run"])
            .output()
    };
    let output = review()?;
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("config_dir must match a linked Roomia codex account"),
        "{error}"
    );

    let registry = home.join(".config/roomia");
    fs::create_dir_all(&registry)?;
    fs::write(
        registry.join("accounts.json"),
        json!({"reviewer": {"service": "codex", "dir": home.join("other"), "scoped": true}})
            .to_string(),
    )?;
    let linked = review()?;
    assert!(linked.status.success(), "{linked:?}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn isolated_login_and_call_preserve_the_default_home() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    trust_fixture(&room, home)?;
    for name in [".claude", ".codex", "claude2", "codex2"] {
        fs::create_dir(home.join(name))?;
    }
    let originals = [
        (".claude/settings.json", b"{\"main\":true}\n".as_slice()),
        (".claude.json", b"{\"main\":true}\r\n"),
        (".codex/config.toml", b"main = true\r\n"),
        (".bashrc", b"# main bash config\n"),
        (".zshrc", b"# main zsh config\n"),
    ];
    for (path, contents) in originals {
        fs::write(home.join(path), contents)?;
    }
    let config = room.path().join("routing.toml");
    fs::write(
        &config,
        "\
        [codex2]\nadapter = 'codex'\nconfig_dir = '~/codex2'\nsandbox = 'off'\n\
        [claude2]\nadapter = 'claude'\nconfig_dir = '~/claude2'\nsandbox = 'off'\n",
    )?;
    let codex = home.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
test -z "$OPENAI_API_KEY" || exit 3
if [ "$1" = "login" ]; then
    printf 'login\n' > "$CODEX_HOME/config.toml"
else
    test "$CODEX_HOME" = "$HOME/codex2" || exit 2
    printf 'call\n' >> "$CODEX_HOME/config.toml"
    printf '%s\n' '{"type":"thread.started","thread_id":"second-codex"}'
    printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"ok"}}'
fi
"#,
    )?;
    let claude = home.join("claude");
    fs::write(
        &claude,
        r#"#!/bin/sh
test -z "$CLAUDE_CODE_OAUTH_TOKEN" || exit 3
if [ "$1" = "auth" ]; then
    printf 'login\n' > "$CLAUDE_CONFIG_DIR/settings.json"
else
    test "$CLAUDE_CONFIG_DIR" = "$HOME/claude2" || exit 2
    printf 'call\n' >> "$CLAUDE_CONFIG_DIR/settings.json"
    printf '%s\n' '{"type":"result","session_id":"second-claude","result":"ok"}'
fi
"#,
    )?;
    for path in [codex, claude] {
        roomia_core::make_test_program(path)?;
    }
    for (instance, file) in [("codex2", "config.toml"), ("claude2", "settings.json")] {
        let command = || {
            let mut command = cli(&room, home);
            command
                .env("CODEX_HOME", home.join(".codex"))
                .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
                .env("OPENAI_API_KEY", "inherited")
                .env("CLAUDE_CODE_OAUTH_TOKEN", "inherited");
            command
        };
        for args in [
            &["login", instance, "--yes"][..],
            &[
                "call",
                "--plan=none",
                "--reason=standalone: fixture work.",
                "--shell-free=fixture work",
                "--read=.",
                "--model=fixture",
                "--model-reason=Fixture.",
                instance,
                "say ok",
            ][..],
        ] {
            let output = command().args(args).output()?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert_eq!(fs::read(home.join(instance).join(file))?, b"login\ncall\n");
    }
    for (path, contents) in originals {
        assert_eq!(fs::read(home.join(path))?, contents);
    }
    for (adapter, path) in [
        ("codex", "~/.codex"),
        ("claude", "~/.claude"),
        ("codex", "~/linked-main"),
    ] {
        if path == "~/linked-main" {
            std::os::unix::fs::symlink(home.join(".codex"), home.join("linked-main"))?;
        }
        fs::write(
            &config,
            format!("[second]\nadapter = '{adapter}'\nconfig_dir = '{path}'\n"),
        )?;
        let output = cli(&room, home)
            .args(["login", "second", "--yes"])
            .output()?;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("overlaps the main login"));
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn routes_instances_and_requires_opt_in_for_sibling_failover() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    trust_fixture(&room, home)?;
    fs::create_dir(home.join("second"))?;
    fs::write(
        room.path().join("routing.toml"),
        "\
        [codex]\nsandbox = 'off'\n\
        [codex2]\nadapter = 'codex'\nconfig_dir = '~/second'\nlabel = 'Work'\nweight = 10\nsandbox = 'off'\n\
        [codex-review]\nadapter = 'codex'\nweight = 1\n",
    )?;
    let codex = home.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
if [ "$CODEX_HOME" = "$HOME/second" ]; then
    printf '%s\n' '{"type":"turn.failed","error":{"message":"quota exceeded"}}'
    exit 1
fi
: > "$HOME/primary-ran"
printf '%s\n' '{"type":"thread.started","thread_id":"primary"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"primary reply"}}'
"#,
    )?;
    roomia_core::make_test_program(&codex)?;
    fs::create_dir(room.path().join("agents"))?;
    fs::write(
        room.path().join("agents/codex2.md"),
        "A note for this instance.\n",
    )?;
    fs::write(home.join("outside-card"), "outside the room")?;
    std::os::unix::fs::symlink(
        home.join("outside-card"),
        room.path().join("agents/codex.md"),
    )?;
    let call = tool(
        1,
        "call_agent",
        json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"auto","task":"Format files"}),
    );
    let responses = transcript(
        &room,
        home,
        &[
            call.clone(),
            tool(2, "room_status", json!({})),
            tool(3, "agent_manual", json!({"agent":"codex2"})),
            tool(
                4,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"claude9","task":"Format files"}),
            ),
            tool(5, "agent_manual", json!({"agent":"codex"})),
        ],
        false,
    )?;
    assert!(content(&responses[0]).contains("quota exceeded"));
    assert!(!home.join("primary-ran").exists());
    let status = data(&responses[1]);
    let codex_quota = &status["quotas"][0];
    assert_eq!(codex_quota["agents"], json!(["codex", "codex-review"]));
    let second = status["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["agent"] == "codex2")
        .unwrap();
    assert_eq!(second["adapter"], "codex");
    assert_eq!(second["label"], "Work");
    let card = data(&responses[2])["card"].as_str().unwrap().to_owned();
    assert!(card.contains("Best tokens-per-task") && card.contains("A note for this instance."));
    assert!(content(&responses[3]).contains("Run `roomia account add claude` in a terminal."));
    assert!(!content(&responses[4]).contains("outside the room"));
    let manual = cli(&room, home).args(["agents", "--manual"]).output()?;
    assert!(
        manual.status.success(),
        "{}",
        String::from_utf8_lossy(&manual.stderr)
    );
    let index: Value = serde_json::from_slice(&manual.stdout)?;
    assert!(
        index["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["agent"] == "codex2")
    );
    fs::write(
        room.path().join("room.toml"),
        "[accounts]\nfailover = true\n",
    )?;
    let responses = transcript(&room, home, &[call], false)?;
    let result = data(&responses[0]);
    assert_eq!(result["agent"], "codex");
    assert!(
        result["warning"]
            .as_str()
            .unwrap()
            .contains("OpenAI forbids circumventing rate limits")
    );
    assert!(home.join("primary-ran").exists());
    Ok(())
}

#[test]
fn account_setup_registers_only_the_current_room_until_linked() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let first = Room::init(home.join("first"))?;
    let second = Room::init(home.join("second"))?;
    let routing = first.path().join("routing.toml");
    fs::write(
        &routing,
        "# Keep this comment.\n[codex2]\nadapter = 'codex'\n",
    )?;
    let output = cli(&first, home)
        .args([
            "account",
            "add",
            "codex",
            "--yes",
            "--no-login",
            "--label",
            "Work",
        ])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = fs::read_to_string(&routing)?;
    assert!(text.starts_with("# Keep this comment."));
    assert!(text.contains("[codex3]") && text.contains("label = \"Work\""));
    let output = cli(&second, home)
        .args(OUTSIDE_CALL)
        .args(["codex3", "unlinked"])
        .output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("account link codex3"));
    let run = |args: &[&str]| -> Result<()> {
        let output = cli(&second, home).args(args).output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    run(&["account", "link", "codex3"])?;
    let second_config = second.path().join("routing.toml");
    assert!(fs::read_to_string(&second_config)?.contains("[codex3]"));
    run(&["account", "remove", "codex3"])?;
    assert!(!fs::read_to_string(second_config)?.contains("[codex3]"));
    assert!(home.join(".config/roomia/accounts/codex3").is_dir());
    assert_eq!(fs::read_to_string(routing)?, text);
    Ok(())
}

#[test]
fn a_renamed_account_links_and_unlinks_by_its_id() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let first = Room::init(home.join("first"))?;
    let second = Room::init(home.join("second"))?;
    let run = |room: &Room, args: &[&str]| -> Result<()> {
        let output = cli(room, home).args(args).output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    run(&first, &["account", "add", "codex", "--yes", "--no-login"])?;
    run(&first, &["account", "rename", "codex2", "work"])?;
    run(&second, &["account", "link", "work"])?;
    let routing = second.path().join("routing.toml");
    let text = fs::read_to_string(&routing)?;
    assert!(
        text.contains("[codex2]") && !text.contains("[work]"),
        "{text}"
    );
    run(&second, &["account", "remove", "work"])?;
    assert!(!fs::read_to_string(&routing)?.contains("[codex2]"));
    assert!(home.join(".config/roomia/accounts/codex2").is_dir());
    Ok(())
}

#[test]
fn open_prints_a_workspace_lock_note_separately_from_the_command() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path())?;
    room.set_session("opencode", "fixture")?;
    let output = roomia_command(dir.path())
        .arg("--room")
        .arg(room.path())
        .args(["open", "opencode"])
        .output()?;
    assert!(output.status.success());
    assert!(
        String::from_utf8(output.stdout)?
            .trim()
            .ends_with(" open opencode --run")
    );
    assert!(
        String::from_utf8(output.stderr)?
            .contains("Interactive sessions do not take workspace locks")
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn open_refuses_claude_and_codex_agent_sessions_in_a_user_terminal() -> Result<()> {
    let fixture = fixture_dir()?;
    let home = fixture.path();
    let room = Room::init(home.join("room"))?;
    write_quota_fixture(&room, home, 50)?;
    let routing = room.path().join("routing.toml");
    let mut settings = fs::read_to_string(&routing)?;
    for (agent, alias) in [("claude", "writer"), ("codex", "reader")] {
        fs::create_dir(home.join(alias))?;
        fs::write(home.join(alias).join(".env"), "untrusted")?;
        settings.push_str(&format!(
            "[{alias}]\nadapter = '{agent}'\nconfig_dir = '~/{alias}'\n"
        ));
        write_fixture_script(&home.join(agent), "#!/bin/sh\n: > \"$HOME/launched\"\n")?;
    }
    fs::write(routing, settings)?;
    for agent in ["claude", "codex", "writer", "reader"] {
        room.set_session(agent, "fixture")?;
        let output = terminal_output(cli(&room, home).args(["open", agent, "--run"]))?;
        assert!(!output.status.success());
        assert!(!home.join("launched").exists(), "{agent}");
        let stderr = String::from_utf8(output.stderr)?;
        assert!(
            stderr.contains(&format!("roomia call {agent} \"...\" --continue JOB")),
            "{stderr}"
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn open_rejects_agent_terminals() -> Result<()> {
    let fixture = fixture_dir()?;
    let home = fixture.path();
    let room = Room::init(home.join("room"))?;
    write_quota_fixture(&room, home, 50)?;
    room.set_session("codex", "fixture")?;
    for (marker, value) in [
        ("ROOMIA_ROLE", "senior"),
        ("ROOMIA_LEADER", "claude"),
        ("CLAUDECODE", "1"),
        ("CODEX_THREAD_ID", "fixture-thread"),
    ] {
        // The marker stays in the terminal owner's environment.
        let open = terminal_output(
            cli(&room, home)
                .env(marker, value)
                .args(["open", "codex", "--run"]),
        )?;
        assert!(!open.status.success());
        assert!(String::from_utf8(open.stderr)?.contains("outside agent"));
    }
    Ok(())
}

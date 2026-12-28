use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use anyhow::Result;
use chrono::{TimeDelta, Utc};
use roomia_core::TestStateHome;
use serde_json::json;

fn roomia(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_roomia"));
    command
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("PATH", home)
        .env("TMPDIR", home)
        .env("TZ", "UTC")
        .current_dir(home);
    command
}

/// Keeps in-process calls in the state folder `roomia` gives the child.
fn state_home(home: &Path) -> TestStateHome {
    TestStateHome::set(home.join(".local/state"))
}

fn statusline(home: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    run_statusline(roomia(home), args, input)
}

fn run_statusline(mut command: Command, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(input)?;
    let output = child.wait_with_output()?;
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    Ok(output)
}

#[test]
fn app_statusline_records_raw_input_and_saves_the_leaders_reading() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let home = root.path();
    let room = home.join(".roomia");
    fs::create_dir_all(room.join("jobs"))?;
    fs::write(room.join("room.toml"), "[statusline]\nicons = 'text'\n")?;
    let config = home.join(".config/roomia");
    fs::create_dir_all(&config)?;
    fs::write(config.join("budgets"), "claude 50 70 50 90\n")?;
    let now = Utc::now();
    fs::write(
        room.join("jobs/job01.json"),
        json!({
            "id": "job01", "chair": 1, "agent": "codex", "status": "done",
            "started": now - TimeDelta::seconds(3), "finished": now
        })
        .to_string(),
    )?;
    let report = json!({
        "cwd": home,
        "session_id": "app-session",
        "cost": {"total_api_duration_ms": 1200},
        "rate_limits": {"five_hour": {
            "used_percentage": 42, "resets_at": (now + TimeDelta::hours(4)).timestamp()
        }}
    });
    let payload = format!(" \n{}\n\n", serde_json::to_string_pretty(&report)?);
    let args = ["statusline", "--no-color"];
    let record = home.join("app-status.json");
    fs::write(&record, "previous report")?;
    let mut app = roomia(home);
    app.env("ROOMIA_APP", "1").env("ROOMIA_APP_RECORD", &record);
    assert!(
        run_statusline(app, &args, payload.as_bytes())?
            .stdout
            .is_empty()
    );
    assert_eq!(fs::read(&record)?, payload.as_bytes());

    let cache = home.join(".cache/roomia");
    assert!(fs::read_to_string(cache.join("claude-rate.json"))?.contains("0.42"));
    let history = fs::read_dir(cache.join("readings"))?
        .next()
        .unwrap()?
        .path();
    assert_eq!(roomia_core::burn::load(&history).len(), 1);

    let mut app_without_record = roomia(home);
    app_without_record.env("ROOMIA_APP", "1");
    assert!(
        run_statusline(app_without_record, &args, payload.as_bytes())?
            .stdout
            .is_empty()
    );

    let unused = home.join("unused.json");
    let mut terminal = roomia(home);
    terminal.env("ROOMIA_APP_RECORD", &unused);
    let output = run_statusline(terminal, &args, payload.as_bytes())?;
    assert!(!unused.exists());
    let text = String::from_utf8(output.stdout)?;
    assert!(text.starts_with("cx #1F 3s · 1 unread · "), "{text}");
    assert!(text.contains("5 h 42% (cap 70)"), "{text}");
    Ok(())
}

#[test]
fn app_statusline_record_names_a_configured_compact_window() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let home = root.path();
    let record = home.join("app-status.json");
    let payload = json!({"context_window": {"total_input_tokens": 90000}}).to_string();
    let report = |vars: &[(&str, &str)]| -> Result<Vec<u8>> {
        let mut app = roomia(home);
        app.env("ROOMIA_APP", "1")
            .env("ROOMIA_APP_RECORD", &record)
            .envs(vars.iter().copied());
        run_statusline(app, &["statusline", "--no-color"], payload.as_bytes())?;
        Ok(fs::read(&record)?)
    };

    let window = ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "300000");
    let saved: serde_json::Value = serde_json::from_slice(&report(&[window])?)?;
    assert_eq!(saved["roomia_auto_compact_window"], 300000);
    assert_eq!(saved["context_window"]["total_input_tokens"], 90000);

    for vars in [
        &[][..],
        &[("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "auto")],
        &[("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "5000")],
        &[window, ("DISABLE_AUTO_COMPACT", "1")],
        &[window, ("DISABLE_COMPACT", "true")],
    ] {
        assert_eq!(report(vars)?, payload.as_bytes(), "{vars:?}");
    }
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn app_statusline_still_updates_the_leaders_session() -> Result<()> {
    use roomia_core::leaders::{self, Record};

    let root = roomia_core::canonical_tempdir()?;
    let home = roomia_core::platform::os::fs::canonicalize(root.path())?;
    let room = home.join(".roomia");
    let leaders_dir = home.join(".local/state/roomia/leaders");
    let status_path = home.join("app-status.json");
    fs::write(home.join("codex"), "#!/bin/sh\nexit 0\n")?;
    roomia_core::make_test_program(home.join("codex"))?;
    let transcript = home.join("session.jsonl");
    let run = leaders::new_run_id();
    // Register the hook as the leader while it waits for the report on stdin.
    let mut child = roomia(&home)
        .arg("statusline")
        .env(leaders::RUN_VAR, &run)
        .env("ROOMIA_APP", "1")
        .env("ROOMIA_APP_RECORD", &status_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let record = leaders::write(
        &leaders_dir,
        &Record {
            room: room.clone(),
            account: "claude".into(),
            program: "claude".into(),
            pid,
            birth: leaders::birth(pid),
            wrapper: pid,
            run,
            session: None,
            transcript: None,
            workspace: home.clone(),
            started: Utc::now(),
            resumed: None,
            fork: false,
            picked: false,
            room_id: None,
        },
    )?;
    let payload = serde_json::to_vec(&json!({
        "session_id": "reported-session",
        "transcript_path": transcript
    }))?;
    child.stdin.take().unwrap().write_all(&payload)?;
    let output = child.wait_with_output()?;
    assert!(output.status.success(), "{output:?}");
    assert!(
        output.stdout.is_empty() && output.stderr.is_empty(),
        "{output:?}"
    );
    assert_eq!(fs::read(status_path)?, payload);
    let updated: Record = serde_json::from_slice(&fs::read(record)?)?;
    assert_eq!(updated.session.as_deref(), Some("reported-session"));
    assert_eq!(updated.transcript.as_deref(), Some(transcript.as_path()));
    let saved = leaders::last_session(&leaders_dir, &room).unwrap();
    assert_eq!(saved.session.as_deref(), Some("reported-session"));
    Ok(())
}

#[test]
fn discovers_rooms_and_stays_silent_on_garbage_or_missing_room() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let home = root.path();
    let room = home.join("project/.roomia");
    let other = home.join("elsewhere");
    fs::create_dir_all(room.join("jobs"))?;
    fs::create_dir_all(other.join("jobs"))?;
    let entry = |id: &str, chair| {
        serde_json::to_vec(&json!({
            "id":id, "chair":chair, "agent":"codex", "started":Utc::now(), "status":"running",
        }))
    };
    fs::write(room.join("jobs/prj01.json"), entry("prj01", 1)?)?;
    fs::write(other.join("jobs/oth01.json"), entry("oth01", 2)?)?;
    let input = serde_json::to_vec(&json!({
        "workspace":{"project_dir":home.join("project")},"cwd":home
    }))?;
    let args = ["statusline", "--no-color"];
    assert!(statusline(home, &args, &input)?.stdout.is_empty());
    fs::write(room.join("routing.toml"), "")?;
    assert!(
        statusline(home, &args, &input)?
            .stdout
            .starts_with("cx #1 ".as_bytes())
    );
    let cwd = serde_json::to_vec(&json!({"cwd":home.join("project")}))?;
    assert!(
        statusline(home, &args, &cwd)?
            .stdout
            .starts_with("cx #1 ".as_bytes())
    );
    let explicit = [
        "statusline",
        "--room",
        other.to_str().unwrap(),
        "--no-color",
    ];
    assert!(
        statusline(home, &explicit, &input)?
            .stdout
            .starts_with("cx #2 ".as_bytes())
    );
    assert!(statusline(home, &explicit, b"{garbage")?.stdout.is_empty());
    Ok(())
}

#[test]
fn standalone_shows_jobs_and_codex_quota_without_ingesting_stdin() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let home = root.path();
    let _state = state_home(home);
    let room = roomia_core::room::Room::init(home.join(".roomia"))?;
    let sessions = home.join("leader/sessions");
    fs::create_dir_all(&sessions)?;
    let now = Utc::now();
    fs::write(
        sessions.join("rollout-leader.jsonl"),
        json!({"timestamp": now, "payload": {"rate_limits": {
            "primary": {"used_percent": 84, "resets_at": now + TimeDelta::hours(2)}
        }}})
        .to_string(),
    )?;
    fs::create_dir_all(room.path().join("jobs"))?;
    fs::write(
        room.path().join("jobs/job01.json"),
        json!({
            "id": "job01", "chair": 1, "agent": "claude", "status": "done",
            "started": now - TimeDelta::minutes(1), "finished": now
        })
        .to_string(),
    )?;
    let output = |args: &[&str], input: &[u8]| -> Result<String> {
        let mut child = roomia(home)
            .args(args)
            .env("ROOMIA_LEADER", "codex")
            .env("ROOMIA_LEADER_DIR", home.join("leader"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(input)?;
        let output = child.wait_with_output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    };
    let payload = json!({"rate_limits": {"five_hour": {
        "used_percentage": 99, "resets_at": (now + TimeDelta::hours(4)).timestamp()
    }}})
    .to_string();
    let args = ["statusline", "--standalone", "--no-color"];
    let text = output(&args, payload.as_bytes())?;
    let account = format!("codex ({})", home.join("leader").display());
    assert!(text.contains("#1F") && text.contains("1 unread"), "{text}");
    assert!(text.contains(&format!("{account} 5 h 84%")), "{text}");
    assert!(!home.join(".cache/roomia/claude-rate.json").exists());

    let brief = output(&["briefing"], b"")?;
    assert!(
        brief.contains(&format!("{account} (leader): 5h 84%")),
        "{brief}"
    );
    assert!(brief.contains("posture conserve"), "{brief}");

    fs::write(
        room.path().join("room.toml"),
        "[statusline]\nquota = false\n",
    )?;
    let text = output(&args, b"")?;
    assert!(text.contains("#1F") && text.contains("1 unread"), "{text}");
    assert!(!text.contains(&account), "{text}");
    Ok(())
}

#[test]
fn standalone_keeps_an_unlinked_opencode_directory_separate_from_primary() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let home = root.path();
    let _state = state_home(home);
    roomia_core::room::Room::init(home.join(".roomia"))?;
    let now = Utc::now();
    let cache = home.join(".cache/roomia");
    fs::create_dir_all(&cache)?;
    fs::write(
        cache.join("opencode-quota.json"),
        json!({"hit_at": now, "limited_until": now + TimeDelta::hours(2)}).to_string(),
    )?;
    let dir = home.join("opencode-profile");
    fs::create_dir(&dir)?;
    let mut command = roomia(home);
    command
        .args(["statusline", "--standalone"])
        .env("ROOMIA_LEADER", "opencode");
    let primary = command.output()?;
    assert!(primary.status.success());
    let primary = String::from_utf8(primary.stdout)?;
    assert!(primary.contains("opencode Free limited until"), "{primary}");
    let separate = command.env("ROOMIA_LEADER_DIR", &dir).output()?;
    assert!(separate.status.success());
    let separate = String::from_utf8(separate.stdout)?;
    assert!(
        separate.contains(&format!(
            "opencode ({}) No learned OpenCode free allowance",
            dir.display()
        )),
        "{separate}"
    );
    Ok(())
}

#[test]
fn leader_session_share_reaches_status_and_route() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let home = root.path();
    let room = roomia_core::room::Room::init(home.join("room"))?;
    fs::write(home.join("codex"), "#!/bin/sh\nexit 0\n")?;
    roomia_core::make_test_program(home.join("codex"))?;
    let transcript = home.join("session.jsonl");
    fs::write(
        &transcript,
        r#"{"type":"assistant","message":{"usage":{"input_tokens":123,"output_tokens":45}}}"#,
    )?;
    let now = Utc::now();
    let report = |duration, five, weekly| {
        let payload = json!({
            "cwd":room.path(),
            "session_id":"leader-session",
            "transcript_path":transcript,
            "cost":{"total_api_duration_ms":duration},
            "rate_limits":{
                "five_hour":{"used_percentage":five,"resets_at":now + TimeDelta::hours(4)},
                "seven_day":{"used_percentage":weekly,"resets_at":now + TimeDelta::days(6)},
            }
        });
        statusline(
            home,
            &["--room", room.path().to_str().unwrap(), "statusline"],
            &serde_json::to_vec(&payload)?,
        )
    };
    let command = |args: &[&str]| -> Result<String> {
        let output = roomia(home)
            .env("CLAUDECODE", "1")
            .arg("--room")
            .arg(room.path())
            .args(args)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    };
    report(100, 42, 81)?;
    let status = command(&["status"])?;
    assert!(status.contains("Leader session "), "{status}");
    assert!(!status.contains("observed quota use"), "{status}");
    report(200, 45, 82)?;
    report(200, 90, 99)?;
    for text in [
        command(&["status"])?,
        command(&["route", "Review the parser"])?,
    ] {
        assert!(text.contains("123 in · 0 cached · 45 out"), "{text}");
        assert!(text.contains("5 h 3.0% · weekly 1.0%"), "{text}");
    }
    Ok(())
}

#[test]
fn saves_the_leaders_quota_even_when_there_are_no_jobs() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let home = root.path();
    let room = home.join(".roomia");
    fs::create_dir(&room)?;
    fs::write(room.join("room.toml"), "")?;
    let now = Utc::now();
    let five = now + TimeDelta::hours(4);
    let seven = now + TimeDelta::days(6);
    let payload = serde_json::to_vec(&json!({
        "cwd":home,
        "session_id":"leader-session",
        "cost":{"total_api_duration_ms":1200},
        "rate_limits":{
            "five_hour":{"used_percentage":42,"resets_at":five.timestamp()},
            "seven_day":{"used_percentage":81,"resets_at":seven},
        }
    }))?;
    assert!(
        statusline(home, &["statusline"], &payload)?
            .stdout
            .is_empty()
    );
    let quota = roomia(home)
        .args(["--room", room.to_str().unwrap(), "quota"])
        .output()?;
    assert!(quota.status.success());
    let quota = String::from_utf8(quota.stdout)?;
    assert!(
        quota
            .lines()
            .any(|line| line.starts_with("claude") && line.contains("42%"))
    );
    assert!(
        quota
            .lines()
            .any(|line| line.starts_with("claude") && line.contains("81%"))
    );
    let cache = home.join(".cache/roomia/claude-rate.json");
    let original = fs::read(&cache)?;
    assert_eq!(original.iter().filter(|&&byte| byte == b'\n').count(), 2);
    statusline(home, &["statusline"], &payload)?;
    assert_eq!(fs::read(cache)?, original);
    let config = home.join(".config/roomia");
    fs::create_dir_all(&config)?;
    fs::write(config.join("budgets"), "claude 50 70 50 90\n")?;
    let output = statusline(home, &["statusline"], &payload)?;
    let text = String::from_utf8(output.stdout)?;
    assert!(text.contains("5 h 42% (cap 70)"), "{text}");
    assert!(text.contains("weekly 81% (cap 90)"), "{text}");
    Ok(())
}

#[test]
fn saves_the_leaders_quota_from_a_folder_without_a_room() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let home = root.path();
    let elsewhere = home.join("notes");
    fs::create_dir(&elsewhere)?;
    let payload = serde_json::to_vec(&json!({
        "workspace": {"project_dir": elsewhere}, "cwd": elsewhere,
        "session_id": "elsewhere-session",
        "cost": {"total_api_duration_ms": 1200},
        "rate_limits": {"five_hour": {
            "used_percentage": 37, "resets_at": (Utc::now() + TimeDelta::hours(2)).timestamp()
        }}
    }))?;
    assert!(
        statusline(home, &["statusline"], &payload)?
            .stdout
            .is_empty()
    );
    let cache = fs::read_to_string(home.join(".cache/roomia/claude-rate.json"))?;
    assert!(cache.contains("0.37"));
    Ok(())
}

#[test]
fn caches_claude_statusline_readings_per_account() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let home = root.path();
    let _state = state_home(home);
    let room = roomia_core::room::Room::init(home.join(".roomia"))?;
    let second = home.join("second");
    fs::create_dir(&second)?;
    fs::write(
        room.path().join("routing.toml"),
        "[claude2]\nadapter = 'claude'\nconfig_dir = '~/second'\n\
         [claude-review]\nadapter = 'claude'\n",
    )?;
    let reset = (Utc::now() + TimeDelta::hours(4)).timestamp();
    let reading = |used| {
        serde_json::to_vec(&json!({
            "cwd": home,
            "session_id": "account-session",
            "cost": {"total_api_duration_ms": 1200},
            "rate_limits": {"five_hour": {
                "used_percentage": used, "resets_at": reset
            }}
        }))
    };
    statusline(home, &["statusline"], &reading(21)?)?;
    let mut child = roomia(home)
        .arg("statusline")
        .env("CLAUDE_CONFIG_DIR", &second)
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(&reading(66)?)?;
    assert!(child.wait()?.success());
    let output = roomia(home)
        .arg("--room")
        .arg(room.path())
        .arg("quota")
        .output()?;
    assert!(output.status.success());
    let output = String::from_utf8(output.stdout)?;
    assert!(
        output
            .lines()
            .any(|line| line.starts_with("claude (claude-review)") && line.contains("21%"))
    );
    assert!(
        output
            .lines()
            .any(|line| line.starts_with("claude2 ") && line.contains("66%"))
    );
    Ok(())
}

/// A leader session running from `~/.claude-claude2` (the owner's interactive launcher) is the
/// registered account claude2, not an unknown account or the primary: its status line reading
/// lands on claude2, the briefing names it as the leader and lists the primary as an agent.
#[test]
fn recognises_a_leader_running_from_an_interactive_dir_of_an_account() -> Result<()> {
    let root = roomia_core::canonical_tempdir()?;
    let home = root.path();
    let _state = state_home(home);
    let room = roomia_core::room::Room::init(home.join("project/.roomia"))?;
    let jobs_dir = home.join(".config/roomia/accounts/claude2");
    fs::create_dir_all(&jobs_dir)?;
    fs::create_dir_all(home.join(".claude"))?;
    fs::create_dir_all(home.join(".claude-claude2"))?;
    fs::write(
        home.join(".config/roomia/accounts.json"),
        json!({"claude2": {"service": "claude", "dir": jobs_dir, "auth": "login"}}).to_string(),
    )?;
    let bin = home.join("bin");
    fs::create_dir(&bin)?;
    fs::write(bin.join("claude"), "#!/bin/sh\nexit 0\n")?;
    roomia_core::make_test_program(bin.join("claude"))?;
    let reset = (Utc::now() + TimeDelta::hours(4)).timestamp();
    let reading = |used| {
        serde_json::to_vec(&json!({
            "cwd": home,
            "session_id": "interactive-session",
            "cost": {"total_api_duration_ms": 1200},
            "rate_limits": {"five_hour": {
                "used_percentage": used, "resets_at": reset
            }}
        }))
    };
    let account_cli = |envs: &[(&str, &Path)]| {
        let mut command = roomia(home);
        command.env("PATH", &bin);
        for (key, value) in envs {
            command.env(key, value);
        }
        command
    };
    statusline(home, &["statusline"], &reading(21)?)?;
    let mut child = account_cli(&[("CLAUDE_CONFIG_DIR", &home.join(".claude-claude2"))])
        .arg("statusline")
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(&reading(66)?)?;
    assert!(child.wait()?.success());
    // Each account's readings also go to its history, for the leader's burn rate.
    let histories: Vec<_> = fs::read_dir(home.join(".cache/roomia/readings"))?
        .map(|entry| fs::read_to_string(entry?.path()))
        .collect::<std::io::Result<_>>()?;
    assert_eq!(histories.len(), 2, "{histories:?}");
    assert!(
        histories.iter().any(|text| text.contains("\"used\":66")),
        "{histories:?}"
    );

    // Run from claude2's session: the built-in claude still means the primary account.
    let quota = account_cli(&[("CLAUDE_CONFIG_DIR", &home.join(".claude-claude2"))])
        .arg("--room")
        .arg(room.path())
        .arg("quota")
        .output()?;
    let quota = String::from_utf8(quota.stdout)?;
    assert!(
        quota
            .lines()
            .any(|line| line.starts_with("claude2 ") && line.contains("66%")),
        "{quota}"
    );
    assert!(
        quota
            .lines()
            .any(|line| line.starts_with("claude ") && line.contains("21%")),
        "{quota}"
    );

    let briefing = |envs: &[(&str, &Path)]| -> Result<String> {
        let output = account_cli(envs)
            .arg("--room")
            .arg(room.path())
            .args(["briefing", "--leader", "claude"])
            .output()?;
        assert!(output.status.success(), "{output:?}");
        Ok(String::from_utf8(output.stdout)?)
    };
    let text = briefing(&[("CLAUDE_CONFIG_DIR", &home.join(".claude-claude2"))])?;
    assert!(text.contains("\nclaude2 (leader): 5h 66%"), "{text}");
    let agents = text
        .lines()
        .find(|line| line.starts_with("Agents:"))
        .unwrap_or_default();
    assert!(agents.contains("claude (primary) 5h 21%"), "{text}");
    assert!(!agents.contains("claude2"), "{text}");

    // `roomia lead claude2` names the account outright; the primary's own session is the primary.
    let text = briefing(&[("ROOMIA_LEADER", Path::new("claude2"))])?;
    assert!(text.contains("\nclaude2 (leader): 5h 66%"), "{text}");
    let text = briefing(&[])?;
    assert!(
        text.contains("\nclaude (primary, leader): 5h 21%"),
        "{text}"
    );
    assert!(text.contains("claude2 5h 66%"), "{text}");

    // Names chosen once for every room, the primary's included; the role only adds a mark, and
    // a name is accepted wherever the id is.
    for (id, new) in [("claude", "mat"), ("claude2", "work")] {
        let output = account_cli(&[])
            .args(["account", "rename", id, new])
            .output()?;
        assert!(output.status.success(), "{output:?}");
    }
    let refused = account_cli(&[])
        .args(["account", "rename", "work", "claude"])
        .output()?;
    assert!(!refused.status.success(), "{refused:?}");
    let text = briefing(&[("ROOMIA_LEADER", Path::new("work"))])?;
    assert!(text.contains("\nwork (leader): 5h 66%"), "{text}");
    assert!(text.contains("mat (primary) 5h 21%"), "{text}");
    let text = briefing(&[("CLAUDE_CONFIG_DIR", &home.join(".claude-claude2"))])?;
    assert!(text.contains("\nwork (leader): 5h 66%"), "{text}");
    let quota = account_cli(&[])
        .arg("--room")
        .arg(room.path())
        .args(["quota", "work"])
        .output()?;
    let quota = String::from_utf8(quota.stdout)?;
    assert!(
        quota
            .lines()
            .any(|line| line.starts_with("work ") && line.contains("66%")),
        "{quota}"
    );
    Ok(())
}

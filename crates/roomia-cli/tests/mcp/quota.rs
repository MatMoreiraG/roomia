use super::*;

#[test]
fn quota_lists_unlinked_accounts_and_shows_both_levels() -> Result<()> {
    let temp = fixture_dir()?;
    let home = temp.path();
    let room = Room::init(home.join("room"))?;
    let config = home.join(".config/roomia");
    fs::create_dir_all(&config)?;
    let second = home.join("codex2");
    let third = home.join("codex3");
    fs::write(
        config.join("accounts.json"),
        json!({
            "codex2": {"service":"codex", "dir": second, "scoped": true},
            "codex3": {"service":"codex", "dir": third, "scoped": true}
        })
        .to_string(),
    )?;
    fs::write(
        config.join("budgets"),
        "# account weekly five_hour\ncodex2 50 80\ncodex3 45 70\n",
    )?;
    fs::write(
        room.path().join("routing.toml"),
        r#"
[codex-review]
adapter = "codex"
config_dir = "~/codex2"
limits = { five_hour = 75 }
"#,
    )?;
    for (dir, weekly) in [(home.join(".codex"), 12), (second, 52), (third, 31)] {
        let sessions = dir.join("sessions");
        fs::create_dir_all(&sessions)?;
        fs::write(
            sessions.join("rollout-quota.jsonl"),
            json!({"rate_limits":{
                "primary":{"used_percent": 20},
                "secondary":{"used_percent": weekly}
            }})
            .to_string(),
        )?;
    }

    let output = cli(&room, home).arg("quota").output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout)?;
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("codex2 "))
            .count(),
        1
    );
    assert!(text.contains("weekly 52% (cap 50)"));
    assert!(text.contains("5 h 20% (cap 75)"));
    assert!(text.contains("weekly 31% (cap 45)"));
    let outside = cli(&room, home).args(["quota", "codex3"]).output()?;
    assert!(outside.status.success());
    assert!(String::from_utf8(outside.stdout)?.contains("weekly 31% (cap 45)"));
    let responses = transcript(
        &room,
        home,
        &[
            tool(1, "quota", json!({})),
            tool(2, "quota", json!({"agent":"codex3"})),
            tool(3, "room_status", json!({})),
            tool(4, "agent_manual", json!({"agent":"codex-review"})),
        ],
        false,
    )?;
    for response in [&responses[0], &responses[2]] {
        let data = data(response);
        let quotas = data["quotas"].as_array().unwrap();
        let second = quotas
            .iter()
            .find(|item| item["account"] == "codex2")
            .unwrap();
        assert!(
            second["agents"]
                .as_array()
                .unwrap()
                .contains(&json!("codex-review"))
        );
        assert!(
            second["windows"][1]["display"]
                .as_str()
                .unwrap()
                .contains("weekly 52% (cap 50)")
        );
        assert_eq!(second["windows"][1]["share_used_percent"], 104.0);
        assert_eq!(second["windows"][0]["limit"]["cap"], 75);
        assert_eq!(second["windows"][1]["limit_reached"], true);
    }
    assert_eq!(data(&responses[1])["quotas"][0]["account"], "codex3");
    assert!(
        data(&responses[3])["quota"]
            .as_str()
            .unwrap()
            .contains("weekly 52% (cap 50)")
    );
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn named_and_auto_calls_observe_account_caps_even_in_an_untrusted_room() -> Result<()> {
    skip_without_nested_bwrap!();
    let temp = fixture_dir()?;
    let home = temp.path();
    let room = Room::init(home.join("room"))?;
    fs::write(
        room.path().join("routing.toml"),
        r#"
[codex]
weight = 9
limits = { weekly = 50 }

[codex-review]
adapter = "codex"
"#,
    )?;
    let sessions = home.join(".codex/sessions");
    fs::create_dir_all(&sessions)?;
    fs::write(
        sessions.join("rollout-cap.jsonl"),
        r#"{"rate_limits":{"secondary":{"used_percent":50}}}"#,
    )?;
    let codex = home.join("codex");
    fs::write(&codex, "#!/bin/sh\n: > \"$HOME/codex-was-run\"\nexit 1\n")?;
    let claude = home.join("claude");
    fs::write(
        &claude,
        r#"#!/bin/sh
printf '%s\n' '{"type":"result","session_id":"claude-session","result":"fallback reply"}'
"#,
    )?;
    for path in [codex, claude] {
        roomia_core::make_test_program(path)?;
    }
    let output = cli(&room, home)
        .args(OUTSIDE_CALL)
        .args(["codex", "review this"])
        .output()?;
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr)?;
    assert!(error.contains("codex.limits.weekly") && error.contains("routing.toml"));
    let responses = transcript(
        &room,
        home,
        &[
            tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex-review","task":"review this","role":"senior","background":true}),
            ),
            tool(
                2,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"auto","task":"review the architecture"}),
            ),
        ],
        false,
    )?;
    assert!(content(&responses[0]).contains("codex.limits.weekly"));
    assert_eq!(data(&responses[1])["text"], "fallback reply");
    assert_eq!(data(&responses[1])["account"], "claude");
    assert!(!home.join("codex-was-run").exists());
    let output = cli(&room, home)
        .args(OUTSIDE_CALL)
        .args(["auto", "review the architecture"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout)?.trim(), "fallback reply");
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn senior_token_warning_shows_only_on_failure_and_old_role_tables_are_ignored() -> Result<()> {
    skip_without_nested_bwrap!();
    let temp = fixture_dir()?;
    let home = temp.path();
    let room = Room::init(home.join("room"))?;
    // The test reads the background job in-process, which marks it read only outside a job
    // (`ROOMIA_ROLE`); allow it unread so the CLI call after it passes the lock either way.
    fs::write(room.path().join("room.toml"), "[leader]\nmax_unread = 1\n")?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nmodels = ['fixture']\n",
    )?;
    let codex = home.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
printf '%s\n' '{"type":"thread.started","thread_id":"big-job"}'
case "$*" in
*broken*)
  printf '%s\n' '{"type":"model.request.completed","usage":{"input_tokens":400000,"output_tokens":1000}}'
  printf '%s\n' '{"type":"turn.failed","error":{"message":"stream ended"}}'
  exit 1 ;;
esac
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"finished"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":400000,"output_tokens":1000}}'
"#,
    )?;
    roomia_core::make_test_program(codex)?;
    let call = tool(
        1,
        "call_agent",
        json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"big job on src/lib.rs; tests must pass","background":true}),
    );
    let responses = transcript(&room, home, &[call], false)?;
    let job = data(&responses[0]);
    let id = job["id"].as_str().unwrap();
    let result =
        roomia_core::jobs::Jobs::new(&room).wait(id, Some(std::time::Duration::from_secs(5)))?;
    assert_eq!(result["text"], "finished");
    assert_eq!(result["account"], "codex");
    // A large job that works gets no token warning.
    assert!(result.get("warnings").is_none(), "{result}");
    // A failed one names the threshold next to the failure.
    let output = cli(&room, home)
        .args(OUTSIDE_CALL)
        .args(["codex", "broken job"])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains("token warning threshold exceeded: 401000 > 300000")
            && stderr.contains("stream ended"),
        "{stderr}"
    );

    // Role tables in room.toml are ignored since the roles became fixed, so an old per-role cap
    // changes nothing: the same large job still works.
    fs::write(
        room.path().join("room.toml"),
        "[leader]\nmax_unread = 1\n[roles.senior]\nhard_max_tokens = 400000\n",
    )?;
    let output = cli(&room, home)
        .args(OUTSIDE_CALL)
        .args(["codex", "big job"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_job_that_fails_by_token_cap_timeout_or_a_429_names_the_files_it_wrote() -> Result<()> {
    skip_without_nested_bwrap!();
    let temp = fixture_dir()?;
    let home = temp.path();
    let room = Room::init(home.join("room"))?;
    let codex = home.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
echo report > deliverables/report.md
case "$*" in
*silent*) /bin/sleep 5 ;;
*limited*) echo 'ERROR: 429 usage limit reached' >&2; exit 1 ;;
esac
printf '%s\n' '{"type":"thread.started","thread_id":"big-job"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"finished"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":3100000,"output_tokens":1000}}'
"#,
    )?;
    roomia_core::make_test_program(codex)?;
    let output = cli(&room, home)
        .args(OUTSIDE_CALL)
        .args(["codex", "big job"])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains("hard token cap exceeded: 3101000 > 3000000"),
        "{stderr}"
    );
    assert!(stderr.contains("deliverables kept on disk"), "{stderr}");
    assert!(stderr.contains("deliverables/report.md"), "{stderr}");

    let output = cli(&room, home)
        .args(OUTSIDE_CALL)
        .args(["codex", "silent", "--timeout", "300ms"])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("without output"), "{stderr}");
    assert!(stderr.contains("usable result may exist"), "{stderr}");
    assert!(stderr.contains("deliverables/report.md"), "{stderr}");

    // A CLI that dies on the provider's 429 halfway also leaves its work reported.
    let output = cli(&room, home)
        .args(OUTSIDE_CALL)
        .args(["codex", "limited"])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("usage limit"), "{stderr}");
    assert!(stderr.contains("deliverables/report.md"), "{stderr}");
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn measured_quota_refuses_predicted_cap_crossings() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    let config = dir.path().join(".config/roomia");
    fs::create_dir_all(&config)?;
    let budgets = config.join("budgets");
    let cache = dir.path().join("cache/roomia");
    fs::create_dir_all(&cache)?;
    let reset = (Utc::now() + Duration::hours(2)).timestamp();
    let claude_readings = |usage| -> Result<()> {
        let reading = |window, utilization| {
            json!({
                "type":"rate_limit_event", "written_at": Utc::now(), "rate_limit_info":{
                    "rateLimitType":window, "utilization":utilization, "resetsAt":reset
                }
            })
        };
        fs::write(
            cache.join("claude-rate.json"),
            format!(
                "{}\n{}\n",
                reading("five_hour", usage),
                reading("seven_day", 0.20)
            ),
        )?;
        Ok(())
    };
    claude_readings(0.58)?;
    let fake = dir.path().join("claude");
    fs::write(
        &fake,
        r#"#!/bin/sh
echo ran >> runs
IFS= read -r event < reading
printf '%s\n' '{"type":"system","subtype":"init","session_id":"fixture"}' "$event" \
  '{"type":"result","result":"Done","usage":{"input_tokens":1000,"output_tokens":10}}'
"#,
    )?;
    roomia_core::make_test_program(&fake)?;
    let next_reading = |used| {
        fs::write(
            room.path().join("reading"),
            format!(
                "{}\n",
                json!({"type":"rate_limit_event", "rate_limit_info":{
                    "rateLimitType":"five_hour", "utilization":used, "resetsAt":reset
                }})
            ),
        )
    };
    for used in [0.62, 0.68, 0.84] {
        next_reading(used)?;
        let output = cli(&room, dir.path())
            .args(OUTSIDE_CALL)
            .args(["claude", "warm up"])
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let last = jobs
        .overview()?
        .into_iter()
        .find(|job| job["status"] == "done")
        .unwrap();
    let id = last["id"].as_str().unwrap();
    let record: Value =
        serde_json::from_slice(&fs::read(room.path().join(format!("jobs/{id}.json")))?)?;
    let observed = &record["quota_attempts"][0];
    assert_eq!(observed["account"], "claude");
    assert!(observed["before"]["used"].is_number());
    assert!(observed["after"]["used"].is_number());

    // The three samples are 4, 6, and 16 points. At 84%, the forecast reaches cap.
    fs::write(&budgets, "claude 100 100\n")?;
    let output = cli(&room, dir.path())
        .args(OUTSIDE_CALL)
        .args(["claude", "would reach cap"])
        .output()?;
    let error = String::from_utf8(output.stderr)?;
    assert!(
        !output.status.success() && error.contains("cap would be reached"),
        "{error}"
    );
    assert!(error.contains("6.0–16.0 points"), "{error}");

    let request = json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"claude", "task":"would reach cap", "background":false});
    let replies = transcript(&room, dir.path(), &[tool(1, "call_agent", request)], false)?;
    let error = content(&replies[0]);
    assert_eq!(replies[0]["result"]["isError"], true, "{error}");
    assert!(error.contains("cap would be reached"), "{error}");
    assert_eq!(
        fs::read_to_string(room.path().join("runs"))?
            .lines()
            .count(),
        3
    );

    next_reading(0.85)?;
    let output = cli(&room, dir.path())
        .args(OUTSIDE_CALL)
        .args(["claude", "override forecast", "--override-quota-prediction"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(room.path().join("runs"))?
            .lines()
            .count(),
        4
    );

    // Ranking still includes the preferred account because its current reading is below cap.
    // At dispatch the forecast refuses it and auto can try the other account.
    fs::create_dir(dir.path().join("alternate"))?;
    fs::write(
        room.path().join("routing.toml"),
        "[claude]\nweight = 20\nsandbox = 'off'\n\
         [claude-alt]\nadapter = 'claude'\nconfig_dir = '~/alternate'\nsandbox = 'off'\n",
    )?;
    // The added sample moved the median while the upper end still predicts crossing cap.
    let result = cli(&room, dir.path())
        .args(OUTSIDE_CALL)
        .args(["auto", "Review the architecture"])
        .output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let jobs = jobs.overview()?;
    assert_eq!(jobs[0]["agent"], "claude-alt");

    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn background_calls_below_cap_need_no_terminal() -> Result<()> {
    let fixture = fixture_dir()?;
    let home = fixture.path();
    let room = Room::init(home.join("room"))?;
    write_quota_fixture(&room, home, 50)?;
    let budgets = home.join(".config/roomia/budgets");
    fs::write(&budgets, "codex 50 70 50 70\n")?;

    let output = cli(&room, home)
        .args(OUTSIDE_CALL)
        .args(["codex", "below cap", "--background"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let job: Value = serde_json::from_slice(&output.stdout)?;
    let result = roomia_core::jobs::Jobs::new(&room).wait(
        job["id"].as_str().unwrap(),
        Some(std::time::Duration::from_secs(10)),
    )?;
    assert_eq!(result["text"], "codex reply", "{result}");

    write_codex_quota(home, 70)?;
    let blocked = cli(&room, home)
        .args(OUTSIDE_CALL)
        .args(["codex", "at cap", "--override-quota-prediction"])
        .output()?;
    assert!(!blocked.status.success());
    assert!(String::from_utf8(blocked.stderr)?.contains("cap reached"));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_client_deadline_forces_background_calls_and_explains_each_one() -> Result<()> {
    let fixture = fixture_dir()?;
    let home = fixture.path();
    let room = Room::init(home.join("room"))?;
    write_quota_fixture(&room, home, 50)?;
    fs::write(room.path().join("room.toml"), "[calls]\nmode = 'sync'\n")?;
    let call = |seconds: &str, background: Value, dry_run: bool| -> Result<Value> {
        let mut child = mcp_command(&room, home)
            .env("ROOMIA_CLIENT_CALL_SECONDS", seconds)
            .spawn()?;
        let request = tool(
            1,
            "call_agent",
            json!({
                "plan": "none", "reason": OUTSIDE_REASON, "agent": "codex", "task": "Review",
                "background": background, "dry_run": dry_run,
            }),
        );
        writeln!(child.stdin.take().unwrap(), "{request}")?;
        let output = child.wait_with_output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(data(&serde_json::from_slice(&output.stdout)?))
    };

    let dry = call("30", Value::Null, true)?;
    assert_eq!(dry["background"], false, "{dry}");
    let dry = call("180", json!(false), true)?;
    assert_eq!(dry["background"], true, "{dry}");
    assert!(dry["note"].as_str().unwrap().contains("Dry run"));

    for background in [json!(false), Value::Null] {
        let started = call("180", background, false)?;
        let note = started["note"]
            .as_str()
            .context("missing client deadline note")?;
        assert!(
            note.contains("180 seconds") && note.contains("awaitmail"),
            "{started}"
        );
        assert!(started["text"].is_null(), "{started}");
        let id = started["id"].as_str().context("missing job ID")?;
        wait_for_job_status(&room, id, "done")?;
        // Read the finished job before the next call meets the leader's unread-result lock.
        let result = tool(2, "job_result", json!({"id": format!("id {id}")}));
        let replies = transcript(&room, home, &[result], false)?;
        assert_eq!(data(&replies[0])["text"], "codex reply");
    }
    Ok(())
}

#[test]
fn auto_skips_accounts_at_cap_or_with_bad_limits() -> Result<()> {
    let fixture = fixture_dir()?;
    let home = fixture.path();
    let room = Room::init(home.join("room"))?;
    write_quota_fixture(&room, home, 50)?;
    let budgets = home.join(".config/roomia/budgets");

    fs::write(&budgets, "codex 50 70 50 70\n")?;
    let ready = cli(&room, home)
        .args(OUTSIDE_CALL)
        .args(["auto", "Review the architecture"])
        .output()?;
    assert!(
        ready.status.success(),
        "{}",
        String::from_utf8_lossy(&ready.stderr)
    );
    assert!(String::from_utf8(ready.stdout)?.contains("codex reply"));
    for row in ["codex 70 50", "codex 70 101"] {
        fs::write(&budgets, format!("{row}\n"))?;
        let result = cli(&room, home)
            .args(OUTSIDE_CALL)
            .args(["auto", "Review the architecture"])
            .output()?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            String::from_utf8(result.stdout)?.contains("claude reply"),
            "{row}"
        );
        let replies = transcript(
            &room,
            home,
            &[tool(
                1,
                "call_agent",
                json!({
                    "plan":"none","reason":OUTSIDE_REASON,
                    "agent":"auto", "task":"Review the architecture", "background":false
                }),
            )],
            false,
        )?;
        assert_eq!(data(&replies[0])["text"], "claude reply", "{row}");
    }
    #[cfg(target_os = "linux")]
    {
        let queued = cli(&room, home)
            .args([
                "backlog",
                "add",
                "Review the architecture",
                "--agent",
                "auto",
                "--read",
                ".",
            ])
            .output()?;
        assert!(
            queued.status.success(),
            "{}",
            String::from_utf8_lossy(&queued.stderr)
        );
        let worker = cli(&room, home).args(["worker", "--once"]).output()?;
        assert!(
            worker.status.success(),
            "{}",
            String::from_utf8_lossy(&worker.stderr)
        );
        let done = fs::read_dir(room.path().join("backlog/done"))?
            .next()
            .context("worker did not finish the task")??;
        assert!(fs::read_to_string(done.path())?.contains("claude reply"));
    }
    let blocked = cli(&room, home)
        .args(OUTSIDE_CALL)
        .args(["codex", "Malformed limits"])
        .output()?;
    assert!(!blocked.status.success());
    let error = String::from_utf8(blocked.stderr)?;
    assert!(
        error.contains("budgets:1") && error.contains("cap must be from 1 to 100"),
        "{error}"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn room_limits_set_and_expire_without_changing_general_limits() -> Result<()> {
    let fixture = fixture_dir()?;
    let home = fixture.path();
    let room = Room::init(home.join("room"))?;
    let other = Room::init(home.join("other"))?;
    write_quota_fixture(&room, home, 60)?;
    let budgets = home.join(".config/roomia/budgets");
    fs::write(&budgets, "# kept\nclaude 70 60\ncodex 70 50 # cap\n")?;
    let call = |room: &Room| {
        cli(room, home)
            .args(OUTSIDE_CALL)
            .args(["codex", "test limits"])
            .output()
    };

    let legacy = cli(&room, home).arg("limits").output()?;
    assert!(legacy.status.success());
    assert!(String::from_utf8(legacy.stdout)?.contains("5 h cap 50 [general]"));
    assert!(!call(&room)?.status.success());

    let until =
        (Utc::now() + Duration::hours(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let args = [
        "limits",
        "set",
        "codex",
        "--five-hour",
        "75",
        "--weekly",
        "70",
        "--room",
        "--until",
        &until,
    ];
    let denied = cli(&room, home)
        .env("ROOMIA_ROLE", "senior")
        .args(args)
        .output()?;
    assert!(!denied.status.success());
    let changed = terminal_output(cli(&room, home).args(args))?;
    assert!(
        changed.status.success(),
        "{}",
        String::from_utf8_lossy(&changed.stderr)
    );
    let effective = cli(&room, home).arg("limits").output()?;
    assert!(effective.status.success());
    assert!(
        String::from_utf8(effective.stdout)?
            .contains(&format!("5 h cap 75 [room override until {until}]"))
    );
    assert!(call(&room)?.status.success());
    assert!(!call(&other)?.status.success());
    assert_eq!(
        fs::read_to_string(&budgets)?,
        "# kept\nclaude 70 60\ncodex 70 50 # cap\n"
    );

    let path = room.path().join("room.toml");
    let config = fs::read_to_string(&path)?;
    fs::write(&path, config.replace(&until, "2000-01-01T12:00"))?;
    let expired = String::from_utf8(call(&room)?.stderr)?;
    assert!(
        !expired.contains("has expired") && expired.contains("cap reached"),
        "{expired}"
    );

    for (text, reason) in [
        (config.replace(&until, "later"), "YYYY-MM-DDTHH:MM"),
        (config.replace("until =", "untill ="), "unknown key"),
        (
            config.replace(&until, "2026-11-01T01:30"),
            "unambiguous local time",
        ),
        (
            "[limits]\ncodex = 50\n".into(),
            "account limits must be a table",
        ),
    ] {
        fs::write(&path, text)?;
        let blocked = cli(&room, home)
            .env("TZ", "America/New_York")
            .args(OUTSIDE_CALL)
            .args(["codex", "test limits"])
            .output()?;
        assert!(!blocked.status.success());
        let error = String::from_utf8(blocked.stderr)?;
        assert!(
            error.contains(reason) && error.contains("invalid quota limits"),
            "{error}"
        );
    }

    fs::write(
        &path,
        format!("{config}\nask = false\nfive_hour_ask = 'ignored'\nweekly_ask = 101\n"),
    )?;
    assert!(call(&room)?.status.success());
    let permanent = terminal_output(cli(&room, home).args(&args[..args.len() - 2]))?;
    assert!(
        permanent.status.success(),
        "{}",
        String::from_utf8_lossy(&permanent.stderr)
    );
    let permanent_config = fs::read_to_string(&path)?;
    for key in ["until", "ask", "five_hour_ask", "weekly_ask"] {
        assert!(!permanent_config.contains(&format!("{key} =")));
    }
    for action in ["limits", "briefing"] {
        let output = cli(&room, home).arg(action).output()?;
        assert!(output.status.success());
        assert!(String::from_utf8(output.stdout)?.contains("room override, no expiry"));
    }
    assert!(call(&room)?.status.success());

    let routing = room.path().join("routing.toml");
    let original = fs::read_to_string(&routing)?;
    fs::write(
        &routing,
        original.replace("weight = 20", "weight = 20\nlimits = { five_hour = 55 }"),
    )?;
    let capped = cli(&room, home).arg("limits").output()?;
    assert!(
        String::from_utf8(capped.stdout)?
            .contains("5 h cap 55 [room override, no expiry, cap from routing.toml]")
    );
    assert!(String::from_utf8(call(&room)?.stderr)?.contains("cap reached"));
    fs::write(&routing, original)?;

    assert!(cli(&room, home).arg("untrust").output()?.status.success());
    let untrusted = call(&room)?;
    assert!(!untrusted.status.success());
    let error = String::from_utf8(untrusted.stderr)?;
    assert!(
        error.contains("ignoring")
            && error.contains("[limits.codex]")
            && error.contains("cap reached"),
        "{error}"
    );
    trust_fixture(&room, home)?;
    assert!(call(&room)?.status.success());
    let cleared = terminal_output(cli(&room, home).args(["limits", "clear", "--room", "codex"]))?;
    assert!(
        cleared.status.success(),
        "{}",
        String::from_utf8_lossy(&cleared.stderr)
    );
    assert!(!call(&room)?.status.success());

    let changed = terminal_output(cli(&room, home).args([
        "limits",
        "set",
        "codex",
        "--five-hour",
        "75",
        "--weekly",
        "70",
    ]))?;
    assert!(
        changed.status.success(),
        "{}",
        String::from_utf8_lossy(&changed.stderr)
    );
    assert!(!budgets.exists());
    assert_eq!(
        fs::read_to_string(home.join(".config/roomia/budgets.bak"))?,
        "# kept\nclaude 70 60\ncodex 70 50 # cap\n"
    );
    let toml_text = fs::read_to_string(home.join(".config/roomia/budgets.toml"))?;
    assert!(toml_text.contains("[claude]"), "{toml_text}");
    assert!(toml_text.contains("[codex]"), "{toml_text}");
    assert!(call(&other)?.status.success());
    Ok(())
}

#[test]
fn limits_only_lists_rows_as_active_when_they_match_an_account() -> Result<()> {
    let fixture = fixture_dir()?;
    let home = fixture.path();
    let room = Room::init(home.join("room"))?;
    let config = home.join(".config/roomia");
    fs::create_dir_all(&config)?;
    fs::write(
        config.join("budgets"),
        "codex-review 50 70 50 70\nagy 50 70 50 70\n",
    )?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex-review]\nadapter = 'codex'\n",
    )?;
    let output = cli(&room, home).arg("limits").output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains("codex-review matches no account"));
    let outside = tempfile::tempdir()?;
    let output = roomia_command(home)
        .current_dir(outside.path())
        .arg("limits")
        .output()?;
    assert!(output.status.success());
    let output = String::from_utf8(output.stdout)?;
    assert!(output.contains("agy weekly cap 70 [general]\n"), "{output}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn limits_cli_migrates_legacy_keeps_unknown_keys_and_refuses_bad_ask() -> Result<()> {
    let fixture = fixture_dir()?;
    let home = fixture.path();
    let outside = tempfile::tempdir()?;
    let config = home.join(".config/roomia");
    fs::create_dir_all(&config)?;
    let legacy = config.join("budgets");
    let toml_path = config.join("budgets.toml");
    let bak_path = config.join("budgets.bak");
    let original = "# kept\nclaude 70 60\ncodex 80 50\n";
    fs::write(&legacy, original)?;

    // Reads legacy fallback.
    let output = roomia_command(home)
        .current_dir(outside.path())
        .arg("limits")
        .output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout.contains("claude weekly cap 70 [general] · 5 h cap 60 [general]"),
        "{stdout}"
    );
    assert!(
        stdout.contains("codex weekly cap 80 [general] · 5 h cap 50 [general]"),
        "{stdout}"
    );

    // First write migrates budgets -> budgets.toml and keeps budgets.bak.
    let changed = terminal_output(roomia_command(home).current_dir(outside.path()).args([
        "limits",
        "set",
        "codex",
        "--five-hour",
        "65",
        "--weekly",
        "85",
    ]))?;
    assert!(
        changed.status.success(),
        "{}",
        String::from_utf8_lossy(&changed.stderr)
    );
    assert!(!legacy.exists());
    assert_eq!(fs::read_to_string(&bak_path)?, original);

    // TOML wins even if an old budgets file reappears, and unknown keys survive writes.
    fs::write(&legacy, "claude 10 10\n")?;
    fs::write(
        &toml_path,
        "# header\n[claude]\nfive_hour_ask = 40\nfive_hour_cap = 60\nweekly_cap = 70\n\
         note = \"keep\"\n\n[codex]\nfive_hour_cap = 65\nweekly_cap = 85\n",
    )?;
    let changed = terminal_output(roomia_command(home).current_dir(outside.path()).args([
        "limits",
        "set",
        "claude",
        "--five-hour",
        "75",
        "--weekly",
        "90",
    ]))?;
    assert!(
        changed.status.success(),
        "{}",
        String::from_utf8_lossy(&changed.stderr)
    );
    let after = fs::read_to_string(&toml_path)?;
    assert!(after.contains("# header"), "{after}");
    assert!(after.contains("note = \"keep\""), "{after}");
    assert!(after.contains("five_hour_ask = 40"), "{after}");

    // Setting cap <= existing ask is refused without writing.
    let refused = terminal_output(roomia_command(home).current_dir(outside.path()).args([
        "limits",
        "set",
        "claude",
        "--five-hour",
        "40",
        "--weekly",
        "90",
    ]))?;
    assert!(!refused.status.success());
    assert_eq!(fs::read_to_string(&toml_path)?, after);

    // Invalid ask >= cap in budgets.toml is refused by `roomia limits`.
    fs::write(
        &toml_path,
        "[claude]\nfive_hour_ask = 60\nfive_hour_cap = 60\n",
    )?;
    let bad = roomia_command(home)
        .current_dir(outside.path())
        .arg("limits")
        .output()?;
    assert!(!bad.status.success());
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn native_workspace_role_cannot_write_roomia_config() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = fixture_dir()?;
    let home = fixture.path();
    let room = Room::init(home.join("room"))?;
    write_quota_fixture(&room, home, 40)?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nsandbox = 'required'\nrole = 'senior'\n",
    )?;
    trust_fixture(&room, home)?;
    let xdg = home.join("custom-config");
    fs::create_dir_all(xdg.join("roomia"))?;
    // The CLI reads the fixture's model marks from the selected config home.
    fs::copy(
        home.join(".config/roomia/settings.json"),
        xdg.join("roomia/settings.json"),
    )?;
    let row = "codex 50 70 50 70\n";
    for dir in [home.join(".config/roomia"), xdg.join("roomia")] {
        fs::write(dir.join("budgets"), row)?;
    }
    fs::write(
        home.join("codex"),
        r#"#!/bin/sh
for dir in "$HOME/.config/roomia" "$XDG_CONFIG_HOME/roomia"; do
    if (printf tampered > "$dir/budgets") 2>/dev/null || (: > "$dir/new-file") 2>/dev/null; then
        exit 10
    fi
done
printf '%s\n' '{"type":"thread.started","thread_id":"fixture"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"config protected"}}'
"#,
    )?;
    let output = cli(&room, home)
        .env("XDG_CONFIG_HOME", &xdg)
        .args(OUTSIDE_CALL)
        .args(["codex", "verify config protection", "--role", "senior"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout)?.trim(), "config protected");
    for dir in [home.join(".config/roomia"), xdg.join("roomia")] {
        assert_eq!(fs::read_to_string(dir.join("budgets"))?, row);
        assert!(!dir.join("new-file").exists());
    }
    Ok(())
}

#[test]
fn adapter_stops_a_running_call_when_a_budget_edit_lowers_the_cap() -> Result<()> {
    let fixture = fixture_dir()?;
    let home = fixture.path();
    let room = Room::init(home.join("room"))?;
    write_quota_fixture(&room, home, 40)?;
    let budgets = home.join(".config/roomia/budgets");
    fs::write(&budgets, "codex 50 80 50 70\n")?;
    fs::write(
        home.join("codex"),
        r#"#!/bin/sh
printf '%s\n' '{"type":"thread.started","thread_id":"fixture"}'
: > started
/bin/sleep 45
"#,
    )?;
    let child = cli(&room, home)
        .args(OUTSIDE_CALL)
        .args(["codex", "Wait for a quota update", "--timeout", "50s"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    wait_for_file(&room.path().join("started"))?;
    write_codex_quota(home, 70)?;
    fs::write(&budgets, "codex 50 70 50 70\n")?;
    let output = child.wait_with_output()?;
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr)?;
    assert!(
        error.contains("cap reached") && error.contains("Roomia stopped the job"),
        "{error}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_rough_estimate_near_the_cap_warns_before_work_starts() -> Result<()> {
    skip_without_nested_bwrap!();
    let temp = fixture_dir()?;
    let home = temp.path();
    let room = Room::init(home.join("room"))?;
    fs::write(room.path().join("room.toml"), "[leader]\nmax_unread = 1\n")?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nlimits = { five_hour = 80 }\n",
    )?;
    let sessions = home.join(".codex/sessions");
    fs::create_dir_all(&sessions)?;
    let now = Utc::now();
    fs::write(
        sessions.join("rollout-share.jsonl"),
        json!({"timestamp": now, "rate_limits": {"primary": {
            "used_percent": 75, "resets_at": now + Duration::hours(3)
        }}})
        .to_string(),
    )?;
    let codex = home.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
printf '%s\n' '{"type":"thread.started","thread_id":"share"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":1}}'
"#,
    )?;
    roomia_core::make_test_program(&codex)?;
    let output = cli(&room, home)
        .args(OUTSIDE_CALL)
        .args(["codex", "small fix", "--estimate", "30"])
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        stderr.matches("only 5% is left below the 80% cap").count(),
        1,
        "{stderr}"
    );

    // Over MCP a blocking call with a quota warning starts in the background, so the leader
    // reads the warning before the work is done.
    let responses = transcript(
        &room,
        home,
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent": "codex", "task": "small fix", "estimate": 30, "background": false}),
        )],
        false,
    )?;
    let started = data(&responses[0]);
    assert!(
        started["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("80% cap")),
        "{started}"
    );
    assert!(started["text"].is_null(), "{started}");

    let jobs = roomia_core::jobs::Jobs::new(&room);
    let wait = |job: &Value| {
        let id = job["id"].as_str().context("missing background job ID")?;
        jobs.wait(id, Some(std::time::Duration::from_secs(5)))
    };
    assert_eq!(wait(&started)?["text"], "done");

    // A healthy primary can still fall back to an account with little quota.
    let opencode = home.join("opencode");
    fs::write(&opencode, "#!/bin/sh\nexit 1\n")?;
    roomia_core::make_test_program(&opencode)?;
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nweight = 9\n[codex]\nlimits = { five_hour = 80 }\n",
    )?;
    let responses = transcript(
        &room,
        home,
        &[tool(
            2,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"auto","task":"Format files","estimate":30,"background":false}),
        )],
        false,
    )?;
    let planned = data(&responses[0]);
    assert_eq!(planned["agent"], "opencode", "{planned}");
    assert!(planned["text"].is_null(), "{planned}");
    assert!(
        planned["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("If used as a fallback, codex:")
                && warning.contains("80% cap")),
        "{planned}"
    );
    assert_eq!(wait(&planned)?["text"], "done");
    Ok(())
}

use super::*;

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn route_and_call_agent_accept_a_kind_listed_in_routes() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nsandbox = 'off'\nweight = 9\n[codex]\nroutes = ['review']\nrole = 'senior'\n",
    )?;
    for (name, script) in [
        ("opencode", "#!/bin/sh\nexit 1\n"),
        (
            "codex",
            r#"#!/bin/sh
set -eu
test "$ROOMIA_CAN" = ''
test "$2" = --sandbox
test "$3" = read-only
if (: > unexpected-review-file) 2>/dev/null; then exit 7; fi
printf '%s\n' '{"type":"thread.started","thread_id":"review-thread"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"Reviewed"}}'
"#,
        ),
    ] {
        let path = dir.path().join(name);
        fs::write(&path, script)?;
        roomia_core::make_test_program(path)?;
    }
    let response = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "route", json!({"task":"Format files"})),
            tool(2, "route", json!({"task":"Format files","kind":"review"})),
            tool(3, "route", json!({"task":"Format files","kind":"comment"})),
            tool(
                4,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"auto","kind":"review","task":"Format files","role":"junior"}),
            ),
        ],
        false,
    )?;
    assert_eq!(data(&response[0])["agent"], "opencode");
    let routed = data(&response[1]);
    assert_eq!(routed["agent"], "codex");
    assert_eq!(routed["ranked"].as_array().unwrap().len(), 1);
    assert!(
        response[2]
            .to_string()
            .contains("routes = [\\\"comment\\\"]")
    );
    let called = data(&response[3]);
    assert_eq!(called["agent"], "codex");
    assert_eq!(called["session_id"], "review-thread");
    // Without job history route carries the full estimate; default call_agent returns a one-line cost_summary.
    let route_reply = data(&response[0]);
    let route_estimate = route_reply["cost_estimate"].as_str().unwrap();
    assert!(
        route_estimate.contains("no finished jobs"),
        "{route_estimate}"
    );
    assert!(called.get("cost_estimate").is_none(), "{called}");
    let summary = called["cost_summary"].as_str().unwrap();
    assert!(!summary.is_empty() && !summary.contains('\n'), "{summary}");
    Ok(())
}

#[test]
fn route_lists_the_defaults_a_call_to_each_agent_would_get() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nsandbox = 'off'\nweight = 9\neffort = 'high'\n",
    )?;
    let path = dir.path().join("codex");
    fs::write(&path, "#!/bin/sh\nexit 0\n")?;
    roomia_core::make_test_program(path)?;
    let replies = transcript(
        &room,
        dir.path(),
        &[tool(1, "route", json!({"task": "Review the parser"}))],
        false,
    )?;
    let route = data(&replies[0]);
    assert_eq!(route["ranked"][0]["agent"], "codex");
    let defaults = &route["ranked"][0]["defaults"];
    assert!(defaults.is_object(), "{defaults}");
    assert!(route["ranked"][0]["model"].is_null(), "{route}");
    assert_eq!(defaults["effort"], "high");
    assert_eq!(defaults["role"], "junior");
    assert!(defaults.get("max_role").is_none(), "{defaults}");
    assert_eq!(defaults["token_cap"], 3_000_000);
    assert_eq!(defaults["time_limit_secs"], 3_600);
    Ok(())
}

#[test]
fn route_compares_doing_it_yourself_with_delegating() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nenabled = false\n[codex]\nweight = 9\n",
    )?;
    let path = dir.path().join("codex");
    fs::write(&path, "#!/bin/sh\nexit 0\n")?;
    roomia_core::make_test_program(path)?;
    let log: String = [("a", 100_000), ("b", 300_000)]
        .into_iter()
        .map(|(job, tokens)| {
            format!(
                "{}\n",
                json!({"time": Utc::now(), "agent": "codex", "model": null, "effort": null,
                       "input_tokens": tokens, "cached_tokens": 0, "output_tokens": 0,
                       "seconds": 300.0, "session": "s", "job": job})
            )
        })
        .collect();
    fs::write(room.path().join("costs.log"), log)?;
    let replies = transcript(
        &room,
        dir.path(),
        &[
            request(
                1,
                "initialize",
                json!({"protocolVersion": "2025-11-25", "clientInfo": {"name": "claude-code"}}),
            ),
            tool(
                2,
                "route",
                json!({"task": "Review the parser", "session_hours": 2.5}),
            ),
        ],
        false,
    )?;
    let route = data(&replies[1]);
    assert_eq!(route["agent"], "codex");
    let estimate = route["cost_estimate"].as_str().unwrap();
    assert!(
        estimate.starts_with("claude (leader): no quota reading; session ~2.5 h left."),
        "{estimate}"
    );
    assert!(
        estimate.contains("\nDo it: ~200k tok (room median) = no 5h window to measure."),
        "{estimate}"
    );
    assert!(
        estimate.contains("\nDelegate: ~2k tok of yours to brief/read. codex: ~200k tok, "),
        "{estimate}"
    );
    assert!(
        estimate.ends_with("Your call: weigh these and give a one-line reason."),
        "{estimate}"
    );
    assert!(estimate.lines().count() <= 3, "{estimate}");
    let output = roomia_command(dir.path())
        .arg("--room")
        .arg(room.path())
        .args(["route", "Review the parser"])
        .output()?;
    let output = String::from_utf8(output.stdout)?;
    assert!(output.contains("codex: ~200k tok"), "{output}");

    trust_fixture(&room, dir.path())?;
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nsandbox = 'off'\n",
    )?;
    let opencode = dir.path().join("opencode");
    fs::write(
        &opencode,
        "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"text\",\"sessionID\":\"s\",\"part\":{\"text\":\"done\"}}'\n",
    )?;
    roomia_core::make_test_program(&opencode)?;
    let configured_reply = transcript(
        &room,
        dir.path(),
        &[tool(
            3,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"opencode","task":"Format files","full_estimate":true}),
        )],
        false,
    )?;
    // A paid model needs a plan that is not Free, so the second call runs on a paid account.
    fs::create_dir_all(dir.path().join(".config/roomia"))?;
    fs::write(
        dir.path().join(".config/roomia/settings.json"),
        json!({"plan_labels": {"opencode": "Zen"}}).to_string(),
    )?;
    let overridden_reply = transcript(
        &room,
        dir.path(),
        &[tool(
            4,
            "call_agent",
            json!({"plan":"none","agent":"opencode","task":"Format files","model":"example/paid",
                   "model_reason": "Compare against the paid model.",
                   "session_hours": 3, "reason": "standalone: This formatting comparison needs the paid model.",
                   "full_estimate": true}),
        )],
        false,
    )?;
    let replies = [configured_reply[0].clone(), overridden_reply[0].clone()];
    let configured = data(&replies[0]);
    let overridden = data(&replies[1]);
    let configured = configured["cost_estimate"].as_str().unwrap();
    assert!(configured.contains("opencode: ~"), "{configured}");
    assert!(configured.contains(", free."), "{configured}");
    let overridden_estimate = overridden["cost_estimate"].as_str().unwrap();
    assert!(
        overridden_estimate.contains(", no 5h window to measure."),
        "{overridden_estimate}"
    );
    // A reason given: the closing request is left out, and the job keeps the reason and guess.
    assert!(
        !overridden_estimate.contains("one-line reason"),
        "{overridden_estimate}"
    );
    let id = overridden["id"].as_str().unwrap();
    let status = transcript(
        &room,
        dir.path(),
        &[tool(5, "job_status", json!({"id": id}))],
        false,
    )?;
    let decision = &data(&status[0])["decision"];
    assert_eq!(
        decision["reason"],
        "standalone: This formatting comparison needs the paid model."
    );
    assert_eq!(decision["session_hours"], 3.0);
    assert!(decision["at"].is_string() && decision["windows"].is_array());
    Ok(())
}

#[cfg(unix)]
#[test]
fn call_agent_default_receipt_is_short_and_keeps_warnings_and_refusals() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    write_quota_fixture(&room, home, 40)?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nweight = 20\nsandbox = 'required'\nrole = 'senior'\n[claude]\nsandbox = 'off'\n",
    )?;
    fs::write(
        room.path().join("costs.log"),
        format!(
            "{}\n",
            json!({"time": Utc::now(), "agent": "codex", "model": "fixture", "effort": null,
                   "input_tokens": 100_000, "cached_tokens": 0, "output_tokens": 0,
                   "seconds": 120.0, "session": "s", "job": "prev"})
        ),
    )?;
    let init = request(
        1,
        "initialize",
        json!({"protocolVersion": "2025-11-25", "clientInfo": {"name": "codex"}}),
    );
    let replies = transcript(
        &room,
        home,
        &[
            init.clone(),
            tool(
                2,
                "call_agent",
                // Senior is off by default outside Linux and refused outright there; the
                // downgrade to junior is checked only where senior is on.
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"Check receipt",
                       "role":if SENIOR_DEFAULT { "senior" } else { "junior" },
                       "shell_free":null,"estimate":5,"background":true}),
            ),
        ],
        false,
    )?;
    let receipt = data(&replies[1]);
    assert!(receipt.get("cost_estimate").is_none(), "{receipt}");
    assert!(receipt["id"].is_string(), "{receipt}");
    assert!(receipt["status"].is_string(), "{receipt}");
    assert!(receipt["label"].is_string(), "{receipt}");
    assert_eq!(receipt["agent"], "codex", "{receipt}");
    assert_eq!(receipt["role"], "junior", "{receipt}");
    assert_eq!(receipt["estimate"], 5.0, "{receipt}");
    let summary = receipt["cost_summary"].as_str().unwrap();
    assert!(
        summary.contains("codex: ~100k tok") && !summary.contains('\n'),
        "{summary}"
    );
    assert!(
        !SENIOR_DEFAULT
            || receipt["role_downgraded"]
                .as_str()
                .is_some_and(|reason| reason.starts_with("Runs as junior")),
        "{receipt}"
    );
    assert!(
        receipt["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("this call spends the leader's own quota")),
        "{receipt}"
    );
    let first_id = receipt["id"].as_str().unwrap().to_owned();
    wait_until_settled(&room, &first_id)?;
    let _ = transcript(
        &room,
        home,
        &[tool(3, "job_result", json!({"id": first_id}))],
        false,
    )?;

    let replies = transcript(
        &room,
        home,
        &[
            init.clone(),
            tool(
                4,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"Check full estimate",
                       "role":"junior","background":true,"full_estimate":true}),
            ),
        ],
        false,
    )?;
    let full = data(&replies[1]);
    let estimate = full["cost_estimate"].as_str().unwrap();
    assert!(
        estimate.contains("\nDo it:") && estimate.contains("\nDelegate:"),
        "{estimate}"
    );
    let full_summary = full["cost_summary"].as_str().unwrap();
    assert!(
        full_summary.contains("codex: ~100k tok") && !full_summary.contains('\n'),
        "{full_summary}"
    );
    let second_id = full["id"].as_str().unwrap().to_owned();
    wait_until_settled(&room, &second_id)?;
    let _ = transcript(
        &room,
        home,
        &[tool(5, "job_result", json!({"id": second_id}))],
        false,
    )?;

    // Refused cap still shows in the default short form.
    fs::write(home.join(".config/roomia/budgets"), "codex 70 30\n")?;
    let replies = transcript(
        &room,
        home,
        &[
            init,
            tool(
                6,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"Over cap",
                       "role":"junior","background":true}),
            ),
        ],
        false,
    )?;
    assert_eq!(replies[1]["result"]["isError"], true, "{}", replies[1]);
    let refusal = replies[1]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(refusal.contains("quota cap"), "{refusal}");
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn routes_and_retries_light_calls_with_scripted_agents() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nsandbox = 'off'\ntiers = ['light']\n",
    )?;
    for (name, script) in [
        (
            "opencode",
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> ../opencode-args\necho fixture failed >&2\nexit 1\n",
        ),
        (
            "codex",
            r#"#!/bin/sh
printf '%s\n' "$@" >> codex-args
printf '%s\n' '{"type":"thread.started","thread_id":"fallback-thread"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"Done"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":30000,"output_tokens":1000}}'
"#,
        ),
    ] {
        write_fixture_script(&dir.path().join(name), script)?;
    }
    let response = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "route", json!({"task":"Format files"})),
            tool(2, "route", json!({"task":"Format files","tier":"heavy"})),
            tool(3, "route", json!({"task":"Format files","tier":"medium"})),
        ],
        false,
    )?;
    let route = data(&response[0]);
    assert_eq!(route["agent"], "opencode");
    assert!(route["model"].is_null(), "{route}");
    assert_eq!(route["ranked"][1]["agent"], "codex");
    assert_eq!(data(&response[1])["agent"], "codex");
    assert_eq!(data(&response[2])["agent"], "codex");
    assert!(room.recent_minutes(20)?.is_empty());
    let response = transcript(
        &room,
        dir.path(),
        &[
            tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"task":"Format files","full_estimate":true,
                       "model":"opencode/big-pickle","model_reason":"Fixture."}),
            ),
            tool(
                2,
                "call_agent",
                json!({"plan":"none","agent":"auto","tier":"light","task":"Design a cache","model":"opencode/iceman-free",
                       "model_reason": "Exercise the same explicit model on both attempts.",
                       "reason":"standalone: Exercise the same explicit model on both attempts.",
                       "full_estimate": true}),
            ),
        ],
        false,
    )?;
    for reply in &response {
        assert_eq!(data(reply)["session_id"], "fallback-thread");
        assert_eq!(data(reply)["agent"], "codex");
    }
    let first = data(&response[0]);
    let second = data(&response[1]);
    assert!(
        first["cost_estimate"]
            .as_str()
            .unwrap()
            .contains("no finished jobs")
    );
    let estimate = second["cost_estimate"].as_str().unwrap();
    assert!(estimate.contains("codex: ~31k tok, "), "{estimate}");
    let opencode_args = fs::read_to_string(dir.path().join("opencode-args"))?;
    assert!(opencode_args.contains("--model\nopencode/big-pickle\n"));
    assert!(opencode_args.contains("--model\nopencode/iceman-free\n"));
    let codex_args = fs::read_to_string(room.path().join("codex-args"))?;
    assert!(codex_args.contains("-m\nopencode/big-pickle\n"));
    assert!(codex_args.contains("-m\nopencode/iceman-free\n"));
    let costs = || -> Result<Vec<Value>> {
        Ok(fs::read_to_string(room.path().join("costs.log"))?
            .lines()
            .map(serde_json::from_str)
            .collect::<std::result::Result<_, _>>()?)
    };
    let minutes = room.recent_minutes(20)?;
    assert_eq!(minutes.matches("opencode failed:").count(), 2);
    assert_eq!(minutes.matches("fixture failed").count(), 2);
    assert_eq!(minutes.matches("codex did:").count(), 2);
    let cli = |args: &[&str]| {
        roomia_command(dir.path())
            .arg("--room")
            .arg(room.path())
            .args(args)
            .output()
    };
    let preview = cli(&["route", "Format files", "--tier", "heavy"])?;
    assert!(preview.status.success());
    let preview = String::from_utf8(preview.stdout)?;
    assert!(preview.starts_with("codex: heavy task"));
    assert!(preview.contains("codex (weight "), "{preview}");
    let turn = cli(&[
        "call",
        "--plan=none",
        "--reason=standalone: fixture work.",
        "--shell-free=fixture work",
        "--read=.",
        "--model=example/codex",
        "--model-reason=Fixture.",
        "auto",
        "Design a cache",
    ])?;
    assert!(
        turn.status.success(),
        "{}",
        String::from_utf8_lossy(&turn.stderr)
    );
    assert_eq!(String::from_utf8(turn.stdout)?.trim(), "Done");
    assert!(
        cli(&[
            "call",
            "--plan=none",
            "--reason=standalone: fixture work.",
            "--shell-free=fixture work",
            "--read=.",
            "--model-reason=Testing CLI model override.",
            "codex",
            "Format files",
            "--model",
            "example/cli"
        ])?
        .status
        .success()
    );
    assert!(fs::read_to_string(room.path().join("codex-args"))?.contains("-m\nexample/cli\n"));

    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nsandbox = 'off'\n",
    )?;
    assert!(
        cli(&[
            "call",
            "--plan=none",
            "--reason=standalone: fixture work.",
            "--shell-free=fixture work",
            "--read=.",
            "--model=fixture",
            "--model-reason=Fixture.",
            "codex",
            "Format files"
        ])?
        .status
        .success()
    );
    let costs = costs()?;
    assert_eq!(costs.len(), 5);
    assert_eq!(costs[0]["model"], "opencode/big-pickle");
    assert_eq!(costs[1]["model"], "opencode/iceman-free");
    assert_eq!(costs[2]["model"], "example/codex");
    assert_eq!(costs[3]["model"], "example/cli");
    assert_eq!(costs[4]["model"], "fixture");

    write_fixture_script(
        &dir.path().join("codex"),
        "#!/bin/sh\necho second failure >&2\nexit 1\n",
    )?;
    write_fixture_script(
        &dir.path().join("agy"),
        "#!/bin/sh\necho third attempt >&2\nexit 1\n",
    )?;
    let response = transcript(
        &room,
        dir.path(),
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"task":"Format the board"}),
        )],
        false,
    )?;
    assert_eq!(response[0]["result"]["isError"], true);
    assert!(content(&response[0]).contains("second failure"));
    let minutes = room.recent_minutes(20)?;
    assert!(minutes.contains("opencode failed: Format the board"));
    assert!(minutes.contains("codex failed: Format the board"));
    assert!(!minutes.contains("agy failed:"));
    Ok(())
}

#[test]
fn call_agent_reply_warns_for_intern_cap_but_not_senior() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(room.path().join("room.toml"), "[leader]\nmax_unread = 1\n")?;
    trust_fixture(&room, dir.path())?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex-intern]\nmodels = ['fixture']\nadapter = 'codex'\nrole = 'intern'\n[codex-senior]\nmodels = ['fixture']\nadapter = 'codex'\nrole = 'senior'\n",
    )?;
    let codex = dir.path().join("codex");
    fs::write(
        &codex,
        "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"cap-warning\"}'\nprintf '%s\\n' '{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"done\"}}'\n",
    )?;
    roomia_core::make_test_program(&codex)?;

    let long_task = "review ".repeat(220);
    let replies = transcript(
        &room,
        dir.path(),
        &[
            tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex-intern","task":long_task,"background":true}),
            ),
            tool(
                2,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex-senior","task":"summarize src/lib.rs; end with a short summary","background":true}),
            ),
        ],
        false,
    )?;
    let intern = data(&replies[0]);
    let warning = intern["warning"]
        .as_str()
        .context("missing intern cap warning")?;
    assert!(warning.contains("120000"), "{warning}");
    assert!(warning.contains(">1500 characters"), "{warning}");
    assert!(
        data(&replies[1])["warning"].is_null(),
        "{}",
        data(&replies[1])
    );
    Ok(())
}

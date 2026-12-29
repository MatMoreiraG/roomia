use super::*;

#[test]
fn scripted_conversation() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    room.set_session("codex", "thread-1")?;
    room.append_minutes("tester", "Earlier entry")?;
    let response = transcript(
        &room,
        dir.path(),
        &[
            request(1, "initialize", json!({"protocolVersion":"2024-11-05"})),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            request(2, "tools/list", json!({})),
            tool(3, "room_status", json!({})),
            tool(4, "quota", json!({})),
            tool(
                5,
                "append_minutes",
                json!({"author":"leader","text":"Decision\n\n## Heading"}),
            ),
            tool(6, "write_board", json!({"text":"Updated board"})),
            tool(7, "room_status", json!({"n":1})),
            request(8, "missing", json!({})),
            json!({"jsonrpc":"2.0","method":"missing"}),
            request(9, "ping", json!({})),
            tool(10, "open_command", json!({"agent":"codex"})),
            tool(11, "quota", json!({"agent":"absent"})),
        ],
        true,
    )?;
    assert_eq!(response.len(), 12);
    for (index, reply) in response.iter().enumerate().take(11) {
        assert_eq!(reply["id"], index + 1);
        assert_eq!(reply["jsonrpc"], "2.0");
    }
    let initialize = &response[0]["result"];
    assert_eq!(initialize["protocolVersion"], "2024-11-05");
    assert_eq!(initialize["serverInfo"]["name"], "roomia");
    assert_eq!(
        initialize["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(initialize["capabilities"]["tools"], json!({}));
    let tools = response[1]["result"]["tools"].as_array().unwrap();
    for name in [
        "room_status",
        "call_agent",
        "route",
        "quota",
        "append_minutes",
        "write_board",
        "open_command",
    ] {
        assert!(
            tools
                .iter()
                .any(|tool| tool["name"] == name && tool["inputSchema"]["type"] == "object")
        );
    }
    let call = tools
        .iter()
        .find(|tool| tool["name"] == "call_agent")
        .unwrap();
    // `task` or `goal`, which the call checks itself.
    assert_eq!(call["inputSchema"]["required"], json!([]));
    assert!(call["inputSchema"].get("then").is_none());
    assert!(
        call["inputSchema"]["properties"]
            .get("override_quota_prediction")
            .is_some()
    );
    let status = data(&response[2]);
    assert_eq!(status["board"], "");
    assert_eq!(status["installed_agents"], json!([]));
    assert_eq!(status["sessions"]["codex"], "thread-1");
    assert!(
        status["minutes"]
            .as_str()
            .unwrap()
            .contains("Earlier entry")
    );
    let quotas = data(&response[3]);
    assert_eq!(quotas["quotas"].as_array().unwrap().len(), 8);
    assert_eq!(
        status["quotas"][2]["windows"][0]["used"],
        json!({"kind":"unknown"})
    );
    assert_eq!(quotas["quotas"][2]["windows"][0]["used"]["kind"], "unknown");
    assert_eq!(quotas["quotas"][3]["plan"], "free");
    assert_eq!(quotas["quotas"][4]["agent"], "copilot");
    assert!(quotas["quotas"][4]["plan"].is_null());
    // Cursor has no reading in a fresh cache: unknown, with no plan.
    assert_eq!(quotas["quotas"][5]["agent"], "cursor");
    assert!(quotas["quotas"][5]["plan"].is_null());
    assert_eq!(quotas["quotas"][5]["windows"][0]["used"]["kind"], "unknown");
    // So has Devin: unknown, with no plan.
    assert_eq!(quotas["quotas"][6]["agent"], "devin");
    assert!(quotas["quotas"][6]["plan"].is_null());
    assert_eq!(quotas["quotas"][6]["windows"][0]["used"]["kind"], "unknown");
    assert_eq!(quotas["quotas"][7]["agent"], "local");
    assert_eq!(quotas["quotas"][7]["plan"], "local");
    assert_eq!(quotas["quotas"][7]["windows"], json!([]));
    assert_eq!(data(&response[4])["ok"], true);
    assert_eq!(data(&response[5])["ok"], true);
    let status = data(&response[6]);
    assert_eq!(status["board"], "Updated board");
    let minutes = status["minutes"].as_str().unwrap();
    assert!(minutes.contains("Decision\n\n## Heading"));
    assert!(!minutes.contains("Earlier entry"));
    assert_eq!(response[7]["error"]["code"], -32601);
    assert_eq!(response[8]["result"], json!({}));
    assert_eq!(response[9]["result"]["isError"], true);
    assert!(content(&response[9]).contains("roomia call codex \"...\" --continue JOB"));
    assert_eq!(response[10]["result"]["isError"], true);
    assert_eq!(response[11]["error"]["code"], -32700);
    assert!(response[11]["id"].is_null());
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn delegates_and_refuses_exhausted_quota() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let fake = dir.path().join("codex");
    let reply = "é".repeat(201);
    fs::write(
        &fake,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$@" >> invocation
printf '%s\n' '{{"type":"thread.started","thread_id":"test-thread"}}'
printf '%s\n' '{{"type":"item.completed","item":{{"type":"agent_message","text":"{reply}"}}}}'
printf '%s\n' '{{"type":"turn.completed","usage":{{"input_tokens":14,"cached_input_tokens":3,"output_tokens":8}}}}'
"#
        ),
    )?;
    roomia_core::make_test_program(&fake)?;

    let call = tool(
        1,
        "call_agent",
        json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"First line\nDetails","model":"fixture","effort":"xhigh","model_reason":"Fixture."}),
    );
    let calls = transcript(
        &room,
        dir.path(),
        &[
            call.clone(),
            call.clone(),
            tool(2, "room_status", json!({})),
            tool(3, "cost", json!({"by":"agent"})),
        ],
        false,
    )?;
    let result = data(&calls[0]);
    assert_eq!(result["text"], reply);
    assert_eq!(result["session_id"], "test-thread");
    assert_eq!(result["input_tokens"], 14);
    assert_eq!(result["cached_tokens"], 3);
    assert_eq!(result["output_tokens"], 8);
    assert!(result["seconds"].as_f64().unwrap() >= 0.0);
    assert_eq!(data(&calls[1])["session_id"], "test-thread");
    assert_eq!(data(&calls[2])["installed_agents"], json!(["codex"]));
    assert_eq!(
        content(&calls[3])
            .lines()
            .nth(1)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["codex", "(junior)", "28", "6", "16", "-", "-"]
    );
    assert_eq!(room.session("codex").as_deref(), Some("test-thread"));
    let invocation = room.path().join("invocation");
    let args = fs::read_to_string(&invocation)?;
    assert!(!args.contains("resume\ntest-thread\n"));
    assert!(args.contains("-m\nfixture\n"));
    assert!(args.contains("model_reasoning_effort=\"xhigh\"\n"));
    let cost_log = fs::read_to_string(room.path().join("costs.log"))?;
    for cost in cost_log.lines() {
        assert_eq!(serde_json::from_str::<Value>(cost)?["effort"], "xhigh");
    }
    assert!(args.contains(&format!(
        "First line\nDetails\n\nSee {} for the board and {} for minutes.",
        room.path().join("board.md").display(),
        room.path().join("minutes.md").display(),
    )));
    assert!(args.contains("Reply in at most 5 lines; put details in files."));
    let minutes = room.recent_minutes(20)?;
    assert_eq!(minutes.matches("codex did: First line").count(), 2);
    assert!(minutes.contains(&"é".repeat(200)));
    assert!(!minutes.contains(&reply));

    let sessions = dir.path().join(".codex/sessions");
    fs::create_dir_all(&sessions)?;
    let now = Utc::now();
    let reset = now + Duration::hours(3);
    fs::write(
        sessions.join("rollout-fixture.jsonl"),
        json!({"timestamp": now, "rate_limits": {"primary": {"used_percent": 100, "resets_at": reset}}}).to_string(),
    )?;

    let response = transcript(
        &room,
        dir.path(),
        &[call, tool(2, "quota", json!({"agent":"codex"}))],
        false,
    )?;
    assert_eq!(response[0]["result"]["isError"], true);
    assert!(content(&response[0]).contains(&reset.to_rfc3339()));
    let quota = data(&response[1]);
    let window = &quota["quotas"][0]["windows"][0];
    assert_eq!(window["used"], json!({"kind":"exact","used_percent":100.0}));
    assert_eq!(window["resets_at"], json!(reset));
    assert!(window["age_seconds"].as_u64().is_some());
    assert_eq!(fs::read_to_string(invocation)?, args);
    assert_eq!(room.recent_minutes(20)?, minutes);
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_dry_run_starts_no_job_spends_nothing_and_lists_every_refusal() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let fake = dir.path().join("codex");
    write_fixture_script(&fake, "#!/bin/sh\n: > ran\nexit 1\n")?;
    let dry = |extra: Value| -> Result<Value> {
        let mut args = json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"Fix the parser","dry_run":true});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        Ok(transcript(&room, dir.path(), &[tool(1, "call_agent", args)], false)?.remove(0))
    };

    let ok = data(&dry(json!({}))?);
    assert_eq!(ok["dry_run"], true);
    assert_eq!(ok["would_start"], true, "{ok}");
    assert_eq!(ok["role_check"], "accepted");
    assert_eq!(ok["refusals"], json!([]));
    assert_eq!(ok["agent"], "codex");
    assert_eq!(ok["contract"]["agent"], "codex");
    // No agent is senior by default.
    assert_eq!(ok["contract"]["role"], "junior");
    assert_eq!(ok["contract"]["shell"], false);
    let installed = ok["preflight"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["check"] == "installed")
        .unwrap();
    assert_eq!(installed["ok"], true);

    // The default role (junior) with no file access is listed as a refusal (#227); intern is
    // exempt, and the same real call is refused before a job exists.
    let undeclared = data(&dry(json!({"access":null}))?);
    assert_eq!(undeclared["would_start"], false, "{undeclared}");
    assert!(
        undeclared["refusals"][0]
            .as_str()
            .is_some_and(|refusal| refusal.contains("declare its file access")),
        "{undeclared}"
    );
    let intern = data(&dry(json!({"access":null,"role":"intern"}))?);
    assert_eq!(intern["would_start"], true, "{intern}");
    let refused = dry(json!({"access":null,"dry_run":false}))?;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(
        content(&refused).contains("--edit"),
        "{}",
        content(&refused)
    );
    assert_eq!(job_records(&room)?, 0);

    // An exhausted window and an effort above the role's ceiling: both come back at once.
    let sessions = dir.path().join(".codex/sessions");
    fs::create_dir_all(&sessions)?;
    let now = Utc::now();
    fs::write(
        sessions.join("rollout-fixture.jsonl"),
        json!({"timestamp": now, "rate_limits": {"primary": {"used_percent": 100, "resets_at": now + Duration::hours(3)}}}).to_string(),
    )?;
    let refused = data(&dry(
        json!({"role":"intern","model":"gpt-6-astra","effort":"high","model_reason":"Check effort cap"}),
    )?);
    assert_eq!(refused["role_check"], "accepted", "{refused}");
    assert_eq!(refused["would_start"], false);
    let refusals = refused["refusals"].as_array().unwrap();
    assert!(refusals.len() >= 2, "{refused}");
    assert!(
        refusals
            .iter()
            .any(|refusal| refusal.as_str().unwrap().contains("quota")),
        "{refused}"
    );
    assert!(
        refusals
            .iter()
            .any(|refusal| refusal.as_str().unwrap().contains("unsupported effort")),
        "{refused}"
    );

    // Nothing ran, nothing was recorded, nothing was spent.
    assert!(!room.path().join("ran").exists() && !dir.path().join("ran").exists());
    assert_eq!(job_records(&room)?, 0);
    // `Room::init` creates an empty cost log; a dry run adds nothing to it.
    assert_eq!(
        fs::read_to_string(room.path().join("costs.log")).unwrap_or_default(),
        ""
    );
    assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn call_agent_refuses_test_requests_only_with_check_enabled_and_a_writing_role() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    write_fixture_script(&dir.path().join("codex"), "#!/bin/sh\n: > ran\nexit 1\n")?;
    trust_fixture(&room, dir.path())?;
    let config = room.path().join("room.toml");
    let call = |role: Option<&str>, dry_run| -> Result<Value> {
        let mut args = json!({
            "plan": "none", "reason": OUTSIDE_REASON, "agent": "codex", "dry_run": dry_run,
            "task": "Fix the parser.\nRun `cargo test --workspace`."
        });
        if let Some(role) = role {
            args["role"] = json!(role);
            args["role_reason"] = json!("The fixture needs this role.");
        }
        Ok(transcript(&room, dir.path(), &[tool(1, "call_agent", args)], false)?.remove(0))
    };
    let refusal = "The merge queue runs this room's tests when the job finishes and \
                   sends failures back to the agent. Remove the request to run tests or clippy \
                   from the task. Ask for cargo fmt only. Test counts come from the merge record \
                   in job_result.\nThe offending line is \"Run `cargo test --workspace`.\"";

    fs::write(&config, "[check]\nenabled = true\n")?;
    for role in [None, Some("senior"), Some("junior")] {
        let preview = data(&call(role, true)?);
        assert_eq!(preview["would_start"], false, "{preview}");
        assert_eq!(preview["refusals"], json!([refusal]));
    }
    let refused = call(None, false)?;
    assert_eq!(refused["result"]["isError"], true);
    assert_eq!(content(&refused), refusal);
    let intern = data(&call(Some("intern"), true)?);
    assert_eq!(intern["would_start"], true, "{intern}");

    fs::write(config, "[check]\nenabled = false\n")?;
    let allowed = data(&call(None, true)?);
    assert_eq!(allowed["would_start"], true, "{allowed}");
    assert_eq!(allowed["refusals"], json!([]));
    assert_eq!(job_records(&room)?, 0);
    assert!(!room.path().join("ran").exists() && !dir.path().join("ran").exists());
    Ok(())
}

#[test]
fn preflight_refuses_a_missing_agent_before_a_job_exists() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let call = |dry_run: bool| -> Result<Value> {
        Ok(transcript(
            &room,
            dir.path(),
            &[tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"Fix the parser","dry_run":dry_run}),
            )],
            false,
        )?
        .remove(0))
    };
    let refused = call(false)?;
    assert_eq!(refused["result"]["isError"], true);
    let text = content(&refused);
    assert!(
        text.contains("codex not found on PATH") && text.contains("no job was started"),
        "{text}"
    );
    assert_eq!(job_records(&room)?, 0);

    let dry = data(&call(true)?);
    assert_eq!(dry["would_start"], false);
    let installed = dry["preflight"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["check"] == "installed")
        .unwrap();
    assert_eq!(installed["ok"], false);
    assert_eq!(installed["blocking"], true);
    assert_eq!(job_records(&room)?, 0);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn preflight_refuses_a_project_the_sandbox_hides() -> Result<()> {
    let dir = fixture_dir()?;
    let project = dir.path().join(".cache/claude-tmp/project");
    fs::create_dir_all(&project)?;
    let room = Room::init(project.join("room"))?;
    // Claude's own state folder is refused too.
    for agent in ["codex", "claude"] {
        let refused = transcript(
            &room,
            dir.path(),
            &[tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":agent,"task":"Fix the parser"}),
            )],
            false,
        )?
        .remove(0);
        assert_eq!(refused["result"]["isError"], true);
        let text = content(&refused);
        assert!(
            text.contains(".cache/claude-tmp")
                && text.contains("move the project")
                && text.contains("no job was started"),
            "{text}"
        );
    }
    assert_eq!(job_records(&room)?, 0);
    Ok(())
}

#[test]
fn a_model_the_free_plan_cannot_use_is_refused_before_a_job_exists() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    write_fixture_script(&dir.path().join("devin"), FAKE_DEVIN)?;
    let call = |agent: &str, model: &str, dry_run: bool| -> Result<Value> {
        Ok(transcript(
            &room,
            dir.path(),
            &[tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":agent,"task":"Fix the parser","model":model,"model_reason":"Fixture.","allow_unknown_model":true,"dry_run":dry_run}),
            )],
            false,
        )?
        .remove(0))
    };
    let refused = call("devin", "swe-2-flash-high", false)?;
    assert_eq!(refused["result"]["isError"], true);
    let text = content(&refused);
    assert!(
        text.contains("swe-2-flash-high")
            && text.contains("Free")
            && text.contains("another model"),
        "{text}"
    );
    assert_eq!(job_records(&room)?, 0);

    let dry = data(&call("devin", "swe-2-flash-high", true)?);
    assert_eq!(dry["would_start"], false);
    let refusals = dry["refusals"].to_string();
    assert!(
        refusals.contains("swe-2-flash-high") && refusals.contains("Free"),
        "{refusals}"
    );

    assert!(refusals.contains("Accepted on the Free plan: swe-2-flash, swe-2-flash-medium. Retry with model: swe-2-flash."), "{refusals}");
    // The issue's model: `plans.rs` lists adaptive as paid for devin.
    let adaptive = data(&call("devin", "adaptive", true)?);
    assert!(
        adaptive["refusals"].to_string().contains("adaptive"),
        "{adaptive}"
    );

    // A free model and a model the research does not list (unknown) are not refused for the plan.
    for model in ["swe-2-flash", "swe-2-flash-medium", "mystery-model"] {
        let dry = data(&call("devin", model, true)?);
        assert!(
            !dry["refusals"].to_string().contains("plan"),
            "{model}: {dry}"
        );
    }
    assert_eq!(job_records(&room)?, 0);
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn continues_jobs_and_reports_per_call_costs() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let workspace = dir.path().join("workspace");
    fs::create_dir(&workspace)?;
    roomia_core::link_test_program(dir.path(), "git", &roomia_core::test_git_program())?;
    let run_git = |args: &[&str]| -> Result<()> {
        let output = fixture_git(&workspace).args(args).output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    run_git(&["init"])?;
    fs::write(workspace.join("tracked.txt"), "before\n")?;
    fs::write(workspace.join(".gitignore"), ".fixture-*\n")?;
    run_git(&["add", "."])?;
    run_git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.test",
        "commit",
        "-qm",
        "Initial",
    ])?;
    fs::write(workspace.join("unrelated.txt"), "already present")?;
    let room = Room::init_with_workspace(dir.path().join("room"), Some(&workspace))?;
    // The fake keeps its session counters in ignored files of the checkout it runs in.
    share_the_checkout(&room)?;
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
printf '%s\n' "$@" > .fixture-args
for prompt do :; done
printf '%s' "$prompt" > .fixture-prompt
session=
previous=
for arg do
  if [ "$previous" = resume ]; then session="$arg"; fi
  previous="$arg"
done
if [ -z "$session" ]; then
  count=0
  if [ -f .fixture-count ]; then read -r count < .fixture-count; fi
  count=$((count + 1))
  echo "$count" > .fixture-count
  session="thread-$count"
fi
count=0
if [ -f ".fixture-$session" ]; then read -r count < ".fixture-$session"; fi
count=$((count + 1))
echo "$count" > ".fixture-$session"
if [ "$session" = thread-1 ] && [ "$count" = 1 ]; then
  echo "changed by the first task" >> tracked.txt
fi
printf '{"type":"thread.started","thread_id":"%s"}\n' "$session"
printf '{"type":"item.completed","item":{"type":"agent_message","text":"Reply from %s"}}\n' "$session"
printf '{"type":"turn.completed","usage":{"input_tokens":%s,"cached_input_tokens":%s,"output_tokens":%s},"context_start":100,"context_end":150,"steps":2}\n' "$((count * 250))" "$((count * 30))" "$((count * 7))"
"#,
    )?;
    roomia_core::make_test_program(&fake)?;
    let mcp = |name: &str, args: Value| -> Result<Value> {
        Ok(transcript(&room, dir.path(), &[tool(1, name, args)], false)?.remove(0))
    };
    let call = |args| mcp("call_agent", args);
    let first = data(&call(
        json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"First task"}),
    )?);
    assert_eq!(first["session_id"], "thread-1");
    let id = first["id"].as_str().unwrap();
    let second = data(&call(
        json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"Second task"}),
    )?);
    assert_eq!(second["session_id"], "thread-2");
    let second_id = second["id"].as_str().unwrap();
    let prefix = (1..=id.len())
        .map(|len| &id[..len])
        .find(|prefix| !second_id.starts_with(prefix))
        .unwrap();
    let wrong = call(
        json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"claude","task":"Wrong agent","continue":prefix}),
    )?;
    assert!(content(&wrong).contains("belongs to codex, expected claude"));
    let third = data(&call(
        json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"Latest","continue":true}),
    )?);
    assert_eq!(third["session_id"], "thread-2");
    assert_eq!(third["input_tokens"], 250);
    assert_eq!(third["cached_tokens"], 30);
    assert_eq!(third["output_tokens"], 7);
    assert_eq!(third["context_start"], 100);
    assert_eq!(third["context_end"], 150);
    assert_eq!(third["steps"], 2);

    let cli = |args: &[&str]| -> Result<String> {
        let output = roomia_command(dir.path())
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
    let config_path = room.path().join("room.toml");
    let original = fs::read_to_string(&config_path)?;
    fs::write(
        config_path,
        format!("{original}\n[calls]\nmax_context = 120\n"),
    )?;
    // #375: over the limit, naming a job is refused with both numbers and creates no job.
    let records = || -> Result<usize> { Ok(fs::read_dir(room.path().join("jobs"))?.count()) };
    let before = records()?;
    let refused = call(
        json!({"plan":"none","reason":OUTSIDE_REASON,"task":"Use the old job","continue":id}),
    )?;
    assert_eq!(refused["result"]["isError"], true);
    let refusal = content(&refused);
    assert!(refusal.contains("(150 tokens)"), "{refusal}");
    assert!(refusal.contains("max_context (120)"), "{refusal}");
    let preview = data(&call(
        json!({"plan":"none","reason":OUTSIDE_REASON,"task":"Use the old job","continue":id,"dry_run":true}),
    )?);
    assert_eq!(preview["would_start"], false);
    assert!(
        preview["refusals"]
            .to_string()
            .contains("max_context (120)")
    );
    assert_eq!(records()?, before);
    let fourth = data(&call(
        json!({"plan":"none","reason":OUTSIDE_REASON,"task":"Use the old job","continue":id,"fresh":true}),
    )?);
    assert_eq!(fourth["session_id"], "thread-3");
    let prompt = fs::read_to_string(workspace.join(".fixture-prompt"))?;
    assert!(
        prompt
            .starts_with("Previous task\nFirst task\n\nPrevious final reply\nReply from thread-1")
    );
    assert!(prompt.contains("tracked.txt"));
    assert!(!prompt.contains("unrelated.txt"));
    assert!(prompt.contains("Current task\nUse the old job\n\nSee "));
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\non_max_context = 'compact'\n",
    )?;
    assert_eq!(
        cli(&[
            "call",
            "--plan=none",
            "--reason=standalone: fixture work.",
            "--shell-free=fixture work",
            "--read=.",
            "codex",
            "Compact old job",
            "--continue",
            id
        ])?,
        "Reply from thread-1\n"
    );
    assert!(
        fs::read_to_string(workspace.join(".fixture-args"))?
            .contains("-c\nmodel_auto_compact_token_limit=120\n")
    );
    assert_eq!(room.session("codex").as_deref(), Some("thread-1"));

    let costs = room.cost_history()?;
    assert_eq!(costs.len(), 5);
    assert_eq!(costs[2].session_totals.unwrap().input_tokens, 500);
    assert_eq!(costs[4].input_tokens, 250);
    let jobs = cli(&["cost", "--by", "job"])?;
    assert!(jobs.contains(&format!("{id} / codex")));
    assert!(jobs.contains("100->150"));
    let cost_path = room.path().join("costs.log");
    let log = fs::read_to_string(&cost_path)?;
    let (first, rest) = log.split_once('\n').unwrap();
    let mut old: Value = serde_json::from_str(first)?;
    old["time"] = (Utc::now() - Duration::days(2)).to_rfc3339().into();
    fs::write(cost_path, format!("{old}\n{rest}"))?;
    let cost = cli(&["cost", "--since", "1d", "--by", "agent"])?;
    let rows: Vec<_> = cost.lines().collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[1].split_whitespace().collect::<Vec<_>>(),
        ["codex", "(junior)", "1000", "120", "28", "100->150", "8"]
    );
    assert_eq!(
        rows[2].split_whitespace().collect::<Vec<_>>(),
        ["TOTAL", "1000", "120", "28", "-", "8"]
    );
    assert_eq!(
        content(&mcp("cost", json!({"since":"1d","by":"agent"}))?),
        cost
    );
    // Without compaction, `max_context` for the one call keeps the session.
    fs::remove_file(room.path().join("routing.toml"))?;
    let kept = data(&call(
        json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"Keep","continue":id,"max_context":150}),
    )?);
    assert_eq!(kept["session_id"], "thread-1");
    assert_eq!(
        cli(&[
            "call",
            "--plan=none",
            "--reason=standalone: fixture work.",
            "--shell-free=fixture work",
            "--read=.",
            "codex",
            "No limit",
            "--continue",
            id,
            "--max-context",
            "0"
        ])?,
        "Reply from thread-1\n"
    );
    // `continue: true` still starts fresh over the limit without a refusal.
    let latest = data(&call(
        json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"Latest again","continue":true}),
    )?);
    assert_eq!(latest["session_id"], "thread-4");
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn uses_claude_compaction_when_supported_and_records_fallback() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(
        room.path().join("routing.toml"),
        "[claude]\nmax_context = 110000\non_max_context = 'compact'\n",
    )?;
    let fake = dir.path().join("claude");
    fs::write(
        &fake,
        r#"#!/bin/sh
if [ "$1" = --help ]; then
  if [ -f supported ]; then echo "  --autocompact <auto|tokens>"; fi
  exit 0
fi
printf '%s\n' "$@" > args
if [ "$1" = --resume ]; then
  session="$2"
elif [ -f first ]; then
  session=claude-fresh
else
  session=claude-original
  echo first > first
fi
printf '{"type":"system","subtype":"init","session_id":"%s"}\n' "$session"
echo '{"type":"assistant","message":{"id":"msg","usage":{"input_tokens":120001,"output_tokens":2}}}'
echo '{"type":"result","result":"Claude reply","usage":{"input_tokens":120001,"output_tokens":2}}'
"#,
    )?;
    roomia_core::make_test_program(&fake)?;
    let call = |args: Value| -> Result<Value> {
        Ok(data(
            &transcript(&room, dir.path(), &[tool(1, "call_agent", args)], false)?[0],
        ))
    };
    let first = call(
        json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"claude","task":"Claude first task"}),
    )?;
    let id = first["id"].as_str().unwrap();
    let second = call(
        json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"claude","task":"Fallback","continue":id,"fresh":true}),
    )?;
    assert_eq!(second["session_id"], "claude-fresh");
    let args = fs::read_to_string(room.path().join("args"))?;
    assert!(args.contains("Previous task\nClaude first task"));
    let costs = room.cost_history()?;
    assert!(
        costs[1]
            .note
            .as_deref()
            .unwrap()
            .contains("compaction is unavailable")
    );
    fs::write(room.path().join("supported"), "")?;
    let third = call(
        json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"claude","task":"Compact","continue":id}),
    )?;
    assert_eq!(third["session_id"], "claude-original");
    assert_eq!(third["input_tokens"], 120001);
    let args = fs::read_to_string(room.path().join("args"))?;
    assert!(
        args.starts_with("--resume\nclaude-original\n")
            && args.contains("--model\nfixture\n--autocompact\n110000\n"),
        "{args}"
    );
    assert!(room.cost_history()?[2].note.is_none());
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn dry_run_checks_sandbox_settings_before_approval_and_reports_dropped_effort() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(
        room.path().join("routing.toml"),
        "[agy]\nsandbox = 'off'\n[copilot]\nsandbox = 'best-effort'\n[cursor]\nsandbox = 'off'\n",
    )?;
    let dry = |agent: &str, role: &str, read_only: bool| -> Result<Value> {
        let args = json!({"plan":"none","reason":OUTSIDE_REASON,"agent":agent,"role":role,
            "task":"reply ok","read_only":read_only,"effort":"low","dry_run":true});
        Ok(data(
            &transcript(&room, dir.path(), &[tool(1, "call_agent", args)], false)?[0],
        ))
    };
    for (agent, role, message) in [
        ("agy", "senior", "hide-secrets or private"),
        ("cursor", "senior", "--trust needs an enforced sandbox"),
        (
            "copilot",
            "junior",
            "--allow-all-tools needs an enforced sandbox",
        ),
    ] {
        let result = dry(agent, role, false)?;
        assert_eq!(result["would_start"], false, "{result}");
        assert!(result["refusals"].to_string().contains(message), "{result}");
    }
    let preview = dry("copilot", "junior", true)?;
    assert_eq!(preview["attempts"][0]["effort"], Value::Null, "{preview}");
    assert!(
        preview["warnings"]
            .to_string()
            .contains("ignored effort low"),
        "{preview}"
    );
    assert_eq!(job_records(&room)?, 0);
    Ok(())
}

/// Comms C12: the adapter contract refuses a role the CLI cannot run before a job exists,
/// in a dry run and in a real call alike.
#[test]
fn the_adapter_contract_refuses_a_shell_less_role_for_cursor_before_a_job() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let call = |dry_run: bool| -> Result<Value> {
        Ok(transcript(
            &room,
            dir.path(),
            &[tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"cursor","role":"intern","task":"Review the parser","dry_run":dry_run}),
            )],
            false,
        )?
        .remove(0))
    };
    let dry = data(&call(true)?);
    assert_eq!(dry["would_start"], false, "{dry}");
    assert!(
        dry["refusals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|refusal| refusal
                .as_str()
                .unwrap()
                .contains("cannot turn its shell off")),
        "{dry}"
    );
    let contract = dry["preflight"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["check"] == "contract")
        .unwrap();
    assert_eq!(contract["ok"], false);
    let refused = call(false)?;
    assert_eq!(refused["result"]["isError"], true);
    let text = content(&refused);
    assert!(
        text.contains("cannot turn its shell off")
            && text.to_lowercase().contains("no job was started"),
        "{text}"
    );
    assert_eq!(job_records(&room)?, 0);
    Ok(())
}

#[test]
fn call_validates_the_selected_agent_before_creating_a_job() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nrole = 'junior'\nlock_role = true\n[claude]\nmodels = ['sonnet', 'haiku']\n",
    )?;
    let config = home.join(".codex");
    fs::create_dir(&config)?;
    fs::write(
        config.join("models_cache.json"),
        json!({"models": [
            {"slug":"fixture-a","supported_reasoning_levels":[{"effort":"medium"},{"effort":"high"}]},
            {"slug":"fixture-b","supported_reasoning_levels":[{"effort":"low"}]}
        ]}).to_string(),
    )?;
    let requests = [
        tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"review","model":"typo","model_reason":"Fixture."}),
        ),
        tool(
            2,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"review","model":"fixture-a","effort":"low","model_reason":"Fixture."}),
        ),
        tool(
            3,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"review","model":"fixture-b","effort":"not-a-level","model_reason":"Fixture."}),
        ),
        tool(
            4,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"review","role":"admin","model":"fixture-a"}),
        ),
        tool(
            5,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"claude","task":"review","model":"typo","model_reason":"Fixture.","allow_unknown_model":true}),
        ),
        tool(6, "agent_manual", json!({"agent":"codex"})),
    ];
    let replies = transcript(&room, home, &requests, false)?;
    for (reply, expected) in replies.iter().zip([
        "unsupported model \"typo\" (allowed: fixture-a, fixture-b)",
        "unsupported effort \"low\" for fixture-a with role junior (allowed: medium, high)",
        "unsupported effort \"not-a-level\" for fixture-b with role junior (allowed: low)",
        "unknown called role \"admin\"; the roles are intern, junior and senior",
        "unsupported model \"typo\" (allowed: haiku, sonnet)",
    ]) {
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(content(reply).contains(expected), "{reply}");
    }
    assert_eq!(
        data(&replies[5])["models"],
        json!(["fixture-a", "fixture-b"])
    );
    assert!(roomia_core::jobs::Jobs::new(&room).overview()?.is_empty());

    let output = cli(&room, home)
        .args(UNNAMED_CALL)
        .args([
            "codex",
            "review",
            "--model",
            "fixture-b",
            "--effort",
            "nonsense",
            "--model-reason",
            "Fixture.",
        ])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains(
            "codex: unsupported effort \"nonsense\" for fixture-b with role junior (allowed: low)"
        ),
        "{stderr}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn unverified_models_are_warned_on_the_job_start_and_saved_result() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    let codex = home.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
printf '%s\n' '{"type":"thread.started","thread_id":"t"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(codex)?;
    let call = |id, override_cache| {
        tool(
            id,
            "call_agent",
            json!({
                "plan":"none","reason":OUTSIDE_REASON,
                "agent":"codex","task":"review","model":"new-model","background":true,
                "model_reason":"Fixture.",
                "allow_unknown_model":override_cache
            }),
        )
    };
    let result = |id, job: &Value| {
        tool(
            id,
            "job_result",
            json!({"id": format!("id {}", job.as_str().unwrap())}),
        )
    };
    for (override_cache, expected) in [
        (false, "no model list available to verify \"new-model\""),
        (
            true,
            "\"new-model\" is absent from the cached model list (override used)",
        ),
    ] {
        if override_cache {
            let config = home.join(".codex");
            fs::create_dir_all(&config)?;
            fs::write(
                config.join("models_cache.json"),
                r#"{"models":[{"slug":"old-model"}]}"#,
            )?;
        }
        let reply = transcript(&room, home, &[call(1, override_cache)], false)?;
        let started = data(&reply[0]);
        assert!(
            started["warning"].as_str().unwrap().contains(expected),
            "{started}"
        );
        wait_until_settled(&room, started["id"].as_str().unwrap())?;
        let reply = transcript(&room, home, &[result(2, &started["id"])], false)?;
        let result = data(&reply[0]);
        assert_eq!(result["text"], "done", "{result}");
        assert!(
            result["warning"].as_str().unwrap().contains(expected),
            "{result}"
        );
    }
    Ok(())
}

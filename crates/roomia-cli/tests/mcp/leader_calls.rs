use super::*;

fn answer_request(
    room: &Path,
    kind: call_approval::Kind,
    answer: call_approval::Answer,
) -> std::thread::JoinHandle<Result<call_approval::Request>> {
    let room = room.to_owned();
    std::thread::spawn(move || {
        for _ in 0..3000 {
            let pending = call_approval::pending(&room, Utc::now());
            if let Some(request) = pending.into_iter().find(|request| request.kind == kind) {
                call_approval::answer(&room, &request.id, answer, "test")?;
                return Ok(request);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        anyhow::bail!("no {} request was filed", kind.name())
    })
}

/// A follow-up turn past a conversation's round-trip limit (#249). With `ask` it is refused
/// without a `conversation_reason` and asks the app with one: denied, it is refused and the
/// conversation stays open at its limit; approved, the limit goes up by the original amount once
/// and the turn runs. With `cancel` the turn is refused and the conversation ends.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_conversation_turn_past_its_limit_asks_the_app_or_ends_the_conversation() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(room.path().join("room.toml"), "[leader]\nmax_unread = 10\n")?;
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
echo '{"type":"thread.started","thread_id":"fixture"}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"Finished."}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}'
"#,
    )?;
    roomia_core::make_test_program(&fake)?;
    // One round trip is the limit: the opening turn uses it up.
    let routing = |on_limit: &str| {
        format!(
            "[codex]\nsandbox = 'off'\nmodels = ['default-model']\nconversation = true\n\
             conversation_round_trips = 1\nconversation_on_limit = '{on_limit}'\n"
        )
    };
    fs::write(room.path().join("routing.toml"), routing("ask"))?;
    // A resumed Codex turn needs the thread's rollout on disk (`rollout-<stamp>-<thread>.jsonl`
    // under `sessions/YYYY/MM/DD`) whose first line is its `session_meta` record; the fake CLI
    // prints thread `fixture` and writes none.
    let rollouts = dir.path().join(".codex/sessions/2026/12/22");
    fs::create_dir_all(&rollouts)?;
    fs::write(
        rollouts.join("rollout-2026-12-22T10-00-00-fixture.jsonl"),
        format!(
            "{}\n",
            json!({"type": "session_meta", "payload": {"id": "fixture"}})
        ),
    )?;
    let mcp = |args: Value| -> Result<Value> {
        Ok(transcript(&room, dir.path(), &[tool(1, "call_agent", args)], false)?.remove(0))
    };
    let base = |task: &str| json!({"plan": "none", "reason": OUTSIDE_REASON, "task": task, "background": false});
    let open = |task: &str| -> Result<String> {
        let mut args = base(task);
        args["agent"] = "codex".into();
        args["model"] = "default-model".into();
        args["model_reason"] = "Fixture.".into();
        args["conversation"] = true.into();
        let opened = data(&mcp(args)?);
        Ok(opened["id"].as_str().unwrap().to_owned())
    };
    let turn = |id: &str, reason: Option<&str>| -> Result<Value> {
        let mut args = base("Check the second file");
        args["continue"] = id.into();
        args["conversation"] = true.into();
        if let Some(reason) = reason {
            args["conversation_reason"] = reason.into();
        }
        mcp(args)
    };
    let reason = "Two more questions about the same file.";

    let first = open("Review the module")?;
    // Round trip 2 is past the limit: without a conversation_reason it is refused, and no card opens.
    let refused = turn(&first, None)?;
    assert_eq!(refused["result"]["isError"], true);
    assert!(
        content(&refused).contains("Add a conversation_reason"),
        "{}",
        content(&refused)
    );
    assert!(call_approval::pending(room.path(), Utc::now()).is_empty());

    // Denied: refused, naming the limit; the conversation stays open at it.
    let user = answer_request(
        room.path(),
        call_approval::Kind::ConversationLimit,
        call_approval::Answer::Deny,
    );
    let denied = turn(&first, Some(reason))?;
    let asked = user.join().unwrap()?;
    assert_eq!(asked.kind, call_approval::Kind::ConversationLimit);
    assert_eq!(asked.reason.as_deref(), Some(reason));
    assert_eq!(denied["result"]["isError"], true);
    let text = content(&denied);
    assert!(
        text.contains("DENIED")
            && text.contains("round-trip limit")
            && text.contains("limit 1 round trips"),
        "{text}"
    );

    // Approved: the limit goes up by the original 1 once, and the turn runs.
    let user = answer_request(
        room.path(),
        call_approval::Kind::ConversationLimit,
        call_approval::Answer::Approve,
    );
    let approved = turn(&first, Some(reason))?;
    user.join().unwrap()?;
    assert_ne!(approved["result"]["isError"], true, "{approved}");
    // The limit is now 2 with 2 round trips run: the next turn is at the limit again.
    let again = turn(&first, None)?;
    assert_eq!(again["result"]["isError"], true);
    assert!(
        content(&again).contains("Add a conversation_reason"),
        "{}",
        content(&again)
    );

    // Cancel: the turn is refused and the conversation ends, so the job holds no conversation.
    fs::write(room.path().join("routing.toml"), routing("cancel"))?;
    let second = open("Review another module")?;
    let ended = turn(&second, Some(reason))?;
    assert_eq!(ended["result"]["isError"], true);
    assert!(
        content(&ended).contains("conversation is over"),
        "{}",
        content(&ended)
    );
    assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
    let gone = turn(&second, None)?;
    assert!(
        content(&gone).contains("holds no conversation"),
        "{}",
        content(&gone)
    );
    Ok(())
}

/// #400: in a `sync` room a conversation turn without `background` still returns a receipt at
/// once, and `job_cancel` stops the running turn.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn an_mcp_conversation_turn_in_a_sync_room_returns_a_receipt_and_can_be_cancelled() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(room.path().join("room.toml"), "[leader]\nmax_unread = 10\n")?;
    let hold = dir.path().join("hold");
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        format!(
            r#"#!/bin/sh
if [ -f '{}' ]; then exec /bin/sleep 30; fi
echo '{{"type":"thread.started","thread_id":"fixture"}}'
echo '{{"type":"item.completed","item":{{"type":"agent_message","text":"Finished."}}}}'
echo '{{"type":"turn.completed","usage":{{"input_tokens":1,"output_tokens":1}}}}'
"#,
            hold.display()
        ),
    )?;
    roomia_core::make_test_program(&fake)?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nsandbox = 'off'\nmode = 'sync'\nmodels = ['default-model']\n\
         conversation = true\nconversation_round_trips = 3\n",
    )?;
    // The rollout a resumed Codex turn needs, as in the round-trip limit test above.
    let rollouts = dir.path().join(".codex/sessions/2026/12/22");
    fs::create_dir_all(&rollouts)?;
    fs::write(
        rollouts.join("rollout-2026-12-22T10-00-00-fixture.jsonl"),
        format!(
            "{}\n",
            json!({"type": "session_meta", "payload": {"id": "fixture"}})
        ),
    )?;
    let mcp = |name: &str, args: Value| -> Result<Value> {
        Ok(data(
            &transcript(&room, dir.path(), &[tool(1, name, args)], false)?.remove(0),
        ))
    };
    let opened = mcp(
        "call_agent",
        json!({"plan": "none", "reason": OUTSIDE_REASON, "task": "Review the module",
            "agent": "codex", "model": "default-model", "model_reason": "Fixture.",
            "conversation": true, "background": false}),
    )?;
    let id = opened["id"].as_str().context("job id")?;

    fs::write(&hold, "")?;
    let receipt = mcp(
        "call_agent",
        json!({"plan": "none", "reason": OUTSIDE_REASON, "task": "Check the second file",
            "continue": id, "conversation": true, "background": null}),
    )?;
    assert_eq!(receipt["id"], id, "{receipt}");
    assert_eq!(receipt["status"], "running", "{receipt}");
    assert_eq!(receipt["conversation"]["round_trips"], 2, "{receipt}");

    mcp("job_cancel", json!({"id": format!("id {id}")}))?;
    let status = roomia_core::jobs::Jobs::new(&room).status(Some(id))?;
    assert_eq!(status["status"], "failed", "{status}");
    Ok(())
}

#[test]
fn the_marks_of_model_and_effort_decide_a_call() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(room.path().join("room.toml"), "[leader]\nmax_unread = 10\n")?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nsandbox = 'off'\nmodels = ['direct-model', 'ask-model', 'blocked-model']\n",
    )?;
    let config = dir.path().join(".config/roomia");
    fs::create_dir_all(&config)?;
    fs::write(
        config.join("settings.json"),
        json!({
            "model_permissions": {"accounts": {"codex": {
                "models": {"direct-model": "direct", "blocked-model": "blocked"},
                "efforts": {"high": "direct", "max": "blocked"},
            }}},
        })
        .to_string(),
    )?;
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
echo '{"type":"thread.started","thread_id":"fixture"}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"Finished."}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}'
"#,
    )?;
    roomia_core::make_test_program(&fake)?;
    let mcp = |name, args| -> Result<Value> {
        Ok(transcript(&room, dir.path(), &[tool(1, name, args)], false)?.remove(0))
    };
    let call = |agent: &str, extra: Value| -> Result<Value> {
        let mut args = json!({
            "plan": "none", "reason": OUTSIDE_REASON, "agent": agent, "task": "Review the patch",
        });
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        mcp("call_agent", args)
    };
    let refused = |agent: &str, extra: Value| -> Result<String> {
        let refusal = call(agent, extra)?;
        assert_eq!(refusal["result"]["isError"], true, "{refusal}");
        Ok(content(&refusal).to_owned())
    };

    // Denial stops either path, even when the leader supplied a reason.
    for agent in ["codex", "auto"] {
        let user = answer_request(
            room.path(),
            call_approval::Kind::Model,
            call_approval::Answer::Deny,
        );
        let text = refused(
            agent,
            json!({"model": "ask-model", "model_reason": "For context."}),
        )?;
        let request = user.join().unwrap()?;
        assert!(request.detail.contains("ask-model"), "{request:?}");
        assert_eq!(request.reason.as_deref(), Some("For context."));
        assert!(
            text.contains("DENIED") && text.contains("Pick another row"),
            "{text}"
        );
    }

    // A blocked value is refused even with a reason and a direct value beside it.
    for (extra, expected) in [
        (
            json!({"model": "blocked-model", "effort": "high", "model_reason": "Needs it."}),
            "The model blocked-model is blocked for codex.",
        ),
        (
            json!({"model": "direct-model", "effort": "max", "model_reason": "Needs it."}),
            "The effort max is blocked for codex.",
        ),
    ] {
        let text = refused("codex", extra)?;
        assert!(text.contains(expected), "{text}");
    }
    assert!(roomia_core::jobs::Jobs::new(&room).overview()?.is_empty());

    // Direct values, with or without an effort, start with no reason.
    for extra in [
        json!({"model": "direct-model", "effort": "high"}),
        json!({"model": "direct-model"}),
    ] {
        data(&call("codex", extra)?);
    }

    // The job starts only after approval and keeps the explanation.
    let reason = "The patch crosses two crates.\nUse the model with more context.";
    for mut extra in [
        json!({"model": "ask-model"}),
        json!({"model": "direct-model", "effort": "low"}),
    ] {
        extra["model_reason"] = reason.into();
        let user = answer_request(
            room.path(),
            call_approval::Kind::Model,
            call_approval::Answer::Approve,
        );
        let started = data(&call("codex", extra)?);
        assert_eq!(user.join().unwrap()?.reason.as_deref(), Some(reason));
        let status = data(&mcp("job_status", json!({"id": started["id"]}))?);
        assert_eq!(status["model_reason"], reason, "{status}");
    }
    assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
    Ok(())
}

/// A room with Codex and Claude for the menu of models (#373): Codex has a direct, an ask, a
/// blocked and an unmarked model. The fake Codex leaves a file `ran` when it runs.
fn menu_fixture(home: &Path) -> Result<Room> {
    let room = Room::init(home.join("room"))?;
    trust_fixture(&room, home)?;
    fs::write(room.path().join("room.toml"), "[leader]\nmax_unread = 10\n")?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nsandbox = 'off'\n\
         models = ['direct-model', 'ask-model', 'blocked-model', 'other-model']\n\
         [claude]\nsandbox = 'off'\nmodels = ['claude-model']\n",
    )?;
    let config = home.join(".config/roomia");
    fs::create_dir_all(&config)?;
    fs::write(
        config.join("settings.json"),
        json!({"model_permissions": {"accounts": {
            "codex": {
                "models": {
                    "direct-model": "direct", "ask-model": "ask", "blocked-model": "blocked",
                },
                "efforts": {"high": "direct", "max": "blocked"},
            },
            "claude": {"models": {"claude-model": "direct"}},
        }}})
        .to_string(),
    )?;
    write_fixture_script(
        &home.join("codex"),
        &format!(
            r#"#!/bin/sh
if [ "$1" = app-server ]; then
    read -r request
    : > "$HOME/refreshed"
    echo '{{"id":2,"result":{{"rateLimits":{{"primary":{{"usedPercent":25}}}}}}}}'
    exit 0
fi
: > '{}'
echo '{{"type":"thread.started","thread_id":"fixture"}}'
echo '{{"type":"item.completed","item":{{"type":"agent_message","text":"Finished."}}}}'
echo '{{"type":"turn.completed","usage":{{"input_tokens":1,"output_tokens":1}}}}'
"#,
            home.join("ran").display()
        ),
    )?;
    // Claude's quota refresh uses Haiku. Refuse any actual job.
    let reading = json!({"type": "rate_limit_event", "rate_limit_info": {
        "rateLimitType": "five_hour", "utilization": 0.40,
        "resetsAt": (Utc::now() + Duration::hours(2)).timestamp()
    }});
    write_fixture_script(
        &home.join("claude"),
        &format!(
            r#"#!/bin/sh
[ "$1" = --model ] && [ "$2" = haiku ] || exit 1
echo '{reading}'
"#
        ),
    )?;
    Ok(room)
}

/// The number of the row of a menu with this model.
fn menu_row(menu: &Value, model: &str) -> Result<u64> {
    let rows = menu["rows"].as_array().context("rows")?;
    rows.iter()
        .find(|row| row["model"] == model)
        .and_then(|row| row["n"].as_u64())
        .with_context(|| format!("no row for {model}: {menu}"))
}

#[test]
fn a_leader_call_without_a_model_starts_nothing_and_returns_the_menu() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = menu_fixture(home)?;
    let menu = |extra: Value| -> Result<Value> {
        let mut args = json!({
            "plan": "none", "reason": OUTSIDE_REASON, "task": "Review the patch", "model": null,
        });
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let reply = transcript(&room, home, &[tool(1, "call_agent", args)], false)?.remove(0);
        Ok(data(&reply))
    };
    let agents = |menu: &Value| -> BTreeSet<String> {
        let rows = menu["rows"].as_array().unwrap();
        rows.iter()
            .map(|row| row["agent"].as_str().unwrap().to_owned())
            .collect()
    };

    // A named agent gets its own rows: the model marked ask says so, the blocked one is left out
    // and the unmarked one also gets an unrated row.
    menu(json!({"agent": "codex", "dry_run": true}))?;
    assert!(!home.join("refreshed").exists());
    let named = menu(json!({"agent": "codex"}))?;
    assert_eq!(agents(&named), BTreeSet::from(["codex".to_owned()]));
    let rows = named["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "{named}");
    let direct = &rows[menu_row(&named, "direct-model")? as usize - 1];
    assert_eq!(direct["effort"], "high");
    assert_eq!(direct["score"], "unrated");
    assert!(
        direct["left"].as_str().unwrap().starts_with("75%"),
        "{direct}"
    );
    assert!(direct.get("ask").is_none(), "{direct}");
    let ask = &rows[menu_row(&named, "ask-model")? as usize - 1];
    assert_eq!(ask["ask"], true, "{ask}");
    let text = named.to_string();
    assert!(!text.contains("blocked-model"), "{text}");
    assert!(text.contains("other-model"), "{text}");
    assert!(home.join("refreshed").exists());
    // Without test results price and quota decide the recommendation.
    assert_eq!(named["category"], "analyze");
    assert_eq!(named["level"], 2);
    assert_eq!(named["guessed"], true);
    assert_eq!(named["note"], "no rated choices for analyze");
    assert_eq!(
        rows.iter().filter(|row| row["rec"] == true).count(),
        1,
        "{named}"
    );
    let told = menu(json!({"agent": "codex", "category": "plan", "level": 3, "score": 8}))?;
    assert_eq!(told["category"], "plan");
    assert_eq!(told["level"], 3);
    assert_eq!(told["score"], 8);
    assert_eq!(told["rows"].as_array().unwrap().len(), 3);
    assert_eq!(told["guessed"], false);

    // `auto`, or no agent, gets the rows of every agent.
    let both = BTreeSet::from(["claude".to_owned(), "codex".to_owned()]);
    let auto = menu(json!({"agent": "auto"}))?;
    assert_eq!(agents(&auto), both);
    let claude = &auto["rows"][menu_row(&auto, "claude-model")? as usize - 1];
    assert!(
        claude["left"].as_str().unwrap().starts_with("60%"),
        "{claude}"
    );
    assert_eq!(agents(&menu(json!({}))?), both);

    // The command line prints the same rows as a table.
    let output = cli(&room, home)
        .args(UNNAMED_CALL)
        .args(["codex", "Review the patch", "--score", "8"])
        .output()?;
    let table = String::from_utf8(output.stdout)?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(table.contains("minimum 8/10"), "{table}");
    assert!(
        table.contains("category analyze, level 2 (guessed; pass category and level to change)"),
        "{table}"
    );
    assert!(
        table
            .lines()
            .any(|line| line.contains("ask-model") && line.ends_with("needs user approval")),
        "{table}"
    );

    assert!(!home.join("ran").exists());
    assert_eq!(job_records(&room)?, 0);
    assert!(roomia_core::jobs::Jobs::new(&room).overview()?.is_empty());
    assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
    Ok(())
}

#[test]
fn a_pick_starts_its_row_and_a_row_that_no_longer_holds_returns_a_new_menu() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = menu_fixture(home)?;
    write_codex_quota(home, 10)?;
    // A menu lives in the memory of one server, so every call goes to the same one.
    let mut child = mcp(&room, home)?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut call = |extra: Value| -> Result<Value> {
        let mut args = json!({
            "plan": "none", "reason": OUTSIDE_REASON, "agent": "auto", "task": "Review the patch",
        });
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        writeln!(input, "{}", tool(1, "call_agent", args))?;
        response(&mut output)
    };
    let model_of = |job: &Value| -> Result<(String, String, Option<String>)> {
        let id = job["id"].as_str().context("job id")?;
        let ran = roomia_core::jobs::Jobs::new(&room)
            .model_of(id)
            .context("job model")?;
        let effort = ran.effort.map(|effort| effort.name().to_owned());
        Ok((ran.agent, ran.model, effort))
    };
    let row = |model: &str| {
        let effort = Some("high".to_owned());
        ("codex".to_owned(), model.to_owned(), effort)
    };

    // A picked row uses the same approval path as a named choice.
    let menu = data(&call(json!({"model": null}))?);
    let ask = menu_row(&menu, "ask-model")?;
    let user = answer_request(
        room.path(),
        call_approval::Kind::Model,
        call_approval::Answer::Deny,
    );
    let refused =
        call(json!({"menu": menu["menu"], "pick": ask, "model_reason": "It needs more context."}))?;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(content(&refused).contains("DENIED"), "{refused}");
    assert!(user.join().unwrap()?.detail.contains("effort high"));
    assert_eq!(job_records(&room)?, 0);
    let user = answer_request(
        room.path(),
        call_approval::Kind::Model,
        call_approval::Answer::Approve,
    );
    let picked = data(&call(json!({"menu": menu["menu"], "pick": ask}))?);
    assert!(user.join().unwrap()?.reason.is_none());
    assert_eq!(picked["quota"], "5 h 10%, weekly 20% used");
    assert_eq!(model_of(&picked)?, row("ask-model"));

    // A direct row needs none.
    let direct = menu_row(&menu, "direct-model")?;
    let picked = data(&call(json!({"menu": menu["menu"], "pick": direct}))?);
    assert_eq!(model_of(&picked)?, row("direct-model"));
    let id = picked["id"].as_str().context("job id")?;
    wait_until_settled(&room, id)?;

    // A call that continues the job keeps its model and effort, and the receipt says so.
    let next = data(&call(
        json!({"agent": "codex", "continue": id, "background": true}),
    )?);
    assert_eq!(
        next["inherited"],
        format!("model and effort taken from job {id}")
    );
    assert_eq!(model_of(&next)?, row("direct-model"));
    wait_until_settled(&room, next["id"].as_str().context("job id")?)?;
    assert_eq!(job_records(&room)?, 3);

    // An id this server does not know, or a menu for another task, gets a new menu.
    for (extra, expected) in [
        (
            json!({"menu": "nope", "pick": 1}),
            "menu nope is unknown or older than 10 minutes",
        ),
        (
            json!({"menu": menu["menu"], "pick": direct, "task": "Review the docs"}),
            "was for another task",
        ),
    ] {
        let fresh = data(&call(extra)?);
        assert_ne!(fresh["menu"], menu["menu"]);
        let why = fresh["why"].as_str().context("why")?;
        assert!(why.contains(expected), "{why}");
    }

    // The quota ran out after the menu was given.
    write_codex_quota(home, 100)?;
    let fresh = data(&call(json!({"menu": menu["menu"], "pick": direct}))?);
    assert_ne!(fresh["menu"], menu["menu"]);
    let why = fresh["why"].as_str().context("why")?;
    assert!(
        why.starts_with(&format!("row {direct} no longer holds: ")),
        "{why}"
    );
    let rows = fresh["rows"].as_array().context("rows")?;
    assert!(rows.iter().all(|row| row["agent"] != "codex"), "{fresh}");
    assert_eq!(job_records(&room)?, 3);
    assert!(call_approval::pending(room.path(), Utc::now()).is_empty());

    drop(input);
    drop(output);
    child.wait()?;
    Ok(())
}

#[test]
fn leader_timeout_above_the_role_limit_needs_caps_reason_and_approval() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(room.path().join("room.toml"), "[leader]\nmax_unread = 10\n")?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nsandbox = 'off'\nmodels = ['default-model']\n",
    )?;
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
echo '{"type":"thread.started","thread_id":"fixture"}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"Finished."}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}'
"#,
    )?;
    roomia_core::make_test_program(&fake)?;
    let mcp = |name, args| -> Result<Value> {
        Ok(transcript(&room, dir.path(), &[tool(1, name, args)], false)?.remove(0))
    };
    let no_jobs =
        || -> Result<bool> { Ok(roomia_core::jobs::Jobs::new(&room).overview()?.is_empty()) };
    let missing_intern = "codex asks for timeout 20m, above the intern role's default time limit 15m. Add a caps_reason with one or two lines explaining why this time limit is needed.";
    let mut args = json!({
        "plan": "none", "reason": OUTSIDE_REASON, "agent": "codex",
        "role": "intern", "task": "Review the patch", "timeout": "20m",
        "model": "default-model", "model_reason": "Fixture.",
    });

    // Without a caps_reason the call is refused before any spend and no card opens. Other
    // reason fields do not stand in for it.
    for extra in [json!({}), json!({"model_reason": "Needs a longer run."})] {
        let mut refused = args.clone();
        refused
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let refusal = mcp("call_agent", refused)?;
        assert_eq!(refusal["result"]["isError"], true);
        assert!(
            content(&refusal).contains(missing_intern),
            "{}",
            content(&refusal)
        );
    }
    assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
    assert!(no_jobs()?);

    // A dry run lists the same refusal, and with the reason the approval it would wait for,
    // without filing a card or starting a job. At or below the role limit asks for nothing.
    let mut dry = args.clone();
    dry["dry_run"] = true.into();
    let preview = data(&mcp("call_agent", dry.clone())?);
    assert!(
        preview["refusals"].to_string().contains(missing_intern),
        "{preview}"
    );
    dry["caps_reason"] = "The log is large.".into();
    let preview = data(&mcp("call_agent", dry.clone())?);
    assert_eq!(preview["refusals"], json!([]), "{preview}");
    assert!(
        preview["asks"]
            .to_string()
            .contains("timeout 20m is above the intern role's default time limit 15m"),
        "{preview}"
    );
    dry.as_object_mut().unwrap().remove("caps_reason");
    dry["timeout"] = "15m".into();
    let at_limit_preview = data(&mcp("call_agent", dry)?);
    assert_eq!(
        at_limit_preview["refusals"],
        json!([]),
        "{at_limit_preview}"
    );
    assert_eq!(at_limit_preview["asks"], json!([]), "{at_limit_preview}");
    assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
    assert!(no_jobs()?);

    // With the reason, an explicit Deny cancels the call without creating a job.
    let caps_reason = "The log is large.\nInspection takes longer than 15m.";
    args["caps_reason"] = caps_reason.into();
    let user = answer_request(
        room.path(),
        call_approval::Kind::Caps,
        call_approval::Answer::Deny,
    );
    let denied = mcp("call_agent", args.clone())?;
    let asked = user.join().unwrap()?;
    assert_eq!(asked.account, "codex");
    assert_eq!(asked.role.as_deref(), Some("intern"));
    assert_eq!(asked.detail, "timeout 20m (intern limit 15m)");
    assert_eq!(asked.reason.as_deref(), Some(caps_reason));
    assert_eq!(denied["result"]["isError"], true);
    let text = content(&denied);
    assert!(
        text.contains("DENIED") && text.contains("Do not repeat"),
        "{text}"
    );
    assert!(no_jobs()?);

    // Junior/senior have a 60m default limit: above it needs caps_reason and Approve starts it.
    args["role"] = "junior".into();
    args["timeout"] = "90m".into();
    args.as_object_mut().unwrap().remove("caps_reason");
    let missing_junior = "codex asks for timeout 90m, above the junior role's default time limit 60m. Add a caps_reason with one or two lines explaining why this time limit is needed.";
    let refusal = mcp("call_agent", args.clone())?;
    assert_eq!(refusal["result"]["isError"], true);
    assert!(
        content(&refusal).contains(missing_junior),
        "{}",
        content(&refusal)
    );

    args["caps_reason"] = caps_reason.into();
    let user = answer_request(
        room.path(),
        call_approval::Kind::Caps,
        call_approval::Answer::Approve,
    );
    let started = data(&mcp("call_agent", args.clone())?);
    let asked = user.join().unwrap()?;
    assert_eq!(asked.role.as_deref(), Some("junior"));
    assert_eq!(asked.detail, "timeout 90m (junior limit 60m)");
    assert!(started["id"].is_string(), "{started}");

    // At the role limit (60m) or with no timeout asks for nothing.
    args.as_object_mut().unwrap().remove("caps_reason");
    args["timeout"] = "60m".into();
    data(&mcp("call_agent", args.clone())?);
    assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
    args.as_object_mut().unwrap().remove("timeout");
    data(&mcp("call_agent", args)?);
    assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
    Ok(())
}

/// `above_default` in settings.json, for the role and the time limit: `deny` refuses and `reason`
/// runs on the written reason, both without a card; `ask`, the default, opens the card.
#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn above_default_modes_deny_or_take_the_written_reason() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(room.path().join("room.toml"), "[leader]\nmax_unread = 10\n")?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nsandbox = 'off'\nrole = 'intern'\nmodels = ['default-model', 'other-model']\n",
    )?;
    let settings = |mode: Value| -> Result<()> {
        let config = dir.path().join(".config/roomia");
        fs::create_dir_all(&config)?;
        fs::write(
            config.join("settings.json"),
            json!({"above_default": {"codex": mode}, "model_permissions": {"accounts": {
              "codex": {"models": {"default-model":"direct","other-model":"direct"}, "efforts":{"medium":"direct"}}
            }}}).to_string(),
        )?;
        Ok(())
    };
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
echo '{"type":"thread.started","thread_id":"fixture"}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"Finished."}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}'
"#,
    )?;
    roomia_core::make_test_program(&fake)?;
    let mcp = |name, args| -> Result<Value> {
        Ok(transcript(&room, dir.path(), &[tool(1, name, args)], false)?.remove(0))
    };
    let base = json!({
        "plan": "none", "reason": OUTSIDE_REASON, "agent": "codex",
        "role": "intern", "task": "Review the patch",
        "model": "default-model", "model_reason": "Fixture.",
    });
    let with = |extra: &Value| {
        let mut args = base.clone();
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        args
    };
    let model = json!({
        "model": "other-model", "effort": "medium", "model_reason": "Needs it.",
    });
    let above = [
        (
            "role",
            json!({"role": "junior", "role_reason": "Needs to edit."}),
        ),
        // Above both the intern and the junior limit.
        (
            "caps",
            json!({"timeout": "90m", "caps_reason": "The log is large."}),
        ),
    ];

    settings(json!({"role": "deny", "caps": "deny"}))?;
    for (kind, extra) in &above {
        let refusal = mcp("call_agent", with(extra))?;
        assert_eq!(refusal["result"]["isError"], true, "{kind}");
        let expected = format!("above_default {kind} is deny");
        assert!(
            content(&refusal).contains(&expected),
            "{}",
            content(&refusal)
        );
        let mut dry = with(extra);
        dry["dry_run"] = true.into();
        let preview = data(&mcp("call_agent", dry)?);
        assert!(
            preview["refusals"].to_string().contains(&expected),
            "{preview}"
        );
        assert_eq!(preview["asks"], json!([]), "{preview}");
    }
    assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
    assert!(roomia_core::jobs::Jobs::new(&room).overview()?.is_empty());
    // Within the limits nothing is refused.
    data(&mcp("call_agent", with(&model))?);

    // A role above the limit still opens its card, also beside a reasoned model and effort.
    settings(json!({"role": "ask"}))?;
    let mut raised = with(&model);
    raised
        .as_object_mut()
        .unwrap()
        .extend(above[0].1.as_object().unwrap().clone());
    let user = answer_role_request(room.path(), call_approval::Answer::Approve);
    let started = data(&mcp("call_agent", raised)?);
    let asked = user.join().unwrap()?;
    assert_eq!(asked.role.as_deref(), Some("junior"));
    assert_eq!(asked.reason.as_deref(), Some("Needs to edit."));
    assert!(started["id"].is_string(), "{started}");

    settings(json!({"role": "reason", "caps": "reason"}))?;
    let mut all = with(&model);
    for (_, extra) in &above {
        all.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
    }
    let started = data(&mcp("call_agent", all)?);
    assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
    let status = data(&mcp("job_status", json!({"id": started["id"]}))?);
    assert_eq!(status["model_reason"], "Needs it.", "{status}");
    assert_eq!(
        status["above_default_reasons"],
        json!({"role": "Needs to edit.", "caps": "The log is large."}),
        "{status}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn leader_call_limit_counts_unread_successes_and_failures() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let config = room.path().join("room.toml");
    fs::write(&config, "[calls]\nnotes = 'none'\nreply_lines = 0\n")?;
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
for task do :; done
case "$task" in
  slow-ok|slow-fail)
    until [ -f "release" ]; do /bin/sleep 0.02; done
    ;;
esac
if [ "$task" = slow-fail ]; then
  echo 'fixture failed' >&2
  exit 1
fi
echo '{"type":"thread.started","thread_id":"fixture"}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"Finished."}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}'
"#,
    )?;
    roomia_core::make_test_program(&fake)?;
    let mcp = |name, args| -> Result<Value> {
        Ok(transcript(&room, dir.path(), &[tool(1, name, args)], false)?.remove(0))
    };
    let call = |task, background| {
        mcp(
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex", "task":task, "background":background, "timeout":"8s"}),
        )
    };
    let selector = |id: &Value| json!({"id": format!("id {}", id.as_str().unwrap())});
    let ok = data(&call("slow-ok", true)?)["id"].clone();
    let fail = data(&call("slow-fail", true)?)["id"].clone();
    let unread = || -> Result<Vec<Value>> {
        let status = data(&mcp("room_status", json!({"compact":true}))?);
        Ok(status["unread_jobs"].as_array().unwrap().clone())
    };
    assert!(unread()?.is_empty());
    fs::write(room.path().join("release"), "")?;
    let started = std::time::Instant::now();
    let unread = loop {
        let jobs = unread()?;
        if jobs.len() == 2 {
            break jobs;
        }
        anyhow::ensure!(
            started.elapsed().as_secs() < 8,
            "jobs did not finish: {jobs:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(
        unread
            .iter()
            .any(|job| job["id"] == ok && job["status"] == "done")
    );
    assert!(
        unread
            .iter()
            .any(|job| job["id"] == fail && job["status"] == "failed"),
        "{unread:?}"
    );
    let refusal = call("blocked", false)?;
    assert_eq!(refusal["result"]["isError"], true);
    let message = content(&refusal);
    assert!(
        message.contains(ok.as_str().unwrap()) && message.contains(fail.as_str().unwrap()),
        "{message}"
    );
    assert!(message.contains("first with `job_result`"), "{message}");
    assert!(
        message.contains(unread[0]["task"].as_str().unwrap()),
        "{message}"
    );

    fs::write(&config, "[leader]\nmax_unread = 2\n")?;
    data(&call("at the limit", false)?);
    fs::write(&config, "[leader]\nmax_unread = 1\n")?;
    assert_eq!(call("above the limit", true)?["result"]["isError"], true);
    data(&mcp("job_result", selector(&ok))?);
    data(&call("one unread", false)?);
    fs::write(&config, "")?;
    assert_eq!(
        call("failed job is still unread", false)?["result"]["isError"],
        true
    );
    data(&mcp("job_dismiss", selector(&fail))?);
    data(&call("nothing unread", false)?);

    let waiting = data(&call("read by MCP result", true)?)["id"].clone();
    wait_until_settled(&room, waiting.as_str().unwrap())?;
    let reply = data(&mcp("job_result", selector(&waiting))?);
    assert_eq!(reply["text"], "Finished.");
    let waiting = data(&call("read by CLI wait", true)?)["id"].clone();
    let selector = selector(&waiting);
    let output = cli(&room, dir.path())
        .args(["job", "wait", selector["id"].as_str().unwrap()])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    data(&call("both waits cleared their results", false)?);
    Ok(())
}

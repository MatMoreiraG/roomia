use super::*;

#[test]
fn direct_calls_take_optional_plan_membership_and_record_it_in_status() -> Result<()> {
    let fixture = WorktreeFixture::new(false, "off")?;
    let room = &fixture.room;
    let invoke = |name, args| -> Result<Value> {
        Ok(transcript(room, fixture.root.path(), &[tool(1, name, args)], false)?.remove(0))
    };
    let proposal = data(&invoke(
        "plan",
        json!({"goal":"Update the workspace","paths":["retained","ordinary"],"max_tasks":2}),
    )?);
    let plan = proposal["id"].as_str().context("missing plan id")?;
    let call = |args| invoke("call_agent", args);
    // `plan` is optional: each of these is accepted (dry run, so no job starts).
    for extra in [
        json!({}),
        json!({"plan":"none"}),
        json!({"plan":"none","reason":"one\ntwo"}),
        json!({"plan":"none","reason":"Refactor the parser"}),
        json!({"plan":"none","reason":"standalone:"}),
        json!({"reason":"no plan at all"}),
    ] {
        let mut args = json!({"agent":"chair-a","task":"hold-agent","dry_run":true});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let reply = call(args)?;
        assert_ne!(reply["result"]["isError"], true, "{}", content(&reply));
    }
    for args in [
        &["call", "chair-a", "hold-agent", "--dry-run"][..],
        &[
            "call",
            "chair-a",
            "hold-agent",
            "--plan",
            "none",
            "--dry-run",
        ][..],
    ] {
        let output = fixture
            .command()
            .args(args)
            .args(["--model=fixture", "--model-reason=Fixture."])
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let invalid = call(json!({
        "agent":"chair-a","task":"hold-agent","plan":{"id":plan,"task":9}
    }))?;
    assert_eq!(invalid["result"]["isError"], true);
    assert!(content(&invalid).contains("has no task 9"));
    let jobs = roomia_core::jobs::Jobs::new(room);
    assert!(jobs.overview()?.is_empty());

    let reason = "outside this goal: Triage a separate report while the plan is open.";
    let outside = data(&call(json!({
        "agent":"chair-b","task":"triage","plan":"none","reason":reason
    }))?);
    let outside_id = outside["id"].as_str().context("missing outside job id")?;
    assert_eq!(
        jobs.status(Some(&format!("id {outside_id}")))?["outside_plan_reason"],
        reason
    );
    let status = data(&invoke("room_status", json!({"compact":true}))?);
    assert_eq!(status["outside_plan_reasons"][outside_id], reason);
    let output = fixture.command().args(["status", "--json"]).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let status: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(status["room"]["outside_plan_reasons"][outside_id], reason);

    let request = json!({
        "agent":"chair-a","task":"hold-agent","background":true,"plan":{"id":plan,"task":1}
    });
    let linked = data(&call(request.clone())?);
    let id = linked["id"].as_str().context("missing linked job id")?;
    wait_for_file(&fixture.root.path().join("chair-a/holding"))?;
    let plan_status = data(&invoke("plan", json!({"id":plan}))?);
    assert_eq!(plan_status["tasks"][0]["job"], id);
    assert_eq!(plan_status["tasks"][0]["state"], "running");
    let status = jobs.status(Some(&format!("id {id}")))?;
    assert_eq!(status["plan_id"], plan);
    assert_eq!(status["plan_task"], 1);
    let duplicate = call(request)?;
    assert_eq!(duplicate["result"]["isError"], true);
    assert!(content(&duplicate).contains("already has job"));
    fixture.release("chair-a")?;
    assert_eq!(wait_until_settled(room, id)?["status"], "done");

    let reference = format!("{plan}:2");
    let output = fixture
        .command()
        .args(["call", "chair-b", "ordinary", "--plan", &reference])
        .args(["--read", "."])
        .args(["--model=fixture", "--model-reason=Fixture."])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let saved = roomia_core::plan::Plan::load(room.path(), plan)?;
    assert_eq!(saved.tasks[0].job.as_deref(), Some(id));
    let cli_id = saved.tasks[1]
        .job
        .as_deref()
        .context("missing CLI job link")?;
    let status = jobs.status(Some(&format!("id {cli_id}")))?;
    assert_eq!(status["plan_id"], plan);
    assert_eq!(status["plan_task"], 2);
    assert_eq!(status["status"], "done");
    Ok(())
}

#[test]
fn a_plain_reason_is_kept_on_the_job() -> Result<()> {
    let fixture = WorktreeFixture::new(false, "off")?;
    let room = &fixture.room;
    let invoke = |name, args| -> Result<Value> {
        Ok(transcript(room, fixture.root.path(), &[tool(1, name, args)], false)?.remove(0))
    };
    let routing = room.path().join("routing.toml");
    let text = fs::read_to_string(&routing)?;
    fs::write(&routing, text.replace("models = ['fixture']\n", ""))?;
    let call = |args| invoke("call_agent", args);

    // A plain reason is kept on the job record and shown as `reason` in the jobs list
    // and in job_result.
    let reason = "triage the flaky fixture test";
    let started = data(&call(json!({
        "agent": "chair-a", "task": "triage", "reason": reason, "background": true
    }))?);
    let id = started["id"].as_str().context("missing job id")?;
    wait_until_settled(room, id)?;
    let jobs = roomia_core::jobs::Jobs::new(room);
    assert_eq!(jobs.status(Some(&format!("id {id}")))?["reason"], reason);
    let listed = jobs
        .overview()?
        .into_iter()
        .find(|job| job["id"] == id)
        .context("job missing from the jobs list")?;
    assert_eq!(listed["reason"], reason);
    let result = data(&invoke("job_result", json!({"id": id}))?);
    assert_eq!(result["reason"], reason);
    Ok(())
}

#[test]
fn a_plan_runs_disjoint_parts_together_and_orders_the_overlapping_one() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let room_toml = fixture.room.path().join("room.toml");
    let max_unread = |from: &str, to: &str| -> Result<()> {
        let text = fs::read_to_string(&room_toml)?;
        fs::write(&room_toml, text.replace(from, to))?;
        Ok(())
    };
    max_unread("max_unread = 100", "max_unread = 0")?;
    let project = fixture.room.workspace();
    let routing = fixture.room.path().join("routing.toml");
    let mut text = fs::read_to_string(&routing)?;
    text.push_str("[codex]\nenabled = false\n");
    fs::write(&routing, text)?;
    // Each part writes its own path, holding until released so the parts can be seen together.
    write_fixture_script(
        &fixture.root.path().join("codex"),
        r#"#!/bin/sh
set -eu
case "$*" in
    *"goal: a/x."*) printf 'x\n' > a/x ;;
    *"goal: a."*) /bin/mkdir -p a; printf 'one\n' > a/one ;;
    *"goal: b."*) printf 'b\n' > b ;;
    *"goal: c."*) printf 'c\n' > c ;;
    *) exit 3 ;;
esac
: > "$CODEX_HOME/holding"
attempt=0
while [ "$attempt" -lt 6000 ]; do
    [ -e "$CODEX_HOME/release" ] && break
    /bin/sleep 0.05
    attempt=$((attempt + 1))
done
printf '%s\n' '{"type":"thread.started","thread_id":"plan-thread"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
"#,
    )?;
    let agents = ["chair-a", "chair-b", "chair-reader"];
    let replies = transcript(
        &fixture.room,
        fixture.root.path(),
        &[tool(
            1,
            "plan",
            json!({"goal": "Write your file", "paths": ["a", "b", "./c", "a/x", "../outside"]}),
        )],
        false,
    )?;
    let proposal = data(&replies[0]);
    let id = proposal["id"]
        .as_str()
        .context("missing plan id")?
        .to_owned();
    let text = proposal["text"].as_str().unwrap();
    assert!(text.contains("4 tasks in 2 stages"), "{text}");
    let tasks = proposal["tasks"].as_array().unwrap();
    let picked: Vec<&str> = tasks
        .iter()
        .map(|task| task["agent"].as_str().unwrap())
        .collect();
    assert_eq!(picked, ["chair-a", "chair-b", "chair-reader", "chair-a"]);
    assert_eq!(tasks[3]["after"], json!([1]));
    assert_eq!(tasks[3]["stage"], 2);
    assert!(
        proposal["warnings"]
            .to_string()
            .contains("leaves the workspace")
    );
    // Proposing dispatched nothing.
    let jobs_dir = fixture.room.path().join("jobs");
    assert!(!jobs_dir.exists() || fs::read_dir(&jobs_dir)?.next().is_none());

    let replies = transcript(
        &fixture.room,
        fixture.root.path(),
        &[tool(2, "plan_dispatch", json!({"id": id}))],
        false,
    )?;
    let dispatched = data(&replies[0]);
    let started = dispatched["started"].as_array().unwrap();
    assert_eq!(started.len(), 3, "{dispatched}");
    assert!(
        dispatched["summary"]
            .as_str()
            .unwrap()
            .contains("1 waiting for earlier tasks")
    );
    assert_eq!(
        dispatched["tasks"][3]["state"],
        "waiting for task 1 to land"
    );
    // The three disjoint parts run at the same time, one per agent, each in its own checkout.
    for agent in agents {
        wait_for_file(&fixture.root.path().join(agent).join("holding"))?;
    }
    let jobs = roomia_core::jobs::Jobs::new(&fixture.room);
    for (line, agent) in started.iter().zip(agents) {
        let status = jobs.status(Some(&format!("id {}", line["job"].as_str().unwrap())))?;
        assert_eq!(status["status"], "running", "{status:#}");
        assert_eq!(status["agent"], agent);
    }
    for agent in agents {
        fixture.release(agent)?;
    }
    for line in started {
        let status = wait_until_settled(&fixture.room, line["job"].as_str().unwrap())?;
        assert_eq!(status["status"], "done", "{status}");
    }

    // The unread-results rule refuses the next MCP dispatch; the task stays ready.
    let replies = transcript(
        &fixture.room,
        fixture.root.path(),
        &[tool(3, "plan_dispatch", json!({"id": id}))],
        false,
    )?;
    let refused = data(&replies[0]);
    assert_eq!(refused["started"], json!([]));
    assert_eq!(refused["refused"][0]["n"], 4, "{refused}");
    assert!(
        refused["summary"]
            .as_str()
            .unwrap()
            .contains("3 of 4 landed"),
        "{refused}"
    );

    // The runner of task 1 hit the same lock when it landed: one notice, task 4 still ready.
    let not_started = format!("plan:{id}:task:4:not-started");
    wait_for_event(&fixture.room, &not_started)?;
    assert_eq!(event_count(&fixture.room, &not_started), 1);

    // With `[calls] runner = "detached"` the CLI dispatch meets the same lock; lift it.
    max_unread("max_unread = 0", "max_unread = 100")?;
    let output = fixture.command().args(["plan", "dispatch", &id]).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let saved = roomia_core::plan::Plan::load(fixture.room.path(), &id)?;
    let job = saved.tasks[3].job.clone().context("task 4 did not start")?;
    assert_eq!(wait_until_settled(&fixture.room, &job)?["status"], "done");
    let output = fixture.command().args(["plan", "status", &id]).output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout.starts_with(&format!("Plan {id}: all 4 tasks landed.")),
        "{stdout}"
    );
    // The last landing told the leader once; the refused start was not told again.
    let landed = format!("plan:{id}:landed");
    wait_for_event(&fixture.room, &landed)?;
    assert_eq!(event_count(&fixture.room, &landed), 1);
    assert_eq!(event_count(&fixture.room, &not_started), 1);
    for (path, content) in [
        ("a/one", "one\n"),
        ("a/x", "x\n"),
        ("b", "b\n"),
        ("c", "c\n"),
    ] {
        assert_eq!(fs::read_to_string(project.join(path))?, content);
    }
    assert_eq!(fixture.git(&project, &["status", "--porcelain"])?, "");
    Ok(())
}

/// How many times the room's event log holds `key`.
fn event_count(room: &Room, key: &str) -> usize {
    roomia_core::events::load(room.path())
        .iter()
        .filter(|event| event.key == key)
        .count()
}

/// Waits for a runner to log `key` after its job settled: the plan follow-up runs last.
fn wait_for_event(room: &Room, key: &str) -> Result<()> {
    let start = std::time::Instant::now();
    while event_count(room, key) == 0 {
        anyhow::ensure!(
            start.elapsed().as_secs() < 120,
            "timed out waiting for event {key}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Ok(())
}

#[test]
fn a_landed_task_starts_the_next_and_the_last_landing_is_told_once() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let room = &fixture.room;
    let routing = room.path().join("routing.toml");
    let mut text = fs::read_to_string(&routing)?;
    text.push_str("[codex]\nenabled = false\n");
    fs::write(&routing, text)?;
    write_fixture_script(
        &fixture.root.path().join("codex"),
        r#"#!/bin/sh
set -eu
/bin/mkdir -p a
case "$*" in
    *"goal: a/x."*) printf 'x\n' > a/x ;;
    *"goal: a."*) printf 'one\n' > a/one ;;
    *) exit 3 ;;
esac
printf '%s\n' '{"type":"thread.started","thread_id":"plan-thread"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
"#,
    )?;
    let replies = transcript(
        room,
        fixture.root.path(),
        &[tool(
            1,
            "plan",
            json!({"goal": "Write your file", "paths": ["a", "a/x"]}),
        )],
        false,
    )?;
    let id = data(&replies[0])["id"]
        .as_str()
        .context("missing plan id")?
        .to_owned();
    let replies = transcript(
        room,
        fixture.root.path(),
        &[tool(2, "plan_dispatch", json!({"id": id}))],
        false,
    )?;
    let dispatched = data(&replies[0]);
    // Only the first task is ready; the second waits for it.
    assert_eq!(dispatched["started"].as_array().unwrap().len(), 1);
    let first = dispatched["started"][0]["job"].as_str().unwrap().to_owned();
    assert_eq!(wait_until_settled(room, &first)?["status"], "done");

    // Nobody dispatches again: landing the first task starts the second.
    let start = std::time::Instant::now();
    let second = loop {
        let saved = roomia_core::plan::Plan::load(room.path(), &id)?;
        if let Some(job) = saved.tasks[1].job.clone() {
            break job;
        }
        anyhow::ensure!(start.elapsed().as_secs() < 120, "task 2 never started");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_ne!(first, second);
    assert_eq!(wait_until_settled(room, &second)?["status"], "done");

    // One notice when the last task lands, and none for a task that started.
    let landed = format!("plan:{id}:landed");
    wait_for_event(room, &landed)?;
    assert_eq!(event_count(room, &landed), 1);
    let plan_events = roomia_core::events::load(room.path())
        .into_iter()
        .filter(|event| event.kind == roomia_core::events::Kind::Plan)
        .count();
    assert_eq!(plan_events, 1);

    // A dispatch now starts nothing and tells nothing again.
    let output = fixture.command().args(["plan", "dispatch", &id]).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let saved = roomia_core::plan::Plan::load(room.path(), &id)?;
    assert_eq!(saved.tasks[0].job.as_deref(), Some(first.as_str()));
    assert_eq!(saved.tasks[1].job.as_deref(), Some(second.as_str()));
    let job_files = fs::read_dir(room.path().join("jobs"))?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .count();
    assert_eq!(job_files, 2);
    assert_eq!(event_count(room, &landed), 1);
    assert!(
        String::from_utf8(output.stdout)?.starts_with(&format!("Plan {id}: all 2 tasks landed."))
    );
    Ok(())
}

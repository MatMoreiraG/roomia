use super::*;

/// Comms C11: with `[calls] runner = "detached"` a CLI sync call is submit + wait on a detached
/// job, and the CLI meets the leader's unread lock like MCP. Inline (the default) keeps the old
/// path: an in-process sync job and no lock for the CLI.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn detached_runner_sends_cli_calls_through_the_one_door() -> Result<()> {
    skip_without_nested_bwrap!();
    for detached in [false, true] {
        let dir = fixture_dir()?;
        let room = Room::init(dir.path().join("room"))?;
        let runner = if detached { "detached" } else { "inline" };
        fs::write(
            room.path().join("room.toml"),
            format!("[calls]\nnotes = 'none'\nreply_lines = 0\nrunner = '{runner}'\n"),
        )?;
        write_fixture_script(
            &dir.path().join("codex"),
            r#"#!/bin/sh
echo '{"type":"thread.started","thread_id":"fixture"}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"Finished."}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}'
"#,
        )?;
        let call = |task: &str, extra: &[&str]| {
            cli(&room, dir.path())
                .env_remove("ROOMIA_CALLS_RUNNER")
                .args(OUTSIDE_CALL)
                .args(["codex", task])
                .args(extra)
                .output()
        };
        let record = |task: &str| -> Result<Value> {
            for entry in fs::read_dir(room.path().join("jobs"))? {
                let path = entry?.path();
                if path.extension().is_some_and(|ext| ext == "json")
                    && let Ok(job) = serde_json::from_slice::<Value>(&fs::read(&path)?)
                    && job["task"] == task
                {
                    return Ok(job);
                }
            }
            anyhow::bail!("no job for {task}")
        };

        let sync = call("sync", &[])?;
        assert!(
            sync.status.success(),
            "{runner}: {}",
            String::from_utf8_lossy(&sync.stderr)
        );
        assert_eq!(
            String::from_utf8(sync.stdout)?.trim(),
            "Finished.",
            "{runner}"
        );
        let job = record("sync")?;
        assert_eq!(job["status"], "done", "{runner}");
        // Through the door the job ran in a detached runner; the wait delivered and read it.
        assert_eq!(job["background"], detached, "{runner}");
        if detached {
            assert!(job["seen_at"].is_string(), "{job}");
        }

        let started = call("background", &["--background"])?;
        assert!(
            started.status.success(),
            "{runner}: {}",
            String::from_utf8_lossy(&started.stderr)
        );
        let id = serde_json::from_slice::<Value>(&started.stdout)?["id"]
            .as_str()
            .context("background call gave no ID")?
            .to_owned();
        wait_for_job_status(&room, &id, "done")?;
        let next = call("after an unread finish", &[])?;
        assert_eq!(
            next.status.success(),
            !detached,
            "{runner}: {}",
            String::from_utf8_lossy(&next.stderr)
        );
        if detached {
            let error = String::from_utf8(next.stderr)?;
            assert!(
                error.contains("Finished jobs are unread") && error.contains(&id),
                "{error}"
            );
        }
    }
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_finish_survives_a_server_restart_and_reaches_the_inbox_once() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(
        room.path().join("room.toml"),
        "[calls]\nnotes = 'none'\nreply_lines = 0\n",
    )?;
    let fake = dir.path().join("codex");
    write_fixture_script(
        &fake,
        r#"#!/bin/sh
until [ -f "release" ]; do /bin/sleep 0.02; done
echo '{"type":"thread.started","thread_id":"fixture"}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"Finished."}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}'
"#,
    )?;
    let mcp = |lines: &[Value]| transcript(&room, dir.path(), lines, false);
    let call = tool(
        1,
        "call_agent",
        json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"Fix the parser","background":true,"timeout":"8s"}),
    );
    let id = data(&mcp(&[call])?[0])["id"].as_str().unwrap().to_owned();
    // The job finishes while no server runs: its runner logs the event.
    fs::write(room.path().join("release"), "")?;
    wait_for_job_status(&room, &id, "done")?;
    let logged = fs::read_to_string(room.path().join("events.jsonl"))?;
    assert_eq!(logged.lines().count(), 1, "{logged}");
    let event: Value = serde_json::from_str(logged.trim())?;
    assert_eq!(
        (event["seq"].as_u64(), &event["job"]),
        (Some(1), &json!(id))
    );
    assert_eq!(event["kind"], "finished");

    // A server shows the event in its footer, once while nothing changes, then stops before
    // the leader reads it.
    let replies = mcp(&[
        tool(2, "room_status", json!({"compact":true})),
        tool(3, "job_status", json!({})),
    ])?;
    let footer = data(&replies[0])["inbox"].as_str().unwrap().to_owned();
    assert!(
        footer.starts_with(&format!("1 unread ({id} done)")),
        "{footer}"
    );
    assert!(footer.ends_with("last seq 1. Call inbox."), "{footer}");
    assert!(!content(&replies[1]).contains("Call inbox."));
    assert!(!room.path().join("leader-inbox.json").exists());

    // The restarted server delivers it, once.
    let replies = mcp(&[
        tool(4, "inbox", json!({})),
        tool(5, "room_status", json!({"compact":true})),
    ])?;
    let inbox = data(&replies[0]);
    let events = inbox["events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "{inbox}");
    assert_eq!(events[0]["job"], id);
    assert!(
        events[0]["line"]
            .as_str()
            .unwrap()
            .contains("Fix the parser")
    );
    assert_eq!(inbox["through_seq"], 1);
    let status = data(&replies[1]);
    assert!(status.get("inbox").is_none(), "{status}");
    // Delivered is not read: the result still waits for job_result.
    assert_eq!(status["unread_jobs"][0]["id"], id);
    let cursor: Value = serde_json::from_slice(&fs::read(room.path().join("leader-inbox.json"))?)?;
    assert_eq!(cursor["seq"], 1);

    let again = data(&mcp(&[tool(6, "inbox", json!({}))])?[0]);
    assert_eq!(again["events"], json!([]));
    assert!(again.get("already_delivered").is_none());
    // Reading the result logs nothing new.
    data(&mcp(&[tool(7, "job_result", json!({"id": format!("id {id}")}))])?[0]);
    assert_eq!(
        fs::read_to_string(room.path().join("events.jsonl"))?
            .lines()
            .count(),
        1
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn room_chairs_queue_in_order_and_reuse_the_lowest_free_seat() -> Result<()> {
    use std::{
        thread,
        time::{Duration, Instant},
    };

    let dir = fixture_dir()?;
    let fixture = dir.path();
    let room = Room::init(fixture.join("room"))?;
    fs::write(
        room.path().join("room.toml"),
        // Four jobs at once must not depend on the free memory of a small machine.
        "[room]\nchairs = 4\n[admission]\nenabled = false\n[calls]\nnotes = 'none'\nreply_lines = 0\n[leader]\nmax_unread = 6\n",
    )?;
    fs::write(
        room.path().join("routing.toml"),
        // The fake CLI writes into the room, so these calls are senior, which routing.toml has to
        // ask for in a trusted room.
        "[codex]\nchairs = 1\nrole = 'senior'\n[codex2]\nadapter = 'codex'\nrole = 'senior'\n[codex3]\nadapter = 'codex'\nrole = 'senior'\n[codex4]\nadapter = 'codex'\nrole = 'senior'\n[codex5]\nadapter = 'codex'\nrole = 'senior'\n[codex6]\nadapter = 'codex'\nrole = 'senior'\n",
    )?;
    trust_fixture(&room, fixture)?;
    let fake = fixture.join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
for task do :; done
: > "started-$task"
until [ -f "release-$task" ]; do /bin/sleep 0.02; done
printf '{"type":"thread.started","thread_id":"%s"}\n' "$task"
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"finished"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}'
"#,
    )?;
    roomia_core::make_test_program(&fake)?;
    let tool_data = |name, args| -> Result<Value> {
        Ok(data(
            &transcript(&room, fixture, &[tool(1, name, args)], false)?[0],
        ))
    };
    let call = |agent: &str, task: &str| {
        tool_data(
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":agent, "task":task, "background":true, "timeout":"10s"}),
        )
    };
    let release = |task: &str| fs::write(room.path().join(format!("release-{task}")), "");
    let wait_for = |task: &str| -> Result<()> {
        let start = Instant::now();
        while !room.path().join(format!("started-{task}")).exists() {
            anyhow::ensure!(
                start.elapsed() < Duration::from_secs(30),
                "{task} did not start"
            );
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    };
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let mut running = Vec::new();
    for (index, agent) in ["codex", "codex2", "codex3", "codex4"].iter().enumerate() {
        let task = format!("task{}", index + 1);
        let reply = call(agent, task.as_str())?;
        assert_eq!(reply["chair"], index + 1);
        assert_eq!(reply["status"], "running");
        wait_for(task.as_str())?;
        running.push(reply["id"].as_str().unwrap().to_owned());
    }
    let fifth = call("codex5", "fifth")?;
    let sixth = call("codex6", "sixth")?;
    let cancelled = call("codex", "cancel")?;
    for waiting in [&fifth, &sixth, &cancelled] {
        assert_eq!(waiting["status"], "queued");
        assert!(waiting["chair"].is_null());
    }
    let snapshot = tool_data("room_status", json!({"n": 0}))?;
    assert_eq!(snapshot["chairs"], 4);
    assert_eq!(snapshot["jobs"].as_array().unwrap().len(), 7);
    assert_eq!(snapshot["jobs"][4]["id"], fifth["id"]);
    let listing = cli(&room, fixture).arg("jobs").output()?;
    assert!(listing.status.success());
    let listing = String::from_utf8(listing.stdout)?;
    assert!(listing.contains("chair 1") && listing.contains("queued"));
    for id in &running {
        assert!(!listing.contains(id));
    }
    assert_eq!(tool_data("job_status", json!({"id": 2}))?["id"], running[1]);
    let removed = tool_data("job_cancel", json!({"id":cancelled["id"]}))?;
    assert_eq!(removed["error"], "cancelled");
    assert!(removed.get("task").is_none());
    assert_eq!(
        tool_data("room_status", json!({"n": 0}))?["jobs"]
            .as_array()
            .unwrap()
            .len(),
        6
    );

    release("task2")?;
    wait_for("fifth")?;
    assert_eq!(jobs.status(Some("2"))?["id"], fifth["id"]);
    assert_eq!(jobs.status(sixth["id"].as_str())?["status"], "queued");
    assert!(!room.path().join("started-sixth").exists());
    assert!(
        jobs.status(Some("2F"))
            .unwrap_err()
            .to_string()
            .contains("use 2")
    );
    release("task3")?;
    wait_for("sixth")?;
    assert_eq!(jobs.status(Some("3"))?["id"], sixth["id"]);
    assert!(!room.path().join("started-cancel").exists());

    for (task, id) in [
        ("task1", running[0].as_str()),
        ("task4", running[3].as_str()),
        ("fifth", fifth["id"].as_str().unwrap()),
        ("sixth", sixth["id"].as_str().unwrap()),
    ] {
        release(task)?;
        assert_eq!(
            jobs.wait(id, Some(Duration::from_secs(30)))?["text"],
            "finished"
        );
    }
    assert_eq!(
        tool_data("job_result", json!({"id":"1F"}))?["id"],
        running[0]
    );
    let cli_result = cli(&room, fixture).args(["job", "1F"]).output()?;
    assert!(cli_result.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&cli_result.stdout)?["result"]["chair"],
        1
    );

    let replacement = call("codex", "replacement")?;
    assert_eq!(replacement["chair"], 1);
    assert_eq!(jobs.status(Some("1"))?["id"], replacement["id"]);
    assert!(
        jobs.status(Some("1F"))
            .unwrap_err()
            .to_string()
            .contains("use 1")
    );
    assert_eq!(jobs.result(&running[0])?["chair"], 1);
    release("replacement")?;
    jobs.wait(
        replacement["id"].as_str().unwrap(),
        Some(Duration::from_secs(30)),
    )?;

    let legacy = room
        .path()
        .join("jobs")
        .join(format!("{}.json", running[3]));
    let mut record: Value = serde_json::from_slice(&fs::read(&legacy)?)?;
    record.as_object_mut().unwrap().remove("chair");
    fs::write(legacy, serde_json::to_vec(&record)?)?;
    assert!(jobs.status(Some(&running[3]))?["chair"].is_null());
    assert_eq!(jobs.result(&running[3])?["text"], "finished");
    let empty = jobs.status(Some("4")).unwrap_err().to_string();
    assert!(empty.contains("chair 4 is empty") && empty.contains("1F"));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn detached_calls_stream_finish_timeout_and_cancel() -> Result<()> {
    use std::{
        thread,
        time::{Duration as Wait, Instant},
    };

    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
for prompt do :; done
printf '%s' "$prompt" > last-prompt
echo streaming-stderr >&2
session=
previous=
for arg do
  if [ "$previous" = resume ]; then session="$arg"; fi
  previous="$arg"
done
if [ -z "$session" ]; then
  count=0
  if [ -f session-counter ]; then read -r count < session-counter; fi
  count=$((count + 1))
  echo "$count" > session-counter
  session="job-thread-$count"
fi
printf '{"type":"thread.started","thread_id":"%s"}\n' "$session"
case "$*" in
  *cancel-me*)
    /usr/bin/flock --no-fork cancel-child.lock /bin/sh -c '
      printf "%s\n" "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"Child ready\"}}"
      exec /bin/sleep 600
    ' &
    wait ;;
  *timeout-me*)
    echo '{"type":"token_count","info":{"last_token_usage":{"input_tokens":11,"cached_input_tokens":3,"output_tokens":1},"total_token_usage":{"input_tokens":11,"cached_input_tokens":3,"output_tokens":1}}}'
    exec /bin/sleep 120 ;;
  *queue-me*) echo started > queued-started ;;
  *wait-for-release*)
    echo '{"type":"item.completed","item":{"type":"agent_message","text":"Waiting for release"}}'
    until [ -f release ]; do /bin/sleep 0.02; done ;;
esac
i=0
while [ "$i" -lt 22 ]; do echo "log-$i" >&2; i=$((i+1)); done
echo '{"type":"item.completed","item":{"type":"agent_message","text":"Job reply"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":17,"cached_input_tokens":4,"output_tokens":3}}'
"#,
    )?;
    roomia_core::make_test_program(fake)?;
    let mcp = |name: &str, args: Value| -> Result<Value> {
        Ok(transcript(&room, dir.path(), &[tool(1, name, args)], false)?.remove(0))
    };
    let cli = |args: &[&str]| {
        roomia_command(dir.path())
            .arg("--room")
            .arg(room.path())
            .args(args)
            .output()
    };
    // Under load the server has been killed by SIGKILL (issue 355; inferred: the kernel's
    // out-of-memory killer). `job_status` only reads, so it is safe to ask a new server.
    let status = |id: &str| -> Result<Value> {
        let mut kills = 0;
        loop {
            match mcp("job_status", json!({"id": id})) {
                Ok(response) => return Ok(data(&response)),
                Err(error) if kills < 3 && error.to_string().contains("(SIGKILL)") => {
                    kills += 1;
                    eprintln!("retrying job_status: {error:#}");
                    thread::sleep(Wait::from_secs(1));
                }
                Err(error) => return Err(error),
            }
        }
    };
    // A finished job cannot change state, so that fails at once; the deadline is only a backstop
    // for a loaded machine.
    let until = |id: &str, accept: &dyn Fn(&Value) -> bool| -> Result<Value> {
        let deadline = Instant::now() + Wait::from_secs(120);
        loop {
            let state = status(id)?;
            if accept(&state) {
                return Ok(state);
            }
            anyhow::ensure!(
                state["finished"].is_null() && Instant::now() < deadline,
                "unexpected job state: {state}"
            );
            thread::sleep(Wait::from_millis(20));
        }
    };

    // max_block overrides an explicit sync request. The transcript has already closed its MCP server.
    fs::write(room.path().join("room.toml"), "[mcp]\nmax_block = '1s'\n")?;
    let queued = data(&mcp(
        "call_agent",
        json!({
            "plan":"none","reason":OUTSIDE_REASON,
            "agent":"codex", "task":"wait-for-release", "background":false, "timeout":"1m", "effort":"high", "model_reason":"Fixture.", "estimate":90.0,
        }),
    )?);
    assert_eq!(queued["status"], "running");
    assert!(
        queued["warning"]
            .as_str()
            .unwrap()
            .contains("exceeds the codex hard timeout of 3600s")
    );
    let id = queued["id"].as_str().unwrap();
    assert_eq!(id.len(), 5);
    assert!(
        id.bytes()
            .all(|byte| b"0123456789abcdefghjkmnpqrstvwxyz".contains(&byte))
    );
    // A numeric prefix, or one ending in f or x, can also be a chair selector.
    let prefix = format!("id {}", &id[..4]);
    let prefix = prefix.as_str();
    let running = until(prefix, &|state| {
        state["progress"]["text"] == "Waiting for release"
    })?;
    assert_eq!(running["id"], id);
    assert_eq!(running["estimate"], 90.0);
    assert_eq!(running["timeout_seconds"], 60.0);
    assert_eq!(running["hard_timeout_seconds"], 3600.0);
    assert_eq!(running["progress"]["events"], 2);
    assert!(running.get("log").is_none());
    let pending = mcp("job_result", json!({"id":prefix}))?;
    assert!(content(&pending).contains("still running"));
    fs::write(room.path().join("room.toml"), "[mcp]\nprogress_chars = 7\n")?;
    let polls = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "job_status", json!({"id":prefix})),
            tool(2, "job_status", json!({"id":id})),
        ],
        false,
    )?;
    assert_eq!(data(&polls[0])["progress"]["text"], "release");
    assert!(
        data(&polls[1])["message"]
            .as_str()
            .unwrap()
            .ends_with(", no new output")
    );
    fs::write(room.path().join("room.toml"), "[mcp]\nmax_block = '1s'\n")?;
    let waiting = cli(&["job", "wait", prefix, "--timeout", "20ms"])?;
    assert_eq!(waiting.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&waiting.stderr).contains("timed out waiting for chair 1"));
    assert!(String::from_utf8_lossy(&waiting.stderr).contains("job is still pending"));
    assert_eq!(status(id)?["status"], "running");
    for until in ["first", "all"] {
        let several = cli(&[
            "job",
            "wait",
            prefix,
            id,
            "--until",
            until,
            "--timeout",
            "20ms",
        ])?;
        assert_eq!(several.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&several.stderr).contains("timed out waiting for"));
    }
    let misplaced = cli(&["job", prefix, "--until", "all"])?;
    assert_eq!(misplaced.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&misplaced.stderr).contains("require job wait"));
    fs::write(room.path().join("release"), "")?;
    let several = cli(&[
        "job",
        "wait",
        prefix,
        id,
        "--until",
        "all",
        "--timeout",
        "120s",
    ])?;
    assert!(
        several.status.success(),
        "{}",
        String::from_utf8_lossy(&several.stderr)
    );
    let several: Value = serde_json::from_slice(&several.stdout)?;
    assert_eq!(several["pending"], json!([]));
    assert_eq!(several["finished"].as_array().unwrap().len(), 1);
    assert_eq!(several["finished"][0]["id"], id);
    assert_eq!(several["finished"][0]["result"]["text"], "Job reply");
    let first = cli(&["job", "wait", prefix, id, "--until", "first"])?;
    assert!(first.status.success());
    assert_eq!(serde_json::from_slice::<Value>(&first.stdout)?, several);
    let waited = cli(&["job", "wait", prefix, "--timeout", "120s"])?;
    assert!(
        waited.status.success(),
        "{}",
        String::from_utf8_lossy(&waited.stdout)
    );
    fs::write(room.path().join("room.toml"), "")?;
    let done = until(id, &|state| state["status"] == "done")?;
    assert_eq!(done["session"], "job-thread-1");
    assert_eq!(done["effort"], "high");
    assert_eq!(
        done["progress"],
        json!({"text":"Waiting for release\nJob reply","events":4,"text_events":2})
    );
    let raw = fs::read_to_string(room.path().join("jobs").join(format!("{id}.log")))?;
    assert!(raw.contains("log-21") && raw.contains("item.completed"));
    assert!(done["seen_at"].is_string());
    let result = data(&mcp("job_result", json!({"id":prefix}))?);
    assert_eq!(serde_json::from_slice::<Value>(&waited.stdout)?, result);
    assert!(status(id)?["seen_at"].is_string());
    assert_eq!(result["text"], "Job reply");
    assert_eq!(result["input_tokens"], 17);
    assert_eq!(result["cached_tokens"], 4);
    assert_eq!(result["output_tokens"], 3);
    assert!(result["seconds"].is_number());
    assert_eq!(room.session("codex").as_deref(), Some("job-thread-1"));
    assert!(
        room.recent_minutes(20)?
            .contains("codex did: wait-for-release")
    );
    assert!(fs::read_to_string(room.path().join("costs.log"))?.contains("job-thread"));
    assert_eq!(
        fs::read_to_string(room.path().join("jobs").join(format!("{id}.md")))?,
        "Job reply"
    );
    let output = cli(&["job", prefix])?;
    assert!(output.status.success());
    let details: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(details["result"]["text"], "Job reply");
    assert_eq!(details["progress"], done["progress"]);
    assert!(details.get("log").is_none());

    let mut stale: Value = serde_json::from_slice(&fs::read(
        room.path().join("jobs").join(format!("{id}.json")),
    )?)?;
    stale["id"] = "stale-fixture".into();
    stale["chair"] = Value::Null;
    stale["status"] = "running".into();
    stale["pid"] = 0.into();
    stale["finished"] = Value::Null;
    fs::write(
        room.path().join("jobs/stale-fixture.json"),
        serde_json::to_vec(&stale)?,
    )?;
    let stale = status("stale-fixture")?;
    assert_eq!(stale["status"], "failed");
    assert!(stale["error"].as_str().unwrap().contains("stale"));

    fs::write(
        room.path().join("room.toml"),
        "[calls]\nmode = 'auto'\nsync_limit = '10ms'\n",
    )?;
    let output = cli(&[
        "call",
        "--plan=none",
        "--reason=standalone: fixture work.",
        "--shell-free=fixture work",
        "--read=.",
        "--model=fixture",
        "--model-reason=Fixture.",
        "codex",
        "timeout-me",
        "--timeout",
        // The fake must print its events before this idle limit, also on a loaded machine.
        "5s",
        "--estimate",
        "3",
    ])?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let job: Value = serde_json::from_slice(&output.stdout)?;
    let timed_id = job["id"].as_str().unwrap();
    let timed = until(timed_id, &|state| state["status"] == "timeout")?;
    assert_eq!(timed["estimate"], 3.0);
    assert_eq!(timed["session"], "job-thread-2");
    assert!(timed["error"].as_str().unwrap().contains("without output"));
    let costs = room.cost_history()?;
    assert_eq!(costs[1].job.as_deref(), Some(timed_id));
    assert_eq!(costs[1].input_tokens, 11);
    assert_eq!(costs[1].metrics.context_end, Some(11));
    assert!(timed["seen_at"].is_null());
    assert_eq!(
        mcp("job_result", json!({"id":timed_id}))?["result"]["isError"],
        false
    );
    assert!(status(timed_id)?["seen_at"].is_string());
    let waited = cli(&["job", "wait", timed_id])?;
    assert_eq!(waited.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&waited.stderr).contains("without output"));
    fs::write(
        room.path().join("room.toml"),
        "[calls]\nnotes = 'none'\nreply_lines = 0\n",
    )?;
    let notice = "Your previous request was cancelled before it finished; ignore it unless this message repeats it.";
    let last_prompt = room.path().join("last-prompt");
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
            "after timeout"
        ])?
        .status
        .success()
    );
    assert_eq!(fs::read_to_string(&last_prompt)?, "after timeout");
    assert!(
        cli(&[
            "call",
            "--plan=none",
            "--reason=standalone: fixture work.",
            "--shell-free=fixture work",
            "--read=.",
            "codex",
            "resume timeout",
            "--continue",
            timed_id
        ])?
        .status
        .success()
    );
    assert_eq!(
        fs::read_to_string(&last_prompt)?,
        format!("{notice}\nresume timeout")
    );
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
            "second after timeout",
            "--continue"
        ])?
        .status
        .success()
    );
    assert_eq!(fs::read_to_string(&last_prompt)?, "second after timeout");

    let output = cli(&[
        "call",
        "--plan=none",
        "--reason=standalone: fixture work.",
        "--shell-free=fixture work",
        "--read=.",
        "--model=fixture",
        "--model-reason=Fixture.",
        "codex",
        "cancel-me",
        "--background",
        "--timeout",
        "1m",
    ])?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let job: Value = serde_json::from_slice(&output.stdout)?;
    let cancel_id = job["id"].as_str().unwrap();
    until(cancel_id, &|state| {
        state["progress"]["text"] == "Child ready"
    })?;
    let pending = cli(&["jobs", "--wait-finish", cancel_id, "--timeout", "20ms"])?;
    assert_eq!(pending.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&pending.stderr).contains("timed out waiting for"));
    assert!(status(cancel_id)?["seen_at"].is_null());
    let child_lock = fs::File::open(room.path().join("cancel-child.lock"))?;
    assert!(matches!(
        child_lock.try_lock_file(),
        Err(fs::TryLockError::WouldBlock)
    ));
    // Fresh calls of one agent run side by side; a continuing one waits for the running call.
    let output = cli(&[
        "call",
        "--plan=none",
        "--reason=standalone: fixture work.",
        "--shell-free=fixture work",
        "--read=.",
        "--model=fixture",
        "--model-reason=Fixture.",
        "codex",
        "queue-me",
        "--background",
        "--continue",
    ])?;
    assert!(output.status.success());
    let queued: Value = serde_json::from_slice(&output.stdout)?;
    let queued_id = format!("id {}", queued["id"].as_str().unwrap());
    assert_eq!(queued["status"], "queued");
    assert!(queued["chair"].is_null());
    assert_eq!(status(&queued_id)?["progress"]["events"], 0);
    let output = cli(&["job", "cancel", &queued_id])?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout)?["error"],
        "cancelled"
    );
    assert_eq!(
        data(&mcp("job_cancel", json!({"id":cancel_id}))?)["status"],
        "failed"
    );
    assert_eq!(status(cancel_id)?["error"], "cancelled");
    // Well under the child's own sleep, so only the cancel can free the lock in time.
    let deadline = Instant::now() + Wait::from_secs(120);
    loop {
        match child_lock.try_lock_file() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) => {
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "cancelled child still holds its lock"
                );
                thread::sleep(Wait::from_millis(20));
            }
            Err(error) => return Err(error.into()),
        }
    }
    // The cancel confirms itself, so its job is already seen; the wait must not change that.
    let seen_by_cancel = status(cancel_id)?["seen_at"].clone();
    assert!(!seen_by_cancel.is_null());
    let finished = cli(&["jobs", "--wait-finish", cancel_id, "--timeout", "120s"])?;
    assert!(
        finished.status.success(),
        "{}",
        String::from_utf8_lossy(&finished.stderr)
    );
    let summary: Value = serde_json::from_slice(&finished.stdout)?;
    assert_eq!(summary["id"], cancel_id);
    assert_eq!(summary["status"], "failed");
    assert_eq!(summary["seen_at"], seen_by_cancel);
    assert_eq!(status(cancel_id)?["seen_at"], seen_by_cancel);
    let missing = cli(&["jobs", "--wait-finish", "nosuchjob"])?;
    assert_eq!(missing.status.code(), Some(1));
    let waited = cli(&["job", "wait", cancel_id])?;
    assert_eq!(waited.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&waited.stderr).contains("cancelled"));
    assert!(!cli(&["job", "cancel", cancel_id])?.status.success());
    let all = data(&mcp("job_status", json!({}))?);
    assert_eq!(all["jobs"].as_array().unwrap().len(), 1);
    let jobs = cli(&["jobs", "--json"])?;
    assert!(jobs.status.success());
    assert!(
        serde_json::from_slice::<Value>(&jobs.stdout)?["jobs"][0]
            .get("progress")
            .is_some()
    );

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
            "after cancellation",
            "--continue"
        ])?
        .status
        .success()
    );
    assert_eq!(
        fs::read_to_string(&last_prompt)?,
        format!("{notice}\nafter cancellation")
    );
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
            "ordinary call"
        ])?
        .status
        .success()
    );
    assert_eq!(fs::read_to_string(last_prompt)?, "ordinary call");
    assert!(!room.path().join("queued-started").exists());
    Ok(())
}

#[test]
fn reports_idle_finishes_on_the_next_interaction() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let jobs = roomia_core::jobs::Jobs::new(&room);
    jobs.gemini_handoff(&room, "Review in Gemini")?;
    let overview = jobs.overview()?;
    let id = overview[0]["id"].as_str().unwrap();
    let initialize = request(
        1,
        "initialize",
        json!({"protocolVersion":"2025-11-25","clientInfo":{"name":"codex"}}),
    );
    let mut child = mcp(&room, dir.path())?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    writeln!(input, "{initialize}")?;
    let initial = response(&mut output)?;
    let instructions = initial["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("cannot wake an idle leader"));
    assert!(instructions.contains("On your next interaction"));
    assert!(instructions.contains("Run awaitmail to wait for mail"));

    fs::write(
        room.path()
            .join(format!("deliverables/handoff/{id}.result.md")),
        "Reviewed.",
    )?;
    writeln!(input, "{}", tool(2, "room_status", json!({"compact":true})))?;
    let next = response(&mut output)?;
    assert_eq!(next["id"], 2);
    assert_eq!(data(&next)["unread_jobs"][0]["id"], id);
    drop(input);
    assert!(child.wait()?.success());

    fs::write(
        room.path().join("room.toml"),
        "[on_finish]\nreport = false\n",
    )?;
    let replies = transcript(&room, dir.path(), &[initialize], false)?;
    assert!(
        !replies[0]["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("On your next interaction")
    );
    Ok(())
}

#[test]
fn job_result_bounds_legacy_warnings_and_keeps_the_full_result_available() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let jobs = roomia_core::jobs::Jobs::new(&room);
    jobs.gemini_handoff(&room, "fixture")?;
    let overview = jobs.overview()?;
    let id = overview[0]["id"].as_str().unwrap();
    let record = room.path().join(format!("jobs/{id}.json"));
    let mut job: Value = serde_json::from_slice(&fs::read(&record)?)?;
    let warning = format!(
        "Overlapping files: {}last.txt",
        "src/árvore.rs, ".repeat(20_000)
    );
    let reply = "résultat\n".repeat(700);
    job["status"] = "done".into();
    job["handoff"] = false.into();
    job["finished"] = json!(Utc::now());
    job["result"] = json!({"warning":warning, "warnings":[warning]});
    fs::write(&record, serde_json::to_vec(&job)?)?;
    fs::write(room.path().join(format!("jobs/{id}.md")), &reply)?;

    let replies = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "job_result", json!({"id":id})),
            tool(2, "job_result", json!({"id":id, "full":true})),
        ],
        false,
    )?;
    assert!(content(&replies[0]).len() < 7_000);
    let preview = data(&replies[0]);
    let shortened = preview["warning"].as_str().unwrap();
    assert!(shortened.starts_with("Overlapping files: "));
    assert!(shortened.contains("characters omitted") && shortened.ends_with("last.txt"));
    assert!(
        preview["text"]
            .as_str()
            .unwrap()
            .contains("characters omitted")
    );
    assert!(preview.get("warnings").is_none());
    let full = data(&replies[1]);
    assert_eq!(full["text"], reply);
    assert_eq!(full["warning"], warning);
    assert!(full.get("warnings").is_none());
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn job_status_and_quota_answer_while_a_sync_call_is_running() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    write_fixture_script(
        &dir.path().join("codex"),
        r#"#!/bin/sh
: > started
while test ! -f release; do /bin/sleep 0.01; done
printf '%s\n' '{"type":"thread.started","thread_id":"slow"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
"#,
    )?;
    let mut child = mcp(&room, dir.path())?;
    let mut input = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    writeln!(
        input,
        "{}",
        tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"slow","timeout":"4s"})
        )
    )?;
    let started = std::time::Instant::now();
    while !room.path().join("started").exists() && started.elapsed().as_secs() < 3 {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(room.path().join("started").exists());
    writeln!(input, "{}", tool(2, "job_status", json!({})))?;
    writeln!(input, "{}", tool(3, "quota", json!({"agent":"opencode"})))?;
    let late = (|| -> Result<_> {
        let mut early = [
            response(&mut stdout).context("first reply while the call is running")?,
            response(&mut stdout).context("second reply while the call is running")?,
        ];
        early.sort_by_key(|reply| reply["id"].as_u64());
        assert_eq!(early[0]["id"], 2);
        assert_eq!(data(&early[0])["jobs"][0]["status"], "running");
        assert_eq!(early[1]["id"], 3);
        assert_eq!(data(&early[1])["quotas"][0]["plan"], "free");
        fs::write(room.path().join("release"), "")?;
        response(&mut stdout).context("call reply after release")
    })();
    drop(input);
    let output = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let late =
        late.with_context(|| format!("MCP server exited with {}: {stderr}", output.status))?;
    assert_eq!(late["id"], 1);
    assert_eq!(data(&late)["text"], "done");
    assert!(
        output.status.success(),
        "MCP server exited with {}: {stderr}",
        output.status
    );
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn auto_does_not_retry_edits_replies_or_successful_processes() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nsandbox = 'off'\n",
    )?;
    let fake = dir.path().join("opencode");
    let fallback = dir.path().join("codex");
    fs::write(
        &fallback,
        r#"#!/bin/sh
: > fallback-ran
printf '%s\n' '{"type":"thread.started","thread_id":"fallback"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"fallback reply"}}'
"#,
    )?;
    roomia_core::make_test_program(&fallback)?;
    fs::write(&fake, "#!/nonexistent-roomia-fixture\n")?;
    roomia_core::make_test_program(&fake)?;
    let call = || -> Result<Value> {
        Ok(transcript(
            &room,
            dir.path(),
            &[tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"task":"Format files"}),
            )],
            false,
        )?
        .remove(0))
    };
    assert_eq!(data(&call()?)["agent"], "codex");
    let marker = room.path().join("fallback-ran");
    fs::remove_file(&marker)?;
    for script in [
        "#!/bin/sh\n: > edited\nexit 1\n",
        "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"text\",\"sessionID\":\"partial\",\"part\":{\"text\":\"partial reply\"}}'\nprintf '%s\\n' '{\"type\":\"error\"}'\nexit 1\n",
        "#!/bin/sh\nexit 0\n",
    ] {
        fs::write(&fake, script)?;
        assert_eq!(call()?["result"]["isError"], true);
        assert!(!marker.exists());
    }

    fs::write(
        &fake,
        r#"#!/bin/sh
printf '%s\n' '{"type":"text","sessionID":"successful","part":{"text":"saved reply"}}'
"#,
    )?;
    // A successful CLI must not run again if writing its accounting record fails.
    let costs = room.path().join("costs.log");
    fs::remove_file(&costs)?;
    fs::create_dir(&costs)?;
    let reply = call()?;
    assert_eq!(reply["result"]["isError"], true);
    assert!(content(&reply).contains("Is a directory"));
    assert!(!marker.exists());
    let jobs = roomia_core::jobs::Jobs::new(&room).status(None)?;
    let latest = &jobs["jobs"][0];
    assert_eq!(latest["agent"], "opencode");
    assert_eq!(latest["status"], "failed");
    let id = latest["id"].as_str().unwrap();
    assert_eq!(
        fs::read_to_string(room.path().join(format!("jobs/{id}.md")))?,
        "saved reply"
    );
    Ok(())
}

#[test]
fn job_dismiss_rejects_a_non_leader_even_with_delegation() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(
        room.path().join("room.toml"),
        "[statusline]\ndismiss = 'leader'\n",
    )?;
    let jobs = room.path().join("jobs");
    fs::create_dir_all(&jobs)?;
    let record = jobs.join("aaaaa.json");
    let finished = serde_json::to_vec(&json!({
        "id": "aaaaa", "agent": "codex", "status": "done", "task": "t", "pid": 0,
        "started": Utc::now() - Duration::seconds(60), "finished": Utc::now(),
    }))?;
    fs::write(&record, &finished)?;
    let mut child = cli(&room, dir.path())
        .arg("mcp")
        .env("ROOMIA_ROLE", "junior")
        .env("ROOMIA_DELEGATE", "1")
        .env("ROOMIA_ROOM_WRITES", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    writeln!(
        child.stdin.take().unwrap(),
        "{}",
        tool(1, "job_dismiss", json!({"id": "aaaaa"}))
    )?;
    let output = child.wait_with_output()?;
    assert!(output.status.success());
    let reply: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("requires the room leader or user")
    );
    assert_eq!(fs::read(record)?, finished);
    Ok(())
}

#[test]
fn job_dismiss_says_when_the_mode_is_auto_and_so_it_has_no_effect() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let jobs = room.path().join("jobs");
    fs::create_dir_all(&jobs)?;
    let now = Utc::now();
    for id in ["aaaaa", "bbbbb"] {
        fs::write(
            jobs.join(format!("{id}.json")),
            serde_json::to_vec(&json!({
                "id": id, "agent": "codex", "status": "done", "task": "t", "pid": 0,
                "started": now - Duration::seconds(60),
                "finished": now - Duration::seconds(30),
            }))?,
        )?;
    }
    let dismiss = |id: u32, job: &str| tool(id, "job_dismiss", json!({"id": job}));
    let listing = request(9, "tools/list", json!({}));
    let replies = transcript(&room, dir.path(), &[listing, dismiss(1, "aaaaa")], false)?;
    let description = replies[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "job_dismiss")
        .unwrap()["description"]
        .as_str()
        .unwrap();
    assert!(description.contains("unread results") && description.contains("usual timer"));
    let result = data(&replies[1]);
    assert_eq!(result["ok"], true);
    assert_eq!(result["effective"], false);
    let note = result["note"].as_str().unwrap();
    assert!(note.contains("dismiss = \"leader\""), "{note}");
    // In leader mode the dismissal takes effect and carries no note.
    fs::write(
        room.path().join("room.toml"),
        "[statusline]\ndismiss = 'leader'\n",
    )?;
    let replies = transcript(&room, dir.path(), &[dismiss(1, "bbbbb")], false)?;
    let result = data(&replies[0]);
    assert_eq!(result["ok"], true);
    assert_eq!(result["effective"], true);
    assert!(result.get("note").is_none());
    Ok(())
}

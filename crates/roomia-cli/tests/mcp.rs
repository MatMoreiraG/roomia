use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::Result;
use chrono::{Duration, Utc};
use roomia_core::room::Room;
use serde_json::{Value, json};

fn request(id: u32, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

fn tool(id: u32, name: &str, arguments: Value) -> Value {
    request(id, "tools/call", json!({"name":name,"arguments":arguments}))
}

fn transcript(room: &Room, path: &Path, lines: &[Value], malformed: bool) -> Result<Vec<Value>> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_roomia"))
        .args(["--room"])
        .arg(room.path())
        .arg("mcp")
        .current_dir(path)
        .env_clear()
        .env("PATH", path)
        .env("HOME", path)
        .env("XDG_CACHE_HOME", path.join("cache"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    {
        let mut input = child.stdin.take().unwrap();
        for line in lines {
            writeln!(input, "{line}")?;
        }
        if malformed {
            writeln!(input, "{{broken")?;
        }
    }
    let output = child.wait_with_output()?;
    assert!(output.status.success(), "{:?}", output.status);
    assert!(output.stderr.is_empty());
    String::from_utf8(output.stdout)?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

fn content(reply: &Value) -> &str {
    reply["result"]["content"][0]["text"].as_str().unwrap()
}

fn data(reply: &Value) -> Value {
    assert_eq!(reply["result"]["isError"], false);
    serde_json::from_str(content(reply)).unwrap()
}

#[test]
fn init_records_canonical_workspace_and_status_reports_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let workspace = dir.path().join("project");
    fs::create_dir(&workspace)?;
    assert!(
        Command::new(env!("CARGO_BIN_EXE_roomia"))
            .current_dir(dir.path())
            .args(["--room", "room", "init", "--workspace", "./project"])
            .status()?
            .success()
    );

    let room = Room::open(dir.path().join("room"))?;
    assert_eq!(room.workspace(), workspace.canonicalize()?);
    assert!(room.path().join("room.toml").is_file());
    let response = transcript(
        &room,
        dir.path(),
        &[tool(1, "room_status", json!({}))],
        false,
    )?;
    assert_eq!(data(&response[0])["workspace"], json!(room.workspace()));
    Ok(())
}

#[test]
fn init_creates_missing_room_parents() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("x/y/room");
    assert!(
        Command::new(env!("CARGO_BIN_EXE_roomia"))
            .arg("--room")
            .arg(&path)
            .arg("init")
            .status()?
            .success()
    );
    let room = Room::open(path)?;
    assert_eq!(room.workspace(), room.path());
    Ok(())
}

#[test]
fn scripted_conversation() -> Result<()> {
    let dir = tempfile::tempdir()?;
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
    assert_eq!(quotas["quotas"].as_array().unwrap().len(), 5);
    assert_eq!(
        status["quotas"][2]["windows"][0]["used"],
        json!({"kind":"unknown"})
    );
    assert_eq!(quotas["quotas"][2]["windows"][0]["used"]["kind"], "unknown");
    assert_eq!(quotas["quotas"][3]["plan"], "free");
    assert_eq!(quotas["quotas"][4]["agent"], "local");
    assert_eq!(quotas["quotas"][4]["plan"], "local");
    assert_eq!(quotas["quotas"][4]["windows"], json!([]));
    assert_eq!(data(&response[4])["ok"], true);
    assert_eq!(data(&response[5])["ok"], true);
    let status = data(&response[6]);
    assert_eq!(status["board"], "Updated board");
    let minutes = status["minutes"].as_str().unwrap();
    assert!(minutes.contains("Decision\n\n## Heading"));
    assert!(!minutes.contains("Earlier entry"));
    assert_eq!(response[7]["error"]["code"], -32601);
    assert_eq!(response[8]["result"], json!({}));
    assert_eq!(content(&response[9]), "codex resume thread-1");
    assert_eq!(response[10]["result"]["isError"], true);
    assert_eq!(response[11]["error"]["code"], -32700);
    assert!(response[11]["id"].is_null());
    Ok(())
}

#[test]
fn delegates_and_refuses_exhausted_quota() -> Result<()> {
    let dir = tempfile::tempdir()?;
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
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700))?;

    let call = tool(
        1,
        "call_agent",
        json!({"agent":"codex","task":"First line\nDetails","model":"fixture","effort":"xhigh"}),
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
        ["codex", "28", "6", "16", "-", "-"]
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
        "First line\nDetails\n\nSee {} for project notes, {} for the board, and {} for minutes.",
        room.workspace().join("crates/NOTES.md").display(),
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
        json!({"timestamp": now, "rate_limits": {"primary": {"used_percent": 95, "resets_at": reset}}}).to_string(),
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
    assert_eq!(window["used"], json!({"kind":"exact","used_percent":95.0}));
    assert_eq!(window["resets_at"], json!(reset));
    assert!(window["age_seconds"].as_u64().is_some());
    assert_eq!(fs::read_to_string(invocation)?, args);
    assert_eq!(room.recent_minutes(20)?, minutes);
    Ok(())
}

#[test]
fn continues_jobs_and_reports_per_call_costs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let workspace = dir.path().join("workspace");
    fs::create_dir(&workspace)?;
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("git"))
        .find(|path| path.is_file())
        .unwrap();
    std::os::unix::fs::symlink(&git, dir.path().join("git"))?;
    let run_git = |args: &[&str]| -> Result<()> {
        let output = Command::new(&git)
            .current_dir(&workspace)
            .args(args)
            .output()?;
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
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700))?;
    let mcp = |name: &str, args: Value| -> Result<Value> {
        Ok(transcript(&room, dir.path(), &[tool(1, name, args)], false)?.remove(0))
    };
    let call = |args| mcp("call_agent", args);
    let first = data(&call(json!({"agent":"codex","task":"First task"}))?);
    assert_eq!(first["session_id"], "thread-1");
    let id = first["id"].as_str().unwrap();
    let second = data(&call(json!({"agent":"codex","task":"Second task"}))?);
    assert_eq!(second["session_id"], "thread-2");
    let second_id = second["id"].as_str().unwrap();
    let prefix = (1..=id.len())
        .map(|len| &id[..len])
        .find(|prefix| !second_id.starts_with(prefix))
        .unwrap();
    let wrong = call(json!({"agent":"claude","task":"Wrong agent","continue":prefix}))?;
    assert!(content(&wrong).contains("belongs to codex, expected claude"));
    let third = data(&call(
        json!({"agent":"codex","task":"Latest","continue":true}),
    )?);
    assert_eq!(third["session_id"], "thread-2");
    assert_eq!(third["input_tokens"], 250);
    assert_eq!(third["cached_tokens"], 30);
    assert_eq!(third["output_tokens"], 7);
    assert_eq!(third["context_start"], 100);
    assert_eq!(third["context_end"], 150);
    assert_eq!(third["steps"], 2);

    let cli = |args: &[&str]| -> Result<String> {
        let output = Command::new(env!("CARGO_BIN_EXE_roomia"))
            .arg("--room")
            .arg(room.path())
            .args(args)
            .env_clear()
            .env("HOME", dir.path())
            .env("PATH", dir.path())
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
    let fourth = data(&call(json!({"task":"Use the old job","continue":prefix}))?);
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
        cli(&["call", "codex", "Compact old job", "--continue", id])?,
        "Reply from thread-1\n"
    );
    assert!(
        fs::read_to_string(workspace.join(".fixture-args"))?
            .contains("-c\nmodel_auto_compact_token_limit=120\nresume\nthread-1\n")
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
        ["codex", "1000", "120", "28", "100->150", "8"]
    );
    assert_eq!(
        rows[2].split_whitespace().collect::<Vec<_>>(),
        ["TOTAL", "1000", "120", "28", "-", "8"]
    );
    assert_eq!(
        content(&mcp("cost", json!({"since":"1d","by":"agent"}))?),
        cost
    );
    Ok(())
}

#[test]
fn uses_claude_compaction_when_supported_and_records_fallback() -> Result<()> {
    let dir = tempfile::tempdir()?;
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
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700))?;
    let call = |args: Value| -> Result<Value> {
        Ok(data(
            &transcript(&room, dir.path(), &[tool(1, "call_agent", args)], false)?[0],
        ))
    };
    let first = call(json!({"agent":"claude","task":"Claude first task"}))?;
    let id = first["id"].as_str().unwrap();
    let second = call(json!({"agent":"claude","task":"Fallback","continue":id}))?;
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
    let third = call(json!({"agent":"claude","task":"Compact","continue":id}))?;
    assert_eq!(third["session_id"], "claude-original");
    assert_eq!(third["input_tokens"], 120001);
    let args = fs::read_to_string(room.path().join("args"))?;
    assert!(args.starts_with("--resume\nclaude-original\n--autocompact\n110000\n"));
    assert!(room.cost_history()?[2].note.is_none());
    Ok(())
}

#[test]
fn routes_and_retries_junior_calls_with_scripted_agents() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nsandbox = 'off'\nmodel = \"example/open\"\n[codex]\nmodel = \"example/codex\"\n",
    )?;
    for (name, script) in [
        (
            "opencode",
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> opencode-args\necho fixture failed >&2\nexit 1\n",
        ),
        (
            "codex",
            r#"#!/bin/sh
printf '%s\n' "$@" >> codex-args
printf '%s\n' '{"type":"thread.started","thread_id":"fallback-thread"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"Done"}}'
"#,
        ),
    ] {
        let path = dir.path().join(name);
        fs::write(&path, script)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    let response = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "route", json!({"task":"Format files"})),
            tool(2, "route", json!({"task":"Format files","tier":"senior"})),
        ],
        false,
    )?;
    let route = data(&response[0]);
    assert_eq!(route["agent"], "opencode");
    assert_eq!(route["model"], "example/open");
    assert_eq!(route["ranked"][0]["model"], "example/open");
    assert_eq!(route["ranked"][1]["model"], "example/codex");
    assert_eq!(route["ranked"][1]["agent"], "codex");
    assert_eq!(data(&response[1])["agent"], "codex");
    assert!(room.recent_minutes(20)?.is_empty());
    let response = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "call_agent", json!({"task":"Format files"})),
            tool(
                2,
                "call_agent",
                json!({"agent":"auto","tier":"junior","task":"Design a cache","model":"example/explicit"}),
            ),
        ],
        false,
    )?;
    for reply in &response {
        assert_eq!(data(reply)["session_id"], "fallback-thread");
        assert_eq!(data(reply)["agent"], "codex");
    }
    let opencode_args = fs::read_to_string(room.path().join("opencode-args"))?;
    assert!(opencode_args.contains("--model\nexample/open\n"));
    assert!(opencode_args.contains("--model\nexample/explicit\n"));
    let codex_args = fs::read_to_string(room.path().join("codex-args"))?;
    assert!(codex_args.contains("-m\nexample/codex\n"));
    assert!(codex_args.contains("-m\nexample/explicit\n"));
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
        Command::new(env!("CARGO_BIN_EXE_roomia"))
            .arg("--room")
            .arg(room.path())
            .args(args)
            .env_clear()
            .env("HOME", dir.path())
            .env("PATH", dir.path())
            .output()
    };
    let preview = cli(&["route", "Format files", "--tier", "senior"])?;
    assert!(preview.status.success());
    let preview = String::from_utf8(preview.stdout)?;
    assert!(preview.starts_with("codex: senior task"));
    assert!(preview.contains("codex (model example/codex,"));
    let turn = cli(&["call", "auto", "Design a cache"])?;
    assert!(turn.status.success());
    assert_eq!(String::from_utf8(turn.stdout)?.trim(), "Done");
    assert!(
        cli(&["call", "codex", "Format files", "--model", "example/cli"])?
            .status
            .success()
    );
    assert!(fs::read_to_string(room.path().join("codex-args"))?.contains("-m\nexample/cli\n"));

    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nsandbox = 'off'\n",
    )?;
    assert!(cli(&["call", "codex", "Format files"])?.status.success());
    let costs = costs()?;
    assert_eq!(costs.len(), 5);
    assert_eq!(costs[0]["model"], "example/codex");
    assert_eq!(costs[1]["model"], "example/explicit");
    assert_eq!(costs[2]["model"], "example/codex");
    assert_eq!(costs[3]["model"], "example/cli");
    assert_eq!(costs[4]["model"], Value::Null);

    fs::write(
        dir.path().join("codex"),
        "#!/bin/sh\necho second failure >&2\nexit 1\n",
    )?;
    let agy = dir.path().join("agy");
    fs::write(&agy, "#!/bin/sh\necho third attempt >&2\nexit 1\n")?;
    fs::set_permissions(agy, fs::Permissions::from_mode(0o700))?;
    let response = transcript(
        &room,
        dir.path(),
        &[tool(1, "call_agent", json!({"task":"Format the board"}))],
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

#[cfg(target_os = "linux")]
#[test]
fn detached_calls_stream_finish_timeout_and_cancel() -> Result<()> {
    use std::{
        thread,
        time::{Duration as Wait, Instant},
    };

    let dir = tempfile::tempdir()?;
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
    (/bin/sleep 2; echo survived > escaped) &
    echo '{"type":"item.completed","item":{"type":"agent_message","text":"Child ready"}}'
    wait ;;
  *timeout-me*)
    echo '{"type":"token_count","info":{"last_token_usage":{"input_tokens":11,"cached_input_tokens":3,"output_tokens":1},"total_token_usage":{"input_tokens":11,"cached_input_tokens":3,"output_tokens":1}}}'
    /bin/sleep 5 ;;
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
    fs::set_permissions(fake, fs::Permissions::from_mode(0o700))?;
    let mcp = |name: &str, args: Value| -> Result<Value> {
        Ok(transcript(&room, dir.path(), &[tool(1, name, args)], false)?.remove(0))
    };
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_roomia"))
            .arg("--room")
            .arg(room.path())
            .args(args)
            .env_clear()
            .env("HOME", dir.path())
            .env("PATH", dir.path())
            .output()
    };
    let status = |id: &str| -> Result<Value> {
        let response = mcp("job_status", json!({"id": id}))?;
        Ok(data(&response))
    };
    let until = |id: &str, accept: &dyn Fn(&Value) -> bool| -> Result<Value> {
        let deadline = Instant::now() + Wait::from_secs(5);
        loop {
            let state = status(id)?;
            if accept(&state) {
                return Ok(state);
            }
            anyhow::ensure!(Instant::now() < deadline, "unexpected job state: {state}");
            thread::sleep(Wait::from_millis(20));
        }
    };

    // max_block overrides an explicit sync request. The transcript has already closed its MCP server.
    fs::write(room.path().join("room.toml"), "[mcp]\nmax_block = '1s'\n")?;
    let queued = data(&mcp(
        "call_agent",
        json!({
            "agent":"codex", "task":"wait-for-release", "background":false, "timeout":"1m", "effort":"high", "estimate":2.5,
        }),
    )?);
    assert_eq!(queued["status"], "running");
    assert!(
        queued["warning"]
            .as_str()
            .unwrap()
            .contains("exceeds the codex idle timeout of 60s")
    );
    let id = queued["id"].as_str().unwrap();
    assert_eq!(id.len(), 5);
    assert!(
        id.bytes()
            .all(|byte| b"0123456789abcdefghjkmnpqrstvwxyz".contains(&byte))
    );
    let prefix = &id[..4];
    let running = until(prefix, &|state| {
        state["progress"]["text"] == "Waiting for release"
    })?;
    assert_eq!(running["id"], id);
    assert_eq!(running["estimate"], 2.5);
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
    assert!(content(&polls[1]).ends_with(", no new output"));
    fs::write(room.path().join("room.toml"), "")?;
    let waiting = cli(&["job", "wait", prefix, "--timeout", "20ms"])?;
    assert_eq!(waiting.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&waiting.stderr).contains("timed out waiting for job"));
    assert_eq!(status(id)?["status"], "running");
    let waited = thread::scope(|scope| -> Result<_> {
        let waiting = scope.spawn(|| cli(&["job", "wait", prefix, "--timeout", "3s"]));
        thread::sleep(Wait::from_millis(60));
        fs::write(room.path().join("release"), "")?;
        Ok(waiting.join().unwrap()?)
    })?;
    assert!(waited.status.success());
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
        "codex",
        "timeout-me",
        "--timeout",
        "100ms",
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
        true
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
    assert!(cli(&["call", "codex", "after timeout"])?.status.success());
    assert_eq!(fs::read_to_string(&last_prompt)?, "after timeout");
    assert!(
        cli(&["call", "codex", "resume timeout", "--continue", timed_id])?
            .status
            .success()
    );
    assert_eq!(
        fs::read_to_string(&last_prompt)?,
        format!("{notice}\nresume timeout")
    );
    assert!(
        cli(&["call", "codex", "second after timeout", "--continue"])?
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(&last_prompt)?, "second after timeout");

    let output = cli(&[
        "call",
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
    let output = cli(&["call", "codex", "queue-me", "--background"])?;
    assert!(output.status.success());
    let queued: Value = serde_json::from_slice(&output.stdout)?;
    let queued_id = queued["id"].as_str().unwrap();
    assert_eq!(status(queued_id)?["progress"]["events"], 0);
    let output = cli(&["job", "cancel", queued_id])?;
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
    let waited = cli(&["job", "wait", cancel_id])?;
    assert_eq!(waited.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&waited.stderr).contains("cancelled"));
    assert!(!cli(&["job", "cancel", cancel_id])?.status.success());
    let all = data(&mcp("job_status", json!({}))?);
    assert_eq!(all["jobs"].as_array().unwrap().len(), 8);
    let jobs = cli(&["jobs"])?;
    assert!(jobs.status.success());
    assert!(
        serde_json::from_slice::<Value>(&jobs.stdout)?["jobs"][0]
            .get("progress")
            .is_some()
    );

    assert!(
        cli(&["call", "codex", "after cancellation", "--continue"])?
            .status
            .success()
    );
    assert_eq!(
        fs::read_to_string(&last_prompt)?,
        format!("{notice}\nafter cancellation")
    );
    assert!(cli(&["call", "codex", "ordinary call"])?.status.success());
    assert_eq!(fs::read_to_string(last_prompt)?, "ordinary call");
    thread::sleep(Wait::from_millis(2100));
    assert!(!room.path().join("escaped").exists());
    assert!(!room.path().join("queued-started").exists());
    Ok(())
}

#[test]
fn advertises_leader_instructions_and_tracks_optional_handoffs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let room = Room::init(dir.path().join("room"))?;
    let clipboard = room.path().join("clipboard");
    let copier = dir.path().join("wl-copy");
    fs::write(
        &copier,
        format!("#!/bin/sh\n/bin/cat > '{}'\n", clipboard.display()),
    )?;
    fs::set_permissions(&copier, fs::Permissions::from_mode(0o700))?;

    let versions = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
    let mut requests: Vec<_> = versions
        .iter()
        .map(|version| request(1, "initialize", json!({"protocolVersion": version})))
        .collect();
    requests.extend([
        request(2, "tools/list", json!({})),
        tool(
            3,
            "gemini_handoff",
            json!({"task":"Review this plan.\nUse three bullets."}),
        ),
        tool(4, "job_status", json!({})),
    ]);
    let replies = transcript(&room, dir.path(), &requests, false)?;
    for (version, reply) in versions.iter().zip(&replies) {
        assert_eq!(reply["result"]["protocolVersion"], *version);
        let instructions = reply["result"]["instructions"].as_str().unwrap();
        for fragment in [
            "lead this room",
            "room_status",
            "call_agent",
            "Don't poll job_status; wait for the estimate or use roomia job wait.",
            "If the user prefers",
            "Never read or copy any CLI's stored credentials (agy, codex, claude).",
            "gemini_handoff",
            "verbatim",
        ] {
            assert!(instructions.contains(fragment));
        }
        assert!(instructions.split_whitespace().count() < 250);
    }
    let tools = replies[4]["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| {
        tool["name"] == "call_agent"
            && tool["description"]
                .as_str()
                .unwrap()
                .contains("gemini_handoff")
    }));
    let message = content(&replies[5]);
    let paste = message.strip_prefix("Open agy and paste: ").unwrap();
    assert!(!paste.contains('\n'));
    assert_eq!(fs::read_to_string(clipboard)?, paste);

    let jobs = data(&replies[6]);
    let jobs = jobs["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 1);
    let id = jobs[0]["id"].as_str().unwrap();
    assert_eq!(jobs[0]["agent"], "agy");
    assert_eq!(jobs[0]["status"], "handoff");
    let files = room.path().join("deliverables/handoff");
    let task = files.join(format!("{id}.md"));
    let result = files.join(format!("{id}.result.md"));
    assert!(paste.contains(task.to_str().unwrap()));
    let written = fs::read_to_string(task)?;
    assert!(written.contains("Review this plan.\nUse three bullets."));
    assert!(written.contains(result.to_str().unwrap()));

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_roomia"))
            .arg("--room")
            .arg(room.path())
            .args(args)
            .env_clear()
            .env("HOME", dir.path())
            .env("PATH", dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    };
    // Statusline reads the marker directly without requiring an MCP or CLI refresh.
    let rendered = |color: u16| -> Result<()> {
        let mut process = Command::new(env!("CARGO_BIN_EXE_roomia"))
            .arg("--room")
            .arg(room.path())
            .arg("statusline")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        process.stdin.take().unwrap().write_all(b"{}")?;
        let output = process.wait_with_output()?;
        let text = String::from_utf8(output.stdout)?;
        assert!(text.starts_with(&format!("\x1b[38;5;{color}m\u{f02ad}\x1b[0m")));
        assert!(text.contains(id));
        Ok(())
    };
    rendered(75)?;
    fs::write(result, "Reviewed.")?;
    rendered(107)?;

    let done = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "job_status", json!({"id":id})),
            tool(2, "job_result", json!({"id":id})),
        ],
        false,
    )?;
    assert_eq!(data(&done[0])["status"], "done");
    assert_eq!(data(&done[1])["text"], "Reviewed.");
    assert!(
        String::from_utf8(run(&["jobs"])?.wait_with_output()?.stdout)?
            .contains("\"status\":\"done\"")
    );
    let cli = run(&["handoff", "gemini", "Second task"])?.wait_with_output()?;
    assert!(cli.status.success());
    assert!(String::from_utf8(cli.stdout)?.starts_with("Open agy and paste: "));
    Ok(())
}

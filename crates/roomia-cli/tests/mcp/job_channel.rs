use std::{
    io,
    process::{Child, ChildStdin},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread,
    time::Instant,
};

use roomia_core::{jobs::Jobs, leader_switch, platform::os::fs::open_dir_lock, room::atomic_write};

use super::*;

/// A room that states the job notices on.
fn channel_room(path: impl AsRef<Path>) -> Result<Room> {
    let room = Room::init(path)?;
    let config = room.path().join("room.toml");
    let mut text = fs::read_to_string(&config).unwrap_or_default();
    text.push_str("\n[on_finish]\nchannel = true\n");
    fs::write(&config, text)?;
    Ok(room)
}

struct Client {
    child: Child,
    input: Option<ChildStdin>,
    messages: Receiver<Result<Value>>,
}

impl Client {
    fn start(room: &Room, fixture: &Path, args: &[&str], called: bool) -> Result<Self> {
        let mut command = cli(room, fixture);
        command
            .arg("mcp")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if called {
            command.env("ROOMIA_ROLE", "junior");
        }
        let mut child = command.spawn()?;
        let input = child.stdin.take();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let (send, messages) = mpsc::channel();
        thread::spawn(move || {
            for line in (&mut output).lines() {
                let message = line
                    .map_err(anyhow::Error::from)
                    .and_then(|line| Ok(serde_json::from_str(&line)?));
                if send.send(message).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            input,
            messages,
        })
    }

    fn send(&mut self, message: Value) -> io::Result<()> {
        writeln!(self.input.as_mut().unwrap(), "{message}")
    }

    fn receive(&self) -> Result<Value> {
        self.messages
            .recv_timeout(std::time::Duration::from_secs(5))
            .context("expected an MCP message")?
    }

    fn initialize(&mut self, name: &str) -> Result<Value> {
        self.send(request(
            1,
            "initialize",
            json!({
                "protocolVersion":"2026-07-28", "clientInfo":{"name":name}
            }),
        ))?;
        self.receive()
    }

    fn initialized(&mut self) -> Result<()> {
        self.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
        self.send(request(2, "ping", json!({})))?;
        assert_eq!(self.receive()?["id"], 2);
        Ok(())
    }

    fn expect_quiet(&self) {
        let received = self
            .messages
            .recv_timeout(std::time::Duration::from_millis(1250));
        assert!(
            matches!(received, Err(RecvTimeoutError::Timeout)),
            "{received:?}"
        );
    }

    fn close(mut self) -> Result<()> {
        drop(self.input.take());
        assert!(self.child.wait()?.success());
        Ok(())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn record(room: &Room, id: &str, status: &str, extra: Value) -> Result<PathBuf> {
    let dir = room.path().join("jobs");
    fs::create_dir_all(&dir)?;
    let mut job = json!({
        "id": id, "agent": "codex", "task": "Job task outside the channel",
        "pid": 0, "started": Utc::now() - Duration::seconds(1), "status": status,
        "background": true, "finished": (status != "merging").then(Utc::now),
        "error": "Job error outside the channel",
        "result": {}
    });
    job.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    atomic_write(
        &dir.join(format!("{id}.md")),
        b"Agent output outside the channel",
    )?;
    let path = dir.join(format!("{id}.json"));
    atomic_write(&path, &serde_json::to_vec(&job)?)?;
    Ok(path)
}

fn switch_command(room: &Room, fixture: &Path, args: &[&str]) -> Result<String> {
    let output = cli(room, fixture)
        .arg("leader-switch")
        .args(args)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

#[test]
fn sends_one_handoff_notice_for_each_leader_switch_request() -> Result<()> {
    let dir = fixture_dir()?;
    let room = channel_room(dir.path().join("room"))?;
    let mut client = Client::start(&room, dir.path(), &["--claude-channel"], false)?;
    client.initialize("claude-code")?;
    client.initialized()?;
    let mut ids = Vec::new();
    for account in ["account-one", "account-two"] {
        let id = switch_command(&room, dir.path(), &["request", account])?;
        assert!(!id.is_empty());
        let notice = client.receive()?;
        assert_eq!(
            notice,
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/claude/channel",
                "params": {"content": format!(
                    "Leader switch requested: {account} will take over. Before the handoff: read every \
                     finished job result you have not read and dismiss each finished job (job_dismiss). \
                     Then write the handoff to .roomia/deliverables/handoff-leader.md following the template in leader.md 'Handoff without private memory', \
                     and call handoff_done. Do not start new jobs."
                )},
            })
        );
        client.expect_quiet();
        let status: Value = serde_json::from_str(&switch_command(&room, dir.path(), &["status"])?)?;
        assert_eq!(status["id"], id.as_str());
        assert_eq!(status["to"], account);
        assert_eq!(status["ready"], false);
        ids.push(id);
    }
    assert_ne!(ids[0], ids[1]);
    switch_command(&room, dir.path(), &["cancel"])?;
    assert_eq!(switch_command(&room, dir.path(), &["status"])?, "null");
    client.close()
}

#[test]
fn handoff_done_requires_a_request_and_refuses_unread_finishes_until_dismissed() -> Result<()> {
    let dir = fixture_dir()?;
    let room = channel_room(dir.path().join("room"))?;
    let mut client = Client::start(&room, dir.path(), &[], false)?;
    client.initialize("claude-code")?;
    client.initialized()?;

    client.send(tool(3, "handoff_done", json!({})))?;
    let response = client.receive()?;
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("No pending leader switch request")
    );

    let id = leader_switch::request(&room, "account")?;
    record(&room, "unread-finish", "done", json!({}))?;
    client.send(tool(4, "handoff_done", json!({})))?;
    let response = client.receive()?;
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("Finished jobs are unread (unread-finish)")
    );
    assert!(!leader_switch::ready(&room, &id));

    client.send(tool(5, "job_dismiss", json!({"id": "unread-finish"})))?;
    let response = client.receive()?;
    assert_eq!(response["result"]["isError"], false, "{response}");
    client.send(tool(6, "handoff_done", json!({})))?;
    let response = client.receive()?;
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert!(leader_switch::ready(&room, &id));
    client.close()
}

#[test]
fn batches_unacknowledged_unread_background_finishes_without_reading_them() -> Result<()> {
    let dir = fixture_dir()?;
    let room = channel_room(dir.path().join("room"))?;
    let other = Room::init(dir.path().join("other"))?;
    record(&room, "old", "done", json!({}))?;
    let channel = &["--claude-channel"];
    let mut client = Client::start(&room, dir.path(), channel, false)?;
    let hello = client.initialize("claude-code")?;
    assert_eq!(hello["result"]["protocolVersion"], "2025-11-25");
    let capabilities = &hello["result"]["capabilities"];
    assert_eq!(capabilities["tools"], json!({}));
    assert_eq!(capabilities["experimental"], json!({"claude/channel": {}}));
    record(&room, "before-init", "done", json!({}))?;
    // Read and dismiss before the channel poller starts so neither races with the batch window.
    record(&room, "read", "done", json!({}))?;
    record(&room, "dismissed", "failed", json!({}))?;
    client.send(tool(3, "job_result", json!({"id":"read"})))?;
    client.send(tool(4, "job_dismiss", json!({"id":"dismissed"})))?;
    for _ in 0..2 {
        let response = client.receive()?;
        assert_eq!(response["result"]["isError"], false, "{response}");
    }
    client.expect_quiet();
    client.initialized()?;
    client.initialized()?; // A duplicate handshake must leave just one sender.
    // Finishes from before the connection are not acknowledged yet, so they come first.
    let notice = client.receive()?;
    assert_eq!(
        without_mail(notice["params"]["content"].as_str().unwrap())
            .lines()
            .collect::<Vec<_>>(),
        [
            "Background jobs finished:",
            &line("old", "done"),
            &line("before-init", "done")
        ]
    );

    record(&room, "waiting", "merging", json!({}))?;
    record(&room, "pending", "merging", json!({}))?;
    // A merging job with no live runner is blocked, so give both a fresh runner lock file.
    for id in ["waiting", "pending"] {
        fs::File::create(room.path().join("jobs").join(format!("{id}.run")))?;
    }
    let mut wait = cli(&room, dir.path())
        .args([
            "job",
            "wait",
            "waiting",
            "pending",
            "--until",
            "all",
            "--timeout",
            "10s",
        ])
        .stdout(Stdio::piped())
        .spawn()?;
    let started = Instant::now();
    while !Jobs::new(&room).actively_waited_on("pending") {
        assert!(started.elapsed().as_secs() < 5, "CLI wait did not start");
        thread::sleep(std::time::Duration::from_millis(10));
    }
    record(&room, "waiting", "done", json!({}))?;
    record(&room, "foreground", "done", json!({"background":false}))?;
    record(&other, "elsewhere", "done", json!({}))?;

    // Hold the jobs lock while writing both finishes so the channel poller cannot observe
    // `ready-done` and start or close its batch window before `ready-failed` is on disk.
    let (done, failed, before) = {
        let lock = open_dir_lock(&room.path().join("jobs"))?;
        lock.lock_file()?;
        let done = record(&room, "ready-done", "done", json!({}))?;
        let failed = record(&room, "ready-failed", "failed", json!({}))?;
        let before = (fs::read(&done)?, fs::read(&failed)?);
        lock.unlock_file()?;
        (done, failed, before)
    };

    let notice = client.receive()?;
    assert_eq!(notice["method"], "notifications/claude/channel");
    assert_eq!(notice["jsonrpc"], "2.0");
    assert!(notice.get("id").is_none());
    let content = notice["params"]["content"].as_str().unwrap();
    assert_eq!(
        without_mail(content).lines().collect::<Vec<_>>(),
        [
            "Background jobs finished:",
            &line("ready-done", "done"),
            &line("ready-failed", "failed")
        ]
    );
    assert!(
        wait.try_wait()?.is_none(),
        "actively waited-on result was released"
    );
    assert_eq!((fs::read(done)?, fs::read(failed)?), before);
    record(&room, "pending", "done", json!({}))?;
    assert!(wait.wait_with_output()?.status.success());
    client.expect_quiet(); // Each unread finish was sent once on this connection.
    client.close()?;

    // A new connection sends again what the leader has not acknowledged with inbox.
    let mut next = Client::start(&room, dir.path(), channel, false)?;
    next.initialize("claude-code")?;
    next.initialized()?;
    let notice = next.receive()?;
    let content = notice["params"]["content"].as_str().unwrap();
    let content = without_mail(content);
    let ids: Vec<_> = content
        .lines()
        .skip(1)
        .map(|line| line.split_whitespace().next().unwrap())
        .collect();
    assert_eq!(ids, ["old", "before-init", "ready-done", "ready-failed"]);
    next.expect_quiet();
    next.close()
}

/// A channel notice without its last line `mail N`, which names the unread mailbox message that
/// carries the events (left out when the leader already read it).
fn without_mail(content: &str) -> String {
    match content.rsplit_once('\n') {
        Some((text, mail))
            if mail
                .strip_prefix("mail ")
                .is_some_and(|number| number.parse::<u64>().is_ok()) =>
        {
            text.to_owned()
        }
        _ => content.to_owned(),
    }
}

/// The channel line of a test job: its event line.
fn line(id: &str, status: &str) -> String {
    let error = if status == "done" {
        ""
    } else {
        " (Job error outside the channel)"
    };
    format!("{id} {status}: Job task outside the channel{error}")
}

#[test]
fn a_reconnected_channel_sends_a_missed_finish_once() -> Result<()> {
    let dir = fixture_dir()?;
    let room = channel_room(dir.path().join("room"))?;
    let channel = &["--claude-channel"];
    let mut first = Client::start(&room, dir.path(), channel, false)?;
    first.initialize("claude-code")?;
    first.initialized()?;
    first.expect_quiet();
    first.close()?;

    // The job finishes while Claude Code is disconnected: no channel sees it.
    record(&room, "missed", "done", json!({}))?;

    let mut second = Client::start(&room, dir.path(), channel, false)?;
    second.initialize("claude-code")?;
    second.initialized()?;
    let notice = second.receive()?;
    assert_eq!(notice["method"], "notifications/claude/channel");
    assert_eq!(
        without_mail(notice["params"]["content"].as_str().unwrap()),
        format!("Background jobs finished:\n{}", line("missed", "done"))
    );
    second.expect_quiet(); // Once, not on every poll.

    // inbox acknowledges it, so the next connection has nothing to resend.
    second.send(tool(3, "inbox", json!({})))?;
    let reply = second.receive()?;
    assert_eq!(reply["id"], 3);
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("missed"),
        "{reply}"
    );
    second.expect_quiet();
    second.close()?;
    assert_eq!(roomia_core::events::cursor(room.path()), 1);

    let mut third = Client::start(&room, dir.path(), channel, false)?;
    third.initialize("claude-code")?;
    third.initialized()?;
    third.expect_quiet();
    third.close()
}

#[test]
fn a_meeting_question_in_the_mail_gets_one_short_notice() -> Result<()> {
    use roomia_core::{
        leader_input::{Store, Target},
        leader_mail,
    };

    let dir = fixture_dir()?;
    let room = channel_room(dir.path().join("room"))?;
    let mut client = Client::start(&room, dir.path(), &["--claude-channel"], false)?;
    client.initialize("claude-code")?;
    client.initialized()?;

    let target = Target {
        program: "claude".into(),
        session_id: "s".into(),
        generation: 1,
    };
    Store::new(room.path()).submit("conduct.m.1.1", target.clone(), "Decide.", Utc::now())?;
    leader_mail::post_meeting(room.path(), "conduct.m.1.1", &target)?;

    let notice = client.receive()?;
    assert_eq!(notice["method"], "notifications/claude/channel");
    assert_eq!(notice["params"]["content"], "mail 1");
    client.expect_quiet();
    client.close()
}

/// C13: a job stopped at a limit gets the short channel line; the full ask arrives through
/// `roomia jobs`, `unread_jobs` of the briefing and the `inbox` event. Neither the notice nor
/// `--wait-finish` marks it read; only reading its result does.
#[test]
fn channel_notice_for_stopped_job() -> Result<()> {
    let dir = fixture_dir()?;
    let room = channel_room(dir.path().join("room"))?;
    let at = Utc::now();
    record(
        &room,
        "stop1",
        "stopped_at_limit",
        json!({
            "task": "T51 wire the parser", "chair": 3,
            "stop": {"kind": "cap_guard", "account": "claude3",
                     "limit": "claude3 5h window cap (budgets.toml)",
                     "reading": "claude3 would cross its cap before the next reading",
                     "at": at, "before_or_after": "before"},
            "work": {"branch": "roomia/job/stop1", "commit": "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
                     "base": "522fac7aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                     "patch": room.path().join("saved/stop1.patch"),
                     "worktree": dir.path().join("kept"), "files": ["a.rs", "b.rs"],
                     "diff_stat": "+214 -38", "build": "unknown",
                     "last_progress": "wiring the parser into view.rs",
                     "tokens": 6_900_000, "seconds": 900.0, "depth": 1},
        }),
    )?;
    let ask = "What should happen to the rest of this task? You decide within the limits already configured.";
    let mut client = Client::start(&room, dir.path(), &["--claude-channel"], false)?;
    client.initialize("claude-code")?;
    client.initialized()?;
    let notice = client.receive()?;
    assert_eq!(
        without_mail(notice["params"]["content"].as_str().unwrap()),
        "Background jobs finished:\nstop1: stopped at limit (saved: roomia/job/stop1)"
    );
    let unread =
        |jobs: &Jobs| -> Result<bool> { Ok(jobs.status(Some("stop1"))?["seen_at"].is_null()) };
    let jobs = Jobs::new(&room);
    assert!(unread(&jobs)?, "the notice must not mark the job read");

    let output = cli(&room, dir.path())
        .args(["jobs", "--wait-finish", "stop1"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(unread(&jobs)?, "--wait-finish must not mark the job read");

    let output = cli(&room, dir.path()).arg("jobs").output()?;
    let listed = String::from_utf8(output.stdout)?;
    assert!(
        listed.contains("Job stop1 (codex, T51 wire the parser) stopped before a limit."),
        "{listed}"
    );
    assert!(
        listed.contains("Work saved: branch roomia/job/stop1 at a1b2c3d"),
        "{listed}"
    );
    assert!(listed.contains(ask), "{listed}");

    client.send(tool(3, "room_status", json!({"compact": true})))?;
    let status = client.receive()?;
    let text = status["result"]["content"][0]["text"].as_str().unwrap();
    let status: Value = serde_json::from_str(text)?;
    let entry = &status["unread_jobs"][0];
    assert_eq!(entry["id"], "stop1", "{status:#}");
    assert!(entry["message"].as_str().unwrap().contains(ask), "{entry}");

    client.send(tool(4, "inbox", json!({})))?;
    let reply = client.receive()?;
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    let inbox: Value = serde_json::from_str(text)?;
    let event = &inbox["events"][0];
    assert_eq!(event["kind"], "stopped_at_limit", "{inbox:#}");
    assert_eq!(
        event["line"],
        "stop1: stopped at limit (saved: roomia/job/stop1)"
    );
    assert!(event["text"].as_str().unwrap().contains(ask), "{event}");
    assert!(
        unread(&jobs)?,
        "inbox acknowledges the event, not the result"
    );

    client.send(tool(5, "job_result", json!({"id": "stop1"})))?;
    let reply = client.receive()?;
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(ask),
        "{reply}"
    );
    assert!(!unread(&jobs)?, "reading the result marks it read");
    client.expect_quiet();
    client.close()
}

#[test]
fn called_agents_other_clients_and_disabled_rooms_do_not_send_notices() -> Result<()> {
    let dir = fixture_dir()?;
    let room = channel_room(dir.path().join("room"))?;
    let channel = &["--claude-channel"][..];
    let cases = [
        (channel, "claude-code", true, true),
        (channel, "codex", false, true),
        (&[][..], "claude-code", false, true),
        (channel, "claude-code", false, false),
    ];
    for (i, (args, client_name, called, enabled)) in cases.into_iter().enumerate() {
        if !enabled {
            fs::write(
                room.path().join("room.toml"),
                "[on_finish]\nchannel = false\n",
            )?;
        }
        let mut client = Client::start(&room, dir.path(), args, called)?;
        let hello = client.initialize(client_name)?;
        assert_eq!(hello["result"]["capabilities"]["tools"], json!({}));
        assert!(
            hello["result"]["capabilities"]
                .get("experimental")
                .is_none()
        );
        client.initialized()?;
        record(&room, &format!("finish-{i}"), "done", json!({}))?;
        client.expect_quiet();
        client.close()?;
    }
    Ok(())
}

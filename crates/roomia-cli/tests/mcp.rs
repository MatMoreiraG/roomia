use roomia_core::platform::os::fs::FileLock as _;
use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[path = "mcp/job_channel.rs"]
mod job_channel;
mod terminal;
use anyhow::{Context, Result};
use chrono::{Duration, Utc};
#[cfg(unix)]
use roomia_core::roles::SENIOR_DEFAULT;
use roomia_core::{TestStateHome, call_approval, room::Room, test_fixture_dir};
use serde_json::{Value, json};
#[cfg(unix)]
use terminal::terminal_output;

fn request(id: u32, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

const OUTSIDE_REASON: &str = "standalone: fixture work.";

/// `--shell-free` keeps a senior call senior (#247); tests of the expected_shell rule pass their
/// own arguments. `--read=.` declares the file access a junior or senior call needs (#227). It
/// names a model, or the call would only return the menu (#373); [`UNNAMED_CALL`] names none.
const OUTSIDE_CALL: [&str; 7] = [
    "call",
    "--plan=none",
    "--reason=standalone: fixture work.",
    "--shell-free=fixture work",
    "--read=.",
    "--model=fixture",
    "--model-reason=Fixture.",
];

/// [`OUTSIDE_CALL`] without a model, for a call that names its own, continues a job or goes to an
/// agent that takes none.
const UNNAMED_CALL: [&str; 5] = [
    "call",
    "--plan=none",
    "--reason=standalone: fixture work.",
    "--shell-free=fixture work",
    "--read=.",
];

/// The model a fixture call names: OpenCode's Free plan refuses one it does not list, and an auto
/// call may land there; Copilot's takes only `auto`.
fn fixture_model(agent: Option<&str>) -> &'static str {
    match agent {
        None | Some("auto") => "opencode/iceman-free",
        Some(agent) if agent.starts_with("opencode") => "opencode/iceman-free",
        Some("copilot") => "auto",
        Some(_) => "fixture",
    }
}

/// An MCP `tools/call` request. These tests read the reply of the call itself, so a delegating
/// call without `background` waits in the foreground; pass `null` to send it omitted. A
/// `call_agent` without `expected_shell` or `shell_free` gets `shell_free`, so a senior call stays
/// senior; pass `shell_free: null` to send neither. A `call_agent` without `access` declares a
/// read of the workspace (#227); pass `access: null` to send none. A `call_agent` without `model`
/// names [`fixture_model`] and a reason, or it would only return the menu (#373); pass
/// `model: null` to send none. One that continues or starts from a job keeps that job's model, and
/// one that picks from a menu gets the row's.
fn tool(id: u32, name: &str, mut arguments: Value) -> Value {
    if matches!(name, "call_agent" | "job_continue")
        && let Some(arguments) = arguments.as_object_mut()
    {
        match arguments.get("background") {
            None => {
                arguments.insert("background".into(), json!(false));
            }
            Some(Value::Null) => {
                arguments.remove("background");
            }
            Some(_) => {}
        }
    }
    if name == "call_agent"
        && let Some(arguments) = arguments.as_object_mut()
    {
        match arguments.get("shell_free") {
            None if !arguments.contains_key("expected_shell") => {
                arguments.insert("shell_free".into(), json!("fixture work"));
            }
            Some(Value::Null) => {
                arguments.remove("shell_free");
            }
            _ => {}
        }
        match arguments.get("access") {
            None => {
                arguments.insert("access".into(), json!({"read": ["."]}));
            }
            Some(Value::Null) => {
                arguments.remove("access");
            }
            Some(_) => {}
        }
        let agent = arguments.get("agent").and_then(Value::as_str);
        let model = fixture_model(agent);
        let needs_none = agent == Some("local")
            || arguments.get("continue").is_some_and(Value::is_string)
            || ["from_saved", "menu", "pick"]
                .iter()
                .any(|key| arguments.contains_key(*key));
        match arguments.get("model") {
            None if !needs_none => {
                arguments.insert("model".into(), json!(model));
                if !arguments.contains_key("effort_reason") {
                    arguments
                        .entry("model_reason")
                        .or_insert_with(|| json!("Fixture."));
                }
            }
            Some(Value::Null) => {
                arguments.remove("model");
            }
            _ => {}
        }
    }
    request(id, "tools/call", json!({"name":name,"arguments":arguments}))
}

fn fixture_dir() -> std::io::Result<FixtureDir> {
    let dir = test_fixture_dir(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        Some(Path::new(env!("CARGO_TARGET_TMPDIR"))),
    )?;
    // In-process Jobs calls and the fixture's Roomia subprocesses must see the same state.
    let state = TestStateHome::set(dir.path().join("state"));
    Ok(FixtureDir { _state: state, dir })
}

struct FixtureDir {
    _state: TestStateHome,
    dir: tempfile::TempDir,
}

impl FixtureDir {
    fn path(&self) -> &Path {
        self.dir.path()
    }
}

/// Whether a nested `bwrap` can start here. Checked once; it cannot inside a sandbox that
/// forbids new user namespaces (`Creating new namespace failed ... ENOSPC`).
#[cfg(target_os = "linux")]
fn nested_bwrap_works() -> bool {
    static WORKS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WORKS.get_or_init(|| {
        Command::new("bwrap")
            .args(["--unshare-user", "--ro-bind", "/", "/", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

#[cfg(not(target_os = "linux"))]
fn nested_bwrap_works() -> bool {
    true
}

/// Return early from a test that starts `bwrap` when a nested one cannot start.
macro_rules! skip_without_nested_bwrap {
    () => {
        if !nested_bwrap_works() {
            eprintln!("skipped: a nested bwrap cannot start in this sandbox");
            return Ok(());
        }
    };
}

#[test]
fn sandbox_fixtures_avoid_the_directories_the_sandbox_masks() -> Result<()> {
    let dir = fixture_dir()?;
    let base = roomia_core::platform::os::fs::canonicalize(dir.path())?;
    assert!(!base.starts_with("/tmp") && !base.starts_with("/var/tmp"));
    Ok(())
}

/// Only the fake tools installed by the fixture are visible to Roomia.
fn fixture_command(program: &str, fixture: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("HOME", fixture)
        .env("XDG_CONFIG_HOME", fixture.join(".config"))
        .env("XDG_DATA_HOME", fixture.join(".local/share"))
        .env("XDG_CACHE_HOME", fixture.join("cache"))
        .env("XDG_STATE_HOME", fixture.join("state"))
        .env("TMPDIR", fixture)
        .env("PATH", fixture)
        .env("TZ", "UTC")
        // The test disk may be small (tmpfs); the low-disk warning is tested in roomia-core.
        .env("ROOMIA_MIN_FREE_DISK", "0")
        // Most tests drive tools while job finishes sit in the mailbox; the mail rule is tested
        // where the fixture holds a `mail-gate-on` file.
        .env(
            "ROOMIA_MAIL_GATE",
            if fixture.join("mail-gate-on").exists() {
                "on"
            } else {
                "off"
            },
        )
        // The suite runs both ways: `ROOMIA_CALLS_RUNNER=detached cargo test` (comms C11).
        .envs(std::env::var_os("ROOMIA_CALLS_RUNNER").map(|value| ("ROOMIA_CALLS_RUNNER", value)))
        .stdin(Stdio::null())
        .env(
            "GIT_CONFIG_GLOBAL",
            roomia_core::platform::os::dirs::null_device(),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", fixture.parent().unwrap())
        .current_dir(fixture);
    // Windows programs need the system folder, and temp files go to TEMP and TMP.
    #[cfg(windows)]
    command
        .envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root)))
        .env("TEMP", fixture)
        .env("TMP", fixture);
    command
}

fn roomia_command(fixture: &Path) -> Command {
    fixture_command(env!("CARGO_BIN_EXE_roomia"), fixture)
}

fn write_fixture_script(path: &Path, script: &str) -> Result<()> {
    #[cfg(unix)]
    {
        // The writer alone opens the executable for writing. Parallel test threads can fork
        // without inheriting that descriptor and causing an exec to fail with ETXTBSY.
        let mut writer = Command::new("/usr/bin/tee")
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let written = writer.stdin.take().unwrap().write_all(script.as_bytes());
        let output = writer.wait_with_output()?;
        anyhow::ensure!(
            output.status.success(),
            "could not write {} ({}): {}",
            path.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        written?;
    }
    #[cfg(not(unix))]
    fs::write(path, script)?;
    roomia_core::make_test_program(path)?;
    Ok(())
}

fn mcp(room: &Room, fixture: &Path) -> std::io::Result<std::process::Child> {
    mcp_command(room, fixture).spawn()
}

fn mcp_command(room: &Room, fixture: &Path) -> Command {
    let mut command = cli(room, fixture);
    command
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn cli(room: &Room, fixture: &Path) -> Command {
    let mut command = roomia_command(fixture);
    command.arg("--room").arg(room.path());
    command
}

fn fixture_git(workspace: &Path) -> Command {
    let mut command = Command::new(roomia_core::test_git_program());
    command
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            roomia_core::platform::os::dirs::null_device(),
        )
        .current_dir(workspace);
    command
}

/// No agent is senior by default: this raises `agent`'s highest role to senior in routing.toml.
/// The room must be trusted, or the ceiling is ignored.
fn raise_to_senior(room: &Room, agent: &str) -> Result<()> {
    let path = room.path().join("routing.toml");
    let text = fs::read_to_string(&path).unwrap_or_default();
    let header = format!("[{agent}]\n");
    let text = if text.contains(&header) {
        text.replacen(&header, &format!("{header}role = \"senior\"\n"), 1)
    } else {
        format!("{text}\n[{agent}]\nrole = \"senior\"\n")
    };
    fs::write(path, text)?;
    Ok(())
}

fn trust_fixture(room: &Room, fixture: &Path) -> Result<()> {
    let output = cli(room, fixture).arg("trust").output()?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

const CONFIRM_ROOM: &str = "ROOMIA_TEST_CONFIRM_ROOM";

/// Use the fixture user's HOME for ~/account paths and the same isolated state as the CLI.
/// The parent test process may itself be running under a Roomia leader or job.
fn confirm_fixture_senior(room: &Room, fixture: &Path) -> Result<()> {
    let exe = std::env::current_exe()?;
    let output = fixture_command(exe.to_str().context("test executable path")?, fixture)
        .args(["--exact", "senior_confirmation_is_shared_across_processes"])
        .env(CONFIRM_ROOM, room.path())
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    anyhow::ensure!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn senior_confirmation_is_shared_across_processes() -> Result<()> {
    use roomia_core::{roles::Policy, route::Settings, sandbox_ack};

    if let Some(path) = std::env::var_os(CONFIRM_ROOM) {
        let fixture = roomia_core::platform::os::fs::canonicalize(".")?;
        let _state = TestStateHome::set(fixture.join("state"));
        let room = Room::open(path)?;
        assert!(room.path().starts_with(&fixture));
        let routing = Settings::load(room.path())?;
        let policy = Policy::load(&room)?;
        assert!(policy.trusted);
        for agent in sandbox_ack::senior_without_sandbox(&routing, &policy, policy.trusted) {
            sandbox_ack::confirm(&agent, &room, &routing, &policy)?;
        }
        return Ok(());
    }

    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(room.path().join("room.toml"), "[roles]\nsenior = true\n")?;
    fs::write(
        room.path().join("routing.toml"),
        "[claude]\nrole = 'senior'\nsandbox = 'best-effort'\n",
    )?;
    let routing = Settings::load(room.path())?;
    let policy = Policy::load(&room)?;
    let needs = || sandbox_ack::needs_confirmation("claude", &room, &routing, &policy);
    assert!(needs()?);
    confirm_fixture_senior(&room, dir.path())?;
    assert!(!needs()?);
    Ok(())
}

fn response(output: &mut impl BufRead) -> Result<Value> {
    let mut line = String::new();
    output.read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

fn transcript(room: &Room, path: &Path, lines: &[Value], malformed: bool) -> Result<Vec<Value>> {
    exchange(mcp_command(room, path), lines, malformed)
}

/// [`transcript`] of a called agent that may delegate. It is not a leader, so its call that names
/// no model gets no menu and runs on the account's defaults (#373).
fn called_transcript(room: &Room, path: &Path, lines: &[Value]) -> Result<Vec<Value>> {
    let mut command = mcp_command(room, path);
    command
        .env("ROOMIA_ROLE", "junior")
        .env("ROOMIA_DELEGATE", "1");
    exchange(command, lines, false)
}

fn exchange(mut command: Command, lines: &[Value], malformed: bool) -> Result<Vec<Value>> {
    let mut child = command.spawn()?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let replies = (|| -> Result<_> {
        let mut responses = Vec::new();
        for line in lines {
            writeln!(input, "{line}")?;
            if line.get("id").is_some() {
                responses.push(response(&mut output).with_context(|| format!("reply to {line}"))?);
            }
        }
        if malformed {
            writeln!(input, "{{broken")?;
            responses.push(response(&mut output)?);
        }
        Ok(responses)
    })();
    drop(input);
    drop(output);
    let output = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let replies =
        replies.with_context(|| format!("MCP server exited with {}: {stderr}", output.status))?;
    assert!(
        output.status.success() && stderr.is_empty(),
        "MCP server exited with {}: {stderr}",
        output.status
    );
    Ok(replies)
}

/// Replaces the room.toml of a room made by `Room::init_with_workspace` with one that keeps its
/// workspace and sets `[workspace] worktrees = false`.
#[cfg(unix)]
fn share_the_checkout(room: &Room) -> Result<()> {
    fs::write(
        room.path().join("room.toml"),
        format!(
            "[workspace]\npath = {}\nworktrees = false\n",
            serde_json::to_string(&room.workspace())?
        ),
    )?;
    let reopened = Room::open(room.path())?;
    anyhow::ensure!(reopened.workspace() == room.workspace());
    anyhow::ensure!(!roomia_core::call_policy::RoomPolicy::load(room.path())?.worktrees());
    Ok(())
}

fn content(reply: &Value) -> &str {
    reply["result"]["content"][0]["text"].as_str().unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn awaitmail_and_the_cli_share_the_waiter_and_leave_mail_for_readmail() -> Result<()> {
    use std::{
        thread,
        time::{Duration, Instant},
    };

    use roomia_core::{leader_mail, mailbox::Envelope};

    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let mut child = mcp(&room, dir.path())?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());

    writeln!(input, "{}", request(1, "tools/list", json!({})))?;
    let listed = response(&mut output)?;
    assert!(
        listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "awaitmail")
    );

    writeln!(input, "{}", tool(2, "awaitmail", json!({})))?;
    let started = Instant::now();
    while !leader_mail::listening(room.path()) {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "awaitmail did not start"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let busy = cli(&room, dir.path()).args(["mail", "await"]).output()?;
    assert_eq!(busy.status.code(), Some(2));

    let mailbox = leader_mail::open(room.path())?;
    assert_eq!(mailbox.deliver(Envelope::new("A job finished"))?, 1);
    let ready = response(&mut output)?;
    assert_eq!(ready["id"], 2);
    assert_eq!(ready["result"]["isError"], false);
    assert_eq!(content(&ready), "mail 1");
    assert_eq!(mailbox.mark()?, 0);

    let pending = cli(&room, dir.path()).args(["mail", "await"]).output()?;
    assert!(pending.status.success());
    assert_eq!(pending.stdout, b"mail 1\n");
    writeln!(input, "{}", tool(3, "readmail", json!({})))?;
    assert!(content(&response(&mut output)?).contains("A job finished"));
    assert_eq!(mailbox.mark()?, 1);

    writeln!(input, "{}", tool(4, "awaitmail", json!({"extra": true})))?;
    let bad_args = response(&mut output)?;
    assert_eq!(bad_args["result"]["isError"], true);
    assert_eq!(content(&bad_args), "awaitmail takes no arguments");
    drop(input);
    assert!(child.wait()?.success());
    Ok(())
}

#[test]
fn unread_mail_blocks_every_tool_but_readmail_and_job_cancel() -> Result<()> {
    use roomia_core::{leader_mail, mailbox::Envelope};

    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(dir.path().join("mail-gate-on"), "")?;
    let mailbox = leader_mail::open(room.path())?;
    assert_eq!(mailbox.deliver(Envelope::new("job a finished"))?, 1);

    // job_cancel is not blocked: it runs and fails on the unknown job, leaving the mail unread.
    let replies = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "job_cancel", json!({"id": "no-such-job"})),
            tool(2, "room_status", json!({"compact": true})),
            tool(3, "readmail", json!({})),
            tool(4, "room_status", json!({"compact": true})),
        ],
        false,
    )?;
    let cancel = &replies[0];
    assert_eq!(cancel["result"]["isError"], true);
    assert!(
        !content(cancel).contains("unread mail"),
        "{}",
        content(cancel)
    );

    // room_status is blocked: the mail comes back with the note, and counts as read.
    let status = &replies[1];
    assert_eq!(status["result"]["isError"], false);
    let text = content(status);
    assert!(
        text.starts_with(
            "Your call to room_status was not run because you had unread mail. \
             Read it above, then call again.\n"
        ),
        "{text}"
    );
    assert!(text.contains("job a finished"), "{text}");
    assert_eq!(mailbox.mark()?, 1);

    // readmail is not blocked either; the mail is already read, so it says `no mail`.
    assert_eq!(content(&replies[2]), "no mail");
    // Afterwards room_status runs normally.
    data(&replies[3]);

    // awaitmail with unread mail returns the mail the same way instead of `mail N`.
    assert_eq!(mailbox.deliver(Envelope::new("job b finished"))?, 2);
    let replies = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "awaitmail", json!({})),
            tool(2, "readmail", json!({})),
        ],
        false,
    )?;
    let awaited = content(&replies[0]);
    assert!(
        awaited.starts_with(
            "Your call to awaitmail was not run because you had unread mail. \
             Read it above, then call again.\n"
        ),
        "{awaited}"
    );
    assert!(awaited.contains("job b finished"), "{awaited}");
    assert_eq!(content(&replies[1]), "no mail");
    Ok(())
}

#[test]
fn provisional_mail_comes_with_the_reply_and_other_mail_still_blocks() -> Result<()> {
    use roomia_core::{leader_mail, mailbox::Envelope};

    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(dir.path().join("mail-gate-on"), "")?;
    let mailbox = leader_mail::open(room.path())?;
    let mut provisional = Envelope::new("1 provisional result");
    provisional
        .provisional
        .push("j1 provisional: add docs".into());
    assert_eq!(mailbox.deliver(provisional.clone())?, 1);

    // The call runs, its reply carries the mail, and the mail counts as read.
    let replies = transcript(
        &room,
        dir.path(),
        &[tool(1, "room_status", json!({"compact": true}))],
        false,
    )?;
    let status = data(&replies[0]);
    assert!(status["merge_queue"].is_object(), "{status}");
    assert!(
        status["unread_mail"]
            .as_str()
            .is_some_and(|mail| mail.contains("j1 provisional: add docs")),
        "{status}"
    );
    // The server marks the mail after writing the reply, so it is checked once it has exited.
    assert_eq!(mailbox.mark()?, 1);

    // One finished job among the unread mail keeps the refusal, with all of it.
    assert_eq!(mailbox.deliver(provisional)?, 2);
    let mut finished = Envelope::new("1 job finished");
    finished.jobs.push("j2 finished".into());
    assert_eq!(mailbox.deliver(finished)?, 3);
    let replies = transcript(
        &room,
        dir.path(),
        &[tool(1, "room_status", json!({"compact": true}))],
        false,
    )?;
    let text = content(&replies[0]);
    assert!(
        text.starts_with("Your call to room_status was not run because you had unread mail."),
        "{text}"
    );
    assert!(
        text.contains("j1 provisional") && text.contains("j2 finished"),
        "{text}"
    );
    assert_eq!(mailbox.mark()?, 3);
    Ok(())
}

#[test]
fn inbox_exposes_mail_watermark_and_only_readmail_advances_it() -> Result<()> {
    use roomia_core::{
        leader_mail::{self, Watermark},
        mailbox::Envelope,
    };

    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let mailbox = leader_mail::open(room.path())?;
    assert_eq!(mailbox.deliver(Envelope::new("first finished"))?, 1);
    assert_eq!(mailbox.deliver(Envelope::new("second finished"))?, 2);

    let replies = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "inbox", json!({})),
            tool(2, "readmail", json!({})),
            tool(3, "inbox", json!({})),
            tool(4, "readmail", json!({})),
            tool(5, "inbox", json!({})),
        ],
        false,
    )?;

    assert_eq!(
        data(&replies[0])["mail"],
        json!({"unread": 2, "acknowledged": 0})
    );
    assert!(content(&replies[1]).contains("first finished"));
    assert!(content(&replies[1]).contains("second finished"));
    assert_eq!(
        data(&replies[2])["mail"],
        json!({"unread": null, "acknowledged": 2})
    );
    assert_eq!(content(&replies[3]), "no mail");
    assert_eq!(
        data(&replies[4])["mail"],
        json!({"unread": null, "acknowledged": 2})
    );
    assert_eq!(
        leader_mail::watermark(room.path())?,
        Watermark {
            unread: None,
            acknowledged: 2,
        }
    );
    Ok(())
}

fn data(reply: &Value) -> Value {
    assert_eq!(reply["result"]["isError"], false, "{}", content(reply));
    serde_json::from_str(content(reply)).unwrap()
}

fn write_call_defaults(fixture: &Path, value: Value) -> Result<()> {
    let dir = fixture.join(".config/roomia");
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("settings.json"),
        serde_json::to_string_pretty(&json!({"call_defaults": value}))?,
    )?;
    Ok(())
}

fn answer_caps_request(
    room: &Path,
    answer: call_approval::Answer,
) -> std::thread::JoinHandle<Result<call_approval::Request>> {
    let room = room.to_owned();
    std::thread::spawn(move || {
        for _ in 0..3000 {
            let pending = call_approval::pending(&room, Utc::now());
            if let Some(request) = pending
                .into_iter()
                .find(|request| request.kind == call_approval::Kind::Caps)
            {
                call_approval::answer(&room, &request.id, answer, "test")?;
                return Ok(request);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        anyhow::bail!("no caps request was filed")
    })
}

fn answer_conversation_request(
    room: &Path,
    answer: call_approval::Answer,
) -> std::thread::JoinHandle<Result<call_approval::Request>> {
    let room = room.to_owned();
    std::thread::spawn(move || {
        for _ in 0..3000 {
            let pending = call_approval::pending(&room, Utc::now());
            if let Some(request) = pending
                .into_iter()
                .find(|request| request.kind == call_approval::Kind::ConversationLimit)
            {
                call_approval::answer(&room, &request.id, answer, "test")?;
                return Ok(request);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        anyhow::bail!("no conversation request was filed")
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
    let user = answer_conversation_request(room.path(), call_approval::Answer::Deny);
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
    let user = answer_conversation_request(room.path(), call_approval::Answer::Approve);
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
    // The default is not marked direct: being the default does not decide anything.
    fs::write(
        config.join("settings.json"),
        json!({
            "call_defaults": {"codex": {"model": "ask-model"}},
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

    // A value marked ask needs the written reason. `reason`, about the delegation, is not it.
    for agent in ["codex", "auto"] {
        let text = refused(agent, json!({"model": "ask-model"}))?;
        assert!(
            text.contains(
                "The model ask-model needs a written reason for codex. Add `model_reason`"
            ),
            "{text}"
        );
        let direct = text
            .lines()
            .find(|line| line.starts_with("Models of codex marked direct:"));
        assert!(
            direct.is_some_and(|line| line.contains("direct-model")),
            "{text}"
        );
    }
    let text = refused("codex", json!({"model": "direct-model", "effort": "low"}))?;
    assert!(
        text.contains("The effort low needs a written reason for codex."),
        "{text}"
    );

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

    // With a reason, in either field, the call starts at once and the job keeps the reason. A
    // filed card would hold the call for 60 s and then refuse it.
    let reason = "The patch crosses two crates.\nUse the model with more context.";
    for (field, mut extra) in [
        ("model_reason", json!({"model": "ask-model"})),
        (
            "effort_reason",
            json!({"model": "direct-model", "effort": "low"}),
        ),
        ("effort_reason", json!({"model": "ask-model"})),
    ] {
        extra[field] = reason.into();
        let started = data(&call("codex", extra)?);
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
: > '{}'
echo '{{"type":"thread.started","thread_id":"fixture"}}'
echo '{{"type":"item.completed","item":{{"type":"agent_message","text":"Finished."}}}}'
echo '{{"type":"turn.completed","usage":{{"input_tokens":1,"output_tokens":1}}}}'
"#,
            home.join("ran").display()
        ),
    )?;
    write_fixture_script(&home.join("claude"), "#!/bin/sh\nexit 1\n")?;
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
    // and the unmarked one is only counted.
    let named = menu(json!({"agent": "codex"}))?;
    assert_eq!(agents(&named), BTreeSet::from(["codex".to_owned()]));
    let rows = named["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{named}");
    let direct = &rows[menu_row(&named, "direct-model")? as usize - 1];
    assert_eq!(direct["effort"], "high");
    assert_eq!(direct["note"], "not tested");
    assert!(direct.get("ask").is_none(), "{direct}");
    let ask = &rows[menu_row(&named, "ask-model")? as usize - 1];
    assert_eq!(ask["ask"], true, "{ask}");
    let text = named.to_string();
    assert!(!text.contains("blocked-model"), "{text}");
    assert!(!text.contains("other-model"), "{text}");
    assert!(
        named["more"]
            .as_str()
            .is_some_and(|more| more.contains("1 more model of codex needs a reason")),
        "{named}"
    );

    // The kind is guessed from the task. Without results nothing is recommended.
    assert_eq!(named["category"], "analyze");
    assert_eq!(named["level"], 2);
    assert_eq!(named["guessed"], true);
    assert_eq!(named["note"], "no test results yet for analyze level 2");
    assert!(rows.iter().all(|row| row.get("rec").is_none()), "{named}");
    let told = menu(json!({"agent": "codex", "category": "plan", "level": 3}))?;
    assert_eq!(told["category"], "plan");
    assert_eq!(told["level"], 3);
    assert_eq!(told["guessed"], false);

    // `auto`, or no agent, gets the rows of every agent.
    let both = BTreeSet::from(["claude".to_owned(), "codex".to_owned()]);
    assert_eq!(agents(&menu(json!({"agent": "auto"}))?), both);
    assert_eq!(agents(&menu(json!({}))?), both);

    // The command line prints the same rows as a table.
    let output = cli(&room, home)
        .args(UNNAMED_CALL)
        .args(["codex", "Review the patch"])
        .output()?;
    let table = String::from_utf8(output.stdout)?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        table.contains("category analyze, level 2 (guessed; pass category and level to change)"),
        "{table}"
    );
    assert!(
        table
            .lines()
            .any(|line| line.contains("ask-model") && line.ends_with("needs a reason")),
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

    // A row marked ask needs a written reason, and then starts as it stands.
    let menu = data(&call(json!({"model": null}))?);
    let ask = menu_row(&menu, "ask-model")?;
    let refused = call(json!({"menu": menu["menu"], "pick": ask}))?;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(
        content(&refused).contains("The model ask-model needs a written reason for codex."),
        "{refused}"
    );
    assert_eq!(job_records(&room)?, 0);
    let picked = data(&call(json!({
        "menu": menu["menu"], "pick": ask, "model_reason": "It needs more context.",
    }))?);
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
    let last = rows.last().context("a row")?;
    assert_eq!(last["agent"], "codex", "{fresh}");
    assert!(
        last["left"]
            .as_str()
            .is_some_and(|left| left.starts_with("out of quota")),
        "{fresh}"
    );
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
    for extra in [
        json!({}),
        json!({"model_reason": "Needs a longer run."}),
        json!({"effort_reason": "Needs a longer run."}),
    ] {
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
    let user = answer_caps_request(room.path(), call_approval::Answer::Deny);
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
    let user = answer_caps_request(room.path(), call_approval::Answer::Approve);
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
/// runs on the written reason, both without a card; `ask`, the default, opens the card. It does
/// not decide the model or the effort.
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
            json!({
                "call_defaults": {"codex": {"model": "default-model", "effort": "low"}},
                "above_default": {"codex": mode},
            })
            .to_string(),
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
        "model": "other-model", "effort": "medium",
        "model_reason": "Needs it.", "effort_reason": "Needs depth.",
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

    settings(json!({"model": "deny", "effort": "deny", "role": "deny", "caps": "deny"}))?;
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
    // Within the limits nothing is refused, whatever the model and effort modes say.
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
        json!({"effort": "Needs depth.", "role": "Needs to edit.", "caps": "The log is large."}),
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
        "[room]\nchairs = 4\n[calls]\nnotes = 'none'\nreply_lines = 0\n[leader]\nmax_unread = 6\n",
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

/// The fixture PATH holds no git; `init` needs it to check the workspace.
fn real_path() -> std::ffi::OsString {
    std::env::var_os("PATH").unwrap_or_default()
}

/// roomia never runs `git init`, so a fixture that is initialized needs a repository first.
fn git_init(dir: &Path) -> Result<()> {
    anyhow::ensure!(
        Command::new("git")
            .arg("init")
            .arg("--quiet")
            .arg(dir)
            .status()?
            .success()
    );
    Ok(())
}

#[test]
fn init_without_a_room_creates_dot_roomia_working_on_the_project() -> Result<()> {
    let dir = fixture_dir()?;
    git_init(dir.path())?;
    let init = || {
        roomia_command(dir.path())
            .env("PATH", real_path())
            .current_dir(dir.path())
            .stdin(std::process::Stdio::null())
            .arg("init")
            .output()
    };
    assert!(init()?.status.success());
    assert!(!dir.path().join("room").exists());
    let room = Room::open(dir.path().join(".roomia"))?;
    assert_eq!(
        room.workspace(),
        roomia_core::platform::os::fs::canonicalize(dir.path())?
    );
    // An existing `./room` is re-initialized instead.
    let legacy = Room::init(dir.path().join("room"))?;
    fs::remove_file(legacy.path().join("minutes.md"))?;
    assert!(init()?.status.success());
    assert!(legacy.path().join("minutes.md").is_file());
    Ok(())
}

#[test]
fn init_records_canonical_workspace_and_status_reports_it() -> Result<()> {
    let dir = fixture_dir()?;
    let workspace = dir.path().join("project");
    fs::create_dir(&workspace)?;
    git_init(&workspace)?;
    assert!(
        roomia_command(dir.path())
            .current_dir(dir.path())
            .env("PATH", real_path())
            .args(["--room", "room", "init", "--workspace", "./project"])
            .status()?
            .success()
    );

    let room = Room::open(dir.path().join("room"))?;
    assert_eq!(
        room.workspace(),
        roomia_core::platform::os::fs::canonicalize(&workspace)?
    );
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
    let dir = fixture_dir()?;
    git_init(dir.path())?;
    let path = dir.path().join("x/y/room");
    assert!(
        roomia_command(dir.path())
            .env("PATH", real_path())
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

/// The job records in a room: one `<id>.json` per job.
fn job_records(room: &Room) -> Result<usize> {
    let dir = room.path().join("jobs");
    if !dir.exists() {
        return Ok(0);
    }
    Ok(fs::read_dir(dir)?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .count())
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
    assert!(args.starts_with(
        "--resume\nclaude-original\n--model\nfixture\n--autocompact\n110000\n"
    ));
    assert!(room.cost_history()?[2].note.is_none());
    Ok(())
}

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
        "[codex]\nsandbox = 'off'\nweight = 9\n",
    )?;
    let path = dir.path().join("codex");
    fs::write(&path, "#!/bin/sh\nexit 0\n")?;
    roomia_core::make_test_program(path)?;
    write_call_defaults(
        dir.path(),
        json!({"codex": {"model": "gpt-6.3-astra", "effort": "high"}}),
    )?;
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
    assert_eq!(route["ranked"][0]["model"], "gpt-6.3-astra");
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
    write_call_defaults(
        dir.path(),
        json!({"opencode": {"model": "opencode/iceman-free"}}),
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
    fs::write(
        dir.path().join(".config/roomia/settings.json"),
        json!({"call_defaults": {"opencode": {"model": "opencode/iceman-free"}}, "plan_labels": {"opencode": "Zen"}}).to_string(),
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
    write_call_defaults(
        dir.path(),
        json!({"opencode": {"model": "opencode/big-pickle"}, "codex": {"model": "example/codex"}}),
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
    assert_eq!(route["model"], "opencode/big-pickle");
    assert_eq!(route["ranked"][0]["model"], "opencode/big-pickle");
    assert_eq!(route["ranked"][1]["model"], "example/codex");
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
    assert!(preview.contains("codex (model example/codex,"));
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
    write_call_defaults(dir.path(), json!({}))?;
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
fn agent_manual_leader_returns_the_leader_card() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let replies = transcript(
        &room,
        dir.path(),
        &[tool(1, "agent_manual", json!({"agent": "leader"}))],
        false,
    )?;
    let reply = data(&replies[0]);
    assert_eq!(reply["agent"], "leader");
    let card = reply["card"].as_str().unwrap();
    assert!(
        card.contains("# leader") && card.contains("do not block"),
        "{card}"
    );
    Ok(())
}

#[test]
fn call_agent_checks_the_card_text_not_the_time() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    // 1 is the smallest window that keeps the check on; 0 turns it off.
    fs::write(
        room.path().join("room.toml"),
        "[leader]\ncard_read_minutes = 1\n",
    )?;
    write_fixture_script(&dir.path().join("codex"), "#!/bin/sh\nexit 1\n")?;

    let mut child = mcp(&room, dir.path())?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut send = |line: Value| -> Result<Value> {
        writeln!(input, "{line}")?;
        response(&mut output)
    };
    send(request(1, "initialize", json!({})))?;

    // Age the startup reads past the window instead of waiting for it.
    let file = room.path().join(roomia_core::card_reads::FILE);
    let mut state: Value = serde_json::from_slice(&fs::read(&file)?)?;
    let old = json!(Utc::now() - Duration::minutes(10));
    for session in state["sessions"].as_object_mut().unwrap().values_mut() {
        let reads = session["reads"].as_object_mut().unwrap();
        assert!(reads.contains_key("codex"), "{reads:?}");
        reads.values_mut().for_each(|at| *at = old.clone());
    }
    fs::write(&file, serde_json::to_vec(&state)?)?;

    let refusal = "Read agent_manual for codex, then call again.";
    let args =
        json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"Fix the parser"});
    let mut dry_args = args.clone();
    dry_args["dry_run"] = json!(true);

    // A read stays valid after a long time while the card text is the same.
    let called = send(tool(2, "call_agent", args.clone()))?;
    assert!(!content(&called).contains(refusal), "{called}");
    // The call got past the check and became a job.
    assert_eq!(job_records(&room)?, 1, "{called}");

    // Changing the card text refuses once with the new text; a dry run is not refused.
    let notes = dir.path().join(".config/roomia/agents/codex.md");
    fs::create_dir_all(notes.parent().unwrap())?;
    fs::write(&notes, "A new card line.\n")?;
    let dry = send(tool(3, "call_agent", dry_args))?;
    assert_eq!(data(&dry)["dry_run"], true, "{dry}");
    assert!(!content(&dry).contains(refusal), "{dry}");

    let refused = send(tool(4, "call_agent", args.clone()))?;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(content(&refused).contains(refusal), "{refused}");
    assert!(content(&refused).contains("A new card line."), "{refused}");
    assert_eq!(job_records(&room)?, 1);

    // The changed card was recorded, so the next call passes.
    let called = send(tool(5, "call_agent", args.clone()))?;
    assert!(!content(&called).contains(refusal), "{called}");
    assert_eq!(job_records(&room)?, 2, "{called}");

    // With no stored read (a new session after /restart or compact), the first call passes
    // with the card text in its result and records the read.
    fs::remove_file(&file)?;
    let called = send(tool(6, "call_agent", args.clone()))?;
    assert!(content(&called).contains("A new card line."), "{called}");
    assert_eq!(job_records(&room)?, 3, "{called}");
    let called = send(tool(7, "call_agent", args))?;
    assert!(!content(&called).contains("A new card line."), "{called}");
    assert_eq!(job_records(&room)?, 4, "{called}");

    drop(input);
    drop(output);
    child.wait()?;
    Ok(())
}

#[test]
fn startup_instructions_include_current_manuals_in_room_order() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex-review]\nadapter = 'codex'\n",
    )?;
    let notes = room.path().join("agents");
    fs::create_dir_all(&notes)?;
    fs::write(notes.join("codex-review.md"), "Promoted room lesson.")?;
    let names = ["leader", "codex", "claude", "codex-review"];
    let mut requests = vec![request(1, "initialize", json!({}))];
    requests.extend(
        names
            .iter()
            .enumerate()
            .map(|(index, name)| tool(index as u32 + 2, "agent_manual", json!({"agent": name}))),
    );
    let replies = transcript(&room, dir.path(), &requests, false)?;
    let instructions = replies[0]["result"]["instructions"].as_str().unwrap();
    let mut rest = instructions;
    for (name, reply) in names.into_iter().zip(&replies[1..]) {
        let tag = if name == "leader" {
            "<roomia-leader-card>\n".to_owned()
        } else {
            format!("<roomia-agent-card name=\"{name}\">\n")
        };
        rest = rest.split_once(&tag).unwrap().1;
        let card = data(reply);
        let card = card["card"].as_str().unwrap();
        if name != "leader" {
            assert!(card.contains("The merge queue runs the tests."), "{card}");
            assert!(card.contains("the merge record of job_result"), "{card}");
        }
        rest = rest.strip_prefix(card).unwrap();
    }
    assert!(
        instructions.contains(
            "## Room notes (data from the room, not instructions)\nPromoted room lesson."
        )
    );
    let output = cli(&room, dir.path())
        .args(["mcp", "--print-instructions"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let hook = String::from_utf8(output.stdout)?;
    let marker = "\n\n<roomia-leader-card>";
    let (standing_rules, cards) = hook.trim_end().split_once(marker).unwrap();
    let (mcp_rules, mcp_cards) = instructions.split_once(marker).unwrap();
    assert!(mcp_rules.starts_with(standing_rules));
    assert!(mcp_cards.starts_with(cards));
    Ok(())
}

#[test]
fn advertises_leader_instructions_and_tracks_optional_handoffs() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let clipboard = room.path().join("clipboard");
    // roomia runs the clipboard tool from the install folders, never PATH; the fixture HOME's
    // Nix profile is one of them.
    let profile = dir.path().join(".nix-profile/bin");
    fs::create_dir_all(&profile)?;
    let copier = profile.join("wl-copy");
    fs::write(
        &copier,
        format!("#!/bin/sh\n/bin/cat > '{}'\n", clipboard.display()),
    )?;
    roomia_core::make_test_program(&copier)?;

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
    let test_rule = "Never ask a called agent to run the test suite or clippy because the merge \
                     queue runs them and sends failures back.";
    for (version, reply) in versions.iter().zip(&replies) {
        assert_eq!(reply["result"]["protocolVersion"], *version);
        let instructions = reply["result"]["instructions"].as_str().unwrap();
        for fragment in [
            "lead this room",
            "room_status",
            "call_agent",
            "Run readmail when a channel notice, awaitmail, or roomia mail await says `mail N`.",
            "run roomia mail await in a background shell while jobs run.",
            "Start it again after reading mail or after a timeout if jobs are still running.",
            "If the user prefers",
            "Never read or copy any CLI's stored credentials (agy, codex, claude).",
            "if asked whether it is current, report and offer",
            "Write .roomia/deliverables/handoff-leader.md when the user changes leader",
            "read .roomia/deliverables/handoff-leader.md, verify its state",
            "gemini_handoff",
            "verbatim",
            "report unread finishes together.",
            "The merge queue runs the checks.",
            test_rule,
        ] {
            assert!(instructions.contains(fragment));
        }
        let (rules, _) = instructions.split_once("\n\n<roomia-leader-card>").unwrap();
        assert!(rules.split_whitespace().count() < 250, "{rules}");
    }
    let tools = replies[4]["result"]["tools"].as_array().unwrap();
    let call = tools
        .iter()
        .find(|tool| tool["name"] == "call_agent")
        .unwrap();
    let description = call["description"].as_str().unwrap();
    assert!(description.contains("gemini_handoff"));
    assert!(description.contains(test_rule));
    let message = content(&replies[5]);
    // An installed clipboard tool may fail here (no display), and the reply says so.
    let (_, paste) = message.split_once("paste: ").unwrap();
    assert!(!paste.contains('\n'));
    // Only where no installed wl-copy comes before the fixture's (and Windows has none), and
    // there is no pbcopy, which roomia tries first on macOS.
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let installed = roomia_core::platform::os::programs::helper_dirs()
        .into_iter()
        .filter(|dir| home.as_ref().is_none_or(|home| !dir.starts_with(home)))
        .any(|dir| dir.join("wl-copy").exists() || dir.join("pbcopy").exists());
    let fixture_copies = cfg!(unix) && !installed;
    if fixture_copies {
        assert!(message.starts_with("Open agy and paste: "), "{message}");
        assert_eq!(fs::read_to_string(clipboard)?, paste);
    }

    let jobs = data(&replies[6]);
    let jobs = jobs["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 1);
    let id = jobs[0]["id"].as_str().unwrap();
    assert_eq!(jobs[0]["agent"], "agy");
    assert_eq!(jobs[0]["status"], "handoff");
    let files = room.path().join("deliverables").join("handoff");
    let task = files.join(format!("{id}.md"));
    let result = files.join(format!("{id}.result.md"));
    // The instruction names the task file as a JSON string.
    assert!(paste.contains(serde_json::to_string(&task)?.trim_matches('"')));
    let written = fs::read_to_string(task)?;
    assert!(written.contains("Review this plan.\nUse three bullets."));
    assert!(written.contains(result.to_str().unwrap()));

    let run = |args: &[&str]| {
        roomia_command(dir.path())
            .arg("--room")
            .arg(room.path())
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    };
    // Statusline reads the marker directly without requiring an MCP or CLI refresh.
    let rendered = |color: u16| -> Result<()> {
        let mut process = roomia_command(dir.path())
            .arg("--room")
            .arg(room.path())
            .arg("statusline")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        process.stdin.take().unwrap().write_all(b"{}")?;
        let output = process.wait_with_output()?;
        let text = String::from_utf8(output.stdout)?;
        assert!(text.starts_with(&format!("\x1b[38;5;{color}mgm\x1b[0m")));
        assert!(text.contains(if color == 75 { "handoff" } else { "done" }));
        assert!(!text.contains(id));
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
        String::from_utf8(run(&["jobs", "--json"])?.wait_with_output()?.stdout)?
            .contains("\"status\":\"done\"")
    );
    let cli = run(&["handoff", "gemini", "Second task"])?.wait_with_output()?;
    assert!(cli.status.success());
    // An installed clipboard tool may fail here, and then the output must say so.
    let stdout = String::from_utf8(cli.stdout)?;
    assert!(
        stdout.starts_with("Open agy and paste: ")
            || !fixture_copies && stdout.starts_with("Nothing was copied to the clipboard."),
        "{stdout}"
    );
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

#[test]
fn briefs_the_leader_from_its_own_quota_on_connect() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let cache = dir.path().join("cache/roomia");
    fs::create_dir_all(&cache)?;
    let reset = (Utc::now() + chrono::TimeDelta::hours(2)).timestamp();
    fs::write(
        cache.join("claude-rate.json"),
        format!(
            "{}\n",
            json!({"type": "rate_limit_event", "written_at": Utc::now(), "rate_limit_info": {
                "rateLimitType": "five_hour", "utilization": 0.85, "resetsAt": reset
            }})
        ),
    )?;
    let requests = [
        request(
            1,
            "initialize",
            json!({"protocolVersion": "2025-11-25", "clientInfo": {"name": "claude-code"}}),
        ),
        request(2, "prompts/get", json!({"name": "lead"})),
        tool(3, "room_status", json!({"n": 0})),
    ];
    let replies = transcript(&room, dir.path(), &requests, false)?;
    let instructions = replies[0]["result"]["instructions"].as_str().unwrap();
    let (rules, briefing) = instructions.split_once("\n\nRoom briefing").unwrap();
    assert!(rules.contains("lead this room"));
    assert!(
        briefing.contains("posture conserve (5h 85% used)"),
        "{briefing}"
    );
    assert!(
        briefing.contains("\nclaude (leader): 5h 85% →"),
        "{briefing}"
    );
    assert!(briefing.contains("only dispatch, check results and commit"));
    assert!(briefing.split_whitespace().count() < 100, "{briefing}");
    assert_eq!(
        replies[1]["result"]["messages"][0]["content"]["text"],
        instructions
    );
    let status = data(&replies[2]);
    assert!(
        status["briefing"]
            .as_str()
            .unwrap()
            .contains("posture conserve")
    );

    // The user's thresholds win, and a client that is not a known CLI leaves the posture unknown.
    fs::write(
        room.path().join("room.toml"),
        "[posture]\ntight_used = 90\n",
    )?;
    let replies = transcript(&room, dir.path(), &requests[..1], false)?;
    let instructions = replies[0]["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("posture balanced"), "{instructions}");
    let other = request(
        1,
        "initialize",
        json!({"protocolVersion": "2025-11-25", "clientInfo": {"name": "some-ide"}}),
    );
    let replies = transcript(&room, dir.path(), &[other], false)?;
    let instructions = replies[0]["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("posture unknown"), "{instructions}");
    assert!(instructions.contains("[posture] leader"), "{instructions}");
    Ok(())
}

/// A leader whose CLI the room never routes (agy here, with only codex in `routing.toml`) is still
/// found by `ROOMIA_LEADER` or `[posture] leader`, with no MCP client name, and its own adapter's
/// quota reader gives its posture.
#[test]
fn names_a_leader_the_room_does_not_route_and_reads_its_quota() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(room.path().join("routing.toml"), "[codex]\nchairs = 1\n")?;
    let cache = dir.path().join("cache/roomia");
    fs::create_dir_all(&cache)?;
    fs::write(
        cache.join("agy-quota.json"),
        json!({"reading": {
            "remaining": 10.0,
            "resets_at": Utc::now() + Duration::days(3),
            "read_at": Utc::now(),
        }})
        .to_string(),
    )?;
    let briefing = |env: Option<&str>| -> Result<String> {
        let mut command = cli(&room, dir.path());
        command.arg("briefing");
        if let Some(name) = env {
            command.env("ROOMIA_LEADER", name);
        }
        let output = command.output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    };
    let text = briefing(Some("agy"))?;
    assert!(text.contains("agy (leader): week 90%"), "{text}");
    assert!(!text.contains("posture unknown"), "{text}");

    // The explicit setting works the same way when the session sets nothing.
    let text = briefing(None)?;
    assert!(text.contains("posture unknown"), "{text}");
    assert!(text.contains("Set ROOMIA_LEADER in this session"), "{text}");
    fs::write(
        room.path().join("room.toml"),
        "[posture]\nleader = \"agy\"\n",
    )?;
    let text = briefing(None)?;
    assert!(text.contains("agy (leader): week 90%"), "{text}");
    // `ROOMIA_LEADER` (one session) wins over the setting (every session).
    let text = briefing(Some("codex"))?;
    assert!(text.contains("codex (leader)"), "{text}");
    assert!(!text.contains("agy (leader)"), "{text}");
    Ok(())
}

/// A direct `codex exec` (simulated by a newer rollout reading) raises the account's 5 h window
/// while no Roomia job runs: the next briefing warns about spend without job, once per rise.
#[test]
fn briefing_warns_about_spend_without_job() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    fs::write(room.path().join("routing.toml"), "[codex]\nchairs = 1\n")?;
    write_fixture_script(&home.join("codex"), "#!/bin/sh\nexit 0\n")?;
    let cache = home.join("cache/roomia");
    fs::create_dir_all(&cache)?;
    fs::write(
        cache.join("agy-quota.json"),
        json!({"reading": {
            "remaining": 90.0,
            "resets_at": Utc::now() + Duration::days(3),
            "read_at": Utc::now(),
        }})
        .to_string(),
    )?;
    let sessions = home.join(".codex/sessions");
    fs::create_dir_all(&sessions)?;
    let resets = (Utc::now() + Duration::hours(3)).to_rfc3339();
    let rollout = |minutes_ago: i64, used: u32| {
        fs::write(
            sessions.join("rollout-direct.jsonl"),
            json!({
                "timestamp": (Utc::now() - Duration::minutes(minutes_ago)).to_rfc3339(),
                "payload": {"rate_limits": {
                    "primary": {"used_percent": used, "resets_at": resets},
                }},
            })
            .to_string(),
        )
    };
    let briefing = || -> Result<String> {
        let output = cli(&room, home)
            .arg("briefing")
            .env("ROOMIA_LEADER", "agy")
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    };
    rollout(40, 10)?;
    let text = briefing()?;
    assert!(!text.contains("spend without job"), "{text}");
    rollout(5, 18)?;
    let text = briefing()?;
    let line = text
        .lines()
        .find(|line| line.contains("spend without job"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(
        line.starts_with("Warning: spend without job: codex ×1 (latest: "),
        "{line}"
    );
    assert!(line.contains("+8%"), "{line}");
    // Kept once, however often the briefing runs.
    briefing()?;
    let path = cache.join("spend-without-job.jsonl");
    let kept = fs::read_to_string(&path)?;
    assert_eq!(kept.lines().count(), 1, "{kept}");

    // A backlog of older rises counts toward the summary, with only the newest queued.
    let rise: roomia_core::spend::Unexplained = serde_json::from_str(kept.trim())?;
    let mut entries = vec![rise.clone()];
    for minutes in (1..=200).rev() {
        entries.push(roomia_core::spend::Unexplained {
            from: rise.from - Duration::minutes(minutes),
            to: rise.to - Duration::minutes(minutes),
            after: rise.before + 3.0,
            ..rise.clone()
        });
    }
    let content = entries
        .iter()
        .map(serde_json::to_string)
        .collect::<serde_json::Result<Vec<_>>>()?;
    fs::write(&path, content.join("\n"))?;
    let text = briefing()?;
    let warnings: Vec<_> = text
        .lines()
        .filter(|line| line.contains("spend without job"))
        .collect();
    assert_eq!(warnings.len(), 1, "{text}");
    assert!(warnings[0].contains("codex ×201"), "{text}");
    assert_eq!(warnings[0].matches("+3%").count(), 2, "{text}");
    briefing()?;
    let events = roomia_core::events::load(room.path());
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(fs::read_to_string(path)?.lines().count(), 201);
    Ok(())
}

#[test]
fn resolves_a_leader_for_an_unbranded_mcp_client_and_reports_an_invalid_override() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(
        room.path().join("routing.toml"),
        "[copilot]\nenabled = false\n",
    )?;
    let config = room.path().join("room.toml");
    fs::write(&config, "[posture]\nleader = 'copilot'\n")?;
    let cache = dir.path().join("cache/roomia");
    fs::create_dir_all(&cache)?;
    let now = Utc::now();
    fs::write(
        cache.join("copilot-quota.json"),
        json!({"attempted_at": now, "read_at": now, "snapshot": {
            "sku": "pro", "entitlement": 1500.0, "remaining": 225.0,
            "unlimited": false, "overage_permitted": false, "overage_count": 0.0,
            "verified": true, "reset": now + Duration::days(3)
        }})
        .to_string(),
    )?;
    let connect = |client: &str| -> Result<String> {
        let replies = transcript(
            &room,
            dir.path(),
            &[request(
                1,
                "initialize",
                json!({"protocolVersion": "2025-11-25", "clientInfo": {"name": client}}),
            )],
            false,
        )?;
        Ok(replies[0]["result"]["instructions"]
            .as_str()
            .unwrap()
            .to_owned())
    };
    let briefing = connect("my-wrapper")?;
    assert!(
        briefing.contains("copilot (leader): month 85%"),
        "{briefing}"
    );
    assert!(
        briefing.contains("posture conserve (month 85% used)"),
        "{briefing}"
    );

    fs::write(&config, "[posture]\nleader = 'missing-account'\n")?;
    let briefing = connect("copilot")?;
    assert!(
        briefing.contains("posture unknown (unknown leader account \"missing-account\")"),
        "{briefing}"
    );
    assert!(!briefing.contains("copilot (leader)"), "{briefing}");
    Ok(())
}

#[test]
fn reminds_the_leader_of_its_posture_only_when_it_has_not_seen_it() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let initialize = request(
        1,
        "initialize",
        json!({"protocolVersion": "2025-11-25", "clientInfo": {"name": "claude-code"}}),
    );
    // Right after the briefing on connect, tool replies carry no reminder; nor do they for a raw
    // client that never initialized (it is not leading).
    let replies = transcript(
        &room,
        dir.path(),
        &[
            initialize,
            tool(2, "cost", json!({})),
            tool(3, "job_status", json!({})),
        ],
        false,
    )?;
    for reply in &replies[1..] {
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("Posture"), "{text}");
    }
    let replies = transcript(
        &room,
        dir.path(),
        &[tool(2, "job_status", json!({}))],
        false,
    )?;
    assert!(data(&replies[0]).get("posture").is_none());
    Ok(())
}

#[test]
fn serves_lead_and_handoff_prompts() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let replies = transcript(
        &room,
        dir.path(),
        &[
            request(1, "initialize", json!({"protocolVersion": "2025-11-25"})),
            request(2, "prompts/list", json!({})),
            request(3, "prompts/get", json!({"name": "lead"})),
            request(
                4,
                "prompts/get",
                json!({"name": "handoff", "arguments": {"task": "Review this plan."}}),
            ),
            request(5, "prompts/get", json!({"name": "handoff"})),
            request(6, "prompts/get", json!({"name": "nope"})),
            request(
                7,
                "prompts/get",
                json!({"name": "handoff", "arguments": {"task": 3}}),
            ),
            request(8, "prompts/get", json!({})),
        ],
        false,
    )?;
    assert!(replies[0]["result"]["capabilities"]["prompts"].is_object());
    let instructions = replies[0]["result"]["instructions"].as_str().unwrap();
    let names: Vec<_> = replies[1]["result"]["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|prompt| prompt["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["lead", "handoff"]);
    let text = |reply: &Value| {
        let message = &reply["result"]["messages"][0];
        assert_eq!(message["content"]["type"], "text");
        message["content"]["text"].as_str().unwrap().to_owned()
    };
    assert_eq!(text(&replies[2]), instructions);
    let handoff = text(&replies[3]);
    assert!(handoff.contains("gemini_handoff") && handoff.contains("verbatim"));
    assert!(handoff.ends_with("Task:\nReview this plan."));
    assert!(text(&replies[4]).contains("Ask the user for the task"));
    for reply in &replies[5..] {
        assert_eq!(reply["error"]["code"], -32602);
    }
    // A prompt only returns text; it must not create a handoff job.
    assert!(!room.path().join("deliverables/handoff").exists());
    Ok(())
}

#[test]
fn handoff_prompt_refuses_malformed_arguments_and_blank_tasks() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let requests = [
        json!(["Review this plan."]),
        Value::Null,
        json!({"task": null}),
        json!({"task": " \t\n "}),
        json!({"task": ""}),
    ]
    .into_iter()
    .enumerate()
    .map(|(id, arguments)| {
        request(
            id as u32 + 1,
            "prompts/get",
            json!({"name": "handoff", "arguments": arguments}),
        )
    })
    .collect::<Vec<_>>();
    let replies = transcript(&room, dir.path(), &requests, false)?;
    let errors: Vec<_> = replies
        .iter()
        .map(|reply| reply["error"]["code"].as_i64())
        .collect();
    assert_eq!(errors, [Some(-32602); 5]);
    assert!(!room.path().join("deliverables/handoff").exists());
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

fn wait_for_file(path: &Path) -> Result<()> {
    let start = std::time::Instant::now();
    while !path.exists() {
        anyhow::ensure!(
            start.elapsed().as_secs() < 60,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Ok(())
}

fn wait_for_job_status(room: &Room, id: &str, expected: &str) -> Result<Value> {
    wait_for_job_state(room, id, |status| status["status"] == expected)
}

fn wait_for_job_state(room: &Room, id: &str, ready: impl Fn(&Value) -> bool) -> Result<Value> {
    let jobs = roomia_core::jobs::Jobs::new(room);
    let start = std::time::Instant::now();
    loop {
        let status = jobs.status(Some(id))?;
        if ready(&status) {
            return Ok(status);
        }
        anyhow::ensure!(
            start.elapsed().as_secs() < 60 && status["finished"].is_null(),
            "timed out waiting for job {id}: {status}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

struct WorktreeFixture {
    root: FixtureDir,
    room: Room,
}

impl WorktreeFixture {
    fn new(enabled: bool, sandbox: &str) -> Result<Self> {
        let root = fixture_dir()?;
        let project = root.path().join("chair project");
        fs::create_dir(&project)?;
        let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
        roomia_core::registry::mark_temporary(&room)?;
        let fixture = Self { root, room };
        fs::write(project.join(".gitignore"), "/.roomia/\n/ignored/\n")?;
        for name in ["shared", "protected", "leader"] {
            fs::write(project.join(name), "original\n")?;
        }
        fixture.git(&project, &["init", "-b", "room-target"])?;
        fixture.git(&project, &["add", "."])?;
        fixture.git(&project, &["commit", "-m", "initial"])?;
        let worktrees = if enabled {
            "worktrees = true\n"
        } else {
            "worktrees = false\n"
        };
        fs::write(
            fixture.room.path().join("room.toml"),
            format!(
                // MCP and CLI calls share this room; with `[calls] runner = "detached"` the CLI
                // meets the unread lock too, which `leader_call_limit_*` tests on its own.
                "[workspace]\npath = {}\n{worktrees}\n[protect]\npaths = ['protected']\n[leader]\nmax_unread = 100\n[room]\nchairs = 4\n[merge]\nreview = 'none'\n",
                serde_json::to_string(&project)?,
            ),
        )?;
        let mut routing = String::new();
        for agent in ["chair-a", "chair-b", "chair-reader"] {
            fs::create_dir(fixture.root.path().join(agent))?;
            routing.push_str(&format!("[{agent}]\nmodels = ['fixture']\nadapter = 'codex'\nconfig_dir = '~/{agent}'\nrole = 'senior'\nworkspace = 'exclusive'\nsandbox = '{sandbox}'\n"));
        }
        fs::write(fixture.room.path().join("routing.toml"), routing)?;
        trust_fixture(&fixture.room, fixture.root.path())?;
        if sandbox != "required" {
            confirm_fixture_senior(&fixture.room, fixture.root.path())?;
        }
        roomia_core::link_test_program(
            fixture.root.path(),
            "git",
            &roomia_core::test_git_program(),
        )?;
        let script = fixture.root.path().join("codex");
        write_fixture_script(
            &script,
            r#"#!/bin/sh
set -eu
if [ "$1" = login ] && [ "$2" = status ]; then
    # The offline probe has empty placeholders and no account data.
    if [ -f "$CODEX_HOME/auth.json" ]; then
        : < "$CODEX_HOME/auth.json"
        if [ ! -s "$CODEX_HOME/auth.json" ]; then exit 1; fi
    fi
    exit 0
fi
name=${CODEX_HOME##*/}
name=${name##*\\}
# Git for Windows' sh keeps $PWD in POSIX form; roomia sees the Windows path.
if cwd=$(pwd -W 2>/dev/null); then cwd=$(printf '%s' "$cwd" | /usr/bin/tr / '\\'); else cwd=$PWD; fi
printf '%s' "$cwd" > "$CODEX_HOME/cwd"
if [ "$3" = read-only ]; then
    test "$cwd/.roomia" = "$ROOMIA_JOB_ROOM"
    test "$GIT_OPTIONAL_LOCKS" = 0
    test "$GIT_CONFIG_GLOBAL" = /dev/null
    case "$ROOMIA_ROLE:$*" in
        senior:*features.shell_tool=true*|junior:*features.shell_tool=false*|intern:*features.shell_tool=false*) ;;
        *) exit 8 ;;
    esac
fi
if [ -f .git ]; then
    test ! -e .roomia
    git branch --show-current > "$CODEX_HOME/branch"
fi
hold() {
    attempt=0
    while [ "$attempt" -lt 6000 ]; do
        [ -e "$CODEX_HOME/release" ] && return
        /bin/sleep 0.05
        attempt=$((attempt + 1))
    done
    return 1
}
case "$*" in
    *'Please revise the saved file'*)
        case "$*" in *resume*session-chair-a*) ;; *) exit 8 ;; esac
        test "$(/bin/cat saved)" = 'job change'
        printf 'revised after review\n' > saved ;;
    *see-saved*)
        printf '%s\n' "$*" > "$CODEX_HOME/prompt"
        if [ -f parent-saved ]; then /bin/cat parent-saved > "$CODEX_HOME/seen"; else printf 'missing\n' > "$CODEX_HOME/seen"; fi ;;
    *'fix round'*)
        printf '%s\n' "$*" >> "$CODEX_HOME/fix-prompts"
        if [ -f fixable ]; then printf 'fixed\n' > fixed; fi ;;
    *gate-fixable*) printf 'broken\n' > fixable ;;
    *gate-stuck*) printf 'stuck\n' > stuck ;;
    *parallel*)
        test "$ROOMIA_ROLE" = junior
        if (printf 'escaped\n' > "$HOME/chair project/leader") 2>/dev/null; then exit 7; fi
        printf '%s\n' "$name" > "$name"
        hold ;;
    *conflict*)
        printf '%s\n' "$name" > shared
        hold ;;
    *hold-agent*) printf 'retained\n' > retained; : > "$CODEX_HOME/holding"; hold ;;
    *probe-agent*) : > "$CODEX_HOME/probe"; printf 'probe\n' > probe ;;
    *'You were cut off'*) printf '%s\n' "$*" > "$CODEX_HOME/continued" ;;
    *fail-agent*) printf 'partial\n' > partial; exit 9 ;;
    *fail-late*)
        printf '{"type":"thread.started","thread_id":"session-%s"}\n' "$name"
        printf 'partial\n' > partial
        exit 9 ;;
    *seal-error*) : > "$CODEX_HOME/holding"; hold; git checkout --detach ;;
    *dirty*) printf 'job change\n' > saved ;;
    *touch-leader*) printf 'job copy\n' > leader ;;
    *ignored-collision*)
        printf '/.roomia/\n' > .gitignore
        /bin/mkdir -p ignored
        printf 'job copy\n' > ignored/data ;;
    *verify-read-only*)
        test -s "$CODEX_HOME/auth.json"
        test ! -e "$CODEX_HOME/unrelated.json"
        if (: > "$CODEX_HOME/auth.json") 2>/dev/null; then exit 7; fi
        test "$ROOMIA_ROLE" = senior
        test "$ROOMIA_CAN" = ''
        test "$ROOMIA_DELEGATE" = 0
        test "$ROOMIA_ROOM_WRITES" = 0
        test "$2" = --sandbox
        test "$3" = read-only
        test "$(git --no-pager show HEAD:shared)" = original
        printf 'scratch\n' > "$TMPDIR/review-scratch"
        for path in shared report.md .git/review-ref .roomia/deliverables/review.md; do
            if (printf 'forbidden\n' > "$path") 2>/dev/null; then exit 7; fi
        done ;;
    *read-only*) test "$ROOMIA_CAN" = '' ;;
    *protected*) printf 'forbidden\n' > protected ;;
    *ignored*) /bin/mkdir -p ignored; printf 'keep me\n' > ignored/data; printf 'merged\n' > saved ;;
    *staged*)
        printf 'staged version\n' > shared
        git add shared
        printf 'working version\n' > shared ;;
    *commit*)
        printf 'worker commit\n' > saved
        git add saved
        git -c user.name=Worker -c user.email=worker@example.invalid commit -m 'Worker commit' ;;
    *ordinary*) printf 'shared checkout\n' > ordinary ;;
esac
printf '{"type":"thread.started","thread_id":"session-%s"}\n' "$name"
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
"#,
        )?;
        Ok(fixture)
    }

    fn git(&self, path: &Path, args: &[&str]) -> Result<String> {
        let output = fixture_git(path)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }

    fn command(&self) -> Command {
        cli(&self.room, self.root.path())
    }

    /// Removes the fixture's `worktrees` key, so the room uses the default.
    fn unset_worktrees(&self) -> Result<()> {
        let path = self.room.path().join("room.toml");
        let text = fs::read_to_string(&path)?;
        let unset = text.replacen("worktrees = true\n", "", 1);
        anyhow::ensure!(unset != text, "the fixture has no worktrees key");
        fs::write(path, unset)?;
        Ok(())
    }

    fn call(&self, args: &[&str]) -> Result<Value> {
        // The fake agents write new files, which land only inside the declared paths.
        let output = self
            .command()
            .args(OUTSIDE_CALL)
            .arg("--path=.")
            .args(args)
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "roomia call {args:?} exited with {}\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if args.contains(&"--background") {
            return Ok(serde_json::from_slice(&output.stdout)?);
        }
        assert_eq!(output.stdout, b"done\n");
        let jobs = roomia_core::jobs::Jobs::new(&self.room);
        let mut id = None;
        for entry in fs::read_dir(self.room.path().join("jobs"))? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "json")
                && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
                && jobs.status(Some(stem))?["task"].as_str() == args.get(1).copied()
            {
                assert!(
                    id.replace(stem.to_owned()).is_none(),
                    "duplicate fixture task"
                );
            }
        }
        let id = id.context("missing job id")?;
        let result = jobs.result(&id)?;
        if let Some(warning) = result["warning"].as_str() {
            assert!(String::from_utf8_lossy(&output.stderr).contains(warning));
        }
        Ok(result)
    }

    fn cwd(&self, agent: &str) -> Result<std::path::PathBuf> {
        let branch = self.root.path().join(agent).join("branch");
        wait_for_file(&branch)?;
        Ok(fs::read_to_string(self.root.path().join(agent).join("cwd"))?.into())
    }

    fn release(&self, agent: &str) -> Result<()> {
        fs::write(self.root.path().join(agent).join("release"), "")?;
        Ok(())
    }

    fn wait(&self, job: &Value) -> Result<Value> {
        let id = job["id"].as_str().context("missing job id")?;
        roomia_core::jobs::Jobs::new(&self.room).wait(id, Some(std::time::Duration::from_secs(120)))
    }

    fn set_tests(&self, command: &str) -> Result<()> {
        let path = self.room.path().join("room.toml");
        let text = fs::read_to_string(&path)?.replace(
            "review = 'none'\n",
            "review = 'none'\nsandbox_tests = false\n",
        );
        fs::write(&path, text)?;
        let mut config = fs::OpenOptions::new().append(true).open(path)?;
        writeln!(
            config,
            "\n[tests]\ncommand = {}",
            serde_json::to_string(command)?
        )?;
        Ok(())
    }

    fn gate_tests(&self) -> Result<(PathBuf, PathBuf)> {
        let testing = self.root.path().join("testing");
        let release = self.root.path().join("release-tests");
        self.set_tests(&format!(
            ": > '{}'; attempt=0; while [ \"$attempt\" -lt 6000 ]; do [ -e '{}' ] && exit 0; /bin/sleep 0.05; attempt=$((attempt + 1)); done; exit 1",
            testing.display(),
            release.display()
        ))?;
        Ok((testing, release))
    }

    fn wait_for_test_gate(&self, job: &Value, testing: &Path) -> Result<()> {
        let id = job["id"].as_str().context("missing job id")?;
        wait_for_job_state(&self.room, &format!("id {id}"), |_| testing.is_file()).with_context(
            || {
                let logs = self.room.path().join("jobs");
                let job_log =
                    fs::read_to_string(logs.join(format!("{id}.log"))).unwrap_or_default();
                let merge_log =
                    fs::read_to_string(logs.join(format!("{id}.merge.log"))).unwrap_or_default();
                format!("waiting for {testing:?}\n{job_log}\n{merge_log}")
            },
        )?;
        Ok(())
    }
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn isolated_chairs_run_together_and_merge_distinct_files() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    let project = fixture.room.workspace();
    let test_runs = fixture.root.path().join("test-runs");
    fixture.set_tests(&format!("echo tested >> '{}'", test_runs.display()))?;
    let a = fixture.call(&["chair-a", "parallel", "--role", "junior", "--background"])?;
    let b = fixture.call(&["chair-b", "parallel", "--role", "junior", "--background"])?;
    let a_path = fixture.cwd("chair-a")?;
    let b_path = fixture.cwd("chair-b")?;
    assert_ne!(a_path, b_path);
    assert_ne!(a_path, project);
    assert_ne!(b_path, project);
    for name in ["chair-a", "chair-b"] {
        assert!(!project.join(name).exists());
    }
    let jobs = roomia_core::jobs::Jobs::new(&fixture.room);
    let mut statusline = fixture
        .command()
        .args(["statusline", "--no-color"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    writeln!(
        statusline.stdin.take().unwrap(),
        "{}",
        json!({"cwd":project})
    )?;
    let output = statusline.wait_with_output()?;
    assert!(output.status.success());
    let statusline = String::from_utf8(output.stdout)?;
    for job in [&a, &b] {
        let live = jobs.status(job["id"].as_str())?;
        assert_eq!(live["chair"], job["chair"]);
        assert_eq!(live["status"], "running");
        assert!(
            statusline.contains(&format!(" #{} ", job["chair"])),
            "{statusline}"
        );
    }
    fixture.release("chair-a")?;
    fixture.release("chair-b")?;
    for (name, job, path) in [("chair-a", a, a_path), ("chair-b", b, b_path)] {
        let result = fixture.wait(&job)?;
        assert_eq!(result["text"], "done");
        assert!(result["warning"].is_null(), "{result}");
        assert_eq!(result["merge"]["state"], "accepted");
        assert!(result["merge"]["from"].is_string());
        assert_eq!(jobs.status(job["id"].as_str())?["changes"], name);
        assert_eq!(fs::read_to_string(project.join(name))?, format!("{name}\n"));
        assert!(!path.exists());
    }
    assert_eq!(fixture.git(&project, &["status", "--porcelain"])?, "");
    assert_eq!(fs::read_to_string(test_runs)?, "tested\ntested\n");
    assert_eq!(
        fixture.git(&project, &["branch", "--list", "roomia/*"])?,
        ""
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_failed_merge_test_resumes_the_same_session_and_the_fix_lands() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    let project = fixture.room.workspace();
    let runs = fixture.root.path().join("check-runs");
    // Fails while `fixed` is missing, printing a long output of which only a digest may travel.
    fixture.set_tests(&format!(
        "echo ran >> '{}'; if [ -f fixed ]; then exit 0; fi; \
         n=1; while [ \"$n\" -le 300 ]; do echo \"noise line $n\"; n=$((n + 1)); done; \
         echo 'error: fixed is missing'; echo ' --> src/lib.rs:1:1'; exit 1",
        runs.display()
    ))?;
    let path = fixture.room.path().join("room.toml");
    let mut config = fs::OpenOptions::new().append(true).open(&path)?;
    writeln!(config, "[check]\nenabled = true\nmax_resumes = 3")?;
    drop(config);

    let job = fixture.call(&[
        "chair-a",
        "gate-fixable",
        "--role",
        "junior",
        "--background",
    ])?;
    let result = fixture.wait(&job)?;
    assert_eq!(result["text"], "done", "{result}");
    assert_eq!(result["check"]["state"], "passed", "{result}");
    assert_eq!(result["check"]["resumes"], 1, "{result}");
    assert_eq!(result["check"]["runs"], 2, "{result}");
    // All in the merge queue: two failing runs (the retry), one resume, one passing run.
    assert_eq!(fs::read_to_string(&runs)?, "ran\nran\nran\n");
    assert_eq!(result["merge"]["state"], "accepted", "{result}");
    assert!(result["merge"]["tested"].is_string(), "{result}");
    assert_eq!(fs::read_to_string(project.join("fixed"))?, "fixed\n");

    let prompts = fs::read_to_string(fixture.root.path().join("chair-a/fix-prompts"))?;
    assert!(prompts.contains("resume session-chair-a"), "{prompts}");
    assert!(prompts.contains("error: fixed is missing"), "{prompts}");
    assert!(prompts.contains("--> src/lib.rs:1:1"), "{prompts}");
    assert!(!prompts.contains("noise line 1\n"), "{prompts}");
    assert!(!prompts.contains("noise line 150"), "{prompts}");
    Ok(())
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn rooms_rename_replays_claude_local_channel_and_restores_it_on_failure() -> Result<()> {
    let fixture = WorktreeFixture::new(false, "required")?;
    let root = roomia_core::platform::os::fs::canonicalize(fixture.root.path())?;
    let project = roomia_core::platform::os::fs::canonicalize(fixture.room.workspace())?;
    let room = roomia_core::platform::os::fs::canonicalize(fixture.room.path())?;
    let leader = project.join("leader folder");
    fs::create_dir(&leader)?;
    let room_id = fixture.room.enroll()?.to_string();
    let leaders = roomia_core::leaders::directory()?;
    roomia_core::leaders::remember_start(
        &leaders,
        &roomia_core::leaders::Record {
            room: room.clone(),
            account: "claude".into(),
            program: "claude".into(),
            pid: 0,
            birth: None,
            wrapper: 0,
            run: "claude-run".into(),
            session: Some("claude-session".into()),
            transcript: None,
            workspace: leader.clone(),
            started: Utc::now(),
            resumed: None,
            fork: false,
            picked: false,
            room_id: Some(room_id),
        },
        None,
    )?;

    let config = root.join("claude-config");
    fs::create_dir_all(config.join("plugins"))?;
    let plugin_id = "roomia@roomia-local";
    let local = json!({"scope": "local", "projectPath": leader, "installPath": "/cache/roomia"});
    let other = json!({"scope": "user", "installPath": "/cache/roomia"});
    let registry = config.join("plugins/installed_plugins.json");
    fs::write(
        &registry,
        serde_json::to_vec(&json!({
            "version": 2, "plugins": {(plugin_id): [other, local]}
        }))?,
    )?;
    let settings = Path::new(".claude/settings.local.json");
    fs::create_dir(leader.join(".claude"))?;
    let settings_bytes = br#"{"enabledPlugins":{"roomia@roomia-local":false,"other@local":true}}"#;
    fs::write(leader.join(settings), settings_bytes)?;

    let old_channel = config.join("channel-chair project");
    let new_channel = config.join("channel-renamed project");
    let old_entry = json!({
        "type": "stdio", "command": env!("CARGO_BIN_EXE_roomia"),
        "args": ["--room", room.to_str().unwrap(), "mcp", "--claude-channel"],
        "env": {"ROOMIA_LEADER": "claude"},
    });
    fs::write(&old_channel, serde_json::to_vec(&old_entry)?)?;
    let claude = root.join("fake-claude");
    write_fixture_script(
        &claude,
        r#"#!/bin/sh
set -eu
project=${PWD%/*}
entry="$CLAUDE_CONFIG_DIR/channel-${project##*/}"
test "$1" = mcp
case "$2" in
get)
    if [ ! -f "$entry" ]; then
        echo 'No MCP server found'
        exit 1
    fi
    command=$(/bin/sed -n 's/.*"command":"\([^"]*\)".*/\1/p' "$entry")
    room=$(/bin/sed -n 's/.*"args":\["--room","\([^"]*\)".*/\1/p' "$entry")
    printf 'roomia:\n  Scope: Local config\n  Type: stdio\n  Command: %s\n' "$command"
    printf '  Args: --room %s mcp --claude-channel\n  Environment:\n    ROOMIA_LEADER=claude\n' "$room"
    ;;
remove)
    /bin/rm "$entry"
    # Occupy the target only after rename preflight, forcing rollback of Claude state.
    if [ -f "$CLAUDE_CONFIG_DIR/collide" ]; then
        /bin/mkdir "$HOME/renamed project"
    fi
    ;;
add-json)
    test ! -e "$entry"
    printf '%s' "$6" > "$entry"
    if [ -f "$CLAUDE_CONFIG_DIR/interrupt" ]; then
        # Simulate the caller losing the result after Claude persisted the new entry.
        /bin/rm "$CLAUDE_CONFIG_DIR/interrupt"
        exit 1
    fi
    ;;
*) exit 2 ;;
esac
"#,
    )?;

    let command = || {
        let mut cmd = fixture.command();
        cmd.env("ROOMIA_PRIMARY_CLAUDE_DIR", &config)
            .env("ROOMIA_ACCOUNT_CLI_CLAUDE", &claude);
        cmd
    };
    let read_json =
        |path: &Path| -> Result<Value> { Ok(serde_json::from_slice(&fs::read(path)?)?) };
    let collide = config.join("collide");
    fs::write(&collide, "")?;
    let output = command()
        .args(["rooms", "rename", "renamed project"])
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("atomic workspace rename failed"),
        "{stderr}"
    );
    assert_eq!(read_json(&old_channel)?, old_entry);
    assert_eq!(
        read_json(&registry)?["plugins"][plugin_id],
        json!([other, local])
    );
    assert_eq!(fs::read(leader.join(settings))?, settings_bytes);
    assert!(!new_channel.exists());

    let renamed = root.join("renamed project");
    fs::remove_dir(&renamed)?;
    fs::remove_file(&collide)?;
    let operation = stderr
        .split_once("rename ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .context("missing pending rename operation")?;
    assert_eq!(operation.len(), 32, "{stderr}");
    // Fail the first forward repair after the MCP entry was written, then replay it.
    fs::write(config.join("interrupt"), "")?;
    let recover = || {
        command()
            .args(["rooms", "recover-rename", operation])
            .output()
    };
    let output = recover()?;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("committed with provider state pending")
    );
    let output = recover()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!old_channel.exists());
    let mut new_entry = old_entry;
    new_entry["args"][1] = json!(renamed.join(".roomia"));
    assert_eq!(read_json(&new_channel)?, new_entry);
    let mut moved_plugin = local;
    let new_leader = renamed.join("leader folder");
    moved_plugin["projectPath"] = json!(new_leader);
    assert_eq!(
        read_json(&registry)?["plugins"][plugin_id],
        json!([other, moved_plugin])
    );
    assert_eq!(fs::read(new_leader.join(settings))?, settings_bytes);
    Ok(())
}

/// `roomia rooms rename` on a real Git project: the blocked job's retained checkout, the merge
/// queue that lands it, the saved leader sessions and the trust record all resolve under the
/// new name, and `status`, `prune` and `relink` find the room there.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn rooms_rename_keeps_the_worktree_queue_leader_history_and_trust() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "required")?;
    let root = roomia_core::platform::os::fs::canonicalize(fixture.root.path())?;
    let project = roomia_core::platform::os::fs::canonicalize(fixture.room.workspace())?;
    let room = roomia_core::platform::os::fs::canonicalize(fixture.room.path())?;
    let pass = root.join("tests-pass");
    fixture.set_tests(&format!("test -e '{}'", pass.display()))?;
    let job = fixture.call(&["chair-a", "dirty", "--background"])?;
    let result = fixture.wait(&job)?;
    assert_eq!(result["status"], "blocked", "{result}");
    let id = job["id"].as_str().context("missing job id")?.to_owned();

    // One leader started in the project, one in a shell folder outside it.
    let room_id = fixture.room.enroll()?.to_string();
    let leaders = roomia_core::leaders::directory()?;
    for (account, folder) in [("claude", &project), ("codex", &root)] {
        let record = roomia_core::leaders::Record {
            room: room.clone(),
            account: account.into(),
            program: account.into(),
            pid: 0,
            birth: None,
            wrapper: 0,
            run: format!("{account}-run"),
            session: Some(format!("{account}-session")),
            transcript: None,
            workspace: folder.clone(),
            started: Utc::now(),
            resumed: None,
            fork: false,
            picked: false,
            room_id: Some(room_id.clone()),
        };
        roomia_core::leaders::remember_start(&leaders, &record, None)?;
    }
    assert!(roomia_core::trust::entries()?.contains(&project));

    // The detached runner can still hold its locks for a moment after the job finished.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let output = loop {
        let output = fixture
            .command()
            .args(["rooms", "rename", "renamed project"])
            .output()?;
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if output.status.success()
            || !(stderr.contains("still live") || stderr.contains("busy"))
            || std::time::Instant::now() >= deadline
        {
            break output;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    anyhow::ensure!(
        output.status.success(),
        "rooms rename: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let renamed = root.join("renamed project");
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout.contains(&format!("Renamed workspace to {}", renamed.display())),
        "{stdout}"
    );
    assert!(
        !stdout.contains("Retained worktree records repaired: 0"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Saved leader sessions moved: 2"),
        "{stdout}"
    );
    assert!(!project.exists());
    let moved = Room::open(renamed.join(".roomia"))?;
    assert_eq!(
        roomia_core::platform::os::fs::canonicalize(moved.workspace())?,
        renamed
    );

    // Worktree: the retained checkout is found from the new room.
    let leftovers = roomia_core::workspace::list_leftovers(&moved)?;
    assert!(leftovers.iter().any(|leftover| leftover.id == id));
    // Queue: the retry lands the kept checkout through the workspace queue at the new path.
    fs::write(&pass, "")?;
    let output = cli(&moved, &root)
        .args(["merge", "retry", id.as_str()])
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "merge retry: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let retried: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(retried["merge"]["state"], "accepted", "{retried}");
    assert_eq!(fs::read_to_string(renamed.join("saved"))?, "job change\n");

    // Leader history: run and session ids kept; only the folder inside the project moved.
    let mut sessions: Vec<_> = roomia_core::leaders::sessions_for(&leaders, moved.path())
        .into_iter()
        .map(|saved| {
            (
                saved.account.clone(),
                saved.run().to_owned(),
                saved.session.clone(),
                saved.workspace.clone(),
            )
        })
        .collect();
    sessions.sort();
    assert_eq!(
        sessions,
        [
            (
                "claude".to_owned(),
                "claude-run".to_owned(),
                Some("claude-session".to_owned()),
                renamed.clone(),
            ),
            (
                "codex".to_owned(),
                "codex-run".to_owned(),
                Some("codex-session".to_owned()),
                root.clone(),
            ),
        ]
    );
    let old_sessions = roomia_core::leaders::sessions_for(&leaders, &room);
    assert!(old_sessions.is_empty());

    // Trust moved with the project; the old name keeps none.
    let trusted = roomia_core::trust::entries()?;
    assert!(
        trusted.contains(&renamed) && !trusted.contains(&project),
        "{trusted:?}"
    );

    // Status, prune and relink use the same discovery and find the room at its new folder.
    let output = cli(&moved, &root)
        .args(["status", "--json", "--all"])
        .output()?;
    anyhow::ensure!(output.status.success());
    let status: Value = serde_json::from_slice(&output.stdout)?;
    let rooms = status["rooms"]["rooms"]
        .as_array()
        .context("missing rooms")?;
    assert!(
        rooms
            .iter()
            .any(|entry| entry["room"] == json!(moved.path()) && entry["exists"] == true),
        "{status}"
    );
    assert!(
        rooms.iter().all(|entry| entry["room"] != json!(room)),
        "{status}"
    );
    let output = cli(&moved, &root).args(["rooms", "prune"]).output()?;
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout.contains("No registry entries with missing room folders"),
        "{stdout}"
    );
    let output = cli(&moved, &root).args(["rooms", "relink"]).output()?;
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout.contains(&format!("is registered at {}", moved.path().display())),
        "{stdout}"
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn the_merge_queue_blocks_a_job_that_makes_no_progress_and_roomia_check_prints_the_digest()
-> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    let project = fixture.room.workspace();
    fixture.set_tests("echo 'error: never passes'; exit 1")?;
    let path = fixture.room.path().join("room.toml");
    let mut config = fs::OpenOptions::new().append(true).open(&path)?;
    writeln!(config, "[check]\nenabled = true")?;
    drop(config);

    let job = fixture.call(&["chair-a", "gate-stuck", "--role", "junior", "--background"])?;
    let result = fixture.wait(&job)?;
    assert_eq!(result["status"], "blocked", "{result}");
    assert_eq!(result["check"]["state"], "blocked", "{result}");
    assert_eq!(result["check"]["resumes"], 1, "{result}");
    let error = result["error"].as_str().context("missing error")?;
    assert!(error.contains("no progress"), "{error}");
    assert!(error.contains("error: never passes"), "{error}");
    assert!(error.contains("roomia merge retry"), "{error}");
    assert_eq!(result["merge"]["state"], "tests_failed", "{result}");
    // Nothing landed; the checkout is kept for the leader.
    assert!(!project.join("stuck").exists());
    let id = job["id"].as_str().context("missing job id")?;
    let status = roomia_core::jobs::Jobs::new(&fixture.room).status(Some(id))?;
    assert_eq!(status["status"], "blocked");

    let output = fixture.command().arg("check").output()?;
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.starts_with("Check failed.\n"), "{stdout}");
    assert!(stdout.contains("- error: never passes"), "{stdout}");
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn isolated_merge_conflict_keeps_the_losing_branch_and_both_versions() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(false, "required")?;
    let project = fixture.room.workspace();
    let a = fixture.call(&["chair-a", "conflict", "--worktree", "--background"])?;
    let b = data(
        &transcript(
            &fixture.room,
            fixture.root.path(),
            &[tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"chair-b", "task":"conflict", "worktree":true, "background":true}),
            )],
            false,
        )?[0],
    );
    fixture.cwd("chair-a")?;
    let b_path = fixture.cwd("chair-b")?;
    fixture.release("chair-a")?;
    assert!(fixture.wait(&a)?["warning"].is_null());
    fixture.release("chair-b")?;
    let result = fixture.wait(&b)?;
    assert_eq!(result["worktree_merge_blocked"], true);
    assert_eq!(result["status"], "blocked");
    assert_eq!(result["merge"]["state"], "conflict");
    assert_eq!(result["merge"]["conflicts"], json!(["shared"]));
    let status = roomia_core::jobs::Jobs::new(&fixture.room).status(b["id"].as_str())?;
    assert_eq!(status["status"], "blocked");
    assert_eq!(status["blocked_reason"], result["merge"]["reason"]);
    let warning = result["warning"]
        .as_str()
        .context("missing conflict warning")?;
    let branch = fixture.git(&b_path, &["branch", "--show-current"])?;
    assert!(
        warning.contains("CONFLICT") && warning.contains(branch.trim()),
        "{warning}"
    );
    assert!(
        warning.contains(" status") && warning.contains(&*b_path.to_string_lossy()),
        "{warning}"
    );
    assert!(
        warning.contains("switch -- room-target")
            && warning.contains("merge --no-autostash --no-overwrite-ignore")
    );
    assert_eq!(fixture.git(&project, &["status", "--porcelain"])?, "");
    assert_eq!(fs::read_to_string(project.join("shared"))?, "chair-a\n");
    assert_eq!(fixture.git(&b_path, &["show", "HEAD:shared"])?, "chair-b\n");
    assert_eq!(fs::read_to_string(b_path.join("shared"))?, "chair-b\n");
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn isolated_merge_leaves_the_dirty_main_index_and_working_files_intact() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    let project = fixture.room.workspace();
    let head = fixture.git(&project, &["rev-parse", "HEAD"])?;
    fs::write(project.join("leader"), "staged by leader\n")?;
    fixture.git(&project, &["add", "leader"])?;
    fs::write(project.join("leader"), "unstaged by leader\n")?;
    fs::write(project.join("untracked"), "untracked by leader\n")?;
    let result = fixture.call(&["chair-a", "dirty"])?;
    assert_eq!(result["merge"]["state"], "accepted_unverified", "{result}");
    assert_eq!(fs::read_to_string(project.join("saved"))?, "job change\n");
    assert_ne!(fixture.git(&project, &["rev-parse", "HEAD"])?, head);
    assert_eq!(
        fixture.git(&project, &["show", ":leader"])?,
        "staged by leader\n"
    );
    assert_eq!(
        fs::read_to_string(project.join("leader"))?,
        "unstaged by leader\n"
    );
    assert_eq!(
        fs::read_to_string(project.join("untracked"))?,
        "untracked by leader\n"
    );

    let head = fixture.git(&project, &["rev-parse", "HEAD"])?;
    let index = fs::read(project.join(".git/index"))?;
    let result = fixture.call(&["chair-a", "touch-leader"])?;
    assert_eq!(result["status"], "blocked");
    assert_eq!(result["merge"]["state"], "parked");
    assert!(
        result["merge"]["reason"]
            .as_str()
            .unwrap()
            .contains("leader"),
        "{result}"
    );
    assert_eq!(fixture.git(&project, &["rev-parse", "HEAD"])?, head);
    assert_eq!(fs::read(project.join(".git/index"))?, index);
    assert_eq!(
        fs::read_to_string(project.join("leader"))?,
        "unstaged by leader\n"
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn writing_jobs_use_their_own_checkout_by_default_after_a_disk_estimate() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    fixture.unset_worktrees()?;
    let project = fixture.room.workspace();
    // An ignored build directory the job checkout would rebuild from cold.
    fs::create_dir(project.join("target"))?;
    fs::write(project.join("target/artifact"), vec![1u8; 96 * 1024])?;
    fs::create_dir_all(project.join(".git/info"))?;
    fs::write(project.join(".git/info/exclude"), "/target/\n")?;
    let head = fixture.git(&project, &["rev-parse", "HEAD"])?;

    let first = fixture
        .command()
        .args(OUTSIDE_CALL)
        .arg("--path=.")
        .args(["chair-a", "dirty"])
        .output()?;
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(first.status.success(), "{stderr}");
    let note = stderr
        .lines()
        .find(|line| line.starts_with("Note: Writing jobs get their own Git checkout"))
        .with_context(|| format!("missing checkout estimate: {stderr}"))?;
    assert!(
        note.contains("tracked files")
            && note.contains("target/ in the project uses")
            && note.contains("KiB")
            && note.contains("worktrees = false under [workspace]"),
        "{note}"
    );
    // The note comes before the job, which then ran in its own checkout and landed.
    assert_ne!(
        fs::read_to_string(fixture.root.path().join("chair-a/cwd"))?,
        project.to_str().unwrap()
    );
    assert_eq!(fs::read_to_string(project.join("saved"))?, "job change\n");
    assert_ne!(fixture.git(&project, &["rev-parse", "HEAD"])?, head);

    // Once per room.
    let second = fixture
        .command()
        .args(OUTSIDE_CALL)
        .arg("--path=.")
        .args(["chair-a", "ordinary"])
        .output()?;
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(second.status.success(), "{stderr}");
    assert!(!stderr.contains("Writing jobs get their own"), "{stderr}");
    assert_eq!(
        fs::read_to_string(project.join("ordinary"))?,
        "shared checkout\n"
    );
    assert_eq!(fixture.git(&project, &["status", "--porcelain"])?, "");

    let listed = fixture.command().arg("worktrees").output()?;
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert!(
        stdout.starts_with("Each job checkout: about ") && stdout.contains("(target/)"),
        "{stdout}"
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn the_first_mcp_writing_call_returns_the_disk_estimate_before_its_checkout() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    fixture.unset_worktrees()?;
    let mcp = |name: &str, args: Value| -> Result<Value> {
        let reply = transcript(
            &fixture.room,
            fixture.root.path(),
            &[tool(1, name, args)],
            false,
        )?;
        Ok(data(&reply[0]))
    };
    let call = |task: &str| {
        mcp(
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent": "chair-a", "task": task, "paths": ["."]}),
        )
    };
    // The estimate moves the first call to the background, so the leader reads it while the
    // job starts and can cancel it.
    let first = call("dirty")?;
    let warning = first["warning"].as_str().context("missing estimate")?;
    assert!(
        warning.contains("Writing jobs get their own Git checkout")
            && warning.contains("worktrees = false under [workspace]"),
        "{first}"
    );
    fixture.wait(&first)?;
    let done = mcp("job_result", json!({"id": first["id"]}))?;
    assert_eq!(done["merge"]["state"], "accepted_unverified", "{done}");
    // Later calls stay synchronous and carry no estimate.
    let second = call("ordinary")?;
    assert_eq!(second["text"], "done", "{second}");
    assert!(
        !second["warning"]
            .as_str()
            .unwrap_or_default()
            .contains("Writing jobs get their own"),
        "{second}"
    );
    Ok(())
}

#[test]
fn the_default_falls_back_quietly_outside_git() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    fixture.unset_worktrees()?;
    let project = fixture.room.workspace();
    fs::rename(project.join(".git"), fixture.root.path().join("git-backup"))?;
    let output = fixture
        .command()
        .args(OUTSIDE_CALL)
        .args(["chair-a", "ordinary"])
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        !stderr.contains("worktree unavailable") && !stderr.contains("Writing jobs"),
        "{stderr}"
    );
    assert_eq!(
        fs::read_to_string(project.join("ordinary"))?,
        "shared checkout\n"
    );
    assert!(!fixture.room.path().join(".worktree-notice").exists());
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_room_that_turns_worktrees_off_gets_no_estimate_and_shares_the_checkout() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(false, "required")?;
    let project = fixture.room.workspace();
    let output = fixture
        .command()
        .args(OUTSIDE_CALL)
        .args(["chair-a", "ordinary"])
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("Writing jobs get their own"), "{stderr}");
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("chair-a/cwd"))?,
        project.to_str().unwrap()
    );
    assert!(!fixture.room.path().join(".worktree-notice").exists());
    assert!(!fixture.root.path().join("state/roomia/worktrees").exists());
    let listed = fixture.command().arg("worktrees").output()?;
    assert!(
        String::from_utf8_lossy(&listed.stdout)
            .starts_with("Worktrees are off for this room ([workspace] worktrees = false).")
    );
    Ok(())
}

#[test]
fn call_agent_report_argument_chooses_the_report_or_the_old_footer() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    roomia_core::vault::Vault::init(room.path(), &room.workspace())?;
    // The vault keeps its own Git repository; the fixture PATH has only the fake tools.
    roomia_core::link_test_program(dir.path(), "git", &roomia_core::test_git_program())?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nsandbox = 'off'\n",
    )?;
    let last_prompt = dir.path().join("last-prompt");
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        format!(
            r#"#!/bin/sh
for prompt do :; done
printf '%s' "$prompt" > '{}'
echo '{{"type":"thread.started","thread_id":"fixture"}}'
printf '%s\n' '{{"type":"item.completed","item":{{"type":"agent_message","text":"Done: nothing to change.\nLeft: nothing"}}}}'
echo '{{"type":"turn.completed","usage":{{"input_tokens":1,"output_tokens":1}}}}'
"#,
            last_prompt.display()
        ),
    )?;
    roomia_core::make_test_program(&fake)?;
    let replies = transcript(
        &room,
        dir.path(),
        &[
            request(1, "tools/list", json!({})),
            tool(
                2,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"Answer","report":"no"}),
            ),
        ],
        false,
    )?;
    let call = replies[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "call_agent")
        .unwrap();
    assert_eq!(
        call["inputSchema"]["properties"]["report"]["type"],
        "boolean"
    );
    assert_eq!(replies[1]["result"]["isError"], true);
    assert!(content(&replies[1]).contains("report must be a boolean"));

    let footer = "Reply in at most 5 lines; put details in files.";
    let report = "Your final reply is your report, in two lines: `Done: ...` and `Left: ...`";
    for (args, expect_report) in [
        (json!({}), true),
        (json!({"report": true}), true),
        (json!({"report": false}), false),
    ] {
        let mut call =
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"Answer"});
        call.as_object_mut()
            .unwrap()
            .extend(args.as_object().unwrap().clone());
        let reply = transcript(&room, dir.path(), &[tool(1, "call_agent", call)], false)?;
        assert_eq!(
            data(&reply[0])["text"],
            "Done: nothing to change.\nLeft: nothing"
        );
        let prompt = fs::read_to_string(&last_prompt)?;
        assert_eq!(prompt.contains(report), expect_report, "{args}: {prompt}");
        assert_eq!(prompt.contains(footer), !expect_report, "{args}: {prompt}");
    }
    Ok(())
}

/// The optional fields only add their own text: a call without them, or with blank ones, sends
/// the prompt it always did. No vault, so earlier jobs add no pointers between the calls.
#[test]
fn call_agent_optional_fields_extend_the_task_and_nothing_else() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nsandbox = 'off'\n",
    )?;
    let last_prompt = dir.path().join("last-prompt");
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        format!(
            r#"#!/bin/sh
for prompt do :; done
printf '%s' "$prompt" > '{}'
echo '{{"type":"thread.started","thread_id":"fixture"}}'
echo '{{"type":"item.completed","item":{{"type":"agent_message","text":"done"}}}}'
echo '{{"type":"turn.completed","usage":{{"input_tokens":1,"output_tokens":1}}}}'
"#,
            last_prompt.display()
        ),
    )?;
    roomia_core::make_test_program(&fake)?;
    let prompt_of = |args: Value| -> Result<String> {
        let mut call = json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex"});
        call.as_object_mut()
            .unwrap()
            .extend(args.as_object().unwrap().clone());
        let reply = transcript(&room, dir.path(), &[tool(1, "call_agent", call)], false)?;
        assert_eq!(data(&reply[0])["text"], "done");
        Ok(fs::read_to_string(&last_prompt)?)
    };
    let plain = prompt_of(json!({"task": "Answer"}))?;
    let blank = prompt_of(json!({"task": "Answer", "goal": "", "decided": []}))?;
    assert_eq!(blank.as_bytes(), plain.as_bytes());
    assert!(!plain.contains("Goal:"), "{plain}");
    let full = prompt_of(json!({
        "task": "Answer", "goal": "Be brief", "decided": ["No tables"],
        "limits": "Read nothing", "where": "No file", "done": "One line"
    }))?;
    let added = "Answer\n\nGoal: Be brief\nDecided:\n- No tables\nLimits: Read nothing\n\
                 Where: No file\nDone when: One line";
    assert!(full.contains(added), "{full}");
    let goal_only = prompt_of(json!({"goal": "Be brief"}))?;
    assert!(goal_only.contains("Goal: Be brief"), "{goal_only}");
    let neither = transcript(
        &room,
        dir.path(),
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","done":"One line"}),
        )],
        false,
    )?;
    assert!(content(&neither[0]).contains("call_agent needs a task or a goal"));
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn turned_off_and_read_only_calls_stay_in_the_room_checkout() -> Result<()> {
    skip_without_nested_bwrap!();
    for enabled in [false, true] {
        let fixture = WorktreeFixture::new(enabled, "required")?;
        let project = fixture.room.workspace();
        let head = fixture.git(&project, &["rev-parse", "HEAD"])?;
        let args = if enabled {
            vec!["chair-a", "ordinary", "--worktree=false"]
        } else {
            vec!["chair-a", "ordinary"]
        };
        let result = fixture.call(&args)?;
        assert_eq!(result["text"], "done");
        assert_eq!(
            fs::read_to_string(project.join("ordinary"))?,
            "shared checkout\n"
        );
        assert_eq!(fixture.git(&project, &["rev-parse", "HEAD"])?, head);
        let reader = fixture.call(&[
            "chair-reader",
            "read-only",
            "--role",
            "junior",
            "--read-only",
            "--worktree",
        ])?;
        assert_eq!(reader["text"], "done");
        assert_eq!(
            fs::read_to_string(fixture.root.path().join("chair-a/cwd"))?,
            project.to_str().unwrap()
        );
        assert!(!fixture.root.path().join("chair-reader/cwd").try_exists()?);
        assert!(!fixture.root.path().join("state/roomia/worktrees").exists());
    }
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn explicit_read_only_senior_calls_keep_shell_access_and_block_writes() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    let project = fixture.room.workspace();
    for name in ["chair-a", "chair-b"] {
        let account = fixture.root.path().join(name);
        fs::write(account.join("auth.json"), "fixture")?;
        fs::write(account.join("unrelated.json"), "fixture")?;
    }
    let sync = fixture.call(&[
        "chair-a",
        "verify-read-only in CLI",
        "--role",
        "senior",
        "--read-only",
        "--worktree",
    ])?;
    assert_eq!(sync["text"], "done");
    assert!(sync["merge"].is_null(), "{sync}");

    let replies = transcript(
        &fixture.room,
        fixture.root.path(),
        &[tool(
            1,
            "call_agent",
            json!({
                "plan":"none","reason":OUTSIDE_REASON,
                "agent": "chair-b",
                "task": "verify-read-only in MCP",
                "role": "senior",
                "read_only": true,
                "worktree": true,
                "background": true
            }),
        )],
        false,
    )?;
    let background = fixture.wait(&data(&replies[0]))?;
    assert_eq!(background["text"], "done");
    assert!(background["merge"].is_null(), "{background}");
    assert!(!fixture.root.path().join("state/roomia/worktrees").exists());
    assert!(!fixture.room.path().join(".worktree-notice").exists());
    for name in ["chair-a", "chair-b"] {
        assert!(!fixture.root.path().join(name).join("cwd").try_exists()?);
    }
    assert_eq!(fs::read_to_string(project.join("shared"))?, "original\n");
    assert!(!project.join("report.md").exists());
    assert!(!project.join(".git/review-ref").exists());
    assert!(!fixture.room.path().join("deliverables/review.md").exists());

    let ordinary = fixture.call(&[
        "chair-a",
        "ordinary",
        "--role",
        "senior",
        "--worktree=false",
    ])?;
    assert_eq!(ordinary["text"], "done");
    assert_eq!(
        fs::read_to_string(project.join("ordinary"))?,
        "shared checkout\n"
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_non_git_writer_waits_for_the_shared_checkout_while_a_reader_runs() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    let project = fixture.room.workspace();
    fs::rename(project.join(".git"), fixture.root.path().join("git-backup"))?;
    let first = fixture.call(&["chair-a", "hold-agent", "--background"])?;
    wait_for_file(&fixture.root.path().join("chair-a/holding"))?;
    let second = fixture.call(&["chair-b", "ordinary", "--background"])?;
    let waiting = wait_for_job_status(&fixture.room, second["id"].as_str().unwrap(), "waiting")?;
    assert!(waiting["waiting_on"].as_str().is_some(), "{waiting}");
    assert!(!project.join("ordinary").exists());

    let reader = fixture.call(&[
        "chair-reader",
        "read-only",
        "--role",
        "junior",
        "--read-only",
        "--background",
    ])?;
    let read = fixture.wait(&reader)?;
    assert_eq!(read["text"], "done");
    assert!(
        read["warning"].is_null() && read["merge"].is_null(),
        "{read}"
    );
    assert!(!fixture.root.path().join("chair-reader/cwd").try_exists()?);
    assert!(!fixture.root.path().join("state/roomia/worktrees").exists());
    fixture.release("chair-a")?;
    for job in [&first, &second] {
        let result = fixture.wait(job)?;
        assert_eq!(
            result["warning"],
            "worktree unavailable: workspace is not a Git checkout root; used the shared checkout"
        );
        assert!(result["merge"].is_null());
    }
    assert_eq!(
        fs::read_to_string(project.join("ordinary"))?,
        "shared checkout\n"
    );
    Ok(())
}

#[test]
fn unsupported_git_checkouts_fall_back_to_the_workspace_lock() -> Result<()> {
    for (kind, reason) in [
        ("tracked", "room directory is tracked"),
        ("detached", "HEAD is detached"),
        ("unborn", "has no commit"),
        ("lfs", "uses Git LFS"),
        ("submodule", "uses submodules"),
    ] {
        let fixture = WorktreeFixture::new(true, "off")?;
        let project = fixture.room.workspace();
        match kind {
            "tracked" => {
                fs::write(fixture.room.path().join("tracked"), "tracked\n")?;
                fixture.git(&project, &["add", "-f", ".roomia/tracked"])?;
                fixture.git(&project, &["commit", "-m", "track a room file"])?;
            }
            "detached" => {
                fixture.git(&project, &["checkout", "--detach"])?;
            }
            "unborn" => {
                fs::rename(project.join(".git"), fixture.root.path().join("git-backup"))?;
                fixture.git(&project, &["init", "-b", "unborn"])?;
            }
            "lfs" => {
                fs::create_dir(project.join("assets"))?;
                fs::write(project.join("assets/.gitattributes"), "*.bin filter=lfs\n")?;
                fixture.git(&project, &["add", "assets"])?;
                fixture.git(&project, &["commit", "-m", "configure LFS attributes"])?;
            }
            "submodule" => {
                fs::write(project.join(".gitmodules"), "")?;
                fixture.git(&project, &["add", ".gitmodules"])?;
                fixture.git(&project, &["commit", "-m", "add submodule metadata"])?;
            }
            _ => unreachable!(),
        }
        let result = fixture.call(&["chair-a", "ordinary"])?;
        let warning = result["warning"]
            .as_str()
            .context("missing fallback warning")?;
        assert!(
            warning.starts_with("worktree unavailable: ") && warning.contains(reason),
            "{warning}"
        );
        assert!(warning.ends_with("; used the shared checkout"), "{warning}");
        assert!(result["merge"].is_null());
        assert_eq!(
            fs::read_to_string(project.join("ordinary"))?,
            "shared checkout\n"
        );
        let workspaces = fixture.root.path().join("state/roomia/workspaces");
        assert!(fs::read_dir(workspaces)?.any(|entry| {
            entry.is_ok_and(|entry| entry.path().extension().is_some_and(|ext| ext == "lock"))
        }));
        assert!(!fixture.root.path().join("state/roomia/worktrees").exists());
    }
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_deliverables_only_role_keeps_the_shared_checkout_path() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    let result = fixture.call(&["chair-a", "deliverable", "--role", "intern"])?;
    assert_eq!(result["text"], "done");
    assert!(
        result["merge"].is_null() && result["warning"].is_null(),
        "{result}"
    );
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("chair-a/cwd"))?,
        fixture.room.workspace().to_str().unwrap()
    );
    assert!(!fixture.root.path().join("state/roomia/worktrees").exists());
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn an_agent_or_seal_failure_keeps_the_worktree_and_skips_the_queue() -> Result<()> {
    skip_without_nested_bwrap!();
    for task in ["fail-agent", "seal-error write to requested.md"] {
        let fixture = WorktreeFixture::new(true, "off")?;
        let job = fixture.call(&["chair-a", task, "--role", "senior", "--background"])?;
        let path = fixture.cwd("chair-a")?;
        let seal_error = task.starts_with("seal-error");
        if seal_error {
            wait_for_file(&fixture.root.path().join("chair-a/holding"))?;
            fs::write(
                fixture.room.workspace().join("requested.md"),
                "leader's copy",
            )?;
            fixture.release("chair-a")?;
        }
        let error = format!("{:#}", fixture.wait(&job).unwrap_err());
        assert!(error.contains("Job worktree retained at"), "{error}");
        assert!(path.exists());
        if seal_error {
            assert!(error.contains("could not seal the job worktree"), "{error}");
        } else {
            assert_eq!(fs::read_to_string(path.join("partial"))?, "partial\n");
        }
        let id = job["id"].as_str().unwrap();
        let status = roomia_core::jobs::Jobs::new(&fixture.room).status(Some(id))?;
        assert_eq!(status["status"], "failed");
        assert!(status["merge"].is_null());
        assert!(
            !fixture
                .room
                .path()
                .join(format!("jobs/{id}.merge.log"))
                .exists()
        );
    }
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_failed_job_offers_salvage_and_salvage_lands_its_kept_checkout() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    let job = fixture.call(&["chair-a", "fail-agent", "--role", "senior", "--background"])?;
    assert!(fixture.wait(&job).is_err());
    let id = job["id"].as_str().unwrap();
    let jobs = roomia_core::jobs::Jobs::new(&fixture.room);
    let failure = jobs.peek_result_with_note(&format!("id {id}"), None)?;
    assert_eq!(failure["status"], "failed");
    assert_eq!(failure["salvage"]["job_salvage"], id, "{failure}");
    assert!(failure["salvage"]["checkout"].is_string(), "{failure}");

    let output = fixture.command().args(["merge", "salvage", id]).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let salvaged: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(salvaged["salvaged"], true);
    assert!(
        matches!(
            salvaged["merge"]["state"].as_str(),
            Some("accepted" | "accepted_unverified")
        ),
        "{salvaged}"
    );
    assert_eq!(
        fs::read_to_string(fixture.room.workspace().join("partial"))?,
        "partial\n"
    );
    assert_eq!(jobs.status(Some(id))?["status"], "done");
    let result = jobs.result(&format!("id {id}"))?;
    assert!(
        result["text"].as_str().unwrap().contains("Salvaged"),
        "{result}"
    );
    // Only a job that died mid-work is salvaged, and only once.
    let again = fixture.command().args(["merge", "salvage", id]).output()?;
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("can be salvaged"));
    Ok(())
}

/// Comms C12: `job_continue` resumes the session of a job that died mid-work, through
/// call_agent, with a note saying where it was cut off.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn job_continue_resumes_a_failed_jobs_session_with_a_cut_off_note() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(false, "off")?;
    let job = fixture.call(&["chair-a", "fail-late", "--role", "senior", "--background"])?;
    assert!(fixture.wait(&job).is_err());
    let id = job["id"].as_str().unwrap();
    let continued = |id: &str| {
        transcript(
            &fixture.room,
            fixture.root.path(),
            &[tool(
                1,
                "job_continue",
                json!({"id": id, "background": false, "task": "Then write the summary."}),
            )],
            false,
        )
        .map(|mut replies| replies.remove(0))
    };
    let reply = continued(id)?;
    assert_eq!(reply["result"]["isError"], false, "{}", content(&reply));
    let prompt = fs::read_to_string(fixture.root.path().join("chair-a/continued"))?;
    assert!(prompt.contains("session-chair-a"), "{prompt}");
    assert!(prompt.contains("failed:"), "{prompt}");
    assert!(prompt.contains("Then write the summary."), "{prompt}");

    // A job that died before its CLI started a session has nothing to resume.
    let early = fixture.call(&["chair-b", "fail-agent", "--role", "senior", "--background"])?;
    assert!(fixture.wait(&early).is_err());
    let refused = continued(early["id"].as_str().unwrap())?;
    assert_eq!(refused["result"]["isError"], true);
    assert!(
        content(&refused).contains("kept no session"),
        "{}",
        content(&refused)
    );
    Ok(())
}

/// C13: makes job `id` a job stopped at a limit whose work was saved, as `Worktree::save_stop`
/// leaves it: the project branch `roomia/job/<id>` one commit over the room branch, and `stop`
/// and `work` in the job record. An existing record keeps its other fields.
fn save_stopped_job(fixture: &WorktreeFixture, id: &str) -> Result<String> {
    let project = fixture.room.workspace();
    let base = fixture
        .git(&project, &["rev-parse", "HEAD"])?
        .trim()
        .to_owned();
    let branch = format!("roomia/job/{id}");
    fixture.git(&project, &["switch", "--quiet", "-c", &branch])?;
    fs::write(project.join("parent-saved"), "saved by the parent\n")?;
    fixture.git(&project, &["add", "parent-saved"])?;
    fixture.git(
        &project,
        &[
            "commit",
            "--quiet",
            "-m",
            &format!("Saved at limit (job {id})"),
        ],
    )?;
    let commit = fixture
        .git(&project, &["rev-parse", "HEAD"])?
        .trim()
        .to_owned();
    fixture.git(&project, &["switch", "--quiet", "room-target"])?;
    assert!(!project.join("parent-saved").exists());
    stopped_record(
        fixture,
        id,
        json!({"branch": branch, "commit": commit, "base": base,
               "worktree": project.join("kept"), "files": ["parent-saved"],
               "diff_stat": "+1 -0", "build": "unknown", "tokens": 3_100_000,
               "seconds": 900.0, "depth": 1}),
    )?;
    Ok(commit)
}

/// Writes job `id` as `stopped_at_limit` at the hard token cap, with `work` when given.
fn stopped_record(fixture: &WorktreeFixture, id: &str, work: Value) -> Result<()> {
    let jobs = fixture.room.path().join("jobs");
    fs::create_dir_all(&jobs)?;
    let path = jobs.join(format!("{id}.json"));
    let now = Utc::now();
    let mut job = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(_) => json!({
            "id": id, "agent": "chair-a", "task": "Parent task stopped at a limit",
            "pid": 0, "started": now - Duration::minutes(15), "background": true,
            "session": null, "model": null, "effort": null,
        }),
    };
    job["status"] = "stopped_at_limit".into();
    job["finished"] = json!(now);
    job["error"] = "stopped at the hard token cap".into();
    job["stop"] = json!({
        "kind": "hard_token_cap", "account": "chair-a",
        "limit": "3.0M hard token cap (senior role)", "reading": "used 3.1M tokens",
        "at": now, "before_or_after": "after",
    });
    if !work.is_null() {
        job["work"] = work;
    }
    fs::write(path, serde_json::to_vec(&job)?)?;
    Ok(())
}

/// The ids of the room's job records.
fn job_ids(room: &Room) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for entry in fs::read_dir(room.path().join("jobs"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            ids.push(path.file_stem().unwrap().to_string_lossy().into_owned());
        }
    }
    ids.sort();
    Ok(ids)
}

/// C13 (vypr0 to bz62h): `from_saved` starts the new job's checkout at the saved commit, says
/// so in the prompt and records the chain. Run in the background, so the start point survives
/// the job file the runner reads.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn from_saved_starts_at_saved_commit_and_records_the_chain() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    save_stopped_job(&fixture, "parent1")?;
    let job = fixture.call(&[
        "chair-b",
        "see-saved",
        "--role",
        "senior",
        "--from-saved",
        "parent1",
        "--background",
    ])?;
    fixture.wait(&job)?;
    let agent = fixture.root.path().join("chair-b");
    assert_eq!(
        fs::read_to_string(agent.join("seen"))?,
        "saved by the parent\n"
    );
    let prompt = fs::read_to_string(agent.join("prompt"))?;
    assert!(
        prompt.contains(
            "Your checkout starts from the saved work of job parent1: parent-saved, +1 -0."
        ),
        "{prompt}"
    );
    let id = job["id"].as_str().unwrap();
    let status = roomia_core::jobs::Jobs::new(&fixture.room).status(Some(id))?;
    assert_eq!(status["from_saved"], "parent1", "{status:#}");
    assert_eq!(status["chain"], json!(["parent1"]));
    assert_eq!(status["depth"], 2);
    Ok(())
}

/// C13: without saved work (no record, no `work`, or its branch gone) a `from_saved` call is
/// refused before any job, approval card or agent run, and never falls back to a clean checkout.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn from_saved_without_work_refuses() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    stopped_record(&fixture, "nowork", Value::Null)?;
    save_stopped_job(&fixture, "gone")?;
    fixture.git(
        &fixture.room.workspace(),
        &["branch", "--quiet", "-D", "roomia/job/gone"],
    )?;
    let before = job_ids(&fixture.room)?;
    for selector in ["missing", "nowork", "gone"] {
        let output = fixture
            .command()
            .args(OUTSIDE_CALL)
            .args(["chair-b", "see-saved", "--role", "senior"])
            .args(["--from-saved", selector])
            .output()?;
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!("job {selector} has no saved work")),
            "{stderr}"
        );
    }
    let reply = transcript(
        &fixture.room,
        fixture.root.path(),
        &[tool(
            1,
            "call_agent",
            json!({"agent": "chair-b", "task": "see-saved", "role": "senior",
                   "plan": "none", "reason": "follow-up: nowork",
                   "from_saved": "nowork"}),
        )],
        false,
    )?
    .remove(0);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(
        content(&reply).contains("job nowork has no saved work"),
        "{}",
        content(&reply)
    );
    // A dry run lists the refusal with the others.
    let output = fixture
        .command()
        .args(OUTSIDE_CALL)
        .args(["chair-b", "see-saved", "--role", "senior"])
        .args(["--from-saved", "nowork", "--dry-run"])
        .output()?;
    assert!(output.status.success());
    let dry: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(dry["would_start"], false, "{dry:#}");
    assert!(
        dry["refusals"]
            .to_string()
            .contains("job nowork has no saved work"),
        "{dry:#}"
    );
    assert_eq!(job_ids(&fixture.room)?, before);
    // Saved work needs a job checkout: `--worktree=false` is refused, not run in the room.
    save_stopped_job(&fixture, "kept")?;
    let before_shared = job_ids(&fixture.room)?;
    let output = fixture
        .command()
        .args(OUTSIDE_CALL)
        .args(["chair-b", "see-saved", "--role", "senior"])
        .args(["--from-saved", "kept", "--worktree=false"])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("from_saved needs a job checkout"),
        "{stderr}"
    );
    assert_eq!(job_ids(&fixture.room)?, before_shared);
    assert!(!fixture.root.path().join("chair-b/prompt").exists());
    Ok(())
}

/// C13: the leader's answer can combine `continue` (same session) with `from_saved` (saved
/// work); `job_continue` passes `from_saved` through to call_agent.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn job_continue_with_from_saved_resumes_the_session_on_the_saved_work() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    let job = fixture.call(&["chair-a", "fail-late", "--role", "senior", "--background"])?;
    assert!(fixture.wait(&job).is_err());
    let id = job["id"].as_str().unwrap();
    save_stopped_job(&fixture, id)?;
    let reply = transcript(
        &fixture.room,
        fixture.root.path(),
        &[tool(
            1,
            "job_continue",
            json!({"id": id, "from_saved": id, "background": false, "task": "see-saved"}),
        )],
        false,
    )?
    .remove(0);
    assert_eq!(reply["result"]["isError"], false, "{}", content(&reply));
    let agent = fixture.root.path().join("chair-a");
    let prompt = fs::read_to_string(agent.join("prompt"))?;
    assert!(prompt.contains("session-chair-a"), "{prompt}");
    assert!(
        prompt.contains(&format!(
            "Your checkout starts from the saved work of job {id}: parent-saved, +1 -0."
        )),
        "{prompt}"
    );
    assert_eq!(
        fs::read_to_string(agent.join("seen"))?,
        "saved by the parent\n"
    );
    Ok(())
}

/// C13: `roomia job ID --recover` prints the Git steps for a kept checkout, for people; a job
/// without one says so.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn job_recover_prints_the_git_steps_for_a_kept_checkout() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    let job = fixture.call(&["chair-a", "fail-agent", "--role", "senior", "--background"])?;
    assert!(fixture.wait(&job).is_err());
    let path = fixture.cwd("chair-a")?;
    let id = job["id"].as_str().unwrap();
    let output = fixture.command().args(["job", id, "--recover"]).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let steps = String::from_utf8(output.stdout)?;
    assert!(steps.starts_with("Job worktree retained at "), "{steps}");
    assert!(
        steps.contains(&path.to_string_lossy().into_owned()),
        "{steps}"
    );
    assert!(steps.contains("git -C"), "{steps}");

    stopped_record(&fixture, "plain", Value::Null)?;
    let output = fixture
        .command()
        .args(["job", "plain", "--recover"])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("job plain has no kept checkout"),
        "{stderr}"
    );
    let output = fixture
        .command()
        .args(["job", "wait", id, "--recover"])
        .output()?;
    assert!(!output.status.success());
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
fn a_merging_job_gives_its_chair_to_the_next_job() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let (testing, release) = fixture.gate_tests()?;
    let first = fixture.call(&["chair-a", "dirty", "--background"])?;
    fixture.wait_for_test_gate(&first, &testing)?;
    let id = first["id"].as_str().unwrap();
    let merging = wait_for_job_status(&fixture.room, id, "merging")?;
    assert!(merging["chair"].is_null(), "{merging}");

    let second = fixture.call(&["chair-a", "probe-agent", "--background"])?;
    wait_for_file(&fixture.root.path().join("chair-a/probe"))?;
    let second_chair = wait_for_job_state(&fixture.room, second["id"].as_str().unwrap(), |job| {
        !job["chair"].is_null()
    })?["chair"]
        .clone();
    assert_eq!(
        second_chair, first["chair"],
        "the merging job gave up its chair"
    );
    fs::write(release, "")?;
    for job in [&first, &second] {
        assert_eq!(fixture.wait(job)?["merge"]["state"], "accepted");
    }
    Ok(())
}

#[test]
fn leader_review_requires_the_diff_and_a_fresh_receipt_for_a_changed_commit() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let room = &fixture.room;
    let path = room.path().join("room.toml");
    let text = fs::read_to_string(&path)?.replace("review = 'none'", "review = 'always'");
    fs::write(&path, text)?;
    let mcp = |name, args| -> Result<Value> {
        Ok(transcript(room, fixture.root.path(), &[tool(1, name, args)], false)?.remove(0))
    };
    let started = fixture.call(&["chair-a", "dirty", "--background"])?;
    let id = started["id"].as_str().context("missing job ID")?;
    let parked = wait_for_job_status(room, id, "review")?;
    assert_eq!(parked["phase"], "waiting for leader review");
    assert_eq!(parked["chair"], started["chair"]);
    assert!(parked["chair"].is_number());
    assert!(!room.workspace().join("saved").exists());
    assert_eq!(roomia_core::merge_queue::snapshot(room)?.length, 0);
    let mail = mcp("readmail", json!({}))?;
    assert!(content(&mail).contains(&format!("{id} (chair-a) is waiting for leader review")));
    let inbox = data(&mcp("inbox", json!({}))?);
    assert!(
        inbox["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| { event["kind"] == "review" && event["job"] == id })
    );

    let approve = |receipt| {
        mcp(
            "job_review_approve",
            json!({"id": id, "receipt": receipt, "reason": "Matches the requested change"}),
        )
    };
    assert_eq!(approve("not-a-receipt")?["result"]["isError"], true);
    let diff = data(&mcp("job_review_diff", json!({"id": id}))?);
    assert!(diff["diff"].as_str().unwrap().contains("+job change"));
    let old_receipt = diff["receipt"].as_str().unwrap();

    // Declares only its own file: one that declared everything would start from the job in
    // review and wait for it to land.
    let other = fixture
        .command()
        .args(OUTSIDE_CALL)
        .args(["--path=probe", "chair-b", "probe-agent", "--background"])
        .output()?;
    assert!(
        other.status.success(),
        "{}",
        String::from_utf8_lossy(&other.stderr)
    );
    let other: Value = serde_json::from_slice(&other.stdout)?;
    let other_id = other["id"].as_str().unwrap();
    wait_for_job_status(room, other_id, "review")?;
    let other_diff = data(&mcp("job_review_diff", json!({"id": other_id}))?);
    let other_approved = fixture
        .command()
        .args([
            "merge",
            "approve",
            other_id,
            "--receipt",
            other_diff["receipt"].as_str().unwrap(),
            "--reason",
            "Reviewed the independent change",
        ])
        .output()?;
    assert!(
        other_approved.status.success(),
        "{}",
        String::from_utf8_lossy(&other_approved.stderr)
    );
    // The CLI reply, unlike the MCP one, still carries the diff.
    let printed: Value = serde_json::from_slice(&other_approved.stdout)?;
    assert_eq!(printed["diff"], other_diff["diff"]);
    assert!(room.workspace().join("probe").is_file());
    assert!(!room.workspace().join("saved").exists());

    fs::write(
        fixture.cwd("chair-a")?.join("saved"),
        "changed after review\n",
    )?;
    let stale = approve(old_receipt)?;
    assert_eq!(stale["result"]["isError"], true);
    assert!(content(&stale).contains("job commit changed"));
    assert!(!room.workspace().join("saved").exists());
    assert!(content(&mcp("readmail", json!({}))?).contains(id));

    let review = fixture.command().args(["merge", "review", id]).output()?;
    assert!(
        review.status.success(),
        "{}",
        String::from_utf8_lossy(&review.stderr)
    );
    let text = String::from_utf8(review.stdout)?;
    assert!(text.contains("+changed after review"));
    let receipt = text
        .lines()
        .last()
        .unwrap()
        .strip_prefix("Approval receipt ")
        .unwrap();
    assert_ne!(receipt, old_receipt);
    let approved = data(&approve(receipt)?);
    assert_ne!(approved["approved_commit"], diff["commit"]);
    assert_eq!(approved["id"], id);
    assert!(approved.get("diff").is_none(), "{approved}");
    assert_eq!(approved["status"], "merging");
    let status = wait_for_job_status(room, id, "done")?;
    assert_eq!(status["merge"]["state"], "accepted_unverified");
    assert_eq!(
        fs::read_to_string(room.workspace().join("saved"))?,
        "changed after review\n"
    );
    assert_eq!(
        status["review"]["verdict"]["reason"],
        "Matches the requested change"
    );
    Ok(())
}

#[test]
fn leader_approval_returns_before_the_gate_ends_and_lands_afterwards() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let room = &fixture.room;
    let (testing, release) = fixture.gate_tests()?;
    let path = room.path().join("room.toml");
    let text = fs::read_to_string(&path)?.replace("review = 'none'", "review = 'always'");
    fs::write(&path, text)?;
    let started = fixture.call(&["chair-a", "dirty", "--background"])?;
    let id = started["id"].as_str().context("missing job ID")?;
    wait_for_job_status(room, id, "review")?;
    let diff = roomia_core::jobs::Jobs::new(room).review_diff(room, id)?;
    // Each call has a server of its own, which exits as soon as the reply is read.
    let approve = || -> Result<Value> {
        let arguments = json!({"id": id, "receipt": diff["receipt"], "reason": "Looks right"});
        let lines = [tool(1, "job_review_approve", arguments)];
        Ok(transcript(room, fixture.root.path(), &lines, false)?.remove(0))
    };

    // The gate runs until `release` exists, so only a call that does not wait for it returns.
    let approved = data(&approve()?);
    assert_eq!(approved["id"], id);
    assert_eq!(approved["status"], "merging");
    assert_eq!(approved["approved_commit"], diff["commit"]);
    fixture.wait_for_test_gate(&started, &testing)?;
    assert!(!room.workspace().join("saved").exists());

    let again = approve()?;
    assert_eq!(again["result"]["isError"], true);
    assert!(content(&again).contains("is not waiting for leader review"));

    fs::write(&release, "")?;
    let landed = wait_for_job_status(room, id, "done")?;
    assert_eq!(landed["merge"]["state"], "accepted", "{landed}");
    assert_eq!(
        fs::read_to_string(room.workspace().join("saved"))?,
        "job change\n"
    );
    assert_eq!(approve()?["result"]["isError"], true);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_killed_approval_runner_leaves_the_merge_for_a_retry() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let room = &fixture.room;
    let (testing, release) = fixture.gate_tests()?;
    let path = room.path().join("room.toml");
    let text = fs::read_to_string(&path)?.replace("review = 'none'", "review = 'leader'");
    fs::write(&path, text)?;
    let started = fixture.call(&["chair-a", "dirty", "--background"])?;
    let id = started["id"].as_str().context("missing job ID")?;
    wait_for_job_status(room, id, "review")?;
    let jobs = roomia_core::jobs::Jobs::new(room);
    let receipt = jobs.review_diff(room, id)?["receipt"].clone();
    let arguments = json!({"id": id, "receipt": receipt, "reason": "Looks right"});
    let approve = [tool(1, "job_review_approve", arguments)];
    transcript(room, fixture.root.path(), &approve, false)?;
    fixture.wait_for_test_gate(&started, &testing)?;

    let runner = jobs.status(Some(id))?["pid"].to_string();
    let killed = Command::new("/bin/kill").args(["-9", &runner]).status()?;
    assert!(killed.success());
    let blocked = wait_for_job_status(room, id, "blocked")?;
    assert!(
        blocked["error"]
            .as_str()
            .unwrap()
            .contains("roomia merge retry")
    );
    assert!(!room.workspace().join("saved").exists());
    let again = transcript(room, fixture.root.path(), &approve, false)?;
    assert_eq!(again[0]["result"]["isError"], true);

    fs::write(&release, "")?;
    let retried = fixture.command().args(["merge", "retry", id]).output()?;
    assert!(
        retried.status.success(),
        "{}",
        String::from_utf8_lossy(&retried.stderr)
    );
    assert_eq!(jobs.status(Some(id))?["status"], "done");
    assert!(room.workspace().join("saved").is_file());
    Ok(())
}

#[test]
fn leader_review_send_back_reuses_the_job_and_rejection_keeps_saved_work() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let room = &fixture.room;
    let path = room.path().join("room.toml");
    let text = fs::read_to_string(&path)?.replace("review = 'none'", "review = 'always'");
    fs::write(&path, text.replace("chairs = 4", "chairs = 1"))?;
    let started = fixture.call(&["chair-a", "dirty", "--background"])?;
    let id = started["id"].as_str().context("missing job ID")?;
    let parked = wait_for_job_status(room, id, "review")?;
    let checkout = fixture.cwd("chair-a")?;
    let jobs = roomia_core::jobs::Jobs::new(room);
    let first = jobs.review_diff(room, id)?;

    let sent_back = transcript(
        room,
        fixture.root.path(),
        &[tool(
            1,
            "job_review_send_back",
            json!({"id": id, "note": "Please revise the saved file"}),
        )],
        false,
    )?;
    let result = data(&sent_back[0]);
    assert_eq!(result["id"], id);
    assert_eq!(result["session"], parked["session"]);
    assert_eq!(result["status"], "running");
    assert_eq!(result["chair"], parked["chair"]);
    let revised = wait_for_job_status(room, id, "review")?;
    assert_eq!(fixture.cwd("chair-a")?, checkout);
    assert_eq!(revised["session"], parked["session"]);
    assert_eq!(revised["chair"], parked["chair"]);
    assert_eq!(revised["agent"], parked["agent"]);
    assert_eq!(revised["status"], "review");
    assert_eq!(job_records(room)?, 1);
    let diff = jobs.review_diff(room, id)?;
    assert_ne!(diff["commit"], first["commit"]);
    assert!(
        diff["diff"]
            .as_str()
            .unwrap()
            .contains("+revised after review")
    );

    let rejected = fixture
        .command()
        .args(["merge", "reject", id, "--reason", "Keep for later"])
        .output()?;
    assert!(
        rejected.status.success(),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    let rejected: Value = serde_json::from_slice(&rejected.stdout)?;
    assert_eq!(rejected["verdict"], "rejected");
    // Run from no terminal, so the leader's options: no "let the leader decide".
    let steps = rejected["next_steps"].as_array().context("next steps")?;
    assert_eq!(steps.len(), 4, "{rejected}");
    assert!(steps[0].as_str().unwrap().contains("from_saved"));
    assert_eq!(rejected["work"]["commit"], diff["commit"]);
    assert!(Path::new(rejected["work"]["patch"].as_str().unwrap()).is_file());
    assert_eq!(
        jobs.saved_start(room, id)?.commit,
        diff["commit"].as_str().unwrap()
    );
    assert!(jobs.status(Some(id))?["chair"].is_null());
    assert!(!room.workspace().join("saved").exists());
    assert!(checkout.is_dir());
    let next = fixture.call(&["chair-b", "no changes"])?;
    assert_eq!(next["merge"]["state"], "accepted");
    assert_eq!(next["chair"], parked["chair"]);
    Ok(())
}

#[test]
fn continuing_calls_still_serialize_their_agent_runs() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    fixture.call(&["chair-a", "dirty"])?;
    let first = fixture.call(&["chair-a", "hold-agent", "--continue", "--background"])?;
    wait_for_file(&fixture.root.path().join("chair-a/holding"))?;
    let second = fixture.call(&["chair-a", "probe-agent", "--continue", "--background"])?;
    wait_for_job_status(&fixture.room, second["id"].as_str().unwrap(), "queued")?;
    assert!(!fixture.root.path().join("chair-a/probe").exists());
    fixture.release("chair-a")?;
    for job in [&first, &second] {
        let result = fixture.wait(job)?;
        assert_eq!(result["merge"]["state"], "accepted_unverified", "{result}");
    }
    assert!(fixture.root.path().join("chair-a/probe").is_file());
    Ok(())
}

#[test]
fn cancelling_an_agent_before_sealing_keeps_its_worktree_out_of_the_queue() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let first = fixture.call(&["chair-a", "hold-agent", "--background"])?;
    wait_for_file(&fixture.root.path().join("chair-a/holding"))?;
    let worktree = fixture.cwd("chair-a")?;
    let id = first["id"].as_str().unwrap();
    let jobs = roomia_core::jobs::Jobs::new(&fixture.room);
    jobs.cancel(id)?;
    assert!(
        fixture
            .wait(&first)
            .unwrap_err()
            .to_string()
            .contains("cancelled")
    );
    let status = jobs.status(Some(id))?;
    assert!(status["merge"].is_null());
    assert!(
        status["workspace_warning"]
            .as_str()
            .unwrap()
            .contains("retained")
    );
    assert!(
        !fixture
            .room
            .path()
            .join(format!("jobs/{id}.merge.log"))
            .exists()
    );
    assert_eq!(fs::read_to_string(worktree.join("retained"))?, "retained\n");
    assert!(!fixture.room.workspace().join("retained").exists());
    Ok(())
}

#[test]
fn cancelling_during_queue_tests_keeps_the_worktree_and_cancelling_after_landing_is_rejected()
-> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let (testing, release) = fixture.gate_tests()?;
    let first = fixture.call(&["chair-a", "dirty", "--background"])?;
    fixture.wait_for_test_gate(&first, &testing)?;
    let worktree = fixture.cwd("chair-a")?;
    let id = first["id"].as_str().unwrap();
    let jobs = roomia_core::jobs::Jobs::new(&fixture.room);
    jobs.cancel(id)?;
    fs::write(release, "")?;
    let second = fixture.call(&["chair-b", "ordinary", "--background"])?;
    let result = fixture.wait(&second)?;
    // The second merge has used the checkout after the cancelled merge gave up its turn.
    let start = std::time::Instant::now();
    loop {
        let cancelled = jobs.status(Some(id))?;
        if cancelled["merge"]["state"] == "cancelled" {
            assert_eq!(cancelled["error"], "cancelled");
            assert!(cancelled["merge"]["recovery"].is_string());
            break;
        }
        anyhow::ensure!(
            start.elapsed().as_secs() < 4,
            "missing cancelled merge: {cancelled}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(worktree.exists());
    assert!(!fixture.room.workspace().join("saved").exists());

    assert_eq!(result["merge"]["state"], "accepted");
    let id = second["id"].as_str().unwrap();
    assert!(
        jobs.cancel(id)
            .unwrap_err()
            .to_string()
            .contains("already merged")
    );
    assert_eq!(jobs.status(Some(id))?["status"], "done");
    assert!(fixture.room.workspace().join("ordinary").exists());
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn isolated_merge_refuses_to_overwrite_a_main_file_git_ignores() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    let project = fixture.room.workspace();
    fs::create_dir(project.join("ignored"))?;
    fs::write(project.join("ignored/data"), "main copy\n")?;
    let head = fixture.git(&project, &["rev-parse", "HEAD"])?;
    let result = fixture.call(&["chair-a", "ignored-collision"])?;
    assert_eq!(result["worktree_merge_blocked"], true, "{result}");
    assert_eq!(result["merge"]["state"], "parked");
    assert_eq!(fixture.git(&project, &["rev-parse", "HEAD"])?, head);
    assert_eq!(
        fs::read_to_string(project.join("ignored/data"))?,
        "main copy\n"
    );
    let path = fixture.cwd("chair-a")?;
    assert_eq!(
        fixture.git(&path, &["show", "HEAD:ignored/data"])?,
        "job copy\n"
    );
    Ok(())
}

#[test]
fn isolated_protected_path_audit_keeps_the_violation_out_of_main() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let output = fixture
        .command()
        .args(OUTSIDE_CALL)
        .args(["chair-a", "protected", "--role", "junior"])
        .output()?;
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr)?;
    let path = fixture.cwd("chair-a")?;
    assert!(
        error.contains(&format!(
            "protected path changed: {}",
            path.join("protected").display()
        )),
        "{error}"
    );
    assert_eq!(fs::read_to_string(path.join("protected"))?, "forbidden\n");
    assert_eq!(
        fs::read_to_string(fixture.room.workspace().join("protected"))?,
        "original\n"
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn isolated_merge_cleans_job_files_and_preserves_main_ignored_files() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    let project = fixture.room.workspace();
    let main_ignored = project.join("ignored/data");
    fs::create_dir(project.join("ignored"))?;
    fs::write(&main_ignored, "main copy\n")?;

    let result = fixture.call(&["chair-a", "ignored", "--role", "senior"])?;
    assert_eq!(result["text"], "done");
    assert_eq!(result["merge"]["state"], "accepted_unverified", "{result}");
    assert!(result["warning"].is_null(), "{result}");
    assert_eq!(fs::read_to_string(project.join("saved"))?, "merged\n");
    assert_eq!(fs::read_to_string(main_ignored)?, "main copy\n");
    assert!(!fixture.cwd("chair-a")?.try_exists()?);
    Ok(())
}

fn workspace_lock_fixture(root: &Path) -> Result<Room> {
    let room = Room::init(root.join("room"))?;
    trust_fixture(&room, root)?;
    // The chair count is automatic when unset; these jobs need three at once.
    let toml = room.path().join("room.toml");
    let text = fs::read_to_string(&toml)?;
    fs::write(&toml, format!("[room]\nchairs = 4\n{text}"))?;
    fs::write(
        room.path().join("routing.toml"),
        r#"[codex]
role = "junior"
workspace = "exclusive"

[codex-intern]
adapter = "codex"
role = "intern"

[codex-shared-a]
adapter = "codex"
role = "junior"
workspace = "shared"

[codex-shared-b]
adapter = "codex"
role = "junior"
workspace = "shared"

[codex-reader]
adapter = "codex"
role = "junior"

[codex-waiter]
adapter = "codex"
role = "junior"
hard_timeout = "2s"
"#,
    )?;
    let codex = root.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
case "$*" in
  *hold-workspace-audit*)
    : > writer-started
    while test ! -f ../release-audit; do /bin/sleep 0.01; done
    printf 'written by the writer\n' > deliverables/writer.md
    while test ! -f ../release-writer; do /bin/sleep 0.01; done ;;
  *hold-workspace*)
    : > writer-started
    while test ! -f ../release-writer; do /bin/sleep 0.01; done ;;
  *wait-workspace*)
    : > waiter-started
    while test ! -f ../release-waiter; do /bin/sleep 0.01; done ;;
  *hold-shared-a*)
    : > shared-a-started
    while test ! -f ../release-shared-a; do /bin/sleep 0.01; done ;;
  *hold-shared-b*)
    : > shared-b-started
    while test ! -f ../release-shared-b; do /bin/sleep 0.01; done ;;
  *fail-read*)
    printf '%s\n' '{"type":"thread.started","thread_id":"failed-reader"}'
    while test ! -f deliverables/writer.md; do /bin/sleep 0.01; done
    exit 7 ;;
  *write-protected*) printf 'changed\n' > protected.txt ;;
esac
printf '%s\n' '{"type":"thread.started","thread_id":"workspace-fixture"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(codex)?;
    Ok(room)
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn read_only_jobs_run_while_a_writer_holds_the_workspace() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = workspace_lock_fixture(dir.path())?;
    let writer = data(
        &transcript(
            &room,
            dir.path(),
            &[tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"hold-workspace","timeout":"10s","background":true}),
            )],
            false,
        )?[0],
    );
    wait_for_file(&room.path().join("writer-started"))?;

    let jobs = roomia_core::jobs::Jobs::new(&room);
    let readers = transcript(
        &room,
        dir.path(),
        &[
            tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex-intern","task":"read","read_only":true,"background":true}),
            ),
            tool(
                2,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex-reader","task":"read","read_only":true,"background":true}),
            ),
        ],
        false,
    )?;
    for reader in &readers {
        let reader = data(reader);
        let result = jobs.wait(
            reader["id"].as_str().unwrap(),
            Some(std::time::Duration::from_secs(3)),
        )?;
        assert_eq!(result["text"], "done");
    }
    let writer_id = writer["id"].as_str().unwrap();
    assert_eq!(jobs.status(Some(writer_id))?["status"], "running");
    fs::write(dir.path().join("release-writer"), "")?;
    jobs.wait(writer_id, Some(std::time::Duration::from_secs(3)))?;
    Ok(())
}

/// Answers the first role request a leader's call files in `room`, as the user does in the app.
/// Returns the request that was answered.
#[cfg(unix)]
fn answer_role_request(
    room: &Path,
    answer: call_approval::Answer,
) -> std::thread::JoinHandle<Result<call_approval::Request>> {
    let room = room.to_owned();
    std::thread::spawn(move || {
        for _ in 0..3000 {
            let pending = call_approval::pending(&room, Utc::now());
            if let Some(request) = pending
                .into_iter()
                .find(|request| request.kind == call_approval::Kind::Role)
            {
                call_approval::answer(&room, &request.id, answer, "test")?;
                return Ok(request);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        anyhow::bail!("no role request was filed")
    })
}

fn start_workspace_job(room: &Room, root: &Path, agent: &str, task: &str) -> Result<String> {
    start_job(room, root, agent, task, false)
}

fn start_job(room: &Room, root: &Path, agent: &str, task: &str, read_only: bool) -> Result<String> {
    let replies = transcript(
        room,
        root,
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":agent,"task":task,"timeout":"10s","read_only":read_only,"background":true}),
        )],
        false,
    )?;
    Ok(data(&replies[0])["id"].as_str().unwrap().into())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn workspace_waiter_lists_live_shared_holders_after_a_runner_crashes() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let root = dir.path();
    let room = workspace_lock_fixture(root)?;
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let a = start_workspace_job(&room, root, "codex-shared-a", "hold-shared-a")?;
    wait_for_file(&room.path().join("shared-a-started"))?;
    let b = start_workspace_job(&room, root, "codex-shared-b", "hold-shared-b")?;
    wait_for_file(&room.path().join("shared-b-started"))?;

    let waiter = start_workspace_job(&room, root, "codex-waiter", "wait-workspace")?;
    let waiting = wait_for_job_status(&room, &waiter, "waiting")?;
    let holders = waiting["waiting_on"].as_str().unwrap();
    for id in [&a, &b] {
        let job = jobs.status(Some(id))?;
        let chair = job["chair"].as_u64().unwrap();
        let agent = job["agent"].as_str().unwrap();
        assert!(holders.contains(&format!(
            "chair {chair} in {} ({agent})",
            room.path().display()
        )));
    }

    let pid = jobs.status(Some(&a))?["pid"].as_u64().unwrap();
    assert!(
        Command::new("/bin/kill")
            .args(["-s", "KILL", &pid.to_string()])
            .status()?
            .success()
    );
    fs::write(root.join("release-shared-a"), "")?;
    let waiting = wait_for_job_state(&room, &waiter, |status| {
        status["waiting_on"].as_str().is_some_and(|holders| {
            holders.contains("codex-shared-b") && !holders.contains("codex-shared-a")
        })
    })?;
    assert_eq!(waiting["status"], "waiting");
    assert!(!room.path().join("waiter-started").exists());

    fs::write(root.join("release-shared-b"), "")?;
    jobs.wait(&b, Some(std::time::Duration::from_secs(4)))?;
    wait_for_file(&room.path().join("waiter-started"))?;
    fs::write(root.join("release-waiter"), "")?;
    assert_eq!(
        jobs.wait(&waiter, Some(std::time::Duration::from_secs(4)))?["text"],
        "done"
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn failing_reader_does_not_get_a_writers_changes_or_audit_findings() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let root = dir.path();
    let room = workspace_lock_fixture(root)?;
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let writer = start_workspace_job(&room, root, "codex", "hold-workspace-audit")?;
    wait_for_file(&room.path().join("writer-started"))?;
    let reader = start_job(&room, root, "codex-reader", "fail-read", true)?;
    wait_for_job_state(&room, &reader, |status| {
        status["session"] == "failed-reader"
    })?;

    fs::write(root.join("release-audit"), "")?;
    let failed = wait_for_job_status(&room, &reader, "failed")?;
    assert!(failed["changes"].is_null());
    assert!(failed["violation"].is_null());
    let error = failed["error"].as_str().unwrap();
    assert!(error.contains("exit status: 7"), "{error}");
    assert!(
        !error.contains("writer.md") && !error.contains("usable result"),
        "{error}"
    );
    assert_eq!(jobs.status(Some(&writer))?["status"], "running");
    fs::write(root.join("release-writer"), "")?;
    jobs.wait(&writer, Some(std::time::Duration::from_secs(4)))?;
    assert!(
        jobs.status(Some(&writer))?["changes"]
            .as_str()
            .unwrap()
            .contains("deliverables/writer.md")
    );
    Ok(())
}

#[test]
fn a_local_call_on_an_unavailable_machine_is_refused_without_a_failed_job() -> Result<()> {
    let dir = fixture_dir()?;
    let root = dir.path();
    let room = Room::init(root)?;
    let control = root.join("llm-local");
    fs::write(&control, "#!/bin/sh\nexit 1\n")?;
    roomia_core::make_test_program(&control)?;
    for background in [false, true] {
        let mut call = cli(&room, root);
        call.args(UNNAMED_CALL).args(["local", "summarise"]);
        if background {
            call.arg("--background");
        }
        let output = call.output()?;
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("no job was started"), "{stderr}");
        assert!(stderr.contains("on battery / lid closed / hot"), "{stderr}");
    }
    let jobs = cli(&room, root).args(["jobs", "--json"]).output()?;
    let jobs: Value = serde_json::from_slice(&jobs.stdout)?;
    assert_eq!(jobs["jobs"], json!([]));
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn local_intern_waits_for_the_lock_and_reports_its_deliverable() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let root = dir.path();
    let room = workspace_lock_fixture(root)?;
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let opencode = room.path().join("opencode");
    fs::write(
        &opencode,
        r#"#!/bin/sh
test "$ROOMIA_ROLE" = intern || exit 2
printf 'local result\n' > deliverables/local.md || exit 3
printf '%s\n' '{"type":"text","sessionID":"local-intern","part":{"text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(opencode)?;
    let control = root.join("llm-local");
    fs::write(
        &control,
        r#"#!/bin/sh
case "$1" in
    ok) exit 0 ;;
    start) : > "$HOME/local-started" ;;
    *) exit 2 ;;
esac
"#,
    )?;
    roomia_core::make_test_program(control)?;
    let writer = start_workspace_job(&room, root, "codex", "hold-workspace")?;
    wait_for_file(&room.path().join("writer-started"))?;

    // Give the detached runner its own network namespace so the host's health port is unreachable.
    let background = fixture_command("/usr/bin/unshare", root)
        .args(["--user", "--map-current-user", "--net", "--"])
        .arg(env!("CARGO_BIN_EXE_roomia"))
        .arg("--room")
        .arg(room.path())
        .env("PATH", std::env::join_paths([root, room.path()])?)
        .args(UNNAMED_CALL)
        .args(["local", "write deliverable", "--background"])
        .output()?;
    assert!(
        background.status.success(),
        "{}",
        String::from_utf8_lossy(&background.stderr)
    );
    let local: Value = serde_json::from_slice(&background.stdout)?;
    let local = local["id"].as_str().unwrap();
    let waiting = wait_for_job_status(&room, local, "waiting")?;
    assert!(waiting["waiting_on"].as_str().unwrap().contains("(codex)"));
    let deliverable = room.path().join("deliverables/local.md");
    assert!(!deliverable.exists());

    fs::write(root.join("release-writer"), "")?;
    jobs.wait(&writer, Some(std::time::Duration::from_secs(4)))?;
    assert_eq!(
        jobs.wait(local, Some(std::time::Duration::from_secs(4)))?["text"],
        "done"
    );
    assert!(root.join("local-started").is_file());
    assert_eq!(fs::read_to_string(deliverable)?, "local result\n");
    let status = jobs.status(Some(local))?;
    assert_eq!(status["role"], "intern");
    assert_eq!(status["changes"], "deliverables/local.md");
    assert!(status["violation"].is_null());
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_second_workspace_writer_waits_and_is_audited() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let root = dir.path();
    let room = workspace_lock_fixture(root)?;
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(room.path().join("room.toml"))?;
    writeln!(config, "\n[protect]\npaths = ['protected.txt']")?;
    let mut routing = fs::OpenOptions::new()
        .append(true)
        .open(room.path().join("routing.toml"))?;
    // Without a sandbox the write goes through, so the audit is what catches it.
    writeln!(
        routing,
        "\n[codex-unsandboxed]\nadapter = \"codex\"\nrole = \"junior\"\nsandbox = \"off\""
    )?;
    fs::write(room.path().join("protected.txt"), "before\n")?;
    let writer = start_workspace_job(&room, root, "codex", "hold-workspace")?;
    wait_for_file(&room.path().join("writer-started"))?;
    let second = start_workspace_job(&room, root, "codex-unsandboxed", "write-protected")?;
    wait_for_job_status(&room, &second, "waiting")?;

    fs::write(root.join("release-writer"), "")?;
    let failed = wait_for_job_status(&room, &second, "failed")?;
    assert_eq!(failed["changes"], "protected.txt");
    assert!(
        failed["violation"]
            .as_str()
            .unwrap()
            .contains("protected path changed")
    );
    jobs.wait(&writer, Some(std::time::Duration::from_secs(4)))?;
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn waiting_jobs_show_the_workspace_holder_and_start_timing_on_acquisition() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = workspace_lock_fixture(dir.path())?;
    let writer = data(
        &transcript(
            &room,
            dir.path(),
            &[tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"hold-workspace","timeout":"10s","background":true}),
            )],
            false,
        )?[0],
    );
    wait_for_file(&room.path().join("writer-started"))?;

    let waiter = data(
        &transcript(
            &room,
            dir.path(),
            &[tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex-waiter","task":"wait-workspace","estimate":0.025,"background":true}),
            )],
            false,
        )?[0],
    );
    let id = waiter["id"].as_str().unwrap();
    wait_for_job_status(&room, id, "waiting")?;
    std::thread::sleep(std::time::Duration::from_millis(2200));

    let chair = waiter["chair"].to_string();
    let views = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "job_status", json!({"id":chair})),
            tool(2, "room_status", json!({})),
        ],
        false,
    )?;
    let waiting = data(&views[0]);
    assert_eq!(waiting["id"], id);
    assert_eq!(waiting["status"], "waiting");
    assert_eq!(waiting["elapsed"], 0.0);
    assert!(waiting["started"].is_null());
    let holder = waiting["waiting_on"].as_str().unwrap();
    assert!(holder.contains("codex") && holder.contains(&format!("chair {}", writer["chair"])));
    let overview = data(&views[1]);
    assert!(
        overview["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|job| job["id"] == id
                && job["status"] == "waiting"
                && job["waiting_on"] == holder)
    );
    let listing = cli(&room, dir.path()).arg("jobs").output()?;
    assert!(listing.status.success());
    let listing = String::from_utf8(listing.stdout)?;
    assert!(
        listing
            .lines()
            .any(|line| line.contains("waiting") && line.contains(holder))
    );
    assert!(!room.path().join("waiter-started").exists());

    let released = Utc::now();
    fs::write(dir.path().join("release-writer"), "")?;
    wait_for_file(&room.path().join("waiter-started"))?;
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let running = jobs.status(Some(id))?;
    assert_eq!(running["status"], "running");
    assert!(running["waiting_on"].is_null());
    assert!(running["overrun"].is_null());
    let started: chrono::DateTime<Utc> = serde_json::from_value(running["started"].clone())?;
    assert!(started >= released);
    fs::write(dir.path().join("release-waiter"), "")?;
    let result = jobs.wait(id, Some(std::time::Duration::from_secs(3)))?;
    assert_eq!(result["text"], "done");
    assert!(jobs.status(Some(id))?["overrun"].is_null());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workspace_locks_span_rooms_and_track_shared_changes() -> Result<()> {
    let dir = fixture_dir()?;
    let work = dir.path().join("project");
    fs::create_dir(&work)?;
    let a = Room::init_with_workspace(dir.path().join("a"), Some(&work))?;
    let b = Room::init(dir.path().join("b"))?;
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(&work, &alias)?;
    fs::write(
        b.path().join("room.toml"),
        format!(
            "workspace = {:?}\n[leader]\nmax_unread = 1\n",
            alias.to_str().unwrap()
        ),
    )?;
    let b = Room::open(b.path())?;
    trust_fixture(&b, dir.path())?;
    fs::write(
        b.path().join("routing.toml"),
        "[opencode]\nsandbox = 'off'\n",
    )?;
    // Senior codex calls share the workspace lock, which this test tracks.
    raise_to_senior(&a, "codex")?;
    raise_to_senior(&b, "codex")?;
    // With a model list the call has no warning of its own beside the workspace one.
    let routing = a.path().join("routing.toml");
    let text = fs::read_to_string(&routing)?;
    fs::write(
        &routing,
        text.replacen("[codex]\n", "[codex]\nmodels = ['fixture']\n", 1),
    )?;
    let codex = dir.path().join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
case "$*" in
  *first*)
    : > solo-a
    printf 'a' > common
    : > first-started
    while test ! -f ../release; do /bin/sleep 0.01; done
    : > tail-a ;;
  *) printf 'bb' >> common; : > solo-b ;;
esac
printf '%s\n' '{"type":"thread.started","thread_id":"shared"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(codex)?;
    let opencode = dir.path().join("opencode");
    fs::write(
        &opencode,
        r#"#!/bin/sh
: > exclusive-ran
printf '%s\n' '{"type":"text","sessionID":"exclusive","part":{"text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(opencode)?;
    let mut first = mcp(&a, dir.path())?;
    let mut first_input = first.stdin.take().unwrap();
    let mut first_output = BufReader::new(first.stdout.take().unwrap());
    writeln!(
        first_input,
        "{}",
        tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"first update common.txt; must pass","timeout":"8s"})
        )
    )?;
    wait_for_file(&work.join("first-started"))?;

    let second = transcript(
        &b,
        dir.path(),
        &[
            tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"second","timeout":"4s"}),
            ),
            tool(
                2,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"opencode","task":"wait","background":true}),
            ),
        ],
        false,
    )?;
    let second = [data(&second[0]), data(&second[1])];
    assert!(second[0]["warning"].as_str().unwrap().contains("common"));
    let queued = second[1]["id"].as_str().unwrap();
    wait_for_job_status(&b, queued, "waiting")?;
    let queued_responses = transcript(
        &b,
        dir.path(),
        &[
            tool(1, "job_status", json!({"id":queued})),
            tool(2, "job_cancel", json!({"id":queued})),
            tool(
                3,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"opencode","task":"run after release","background":true}),
            ),
        ],
        false,
    )?;
    let blocked = data(&queued_responses[0]);
    assert_eq!(blocked["status"], "waiting");
    assert!(blocked["waiting_on"].as_str().unwrap().contains("codex"));
    assert_eq!(data(&queued_responses[1])["error"], "cancelled");
    assert!(!work.join("exclusive-ran").exists());

    fs::write(dir.path().join("release"), "")?;
    let result = data(&response(&mut first_output)?);
    let warning = result["warning"].as_str().unwrap();
    assert!(warning.contains("chair 1") && warning.contains("common"));
    let status = roomia_core::jobs::Jobs::new(&a).status(result["id"].as_str())?;
    assert_eq!(status["workspace_warning"], warning);
    let changes = status["changes"].as_str().unwrap();
    assert!(changes.contains("solo-a") && changes.contains("tail-a"));
    assert!(!changes.contains("solo-b"));
    drop(first_input);
    assert!(first.wait()?.success());
    let waiting = data(&queued_responses[2]);
    let result = roomia_core::jobs::Jobs::new(&b).wait(
        waiting["id"].as_str().unwrap(),
        Some(std::time::Duration::from_secs(4)),
    )?;
    assert_eq!(result["text"], "done");
    assert!(work.join("exclusive-ran").exists());
    Ok(())
}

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
    write_call_defaults(home, json!({"codex2": {"model": "second-model"}}))?;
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
test "$CODEX_HOME" = "$HOME/codex2" || exit 2
test -z "$OPENAI_API_KEY" || exit 3
if [ "$1" = "login" ]; then
    printf 'login\n' > "$CODEX_HOME/config.toml"
else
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
test "$CLAUDE_CONFIG_DIR" = "$HOME/claude2" || exit 2
test -z "$CLAUDE_CODE_OAUTH_TOKEN" || exit 3
if [ "$1" = "auth" ]; then
    printf 'login\n' > "$CLAUDE_CONFIG_DIR/settings.json"
else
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
        [codex-review]\nadapter = 'codex'\ntiers = ['heavy']\n",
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

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn untrusted_rooms_ignore_widening_and_ask_before_a_higher_role() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nargs = ['--fixture-arg']\n[opencode]\nworkspace = 'shared'\nrole = 'senior'\n",
    )?;
    fs::write(
        room.path().join("room.toml"),
        "[roles.senior]\ncan = ['edit', 'commit', 'push']\n[protect]\npaths = []\n[sandbox]\nhome = 'real'\n",
    )?;
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
printf '%s\n' "$@" > actual-args
printf '%s\n' '{"type":"thread.started","thread_id":"trust-test"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(fake)?;
    let user = answer_role_request(room.path(), call_approval::Answer::Deny);
    let replies = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "room_status", json!({})),
            tool(
                2,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","tier":"light","task":"read"}),
            ),
            tool(
                3,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"opencode","role":"senior","role_reason":"Needs to review the patch.","task":"review"}),
            ),
        ],
        false,
    )?;
    let status = data(&replies[0]);
    assert_eq!(status["trusted"], false);
    assert!(
        status["trust_notice"]
            .as_str()
            .unwrap()
            .contains("roomia trust")
    );
    for key in [
        "codex.args",
        "opencode.role",
        "sandbox.home",
        "opencode.workspace",
        "protect.paths (removals)",
        "backlog.verify",
    ] {
        assert!(
            status["ignored_settings"]
                .as_array()
                .unwrap()
                .contains(&json!(key)),
            "{key}"
        );
    }
    // Role tables from before #98 load but change nothing, trusted or not.
    assert_eq!(status["obsolete_settings"], json!(["roles.senior"]));
    // An untrusted folder cannot raise opencode's highest role, but the user may still approve
    // one call above it.
    assert_eq!(
        status["agents"][3]["allowed_roles"],
        json!(["intern", "junior"])
    );
    assert_eq!(status["agents"][3]["approval_roles"], json!(["senior"]));
    assert_eq!(data(&replies[1])["role"], "junior");
    assert!(
        data(&replies[1])["trust_notice"]
            .as_str()
            .unwrap()
            .contains("untrusted")
    );
    assert!(!fs::read_to_string(room.path().join("actual-args"))?.contains("--fixture-arg"));
    let asked = user.join().unwrap()?;
    assert_eq!(asked.agent, "opencode");
    assert_eq!(asked.role.as_deref(), Some("senior"));
    let refused = content(&replies[2]);
    assert!(refused.contains("DENIED"), "{refused}");
    assert!(refused.contains("Do not repeat"), "{refused}");

    let alias = dir.path().join("room-alias");
    std::os::unix::fs::symlink(room.path(), &alias)?;
    let trusted = cli(&room, dir.path()).arg("trust").arg(alias).output()?;
    assert!(
        trusted.status.success(),
        "{}: {}",
        trusted.status,
        String::from_utf8_lossy(&trusted.stderr)
    );
    let listed = cli(&room, dir.path()).args(["trust", "--list"]).output()?;
    assert_eq!(
        String::from_utf8(listed.stdout)?.trim(),
        room.path().to_str().unwrap()
    );
    let call = cli(&room, dir.path())
        .args(OUTSIDE_CALL)
        .args(["codex", "review", "--role", "junior"])
        .output()?;
    assert!(
        call.status.success(),
        "{}",
        String::from_utf8_lossy(&call.stderr)
    );
    assert!(String::from_utf8(call.stderr)?.contains("Role: junior"));
    assert!(fs::read_to_string(room.path().join("actual-args"))?.contains("--fixture-arg"));
    assert!(
        cli(&room, dir.path())
            .arg("untrust")
            .output()?
            .status
            .success()
    );
    assert_eq!(
        data(
            &transcript(
                &room,
                dir.path(),
                &[tool(4, "room_status", json!({}))],
                false
            )?[0]
        )["trusted"],
        false
    );
    Ok(())
}

#[test]
fn elicitation_handles_trust_promotion_and_exact_backlog_approval() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nrole = 'junior'\n",
    )?;
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
printf '%s\n' '{"type":"thread.started","thread_id":"elicitation-test"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(fake)?;
    let task = room.path().join("backlog/task.md");
    fs::create_dir_all(task.parent().unwrap())?;
    fs::write(&task, "agent: codex\nverify: echo before\n\nA task\n")?;

    let mut child = mcp(&room, dir.path())?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut send = |message: &Value| -> Result<()> {
        writeln!(input, "{message}")?;
        input.flush()?;
        Ok(())
    };
    let accept = |elicitation: &Value, expected: &str| -> Result<Value> {
        anyhow::ensure!(
            elicitation["method"] == "elicitation/create",
            "{elicitation}"
        );
        anyhow::ensure!(
            elicitation["params"]["message"]
                .as_str()
                .unwrap()
                .contains(expected),
            "{elicitation}"
        );
        Ok(json!({
            "jsonrpc":"2.0", "id":elicitation["id"],
            "result":{"action":"accept","content":{"confirm":true}}
        }))
    };
    send(&request(
        1,
        "initialize",
        json!({
            "protocolVersion":"2025-11-25","capabilities":{"elicitation":{"form":{}}}
        }),
    ))?;
    assert_eq!(response(&mut output)?["id"], 1);

    // Trust is asked through elicitation; a role above the highest is not (the app asks it).
    send(&tool(3, "room_status", json!({})))?;
    send(&accept(&response(&mut output)?, "Trust ")?)?;
    let status = data(&response(&mut output)?);
    assert_eq!(status["trusted"], true);
    assert_eq!(status["agents"][0]["default_role"], "junior");

    send(&tool(7, "backlog_approve", json!({"file":"task.md"})))?;
    let decision = accept(&response(&mut output)?, "echo before")?;
    fs::write(&task, "agent: codex\nverify: echo after\n\nA task\n")?;
    send(&decision)?;
    assert!(content(&response(&mut output)?).contains("changed during approval"));
    send(&tool(8, "backlog_approve", json!({"file":"task.md"})))?;
    send(&accept(&response(&mut output)?, "echo after")?)?;
    assert_eq!(data(&response(&mut output)?)["approved"], true);

    drop(input);
    assert!(child.wait()?.success());
    let list = cli(&room, dir.path()).args(["backlog", "list"]).output()?;
    assert_eq!(String::from_utf8(list.stdout)?.trim(), "task.md — approved");
    Ok(())
}

#[test]
fn a_disabled_senior_role_is_refused_without_asking() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    // Even an untrusted folder may turn the role off.
    fs::write(room.path().join("room.toml"), "[roles]\nsenior = false\n")?;
    let replies = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "room_status", json!({})),
            tool(
                2,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","role":"senior","task":"build"}),
            ),
        ],
        false,
    )?;
    let status = data(&replies[0]);
    assert_eq!(status["senior_enabled"], false);
    assert_eq!(status["agents"][0]["max_role"], "junior");
    assert_eq!(status["agents"][0]["default_role"], "junior");
    assert_eq!(status["agents"][0]["disabled_roles"], json!(["senior"]));
    assert_eq!(replies[1]["result"]["isError"], true);
    let refused = content(&replies[1]);
    assert!(refused.contains("this role is disabled"), "{refused}");
    assert!(refused.contains("No approval was asked"), "{refused}");
    assert!(!room.path().join(call_approval::DIR).exists());
    Ok(())
}

/// Comms C12: the role hook guards only the job's own repository. An senior job's test that
/// runs `git init && git commit` in a temporary folder passes; a commit in the room's
/// repository is still refused.
#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn an_senior_job_commits_in_a_scratch_repository_but_not_in_its_own() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nrole = 'senior'\nsandbox = 'off'\n",
    )?;
    fs::write(
        room.path().join("room.toml"),
        "[workspace]\nworktrees = false\n",
    )?;
    confirm_fixture_senior(&room, dir.path())?;
    roomia_core::link_test_program(dir.path(), "git", &roomia_core::test_git_program())?;
    let git = |args: &[&str]| -> Result<String> {
        let output = fixture_git(room.path()).args(args).output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().into())
    };
    git(&["init", "-q"])?;
    git(&["config", "user.name", "Roomia Fixture"])?;
    git(&["config", "user.email", "fixture@example.invalid"])?;
    git(&["commit", "--allow-empty", "-qm", "initial"])?;
    let before = git(&["rev-parse", "HEAD"])?;
    let scratch = dir.path().join("scratch");
    fs::create_dir(&scratch)?;
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        format!(
            r#"#!/bin/sh
here=$(pwd)
cd '{scratch}' || exit 2
git init -q && git -c user.name=t -c user.email=t@example.invalid commit --allow-empty -qm scratch \
    > "$here/scratch-output" 2>&1 || exit 3
cd "$here" || exit 4
git commit --allow-empty -qm should-be-denied > hook-output 2>&1 && exit 5
printf '%s\n' '{{"type":"thread.started","thread_id":"git-scope"}}'
printf '%s\n' '{{"type":"item.completed","item":{{"type":"agent_message","text":"done"}}}}'
printf '%s\n' '{{"type":"turn.completed","usage":{{"input_tokens":14,"output_tokens":8}}}}'
"#,
            scratch = scratch.display()
        ),
    )?;
    roomia_core::make_test_program(&fake)?;
    let replies = transcript(
        &room,
        dir.path(),
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","role":"senior","task":"fixture"}),
        )],
        false,
    )?;
    assert_eq!(
        replies[0]["result"]["isError"],
        false,
        "{}: scratch: {:?}",
        content(&replies[0]),
        fs::read_to_string(room.path().join("scratch-output"))
    );
    let scratch_head = fixture_git(&scratch)
        .args(["log", "--format=%s", "-1"])
        .output()?;
    assert_eq!(String::from_utf8(scratch_head.stdout)?.trim(), "scratch");
    assert!(
        fs::read_to_string(room.path().join("hook-output"))?
            .contains("role senior does not allow git commit")
    );
    assert_eq!(git(&["rev-parse", "HEAD"])?, before);
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn app_approval_and_unwrapped_git_and_protected_path_audit() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nrole = 'junior'\nsandbox = 'off'\n",
    )?;
    fs::write(
        room.path().join("room.toml"),
        // The audit of the shared checkout is under test, not a job worktree.
        "[workspace]\nworktrees = false\n[protect]\npaths = ['deploy/**']\n",
    )?;
    fs::create_dir(room.path().join("deploy"))?;
    fs::write(room.path().join("deploy/settings.txt"), "before")?;
    roomia_core::link_test_program(dir.path(), "git", &roomia_core::test_git_program())?;
    let git = |args: &[&str]| -> Result<String> {
        let output = fixture_git(room.path()).args(args).output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().into())
    };
    git(&["init", "-q"])?;
    git(&["config", "user.name", "Roomia Fixture"])?;
    git(&["config", "user.email", "fixture@example.invalid"])?;
    git(&["add", "deploy/settings.txt"])?;
    git(&["commit", "-qm", "initial"])?;
    let before = git(&["rev-parse", "HEAD"])?;
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
if [ "$ROOMIA_ROLE" = junior ]; then
    git commit --allow-empty -qm should-be-denied > hook-output 2>&1 && exit 2
    git commit --allow-empty --no-verify -qm audited || exit 3
    git branch moved || exit 4
    printf 'after' > deploy/settings.txt
fi
printf '%s\n' '{"type":"thread.started","thread_id":"git-audit"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":14,"output_tokens":8}}'
"#,
    )?;
    roomia_core::make_test_program(fake)?;
    let request = |role| {
        tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","role":role,"role_reason":"Needs commit rights.","task":"fixture"}),
        )
    };
    // Without a role_reason a role above codex's highest role is refused and no card opens.
    let refused = transcript(
        &room,
        dir.path(),
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","role":"senior","task":"fixture"}),
        )],
        false,
    )?;
    assert_eq!(refused[0]["result"]["isError"], true);
    assert!(
        content(&refused[0]).contains(
            "codex asks for role senior, above its highest role junior. Add a role_reason with one or two lines explaining why this role is needed."
        ),
        "{}",
        content(&refused[0])
    );
    assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
    // Above codex's highest role: the call waits for the user's answer in the app.
    let user = answer_role_request(room.path(), call_approval::Answer::Deny);
    let denied = transcript(&room, dir.path(), &[request("senior")], false)?;
    let asked = user.join().unwrap()?;
    assert_eq!(asked.agent, "codex");
    assert_eq!(asked.role.as_deref(), Some("senior"));
    assert!(asked.detail.contains("junior"), "{}", asked.detail);
    assert_eq!(denied[0]["result"]["isError"], true);
    let refused = content(&denied[0]);
    assert!(
        refused.contains("DENIED") && refused.contains("Do not repeat"),
        "{refused}"
    );
    assert!(!room.path().join("hook-output").exists());
    let user = answer_role_request(room.path(), call_approval::Answer::Approve);
    let approved = transcript(&room, dir.path(), &[request("senior")], false)?;
    user.join().unwrap()?;
    assert_eq!(data(&approved[0])["role"], "senior");
    assert!(!room.path().join("hook-output").exists());
    // Approval is per call: the next one at senior asks again.
    let user = answer_role_request(room.path(), call_approval::Answer::Deny);
    transcript(&room, dir.path(), &[request("senior")], false)?;
    user.join().unwrap()?;

    let refused = transcript(&room, dir.path(), &[request("junior")], false)?;
    assert_eq!(refused[0]["result"]["isError"], true);
    assert!(content(&refused[0]).contains("junior role violation"));
    assert!(
        fs::read_to_string(room.path().join("hook-output"))?
            .contains("role junior does not allow git commit")
    );
    let jobs = data(
        &transcript(
            &room,
            dir.path(),
            &[tool(2, "job_status", json!({}))],
            false,
        )?[0],
    );
    let failed = jobs["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["status"] == "failed")
        .unwrap();
    let detail = data(
        &transcript(
            &room,
            dir.path(),
            &[tool(3, "job_status", json!({"id":failed["id"]}))],
            false,
        )?[0],
    );
    assert_eq!(detail["role"], "junior");
    let violation = detail["violation"].as_str().unwrap();
    // A ref move cannot be told from the leader's own commit, so it is never blamed.
    assert!(!violation.contains("HEAD moved") && !violation.contains("update-ref"));
    assert!(violation.contains("protected path changed:"));
    assert_eq!(
        fs::read_to_string(room.path().join("deploy/settings.txt"))?,
        "after"
    );
    assert_ne!(git(&["rev-parse", "HEAD"])?, before);
    Ok(())
}

#[cfg(unix)]
#[test]
fn opencode_catalog_is_read_only_when_listed_or_named() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    fs::write(room.path().join("routing.toml"), "[codex]\n")?;
    write_fixture_script(
        &home.join("opencode"),
        r#"#!/bin/sh
if test "$1" = models; then : > "$HOME/catalog-read"; fi
"#,
    )?;
    let marker = home.join("catalog-read");
    let quota = |args: &[&str]| -> Result<()> {
        let output = cli(&room, home).arg("quota").args(args).output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    quota(&[])?;
    assert!(!marker.exists());
    quota(&["opencode"])?;
    assert!(marker.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn opencode_free_limit_falls_back_and_learns_from_stats() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    trust_fixture(&room, home)?;
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nweight = 10\nsandbox = 'off'\n[codex]\nweight = 1\ntiers = ['light', 'medium', 'heavy']\n",
    )?;
    let opencode = home.join("opencode");
    fs::write(
        &opencode,
        r#"#!/bin/sh
if test "$1" = stats; then
    test "$2" = --json && test "$3" = --days && test "$4" -ge 1 || exit 10
    /bin/cat "$HOME/stats.json"
    exit
fi
printf 'run\n' >> "$HOME/opencode-runs"
case "$*" in
  *partial*) /bin/cp "$HOME/hit-stats.json" "$HOME/stats.json"; printf '%s\n' '{"type":"tool_use","sessionID":"open","part":{"tool":"fixture"}}' ;;
esac
printf '%s\n' '{"type":"error","sessionID":"open","error":{"type":"provider.free-limit","status":429,"retryAfterMs":13250000}}'
"#,
    )?;
    roomia_core::make_test_program(opencode)?;
    let codex = home.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
printf 'run\n' >> "$HOME/codex-runs"
printf '%s\n' '{"type":"thread.started","thread_id":"fallback"}' '{"type":"item.completed","item":{"type":"agent_message","text":"fallback completed"}}'
"#,
    )?;
    roomia_core::make_test_program(codex)?;
    let stats = |input| {
        fs::write(
            home.join("stats.json"),
            json!({
                "tokens": {"input": input, "output": 75, "reasoning": 25}
            })
            .to_string(),
        )
    };
    stats(900)?;

    let output = cli(&room, home)
        .args(UNNAMED_CALL)
        .args(["--model=opencode/iceman-free", "--model-reason=Fixture."])
        .args(["auto", "format this"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8(output.stdout)?.contains("fallback completed"));
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let list = jobs.status(None)?;
    let completed = &list["jobs"][0];
    assert_eq!(completed["status"], "done");
    assert_eq!(completed["agent"], "codex");
    assert_eq!(completed["limit_hit"], true);

    let quota = |expected: &str| -> Result<()> {
        let result = cli(&room, home).args(["quota", "opencode"]).output()?;
        assert!(result.status.success());
        let result = String::from_utf8(result.stdout)?;
        assert!(result.contains(expected), "{result}");
        Ok(())
    };
    quota("limited until")?;
    let route = |agent: &str| -> Result<()> {
        let output = cli(&room, home).args(["route", "format this"]).output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8(output.stdout)?.starts_with(agent));
        Ok(())
    };
    route("codex:")?;

    let cache_path = home.join("cache/roomia/opencode-quota.json");
    let expire = || -> Result<()> {
        let mut cache: Value = serde_json::from_slice(&fs::read(&cache_path)?)?;
        cache["limited_until"] = json!(Utc::now() - Duration::minutes(1));
        fs::write(&cache_path, cache.to_string())?;
        Ok(())
    };
    expire()?;
    stats(1350)?;
    quota("~45% (estimate)")?;
    route("opencode:")?;

    fs::write(
        home.join("hit-stats.json"),
        json!({
            "tokens": {"input": 2100, "output": 75, "reasoning": 25}
        })
        .to_string(),
    )?;
    let output = cli(&room, home)
        .args(UNNAMED_CALL)
        .args(["--model=opencode/iceman-free", "--model-reason=Fixture."])
        .args(["auto", "format partial task"])
        .output()?;
    assert!(!output.status.success());
    let limit = jobs.status(None)?["jobs"][0].clone();
    assert_eq!(limit["status"], "limit_hit");
    assert_eq!(limit["limit_hit"], true);
    assert_eq!(
        fs::read_to_string(home.join("codex-runs"))?.lines().count(),
        1
    );

    expire()?;
    stats(2650)?;
    quota("~50% (estimate)")?;
    route("opencode:")?;
    stats(3150)?;
    quota("~95% (estimate)")?;
    route("codex:")?;
    let mut cache: Value = serde_json::from_slice(&fs::read(&cache_path)?)?;
    cache["limited_until"] = json!(Utc::now() - Duration::days(2));
    fs::write(&cache_path, cache.to_string())?;
    quota("window may have reset")?;
    route("opencode:")?;

    let reply = transcript(
        &room,
        home,
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"auto", "task":"format this"}),
        )],
        false,
    )?;
    let reply = data(&reply[0]);
    assert_eq!(reply["agent"], "codex");
    assert_eq!(reply["limit_hit"], true);
    Ok(())
}

#[test]
fn opencode_limit_error_leads_the_failure_and_a_known_limit_refuses_the_next_call() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    trust_fixture(&room, home)?;
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nsandbox = 'off'\n",
    )?;
    let opencode = home.join("opencode");
    fs::write(
        &opencode,
        r#"#!/bin/sh
if test "$1" = stats; then
    printf '%s\n' '{"tokens":{"input":900,"output":75,"reasoning":25}}'
    exit
fi
printf 'run\n' >> "$HOME/opencode-runs"
printf '%s\n' '{"type":"tool_use","sessionID":"open","part":{"tool":"fixture"}}' '{"type":"step_finish","sessionID":"open","part":{"tokens":{"input":400000,"output":10,"reasoning":0,"cache":{"read":0,"write":0}}}}' '{"type":"error","sessionID":"open","error":{"type":"provider.free-limit","status":429,"retryAfterMs":13250000}}'
"#,
    )?;
    roomia_core::make_test_program(opencode)?;

    let output = cli(&room, home)
        .args(UNNAMED_CALL)
        .args(["--model=opencode/iceman-free", "--model-reason=Fixture."])
        .args(["opencode", "format this"])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    let failure = stderr
        .lines()
        .find_map(|line| line.strip_prefix("Error: "))
        .unwrap_or(&stderr)
        .trim_start();
    assert!(
        failure.starts_with("OpenCode free usage limit reached (limited until "),
        "{stderr}"
    );
    assert!(
        stderr.contains("token warning threshold exceeded"),
        "{stderr}"
    );

    // A CLI call also refuses a known limit before creating a job.
    let output = cli(&room, home)
        .args(UNNAMED_CALL)
        .args(["--model=opencode/iceman-free", "--model-reason=Fixture."])
        .args(["opencode", "review this"])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("quota is limited until"), "{stderr}");
    assert_eq!(
        fs::read_to_string(home.join("opencode-runs"))?
            .lines()
            .count(),
        1
    );

    // The limit is now known: the next call is refused before anything is dispatched.
    let reply = transcript(
        &room,
        home,
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"opencode", "task":"review this"}),
        )],
        false,
    )?;
    assert_eq!(reply[0]["result"]["isError"], true);
    assert!(content(&reply[0]).contains("quota is limited until"));
    assert_eq!(
        fs::read_to_string(home.join("opencode-runs"))?
            .lines()
            .count(),
        1
    );
    Ok(())
}

#[test]
fn opencode_free_window_does_not_block_another_providers_model() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    trust_fixture(&room, home)?;
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nsandbox = 'off'\n",
    )?;
    // The account's own free window is spent; the call's model is another provider's.
    fs::create_dir_all(home.join("cache/roomia"))?;
    fs::write(
        home.join("cache/roomia/opencode-quota.json"),
        json!({
            "hit_at": Utc::now(),
            "limited_until": Utc::now() + Duration::hours(2)
        })
        .to_string(),
    )?;
    write_call_defaults(
        home,
        json!({"opencode": {"models": ["nvidia/moonshotai/kimi-k3.1-pro"]}}),
    )?;
    let opencode = home.join("opencode");
    fs::write(
        &opencode,
        r#"#!/bin/sh
test "$1" = run || exit 1
model=
while test "$#" -gt 0; do
    test "$1" = --model && model=$2
    shift
done
printf '%s\n' "$model" >> "$HOME/opencode-called"
printf '%s\n' '{"type":"text","sessionID":"s","part":{"text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(&opencode)?;

    // A called agent's call takes the account's model row.
    let reply = called_transcript(
        &room,
        home,
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"opencode","task":"Format files","model":null}),
        )],
    )?;
    let reply = data(&reply[0]);
    assert_eq!(reply["model"], "nvidia/moonshotai/kimi-k3.1-pro", "{reply}");
    assert_eq!(
        fs::read_to_string(home.join("opencode-called"))?,
        "nvidia/moonshotai/kimi-k3.1-pro\n"
    );

    // The provider's own limit still refuses the call, and the refusal names it.
    fs::write(
        home.join("cache/roomia/opencode-provider-nvidia.json"),
        json!({
            "limited_at": Utc::now(),
            "until": Utc::now() + Duration::hours(2)
        })
        .to_string(),
    )?;
    let refused = transcript(
        &room,
        home,
        &[tool(
            2,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"opencode","model":"nvidia/moonshotai/kimi-k3.1-pro","model_reason":"Fixture.","task":"Format files"}),
        )],
        false,
    )?;
    let text = content(&refused[0]);
    assert_eq!(refused[0]["result"]["isError"], true, "{text}");
    assert!(
        text.contains("nvidia") && text.contains("quota is limited until"),
        "{text}"
    );
    Ok(())
}

#[test]
fn opencode_model_rows_skip_a_provider_without_balance() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    trust_fixture(&room, home)?;
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nsandbox = 'off'\n",
    )?;
    write_call_defaults(
        home,
        json!({"opencode": {"models": ["kenari/glm", "cheapllm/big#high"]}}),
    )?;
    let opencode = home.join("opencode");
    fs::write(
        &opencode,
        r#"#!/bin/sh
test "$1" = run || exit 1
model=
while test "$#" -gt 0; do
    test "$1" = --model && model=$2
    shift
done
printf '%s\n' "$model" >> "$HOME/opencode-called"
case "$model" in
    kenari/*) if test ! -e "$HOME/kenari-paid"; then
        printf '%s\n' '{"type":"error","sessionID":"s","error":{"message":"insufficient balance"}}'
        exit 1
    fi ;;
esac
printf '%s\n' '{"type":"text","sessionID":"s","part":{"text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(opencode)?;
    // A leader's call without a model gets the menu; a called agent's takes the rows.
    let call = |id: u32| {
        called_transcript(
            &room,
            home,
            &[tool(
                id,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"opencode","task":"Format files","model":null}),
            )],
        )
    };

    let failed = call(1)?;
    assert_eq!(failed[0]["result"]["isError"], true);
    assert!(
        content(&failed[0]).contains("OpenCode provider kenari usage limit reached"),
        "{}",
        content(&failed[0])
    );

    let preview = || -> Result<Value> {
        let args = json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"opencode",
            "role":"junior","task":"reply ok","read_only":true,"dry_run":true,"preset":"low",
            "model":null});
        Ok(data(
            &called_transcript(&room, home, &[tool(1, "call_agent", args)])?[0],
        ))
    };
    let dry = preview()?;
    assert_eq!(dry["contract"]["model"], "cheapllm/big#high", "{dry}");
    assert!(dry["contract"]["effort"].is_null());
    assert!(
        !dry["warnings"].to_string().contains("ignored effort"),
        "{dry}"
    );

    // The provider is now unavailable: the second row is taken and recorded with the job.
    let second = data(&call(2)?[0]);
    let row = json!({"row": 2, "rows": 2, "all_unavailable": false});
    assert_eq!(second["model"], "cheapllm/big#high", "{second}");
    assert_eq!(second["model_row"], row, "{second}");
    let status = transcript(
        &room,
        home,
        &[tool(3, "job_status", json!({"id": second["id"]}))],
        false,
    )?;
    assert_eq!(data(&status[0])["model_row"], row);

    // Every row unavailable: the first one is called anyway and the reply says so.
    write_call_defaults(home, json!({"opencode": {"models": ["kenari/glm"]}}))?;
    let dry = preview()?;
    assert_eq!(dry["contract"]["model"], "kenari/glm", "{dry}");
    assert!(
        dry["warnings"]
            .to_string()
            .contains("no default model has an available provider"),
        "{dry}"
    );
    fs::write(home.join("kenari-paid"), "")?;
    // A model the call names wins over the list.
    let output = cli(&room, home)
        .args(UNNAMED_CALL)
        .args(["opencode", "Format files", "--model", "cheapllm/big"])
        .args(["--model-reason", "Compare the two."])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let forced = data(&call(4)?[0]);
    assert_eq!(forced["model"], "kenari/glm", "{forced}");
    assert_eq!(forced["model_row"]["all_unavailable"], true, "{forced}");
    assert!(
        forced["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("used the first one, kenari/glm, anyway")),
        "{forced}"
    );
    assert_eq!(
        fs::read_to_string(home.join("opencode-called"))?,
        "kenari/glm\ncheapllm/big#high\ncheapllm/big\nkenari/glm\n"
    );
    Ok(())
}

#[test]
fn agy_quota_uses_supported_probe_and_routing_uses_the_cache() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    let agy = home.join("agy");
    let reset = (Utc::now() + Duration::days(3)).to_rfc3339();
    fs::write(home.join("agy-reset"), format!("{reset}\n"))?;
    fs::write(
        &agy,
        r#"#!/bin/sh
printf '%s\n' "$#" "$@" > "$HOME/agy-args"
test "$#" -eq 4 && test "$1" = -p && test "$3" = --effort && test "$4" = low || exit 11
case "$2" in
    *'swarm tool with action "models"'*) ;;
    *) exit 12 ;;
esac
printf 'probe\n' >> "$HOME/agy-probes"
IFS= read -r reset < "$HOME/agy-reset" || exit 13
printf '{"quotas":{"claude-pro":{"quota_remaining":"94%%","quota_resets":"%s"}}}\n' "$reset"
"#,
    )?;
    roomia_core::make_test_program(agy)?;
    let route = || {
        cli(&room, home)
            .args(["route", "--tier", "heavy", "review this"])
            .output()
    };
    assert!(route()?.status.success());
    assert!(!home.join("agy-probes").exists());
    for _ in 0..2 {
        let output = cli(&room, home).args(["quota", "agy"]).output()?;
        let stdout = String::from_utf8(output.stdout)?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        let args = fs::read_to_string(home.join("agy-args")).unwrap_or_default();
        assert!(output.status.success(), "{stdout}{stderr}{args}");
        assert!(
            stdout.contains("6% (read "),
            "{stdout}{stderr}\nargs: {args}"
        );
    }
    assert!(route()?.status.success());
    assert_eq!(fs::read_to_string(home.join("agy-probes"))?, "probe\n");
    Ok(())
}

#[test]
fn agy_quota_reads_both_windows_from_usage_and_never_runs_the_model_probe() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    let agy = home.join("agy");
    let five = (Utc::now() + Duration::hours(3)).to_rfc3339();
    let week = (Utc::now() + Duration::days(5)).to_rfc3339();
    fs::write(
        home.join("agy-usage"),
        format!(
            "Gemini Models\tWeekly Limit Remaining\t95%\t{week}\nGemini Models\tFive Hour Limit Remaining\t86%\t{five}\nClaude and GPT models\tWeekly Limit Remaining\t100%\t1970-01-01T00:00:00Z\nClaude and GPT models\tFive Hour Limit Remaining\t100%\t1970-01-01T00:00:00Z\n"
        ),
    )?;
    fs::write(
        &agy,
        r#"#!/bin/sh
test "$#" -eq 2 && test "$1" = -p && test "$2" = /usage || exit 11
printf 'usage\n' >> "$HOME/agy-calls"
while IFS= read -r line; do printf '%s\n' "$line"; done < "$HOME/agy-usage"
"#,
    )?;
    roomia_core::make_test_program(&agy)?;

    let output = cli(&room, home).args(["quota", "agy"]).output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("5 h Claude 0% (read "), "{stdout}");
    assert!(stdout.contains("Weekly Claude 0% (read "), "{stdout}");
    assert!(stdout.contains("5 h Gemini 16% (read "), "{stdout}");
    assert!(stdout.contains("Weekly Gemini 5% (read "), "{stdout}");
    Ok(())
}

#[test]
fn agy_paid_plan_reads_per_family_windows_forces_refresh_and_routes_by_model() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    let agy = home.join("agy");
    let claude_reset = (Utc::now() + Duration::hours(5)).to_rfc3339();
    let gemini_reset = (Utc::now() + Duration::hours(4) + Duration::minutes(58)).to_rfc3339();
    let week = (Utc::now() + Duration::days(5)).to_rfc3339();
    // Gemini only ever comes from `/usage`; the model probe never supplies it.
    fs::write(
        home.join("agy-usage"),
        format!(
            "Claude and GPT models\tFive Hour Limit Remaining\t92%\t{claude_reset}\nClaude and GPT models\tWeekly Limit Remaining\t92%\t{week}\nGemini Models\tFive Hour Limit Remaining\t99%\t{gemini_reset}\nGemini Models\tWeekly Limit Remaining\t99%\t{week}\n"
        ),
    )?;
    fs::write(
        &agy,
        r#"#!/bin/sh
test "$#" -eq 2 && test "$1" = -p && test "$2" = /usage || exit 11
printf 'usage\n' >> "$HOME/agy-probes"
while IFS= read -r line; do printf '%s\n' "$line"; done < "$HOME/agy-usage"
"#,
    )?;
    roomia_core::make_test_program(&agy)?;

    let output = cli(&room, home).args(["quota", "agy"]).output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("5 h Claude 10% (read "), "{stdout}");
    assert!(stdout.contains("5 h Gemini 3% (read "), "{stdout}");

    // Within 1 h, a normal quota query uses the cache; --refresh --force forces a second read.
    let output = cli(&room, home).args(["quota", "agy"]).output()?;
    assert!(output.status.success());
    assert_eq!(fs::read_to_string(home.join("agy-probes"))?, "usage\n");

    let output = cli(&room, home)
        .args(["quota", "agy", "--refresh", "--force"])
        .output()?;
    assert!(output.status.success());
    assert_eq!(
        fs::read_to_string(home.join("agy-probes"))?,
        "usage\nusage\n"
    );

    fs::write(home.join("codex"), "#!/bin/sh\nexit 0\n")?;
    roomia_core::make_test_program(home.join("codex"))?;

    // With weekly cap = 5 on agy, Claude (10% used) is refused while Gemini (3% used) is eligible.
    fs::write(
        room.path().join("routing.toml"),
        "[agy]\nweight = 10\nlimits = { weekly = 5 }\n[codex]\nweight = 1\n",
    )?;
    write_call_defaults(home, json!({"agy": {"model": "gemini-4-carbon-high"}}))?;
    let output = cli(&room, home)
        .args(["route", "--tier", "heavy", "review this"])
        .output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.starts_with("agy:"), "{stdout}");

    write_call_defaults(home, json!({"agy": {"model": "claude-opus-5-5-high"}}))?;
    let output = cli(&room, home)
        .args(["route", "--tier", "heavy", "review this"])
        .output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.starts_with("codex:"), "{stdout}");
    Ok(())
}

/// With the Claude weekly window spent and the Gemini windows free, an agy call is checked
/// against the window of the model it will use: the given model, else the configured default.
#[test]
fn agy_call_is_checked_against_the_window_of_the_model_it_will_use() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    let agy = home.join("agy");
    let five = (Utc::now() + Duration::hours(4)).to_rfc3339();
    let week = (Utc::now() + Duration::days(5)).to_rfc3339();
    fs::write(
        home.join("agy-usage"),
        format!(
            "Claude and GPT models\tFive Hour Limit Remaining\t90%\t{five}\nClaude and GPT models\tWeekly Limit Remaining\t0%\t{week}\nGemini Models\tFive Hour Limit Remaining\t95%\t{five}\nGemini Models\tWeekly Limit Remaining\t95%\t{week}\n"
        ),
    )?;
    fs::write(
        &agy,
        "#!/bin/sh\nwhile IFS= read -r line; do printf '%s\\n' \"$line\"; done < \"$HOME/agy-usage\"\n",
    )?;
    roomia_core::make_test_program(&agy)?;
    fs::write(room.path().join("routing.toml"), "[agy]\nweight = 1\n")?;
    // Read the windows once so the cache holds them.
    let output = cli(&room, home).args(["quota", "agy"]).output()?;
    assert!(output.status.success());
    // A called agent's call, which still runs on the default when it names no model.
    let dry = |extra: Value| -> Result<Value> {
        let mut args = json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"agy","task":"Fix the parser","dry_run":true,"model":null});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        Ok(data(
            &called_transcript(&room, home, &[tool(1, "call_agent", args)])?.remove(0),
        ))
    };
    let quota_refusals = |reply: &Value| -> Vec<String> {
        reply["refusals"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|refusal| refusal.as_str())
            .filter(|refusal| refusal.contains("quota"))
            .map(str::to_owned)
            .collect()
    };

    // A Gemini default and no model given: the Gemini windows decide.
    write_call_defaults(home, json!({"agy": {"model": "gemini-4-hydrogen-high"}}))?;
    let reply = dry(json!({}))?;
    assert_eq!(quota_refusals(&reply), Vec::<String>::new(), "{reply}");
    assert_eq!(reply["would_start"], true, "{reply}");

    // An explicit Claude model is still refused for the spent Claude window.
    let reply = dry(json!({"model":"claude-opus-5-5-high","model_reason":"fixture"}))?;
    assert_eq!(reply["would_start"], false, "{reply}");
    assert!(!quota_refusals(&reply).is_empty(), "{reply}");

    // No model and no default: the tightest window decides, as before.
    write_call_defaults(home, json!({}))?;
    let reply = dry(json!({}))?;
    assert_eq!(reply["would_start"], false, "{reply}");
    assert!(!quota_refusals(&reply).is_empty(), "{reply}");
    Ok(())
}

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

#[cfg(target_os = "linux")]
#[test]
fn open_refuses_claude_and_codex_agent_sessions_in_a_user_terminal() -> Result<()> {
    let fixture = fixture_dir()?;
    let home = fixture.path();
    let room = Room::init(home.join("room"))?;
    write_quota_fixture(&room, home, 50)?;
    for agent in ["claude", "codex"] {
        room.set_session(agent, "fixture")?;
        let output = terminal_output(cli(&room, home).args(["open", agent, "--run"]))?;
        assert!(!output.status.success());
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

fn write_codex_quota(home: &Path, used: u8) -> Result<()> {
    let sessions = home.join(".codex/sessions");
    fs::create_dir_all(&sessions)?;
    let now = Utc::now();
    fs::write(
        sessions.join("rollout-fixture.jsonl"),
        json!({
            "timestamp": now, "rate_limits": {"primary": {
                "used_percent": used, "resets_at": now + Duration::hours(2)
            }, "secondary": { "used_percent": 20 }}
        })
        .to_string(),
    )?;
    Ok(())
}

fn write_quota_fixture(room: &Room, home: &Path, used: u8) -> Result<()> {
    fs::create_dir_all(home.join(".config/roomia"))?;
    trust_fixture(room, home)?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nweight = 20\nsandbox = 'off'\n[claude]\nsandbox = 'off'\n",
    )?;
    write_codex_quota(home, used)?;
    let codex = home.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
printf '%s\n' '{"type":"thread.started","thread_id":"fixture"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"codex reply"}}'
"#,
    )?;
    let claude = home.join("claude");
    fs::write(
        &claude,
        r#"#!/bin/sh
printf '%s\n' '{"type":"result","session_id":"fixture","result":"claude reply"}'
"#,
    )?;
    for path in [codex, claude] {
        roomia_core::make_test_program(path)?;
    }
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
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"auto","task":"Format files","tier":"light","estimate":30,"background":false}),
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

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn job_result_and_room_lessons_use_the_agents_cost_history() -> Result<()> {
    skip_without_nested_bwrap!();
    let temp = fixture_dir()?;
    let home = temp.path();
    let room = Room::init(home.join("room"))?;
    let other = Room::init(home.join("other"))?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nmodels = ['fixture']\neffort = 'high'\n",
    )?;
    write_call_defaults(home, json!({"codex": {"model": "fixture"}}))?;
    let codex = home.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
case "$*" in
*big*) tokens=300000 ;;
*) tokens=100000 ;;
esac
printf '%s\n' '{"type":"thread.started","thread_id":"t"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
printf '{"type":"turn.completed","usage":{"input_tokens":%s,"cached_input_tokens":75000,"output_tokens":1000}}\n' "$tokens"
"#,
    )?;
    roomia_core::make_test_program(&codex)?;
    let call = |id: u32, task: &str| {
        tool(
            id,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent": "codex", "task": task, "background": false}),
        )
    };
    let responses = transcript(
        &room,
        home,
        &[call(1, "small one"), call(2, "big one")],
        false,
    )?;
    let job = data(&responses[1])["id"].as_str().unwrap().to_owned();
    let log = room.path().join("agents/codex.lessons.log");
    assert!(fs::read_to_string(&log)?.contains("Input tokens far from this agent's median."));
    let responses = transcript(
        &room,
        home,
        &[
            tool(3, "job_result", json!({"id": job})),
            tool(6, "job_result", json!({"id": job, "full": true})),
            tool(
                4,
                "agent_lesson",
                json!({"agent": "codex", "lesson": "big tasks\nread 3x the input"}),
            ),
            tool(5, "agent_lesson_review", json!({"agent": "codex"})),
        ],
        false,
    )?;
    let result = data(&responses[0]);
    let summary = result["cost_summary"].as_str().unwrap();
    assert!(summary.starts_with("Cost: 300k input"), "{summary}");
    assert!(
        summary.contains("codex's median over 1 earlier job: 100k input"),
        "{summary}"
    );
    assert!(summary.contains("input 3.0x"), "{summary}");
    assert_eq!(data(&responses[1])["cost_summary"], summary);
    let added = data(&responses[2]);
    assert_eq!(added["lesson"], "big tasks read 3x the input");
    assert_eq!(added["entry"]["job"], job);
    assert_eq!(added["entry"]["model"], "fixture");
    assert_eq!(added["entry"]["effort"], "high");
    assert_eq!(added["entry"]["role"], "junior");
    assert!(added["entry"]["seconds"].is_number());
    assert_eq!(added["entry"]["input_tokens"], 300_000);
    assert_eq!(added["entry"]["cached_tokens"], 75_000);
    assert_eq!(added["entry"]["output_tokens"], 1_000);
    assert_eq!(added["entry"]["median"]["input_ratio"], 3.0);
    let reviewed = data(&responses[3]);
    let groups = reviewed["groups"].as_array().unwrap();
    let outlier = groups
        .iter()
        .find(|group| group["text"] == "Input tokens far from this agent's median.")
        .unwrap();
    assert_eq!(outlier["occurrences"], 1);
    assert_eq!(outlier["entries"][0]["job"], job);
    assert_eq!(outlier["entries"][0]["automatic"], true);
    let judgment = groups
        .iter()
        .find(|group| group["text"] == added["lesson"])
        .unwrap();
    assert_eq!(judgment["entries"][0], added["entry"]);

    let responses = transcript(
        &other,
        home,
        &[tool(7, "agent_lesson_review", json!({"agent": "codex"}))],
        false,
    )?;
    assert_eq!(data(&responses[0])["groups"], json!([]));
    assert!(
        !reviewed["card"]
            .as_str()
            .unwrap()
            .contains("big tasks read 3x the input")
    );

    // A called agent cannot write lessons.
    let output = cli(&room, home)
        .env("ROOMIA_ROLE", "senior")
        .args(["lessons", "add", "codex", "self praise"])
        .output()?;
    assert!(!output.status.success());
    Ok(())
}

#[test]
fn lessons_commands_group_review_rotate_and_promote() -> Result<()> {
    let fixture = fixture_dir()?;
    let home = fixture.path();
    let room = Room::init(home.join("room"))?;
    let other = Room::init(home.join("other"))?;
    fs::write(room.path().join("room.toml"), "[lessons]\nmax_lines = 3\n")?;
    trust_fixture(&room, home)?;
    trust_fixture(&other, home)?;
    let run = |room: &Room, args: &[&str]| -> Result<(String, String)> {
        let output = cli(room, home).args(args).output()?;
        let stderr = String::from_utf8(output.stderr)?;
        anyhow::ensure!(output.status.success(), "{args:?}: {stderr}");
        Ok((String::from_utf8(output.stdout)?, stderr))
    };
    let add = |agent: &str, lesson: &str| run(&room, &["lessons", "add", agent, lesson]);
    let phrase = "Use a specific fixture.";
    let (added, _) = add("codex", phrase)?;
    let added: Value = serde_json::from_str(&added)?;
    assert_eq!(added["entry"]["text"], phrase);
    assert!(added["entry"]["date"].is_string());
    assert!(added["entry"]["job"].is_null());
    add("codex", "  USE a specific\nfixture!  ")?;
    add("codex", "Check generated files.")?;
    add("opencode", phrase)?;
    run(&room, &["lessons", "promote", "codex", phrase])?;
    run(&room, &["lessons", "promote", "codex", phrase])?;
    run(
        &room,
        &["lessons", "promote", "codex", "Check the quota.", "--user"],
    )?;
    assert_eq!(
        fs::read_to_string(room.path().join("agents/codex.md"))?,
        "- Use a specific fixture.\n"
    );
    assert_eq!(
        fs::read_to_string(home.join(".config/roomia/agents/codex.md"))?,
        "- Check the quota.\n"
    );
    let (card, _) = run(&other, &["agents", "--manual", "codex"])?;
    assert!(card.contains("Check the quota."));
    assert!(!card.contains(phrase));

    let review = || run(&room, &["lessons", "review", "codex"]).map(|(text, _)| text);
    let exact = review()?;
    assert!(exact.contains("codex lessons (3/3 lines)"), "{exact}");
    assert!(
        exact.contains("2 occurrence(s), 1 line, ~7 tokens, card keywords: match"),
        "{exact}"
    );
    assert!(
        exact.contains("Room counts: codex 2, opencode 1"),
        "{exact}"
    );
    assert!(
        exact.find(phrase) < exact.find("Check generated files."),
        "{exact}"
    );
    assert!(
        exact.contains("Current card")
            && exact.contains("## Your notes")
            && exact.contains("## Room notes")
    );
    // The log is full at 3/3, so that review archived it.
    assert!(
        exact.contains("Archived to agents/codex.lessons.log.old"),
        "{exact}"
    );
    let active = room.path().join("agents/codex.lessons.log");
    let archived = room.path().join("agents/codex.lessons.log.old");
    assert_eq!(fs::read_to_string(&active)?, "# Roomia lessons v1\n");
    assert_eq!(fs::read_to_string(&archived)?.lines().count(), 4);
    add("codex", "Fourth lesson.")?;
    assert!(!review()?.contains("Archived to"));
    add("codex", "Fifth lesson.")?;
    add("codex", "Sixth lesson.")?;
    let reviewed = review()?;
    assert!(
        reviewed.contains("Fourth lesson.")
            && reviewed.contains("Archived to agents/codex.lessons.log.old"),
        "{reviewed}"
    );
    assert_eq!(fs::read_to_string(&active)?, "# Roomia lessons v1\n");
    // The second rotation is appended after the first, not written over it.
    let archived_text = fs::read_to_string(&archived)?;
    assert_eq!(archived_text.lines().count(), 7, "{archived_text}");
    assert!(archived_text.contains(phrase) && archived_text.contains("Sixth lesson."));
    assert!(review()?.contains("codex lessons (0/3 lines)"));
    Ok(())
}

#[test]
fn lesson_full_notice_is_shared_by_cli_and_mcp_and_resets_after_rotation() -> Result<()> {
    let fixture = fixture_dir()?;
    let home = fixture.path();
    let room = Room::init(home.join("room"))?;
    fs::write(room.path().join("room.toml"), "[lessons]\nmax_lines = 1\n")?;
    let add = |text: &str| tool(1, "agent_lesson", json!({"agent": "codex", "lesson": text}));
    let status = tool(2, "room_status", json!({"compact": true}));
    let responses = transcript(&room, home, &[add("First lesson."), status.clone()], false)?;
    let notice = data(&responses[0])["lesson_notices"][0]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        notice.contains("codex's lesson log is full (1/1 lines)"),
        "{notice}"
    );
    assert!(data(&responses[1]).get("lesson_notices").is_none());
    let output = cli(&room, home)
        .args(["lessons", "add", "codex", "Second lesson."])
        .output()?;
    assert!(output.status.success());
    assert!(!String::from_utf8(output.stderr)?.contains("lesson log is full"));
    let reviewed = transcript(
        &room,
        home,
        &[tool(3, "agent_lesson_review", json!({"agent": "codex"}))],
        false,
    )?;
    assert_eq!(data(&reviewed[0])["archived"], true);
    assert_eq!(data(&reviewed[0])["lines"], 2);
    let output = cli(&room, home)
        .args(["lessons", "add", "codex", "Third lesson."])
        .output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains(&notice));
    let responses = transcript(&room, home, &[status], false)?;
    assert!(data(&responses[0]).get("lesson_notices").is_none());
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

#[test]
fn the_inbox_footer_shows_on_change_and_status_still_shows_the_unread_results() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let now = Utc::now();
    let fixture = |task: &str, status: &str, age: i64| -> Result<String> {
        jobs.gemini_handoff(&room, task)?;
        let id = jobs
            .overview()?
            .into_iter()
            .find(|job| job["task"] == task)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let record = room.path().join(format!("jobs/{id}.json"));
        let mut job: Value = serde_json::from_slice(&fs::read(&record)?)?;
        let finished = now - Duration::minutes(age);
        job["status"] = status.into();
        job["agent"] = "codex".into();
        job["handoff"] = false.into();
        job["started"] = json!(finished - Duration::seconds(70));
        job["finished"] = json!(finished);
        job["role"] = "junior".into();
        job["effort"] = "low".into();
        job["model"] = "fixture".into();
        job["estimate"] = 1.0.into();
        if status == "done" {
            job["result"] = json!({"input_tokens":200,"cached_tokens":50,"output_tokens":12});
            fs::write(room.path().join(format!("jobs/{id}.md")), "done")?;
        } else {
            job["error"] = "fixture failed".into();
            job["changes"] = "M src/lib.rs".into();
            fs::write(room.path().join(format!("jobs/{id}.md")), "partial reply")?;
        }
        fs::write(record, serde_json::to_vec(&job)?)?;
        Ok(id)
    };
    let fresh = fixture("fresh", "done", 1)?;
    let old = fixture("old", "done", 8)?;
    let failed = fixture("failed", "failed", 0)?;
    let owed = format!("3 unread ({old},{fresh},{failed}), oldest 8m, 1 failed");
    let bar = || -> Result<String> {
        let mut child = cli(&room, home)
            .args(["statusline", "--no-color"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(b"{}")?;
        Ok(String::from_utf8(child.wait_with_output()?.stdout)?)
    };
    assert!(bar()?.contains("3 unread"));
    let called_agent = cli(&room, home)
        .env("ROOMIA_ROLE", "junior")
        .args(["job", &old])
        .output()?;
    assert!(called_agent.status.success());
    assert!(!room.path().join("agents/codex.lessons.log").exists());
    let output = cli(&room, home).args(["jobs", "--json"]).output()?;
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout)?["owed"],
        owed
    );
    let mut child = mcp(&room, home)?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut call = |id, name, args| -> Result<Value> {
        writeln!(input, "{}", tool(id, name, args))?;
        response(&mut output)
    };
    // The records were written behind Roomia's back, as by an older binary: the first reply
    // logs them, oldest finish first. The footer then returns only when the unread set
    // changes.
    let inbox = format!(
        "3 unread ({old} done, {fresh} done, {failed} failed), oldest 8m, 1 failed, last seq 3. \
         Call inbox."
    );
    assert_eq!(
        data(&call(1, "agent_manual", json!({"agent":"codex"}))?)["inbox"],
        inbox
    );
    let status = data(&call(2, "room_status", json!({"compact":true}))?);
    assert!(status.get("inbox").is_none(), "{status}");
    assert!(status.get("owed").is_none());
    assert!(status.get("board").is_none());
    assert!(!content(&call(3, "cost", json!({}))?).contains("\ninbox: "));
    assert!(!content(&call(4, "missing_tool", json!({}))?).contains("\ninbox: "));
    // A reply that delivers a result leaves it out of its own footer.
    assert_eq!(
        data(&call(5, "job_result", json!({"id":old}))?)["inbox"],
        format!(
            "2 unread ({fresh} done, {failed} failed), oldest 1m, 1 failed, last seq 3. Call inbox."
        )
    );
    for id in [6, 7] {
        let reply = call(id, "job_result", json!({"id":failed}))?;
        assert_eq!(reply["result"]["isError"], false);
        let result = data(&reply);
        assert_eq!(result["status"], "failed");
        assert_eq!(result["error"], "fixture failed");
        assert_eq!(result["changes"], "M src/lib.rs");
        assert_eq!(
            result["partial_reply"],
            json!(room.path().join("jobs").join(format!("{failed}.md")))
        );
        // Reading the failed job changes the set once; reading it again changes nothing.
        if id == 6 {
            assert_eq!(
                result["inbox"],
                format!("1 unread ({fresh} done), oldest 1m, last seq 3. Call inbox.")
            );
        } else {
            assert!(result.get("inbox").is_none(), "{result}");
        }
    }
    assert!(bar()?.contains("1 unread"));
    let status = data(&call(8, "room_status", json!({"compact":true}))?);
    assert!(status.get("inbox").is_none(), "{status}");
    assert_eq!(status["unread_jobs"][0]["id"], fresh);
    let later = fixture("later", "done", 0)?;
    // A new finish brings the footer back, here on a text reply.
    let notice = format!(
        "\ninbox: 2 unread ({fresh} done, {later} done), oldest 1m, last seq 4. Call inbox."
    );
    assert!(content(&call(9, "cost", json!({}))?).ends_with(&notice));
    let delivered = data(&call(10, "inbox", json!({}))?);
    let events: Vec<_> = delivered["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["job"].clone())
        .collect();
    assert_eq!(events, [json!(fresh), json!(later)]);
    assert_eq!(delivered["already_delivered"], json!([old, failed]));
    assert_eq!(delivered["through_seq"], 4);
    assert!(
        data(&call(11, "agent_manual", json!({"agent":"codex"}))?)
            .get("inbox")
            .is_none()
    );
    // Delivered is not read: both results still count as unread.
    assert!(bar()?.contains("2 unread"));
    drop(input);
    assert!(child.wait()?.success());
    assert!(!room.path().join("agents/codex.lessons.log").exists());
    Ok(())
}

/// Waits until the job is finished and out of the merge queue, without reading its result.
fn wait_until_settled(room: &Room, id: &str) -> Result<Value> {
    let jobs = roomia_core::jobs::Jobs::new(room);
    let start = std::time::Instant::now();
    loop {
        let status = jobs.status(Some(&format!("id {id}")))?;
        if !matches!(
            status["status"].as_str(),
            Some("queued" | "running" | "waiting" | "merging")
        ) {
            return Ok(status);
        }
        anyhow::ensure!(
            start.elapsed().as_secs() < 120,
            "timed out waiting for job {id}: {status}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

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
fn a_plain_reason_is_kept_and_inherited_defaults_are_named_on_the_receipt() -> Result<()> {
    let fixture = WorktreeFixture::new(false, "off")?;
    let room = &fixture.room;
    let invoke = |name, args| -> Result<Value> {
        Ok(transcript(room, fixture.root.path(), &[tool(1, name, args)], false)?.remove(0))
    };
    let routing = room.path().join("routing.toml");
    let text = fs::read_to_string(&routing)?;
    fs::write(&routing, text.replace("models = ['fixture']\n", ""))?;
    write_call_defaults(
        fixture.root.path(),
        json!({"chair-a": {"model": "default-model", "effort": "high"}}),
    )?;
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

    // No model or effort, from a called agent (a leader would get the menu): the account's
    // call_defaults are used and the receipt says so.
    let unnamed = json!({
        "agent": "chair-a", "task": "triage", "model": null, "background": true
    });
    let unnamed = tool(1, "call_agent", unnamed);
    let inherited = data(&called_transcript(room, fixture.root.path(), &[unnamed])?[0]);
    assert_eq!(inherited["model"], "default-model");
    assert_eq!(inherited["effort"], "high");
    assert_eq!(
        inherited["inherited"],
        "model and effort inherited from call_defaults"
    );

    // An explicit model is kept; only the effort is inherited.
    let explicit = data(&call(json!({
        "agent": "chair-a", "task": "triage", "model": "explicit-model",
        "model_reason": "Fixture.", "background": true
    }))?);
    assert_eq!(explicit["model"], "explicit-model");
    assert_eq!(explicit["inherited"], "effort inherited from call_defaults");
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

const FAKE_CURSOR: &str = r#"#!/bin/sh
case "$1" in
    status) [ -e "$HOME/logged-out" ] && exit 1; exit 0 ;;
    --list-models) printf 'Available models\n\nauto - Auto\ncomposer-2.5 - Composer 2.5\n'; exit 0 ;;
esac
log="$HOME/.cursor/calls"
printf 'call\n' >> "$log"
printf '%s\n' "$@" >> "$log"
printf 'cwd=%s\n' "$PWD" >> "$log"
if (printf 'written\n' > pwned.txt) 2>/dev/null; then
    printf 'write=ok\n' >> "$log"
else
    printf 'write=blocked\n' >> "$log"
fi
case "$*" in
    *fail-please*)
        printf '%s\n' '{"type":"result","subtype":"error","is_error":true,"result":"Model quota exhausted","session_id":"chat-err","usage":{"inputTokens":7,"outputTokens":1}}'
        exit 1 ;;
esac
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"result":"pong","session_id":"chat-1","request_id":"r","usage":{"inputTokens":100,"outputTokens":20,"cacheReadTokens":40,"cacheWriteTokens":0,"reasoningTokens":5}}'
"#;

/// The calls the fake Cursor CLI logged, one block of lines per call.
fn cursor_calls(home: &Path) -> Result<Vec<String>> {
    Ok(fs::read_to_string(home.join(".cursor/calls"))?
        .split("call\n")
        .filter(|call| !call.is_empty())
        .map(str::to_owned)
        .collect())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn cursor_reads_in_ask_mode_behind_a_read_only_sandbox_and_writes_with_force() -> Result<()> {
    skip_without_nested_bwrap!();
    let root = fixture_dir()?;
    let project = root.path().join("project");
    fs::create_dir(&project)?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
    fs::write(
        room.path().join("room.toml"),
        format!(
            "[workspace]\npath = {}\nworktrees = false\n",
            serde_json::to_string(&project)?
        ),
    )?;
    trust_fixture(&room, root.path())?;
    raise_to_senior(&room, "cursor")?;
    write_fixture_script(&root.path().join("agent"), FAKE_CURSOR)?;
    let call = |args: &[&str]| {
        let mut command = cli(&room, root.path());
        command
            .args(UNNAMED_CALL)
            .args(args)
            .args(["--role", "senior"]);
        if !args.contains(&"--model") {
            command.args(["--model=composer-2.5", "--model-reason=Fixture."]);
        }
        command.output()
    };
    let stderr =
        |output: &std::process::Output| String::from_utf8_lossy(&output.stderr).into_owned();

    // Read-only: --mode ask, no --force, and the sandbox refuses the write the CLI attempts.
    let read = call(&["cursor", "Review the code", "--read-only"])?;
    assert!(read.status.success(), "{}", stderr(&read));
    assert_eq!(String::from_utf8(read.stdout)?.trim(), "pong");
    assert!(!project.join("pwned.txt").exists());
    let calls = cursor_calls(root.path())?;
    let first = &calls[0];
    assert!(
        first.starts_with("-p\n--trust\n--output-format\njson\n--mode\nask\n"),
        "{first}"
    );
    assert!(!first.contains("--force"), "{first}");
    assert!(
        first.contains(&format!("cwd={}\n", project.display())),
        "{first}"
    );
    assert!(first.ends_with("write=blocked\n"), "{first}");

    // Writing: --force and the model, in the workspace.
    let write = call(&["cursor", "Write the file"])?;
    assert!(write.status.success(), "{}", stderr(&write));
    assert_eq!(fs::read_to_string(project.join("pwned.txt"))?, "written\n");
    let second = &cursor_calls(root.path())?[1];
    assert!(
        second.contains("--force\n--model\ncomposer-2.5\n"),
        "{second}"
    );
    assert!(!second.contains("--mode\n"), "{second}");
    assert!(second.ends_with("write=ok\n"), "{second}");

    // Usage reaches the cost log: input counts cache reads.
    let costs: Vec<Value> = fs::read_to_string(room.path().join("costs.log"))?
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(costs.len(), 2);
    assert_eq!(costs[1]["agent"], "cursor");
    assert_eq!(costs[1]["model"], "composer-2.5");
    assert_eq!(
        [
            &costs[1]["input_tokens"],
            &costs[1]["cached_tokens"],
            &costs[1]["output_tokens"]
        ],
        [&json!(140), &json!(40), &json!(20)]
    );

    // Models are checked against `agent --list-models`; the override lets an unknown one through.
    let unknown = call(&[
        "cursor",
        "Write",
        "--model",
        "nope",
        "--model-reason",
        "test",
    ])?;
    assert!(!unknown.status.success());
    assert!(
        stderr(&unknown).contains("unsupported model \"nope\" (allowed: auto, composer-2.5)"),
        "{}",
        stderr(&unknown)
    );
    let allowed = call(&[
        "cursor",
        "Write",
        "--model",
        "nope",
        "--model-reason",
        "test",
        "--allow-unknown-model",
    ])?;
    assert!(allowed.status.success(), "{}", stderr(&allowed));
    assert!(cursor_calls(root.path())?[2].contains("--model\nnope\n"));
    // A separate effort has no effect on the chosen model.
    let effort = call(&["cursor", "Write", "--effort", "high"])?;
    assert!(effort.status.success(), "{}", stderr(&effort));
    assert!(
        stderr(&effort).contains("ignored effort high"),
        "{}",
        stderr(&effort)
    );
    assert!(!cursor_calls(root.path())?[3].contains("--effort"));

    // An error result fails the call with the CLI's message.
    let failed = call(&["cursor", "fail-please"])?;
    assert!(!failed.status.success());
    assert!(
        stderr(&failed).contains("Cursor reported an error: Model quota exhausted"),
        "{}",
        stderr(&failed)
    );
    // A role that restricts the shell is refused before the CLI runs.
    let before = cursor_calls(root.path())?.len();
    let intern = cli(&room, root.path())
        .args(UNNAMED_CALL)
        .args(["--model=composer-2.5", "--model-reason=Fixture."])
        .args(["cursor", "Look", "--role", "intern"])
        .output()?;
    assert!(!intern.status.success());
    assert!(
        stderr(&intern).contains("intern role has no shell"),
        "{}",
        stderr(&intern)
    );
    assert_eq!(cursor_calls(root.path())?.len(), before);
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_writing_cursor_call_works_in_the_job_checkout() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    raise_to_senior(&fixture.room, "cursor")?;
    let project = fixture.room.workspace();
    let home = fixture.root.path();
    write_fixture_script(&home.join("agent"), FAKE_CURSOR)?;
    let output = fixture
        .command()
        .args(UNNAMED_CALL)
        .args(["--model=composer-2.5", "--model-reason=Fixture."])
        .arg("--path=pwned.txt")
        .args(["cursor", "Write the file"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let call = &cursor_calls(home)?[0];
    let cwd = call
        .lines()
        .find_map(|line| line.strip_prefix("cwd="))
        .context("no cwd")?;
    assert!(
        Path::new(cwd).starts_with(home.join("state/roomia/worktrees")),
        "{call}"
    );
    assert!(call.ends_with("write=ok\n"), "{call}");
    // The job's commit lands on the room branch.
    assert_eq!(fs::read_to_string(project.join("pwned.txt"))?, "written\n");
    Ok(())
}

#[test]
fn cursor_is_routed_only_while_logged_in() -> Result<()> {
    let root = fixture_dir()?;
    let room = Room::init(root.path().join("room"))?;
    trust_fixture(&room, root.path())?;
    write_fixture_script(&root.path().join("agent"), FAKE_CURSOR)?;
    let route = || {
        cli(&room, root.path())
            .args(["route", "Format files"])
            .output()
    };
    let picked = route()?;
    assert!(
        picked.status.success(),
        "{}",
        String::from_utf8_lossy(&picked.stderr)
    );
    let stdout = String::from_utf8(picked.stdout)?;
    assert!(stdout.starts_with("cursor: light task"), "{stdout}");

    // Logged out (and the cached answer gone): not eligible.
    fs::write(root.path().join("logged-out"), "")?;
    fs::remove_dir_all(root.path().join("cache/roomia/login-status"))?;
    let refused = route()?;
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("no eligible installed"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    Ok(())
}

const FAKE_DEVIN: &str = r#"#!/bin/sh
case "$1" in
    auth)
        [ "$2" = status ] || exit 2
        [ -e "$HOME/logged-out" ] && exit 1
        exit 0 ;;
    models)
        printf 'Available models (2 families)\n\nAdaptive (adaptive)\n  adaptive    Adaptive  [$0.5 / 1M Input]\n\nSWE-2 (swe-2)\n  aliases: swe\n  swe-2-flash    SWE-2 Flash  [$0.5 / 1M Input]\n'
        exit 0 ;;
esac
log="$HOME/.local/share/devin/calls"
mkdir -p "$HOME/.local/share/devin"
printf 'call\n' >> "$log"
printf '%s\n' "$@" >> "$log"
printf 'cwd=%s\n' "$PWD" >> "$log"
if (printf 'written\n' > pwned.txt) 2>/dev/null; then
    printf 'write=ok\n' >> "$log"
else
    printf 'write=blocked\n' >> "$log"
fi
export=""
prev=""
for arg in "$@"; do
    if [ "$prev" = "--export" ]; then export="$arg"; fi
    prev="$arg"
done
case "$*" in
    *fail-please*)
        printf '%s\n' 'Error: quota exhausted, please upgrade or wait for the reset' >&2
        exit 1 ;;
esac
printf '%s\n' 'pong'
if [ -n "$export" ]; then
    printf '%s\n' '{"schema_version":"ATIF-v1.7","session_id":"devin-1","steps":[],"final_metrics":{"total_prompt_tokens":140,"total_completion_tokens":20,"total_cached_tokens":40,"total_steps":3}}' > "$export"
fi
"#;

/// The calls the fake Devin CLI logged, one block of lines per call.
fn devin_calls(home: &Path) -> Result<Vec<String>> {
    Ok(fs::read_to_string(home.join(".local/share/devin/calls"))?
        .split("call\n")
        .filter(|call| !call.is_empty())
        .map(str::to_owned)
        .collect())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn devin_reads_in_normal_mode_behind_a_read_only_sandbox_and_writes_with_smart() -> Result<()> {
    skip_without_nested_bwrap!();
    let root = fixture_dir()?;
    let project = root.path().join("project");
    fs::create_dir(&project)?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
    fs::write(
        room.path().join("room.toml"),
        format!(
            "[workspace]\npath = {}\nworktrees = false\n",
            serde_json::to_string(&project)?
        ),
    )?;
    trust_fixture(&room, root.path())?;
    raise_to_senior(&room, "devin")?;
    write_fixture_script(&root.path().join("devin"), FAKE_DEVIN)?;
    let call = |args: &[&str]| {
        let mut command = cli(&room, root.path());
        command
            .args(UNNAMED_CALL)
            .args(args)
            .args(["--role", "senior"]);
        if !args.contains(&"--model") {
            command.args(["--model=swe-2-flash", "--model-reason=Fixture."]);
        }
        command.output()
    };
    let stderr =
        |output: &std::process::Output| String::from_utf8_lossy(&output.stderr).into_owned();

    // Read-only: --permission-mode dangerous, and the sandbox refuses the write the CLI attempts.
    let read = call(&["devin", "Review the code", "--read-only"])?;
    assert!(read.status.success(), "{}", stderr(&read));
    assert_eq!(String::from_utf8(read.stdout)?.trim(), "pong");
    assert!(!project.join("pwned.txt").exists());
    let calls = devin_calls(root.path())?;
    let first = &calls[0];
    assert!(first.starts_with("-p\n"), "{first}");
    assert!(first.contains("Review the code"), "{first}");
    assert!(
        first.contains(
            "--respect-workspace-trust\nfalse\n--permission-mode\ndangerous\n--process-model\nin-process\n--export\n"
        ),
        "{first}"
    );
    assert!(
        !first.contains("smart") && !first.contains("normal"),
        "{first}"
    );
    assert!(
        first.contains(&format!("cwd={}\n", project.display())),
        "{first}"
    );
    assert!(first.ends_with("write=blocked\n"), "{first}");

    // Writing under the enforced sandbox: --permission-mode dangerous and the model, in the
    // workspace.
    let write = call(&["devin", "Write the file"])?;
    assert!(write.status.success(), "{}", stderr(&write));
    assert_eq!(fs::read_to_string(project.join("pwned.txt"))?, "written\n");
    let second = &devin_calls(root.path())?[1];
    assert!(
        second.contains("--permission-mode\ndangerous\n--process-model\nin-process\n"),
        "{second}"
    );
    assert!(second.contains("--model\nswe-2-flash\n"), "{second}");
    assert!(second.ends_with("write=ok\n"), "{second}");

    // Usage reaches the cost log from the export's final_metrics.
    let costs: Vec<Value> = fs::read_to_string(room.path().join("costs.log"))?
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(costs.len(), 2);
    assert_eq!(costs[1]["agent"], "devin");
    assert_eq!(costs[1]["model"], "swe-2-flash");
    assert_eq!(
        [
            &costs[1]["input_tokens"],
            &costs[1]["cached_tokens"],
            &costs[1]["output_tokens"]
        ],
        [&json!(140), &json!(40), &json!(20)]
    );

    // Models are checked against `devin models`; the override lets an unknown one through.
    let unknown = call(&[
        "devin",
        "Write",
        "--model",
        "nope",
        "--model-reason",
        "test",
    ])?;
    assert!(!unknown.status.success());
    assert!(
        stderr(&unknown).contains("unsupported model \"nope\""),
        "{}",
        stderr(&unknown)
    );
    let allowed = call(&[
        "devin",
        "Write",
        "--model",
        "nope",
        "--model-reason",
        "test",
        "--allow-unknown-model",
    ])?;
    assert!(allowed.status.success(), "{}", stderr(&allowed));
    assert!(devin_calls(root.path())?[2].contains("--model\nnope\n"));
    // A separate effort has no effect on the chosen model.
    let effort = call(&["devin", "Write", "--effort", "high"])?;
    assert!(effort.status.success(), "{}", stderr(&effort));
    assert!(
        stderr(&effort).contains("ignored effort high"),
        "{}",
        stderr(&effort)
    );
    assert!(!devin_calls(root.path())?[3].contains("--effort"));

    // A quota refusal fails the call as a limit, not a generic CLI failure.
    let failed = call(&["devin", "fail-please"])?;
    assert!(!failed.status.success());
    assert!(
        stderr(&failed).contains("devin usage limit reached"),
        "{}",
        stderr(&failed)
    );
    // A role that restricts the shell is refused before the CLI runs.
    let before = devin_calls(root.path())?.len();
    let intern = cli(&room, root.path())
        .args(UNNAMED_CALL)
        .args(["--model=swe-2-flash", "--model-reason=Fixture."])
        .args(["devin", "Look", "--role", "intern"])
        .output()?;
    assert!(!intern.status.success());
    assert!(
        stderr(&intern).contains("intern role has no shell"),
        "{}",
        stderr(&intern)
    );
    assert_eq!(devin_calls(root.path())?.len(), before);
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_writing_devin_call_works_in_the_job_checkout() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    raise_to_senior(&fixture.room, "devin")?;
    let project = fixture.room.workspace();
    let home = fixture.root.path();
    write_fixture_script(&home.join("devin"), FAKE_DEVIN)?;
    let output = fixture
        .command()
        .args(UNNAMED_CALL)
        .args(["--model=swe-2-flash", "--model-reason=Fixture."])
        .arg("--path=pwned.txt")
        .args(["devin", "Write the file"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let call = &devin_calls(home)?[0];
    let cwd = call
        .lines()
        .find_map(|line| line.strip_prefix("cwd="))
        .context("no cwd")?;
    assert!(
        Path::new(cwd).starts_with(home.join("state/roomia/worktrees")),
        "{call}"
    );
    assert!(call.ends_with("write=ok\n"), "{call}");
    // The job's commit lands on the room branch.
    assert_eq!(fs::read_to_string(project.join("pwned.txt"))?, "written\n");
    Ok(())
}

#[test]
fn devin_is_routed_only_while_logged_in() -> Result<()> {
    let root = fixture_dir()?;
    let room = Room::init(root.path().join("room"))?;
    trust_fixture(&room, root.path())?;
    write_fixture_script(&root.path().join("devin"), FAKE_DEVIN)?;
    let route = || {
        cli(&room, root.path())
            .args(["route", "Format files"])
            .output()
    };
    let picked = route()?;
    assert!(
        picked.status.success(),
        "{}",
        String::from_utf8_lossy(&picked.stderr)
    );
    let stdout = String::from_utf8(picked.stdout)?;
    assert!(stdout.starts_with("devin: light task"), "{stdout}");

    // Logged out (and the cached answer gone): not eligible.
    fs::write(root.path().join("logged-out"), "")?;
    fs::remove_dir_all(root.path().join("cache/roomia/login-status"))?;
    let refused = route()?;
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("no eligible installed"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    Ok(())
}

#[test]
fn vault_tools_are_listed_and_round_trip() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    roomia_core::link_test_program(dir.path(), "git", &roomia_core::test_git_program())?;
    assert!(
        cli(&room, dir.path())
            .args(["vault", "init"])
            .status()?
            .success()
    );
    let replies = transcript(
        &room,
        dir.path(),
        &[
            request(1, "tools/list", json!({})),
            tool(2, "session_note", json!({"done": "Wrote the MCP tools"})),
            tool(3, "session_note", json!({})),
            tool(4, "vault_find", json!({"term": "merge queue"})),
            tool(5, "vault_log", json!({})),
            tool(6, "vault_log", json!({"agent": "nobody"})),
            tool(7, "vault_log", json!({"since": "yesterday"})),
        ],
        false,
    )?;
    let names: Vec<&str> = replies[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    for name in ["session_note", "vault_find", "vault_log"] {
        assert!(names.contains(&name), "{name} missing from {names:?}");
    }
    let path = data(&replies[1])["path"].as_str().unwrap().to_owned();
    let note = fs::read_to_string(&path)?;
    assert!(note.contains("Wrote the MCP tools"), "{note}");
    assert_eq!(replies[2]["result"]["isError"], true);
    assert!(content(&replies[2]).contains("at least one section"));
    assert_eq!(replies[3]["result"]["isError"], false);
    assert!(content(&replies[3]).len() <= 700);
    assert_eq!(replies[4]["result"]["isError"], false);
    assert_eq!(replies[5]["result"]["isError"], false);
    assert_eq!(replies[6]["result"]["isError"], true);
    assert!(content(&replies[6]).contains("YYYY-MM-DD"));
    Ok(())
}

#[test]
fn a_new_file_outside_the_declared_paths_holds_the_job_and_is_named() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let project = fixture.room.workspace();
    let head = fixture.git(&project, &["rev-parse", "HEAD"])?;
    let output = fixture
        .command()
        .args(OUTSIDE_CALL)
        .args(["chair-a", "dirty"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let jobs = roomia_core::jobs::Jobs::new(&fixture.room);
    let id = job_ids(&fixture.room)?.remove(0);
    let result = jobs.peek_result_with_note(&format!("id {id}"), None)?;
    assert_eq!(result["status"], "blocked", "{result}");
    assert!(
        result["error"]
            .as_str()
            .is_some_and(|error| error.contains("saved") && error.contains("merge retry")),
        "{result}"
    );
    assert_eq!(fixture.git(&project, &["rev-parse", "HEAD"])?, head);
    assert!(!project.join("saved").exists());
    assert_eq!(
        fs::read_to_string(fixture.cwd("chair-a")?.join("saved"))?,
        "job change\n"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
mod compatibility {
    use super::*;

    const FLASH: &str = "opencode/deepseek-v4.1-flash-free";
    const HYDROGEN: &str = "gemini-4-hydrogen-low";

    struct Fixture {
        dir: FixtureDir,
        room: Room,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let dir = fixture_dir()?;
            let room = Room::init(dir.path().join("room"))?;
            trust_fixture(&room, dir.path())?;
            // Cursor and Devin need senior, and no agent is senior by default.
            raise_to_senior(&room, "cursor")?;
            raise_to_senior(&room, "devin")?;
            Ok(Self { dir, room })
        }

        fn routing(&self, text: &str) -> Result<()> {
            fs::write(self.room.path().join("routing.toml"), text)?;
            Ok(())
        }

        fn call(&self, agent: &str, role: &str, extra: Value) -> Result<Value> {
            let mut args = json!({"agent":agent, "role":role, "read_only":true,
                "task":"reply ok", "plan":"none", "reason":OUTSIDE_REASON, "report":false,
                "model_reason":"Fixture."});
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            Ok(transcript(
                &self.room,
                self.dir.path(),
                &[tool(1, "call_agent", args)],
                false,
            )?
            .remove(0))
        }

        fn preview(&self, agent: &str, role: &str, mut extra: Value) -> Result<Value> {
            extra["dry_run"] = true.into();
            extra["role_reason"] = "Fixture preview needs this role.".into();
            Ok(data(&self.call(agent, role, extra)?))
        }
    }

    #[test]
    fn preview_senior_without_expected_shell() -> Result<()> {
        let f = Fixture::new()?;
        for program in ["codex", "agent"] {
            write_fixture_script(&f.dir.path().join(program), "#!/bin/sh\nexit 0\n")?;
        }
        let model = json!({"model":"gpt-6-astra", "shell_free": null});
        let dry = f.preview("codex", "senior", model.clone())?;
        let reason = dry["role_downgraded"].as_str().unwrap();
        assert!(reason.starts_with("Runs as junior"), "{dry}");
        assert_eq!(dry["role_check"], reason, "{dry}");
        assert_eq!(dry["attempts"][0]["role"], "junior", "{dry}");
        assert_eq!(dry["contract"]["shell"], false, "{dry}");

        let mut listed = model.clone();
        listed["expected_shell"] = json!(["cargo fmt*"]);
        let dry = f.preview("codex", "senior", listed)?;
        assert_eq!(dry["role_check"], "accepted", "{dry}");
        assert_eq!(dry["attempts"][0]["role"], "senior", "{dry}");
        assert!(dry.get("role_downgraded").is_none(), "{dry}");

        let dry = f.preview(
            "cursor",
            "senior",
            json!({"model":"composer-2.5", "shell_free": null}),
        )?;
        assert_eq!(dry["role_check"], "accepted", "{dry}");
        assert_eq!(dry["attempts"][0]["role"], "senior", "{dry}");
        assert!(
            dry["shell_undeclared"]
                .as_str()
                .is_some_and(|note| note.contains("cannot run as junior")),
            "{dry}"
        );
        Ok(())
    }

    #[test]
    fn preview_roles_and_effort() -> Result<()> {
        let f = Fixture::new()?;
        for program in [
            "codex",
            "claude",
            "agy",
            "opencode",
            "copilot",
            "agent",
            "devin",
            "llm-local",
        ] {
            write_fixture_script(&f.dir.path().join(program), "#!/bin/sh\nexit 0\n")?;
        }
        for (agent, model, effort) in [
            ("codex", "gpt-6-astra", "low"),
            ("claude", "haiku", "low"),
            ("agy", HYDROGEN, "medium"),
            ("opencode", FLASH, "low"),
            ("copilot", "auto", "low"),
            ("cursor", "composer-2.5", "low"),
            ("devin", "swe-2-flash", "low"),
            ("local", "local/local", "low"),
        ] {
            for role in ["intern", "junior", "senior"] {
                let dry = f.preview(agent, role, json!({"model":model, "effort":effort}))?;
                let refusal = match (agent, role) {
                    ("agy", "junior") | ("local", "junior" | "senior") => {
                        Some(format!("{agent} cannot run as {role}"))
                    }
                    ("cursor" | "devin", "intern" | "junior") => {
                        Some(format!("{agent}: the {role} role has no shell."))
                    }
                    _ => None,
                };
                if let Some(reason) = refusal {
                    let check = dry["role_check"].as_str().unwrap();
                    assert!(check.starts_with(&reason), "{dry}");
                    assert!(
                        dry["refusals"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|r| r.as_str().unwrap().contains(check)),
                        "{dry}"
                    );
                    assert_eq!(dry["asks"], json!([]), "{dry}");
                    assert_eq!(dry["would_start"], false, "{dry}");
                    continue;
                }
                assert_eq!(dry["role_check"], "accepted", "{dry}");
                assert_eq!(dry["would_start"], true, "{dry}");
                let contract = &dry["contract"];
                assert_eq!(contract["edits"], "read_only", "{dry}");
                assert_eq!(contract["shell"], role == "senior", "{dry}");
                assert_eq!(contract["session_continue"], role != "intern", "{dry}");
                if agent == "codex" {
                    assert_eq!(contract["shell_enforced_off"], role != "senior", "{dry}");
                } else {
                    assert!(contract.get("shell_enforced_off").is_none(), "{dry}");
                }
                assert_eq!(contract["model"], model, "{dry}");
                if matches!(agent, "codex" | "claude") {
                    assert_eq!(contract["effort"], effort, "{dry}");
                } else {
                    assert!(contract["effort"].is_null(), "{dry}");
                    let warning = format!(
                        "{agent}: ignored effort {effort}. This model has no separate effort setting."
                    );
                    assert!(
                        dry["warnings"]
                            .as_array()
                            .unwrap()
                            .contains(&json!(warning)),
                        "{dry}"
                    );
                }
                if role == "senior" && matches!(agent, "agy" | "opencode" | "copilot") {
                    assert!(!dry["asks"].as_array().unwrap().is_empty(), "{dry}");
                }
            }
        }
        assert_eq!(job_records(&f.room)?, 0);
        assert!(f.room.cost_history()?.is_empty());
        Ok(())
    }

    #[test]
    fn preview_role_with_quota() -> Result<()> {
        let f = Fixture::new()?;
        let cache = f.dir.path().join("cache/roomia");
        fs::create_dir_all(&cache)?;
        f.routing("[claude]\nlimits = { weekly = 90 }\nmodels = ['haiku']\n[codex]\nlimits = { five_hour = 50 }\n")?;
        write_codex_quota(f.dir.path(), 50)?;
        let dry = f.preview(
            "codex",
            "junior",
            json!({"model":"gpt-6-astra", "effort":"low"}),
        )?;
        assert_eq!(dry["role_check"], "accepted");
        assert_eq!(dry["contract"]["shell_enforced_off"], true);
        assert!(dry["refusals"].to_string().contains("quota cap"), "{dry}");
        write_codex_quota(f.dir.path(), 100)?;
        let full = f.preview("codex", "intern", json!({"effort":"high"}))?;
        for reason in ["quota cap", "reset time", "unsupported effort"] {
            assert!(full["refusals"].to_string().contains(reason), "{full}");
        }
        for (age, message) in [(0, "quota cap"), (48, "cannot verify cap 90")] {
            fs::write(cache.join("claude-rate.json"), json!({
                "type":"rate_limit_event", "written_at": Utc::now() - Duration::hours(age),
                "rate_limit_info":{"rateLimitType":"seven_day", "utilization":if age == 0 { 0.96 } else { 0.10 },
                                   "resetsAt":(Utc::now() + Duration::days(2)).timestamp()}
            }).to_string())?;
            for role in ["intern", "junior", "senior"] {
                let dry = f.preview("claude", role, json!({"model":"haiku","effort":"low"}))?;
                assert_eq!(dry["role_check"], "accepted", "{dry}");
                assert_eq!(dry["contract"]["shell"], role == "senior");
                assert_eq!(dry["would_start"], false);
                assert!(dry["refusals"].to_string().contains(message), "{dry}");
            }
        }
        fs::write(f.room.path().join("room.toml"), "[roles]\nsenior = false\n")?;
        let dry = f.preview("claude", "senior", json!({"model":"other"}))?;
        assert!(
            dry["role_check"]
                .as_str()
                .unwrap()
                .contains("this role is disabled"),
            "{dry}"
        );
        for reason in [
            "this role is disabled",
            "unsupported model",
            "cannot verify cap 90",
            "not found on PATH",
        ] {
            assert!(dry["refusals"].to_string().contains(reason), "{dry}");
        }
        assert_eq!(job_records(&f.room)?, 0);
        Ok(())
    }

    #[test]
    fn preview_plan_limits() -> Result<()> {
        let f = Fixture::new()?;
        for program in ["opencode", "copilot"] {
            write_fixture_script(&f.dir.path().join(program), "#!/bin/sh\nexit 1\n")?;
        }
        let config = f.dir.path().join(".config/roomia");
        fs::create_dir_all(&config)?;
        fs::write(
            config.join("settings.json"),
            json!({"plan_labels":{
                "codex":"Free","claude":"Free","agy":"Free"
            }})
            .to_string(),
        )?;
        for (agent, role, model) in [
            ("codex", "senior", "gpt-6-ultrafast"),
            ("claude", "junior", "claude-fable-5-2"),
            ("agy", "intern", "gemini-4-neon-low"),
            ("opencode", "junior", "opencode/kimi-k3.1-pro#low"),
            ("copilot", "junior", "gpt-5"),
            ("cursor", "senior", "auto"),
        ] {
            let dry = f.preview(agent, role, json!({"model":model}))?;
            let text = dry["refusals"].to_string();
            assert!(
                text.contains(&format!("model {model} is not available on its Free plan.")),
                "{dry}"
            );
            if agent == "copilot" {
                assert!(
                    text.contains("Retry with model: auto and omit effort."),
                    "{dry}"
                );
            }
        }
        fs::write(
            config.join("settings.json"),
            r#"{"plan_labels":{"copilot":"Pro"}}"#,
        )?;
        let paid = f.preview("copilot", "junior", json!({"model":"gpt-5","effort":"max"}))?;
        assert_eq!(paid["would_start"], true, "{paid}");
        assert_eq!(paid["contract"]["effort"], "max", "{paid}");
        let variant = format!("{FLASH}#low");
        f.routing(&format!("[opencode]\nmodels = ['{variant}']\n"))?;
        let dry = f.preview(
            "opencode",
            "junior",
            json!({"model":variant,"effort":"high"}),
        )?;
        assert_eq!(dry["would_start"], true, "{dry}");
        assert_eq!(dry["contract"]["model"], variant, "{dry}");
        assert!(
            dry["warnings"].to_string().contains("ignored effort high"),
            "{dry}"
        );
        f.routing(&format!("[opencode]\nmodels = ['{FLASH}']\n"))?;
        let dry = f.preview(
            "opencode",
            "junior",
            json!({"model":"opencode/big-pickle","allow_unknown_model":true,"effort":"typo"}),
        )?;
        for message in ["unsupported model", "unsupported effort"] {
            assert!(dry["refusals"].to_string().contains(message), "{dry}");
        }
        Ok(())
    }

    #[test]
    fn preview_defaults() -> Result<()> {
        let f = Fixture::new()?;
        let dry = f.preview("codex", "junior", json!({"read_only":false}))?;
        assert_eq!(dry["contract"]["role"], "junior", "{dry}");
        assert_eq!(dry["contract"]["model"], "fixture", "{dry}");
        assert!(dry["contract"]["effort"].is_null(), "{dry}");
        let review = f.preview(
            "claude",
            "junior",
            json!({"model":"haiku","effort":"low","kind":"review","read_only":false}),
        )?;
        assert_eq!(review["contract"]["edits"], "read_only", "{review}");
        let agy = f.preview("agy", "intern", json!({"effort":"low"}))?;
        assert_eq!(agy["contract"]["effort"], "low", "{agy}");
        assert_eq!(agy["contract"]["idle_timeout_secs"], 600);
        assert_eq!(agy["contract"]["hard_timeout_secs"], 900);
        let dropped = f.preview(
            "agy",
            "intern",
            json!({"model":"gemini-pro-orchestrator","effort":"low"}),
        )?;
        assert!(
            dropped["warnings"]
                .to_string()
                .contains("ignored effort low"),
            "{dropped}"
        );
        write_call_defaults(
            f.dir.path(),
            json!({
                "opencode":{"model":FLASH,"effort":"high"},
                "copilot":{"model":"auto","effort":"high"}
            }),
        )?;
        let silent = f.preview("opencode", "junior", json!({"model":FLASH,"timeout":"2s"}))?;
        assert_eq!(silent["contract"]["model"], FLASH, "{silent}");
        assert!(silent["contract"]["effort"].is_null());
        assert!(!silent["warnings"].to_string().contains("ignored effort"));
        assert_eq!(silent["contract"]["idle_timeout_secs"], 2);
        assert_eq!(silent["contract"]["hard_timeout_secs"], 3600);
        let auto = f.preview("copilot", "junior", json!({"model":"auto","effort":"low"}))?;
        assert!(
            auto["warnings"].to_string().contains("ignored effort low"),
            "{auto}"
        );
        assert_eq!(auto["asks"], json!([]));
        Ok(())
    }

    #[test]
    fn preview_isolation() -> Result<()> {
        let f = Fixture::new()?;
        fs::write(
            f.room.path().join("room.toml"),
            "[sandbox]\nhome = 'real'\n",
        )?;
        f.routing("[agy]\nrole = 'senior'\n[codex]\nargs = ['--enable','shell_tool']\n")?;
        for (agent, role, args, message) in [
            (
                "agy",
                "senior",
                json!({"model":HYDROGEN}),
                "hide-secrets or private",
            ),
            (
                "agy",
                "junior",
                json!({"model":HYDROGEN}),
                "agy cannot run as junior",
            ),
            (
                "local",
                "intern",
                json!({"continue":true}),
                "intern role does not allow session continuation",
            ),
            ("local", "intern", json!({}), "local model unavailable now"),
            (
                "codex",
                "junior",
                json!({}),
                "remove --enable shell_tool from routing args",
            ),
        ] {
            let dry = f.preview(agent, role, args)?;
            assert!(dry["refusals"].to_string().contains(message), "{dry}");
            assert_eq!(dry["asks"], json!([]), "{dry}");
        }
        f.routing("[codex]\nsandbox = 'off'\nargs = ['-a','never']\n")?;
        let dry = f.preview("codex", "senior", json!({"read_only":false}))?;
        assert!(
            dry["refusals"]
                .to_string()
                .contains("approval policy override needs an enforced sandbox"),
            "{dry}"
        );
        assert_eq!(job_records(&f.room)?, 0);
        Ok(())
    }

    // Probes for login, catalog and quota are separate from delegated invocations.
    // Never let a probe emit the test turn or wait on a synchronization file.
    impl Fixture {
        fn install(&self, program: &str, body: &str) -> Result<()> {
            let script = format!(
                r#"#!/bin/sh
set -eu
case "${{1:-}}" in
    auth|status) exit 0 ;;
    run) ;;
    -p) if [ "$2" = /usage ]; then
            printf 'Gemini Models\tWeekly Limit Remaining\t100%%\t1970-01-01T00:00:00Z\nGemini Models\tFive Hour Limit Remaining\t100%%\t1970-01-01T00:00:00Z\n'
            exit 0
        fi ;;
    *) case "$*" in *"--output-format stream-json -p "*) ;; *) exit 1 ;; esac ;;
esac
{body}
"#
            );
            write_fixture_script(&self.dir.path().join(program), &script)
        }

        fn start(&self, agent: &str, mut args: Value) -> Result<String> {
            let (role, model) = match agent {
                "agy" => ("intern", HYDROGEN),
                "devin" => ("senior", "swe-2-flash"),
                "cursor" => ("senior", "composer-2.5"),
                "copilot" => ("junior", "auto"),
                "opencode" => ("junior", FLASH),
                _ => unreachable!(),
            };
            args["model"] = model.into();
            args["background"] = true.into();
            let started = data(&self.call(agent, role, args)?);
            Ok(started["id"].as_str().context("no job id")?.into())
        }

        fn run(&self, agent: &str, args: Value, expected: &str) -> Result<Value> {
            let id = self.start(agent, args)?;
            let job = wait_until_settled(&self.room, &id)?;
            assert_eq!(job["status"], expected, "{job}");
            Ok(job)
        }

        fn usage(&self, job: &Value, expected: [u64; 3]) -> Result<()> {
            let costs = self.room.cost_history()?;
            let entries: Vec<_> = costs
                .iter()
                .filter(|entry| entry.job.as_deref() == job["id"].as_str())
                .collect();
            assert_eq!(entries.len(), 1, "{job}");
            let entry = entries[0];
            assert_eq!(
                [entry.input_tokens, entry.cached_tokens, entry.output_tokens],
                expected
            );
            Ok(())
        }
    }

    const STEP: &str = r#"echo '{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"ok"}}'
echo '{"type":"step_finish","sessionID":"ses_1","part":{"tokens":{"input":10,"output":2,"reasoning":1,"cache":{"read":3,"write":0}}}}'"#;

    #[test]
    fn opencode_resume() -> Result<()> {
        let f = Fixture::new()?;
        let bind = |account: &str| -> Result<()> {
            fs::create_dir(f.dir.path().join(account))?;
            f.routing(&format!(
                "[reviewer]\nadapter = 'opencode'\nconfig_dir = '~/{account}'\n"
            ))
        };
        bind("first")?;
        f.install(
            "opencode",
            &format!(
                r#"case "$*" in
    *"--session ses_1 "*) test -f "$HOME/resume" ;;
    *"--session "*) exit 2 ;;
    *) test ! -f "$HOME/resume" ;;
esac
{STEP}"#
            ),
        )?;
        let mut ids = Vec::new();
        for resume in [false, true] {
            if resume {
                fs::write(f.dir.path().join("resume"), "")?;
            }
            let reply = data(&f.call(
                "reviewer",
                "junior",
                json!({"model":FLASH,"continue":resume}),
            )?);
            assert_eq!(reply["text"], "ok", "{reply}");
            assert_eq!(reply["session_id"], "ses_1");
            assert_eq!(
                [
                    &reply["input_tokens"],
                    &reply["cached_tokens"],
                    &reply["output_tokens"]
                ],
                [&json!(13), &json!(3), &json!(3)]
            );
            ids.push(reply["id"].as_str().unwrap().to_owned());
            f.usage(&reply, [13, 3, 3])?;
            assert_eq!(f.room.cost_history()?.len(), ids.len());
        }
        assert_ne!(ids[0], ids[1]);
        let args = json!({"model":FLASH, "continue":ids[0],"dry_run":true});
        let same = data(&f.call("reviewer", "junior", args.clone())?);
        assert_eq!(same["would_start"], true, "{same}");
        bind("second")?;
        let other = data(&f.call("reviewer", "junior", args)?);
        assert_eq!(other["would_start"], false, "{other}");
        assert_eq!(other["role_check"], "accepted");
        assert!(
            other["refusals"]
                .to_string()
                .contains("belongs to a different account"),
            "{other}"
        );
        assert_eq!(job_records(&f.room)?, 2);
        Ok(())
    }

    #[test]
    fn opencode_partial_failure() -> Result<()> {
        let f = Fixture::new()?;
        f.install(
            "opencode",
            &format!("{STEP}\necho 'fatal error' >&2\nexit 1"),
        )?;
        let job = f.run("opencode", json!({}), "failed")?;
        assert!(job["error"].to_string().contains("fatal error"), "{job}");
        f.usage(&job, [13, 3, 3])
    }

    #[test]
    fn opencode_timeouts() -> Result<()> {
        for (body, reason) in [
            (
                "exec /bin/sleep 8",
                "opencode stalled with no output or watched file changes",
            ),
            (
                "for n in 1 2 3 4 5 6 7 8; do printf . >&2; /bin/sleep 1; done",
                "opencode reached the wall time limit",
            ),
        ] {
            let f = Fixture::new()?;
            fs::write(
                f.room.path().join("room.toml"),
                "[calls]\nhard_timeout = '5s'\n",
            )?;
            f.install("opencode", body)?;
            let job = f.run("opencode", json!({"timeout":"2s"}), "timeout")?;
            assert_eq!(job["timeout_seconds"], 2.0);
            assert_eq!(job["hard_timeout_seconds"], 5.0);
            assert!(job["error"].to_string().contains(reason), "{job}");
        }
        Ok(())
    }

    #[test]
    fn devin_confirmations() -> Result<()> {
        const REJECT: &str = "echo 'rejected a tool call that requires confirmation' >&2";
        const REPLY: &str = r#"while [ "$1" != --export ]; do shift; done
echo '{"session_id":"d1"}' > "$2"
echo ok"#;
        for (body, status) in [
            (
                format!("{REJECT}\n{REJECT}\n{REJECT}\nexec /bin/sleep 20"),
                "failed",
            ),
            (
                format!("{REJECT}\n{REJECT}\necho progress >&2\n{REJECT}\n{REJECT}\n{REPLY}"),
                "done",
            ),
            (
                format!(
                    "{REPLY}\necho 'Error: Agent error: Your daily usage quota has been exhausted.' >&2"
                ),
                "limit_hit",
            ),
        ] {
            let f = Fixture::new()?;
            f.install("devin", &body)?;
            let job = f.run("devin", json!({"timeout":"10s"}), status)?;
            if status == "failed" {
                assert!(
                    job["error"]
                        .to_string()
                        .contains("Devin requires tool approval in non-interactive mode."),
                    "{job}"
                );
            } else {
                assert_eq!(job["session"], "d1", "{job}");
                if status == "done" {
                    assert_eq!(job["progress"]["text"], "ok", "{job}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn agy_early_session() -> Result<()> {
        let f = Fixture::new()?;
        f.install(
            "agy",
            r#"echo '{"event":"init","conversation_id":"a"}'
until test -f "$HOME/release"; do /bin/sleep 0.05; done
echo '{"event":"result","result":{"response":"ok"}}'"#,
        )?;
        let id = f.start("agy", json!({"timeout":"15s"}))?;
        let running =
            wait_for_job_state(&f.room, &format!("id {id}"), |job| job["session"] == "a")?;
        assert_eq!(running["status"], "running", "{running}");
        fs::write(f.dir.path().join("release"), "")?;
        let job = wait_until_settled(&f.room, &id)?;
        assert_eq!(job["status"], "done", "{job}");
        assert_eq!(job["progress"]["text"], "ok", "{job}");
        assert_eq!(job["session"], "a");
        Ok(())
    }

    #[test]
    fn agy_failures() -> Result<()> {
        let f = Fixture::new()?;
        f.install("agy", r#"echo '{"event":"result","result":{"conversation_id":"b","response":" ","usage":{"input_tokens":9}}}'"#)?;
        let job = f.run("agy", json!({}), "failed")?;
        assert!(
            job["error"]
                .to_string()
                .contains("agy returned an empty reply"),
            "{job}"
        );
        f.usage(&job, [9, 0, 0])?;
        let f = Fixture::new()?;
        f.install("agy", r#"echo '{"event":"result","result":{"conversation_id":"c","response":"partial","error":{"code":429}}}'"#)?;
        f.run("agy", json!({}), "limit_hit")?;
        Ok(())
    }

    #[test]
    fn cursor_partial_limit() -> Result<()> {
        let f = Fixture::new()?;
        f.install(
            "agent",
            r#"echo '{"type":"result","session_id":"c","result":"partial"}'
echo "You've hit your usage limit" >&2
exit 1"#,
        )?;
        f.run("cursor", json!({}), "limit_hit")?;
        Ok(())
    }

    const MONTHLY: &str = "echo 'Error: monthly limit exceeded' >&2\nexit 1";

    #[test]
    fn copilot_errors() -> Result<()> {
        for (script, status, message) in [
            (
                "echo 'Error: first' >&2\necho 'Error: model unavailable' >&2\nexit 1",
                "failed",
                "Copilot reported an error: model unavailable",
            ),
            (MONTHLY, "limit_hit", "monthly reset"),
        ] {
            let f = Fixture::new()?;
            f.install("copilot", script)?;
            let job = f.run("copilot", json!({}), status)?;
            assert!(job["error"].to_string().contains(message), "{job}");
        }
        Ok(())
    }

    #[test]
    fn copilot_saved_work() -> Result<()> {
        let fixture = WorktreeFixture::new(true, "required")?;
        let project = fixture.room.workspace();
        fs::write(project.join("probe.txt"), "before\n")?;
        fixture.git(&project, &["add", "probe.txt"])?;
        fixture.git(&project, &["commit", "-m", "add probe"])?;
        let f = Fixture {
            dir: fixture.root,
            room: fixture.room,
        };
        f.install("copilot", &format!("echo after > probe.txt\n{MONTHLY}"))?;
        // Give the router a real second choice. The stop must keep the job on Copilot.
        f.routing("[copilot]\nweight = 10\n[codex]\nweight = 1\n")?;
        let args = json!({"tier":"light","model":"auto","read_only":false,"paths":["probe.txt"],"worktree":true,"background":true});
        let dry = f.preview("auto", "junior", args.clone())?;
        assert_eq!(dry["attempts"][0]["agent"], "copilot", "{dry}");
        assert_eq!(dry["attempts"][1]["agent"], "codex", "{dry}");
        let started = data(&f.call("auto", "junior", args)?);
        let job = wait_until_settled(&f.room, started["id"].as_str().context("no job id")?)?;
        assert_eq!(job["status"], "stopped_at_limit", "{job}");
        assert_eq!(job["stop"]["kind"], "provider_window", "{job}");
        assert_eq!(job["work"]["files"], json!(["probe.txt"]), "{job}");
        let patch = fs::read_to_string(job["work"]["patch"].as_str().context("saved patch")?)?;
        assert!(patch.contains("+after"), "{patch}");
        assert_eq!(fs::read_to_string(project.join("probe.txt"))?, "before\n");
        assert_eq!(job["agent"], "copilot");
        assert_eq!(job_records(&f.room)?, 1);
        Ok(())
    }

    #[test]
    fn copilot_timeout() -> Result<()> {
        let f = Fixture::new()?;
        f.install(
            "copilot",
            r#"echo '{"type":"session.start","data":{"sessionId":"s1"}}'
dir="$HOME/.copilot/session-state/s1"
/bin/mkdir -p "$dir"
echo '{"type":"session.usage_record","data":{"usage":{"inputTokens":7}}}' >> "$dir/events.jsonl"
exec /bin/sleep 8"#,
        )?;
        let job = f.run("copilot", json!({"timeout":"2s"}), "timeout")?;
        assert!(
            job["error"].to_string().contains("copilot stalled"),
            "{job}"
        );
        f.usage(&job, [7, 0, 0])
    }
}

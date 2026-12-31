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
                arguments
                    .entry("model_reason")
                    .or_insert_with(|| json!("Fixture."));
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
    // The fake agents run without a human. Give their fixture choices direct
    // marks. Tests of the approval path supply their own settings instead.
    let config = dir.path().join(".config/roomia");
    fs::create_dir_all(&config)?;
    let mut accounts = json!({});
    for account in [
        "codex",
        "codex2",
        "codex3",
        "claude",
        "claude2",
        "claude-alt",
        "opencode",
        "agy",
        "cursor",
        "devin",
        "copilot",
        "chair-a",
        "chair-b",
        "chair-reader",
        "reviewer",
    ] {
        accounts[account] = json!({
            "models": {"fixture": "direct", "opencode/iceman-free": "direct"},
            "efforts": {"low":"direct", "medium":"direct", "high":"direct", "xhigh":"direct", "max":"direct"}
        });
    }
    for (account, models) in [
        (
            "codex",
            &[
                "default-model",
                "new-model",
                "example/codex",
                "example/cli",
                "gpt-6-astra",
                // Auto retries carry the primary's named model to Codex.
                "auto",
                "opencode/big-pickle",
            ][..],
        ),
        ("codex2", &["second-model"]),
        ("claude", &["haiku"]),
        ("cursor", &["composer-2.5", "nope"]),
        ("devin", &["swe-2-flash", "nope"]),
        ("agy", &["gemini-4-hydrogen-low"]),
        ("copilot", &["auto"]),
        (
            "opencode",
            &[
                "opencode/deepseek-v4.1-flash-free",
                "opencode/big-pickle",
                "nvidia/moonshotai/kimi-k3.1-pro",
                "cheapllm/model-1#high",
            ],
        ),
        ("reviewer", &["opencode/deepseek-v4.1-flash-free"]),
    ] {
        for model in models {
            accounts[account]["models"][*model] = "direct".into();
        }
    }
    fs::write(
        config.join("settings.json"),
        json!({"model_permissions":{"accounts": accounts}}).to_string(),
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

#[path = "mcp/accounts.rs"]
mod accounts;
#[path = "mcp/agy.rs"]
mod agy;
#[path = "mcp/calls.rs"]
mod calls;
#[cfg(target_os = "linux")]
#[path = "mcp/compatibility.rs"]
mod compatibility;
#[path = "mcp/cursor.rs"]
mod cursor;
#[path = "mcp/devin.rs"]
mod devin;
#[path = "mcp/init.rs"]
mod init;
#[path = "mcp/jobs.rs"]
mod jobs;
#[path = "mcp/leader.rs"]
mod leader;
#[path = "mcp/leader_calls.rs"]
mod leader_calls;
#[path = "mcp/lessons.rs"]
mod lessons;
#[path = "mcp/mail.rs"]
mod mail;
#[path = "mcp/merge_review.rs"]
mod merge_review;
#[path = "mcp/opencode.rs"]
mod opencode;
#[path = "mcp/plans.rs"]
mod plans;
#[path = "mcp/quota.rs"]
mod quota;
#[path = "mcp/resume.rs"]
mod resume;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[path = "mcp/rooms_rename.rs"]
mod rooms_rename;
#[path = "mcp/routing.rs"]
mod routing;
#[path = "mcp/trust.rs"]
mod trust;
#[path = "mcp/vault.rs"]
mod vault;
#[path = "mcp/workspace_locks.rs"]
mod workspace_locks;
#[path = "mcp/worktrees.rs"]
mod worktrees;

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
    // `roomia trust` needs the user's own terminal, which a test does not have.
    let _state = TestStateHome::set(fixture.join("state"));
    roomia_core::trust::set(&room.workspace(), true)?;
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

fn data(reply: &Value) -> Value {
    assert_eq!(reply["result"]["isError"], false, "{}", content(reply));
    serde_json::from_str(content(reply)).unwrap()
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
                "[workspace]\npath = {}\n{worktrees}\n[protect]\npaths = ['protected']\n[leader]\nmax_unread = 100\n[admission]\nenabled = false\n[room]\nchairs = 4\n[merge]\nreview = 'none'\n",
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
    # A failed check is silent; the trace on stderr names it.
    set -x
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
# The prompt alone: the role's instructions are among the other arguments.
for prompt do :; done
case "$prompt" in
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
        let mut command = cli(&self.room, self.root.path());
        command.env("ROOMIA_TEST_REVIEW_STDERR", "1");
        command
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

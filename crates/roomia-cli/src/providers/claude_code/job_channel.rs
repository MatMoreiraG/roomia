//! Claude Code's channel for finished-job notices: `roomia mcp --claude-channel`, started by
//! `roomia lead` for a Claude Code leader, sends `notifications/claude/channel` events listing
//! background jobs that finished.
//!
//! Claude Code loads a channel only from a plugin (`--channels plugin:…`) or, behind a
//! confirmation screen, from a server in its own MCP config (a project `.mcp.json` or its local
//! scope; `--dangerously-load-development-channels server:…`), not from `--mcp-config`. So
//! `roomia lead` installs the local `roomia-channel` plugin (`channel_plugin`) or, on a version
//! before [`PLUGIN_VERSION`] or when that fails, registers `roomia` in local scope with
//! `claude mcp`. Both run with the leader's config dir and in the folder the leader starts in.

use std::{
    collections::HashSet,
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use roomia_core::{adapter::capture, jobs::Jobs, leader_switch, room::Room};
use serde_json::{Value, json};

use super::channel_plugin;
use crate::lead::McpServer;

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const BATCH_WINDOW: Duration = Duration::from_millis(750);

/// The hidden `roomia mcp` option that turns the channel on.
pub(crate) const FLAG: &str = "--claude-channel";

#[derive(clap::Args, Debug)]
pub(crate) struct Flags {
    #[arg(long, hide = true)]
    pub(crate) claude_channel: bool,
}

/// Only Claude Code takes the channel.
pub(crate) fn client_takes_it(client: Option<&str>) -> bool {
    client == Some("claude-code")
}

/// The server capability that declares the channel.
pub(crate) fn capability() -> Value {
    json!({"claude/channel": {}})
}

/// The leader instruction when the channel is on.
pub(crate) const INSTRUCTION: &str = "\nWhen Claude Code loads Roomia as a channel, its events list finished background job IDs and statuses. Read a result with job_result using the selector 'id <job ID>'.";

/// `claude mcp get` checks the server's connection, which can take a while.
const MCP_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// The first version with `--dangerously-load-development-channels`.
const SERVER_VERSION: (u32, u32, u32) = (2, 1, 80);
/// The earliest version on which `--channels` was seen loading the local plugin without the
/// development-channels screen (checked by hand on 2.1.341; earlier ones were not tried).
const PLUGIN_VERSION: (u32, u32, u32) = (2, 1, 341);

/// How `roomia lead` loads the channel for a Claude Code leader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Channel {
    /// No job notices: roomia's server comes by `--mcp-config`.
    Off,
    /// The `roomia-channel` plugin, by `--channels`.
    Plugin,
    /// The local-scope `roomia` entry, by `--dangerously-load-development-channels`.
    Server,
}

/// For callers that only say on or off: on is the registered local-scope entry.
impl From<bool> for Channel {
    fn from(on: bool) -> Self {
        if on { Self::Server } else { Self::Off }
    }
}

/// Sets up the channel before `roomia lead` starts Claude Code, with `base` as the leader's
/// program, environment and folder, and `home` for roomia's data dir. When `wanted`, installs the
/// plugin (then removes a leftover local entry of ours) or, before [`PLUGIN_VERSION`] or when
/// that fails, registers roomia's local-scope entry, and returns which is in place; when both
/// fail, says so in one line and the launch goes on without notices. Otherwise removes a leftover
/// entry of ours and disables the plugin in this folder, so neither can notify or name another
/// room.
pub(crate) fn prepare(base: &Command, server: &McpServer, wanted: bool, home: &Path) -> Channel {
    let version = if wanted {
        version(base.get_program())
    } else {
        None
    };
    let Some(version) = version.filter(|version| *version >= SERVER_VERSION) else {
        if let Err(reason) = remove_leftover(base, server) {
            eprintln!("roomia: could not check for a leftover roomia channel entry: {reason}");
        }
        channel_plugin::disable_leftover(base);
        return Channel::Off;
    };
    if version >= PLUGIN_VERSION {
        match channel_plugin::ensure(base, home) {
            Ok(()) => {
                if let Err(reason) = remove_leftover(base, server) {
                    eprintln!("roomia: could not remove the old roomia channel entry: {reason}");
                }
                return Channel::Plugin;
            }
            Err(reason) => eprintln!(
                "roomia: could not set up the Roomia channel plugin ({reason}); \
                 using the development channel flag, which asks for confirmation"
            ),
        }
    }
    match register(base, server) {
        Ok(()) => Channel::Server,
        Err(reason) => {
            eprintln!("roomia: starting without job notices: {reason}");
            Channel::Off
        }
    }
}

fn version(program: &OsStr) -> Option<(u32, u32, u32)> {
    // The research preview flags are deliberately hidden from Claude Code's help.
    let mut probe = Command::new(program);
    probe.arg("--version");
    let output = capture(probe, Duration::from_secs(3)).ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut parts = stdout.split_whitespace().next()?.split('.');
    Some((
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ))
}

/// The `roomia` server Claude Code would use in the leader's folder, from `claude mcp get`.
#[derive(Debug, PartialEq)]
struct Entry {
    local: bool,
    /// Started as `roomia ... mcp`.
    roomia: bool,
    /// Registered by `roomia lead`, with the channel flag.
    ours: bool,
}

fn register(base: &Command, server: &McpServer) -> Result<(), String> {
    match entry(base, server)? {
        Some(entry) if !entry.roomia => {
            return Err(
                "Claude Code already has an MCP server named roomia that is not Roomia; \
                 it was left as it is"
                    .into(),
            );
        }
        Some(Entry { local: true, .. }) => remove(base)?,
        _ => {}
    }
    let mut args = server.args.clone();
    args.as_array_mut()
        .expect("MCP arguments")
        .push(json!(FLAG));
    let mut channel_env = server.env.clone();
    if env::var_os("ROOMIA_APP").is_some()
        && let Ok(path) = env::var("ROOMIA_APP_RECORD")
    {
        channel_env["ROOMIA_APP_RECORD"] = json!(path);
    }
    let config = json!({
        "type": "stdio", "command": server.exe, "args": args, "env": channel_env,
    });
    claude_mcp(
        base,
        &[
            "add-json",
            "--scope",
            "local",
            "roomia",
            &config.to_string(),
        ],
    )
}

fn remove_leftover(base: &Command, server: &McpServer) -> Result<(), String> {
    match entry(base, server)? {
        Some(Entry {
            local: true,
            ours: true,
            ..
        }) => remove(base),
        _ => Ok(()),
    }
}

fn remove(base: &Command) -> Result<(), String> {
    claude_mcp(base, &["remove", "--scope", "local", "roomia"])
}

fn entry(base: &Command, server: &McpServer) -> Result<Option<Entry>, String> {
    let output = run_mcp(base, &["get", "roomia"])?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.success() {
        return Ok(Some(parse_entry(&stdout, &server.exe)));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if format!("{stdout}\n{stderr}")
        .to_lowercase()
        .contains("no mcp server")
    {
        return Ok(None);
    }
    Err(format!(
        "`claude mcp get roomia` failed: {}",
        first_line(&stderr, &stdout)
    ))
}

/// Reads `claude mcp get` output. Anything not recognized counts as not Roomia, so it is kept.
fn parse_entry(text: &str, exe: &str) -> Entry {
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.trim().strip_prefix(name)?.strip_prefix(':'))
            .map(str::trim)
    };
    let local = field("Scope").is_some_and(|scope| scope.starts_with("Local"));
    let args = field("Args")
        .map(|args| args.split_whitespace().collect::<Vec<_>>())
        .unwrap_or_default();
    let roomia = field("Command").is_some_and(|command| {
        command == exe || Path::new(command).file_name() == Some(OsStr::new("roomia"))
    }) && args.contains(&"mcp");
    Entry {
        local,
        roomia,
        ours: roomia && args.contains(&FLAG),
    }
}

/// Runs `claude mcp ARGS` like the leader; an error names the command and its first output line.
fn claude_mcp(base: &Command, args: &[&str]) -> Result<(), String> {
    let output = run_mcp(base, args)?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "`claude mcp {}` failed: {}",
        args[..args.len().min(4)].join(" "),
        first_line(
            &String::from_utf8_lossy(&output.stderr),
            &String::from_utf8_lossy(&output.stdout)
        )
    ))
}

fn run_mcp(base: &Command, args: &[&str]) -> Result<roomia_core::adapter::Output, String> {
    let mut words = vec!["mcp"];
    words.extend(args);
    run_claude(base, &words)
}

/// `claude ARGS` with the leader's program, environment and folder, so it uses the leader's
/// config dir and local scope.
pub(crate) fn run_claude(
    base: &Command,
    args: &[&str],
) -> Result<roomia_core::adapter::Output, String> {
    let mut cmd = Command::new(base.get_program());
    for (key, value) in base.get_envs() {
        match value {
            Some(value) => cmd.env(key, value),
            None => cmd.env_remove(key),
        };
    }
    if let Some(dir) = base.get_current_dir() {
        cmd.current_dir(dir);
    }
    cmd.args(args);
    capture(cmd, MCP_COMMAND_TIMEOUT).map_err(|error| {
        format!(
            "`claude {}` did not run: {error}",
            args[..args.len().min(2)].join(" ")
        )
    })
}

pub(crate) fn first_line<'a>(stderr: &'a str, stdout: &'a str) -> &'a str {
    stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("no output")
}

/// Sends the leader the job events of the room's event log it has not acknowledged: those after
/// the leader cursor (moved only by MCP `inbox`) whose result it has not read, as `Jobs::inbox`
/// lists them. A channel notice delivers but does not acknowledge, so the cursor stays and a new
/// connection (Claude Code reconnecting, a restarted server) sends every such event again. Within
/// one connection an event is sent once: `sent` is the highest `seq` whose notice was written.
/// A job someone is actively waiting on is left to that wait.
pub(crate) fn watch(room: &Room, closed: &AtomicBool, write: &impl Fn(Option<Value>) -> bool) {
    // `roomia lead` sets the variable empty for the plugin when no app record is in use.
    let _channel = env::var_os("ROOMIA_APP_RECORD")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .and_then(|path| leader_switch::hold_channel(&path).ok());
    let jobs = Jobs::new(room);
    let mut sent = 0;
    let mut notified_switches = HashSet::new();
    let mut deadline = None;
    while !closed.load(Ordering::Relaxed) {
        if let Some(request) = leader_switch::pending(room)
            && notified_switches.insert(request.id)
        {
            let content = leader_switch::handoff_instruction(&request.to);
            write(Some(json!({
                "jsonrpc": "2.0",
                "method": "notifications/claude/channel",
                "params": {"content": content},
            })));
        }
        if let Ok(inbox) = jobs.inbox(false) {
            let ready = inbox
                .unread
                .into_iter()
                .filter(|event| {
                    event.seq > sent
                        && event
                            .job
                            .as_deref()
                            .is_some_and(|id| !jobs.actively_waited_on(id))
                })
                .collect::<Vec<_>>();
            if !ready.is_empty() {
                deadline.get_or_insert_with(|| Instant::now() + BATCH_WINDOW);
            }
            if deadline.is_some_and(|time| Instant::now() >= time) {
                deadline = None;
                // Use the latest inbox so jobs read or dismissed during the batch disappear.
                if !ready.is_empty() && !closed.load(Ordering::Relaxed) {
                    let mut content = String::from("Background jobs finished:");
                    for event in &ready {
                        content.push('\n');
                        content.push_str(&event.line);
                    }
                    let delivered = write(Some(json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/claude/channel",
                        "params": {"content": content},
                    })));
                    if delivered {
                        sent = ready.iter().map(|event| event.seq).fold(sent, u64::max);
                    }
                }
            }
        }
        thread::park_timeout(POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(text: &str) -> Entry {
        parse_entry(text, "/opt/bin/roomia")
    }

    #[test]
    fn reads_which_roomia_server_claude_mcp_get_shows() {
        let ours = "roomia:\n  Scope: Local config (private to you in this project)\n  \
                    Status: ✓ Connected\n  Type: stdio\n  Command: /old/roomia\n  \
                    Args: --room /r/.roomia mcp --claude-channel\n  Environment:\n    \
                    ROOMIA_LEADER=claude\n";
        assert_eq!(
            entry(ours),
            Entry {
                local: true,
                roomia: true,
                ours: true
            }
        );
        let user = "roomia:\n  Scope: User config (available in all your projects)\n  \
                    Command: /opt/bin/roomia\n  Args: --room /r mcp\n";
        assert_eq!(
            entry(user),
            Entry {
                local: false,
                roomia: true,
                ours: false
            }
        );
        for other in [
            "roomia:\n  Scope: Local config\n  Command: npx\n  Args: some-server mcp\n",
            "roomia:\n  Scope: Local config\n  Type: http\n  URL: https://example.com/mcp\n",
            "roomia:\n  Scope: Local config\n  Command: /bin/roomia\n  Args: status\n",
            "something else entirely",
        ] {
            assert!(!entry(other).roomia, "{other}");
            assert!(!entry(other).ours, "{other}");
        }
    }
}

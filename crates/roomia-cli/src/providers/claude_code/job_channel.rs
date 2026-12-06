//! Claude Code's channel for finished-job notices: `roomia mcp --claude-channel`, started by
//! `roomia lead` for a Claude Code leader, sends `notifications/claude/channel` events listing
//! background jobs that finished.
//!
//! Claude Code loads a channel only from a server in its own MCP config (a project `.mcp.json` or
//! its local scope), not from `--mcp-config`. So `roomia lead` registers `roomia` in local scope
//! with `claude mcp`, run with the leader's config dir and in the folder the leader starts in.

use std::{
    collections::HashSet,
    ffi::OsStr,
    path::Path,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use roomia_core::{
    adapter::capture,
    jobs::Jobs,
    leader_switch,
    room::Room,
    view::{self, Mode, Options},
};
use serde_json::{Value, json};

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

/// Sets up the channel before `roomia lead` starts Claude Code, with `base` as the leader's
/// program, environment and folder. When `wanted`, registers roomia's local-scope entry and
/// returns whether it is in place; on failure says so in one line and the launch goes on without
/// notices. Otherwise removes a leftover entry of ours so it cannot notify or name another room.
pub(crate) fn prepare(base: &Command, server: &McpServer, wanted: bool) -> bool {
    let supported = wanted && channel_supported(base.get_program());
    let result = if supported {
        register(base, server)
    } else {
        remove_leftover(base, server)
    };
    match result {
        Ok(()) => supported,
        Err(reason) if supported => {
            eprintln!("roomia: starting without job notices: {reason}");
            false
        }
        Err(reason) => {
            eprintln!("roomia: could not check for a leftover roomia channel entry: {reason}");
            false
        }
    }
}

fn channel_supported(program: &OsStr) -> bool {
    // The research preview flags are deliberately hidden from Claude Code's help.
    let mut probe = Command::new(program);
    probe.arg("--version");
    let Ok(output) = capture(probe, Duration::from_secs(3)) else {
        return false;
    };
    output.status.success()
        && String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .next()
            .and_then(|version| {
                let mut parts = version.split('.');
                Some((
                    parts.next()?.parse::<u32>().ok()?,
                    parts.next()?.parse::<u32>().ok()?,
                    parts.next()?.parse::<u32>().ok()?,
                ))
            })
            .is_some_and(|version| version >= (2, 1, 80))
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
    let config = json!({
        "type": "stdio", "command": server.exe, "args": args, "env": server.env,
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

/// `claude mcp ARGS` with the leader's program, environment and folder, so it uses the leader's
/// config dir and local scope.
fn run_mcp(base: &Command, args: &[&str]) -> Result<roomia_core::adapter::Output, String> {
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
    cmd.arg("mcp").args(args);
    capture(cmd, MCP_COMMAND_TIMEOUT)
        .map_err(|error| format!("`claude mcp {}` did not run: {error}", args[0]))
}

fn first_line<'a>(stderr: &'a str, stdout: &'a str) -> &'a str {
    stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("no output")
}

pub(crate) fn watch(
    room: &Room,
    closed: &AtomicBool,
    started: DateTime<Utc>,
    write: &impl Fn(Option<Value>),
) {
    let jobs = Jobs::new(room);
    let mut notified = HashSet::new();
    let mut notified_switches = HashSet::new();
    let mut first_scan = true;
    let mut deadline = None;
    while !closed.load(Ordering::Relaxed) {
        if let Some(request) = leader_switch::pending(room)
            && notified_switches.insert(request.id)
        {
            let content = format!(
                "Leader switch requested: {} will take over. Before the handoff: read every \
                 finished job result you have not read and dismiss each finished job (job_dismiss). \
                 Then write the handoff to deliverables/handoff-leader.md (open work, rules, \
                 messages, quota, files), and call handoff_done. Do not start new jobs.",
                request.to
            );
            write(Some(json!({
                "jsonrpc": "2.0",
                "method": "notifications/claude/channel",
                "params": {"content": content},
            })));
        }
        let unread = view::unread_jobs(
            room,
            &Options {
                now: Utc::now(),
                mode: Mode::ReadOnly,
                progress_bytes: 0,
            },
        );
        if let Ok(unread) = unread {
            if first_scan {
                // A dead runner has no recorded finish time. The read-only view uses the
                // scan time for its projection, so ignore dead runners from before startup.
                notified.extend(
                    unread
                        .iter()
                        .filter(|job| job.stale && !job.handoff)
                        .map(|job| job.id.clone()),
                );
                first_scan = false;
            }
            let ready = unread
                .into_iter()
                .filter(|job| {
                    job.finished.is_some_and(|finished| finished > started)
                        && !notified.contains(&job.id)
                        && !jobs.actively_waited_on(&job.id)
                })
                .collect::<Vec<_>>();
            if !ready.is_empty() {
                deadline.get_or_insert_with(|| Instant::now() + BATCH_WINDOW);
            }
            if deadline.is_some_and(|time| Instant::now() >= time) {
                deadline = None;
                // Use the latest view so jobs read or dismissed during the batch disappear.
                if !ready.is_empty() && !closed.load(Ordering::Relaxed) {
                    let mut content = String::from("Background jobs finished:");
                    for job in ready {
                        let status = json!(job.status);
                        let status = status.as_str().expect("job status is a string");
                        content.push_str(&format!("\n{}: {}", job.id, status.replace('_', " ")));
                        notified.insert(job.id);
                    }
                    write(Some(json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/claude/channel",
                        "params": {"content": content},
                    })));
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

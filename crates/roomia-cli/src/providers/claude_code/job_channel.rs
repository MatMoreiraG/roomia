//! Claude Code's channel for finished-job notices: `roomia mcp --claude-channel`, started by
//! `roomia lead` for a Claude Code leader, sends `notifications/claude/channel` events listing
//! background jobs that finished.
//!
//! Claude Code loads a channel only from a plugin (`--channels plugin:…`) or, behind a
//! confirmation screen, from a server in its own MCP config (a project `.mcp.json` or its local
//! scope; `--dangerously-load-development-channels server:…`), not from `--mcp-config`. So
//! `roomia lead` installs the local `roomia` plugin (`channel_plugin`) or, on a version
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
    /// The `roomia` plugin, by `--channels`.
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

/// The `roomia` server Claude Code would use in the leader's folder, from `claude mcp get`, with
/// what is needed to register it again elsewhere or put it back.
#[derive(Debug, Default, PartialEq)]
struct Entry {
    local: bool,
    /// Started as `roomia ... mcp`.
    roomia: bool,
    /// Registered by `roomia lead`, with the channel flag.
    ours: bool,
    /// `stdio`, `http` or `sse`, as shown.
    server_type: Option<String>,
    command: Option<String>,
    url: Option<String>,
    args: Vec<String>,
    env: Vec<(String, String)>,
    /// The room after `--room`.
    room_arg: Option<String>,
}

impl Entry {
    /// The entry as `claude mcp add-json` takes it.
    fn config(&self) -> Option<Value> {
        if let Some(command) = &self.command {
            let env: serde_json::Map<String, Value> = self
                .env
                .iter()
                .map(|(key, value)| (key.clone(), json!(value)))
                .collect();
            return Some(json!({
                "type": self.server_type.clone().unwrap_or_else(|| "stdio".into()),
                "command": command,
                "args": self.args,
                "env": env,
            }));
        }
        let url = self.url.as_ref()?;
        Some(json!({
            "type": self.server_type.clone().unwrap_or_else(|| "http".into()),
            "url": url,
        }))
    }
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
        Some(Entry {
            local: true,
            ours: false,
            ..
        }) => {
            return Err(
                "Claude Code has a local MCP server named roomia that roomia lead did not \
                 register; it was left as it is"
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
    entry_with(base, &server.exe)
}

fn entry_with(base: &Command, exe: &str) -> Result<Option<Entry>, String> {
    let output = run_mcp(base, &["get", "roomia"])?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.success() {
        return Ok(Some(parse_entry(&stdout, exe)));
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
    let command = field("Command").filter(|command| !command.is_empty());
    let roomia = command.is_some_and(|command| {
        command == exe || Path::new(command).file_name() == Some(OsStr::new("roomia"))
    }) && args.contains(&"mcp");
    let room_arg = args
        .iter()
        .position(|arg| *arg == "--room")
        .and_then(|at| args.get(at + 1))
        .map(|room| (*room).to_owned());
    Entry {
        local,
        roomia,
        ours: roomia && args.contains(&FLAG),
        server_type: field("Type")
            .filter(|kind| !kind.is_empty())
            .map(str::to_lowercase),
        command: command.map(str::to_owned),
        url: field("URL")
            .filter(|url| !url.is_empty())
            .map(str::to_owned),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        env: parse_env(text),
        room_arg,
    }
}

/// The `KEY=VALUE` lines indented under `Environment:`.
fn parse_env(text: &str) -> Vec<(String, String)> {
    fn indent(line: &str) -> usize {
        line.len() - line.trim_start().len()
    }
    let mut lines = text.lines();
    let Some(header) = lines.by_ref().find(|line| line.trim() == "Environment:") else {
        return Vec::new();
    };
    let depth = indent(header);
    lines
        .take_while(|line| !line.trim().is_empty() && indent(line) > depth)
        .filter_map(|line| line.trim().split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

/// What `roomia room rename` keeps for one Claude Code account so the move can be undone: the
/// local `roomia` entries before the move at both folders, whether ours was at the old one, and
/// the channel plugin's settings at both folders.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct ChannelAccountJournal {
    pub account: String,
    pub old_cwd: PathBuf,
    pub new_cwd: PathBuf,
    pub prior_old_mcp: Option<Value>,
    pub prior_new_mcp: Option<Value>,
    pub had_ours_at_old: bool,
    pub old_plugin: channel_plugin::PluginSnapshot,
    pub new_plugin: Option<channel_plugin::PluginSnapshot>,
}

fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (a.canonicalize(), b.canonicalize()),
            (Ok(a), Ok(b)) if a == b
        )
}

fn current_exe_text() -> String {
    env::current_exe()
        .map(|exe| exe.display().to_string())
        .unwrap_or_default()
}

/// The Claude Code leader for `account` running in `cwd`, or `None` for another program.
fn claude_base(account: &str, cwd: &Path) -> Result<Option<Command>, String> {
    let lead = crate::lead::resolve(account).map_err(|error| format!("{account}: {error:#}"))?;
    Ok((lead.service == "claude").then(|| crate::lead::base_command(&lead, cwd)))
}

fn add_json(base: &Command, config: &Value) -> Result<(), String> {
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

fn remove_ours(base: &Command) -> Result<(), String> {
    match entry_with(base, &current_exe_text())? {
        Some(Entry {
            local: true,
            ours: true,
            ..
        }) => remove(base),
        _ => Ok(()),
    }
}

/// `config` with `--room` naming `room`, and `exe` as its command when it has none.
fn repoint(config: &Value, room: &Path, exe: &Path) -> Value {
    let mut config = config.clone();
    if let Some(args) = config["args"].as_array_mut()
        && let Some(at) = args.iter().position(|arg| arg.as_str() == Some("--room"))
        && at + 1 < args.len()
    {
        args[at + 1] = json!(room.display().to_string());
    }
    if config.get("command").is_none() {
        config["command"] = json!(exe.display().to_string());
    }
    config
}

/// Step 2 of a managed rename, before anything changes and while `old_cwd` exists: record, for
/// each Claude Code account, the local `roomia` entry at `old_cwd`, whether it is ours for
/// `old_room`, and the channel plugin's settings there. Changes nothing.
pub(crate) fn pre_move_channel(
    accounts: &[String],
    old_room: &Path,
    old_cwd: &Path,
    _home: &Path,
) -> Result<Vec<ChannelAccountJournal>, String> {
    let exe = current_exe_text();
    let mut journals = Vec::new();
    for account in accounts {
        let Some(base) = claude_base(account, old_cwd)? else {
            continue;
        };
        let found = entry_with(&base, &exe)?.filter(|entry| entry.local);
        let had_ours_at_old = found.as_ref().is_some_and(|entry| {
            entry.ours
                && entry
                    .room_arg
                    .as_deref()
                    .is_some_and(|room| same_path(Path::new(room), old_room))
        });
        journals.push(ChannelAccountJournal {
            account: account.clone(),
            old_cwd: old_cwd.to_owned(),
            new_cwd: old_cwd.to_owned(),
            prior_old_mcp: found.as_ref().and_then(Entry::config),
            prior_new_mcp: None,
            had_ours_at_old,
            old_plugin: channel_plugin::snapshot(&base)?,
            new_plugin: None,
        });
    }
    Ok(journals)
}

/// Step 3 of a managed rename, before the folders move: remove our local `roomia` entry for the
/// old room and the plugin's enablement at `old_cwd`. Other MCP servers and settings stay.
pub(crate) fn clear_old_channel(journals: &[ChannelAccountJournal]) -> Result<(), String> {
    for journal in journals {
        let Some(base) = claude_base(&journal.account, &journal.old_cwd)? else {
            continue;
        };
        if journal.had_ours_at_old {
            remove_ours(&base)?;
        }
        channel_plugin::clear_for_move(&base)?;
    }
    Ok(())
}

/// Step 5 of a managed rename, once `new_cwd` exists: record what is at `new_cwd`, register our
/// entry there again with `--room new_room`, and enable the plugin again where it was enabled.
pub(crate) fn post_move_channel(
    journals: &mut [ChannelAccountJournal],
    new_room: &Path,
    new_cwd: &Path,
    exe: &Path,
    home: &Path,
) -> Result<(), String> {
    let exe_text = exe.display().to_string();
    for journal in journals.iter_mut() {
        journal.new_cwd = new_cwd.to_owned();
        let Some(base) = claude_base(&journal.account, new_cwd)? else {
            continue;
        };
        let found = entry_with(&base, &exe_text)?.filter(|entry| entry.local);
        journal.prior_new_mcp = found.as_ref().and_then(Entry::config);
        journal.new_plugin = Some(channel_plugin::snapshot(&base)?);
        if journal.had_ours_at_old
            && let Some(prior) = &journal.prior_old_mcp
        {
            match &found {
                Some(entry) if !entry.ours => {
                    return Err(format!(
                        "{} has a local MCP server named roomia that roomia lead did not \
                         register; it was left as it is",
                        new_cwd.display()
                    ));
                }
                Some(_) => remove(&base)?,
                None => {}
            }
            add_json(&base, &repoint(prior, new_room, exe))?;
        }
        if journal.old_plugin.roomia_enabled {
            channel_plugin::ensure(&base, home)?;
        }
    }
    Ok(())
}

/// Step 6 of a managed rename, after the folders moved back: remove what [`post_move_channel`]
/// added at the new folder (while it still exists), put the old entries back at the old folder,
/// and restore the plugin settings. Goes on after a failure and reports every one.
pub(crate) fn rollback_channel(journals: &[ChannelAccountJournal]) -> Result<(), String> {
    let mut problems = Vec::new();
    for journal in journals.iter().rev() {
        let lead = match crate::lead::resolve(&journal.account) {
            Ok(lead) if lead.service == "claude" => lead,
            Ok(_) => continue,
            Err(error) => {
                problems.push(format!("{}: {error:#}", journal.account));
                continue;
            }
        };
        let moved = !same_path(&journal.new_cwd, &journal.old_cwd);
        if moved && journal.new_cwd.is_dir() {
            let base = crate::lead::base_command(&lead, &journal.new_cwd);
            if journal.had_ours_at_old {
                problems.extend(remove_ours(&base).err());
                if let Some(prior) = &journal.prior_new_mcp {
                    problems.extend(add_json(&base, prior).err());
                }
            }
            if let Some(plugin) = &journal.new_plugin {
                problems.extend(channel_plugin::restore(plugin).err());
            }
        } else if moved && journal.had_ours_at_old {
            problems.push(format!(
                "the roomia entry registered for {} could not be removed: the folder no longer \
                 exists",
                journal.new_cwd.display()
            ));
        }
        let base = crate::lead::base_command(&lead, &journal.old_cwd);
        if journal.had_ours_at_old
            && let Some(prior) = &journal.prior_old_mcp
        {
            match entry_with(&base, &current_exe_text()) {
                Ok(Some(entry)) if entry.local && !entry.ours => problems.push(format!(
                    "{} has a local MCP server named roomia that roomia lead did not register; \
                     the old entry was not put back",
                    journal.old_cwd.display()
                )),
                Ok(found) => {
                    let removed = match found {
                        Some(entry) if entry.local => remove(&base),
                        _ => Ok(()),
                    };
                    match removed.and_then(|()| add_json(&base, prior)) {
                        Ok(()) => {}
                        Err(reason) => problems.push(reason),
                    }
                }
                Err(reason) => problems.push(reason),
            }
        }
        problems.extend(channel_plugin::restore(&journal.old_plugin).err());
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the channel settings were only partly restored: {}",
            problems.join("; ")
        ))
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

    fn kind(entry: &Entry) -> (bool, bool, bool) {
        (entry.local, entry.roomia, entry.ours)
    }

    const OURS: &str = "roomia:\n  Scope: Local config (private to you in this project)\n  \
                        Status: ✓ Connected\n  Type: stdio\n  Command: /old/roomia\n  \
                        Args: --room /r/.roomia mcp --claude-channel\n  Environment:\n    \
                        ROOMIA_LEADER=claude\n    ROOMIA_APP_RECORD=/a/b\n\n\
                        To remove this server, run: claude mcp remove \"roomia\" -s local\n";

    #[test]
    fn reads_which_roomia_server_claude_mcp_get_shows() {
        assert_eq!(kind(&entry(OURS)), (true, true, true));
        let user = "roomia:\n  Scope: User config (available in all your projects)\n  \
                    Command: /opt/bin/roomia\n  Args: --room /r mcp\n";
        assert_eq!(kind(&entry(user)), (false, true, false));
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

    #[test]
    fn keeps_what_is_needed_to_register_the_entry_again_at_the_new_room() {
        let ours = entry(OURS);
        assert_eq!(ours.room_arg.as_deref(), Some("/r/.roomia"));
        assert_eq!(
            ours.env,
            [
                ("ROOMIA_LEADER".to_owned(), "claude".to_owned()),
                ("ROOMIA_APP_RECORD".to_owned(), "/a/b".to_owned()),
            ]
        );
        let config = ours.config().unwrap();
        assert_eq!(
            config,
            json!({
                "type": "stdio",
                "command": "/old/roomia",
                "args": ["--room", "/r/.roomia", "mcp", FLAG],
                "env": {"ROOMIA_LEADER": "claude", "ROOMIA_APP_RECORD": "/a/b"},
            })
        );
        let moved = repoint(
            &config,
            Path::new("/s/.roomia"),
            Path::new("/opt/bin/roomia"),
        );
        assert_eq!(moved["args"], json!(["--room", "/s/.roomia", "mcp", FLAG]));
        assert_eq!(moved["command"], "/old/roomia");
        assert_eq!(moved["env"], config["env"]);

        let http = entry("roomia:\n  Scope: Local config\n  Type: http\n  URL: https://x/mcp\n");
        assert_eq!(
            http.config(),
            Some(json!({"type": "http", "url": "https://x/mcp"}))
        );
    }
}

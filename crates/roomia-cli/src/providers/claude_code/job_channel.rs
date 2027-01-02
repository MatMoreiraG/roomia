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
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant, SystemTime},
};

use roomia_core::{
    adapter::capture,
    events::{Event, Kind},
    jobs::{InboxPoll, Jobs},
    leader_mail, leader_switch,
    room::Room,
    statusline::{Config as StatuslineConfig, NoticeVerbosity},
};
use serde_json::{Value, json};

use super::channel_plugin;
use crate::lead::McpServer;

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const BATCH_WINDOW: Duration = Duration::from_millis(750);
/// How often the unanswered-review scan runs when no job record or room setting changed: a
/// review can also come due by the clock alone (`[merge] unanswered_after`).
const REVIEW_RESCAN: Duration = Duration::from_secs(5);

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
    let version = if wanted { version(base) } else { None };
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

fn version(base: &Command) -> Option<(u32, u32, u32)> {
    // The research preview flags are deliberately hidden from Claude Code's help.
    let mut probe = Command::new(base.get_program());
    // `base` has no arguments of its own, only those that start the program (an npm shim's).
    probe.args(base.get_args()).arg("--version");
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
    #[cfg(any(
        test,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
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
        .map(|args| {
            // Claude displays argv joined by spaces. Roomia's channel has fixed arguments,
            // so its room path can be recovered even when it contains spaces.
            if let Some(room) = args
                .strip_prefix("--room ")
                .and_then(|args| args.strip_suffix(" mcp --claude-channel"))
            {
                return vec!["--room", room, "mcp", FLAG];
            }
            args.split_whitespace().collect()
        })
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

#[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
mod rename {
    use std::collections::BTreeSet;

    use anyhow::{Context, Result};
    use roomia_core::{
        leaders,
        room_locator::{RenameParticipant, RoomLocation},
    };

    use super::*;

    const CONFIG_DIR: &str = "CLAUDE_CONFIG_DIR";

    /// Only the local entry owned by this room and its plugin project state are journaled.
    #[derive(serde::Serialize, serde::Deserialize)]
    struct ChannelAccountJournal {
        account: String,
        old_cwd: PathBuf,
        new_cwd: PathBuf,
        new_room: PathBuf,
        old_config_dir: Option<PathBuf>,
        new_config_dir: Option<PathBuf>,
        new_registry: PathBuf,
        prior_old_mcp: Option<Value>,
        old_plugin: channel_plugin::PluginSnapshot,
    }

    pub(crate) struct ClaudeChannelRename;

    impl RenameParticipant for ClaudeChannelRename {
        fn prepare(&self, locations: &[&RoomLocation]) -> Result<Option<Value>> {
            let dir = leaders::directory()?;
            let mut journals = Vec::new();
            for location in locations {
                journals.extend(pre_move_channel(&dir, location).map_err(anyhow::Error::msg)?);
            }
            if journals.is_empty() {
                return Ok(None);
            }
            Ok(Some(serde_json::to_value(journals)?))
        }

        fn clear(&self, snapshot: &Value) -> Result<()> {
            clear_old_channel(&serde_json::from_value::<Vec<_>>(snapshot.clone())?)
                .map_err(anyhow::Error::msg)
        }

        fn restore(&self, snapshot: &Value) -> Result<()> {
            rollback_channel(&serde_json::from_value::<Vec<_>>(snapshot.clone())?)
                .map_err(anyhow::Error::msg)
        }

        fn finish(&self, snapshot: &Value) -> Result<()> {
            post_move_channel(&serde_json::from_value::<Vec<_>>(snapshot.clone())?)
                .map_err(anyhow::Error::msg)
        }
    }

    fn same_path(a: &Path, b: &Path) -> bool {
        a == b
            || matches!((roomia_core::platform::os::fs::canonicalize(a), roomia_core::platform::os::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
    }

    fn current_exe_text() -> String {
        env::current_exe()
            .map(|exe| exe.display().to_string())
            .unwrap_or_default()
    }

    fn claude_base(account: &str, cwd: &Path) -> Result<Command, String> {
        let lead =
            crate::lead::resolve(account).map_err(|error| format!("{account}: {error:#}"))?;
        if lead.service != "claude" {
            return Err(format!(
                "{account} no longer resolves to a Claude Code account"
            ));
        }
        Ok(crate::lead::base_command(&lead, cwd))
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

    fn local_entry(base: &Command, exe: &str) -> Result<Option<Entry>, String> {
        Ok(entry_with(base, exe)?.filter(|entry| entry.local))
    }

    fn remove_ours(base: &Command, expected: &Value) -> Result<(), String> {
        match local_entry(base, &current_exe_text())? {
            Some(entry) if entry.ours && entry.config().as_ref() == Some(expected) => remove(base),
            Some(_) => Err(conflict(base)),
            None => Ok(()),
        }
    }

    fn put_channel(base: &Command, config: &Value) -> Result<(), String> {
        match local_entry(base, &current_exe_text())? {
            Some(entry) if entry.config().as_ref() == Some(config) => Ok(()),
            Some(_) => Err(conflict(base)),
            None => add_json(base, config),
        }
    }

    fn conflict(base: &Command) -> String {
        let cwd = base.get_current_dir().expect("leader folder");
        format!("local MCP server roomia changed at {}", cwd.display())
    }

    /// `config` with `--room` naming `room`, and `exe` as its command when it has none.
    pub(super) fn repoint(config: &Value, room: &Path, exe: &Path) -> Value {
        let mut config = config.clone();
        if let Some(args) = config["args"].as_array_mut()
            && let Some(at) = args.iter().position(|arg| arg.as_str() == Some("--room"))
            && at + 1 < args.len()
        {
            args[at + 1] = json!(room);
        }
        if config.get("command").is_none() {
            config["command"] = json!(exe);
        }
        config
    }

    fn remap(path: &Path, location: &RoomLocation) -> PathBuf {
        match path.strip_prefix(&location.recorded_workspace) {
            Ok(relative) if relative.as_os_str().is_empty() => location.workspace.clone(),
            Ok(relative) => location.workspace.join(relative),
            Err(_) => path.to_owned(),
        }
    }

    fn exists(path: &Path) -> Result<bool, String> {
        path.try_exists()
            .map_err(|error| format!("checking {}: {error}", path.display()))
    }

    fn pre_move_channel(
        leaders_dir: &Path,
        location: &RoomLocation,
    ) -> Result<Vec<ChannelAccountJournal>, String> {
        let mut seen = BTreeSet::new();
        let mut journals = Vec::new();
        let exe = current_exe_text();
        for saved in leaders::sessions_for(leaders_dir, &location.recorded_room) {
            if saved.program != "claude" {
                continue;
            }
            let Ok(old_cwd) = roomia_core::platform::os::fs::canonicalize(&saved.workspace) else {
                continue;
            };
            if !seen.insert((saved.account.clone(), old_cwd.clone())) {
                continue;
            }
            let new_cwd = remap(&old_cwd, location);
            if old_cwd == new_cwd && location.recorded_room == location.room {
                continue;
            }
            let base = claude_base(&saved.account, &old_cwd)?;
            let config_dir = base
                .get_envs()
                .find(|(key, _)| *key == CONFIG_DIR)
                .and_then(|(_, value)| value.map(PathBuf::from));
            let home = env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or("HOME is not set")?;
            let config_dir = config_dir.map(|dir| {
                let dir = old_cwd.join(dir);
                roomia_core::platform::os::fs::canonicalize(&dir).unwrap_or(dir)
            });
            let plugin_dir = config_dir.clone().unwrap_or_else(|| home.join(".claude"));
            if !exists(&plugin_dir)?
                && (config_dir.is_some() || !exists(&home.join(".claude.json"))?)
            {
                continue;
            }
            let registry = plugin_dir.join("plugins/installed_plugins.json");
            let old_plugin = channel_plugin::snapshot(&old_cwd, &registry)?;
            let prior_old_mcp = local_entry(&base, &exe)?
                .filter(|entry| {
                    entry.ours
                        && entry.room_arg.as_deref().is_some_and(|room| {
                            same_path(&old_cwd.join(room), &location.recorded_room)
                        })
                })
                .and_then(|entry| entry.config());
            journals.push(ChannelAccountJournal {
                account: saved.account,
                old_cwd,
                new_cwd,
                new_room: location.room.clone(),
                new_config_dir: config_dir.as_deref().map(|dir| remap(dir, location)),
                old_config_dir: config_dir,
                new_registry: remap(&registry, location),
                prior_old_mcp,
                old_plugin,
            });
        }
        Ok(journals)
    }

    impl ChannelAccountJournal {
        fn base(&self, moved: bool) -> Result<Command, String> {
            let (cwd, config_dir) = if moved {
                (&self.new_cwd, &self.new_config_dir)
            } else {
                (&self.old_cwd, &self.old_config_dir)
            };
            let mut base = claude_base(&self.account, cwd)?;
            match config_dir {
                Some(dir) => {
                    base.env(CONFIG_DIR, dir);
                }
                None => {
                    base.env_remove(CONFIG_DIR);
                }
            }
            Ok(base)
        }
    }

    fn clear_old_channel(journals: &[ChannelAccountJournal]) -> Result<(), String> {
        for journal in journals {
            if let Some(prior) = &journal.prior_old_mcp {
                remove_ours(&journal.base(false)?, prior)?;
            }
            if journal.old_cwd != journal.new_cwd {
                channel_plugin::clear_for_move(&journal.old_plugin)?;
            }
        }
        Ok(())
    }

    fn post_move_channel(journals: &[ChannelAccountJournal]) -> Result<(), String> {
        let exe = env::current_exe()
            .context("finding roomia's executable")
            .map_err(|error| error.to_string())?;
        for journal in journals {
            if let Some(prior) = &journal.prior_old_mcp {
                put_channel(
                    &journal.base(true)?,
                    &repoint(prior, &journal.new_room, &exe),
                )?;
            }
            if journal.old_cwd != journal.new_cwd {
                let plugin = journal
                    .old_plugin
                    .at(&journal.new_cwd, journal.new_registry.clone());
                channel_plugin::restore(&plugin)?;
            }
        }
        Ok(())
    }

    fn rollback_channel(journals: &[ChannelAccountJournal]) -> Result<(), String> {
        let mut problems = Vec::new();
        for journal in journals.iter().rev() {
            if journal.old_cwd != journal.new_cwd {
                problems.extend(channel_plugin::restore(&journal.old_plugin).err());
            }
            if let Some(prior) = &journal.prior_old_mcp {
                problems.extend(
                    journal
                        .base(false)
                        .and_then(|base| put_channel(&base, prior))
                        .err(),
                );
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }
}

#[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
pub(crate) use rename::ClaudeChannelRename;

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
    cmd.args(base.get_args()).args(args);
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

fn short_event_label(event: &Event) -> String {
    let state = event.status.as_deref().unwrap_or_else(|| event.kind.name());
    match event.job.as_deref() {
        Some(id) => format!("{id} {state}"),
        None => state.to_owned(),
    }
}

pub(crate) fn compose_notice(
    jobs: &Jobs,
    room: &Path,
    ready: &[&Event],
    verbosity: NoticeVerbosity,
) -> String {
    if verbosity == NoticeVerbosity::Short {
        return ready
            .iter()
            .map(|event| short_event_label(event))
            .collect::<Vec<_>>()
            .join(", ");
    }
    let (early, ended): (Vec<&Event>, Vec<&Event>) = ready
        .iter()
        .copied()
        .partition(|event| event.kind == Kind::Provisional);
    let mut content = String::new();
    if !ended.is_empty() {
        content.push_str("Background jobs finished:");
    }
    for event in ended {
        content.push('\n');
        content.push_str(&event.line);
        if verbosity == NoticeVerbosity::Full
            && let Some(id) = event.job.as_deref()
        {
            let (diff_stat, check_counts) = jobs.notice_details(id);
            let mut details = Vec::new();
            if let Some(stat) = diff_stat {
                details.push(format!("diff: {stat}"));
            }
            if let Some(counts) = check_counts {
                details.push(format!("checks: {counts}"));
            }
            if !details.is_empty() {
                content.push_str(&format!("\n  {}", details.join(", ")));
            }
        }
    }
    if !early.is_empty() {
        if !content.is_empty() {
            content.push('\n');
        }
        content.push_str("Agents stopped, jobs not finished yet:");
        for event in early {
            content.push('\n');
            content.push_str(&event.line);
        }
    }
    // The mailbox message that carries these events: the leader runs readmail.
    let newest = ready.iter().map(|event| event.seq).max().unwrap_or(0);
    if let Some(mail) = leader_mail::mail_for(room, newest) {
        content.push_str(&format!("\nmail {mail}"));
    }
    content
}

/// What can make an unanswered review due without a new event: the job records (the jobs
/// directory's stamp) and the `[merge]` policy in room.toml.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReviewStamp(Option<SystemTime>, Option<SystemTime>);

impl ReviewStamp {
    fn read(jobs_dir: &Path, room_toml: &Path) -> Self {
        let modified = |path: &Path| fs::metadata(path).and_then(|meta| meta.modified()).ok();
        Self(modified(jobs_dir), modified(room_toml))
    }
}

/// The unanswered-review scan of the channel loop. It reruns when a job record or the policy
/// changed, when the last run failed, or every `interval` (a review can come due by the clock
/// alone); an idle poll then costs two stats instead of a scan of every job record.
struct ReviewScan {
    stamp: Option<ReviewStamp>,
    interval: Duration,
    rescan: Instant,
}

impl ReviewScan {
    fn new(interval: Duration) -> Self {
        Self {
            stamp: None,
            interval,
            rescan: Instant::now(),
        }
    }

    /// Whether the scan should run now. A failed scan leaves `stamp` unset, so the next tick
    /// tries again.
    fn due(&self, stamp: ReviewStamp) -> bool {
        self.stamp != Some(stamp) || self.rescan.elapsed() >= self.interval
    }

    /// Records a successful scan of `stamp`.
    fn scanned(&mut self, stamp: ReviewStamp) {
        self.stamp = Some(stamp);
        self.rescan = Instant::now();
    }
}

/// Sends the leader the job events of the room's event log it has not acknowledged: those after
/// the leader cursor (moved only by MCP `inbox`) whose result it has not read, as `Jobs::inbox`
/// lists them. A channel notice delivers but does not acknowledge, so the cursor stays and a new
/// connection (Claude Code reconnecting, a restarted server) sends every such event again. Within
/// one connection an event is sent once: `sent` is the highest `seq` whose notice was written.
/// A job someone is actively waiting on is left to that wait.
pub(crate) fn watch(room: &Room, closed: &AtomicBool, write: &impl Fn(Option<Value>) -> bool) {
    let home = env::var_os("HOME").map(PathBuf::from);
    // `roomia lead` sets the variable empty for the plugin when no app record is in use.
    let _channel = env::var_os("ROOMIA_APP_RECORD")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .and_then(|path| leader_switch::hold_channel(&path).ok());
    let jobs = Jobs::new(room);
    let mut poll = InboxPoll::default();
    let mut unread = Vec::new();
    let mut sent = 0;
    // The newest meeting question announced on this connection.
    let mut meeting_sent = 0;
    let mut notified_switches = HashSet::new();
    let mut deadline = None;
    let mut reviews = ReviewScan::new(REVIEW_RESCAN);
    let jobs_dir = room.path().join("jobs");
    let room_toml = room.path().join("room.toml");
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
        // A meeting question is mail without a job event, so it has its own notice.
        if let Some(mail) = leader_mail::meeting_mail(room.path())
            && mail > meeting_sent
            && write(Some(json!({
                "jsonrpc": "2.0",
                "method": "notifications/claude/channel",
                "params": {"content": format!("mail {mail}")},
            })))
        {
            meeting_sent = mail;
        }
        // `[merge] unanswered_review`; a failure leaves the reviews waiting for the next poll.
        let stamp = ReviewStamp::read(&jobs_dir, &room_toml);
        if reviews.due(stamp)
            && jobs
                .answer_unanswered(room, chrono::Utc::now(), None)
                .is_ok()
        {
            reviews.scanned(stamp);
        }
        if let Ok(inbox) = jobs.poll_inbox(&mut poll) {
            if let Some(inbox) = inbox {
                unread = inbox.unread;
            }
            let ready = unread
                .iter()
                .filter(|event| {
                    event.seq > sent
                        && event.job.as_deref().is_some_and(|id| {
                            // A wait for the finish says nothing when the agent stops.
                            event.kind == Kind::Provisional || !jobs.actively_waited_on(id)
                        })
                })
                .collect::<Vec<_>>();
            if !ready.is_empty() {
                deadline.get_or_insert_with(|| Instant::now() + BATCH_WINDOW);
            }
            if deadline.is_some_and(|time| Instant::now() >= time) {
                deadline = None;
                // Use the latest inbox so jobs read or dismissed during the batch disappear.
                if !ready.is_empty() && !closed.load(Ordering::Relaxed) {
                    let verbosity =
                        StatuslineConfig::load(home.as_deref(), room.path()).on_finish_verbosity;
                    let content = compose_notice(&jobs, room.path(), &ready, verbosity);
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

    #[test]
    fn channel_refreshes_the_inbox_only_when_the_signal_changes() -> anyhow::Result<()> {
        use std::{fs, time::SystemTime};

        let temp = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(temp.path())?;
        let directory = room.path().join("jobs");
        fs::create_dir_all(&directory)?;
        let jobs = Jobs::new(&room);
        let mut poll = InboxPoll::default();
        assert!(jobs.poll_inbox(&mut poll)?.is_some());
        assert!(jobs.poll_inbox(&mut poll)?.is_none());

        roomia_core::platform::os::fs::set_dir_modified(&directory, SystemTime::UNIX_EPOCH)?;
        assert!(jobs.poll_inbox(&mut poll)?.is_some());
        assert!(jobs.poll_inbox(&mut poll)?.is_none());

        let log = roomia_core::events::log_path(room.path());
        fs::write(&log, b"\n")?;
        assert!(jobs.poll_inbox(&mut poll)?.is_some());
        fs::write(log, b"\n\n")?;
        assert!(jobs.poll_inbox(&mut poll)?.is_some());
        assert!(jobs.poll_inbox(&mut poll)?.is_none());
        Ok(())
    }

    #[test]
    fn review_scan_runs_on_change_or_interval_but_not_every_poll() {
        let stamp = |second: u64| {
            ReviewStamp(
                Some(SystemTime::UNIX_EPOCH + Duration::from_secs(second)),
                None,
            )
        };
        // A long interval isolates the stamp check from the clock check.
        let mut scan = ReviewScan::new(Duration::from_secs(3600));
        // The first poll scans; an unchanged stamp does not.
        assert!(scan.due(stamp(1)));
        scan.scanned(stamp(1));
        assert!(!scan.due(stamp(1)));
        // A changed job record or policy rescans.
        assert!(scan.due(stamp(2)));
        scan.scanned(stamp(2));
        assert!(!scan.due(stamp(2)));
        // A scan that did not succeed is not recorded, so the next poll retries.
        assert!(scan.due(stamp(3)));
        assert!(scan.due(stamp(3)));
        // With a zero interval the clock alone makes every poll due.
        let mut scan = ReviewScan::new(Duration::ZERO);
        scan.scanned(stamp(1));
        assert!(scan.due(stamp(1)));
    }

    #[test]
    fn review_stamp_follows_the_jobs_directory_and_room_toml() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs_dir = temp.path().join("jobs");
        fs::create_dir(&jobs_dir)?;
        let room_toml = temp.path().join("room.toml");
        // Windows can give a change made within a few milliseconds of the last one the same
        // time, so each change is repeated until the clock has moved on. A change missed that
        // way is caught by the rescan every `REVIEW_RESCAN`.
        let follows = |change: &dyn Fn(u32) -> std::io::Result<()>| -> anyhow::Result<bool> {
            let before = ReviewStamp::read(&jobs_dir, &room_toml);
            for n in 0..200 {
                change(n)?;
                if ReviewStamp::read(&jobs_dir, &room_toml) != before {
                    return Ok(true);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(false)
        };
        assert!(follows(&|n| fs::write(&room_toml, n.to_string()))?);
        assert!(follows(&|n| fs::write(
            jobs_dir.join(format!("j{n}.json")),
            b"{}"
        ))?);
        Ok(())
    }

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
        #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
        {
            let moved = rename::repoint(
                &config,
                Path::new("/s/.roomia"),
                Path::new("/opt/bin/roomia"),
            );
            assert_eq!(moved["args"], json!(["--room", "/s/.roomia", "mcp", FLAG]));
            assert_eq!(moved["command"], "/old/roomia");
            assert_eq!(moved["env"], config["env"]);
        }

        let http = entry("roomia:\n  Scope: Local config\n  Type: http\n  URL: https://x/mcp\n");
        assert_eq!(
            http.config(),
            Some(json!({"type": "http", "url": "https://x/mcp"}))
        );
    }

    #[test]
    fn compose_notice_formats_short_normal_and_full() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        std::fs::create_dir_all(room.path().join("jobs"))?;
        std::fs::write(
            room.path().join("jobs/j1.json"),
            serde_json::to_vec(&json!({
                "id": "j1",
                "agent": "codex",
                "task": "fix bug",
                "started": "2026-01-01T00:00:00Z",
                "finished": "2026-01-01T00:01:00Z",
                "status": "done",
                "pid": 1,
                "work": {
                    "base": "abc1234",
                    "worktree": "/tmp/wt",
                    "diff_stat": "+12 -3"
                },
                "merge": {
                    "state": "accepted",
                    "counts": "7 passed, 0 failed"
                }
            }))?,
        )?;
        let event = Event {
            seq: 1,
            at: chrono::Utc::now(),
            kind: roomia_core::events::Kind::Finished,
            key: "job:j1@2026-01-01T00:01:00Z".into(),
            job: Some("j1".into()),
            finished: None,
            agent: Some("codex".into()),
            chair: Some(1),
            status: Some("done".into()),
            line: "j1 chair 1 (done): fix bug".into(),
            text: None,
        };
        let ready = [&event];

        let short = compose_notice(&jobs, room.path(), &ready, NoticeVerbosity::Short);
        assert_eq!(short, "j1 done");

        let normal = compose_notice(&jobs, room.path(), &ready, NoticeVerbosity::Normal);
        assert_eq!(
            normal,
            "Background jobs finished:\nj1 chair 1 (done): fix bug"
        );
        assert_eq!(
            compose_notice(&jobs, room.path(), &ready, NoticeVerbosity::default()),
            normal
        );

        let full = compose_notice(&jobs, room.path(), &ready, NoticeVerbosity::Full);
        assert_eq!(
            full,
            "Background jobs finished:\nj1 chair 1 (done): fix bug\n  diff: +12 -3, checks: 7 passed, 0 failed"
        );

        let early = Event {
            seq: 2,
            kind: Kind::Provisional,
            job: Some("j2".into()),
            status: Some("provisional".into()),
            line: "j2 provisional, not tested: add docs".into(),
            ..event.clone()
        };
        assert_eq!(
            compose_notice(&jobs, room.path(), &[&early], NoticeVerbosity::Full),
            "Agents stopped, jobs not finished yet:\nj2 provisional, not tested: add docs"
        );
        assert_eq!(
            compose_notice(&jobs, room.path(), &[&early], NoticeVerbosity::Short),
            "j2 provisional"
        );
        let both = [&early, &event];
        assert_eq!(
            compose_notice(&jobs, room.path(), &both, NoticeVerbosity::Normal),
            format!(
                "{normal}\nAgents stopped, jobs not finished yet:\nj2 provisional, not tested: add docs"
            )
        );
        Ok(())
    }
}

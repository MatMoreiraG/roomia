//! `roomia lead ACCOUNT`: an interactive leader session on any account, with roomia's MCP server
//! for the room and the user's global instructions.
//!
//! Each CLI takes the MCP server its own way; its module under `providers/` passes it on
//! (`providers/claude_code/lead.rs`, `providers/codex/lead.rs`, ...).
//!
//! A Claude or Codex account runs in its interactive config directory (its first alias, else
//! `~/.SERVICE-NAME`), never in the directory roomia's jobs use, so nothing done there reaches the
//! jobs. The primary runs in the CLI's own default directory; the other CLIs have only their
//! primary and keep their own environment, sign-in variables included. `ROOMIA_LEADER` tells the
//! MCP server and the status line which account leads; it is also put in the server's own
//! environment, since a CLI may start MCP servers with only a few of its variables.

use std::{
    env, fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use roomia_core::{instances::LEADER_VAR, quota, statusline};
use serde_json::{Value, json};

use crate::{account, providers};

/// The CLIs `roomia lead` can start, by their built-in agent name.
pub const LEADERS: [&str; 5] = ["claude", "codex", "opencode", "copilot", "agy"];

#[derive(Debug)]
pub struct Lead {
    pub name: String,
    pub service: String,
    /// Config directory for the session; `None` runs the primary in the CLI's default.
    pub dir: Option<PathBuf>,
    /// Sign-in variables of a token or key account (never printed or stored).
    pub(crate) env: Vec<(String, String)>,
}

/// What `roomia lead` does: start the CLI, or print the one-time setup it needs first.
#[derive(Debug)]
pub enum Launch {
    Run(Command),
    Setup(String),
}

/// The account `name` leads as: a built-in agent name ([`LEADERS`]) is that CLI's primary,
/// anything else a registered account.
pub fn resolve(name: &str) -> Result<Lead> {
    let names = roomia_core::names::Names::load();
    let name = names.id(name);
    if LEADERS.contains(&name) {
        return Ok(Lead {
            name: name.into(),
            service: name.into(),
            dir: None,
            env: Vec::new(),
        });
    }
    let account = account::find(name)?.with_context(|| {
        format!(
            "no account named {name}; see `roomia account list` or lead with {}",
            LEADERS.join(", ")
        )
    })?;
    ensure!(
        LEADERS.contains(&account.service.as_str()),
        "roomia lead supports {} accounts, not {}",
        LEADERS.join(", "),
        account.service
    );
    let dir = account
        .interactive_dir()
        .context("HOME is not set; add a directory with `roomia account alias`")?;
    let variable = quota::dir_variable(&account.service);
    let env = if account.auth == "login" {
        Vec::new()
    } else {
        account::env(&account)?
            .into_iter()
            .filter(|(key, _)| Some(key.as_str()) != variable)
            .collect()
    };
    Ok(Lead {
        name: account.name,
        service: account.service,
        dir: Some(dir),
        env,
    })
}

/// roomia's MCP server for the room, as each CLI's module passes it on.
pub(crate) struct McpServer {
    /// roomia's executable.
    pub exe: String,
    pub room: String,
    /// `["--room", ROOM, "mcp"]`.
    pub args: Value,
    /// The server's own environment: the leader's name, since a CLI may start MCP servers with
    /// only a few of its variables.
    pub env: Value,
}

/// The CLI for `lead` with its config directory and environment, before any arguments.
fn base_command(lead: &Lead) -> Command {
    let service = lead.service.as_str();
    let program = env::var(format!("ROOMIA_ACCOUNT_CLI_{}", service.to_uppercase()))
        .unwrap_or_else(|_| service.to_owned());
    let mut cmd = Command::new(program);
    // Only Claude and Codex have accounts in their own config dir; the others keep theirs.
    if let Some(variable) = quota::dir_variable(service) {
        for variable in account::AUTH_VARS {
            cmd.env_remove(variable);
        }
        match lead
            .dir
            .clone()
            .or_else(|| quota::primary_override(service))
        {
            Some(dir) => cmd.env(variable, dir),
            None => cmd.env_remove(variable),
        };
    }
    for (key, value) in &lead.env {
        cmd.env(key, value);
    }
    cmd.env(LEADER_VAR, &lead.name);
    cmd
}

fn mcp_server(lead: &Lead, room: &Path, exe: &Path) -> McpServer {
    let room_text = room.display().to_string();
    McpServer {
        exe: exe.display().to_string(),
        args: json!(["--room", room_text, "mcp"]),
        room: room_text,
        env: json!({LEADER_VAR: lead.name}),
    }
}

/// The interactive CLI command for `lead` in `room`, with `exe` as roomia's MCP server, or the
/// setup to do first when the CLI takes MCP servers only from a file. For Claude Code,
/// `job_notifications` means `job_channel::prepare` registered roomia's channel entry.
pub fn command(
    lead: &Lead,
    room: &Path,
    exe: &Path,
    home: &Path,
    extra: &[String],
    job_notifications: bool,
) -> Result<Launch> {
    let service = lead.service.as_str();
    let mut cmd = base_command(lead);
    let server = mcp_server(lead, room, exe);
    match service {
        "claude" => {
            providers::claude_code::lead::configure(
                &mut cmd,
                &server,
                lead,
                home,
                extra,
                job_notifications,
            );
            return Ok(Launch::Run(cmd));
        }
        "codex" => providers::codex::lead::configure(&mut cmd, &server, lead),
        "opencode" => providers::opencode::lead::configure(&mut cmd, &server)?,
        "copilot" => providers::copilot::lead::configure(&mut cmd, &server),
        "agy" => {
            if let Some(setup) = providers::agy::lead::setup(home, room, &server) {
                return Ok(Launch::Setup(setup));
            }
        }
        other => bail!("roomia lead cannot start {other}"),
    }
    cmd.args(extra);
    Ok(Launch::Run(cmd))
}

pub fn run(room: &Path, name: &str, extra: &[String], no_job_notifications: bool) -> Result<()> {
    let lead = resolve(name)?;
    let home = PathBuf::from(env::var_os("HOME").context("HOME is not set")?);
    if let Some(dir) = &lead.dir {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
    }
    if let Some(note) = providers::codex::lead::instructions_note(&lead, &home) {
        eprintln!("{note}");
    }
    let room = room
        .canonicalize()
        .with_context(|| format!("no room at {}", room.display()))?;
    let exe = env::current_exe()?;
    let wanted =
        !no_job_notifications && statusline::Config::load(Some(&home), &room).on_finish_channel;
    // Claude Code finds a channel server only in its own MCP config, so the entry is set up (or a
    // leftover one removed) before the launch; `false` falls back to a launch without notices.
    let job_notifications = lead.service == "claude"
        && providers::claude_code::job_channel::prepare(
            &base_command(&lead),
            &mcp_server(&lead, &room, &exe),
            wanted,
        );
    match command(&lead, &room, &exe, &home, extra, job_notifications)? {
        Launch::Run(cmd) => {
            let error = roomia_core::platform::exec(cmd);
            bail!("could not start {}: {error}", lead.service)
        }
        Launch::Setup(text) => {
            println!("{text}");
            eprintln!(
                "{} was not started: do the setup above once, then run `roomia lead {}` again.",
                lead.service, lead.name
            );
            Ok(())
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) fn envs(cmd: &Command) -> Vec<(String, Option<String>)> {
        cmd.get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect()
    }

    pub(crate) fn started(launch: Result<Launch>) -> Command {
        match launch.unwrap() {
            Launch::Run(cmd) => cmd,
            Launch::Setup(text) => panic!("asked for setup: {text}"),
        }
    }

    pub(crate) fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }
}

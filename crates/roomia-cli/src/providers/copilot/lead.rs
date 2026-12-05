//! `roomia lead` for Copilot: the MCP server by `--additional-mcp-config`.

use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::json;

use anyhow::{Result, bail, ensure};
use roomia_core::leaders;

use crate::lead::{McpServer, Resume, SessionArgs};

pub(crate) fn session_store(home: &Path, extra: &[String]) -> PathBuf {
    let config = extra
        .iter()
        .take_while(|arg| *arg != "--")
        .enumerate()
        .filter_map(|(index, arg)| match arg.as_str() {
            "--config-dir" => extra.get(index + 1).map(String::as_str),
            arg => arg.strip_prefix("--config-dir="),
        })
        .last();
    config
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("COPILOT_HOME")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| home.join(".copilot"))
        .join("session-state")
}

pub(crate) fn configure(cmd: &mut Command, server: &McpServer) {
    let servers = json!({"mcpServers": {"roomia": {
        "type": "local", "command": server.exe, "args": server.args, "env": server.env,
        "tools": ["*"],
    }}});
    cmd.arg("--additional-mcp-config").arg(servers.to_string());
}

/// Options of the user's extra arguments that choose the session themselves.
const SESSION_OPTIONS: &[&str] = &["--session-id", "-r", "--resume", "--continue", "--connect"];

/// The session part of a Copilot launch (`roomia_core::adapters::copilot::LEAD_SESSIONS`): a new
/// session gets `--session-id` with a new UUID, unless the user's own arguments choose the
/// session; `--resume ID` resumes; no fork.
pub(crate) fn session(resume: Option<&Resume>, extra: &[String]) -> Result<SessionArgs> {
    let chosen = extra.iter().any(|arg| {
        SESSION_OPTIONS
            .iter()
            .any(|option| arg == option || arg.starts_with(&format!("{option}=")))
    });
    let Some(resume) = resume else {
        if chosen {
            return Ok(SessionArgs::default());
        }
        let id = leaders::new_session_uuid();
        return Ok(SessionArgs {
            args: vec!["--session-id".into(), id.clone()],
            id: Some(id),
            ..SessionArgs::default()
        });
    };
    if resume.fork {
        bail!("Copilot has no option to branch a session");
    }
    ensure!(
        !chosen,
        "--resume cannot be combined with Copilot's own session options after --"
    );
    let Some(id) = resume.session.clone() else {
        bail!("Copilot needs the session id to resume (roomia lead copilot --resume ID)");
    };
    Ok(SessionArgs {
        args: vec!["--resume".into(), id.clone()],
        id: Some(id),
        ..SessionArgs::default()
    })
}

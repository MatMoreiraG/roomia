//! `roomia lead` for Claude Code: the MCP server by `--mcp-config`, or, with job notices, by the
//! `roomia` plugin or the local-scope entry `job_channel::prepare` set up, and the user's
//! global instructions for a config dir other than the default.

use std::{
    env,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::json;

use anyhow::{Result, bail, ensure};
use roomia_core::{instances::LEADER_VAR, leaders};

use super::{channel_plugin, job_channel::Channel};
use crate::lead::{Lead, McpServer, Resume, SessionArgs};

/// Long enough for a blocking roomia call (11 min), as the MCP notes advise.
const MCP_TOOL_TIMEOUT_MS: &str = "660000";
const MCP_DESCRIPTION_LIMIT: &str = "CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH";
// The cards can use 64 KiB before the reporting rule and briefing are appended.
const MIN_MCP_DESCRIPTION_LIMIT: usize = 128 * 1024;

pub(crate) fn session_store(cmd: &Command, home: &Path) -> PathBuf {
    cmd.get_envs()
        .find(|(key, _)| *key == "CLAUDE_CONFIG_DIR")
        .and_then(|(_, value)| value)
        .filter(|value| !value.is_empty())
        .map_or_else(|| home.join(".claude"), PathBuf::from)
        .join("projects")
}

/// `channel` is what `job_channel::prepare` put in place: the plugin, roomia's local-scope entry
/// with the channel flag, or nothing.
pub(crate) fn configure(
    cmd: &mut Command,
    server: &McpServer,
    lead: &Lead,
    home: &Path,
    extra: &[String],
    channel: Channel,
) {
    if env::var_os("MCP_TOOL_TIMEOUT").is_none() {
        cmd.env("MCP_TOOL_TIMEOUT", MCP_TOOL_TIMEOUT_MS);
    }
    if env::var(MCP_DESCRIPTION_LIMIT)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or_default()
        < MIN_MCP_DESCRIPTION_LIMIT
    {
        cmd.env(MCP_DESCRIPTION_LIMIT, MIN_MCP_DESCRIPTION_LIMIT.to_string());
    }
    // Claude Code does not find a channel server given by `--mcp-config`, and passing one there
    // as well would make two roomia servers, so the plugin's or the registered entry is the only
    // one.
    if channel == Channel::Off {
        let servers = json!({"mcpServers": {"roomia": {
            "type": "stdio", "command": server.exe, "args": server.args,
            "env": server.env,
        }}});
        cmd.arg("--mcp-config").arg(servers.to_string());
    }
    // A config dir other than the default does not load `~/.claude/CLAUDE.md`.
    if lead.dir.is_some()
        && let Ok(text) = fs::read_to_string(home.join(".claude/CLAUDE.md"))
        && !text.trim().is_empty()
    {
        cmd.arg("--append-system-prompt").arg(text);
    }
    let flag = match channel {
        Channel::Off => {
            cmd.args(extra);
            return;
        }
        Channel::Server => [
            "--dangerously-load-development-channels".to_owned(),
            "server:roomia".to_owned(),
        ],
        Channel::Plugin => {
            plugin_env(cmd, server, lead);
            [
                "--channels".to_owned(),
                format!("plugin:{}", channel_plugin::ID),
            ]
        }
    };
    // The channel option takes a list of channels up to the next option, so it goes last, or
    // before a `--` that ends the options, where it cannot take the user's prompt.
    let end = extra
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(extra.len());
    cmd.args(&extra[..end]);
    cmd.args(flag);
    cmd.args(&extra[end..]);
}

/// The plugin's server (`roomia --room ${ROOMIA_CHANNEL_ROOM} mcp --claude-channel`) takes its
/// room, leader and app record from Claude Code's environment, and finds `roomia` on its `PATH`.
fn plugin_env(cmd: &mut Command, server: &McpServer, lead: &Lead) {
    cmd.env(channel_plugin::ROOM_VAR, &server.room);
    cmd.env(LEADER_VAR, &lead.name);
    // As for the registered entry, the app's record counts only under the app; an empty value
    // keeps Claude Code from reporting the variable as missing.
    let record = env::var_os("ROOMIA_APP")
        .and(env::var_os(channel_plugin::APP_RECORD_VAR))
        .unwrap_or_default();
    cmd.env(channel_plugin::APP_RECORD_VAR, record);
    let path = cmd.get_envs().find(|(key, _)| *key == "PATH").map_or_else(
        || env::var_os("PATH"),
        |(_, value)| value.map(OsStr::to_owned),
    );
    if let Some(path) = channel_plugin::path_to(Path::new(&server.exe), path) {
        cmd.env("PATH", path);
    }
}

/// Options of the user's extra arguments that choose the session themselves.
const SESSION_OPTIONS: &[&str] = &[
    "--session-id",
    "-r",
    "--resume",
    "-c",
    "--continue",
    "--fork-session",
    "--from-pr",
    "--teleport",
];

/// The session part of a Claude Code launch (`roomia_core::adapters::claude::LEAD_SESSIONS`): a
/// new session gets `--session-id` with a new UUID; `--resume ID` resumes; with `fork`,
/// `--fork-session` and a new `--session-id` branch it (Claude Code accepts `--session-id` with
/// `--resume` only together with `--fork-session`). When the user's own arguments choose the
/// session, roomia adds nothing and knows the id only from `--session-id`.
pub(crate) fn session(resume: Option<&Resume>, extra: &[String]) -> Result<SessionArgs> {
    let options = &extra[..extra
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(extra.len())];
    let chosen = options.iter().any(|arg| {
        SESSION_OPTIONS
            .iter()
            .any(|option| arg == option || arg.starts_with(&format!("{option}=")))
    });
    let Some(resume) = resume else {
        if chosen {
            let id = options
                .iter()
                .position(|arg| arg == "--session-id")
                .and_then(|ix| options.get(ix + 1))
                .cloned()
                .or_else(|| {
                    options
                        .iter()
                        .find_map(|arg| arg.strip_prefix("--session-id=").map(str::to_owned))
                })
                .filter(|_| {
                    !options
                        .iter()
                        .any(|arg| matches!(arg.as_str(), "-r" | "--resume" | "-c" | "--continue"))
                });
            return Ok(SessionArgs {
                id,
                ..SessionArgs::default()
            });
        }
        let id = leaders::new_session_uuid();
        return Ok(SessionArgs {
            args: vec!["--session-id".into(), id.clone()],
            id: Some(id),
            ..SessionArgs::default()
        });
    };
    ensure!(
        !chosen,
        "--resume cannot be combined with Claude Code's own session options after --"
    );
    let Some(id) = resume.session.clone() else {
        bail!("Claude Code needs the session id to resume (roomia lead claude --resume ID)");
    };
    if !resume.fork {
        return Ok(SessionArgs {
            args: vec!["--resume".into(), id.clone()],
            id: Some(id),
            ..SessionArgs::default()
        });
    }
    let new = leaders::new_session_uuid();
    Ok(SessionArgs {
        args: vec![
            "--resume".into(),
            id,
            "--fork-session".into(),
            "--session-id".into(),
            new.clone(),
        ],
        id: Some(new),
        ..SessionArgs::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lead::{
        command, resolve,
        test_support::{args, envs, started},
    };
    use roomia_core::instances::LEADER_VAR;

    #[test]
    fn claude_account_leads_from_its_interactive_dir_with_mcp_and_global_instructions() {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join(".claude")).unwrap();
        fs::write(home.path().join(".claude/CLAUDE.md"), "Be terse.").unwrap();
        let lead = Lead {
            name: "claude2".into(),
            service: "claude".into(),
            dir: Some(home.path().join(".claude-claude2")),
            env: roomia_core::adapter::SecretEnv::default(),
        };
        let cmd = started(command(
            &lead,
            Path::new("/r/.roomia"),
            Path::new("/bin/roomia"),
            home.path(),
            &["--resume".into()],
            false,
            &crate::lead::SessionArgs::default(),
            "run1",
            None,
        ));
        let envs = envs(&cmd);
        let dir = home.path().join(".claude-claude2").display().to_string();
        assert!(envs.contains(&("CLAUDE_CONFIG_DIR".into(), Some(dir))));
        assert!(envs.contains(&(LEADER_VAR.into(), Some("claude2".into()))));
        assert!(envs.contains(&("CLAUDE_CODE_OAUTH_TOKEN".into(), None)));
        let args = args(&cmd);
        assert_eq!(args[0], "--mcp-config");
        let servers: serde_json::Value = serde_json::from_str(&args[1]).unwrap();
        assert_eq!(servers["mcpServers"]["roomia"]["command"], "/bin/roomia");
        assert_eq!(
            servers["mcpServers"]["roomia"]["args"],
            json!(["--room", "/r/.roomia", "mcp"])
        );
        assert_eq!(
            &args[2..],
            ["--append-system-prompt", "Be terse.", "--resume"]
        );
    }

    #[test]
    fn primary_leads_in_the_default_dir_without_repeating_instructions() {
        crate::with_test_home(
            "providers::claude_code::lead::tests::primary_leads_in_the_default_dir_without_repeating_instructions",
            |home| {
                fs::create_dir_all(home.join(".claude")).unwrap();
                fs::write(home.join(".claude/CLAUDE.md"), "Be terse.").unwrap();
                let lead = resolve("claude").unwrap();
                let cmd = started(command(
                    &lead,
                    Path::new("/r"),
                    Path::new("/bin/roomia"),
                    home,
                    &[],
                    false,
                    &crate::lead::SessionArgs::default(),
                    "run1",
                    None,
                ));
                assert!(envs(&cmd).contains(&("CLAUDE_CONFIG_DIR".into(), None)));
                assert!(envs(&cmd).contains(&(LEADER_VAR.into(), Some("claude".into()))));
                assert!(!args(&cmd).iter().any(|arg| arg == "--append-system-prompt"));
            },
        );
    }
}

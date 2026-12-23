//! `roomia lead` for Codex: the MCP server by `-c mcp_servers.*` settings.

use std::{path::Path, process::Command};

use roomia_core::{instances::LEADER_VAR, leaders::RUN_VAR};
use serde_json::json;

use anyhow::Result;

use crate::lead::{Lead, McpServer, Resume, SessionArgs};

pub(crate) fn configure(cmd: &mut Command, server: &McpServer, lead: &Lead) {
    // JSON strings and arrays of strings are valid TOML values. Codex passes MCP servers
    // only a few of its variables, so the leader's name goes in the server's `env`.
    let run = server.env[RUN_VAR].as_str().unwrap_or_default();
    for setting in [
        format!("mcp_servers.roomia.command={}", json!(server.exe)),
        format!("mcp_servers.roomia.args={}", server.args),
        "mcp_servers.roomia.tool_timeout_sec=660".to_owned(),
        format!("mcp_servers.roomia.env.{LEADER_VAR}={}", json!(lead.name)),
        format!("mcp_servers.roomia.env.{RUN_VAR}={}", json!(run)),
    ] {
        cmd.arg("-c").arg(setting);
    }
}

/// Codex reads global instructions from `$CODEX_HOME/AGENTS.md`; say so when a lead session in
/// another directory would miss the user's.
pub(crate) fn instructions_note(lead: &Lead, home: &Path) -> Option<String> {
    let dir = lead.dir.as_ref().filter(|_| lead.service == "codex")?;
    let global = home.join(".codex/AGENTS.md");
    (global.is_file() && !dir.join("AGENTS.md").exists()).then(|| {
        format!(
            "note: {} has no AGENTS.md; link {} there to give this session your global instructions",
            dir.display(),
            global.display()
        )
    })
}

/// The session part of a Codex launch (`roomia_core::adapters::codex::LEAD_SESSIONS`): nothing
/// for a new session (Codex has no option to set its id); `codex resume [ID]` or `codex fork
/// [ID]`, which show Codex's list of this folder's sessions without an id. The id of a fork, or
/// of a session picked from the list, is not known to roomia.
pub(crate) fn session(resume: Option<&Resume>) -> Result<SessionArgs> {
    let Some(resume) = resume else {
        return Ok(SessionArgs::default());
    };
    let subcommand = if resume.fork { "fork" } else { "resume" };
    Ok(SessionArgs {
        subcommand: vec![subcommand.into()],
        args: resume.session.iter().cloned().collect(),
        id: resume.session.clone().filter(|_| !resume.fork),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lead::{
        command,
        test_support::{args, started},
    };
    use std::{ffi::OsStr, fs};

    #[test]
    fn codex_leads_with_mcp_settings() {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join(".codex")).unwrap();
        fs::write(home.path().join(".codex/AGENTS.md"), "Be terse.").unwrap();
        let lead = Lead {
            name: "codex2".into(),
            service: "codex".into(),
            dir: Some(home.path().join(".codex-codex2")),
            env: roomia_core::adapter::SecretEnv::default(),
        };
        let cmd = started(command(
            &lead,
            Path::new("/r"),
            Path::new("/bin/roomia"),
            home.path(),
            &[],
            false,
            &crate::lead::SessionArgs::default(),
            "run1",
            None,
        ));
        assert_eq!(
            args(&cmd),
            [
                "-c",
                "mcp_servers.roomia.command=\"/bin/roomia\"",
                "-c",
                "mcp_servers.roomia.args=[\"--room\",\"/r\",\"mcp\"]",
                "-c",
                "mcp_servers.roomia.tool_timeout_sec=660",
                "-c",
                "mcp_servers.roomia.env.ROOMIA_LEADER=\"codex2\"",
                "-c",
                "mcp_servers.roomia.env.ROOMIA_LEADER_RUN=\"run1\"",
            ]
        );
        assert_eq!(
            cmd.get_envs()
                .find(|(key, _)| *key == OsStr::new("CODEX_HOME"))
                .and_then(|(_, value)| value),
            Some(home.path().join(".codex-codex2").as_os_str())
        );
        assert!(instructions_note(&lead, home.path()).is_some());
    }
}

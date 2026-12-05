//! `roomia lead` for Claude Code: the MCP server by `--mcp-config`, or, with job notices, by the
//! local-scope entry `job_channel::prepare` registered, and the user's global instructions for a
//! config dir other than the default.

use std::{env, fs, path::Path, process::Command};

use serde_json::json;

use crate::lead::{Lead, McpServer};

/// Long enough for a blocking roomia call (11 min), as the MCP notes advise.
const MCP_TOOL_TIMEOUT_MS: &str = "660000";

/// `job_notifications` means roomia's local-scope entry is registered with the channel flag.
pub(crate) fn configure(
    cmd: &mut Command,
    server: &McpServer,
    lead: &Lead,
    home: &Path,
    extra: &[String],
    job_notifications: bool,
) {
    if env::var_os("MCP_TOOL_TIMEOUT").is_none() {
        cmd.env("MCP_TOOL_TIMEOUT", MCP_TOOL_TIMEOUT_MS);
    }
    // Claude Code does not find a channel server given by `--mcp-config`, and passing one there
    // as well would make two `roomia` servers, so the registered entry is the only one.
    if !job_notifications {
        let servers = json!({"mcpServers": {"roomia": {
            "type": "stdio", "command": server.exe, "args": server.args,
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
    if !job_notifications {
        cmd.args(extra);
        return;
    }
    // The channel option takes a list of servers up to the next option, so it goes last, or
    // before a `--` that ends the options, where it cannot take the user's prompt.
    let end = extra
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(extra.len());
    cmd.args(&extra[..end]);
    cmd.args(["--dangerously-load-development-channels", "server:roomia"]);
    cmd.args(&extra[end..]);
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
            env: Vec::new(),
        };
        let cmd = started(command(
            &lead,
            Path::new("/r/.roomia"),
            Path::new("/bin/roomia"),
            home.path(),
            &["--resume".into()],
            false,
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
                ));
                assert!(envs(&cmd).contains(&("CLAUDE_CONFIG_DIR".into(), None)));
                assert!(envs(&cmd).contains(&(LEADER_VAR.into(), Some("claude".into()))));
                assert!(!args(&cmd).iter().any(|arg| arg == "--append-system-prompt"));
            },
        );
    }
}

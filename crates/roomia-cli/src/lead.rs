//! `roomia lead ACCOUNT`: an interactive leader session on any account, with roomia's MCP server
//! for the room and the user's global instructions.
//!
//! The session runs in the account's interactive config directory (its first alias, else
//! `~/.SERVICE-NAME`), never in the directory roomia's jobs use, so nothing done there reaches the
//! jobs. The primary runs in the CLI's own default directory. `ROOMIA_LEADER` tells the MCP server
//! and the status line which account leads.

use std::{
    env, fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use roomia_core::quota;
use serde_json::json;

use crate::{account, instances::LEADER_VAR};

/// Long enough for a blocking roomia call (11 min), as the MCP notes advise.
const MCP_TOOL_TIMEOUT_MS: &str = "660000";

#[derive(Debug)]
pub struct Lead {
    pub name: String,
    pub service: String,
    /// Config directory for the session; `None` runs the primary in the CLI's default.
    pub dir: Option<PathBuf>,
    /// Sign-in variables of a token or key account (never printed or stored).
    env: Vec<(String, String)>,
}

/// The account `name` leads as: `claude` or `codex` is the primary, anything else a registered
/// account of either service.
pub fn resolve(name: &str) -> Result<Lead> {
    let names = roomia_core::names::Names::load();
    let name = names.id(name);
    if matches!(name, "claude" | "codex") {
        return Ok(Lead {
            name: name.into(),
            service: name.into(),
            dir: None,
            env: Vec::new(),
        });
    }
    let account = account::find(name)?.with_context(|| {
        format!("no account named {name}; see `roomia account list` or lead with claude or codex")
    })?;
    ensure!(
        matches!(account.service.as_str(), "claude" | "codex"),
        "roomia lead supports claude and codex accounts, not {}",
        account.service
    );
    let dir = account
        .interactive_dir()
        .context("HOME is not set; add a directory with `roomia account alias`")?;
    let variable = quota::dir_variable(&account.service);
    let env = if account.auth == "login" {
        Vec::new()
    } else {
        account
            .env()?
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

/// The interactive CLI command for `lead` in `room`, with `exe` as roomia's MCP server.
pub fn command(lead: &Lead, room: &Path, exe: &Path, home: &Path, extra: &[String]) -> Command {
    let service = lead.service.as_str();
    let program = env::var(format!("ROOMIA_ACCOUNT_CLI_{}", service.to_uppercase()))
        .unwrap_or_else(|_| service.to_owned());
    let mut cmd = Command::new(program);
    for variable in account::AUTH_VARS {
        cmd.env_remove(variable);
    }
    for (key, value) in &lead.env {
        cmd.env(key, value);
    }
    let variable = quota::dir_variable(service).expect("claude or codex");
    match lead
        .dir
        .clone()
        .or_else(|| quota::primary_override(service))
    {
        Some(dir) => cmd.env(variable, dir),
        None => cmd.env_remove(variable),
    };
    cmd.env(LEADER_VAR, &lead.name);
    if env::var_os("MCP_TOOL_TIMEOUT").is_none() {
        cmd.env("MCP_TOOL_TIMEOUT", MCP_TOOL_TIMEOUT_MS);
    }
    let exe = exe.display().to_string();
    let room = room.display().to_string();
    if service == "claude" {
        let servers = json!({"mcpServers": {"roomia": {
            "type": "stdio", "command": exe, "args": ["--room", room, "mcp"],
        }}});
        cmd.arg("--mcp-config").arg(servers.to_string());
        // A config dir other than the default does not load `~/.claude/CLAUDE.md`.
        if lead.dir.is_some()
            && let Ok(text) = fs::read_to_string(home.join(".claude/CLAUDE.md"))
            && !text.trim().is_empty()
        {
            cmd.arg("--append-system-prompt").arg(text);
        }
    } else {
        // JSON strings and arrays of strings are valid TOML values.
        let args = json!(["--room", room, "mcp"]);
        for setting in [
            format!("mcp_servers.roomia.command={}", json!(exe)),
            format!("mcp_servers.roomia.args={args}"),
            "mcp_servers.roomia.tool_timeout_sec=660".to_owned(),
        ] {
            cmd.arg("-c").arg(setting);
        }
    }
    cmd.args(extra);
    cmd
}

/// Codex reads global instructions from `$CODEX_HOME/AGENTS.md`; say so when a lead session in
/// another directory would miss the user's.
fn codex_instructions_note(lead: &Lead, home: &Path) -> Option<String> {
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

pub fn run(room: &Path, name: &str, extra: &[String]) -> Result<()> {
    let lead = resolve(name)?;
    let home = PathBuf::from(env::var_os("HOME").context("HOME is not set")?);
    if let Some(dir) = &lead.dir {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
    }
    if let Some(note) = codex_instructions_note(&lead, &home) {
        eprintln!("{note}");
    }
    let room = room
        .canonicalize()
        .with_context(|| format!("no room at {}", room.display()))?;
    let cmd = command(&lead, &room, &env::current_exe()?, &home, extra);
    let error = roomia_core::platform::exec(cmd);
    bail!("could not start {}: {error}", lead.service)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn envs(cmd: &Command) -> Vec<(String, Option<String>)> {
        cmd.get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect()
    }

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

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
        let cmd = command(
            &lead,
            Path::new("/r/.roomia"),
            Path::new("/bin/roomia"),
            home.path(),
            &["--resume".into()],
        );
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
            "lead::tests::primary_leads_in_the_default_dir_without_repeating_instructions",
            |home| {
                fs::create_dir_all(home.join(".claude")).unwrap();
                fs::write(home.join(".claude/CLAUDE.md"), "Be terse.").unwrap();
                let lead = resolve("claude").unwrap();
                let cmd = command(&lead, Path::new("/r"), Path::new("/bin/roomia"), home, &[]);
                assert!(envs(&cmd).contains(&("CLAUDE_CONFIG_DIR".into(), None)));
                assert!(envs(&cmd).contains(&(LEADER_VAR.into(), Some("claude".into()))));
                assert!(!args(&cmd).iter().any(|arg| arg == "--append-system-prompt"));
            },
        );
    }

    #[test]
    fn codex_leads_with_mcp_settings() {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join(".codex")).unwrap();
        fs::write(home.path().join(".codex/AGENTS.md"), "Be terse.").unwrap();
        let lead = Lead {
            name: "codex2".into(),
            service: "codex".into(),
            dir: Some(home.path().join(".codex-codex2")),
            env: Vec::new(),
        };
        let cmd = command(
            &lead,
            Path::new("/r"),
            Path::new("/bin/roomia"),
            home.path(),
            &[],
        );
        assert_eq!(
            args(&cmd),
            [
                "-c",
                "mcp_servers.roomia.command=\"/bin/roomia\"",
                "-c",
                "mcp_servers.roomia.args=[\"--room\",\"/r\",\"mcp\"]",
                "-c",
                "mcp_servers.roomia.tool_timeout_sec=660",
            ]
        );
        assert_eq!(
            cmd.get_envs()
                .find(|(key, _)| *key == OsStr::new("CODEX_HOME"))
                .and_then(|(_, value)| value),
            Some(home.path().join(".codex-codex2").as_os_str())
        );
        assert!(codex_instructions_note(&lead, home.path()).is_some());
    }
}

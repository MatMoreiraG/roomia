//! `roomia lead ACCOUNT`: an interactive leader session on any account, with roomia's MCP server
//! for the room and the user's global instructions.
//!
//! Each CLI takes the MCP server its own way: Claude by `--mcp-config`, Codex by `-c
//! mcp_servers.*`, OpenCode by `OPENCODE_CONFIG_CONTENT` (as its adapter passes config), Copilot by
//! `--additional-mcp-config`. agy reads MCP servers only from `~/.gemini/config/mcp_config.json`,
//! so until roomia is registered there `lead agy` prints the block to add instead of starting it.
//!
//! A Claude or Codex account runs in its interactive config directory (its first alias, else
//! `~/.SERVICE-NAME`), never in the directory roomia's jobs use, so nothing done there reaches the
//! jobs. The primary runs in the CLI's own default directory; the other CLIs have only their
//! primary and keep their own environment, sign-in variables included. `ROOMIA_LEADER` tells the
//! MCP server and the status line which account leads; it is also put in the server's own
//! environment, since a CLI may start MCP servers with only a few of its variables.

use std::{
    env,
    ffi::OsStr,
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use roomia_core::{adapter::capture, instances::LEADER_VAR, quota, statusline};
use serde_json::{Value, json};

use crate::account;

/// Long enough for a blocking roomia call (11 min), as the MCP notes advise.
const MCP_TOOL_TIMEOUT_MS: &str = "660000";

/// The CLIs `roomia lead` can start, by their built-in agent name.
pub const LEADERS: [&str; 5] = ["claude", "codex", "opencode", "copilot", "agy"];

/// Where agy reads its MCP servers (`crates/NOTES.md`, Gemini CLI and Antigravity).
const AGY_MCP_CONFIG: &str = ".gemini/config/mcp_config.json";

#[derive(Debug)]
pub struct Lead {
    pub name: String,
    pub service: String,
    /// Config directory for the session; `None` runs the primary in the CLI's default.
    pub dir: Option<PathBuf>,
    /// Sign-in variables of a token or key account (never printed or stored).
    env: Vec<(String, String)>,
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

/// The interactive CLI command for `lead` in `room`, with `exe` as roomia's MCP server, or the
/// setup to do first when the CLI takes MCP servers only from a file.
pub fn command(
    lead: &Lead,
    room: &Path,
    exe: &Path,
    home: &Path,
    extra: &[String],
    job_notifications: bool,
) -> Result<Launch> {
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
    let exe = exe.display().to_string();
    let room_text = room.display().to_string();
    let args = json!(["--room", room_text, "mcp"]);
    let server_env = json!({LEADER_VAR: lead.name});
    match service {
        "claude" => {
            if env::var_os("MCP_TOOL_TIMEOUT").is_none() {
                cmd.env("MCP_TOOL_TIMEOUT", MCP_TOOL_TIMEOUT_MS);
            }
            let mut servers = json!({"mcpServers": {"roomia": {
                "type": "stdio", "command": exe, "args": args,
            }}});
            if job_notifications && claude_channel_supported(cmd.get_program()) {
                let server = &mut servers["mcpServers"]["roomia"];
                server["args"]
                    .as_array_mut()
                    .expect("MCP arguments")
                    .push(json!("--claude-channel"));
                server["env"] = server_env;
                // This variadic option needs a following flag to delimit its server list.
                cmd.args(["--dangerously-load-development-channels", "server:roomia"]);
            }
            cmd.arg("--mcp-config").arg(servers.to_string());
            // A config dir other than the default does not load `~/.claude/CLAUDE.md`.
            if lead.dir.is_some()
                && let Ok(text) = fs::read_to_string(home.join(".claude/CLAUDE.md"))
                && !text.trim().is_empty()
            {
                cmd.arg("--append-system-prompt").arg(text);
            }
        }
        "codex" => {
            // JSON strings and arrays of strings are valid TOML values. Codex passes MCP servers
            // only a few of its variables, so the leader's name goes in the server's `env`.
            for setting in [
                format!("mcp_servers.roomia.command={}", json!(exe)),
                format!("mcp_servers.roomia.args={args}"),
                "mcp_servers.roomia.tool_timeout_sec=660".to_owned(),
                format!("mcp_servers.roomia.env.{LEADER_VAR}={}", json!(lead.name)),
            ] {
                cmd.arg("-c").arg(setting);
            }
        }
        "opencode" => {
            // Added to any config the user already passes this way.
            let existing = env::var("OPENCODE_CONFIG_CONTENT").ok();
            let mut config = match existing.as_deref().map(serde_json::from_str::<Value>) {
                None => json!({}),
                Some(Ok(config)) if config.is_object() => config,
                Some(_) => bail!("OPENCODE_CONFIG_CONTENT is not a JSON object"),
            };
            if !config["mcp"].is_object() {
                config["mcp"] = json!({});
            }
            config["mcp"]["roomia"] = json!({
                "type": "local",
                "command": [exe.as_str(), "--room", room_text.as_str(), "mcp"],
                "environment": server_env,
                "enabled": true,
            });
            cmd.env("OPENCODE_CONFIG_CONTENT", config.to_string());
        }
        "copilot" => {
            let servers = json!({"mcpServers": {"roomia": {
                "type": "local", "command": exe, "args": args, "env": server_env, "tools": ["*"],
            }}});
            cmd.arg("--additional-mcp-config").arg(servers.to_string());
        }
        "agy" => {
            let file = home.join(AGY_MCP_CONFIG);
            if !registered(&file, room) {
                let block = json!({"mcpServers": {"roomia": {
                    "command": exe, "args": args, "env": server_env, "timeoutSeconds": 660,
                }}});
                return Ok(Launch::Setup(format!(
                    "agy reads MCP servers only from a file. Add this once to {} (or to \
                     <workspace>/.agents/mcp_config.json), next to any servers already there:\n{}",
                    file.display(),
                    serde_json::to_string_pretty(&block).expect("JSON")
                )));
            }
        }
        other => bail!("roomia lead cannot start {other}"),
    }
    cmd.args(extra);
    Ok(Launch::Run(cmd))
}

fn claude_channel_supported(program: &OsStr) -> bool {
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

/// Whether the MCP config `file` has a `roomia` server for `room`.
fn registered(file: &Path, room: &Path) -> bool {
    let Ok(config) = fs::read_to_string(file)
        .map_err(anyhow::Error::from)
        .and_then(|text| Ok(serde_json::from_str::<Value>(&text)?))
    else {
        return false;
    };
    let real = |path: &str| Path::new(path).canonicalize().ok();
    config["mcpServers"]["roomia"]["args"]
        .as_array()
        .is_some_and(|args| {
            args.iter()
                .filter_map(Value::as_str)
                .any(|arg| arg == room.to_string_lossy() || real(arg).as_deref() == Some(room))
        })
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
    if let Some(note) = codex_instructions_note(&lead, &home) {
        eprintln!("{note}");
    }
    let room = room
        .canonicalize()
        .with_context(|| format!("no room at {}", room.display()))?;
    let job_notifications = lead.service == "claude"
        && !no_job_notifications
        && statusline::Config::load(Some(&home), &room).on_finish_channel;
    match command(
        &lead,
        &room,
        &env::current_exe()?,
        &home,
        extra,
        job_notifications,
    )? {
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

    fn started(launch: Result<Launch>) -> Command {
        match launch.unwrap() {
            Launch::Run(cmd) => cmd,
            Launch::Setup(text) => panic!("asked for setup: {text}"),
        }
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
            "lead::tests::primary_leads_in_the_default_dir_without_repeating_instructions",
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
        let cmd = started(command(
            &lead,
            Path::new("/r"),
            Path::new("/bin/roomia"),
            home.path(),
            &[],
            false,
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

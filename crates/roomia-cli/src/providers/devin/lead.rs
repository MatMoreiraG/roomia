//! `roomia lead` for Devin: runs the CLI in-process and leaves permission mode to the user's own
//! settings.
//!
//! Devin CLI v3000.3+ reads MCP servers from dedicated `mcp_config.json` files instead of
//! `--config`. For this launch only, roomia points `XDG_CONFIG_HOME` at a scratch folder that
//! links the user's config entries through and adds the roomia server to `devin/mcp_config.json`;
//! the user's own files are never written.

use std::{fs, path::Path, process::Command};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::lead::{McpServer, Resume, SessionArgs};

/// Attach roomia's MCP server for this launch: `dir` becomes the child's `XDG_CONFIG_HOME` and
/// `source` the user's real config home it mirrors.
pub(crate) fn configure(
    cmd: &mut Command,
    server: &McpServer,
    dir: &Path,
    source: &Path,
) -> Result<()> {
    cmd.args(["--process-model", "in-process"]);
    write_mcp_config(dir, source, server)?;
    cmd.env("XDG_CONFIG_HOME", dir);
    Ok(())
}

/// Build `dir` as the child's `XDG_CONFIG_HOME`: link every entry of `source` through, except
/// `devin`, whose `mcp_config.json` is merged with the roomia server. The launch then sees the
/// user's own configuration plus roomia's, and nothing the user owns is written.
fn write_mcp_config(dir: &Path, source: &Path, server: &McpServer) -> Result<()> {
    if let Ok(entries) = fs::read_dir(source) {
        for entry in entries.flatten() {
            if entry.file_name() == "devin" {
                continue;
            }
            link_entry(&entry.path(), &dir.join(entry.file_name()));
        }
    }
    let devin = dir.join("devin");
    fs::create_dir_all(&devin)?;
    if let Ok(entries) = fs::read_dir(source.join("devin")) {
        for entry in entries.flatten() {
            if entry.file_name() == "mcp_config.json" {
                continue;
            }
            link_entry(&entry.path(), &devin.join(entry.file_name()));
        }
    }

    let source_file = source.join("devin/mcp_config.json");
    let mut config = match fs::read_to_string(&source_file) {
        Ok(text) if text.trim().is_empty() => json!({}),
        Ok(text) => serde_json::from_str::<Value>(&text)
            .with_context(|| format!("{} is not valid JSON", source_file.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", source_file.display()));
        }
    };
    let config_object = config
        .as_object_mut()
        .with_context(|| format!("{} must contain a JSON object", source_file.display()))?;
    let servers = config_object
        .entry("mcpServers")
        .or_insert_with(|| json!({}));
    let servers = servers.as_object_mut().with_context(|| {
        format!(
            "{} has a non-object mcpServers value",
            source_file.display()
        )
    })?;
    let entry = json!({
        "command": server.exe, "args": server.args, "env": server.env,
    });
    if let Some(existing) = servers.get("roomia")
        && existing.get("args") != Some(&server.args)
    {
        eprintln!(
            "roomia: replacing devin MCP server for a different room in {}",
            source_file.display()
        );
    }
    servers.insert("roomia".into(), entry);

    let file = devin.join("mcp_config.json");
    let mut contents = serde_json::to_vec_pretty(&config)?;
    contents.push(b'\n');
    fs::write(&file, &contents)?;
    // The merged file can carry the user's own secrets; keep it private.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Link `src` at `dst`, copying when the platform refuses a link. A failure only narrows what
/// the leader sees, so it is reported, not fatal.
fn link_entry(src: &Path, dst: &Path) {
    if let Err(error) = mirror(src, dst) {
        eprintln!(
            "roomia: could not link {} into the leader's config home: {error}",
            src.display()
        );
    }
}

fn mirror(src: &Path, dst: &Path) -> std::io::Result<()> {
    match link(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => copy(src, dst),
    }
}

#[cfg(unix)]
fn link(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

#[cfg(windows)]
fn link(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        std::os::windows::fs::symlink_dir(src, dst)
    } else {
        std::os::windows::fs::symlink_file(src, dst)
    }
}

#[cfg(not(any(unix, windows)))]
fn link(_src: &Path, _dst: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("links are not supported"))
}

fn copy(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() && !src.is_symlink() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)?.flatten() {
            copy(&entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        fs::copy(src, dst).map(|_| ())
    }
}

/// Options of the user's extra arguments that choose the session themselves.
const SESSION_OPTIONS: &[&str] = &["-r", "--resume", "-c", "--continue"];

/// The session part of a Devin launch (`roomia_core::adapters::devin::LEAD_SESSIONS`): nothing for
/// a new session (Devin has no option to pick its id); `--resume ID` to resume; no fork.
pub(crate) fn session(resume: Option<&Resume>, extra: &[String]) -> Result<SessionArgs> {
    let Some(resume) = resume else {
        return Ok(SessionArgs::default());
    };
    if resume.fork {
        bail!("Devin has no option to branch a session");
    }
    // After `--` come positional arguments, not options.
    let chosen = extra.iter().take_while(|arg| *arg != "--").any(|arg| {
        SESSION_OPTIONS
            .iter()
            .any(|option| arg == option || arg.starts_with(&format!("{option}=")))
    });
    ensure!(
        !chosen,
        "--resume cannot be combined with Devin's own session options after --"
    );
    let Some(id) = resume.session.clone() else {
        bail!("Devin needs the session id to resume (roomia lead devin --resume ID)");
    };
    Ok(SessionArgs {
        args: vec!["--resume".into(), id.clone()],
        id: Some(id),
        ..SessionArgs::default()
    })
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, process::Command};

    use roomia_core::{adapters::devin::CLI, instances::LEADER_VAR, leaders::RUN_VAR};
    use serde_json::json;

    use super::*;
    use crate::lead::{
        Lead, command,
        test_support::{args, envs, started},
    };

    fn server() -> McpServer {
        McpServer {
            exe: "/bin/roomia".into(),
            room: "/r/.roomia".into(),
            args: json!(["--room", "/r/.roomia", "mcp"]),
            env: json!({LEADER_VAR: "devin", RUN_VAR: "run1"}),
        }
    }

    /// A user's config home with one MCP server of their own and a roomia settings folder.
    fn source() -> (tempfile::TempDir, std::path::PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let source = home.path().join("xdg");
        fs::create_dir_all(source.join("devin")).unwrap();
        fs::write(
            source.join("devin/mcp_config.json"),
            r#"{"mcpServers":{"mine":{"command":"echo","args":["x"]}}}"#,
        )
        .unwrap();
        fs::write(source.join("devin/config.json"), "{}").unwrap();
        fs::create_dir_all(source.join("roomia")).unwrap();
        fs::write(source.join("roomia/settings.json"), "{}").unwrap();
        (home, source)
    }

    #[test]
    fn attaches_roomia_mcp_server_for_this_launch_only() {
        let (_home, source) = source();
        let user_file = source.join("devin/mcp_config.json");
        let before = fs::read_to_string(&user_file).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new(CLI);
        configure(&mut cmd, &server(), dir.path(), &source).unwrap();

        let envs = envs(&cmd);
        assert!(
            envs.contains(&(
                "XDG_CONFIG_HOME".into(),
                Some(dir.path().display().to_string())
            )),
            "{envs:?}"
        );

        let written: Value = serde_json::from_str(
            &fs::read_to_string(dir.path().join("devin/mcp_config.json")).unwrap(),
        )
        .unwrap();
        let servers = written["mcpServers"].as_object().unwrap();
        assert!(
            servers.contains_key("mine"),
            "user server kept: {servers:?}"
        );
        let roomia = &servers["roomia"];
        assert_eq!(roomia["command"], "/bin/roomia");
        assert_eq!(roomia["args"], json!(["--room", "/r/.roomia", "mcp"]));
        assert_eq!(roomia["env"][LEADER_VAR], "devin");
        assert_eq!(roomia["env"][RUN_VAR], "run1");

        // The user's own file is byte-identical; the launch reads a scratch copy.
        assert_eq!(fs::read_to_string(&user_file).unwrap(), before);
        // Other config entries link through, so the launch keeps the user's settings.
        assert!(dir.path().join("devin/config.json").exists());
        assert!(dir.path().join("roomia/settings.json").exists());
    }

    #[test]
    fn mcp_config_survives_a_missing_or_empty_user_file() {
        let empty = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        configure(&mut Command::new(CLI), &server(), dir.path(), empty.path()).unwrap();
        let written: Value = serde_json::from_str(
            &fs::read_to_string(dir.path().join("devin/mcp_config.json")).unwrap(),
        )
        .unwrap();
        assert!(written["mcpServers"].get("roomia").is_some());

        let blank = tempfile::tempdir().unwrap();
        fs::create_dir_all(blank.path().join("devin")).unwrap();
        fs::write(blank.path().join("devin/mcp_config.json"), "  \n").unwrap();
        let dir = tempfile::tempdir().unwrap();
        configure(&mut Command::new(CLI), &server(), dir.path(), blank.path()).unwrap();
        let written: Value = serde_json::from_str(
            &fs::read_to_string(dir.path().join("devin/mcp_config.json")).unwrap(),
        )
        .unwrap();
        assert!(written["mcpServers"].get("roomia").is_some());
    }

    #[test]
    fn devin_leads_in_process_without_dangerous_and_keeps_its_own_environment() {
        let home = tempfile::tempdir().unwrap();
        let context = tempfile::tempdir().unwrap();
        let lead = Lead {
            name: "devin".into(),
            service: "devin".into(),
            dir: None,
            env: Vec::new(),
        };
        let cmd = started(command(
            &lead,
            Path::new("/r/.roomia"),
            Path::new("/bin/roomia"),
            home.path(),
            &["--model".into(), "swe-2-flash".into()],
            false,
            &SessionArgs::default(),
            "run1",
            Some(context.path()),
        ));
        assert_eq!(cmd.get_program(), CLI);
        let passed = args(&cmd);
        assert_eq!(
            passed,
            ["--process-model", "in-process", "--model", "swe-2-flash"]
        );
        assert!(
            !passed
                .iter()
                .any(|arg| arg == "--permission-mode" || arg == "dangerous"),
            "{passed:?}"
        );
        let envs = envs(&cmd);
        assert!(envs.contains(&(LEADER_VAR.into(), Some("devin".into()))));
        assert!(envs.contains(&(
            "XDG_CONFIG_HOME".into(),
            Some(context.path().display().to_string())
        )));
        for other in ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "MCP_TOOL_TIMEOUT"] {
            assert!(
                !envs.iter().any(|(key, _)| key == other),
                "unexpected env {other}"
            );
        }
    }

    #[test]
    fn session_resumes_by_id_and_refuses_fork_and_missing_id() {
        let fresh = session(None, &[]).unwrap();
        assert!(fresh.subcommand.is_empty());
        assert!(fresh.args.is_empty());
        assert_eq!(fresh.id, None);

        let resume = Resume {
            session: Some("marked-article".into()),
            fork: false,
        };
        let resumed = session(Some(&resume), &[]).unwrap();
        assert!(resumed.subcommand.is_empty());
        assert_eq!(resumed.args, ["--resume", "marked-article"]);
        assert_eq!(resumed.id.as_deref(), Some("marked-article"));

        let missing_id = Resume {
            session: None,
            fork: false,
        };
        assert!(session(Some(&missing_id), &[]).is_err());

        for fork_session in [Some("marked-article".into()), None] {
            let err = session(
                Some(&Resume {
                    session: fork_session,
                    fork: true,
                }),
                &[],
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("no option to branch"), "{err}");
        }
    }

    #[test]
    fn session_options_after_double_dash_are_not_options() {
        let extra = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let resume = Resume {
            session: Some("abc".into()),
            ..Resume::default()
        };
        let resumed = session(Some(&resume), &extra(&["--", "--resume=x"])).unwrap();
        assert_eq!(resumed.args, ["--resume", "abc"]);
        let resumed = session(Some(&resume), &extra(&["--", "-c"])).unwrap();
        assert_eq!(resumed.args, ["--resume", "abc"]);

        for flag in ["-r", "--resume", "--resume=x", "-c", "--continue"] {
            assert!(
                session(Some(&resume), &extra(&[flag, "--"])).is_err(),
                "expected error for {flag}"
            );
        }
    }
}

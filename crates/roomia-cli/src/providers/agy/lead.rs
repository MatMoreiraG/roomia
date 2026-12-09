//! `roomia lead` for agy: before starting agy, keep roomia registered in
//! `~/.gemini/config/mcp_config.json`.

use std::{fs, io::Write, path::Path};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::lead::{McpServer, Resume, SessionArgs};

/// Where agy reads its MCP servers (`crates/NOTES.md`, Gemini CLI and Antigravity).
const MCP_CONFIG: &str = ".gemini/config/mcp_config.json";

/// Keep roomia registered for this room before agy starts.
pub(crate) fn setup(home: &Path, server: &McpServer) -> Result<()> {
    let file = home.join(MCP_CONFIG);
    let text = match fs::read_to_string(&file) {
        Ok(text) if text.trim().is_empty() => None,
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", file.display()));
        }
    };
    let mut config = match text {
        Some(text) => serde_json::from_str::<Value>(&text)
            .with_context(|| format!("{} is not valid JSON", file.display()))?,
        None => json!({}),
    };
    let config_object = config
        .as_object_mut()
        .with_context(|| format!("{} must contain a JSON object", file.display()))?;
    let servers = config_object
        .entry("mcpServers")
        .or_insert_with(|| json!({}));
    let servers = servers
        .as_object_mut()
        .with_context(|| format!("{} has a non-object mcpServers value", file.display()))?;
    let entry = json!({
        "command": server.exe, "args": server.args, "env": server.env, "timeoutSeconds": 660,
    });

    if let Some(existing) = servers.get("roomia") {
        if existing.get("args") != Some(&server.args) {
            eprintln!(
                "roomia: replacing agy MCP server for a different room in {}",
                file.display()
            );
        }
        if existing == &entry {
            return Ok(());
        }
    }
    servers.insert("roomia".into(), entry);

    let parent = file
        .parent()
        .with_context(|| format!("{} has no parent directory", file.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("could not create {}", parent.display()))?;
    let mut contents = serde_json::to_vec_pretty(&config)?;
    contents.push(b'\n');
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("could not create a temporary file in {}", parent.display()))?;
    temporary
        .write_all(&contents)
        .with_context(|| format!("could not write {}", file.display()))?;
    temporary
        .persist(&file)
        .with_context(|| format!("could not atomically write {}", file.display()))?;
    Ok(())
}

/// The session part of an agy launch (`roomia_core::adapters::agy::LEAD_SESSIONS`): nothing for
/// a new session (no option to set its id); `--conversation ID` to resume; no fork.
pub(crate) fn session(resume: Option<&Resume>) -> anyhow::Result<SessionArgs> {
    let Some(resume) = resume else {
        return Ok(SessionArgs::default());
    };
    if resume.fork {
        anyhow::bail!("agy has no option to branch a conversation");
    }
    let Some(id) = resume.session.clone() else {
        anyhow::bail!("agy needs the conversation id to resume (roomia lead agy --resume ID)");
    };
    Ok(SessionArgs {
        args: vec!["--conversation".into(), id.clone()],
        id: Some(id),
        ..SessionArgs::default()
    })
}

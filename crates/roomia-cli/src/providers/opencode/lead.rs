//! `roomia lead` for OpenCode: the MCP server by `OPENCODE_CONFIG_CONTENT`, as its adapter passes
//! config.

use std::{env, process::Command};

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::lead::McpServer;

pub(crate) fn configure(cmd: &mut Command, server: &McpServer) -> Result<()> {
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
        "command": [server.exe.as_str(), "--room", server.room.as_str(), "mcp"],
        "environment": server.env,
        "enabled": true,
    });
    cmd.env("OPENCODE_CONFIG_CONTENT", config.to_string());
    Ok(())
}

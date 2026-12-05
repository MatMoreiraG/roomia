//! `roomia lead` for agy: it reads MCP servers only from `~/.gemini/config/mcp_config.json`, so
//! until roomia is registered there `lead agy` prints the block to add instead of starting it.

use std::{fs, path::Path};

use serde_json::{Value, json};

use crate::lead::McpServer;

/// Where agy reads its MCP servers (`crates/NOTES.md`, Gemini CLI and Antigravity).
const MCP_CONFIG: &str = ".gemini/config/mcp_config.json";

/// The one-time setup to print when roomia is not yet registered for `room`.
pub(crate) fn setup(home: &Path, room: &Path, server: &McpServer) -> Option<String> {
    let file = home.join(MCP_CONFIG);
    if registered(&file, room) {
        return None;
    }
    let block = json!({"mcpServers": {"roomia": {
        "command": server.exe, "args": server.args, "env": server.env, "timeoutSeconds": 660,
    }}});
    Some(format!(
        "agy reads MCP servers only from a file. Add this once to {} (or to \
         <workspace>/.agents/mcp_config.json), next to any servers already there:\n{}",
        file.display(),
        serde_json::to_string_pretty(&block).expect("JSON")
    ))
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

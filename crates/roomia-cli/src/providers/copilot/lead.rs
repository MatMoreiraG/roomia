//! `roomia lead` for Copilot: the MCP server by `--additional-mcp-config`.

use std::process::Command;

use serde_json::json;

use crate::lead::McpServer;

pub(crate) fn configure(cmd: &mut Command, server: &McpServer) {
    let servers = json!({"mcpServers": {"roomia": {
        "type": "local", "command": server.exe, "args": server.args, "env": server.env,
        "tools": ["*"],
    }}});
    cmd.arg("--additional-mcp-config").arg(servers.to_string());
}

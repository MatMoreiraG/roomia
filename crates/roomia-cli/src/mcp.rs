use std::{
    env, fs,
    io::{BufRead, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use clap::ValueEnum;
use roomia_core::{
    adapter::Config,
    quota::{Quota, Reading},
    room::Room,
};
use serde_json::{Value, json};

use crate::{Agent, open_command};

const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_MINUTES: usize = 20;

pub fn serve(room: &Room, mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line)? != 0 {
        let response = match serde_json::from_slice(&line) {
            Ok(request) => dispatch(room, request),
            Err(_) => Some(rpc_error(&Value::Null, -32700, "Parse error")),
        };
        if let Some(response) = response {
            serde_json::to_writer(&mut output, &response)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
        line.clear();
    }
    Ok(())
}

fn rpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn dispatch(room: &Room, request: Value) -> Option<Value> {
    let method = request["method"].as_str();
    let id = request.get("id");
    if request["jsonrpc"] != "2.0"
        || method.is_none()
        || id.is_some_and(|id| !(id.is_string() || id.is_number() || id.is_null()))
    {
        return Some(rpc_error(&Value::Null, -32600, "Invalid Request"));
    }
    let id = id?;
    let params = &request["params"];
    let result = match method? {
        "initialize" => {
            let requested = params["protocolVersion"].as_str();
            let version = requested.filter(|version| VERSIONS.contains(version));
            json!({
                "protocolVersion": version.unwrap_or(VERSIONS[0]),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "roomia", "version": env!("CARGO_PKG_VERSION")}
            })
        }
        "notifications/initialized" => return None,
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => {
            let (text, is_error) = match call_tool(room, params) {
                Ok(Value::String(text)) => (text, false),
                Ok(value) => (value.to_string(), false),
                Err(error) => (format!("{error:#}"), true),
            };
            json!({"content": [{"type": "text", "text": text}], "isError": is_error})
        }
        _ => return Some(rpc_error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn tools() -> Vec<Value> {
    let agent = json!({"type": "string", "enum": Agent::ALL.map(Agent::name)});
    let string = json!({"type": "string"});
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": {"type": "object", "properties": properties, "required": required}
        })
    };
    vec![
        tool(
            "room_status",
            "Read the board, recent minutes, installed agents and sessions.",
            json!({"n": {"type": "integer", "minimum": 0, "default": DEFAULT_MINUTES}}),
            &[],
        ),
        tool(
            "call_agent",
            "Delegate a task to an agent in its persistent room session.",
            json!({"agent": agent, "task": string, "model": string}),
            &["agent", "task"],
        ),
        tool(
            "quota",
            "Read quota usage and reset times.",
            json!({"agent": agent}),
            &[],
        ),
        tool(
            "append_minutes",
            "Append an entry to the room minutes.",
            json!({"author": string, "text": string}),
            &["author", "text"],
        ),
        tool(
            "write_board",
            "Replace the room board.",
            json!({"text": string}),
            &["text"],
        ),
        tool(
            "open_command",
            "Get the shell command to resume an agent interactively.",
            json!({"agent": agent}),
            &["agent"],
        ),
    ]
}

fn call_tool(room: &Room, params: &Value) -> Result<Value> {
    let name = params["name"].as_str().context("expected a tool name")?;
    let empty = json!({});
    let args = params.get("arguments").unwrap_or(&empty);
    ensure!(args.is_object(), "arguments must be an object");
    let string = |key: &str| {
        args[key]
            .as_str()
            .with_context(|| format!("{key} must be a string"))
    };
    let agent = || -> Result<Agent> {
        Agent::from_str(string("agent")?, false).map_err(anyhow::Error::msg)
    };

    match name {
        "room_status" => {
            let n = match args.get("n") {
                Some(n) => n
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .context("n must be a non-negative integer")?,
                None => DEFAULT_MINUTES,
            };
            let installed: Vec<_> = Agent::ALL
                .into_iter()
                .map(Agent::name)
                .filter(|name| installed(room.path(), name))
                .collect();
            Ok(json!({
                "board": room.read_board()?,
                "minutes": room.recent_minutes(n)?,
                "installed_agents": installed,
                "sessions": room.sessions()?
            }))
        }
        "call_agent" => {
            let model = args
                .get("model")
                .map(|_| string("model").map(str::to_owned))
                .transpose()?;
            call_agent(room, agent()?, string("task")?, model)
        }
        "quota" => {
            let agents = if args.get("agent").is_some() {
                vec![agent()?]
            } else {
                Agent::ALL.to_vec()
            };
            let now = Utc::now();
            let quotas: Vec<_> = agents
                .into_iter()
                .map(|agent| {
                    let quota = agent.adapter(Config::default()).quota(room);
                    quota_json(quota, now)
                })
                .collect();
            Ok(json!({"quotas": quotas}))
        }
        "append_minutes" => {
            let author = string("author")?;
            ensure!(
                !author.contains(['\r', '\n']),
                "author must be on a single line"
            );
            room.append_minutes(author, string("text")?)?;
            Ok(json!({"ok": true}))
        }
        "write_board" => {
            room.write_board(string("text")?)?;
            Ok(json!({"ok": true}))
        }
        "open_command" => Ok(json!(open_command(agent()?, room)?)),
        _ => bail!("Unknown tool: {name}"),
    }
}

fn installed(room: &Path, name: &str) -> bool {
    env::var_os("PATH").is_some_and(|path| {
        env::split_paths(&path).any(|dir| {
            fs::metadata(room.join(dir).join(name))
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
    })
}

fn call_agent(room: &Room, agent: Agent, task: &str, model: Option<String>) -> Result<Value> {
    let adapter = agent.adapter(Config {
        model,
        ..Config::default()
    });
    check_quota(&adapter.quota(room))?;
    let prompt = format!(
        "You are a subagent in a roomia room at {}. Read board.md and the recent minutes.md first. \
         Write any file deliverable into deliverables/. Reply with a short summary.\n\n{task}",
        room.path().display(),
    );
    let turn = adapter.call(room, &prompt)?;
    let first_line = task.lines().next().unwrap_or_default();
    let summary: String = turn.text.chars().take(200).collect();
    room.append_minutes(&format!("{} did: {first_line}", agent.name()), &summary)?;
    Ok(json!({
        "text": turn.text,
        "session_id": turn.session_id,
        "input_tokens": turn.usage.input_tokens,
        "cached_tokens": turn.usage.cached_tokens,
        "output_tokens": turn.usage.output_tokens,
        "seconds": turn.seconds
    }))
}

fn check_quota(quota: &Quota) -> Result<()> {
    for window in &quota.windows {
        let used = match window.used {
            Reading::Exact(value) | Reading::Range(value, _) => value,
            Reading::Unknown => continue,
        };
        if matches!(window.name.as_str(), "5 h" | "Weekly") && used >= 95.0 {
            let reset = window
                .resets_at
                .map_or_else(|| "unknown".into(), |time| time.to_rfc3339());
            bail!(
                "{} {} quota is {}; reset time: {reset}",
                quota.agent,
                window.name,
                window.used
            );
        }
    }
    Ok(())
}

fn quota_json(quota: Quota, now: DateTime<Utc>) -> Value {
    let windows: Vec<_> = quota
        .windows
        .iter()
        .map(|window| {
            let used = match window.used {
                Reading::Exact(value) => json!({"kind": "exact", "value": value}),
                Reading::Range(low, high) => json!({"kind": "range", "low": low, "high": high}),
                Reading::Unknown => json!({"kind": "unknown"}),
            };
            json!({
                "name": window.name, "used": used, "resets_at": window.resets_at,
                "age_seconds": window.read_at.map(|time| (now - time).num_seconds().max(0)),
                "note": window.note(&quota.agent, now)
            })
        })
        .collect();
    json!({"agent": quota.agent, "windows": windows, "plan": quota.plan, "error": quota.error})
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomia_core::quota::Window;

    #[test]
    fn quota_range_uses_the_low_end() {
        let mut quota = Quota {
            agent: "agy".into(),
            windows: vec![Window {
                name: "Weekly".into(),
                used: Reading::Range(94.9, 100.0),
                resets_at: None,
                read_at: None,
            }],
            plan: None,
            error: None,
        };
        assert!(check_quota(&quota).is_ok());
        quota.windows[0].used = Reading::Range(95.0, 100.0);
        assert!(
            check_quota(&quota)
                .unwrap_err()
                .to_string()
                .contains("reset time: unknown")
        );
        quota.windows[0].used = Reading::Unknown;
        assert!(check_quota(&quota).is_ok());
    }
}

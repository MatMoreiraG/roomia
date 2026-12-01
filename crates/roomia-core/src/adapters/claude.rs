use std::{env, process::Command};

use anyhow::{Result, ensure};
use chrono::Utc;
use serde_json::{Map, Value, json};

use crate::{
    adapter::{self, Adapter, Config, Turn, Usage, command, json_lines, spawn, tokens, turn},
    quota::{CLAUDE_CACHE, Quota, claude_info, read_claude},
    room::{Room, atomic_write},
};

#[derive(Default)]
pub struct Claude(pub Config);

impl Adapter for Claude {
    fn name(&self) -> &str {
        "claude"
    }

    fn call(&self, room: &Room, prompt: &str) -> Result<Turn> {
        adapter::call(self.name(), room, &self.0, |session| {
            let mut cmd = claude_command(room);
            cmd.args(["-p", prompt, "--output-format", "stream-json", "--verbose"]);
            if let Some(id) = session {
                cmd.args(["--resume", id]);
            }
            self.0.model_arg(&mut cmd, "--model");
            let output = spawn(cmd, self.0.timeout, |line| cache_rate_event(room, line))?;
            ensure!(
                output.status.success(),
                "Claude CLI exited with {}",
                output.status
            );
            parse(&output.stdout)
        })
    }

    fn interactive_cmd(&self, room: &Room) -> Option<Command> {
        let id = room.session(self.name())?;
        let mut cmd = claude_command(room);
        cmd.args(["--resume", &id]);
        Some(cmd)
    }

    fn quota(&self, room: &Room) -> Quota {
        read_claude(&self.0.home, room.path(), Utc::now())
    }
}

fn claude_command(room: &Room) -> Command {
    let mut cmd = command("claude", room.path());
    for (key, _) in env::vars_os() {
        if key == "CLAUDECODE" || key.to_string_lossy().starts_with("CLAUDE_CODE_") {
            cmd.env_remove(key);
        }
    }
    cmd
}

fn fields(value: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|key| {
            let field = value.get(key)?;
            (!field.is_object() && !field.is_array()).then(|| ((*key).into(), field.clone()))
        })
        .collect()
}

fn cache_rate_event(room: &Room, line: &[u8]) -> Result<()> {
    let Ok(event) = serde_json::from_slice::<Value>(line) else {
        return Ok(());
    };
    let Some(info) = claude_info(&event) else {
        return Ok(());
    };
    let mut clean = fields(
        info,
        &[
            "status",
            "resetsAt",
            "rateLimitType",
            "overageStatus",
            "overageResetsAt",
            "isUsingOverage",
            "utilization",
        ],
    );
    let mut unified = Map::new();
    for key in ["five_hour", "seven_day"] {
        let window = &info["unifiedWindows"][key];
        if window.is_object() {
            unified.insert(
                key.into(),
                Value::Object(fields(window, &["utilization", "resetsAt", "status"])),
            );
        }
    }
    clean.insert("unifiedWindows".into(), Value::Object(unified));
    let event = json!({
        "type": "rate_limit_event",
        "rate_limit_info": clean,
        "written_at": Utc::now(),
    });
    atomic_write(
        &room.path().join(CLAUDE_CACHE),
        &serde_json::to_vec(&event)?,
    )
}

fn parse(bytes: &[u8]) -> Result<Turn> {
    let mut session = None;
    let mut result = None;
    for event in json_lines(bytes) {
        match event["type"].as_str() {
            Some("system") if event["subtype"] == "init" => {
                session = event["session_id"].as_str().map(str::to_owned);
            }
            Some("result") => result = Some(event),
            _ => {}
        }
    }
    let result = result.ok_or_else(|| anyhow::anyhow!("Claude did not return a result"))?;
    ensure!(
        result["is_error"].as_bool() != Some(true),
        "Claude reported a failed turn"
    );
    let usage = &result["usage"];
    turn(
        session.as_deref().or_else(|| result["session_id"].as_str()),
        result["result"].as_str(),
        Usage {
            input_tokens: tokens(usage, "input_tokens"),
            cached_tokens: tokens(usage, "cache_read_input_tokens"),
            output_tokens: tokens(usage, "output_tokens"),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::Reading;

    #[test]
    fn parses_result_and_caches_rate_event() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let bytes = br#"
{"type":"system","subtype":"init","session_id":"session-1"}
{"type":"rate_limit_event","rate_limit_info":{"rateLimitType":"five_hour","utilization":0.42}}
{"type":"result","result":"Done","usage":{"input_tokens":10,"cache_read_input_tokens":4,"output_tokens":5}}
"#;
        for line in bytes.split(|byte| *byte == b'\n') {
            cache_rate_event(&room, line)?;
        }
        let reply = parse(bytes)?;
        assert_eq!(reply.session_id, "session-1");
        assert_eq!(reply.text, "Done");
        assert_eq!(
            reply.usage,
            Usage {
                input_tokens: 10,
                cached_tokens: 4,
                output_tokens: 5
            }
        );
        let quota = read_claude(dir.path(), room.path(), Utc::now());
        assert_eq!(quota.windows[0].used, Reading::Exact(42.0));
        Ok(())
    }
}

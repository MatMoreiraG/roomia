use std::process::Command;

use anyhow::Result;
use chrono::Utc;
use serde_json::Value;

use crate::{
    adapter::{self, Adapter, Config, Turn, Usage, command, json_lines, spawn, tokens, turn},
    quota::{Quota, read_codex},
    room::Room,
};

#[derive(Default)]
pub struct Codex(pub Config);

impl Adapter for Codex {
    fn name(&self) -> &str {
        "codex"
    }

    fn call(&self, room: &Room, prompt: &str) -> Result<Turn> {
        adapter::call(self.name(), room, &self.0, prompt, |session, prompt| {
            let mut cmd = command(self.name(), &room.workspace());
            cmd.args(["exec", "--sandbox", "workspace-write"]);
            cmd.arg("--cd").arg(room.workspace());
            if let Some(dir) = room.notes_dir() {
                cmd.arg("--add-dir").arg(dir);
            }
            if let Some(id) = session {
                cmd.args(["resume", id]);
            }
            cmd.args(["--skip-git-repo-check", "--json"]);
            self.0.model_arg(&mut cmd, "-m");
            cmd.args(["--", prompt]);
            let output = spawn(cmd, self.0.timeout, |_| Ok(()))?;
            if !output.status.success()
                && let Some(message) = failure(&output.stdout)
            {
                anyhow::bail!("Codex reported a failed turn: {message}");
            }
            output.ensure_success("Codex")?;
            parse(&output.stdout)
        })
    }

    fn interactive_cmd(&self, room: &Room) -> Option<Command> {
        let id = room.session(self.name())?;
        let mut cmd = command(self.name(), &room.workspace());
        cmd.args(["resume", &id]);
        if let Some(dir) = room.notes_dir() {
            cmd.arg("--add-dir").arg(dir);
        }
        Some(cmd)
    }

    fn quota(&self, _room: &Room) -> Quota {
        read_codex(&self.0.home, Utc::now())
    }
}

/// The error message of a `turn.failed` event, if the run had one.
fn failure(bytes: &[u8]) -> Option<String> {
    json_lines(bytes)
        .find(|event| event["type"] == "turn.failed")
        .and_then(|event| event["error"]["message"].as_str().map(str::to_owned))
}

pub(crate) fn event_text(event: &Value) -> Option<&str> {
    (event["type"] == "item.completed" && event["item"]["type"] == "agent_message")
        .then(|| event["item"]["text"].as_str())
        .flatten()
}

fn parse(bytes: &[u8]) -> Result<Turn> {
    let mut session = None;
    let mut text = None;
    let mut usage = Usage::default();
    for event in json_lines(bytes) {
        match event["type"].as_str() {
            Some("thread.started") => session = event["thread_id"].as_str().map(str::to_owned),
            Some("item.completed") if event["item"]["type"] == "agent_message" => {
                text = event_text(&event).map(str::to_owned);
            }
            Some("turn.completed") => {
                let counts: &Value = &event["usage"];
                usage = Usage {
                    input_tokens: tokens(counts, "input_tokens"),
                    cached_tokens: tokens(counts, "cached_input_tokens"),
                    output_tokens: tokens(counts, "output_tokens"),
                };
            }
            Some("turn.failed") => anyhow::bail!("Codex reported a failed turn"),
            _ => {}
        }
    }
    turn(session.as_deref(), text.as_deref(), usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_final_message_and_usage() -> Result<()> {
        let reply = parse(
            br#"
{"type":"thread.started","thread_id":"thread-1"}
{"type":"item.completed","item":{"type":"agent_message","text":"Working"}}
{"type":"item.completed","item":{"type":"agent_message","text":"Done"}}
{"type":"turn.completed","usage":{"input_tokens":14,"cached_input_tokens":3,"output_tokens":8}}
"#,
        )?;
        assert_eq!(reply.session_id, "thread-1");
        assert_eq!(reply.text, "Done");
        assert_eq!(
            reply.usage,
            Usage {
                input_tokens: 14,
                cached_tokens: 3,
                output_tokens: 8
            }
        );
        Ok(())
    }
}

use std::process::Command;

use anyhow::{Result, ensure};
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
        adapter::call(self.name(), room, &self.0, |session| {
            let mut cmd = command(self.name(), room.path());
            cmd.arg("exec");
            if let Some(id) = session {
                cmd.args(["resume", id]);
            }
            cmd.args(["--skip-git-repo-check", "--json"]);
            self.0.model_arg(&mut cmd, "-m");
            cmd.args(["--", prompt]);
            let output = spawn(cmd, self.0.timeout, |_| Ok(()))?;
            ensure!(
                output.status.success(),
                "Codex CLI exited with {}",
                output.status
            );
            parse(&output.stdout)
        })
    }

    fn interactive_cmd(&self, room: &Room) -> Option<Command> {
        let id = room.session(self.name())?;
        let mut cmd = command(self.name(), room.path());
        cmd.args(["resume", &id]);
        Some(cmd)
    }

    fn quota(&self, _room: &Room) -> Quota {
        read_codex(&self.0.home, Utc::now())
    }
}

fn parse(bytes: &[u8]) -> Result<Turn> {
    let mut session = None;
    let mut text = None;
    let mut usage = Usage::default();
    for event in json_lines(bytes) {
        match event["type"].as_str() {
            Some("thread.started") => session = event["thread_id"].as_str().map(str::to_owned),
            Some("item.completed") if event["item"]["type"] == "agent_message" => {
                text = event["item"]["text"].as_str().map(str::to_owned);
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

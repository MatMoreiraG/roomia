//! OpenCode: the door to free models (DeepSeek, etc.). Suite v1 and v2 of the benchmark showed free models pass
//! well-specified tasks, so this is where a leader routes junior work to save the paid quotas.

use std::process::Command;

use anyhow::{Result, bail};
use serde_json::Value;

use crate::{
    adapter::{self, Adapter, Config, Turn, Usage, command, json_lines, spawn, turn},
    quota::Quota,
    room::Room,
};

const ERROR_PREFIX: &str = "OpenCode reported an error";

#[derive(Default)]
pub struct OpenCode(pub Config);

impl Adapter for OpenCode {
    fn name(&self) -> &str {
        "opencode"
    }

    fn call(&self, room: &Room, prompt: &str) -> Result<Turn> {
        adapter::call(self.name(), room, &self.0, |session| {
            let mut cmd = command(self.name(), room.path());
            // `--standalone`: a private server, so a call never depends on (or disturbs) the user's TUI service.
            cmd.args(["run", "--standalone", "--format", "json"]);
            if let Some(id) = session {
                cmd.args(["--session", id]);
            }
            self.0.model_arg(&mut cmd, "--model");
            // OpenCode takes its project dir from $PWD, not the process cwd (found in the benchmark).
            cmd.env("PWD", room.path());
            cmd.arg(prompt);
            let output = spawn(cmd, self.0.timeout, |_| Ok(()))?;
            let parsed = parse(&output.stdout);
            // An error event is the most precise message; otherwise fall back to the CLI's stderr.
            if let Err(error) = &parsed
                && !error.to_string().starts_with(ERROR_PREFIX)
            {
                output.ensure_success("opencode")?;
            }
            parsed
        })
    }

    fn interactive_cmd(&self, room: &Room) -> Option<Command> {
        let id = room.session(self.name())?;
        let mut cmd = command(self.name(), room.path());
        cmd.args(["--session", &id]);
        Some(cmd)
    }

    fn quota(&self, _room: &Room) -> Quota {
        quota()
    }
}

/// Free models have no readable quota; a rate-limit error shows up as a failed call.
pub fn quota() -> Quota {
    Quota {
        agent: "opencode".into(),
        windows: Vec::new(),
        plan: Some("free".into()),
        error: Some("free models: no quota to read".into()),
    }
}

fn parse(bytes: &[u8]) -> Result<Turn> {
    let mut session = None;
    let mut text = Vec::new();
    let mut usage = Usage::default();
    for event in json_lines(bytes) {
        if let Some(id) = event["sessionID"].as_str() {
            session = Some(id.to_owned());
        }
        match event["type"].as_str() {
            Some("error") => {
                let error = &event["error"];
                let message = error["message"]
                    .as_str()
                    .or_else(|| error["data"]["message"].as_str())
                    .unwrap_or("unknown error");
                bail!("{ERROR_PREFIX}: {message}");
            }
            Some("text") => {
                if let Some(part) = event["part"]["text"].as_str() {
                    text.push(part.to_owned());
                }
            }
            Some("step_finish") => {
                let tokens = &event["part"]["tokens"];
                let count = |value: &Value| value.as_u64().unwrap_or_default();
                usage.input_tokens += count(&tokens["input"]);
                usage.cached_tokens += count(&tokens["cache"]["read"]);
                usage.output_tokens += count(&tokens["output"]) + count(&tokens["reasoning"]);
            }
            _ => {}
        }
    }
    let text = (!text.is_empty()).then(|| text.join("\n"));
    turn(session.as_deref(), text.as_deref(), usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_reply_across_steps() -> Result<()> {
        let out = br#"{"type":"step_start","sessionID":"ses_1","part":{"type":"step-start"}}
{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"Looking."}}
{"type":"step_finish","sessionID":"ses_1","part":{"tokens":{"input":100,"output":5,"reasoning":2,"cache":{"read":40,"write":0}}}}
{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"Done"}}
{"type":"step_finish","sessionID":"ses_1","part":{"tokens":{"input":10,"output":3,"reasoning":0,"cache":{"read":60,"write":0}}}}
"#;
        let reply = parse(out)?;
        assert_eq!(reply.session_id, "ses_1");
        assert_eq!(reply.text, "Looking.\nDone");
        assert_eq!(
            reply.usage,
            Usage {
                input_tokens: 110,
                cached_tokens: 100,
                output_tokens: 10
            }
        );
        Ok(())
    }

    #[test]
    fn reports_error_event() {
        let out = br#"{"type":"error","sessionID":"ses_2","error":{"type":"provider.no-route","message":"Model unavailable: opencode/nope"}}"#;
        let error = parse(out).unwrap_err().to_string();
        assert!(
            error.contains("Model unavailable: opencode/nope"),
            "{error}"
        );
    }
}

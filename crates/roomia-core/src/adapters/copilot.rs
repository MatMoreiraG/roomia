use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{Datelike, Utc};

use crate::{
    adapter::{
        self, Adapter, Config, Effort, Turn, Usage, command, json_lines, spawn_checked, turn,
    },
    quota::Quota,
    room::Room,
};

const ERROR_PREFIX: &str = "Copilot reported an error";

#[derive(Default)]
pub struct Copilot(pub Config);

impl Adapter for Copilot {
    fn name(&self) -> &str {
        "copilot"
    }

    fn call(&self, room: &Room, prompt: &str) -> Result<Turn> {
        adapter::call(
            self.name(),
            room,
            &self.0,
            prompt,
            |config, role, session, prompt| {
                let mut cmd = headless_cmd(config, room, session.resume.as_deref(), prompt);
                if role.capabilities.shell.is_empty() {
                    cmd.args(["--deny-tool", "shell"]);
                }
                let cmd = adapter::role_command(cmd, self.name(), config, room, role, || {
                    state_dirs(&config.home)
                })?;
                let output = spawn_checked(
                    cmd,
                    config.process_limits().for_cli(),
                    |line| {
                        if let Ok(event) = serde_json::from_slice::<serde_json::Value>(line)
                            && let Some(id) = event["data"]["sessionId"]
                                .as_str()
                                .or_else(|| event["sessionId"].as_str())
                        {
                            session.observed = Some(id.to_owned());
                        }
                        Ok(())
                    },
                    || Ok(()),
                )?;
                let parsed = parse(&output.stdout);
                if let Err(error) = &parsed
                    && !error.to_string().starts_with(ERROR_PREFIX)
                {
                    output.ensure_success("copilot")?;
                }
                parsed
            },
        )
    }

    fn interactive_cmd(&self, room: &Room) -> Option<Command> {
        let id = room.session(self.name())?;
        let mut cmd = command(self.name(), &room.workspace());
        cmd.args(&self.0.args).args(["--resume", &id]);
        Some(cmd)
    }

    fn quota(&self, room: &Room) -> Quota {
        quota(room)
    }
}

fn headless_cmd(config: &Config, room: &Room, session: Option<&str>, prompt: &str) -> Command {
    let mut cmd = command("copilot", &room.workspace());
    cmd.args([
        "-p",
        prompt,
        "--output-format",
        "json",
        "--no-ask-user",
        "--allow-all-tools",
    ]);
    let model = config.effective_model("copilot");
    if let Some(model) = &model {
        cmd.args(["--model", model]);
    }
    // The CLI rejects --reasoning-effort for the default "auto" model, so only send it with an explicit model.
    let explicit_model = model.as_deref().is_some_and(|m| m != "auto");
    if let Some(effort) = config.effort.filter(|_| explicit_model) {
        let level = match effort {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh | Effort::Max => "xhigh",
        };
        cmd.args(["--reasoning-effort", level]);
    }
    if let Some(id) = session {
        cmd.args(["--resume", id]);
    }
    cmd.args(&config.args);
    cmd
}

fn state_dirs(home: &Path) -> Result<Vec<PathBuf>> {
    let home = home
        .canonicalize()
        .context("could not resolve Copilot home")?;
    let path = home.join(".copilot");
    match fs::symlink_metadata(&path) {
        Ok(metadata) => ensure!(
            metadata.is_dir(),
            "Copilot sandbox path must be a directory: {}",
            path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(&path)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(vec![path.canonicalize()?])
}

pub fn quota(room: &Room) -> Quota {
    quota_costs(room.costs().ok().as_deref())
}

pub fn quota_path(path: &Path) -> Quota {
    let room_costs = fs::read_to_string(path.join("costs.log")).ok().map(|text| {
        text.lines()
            .filter_map(|line| serde_json::from_str::<crate::room::CostEntry>(line).ok())
            .collect::<Vec<_>>()
    });
    quota_costs(room_costs.as_deref())
}

fn quota_costs(costs: Option<&[crate::room::CostEntry]>) -> Quota {
    let now = Utc::now();
    let mut total = 0_u64;
    if let Some(costs) = costs {
        for entry in costs
            .iter()
            .filter(|entry| entry.agent == "copilot")
            .filter(|entry| entry.time.year() == now.year() && entry.time.month() == now.month())
        {
            if let Some(note) = &entry.note
                && let Some(value) = premium_requests(note)
            {
                total = total.saturating_add(value);
            }
        }
    }
    Quota {
        agent: "copilot".into(),
        windows: Vec::new(),
        limits: Default::default(),
        plan: Some("free".into()),
        error: Some(format!(
            "Copilot Free balance is unknown; {total} premium requests this month"
        )),
    }
}

fn premium_requests(note: &str) -> Option<u64> {
    note.rsplit_once("premium requests: ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
}

fn parse(bytes: &[u8]) -> Result<Turn> {
    let mut session = None;
    let mut text = Vec::new();
    let mut premium = None;
    let mut result_premium = None;
    for event in json_lines(bytes) {
        match event["type"].as_str() {
            Some("session.start") => {
                session = event["data"]["sessionId"].as_str().map(str::to_owned);
            }
            Some("assistant.message") => {
                let tool_requests = event["data"]["toolRequests"].as_array();
                if tool_requests.is_none_or(|tools| tools.is_empty())
                    && let Some(content) = event["data"]["content"].as_str()
                {
                    text.push(content.to_owned());
                }
                if event["data"]["phase"].as_str() == Some("final_answer")
                    && let Some(content) = event["data"]["content"].as_str()
                {
                    text.clear();
                    text.push(content.to_owned());
                }
            }
            Some("session.usage_checkpoint") => {
                if let Some(total) = event["data"]["totalPremiumRequests"].as_u64() {
                    premium = Some(total);
                }
            }
            Some("model.call_final_result")
                if event["data"]["result"]
                    .as_str()
                    .is_some_and(|result| result != "success") =>
            {
                let message = event["data"]["error"]
                    .as_str()
                    .or_else(|| event["data"]["result"].as_str())
                    .unwrap_or("model call failed");
                bail!("{ERROR_PREFIX}: {message}");
            }
            Some("result") => {
                session = session.or_else(|| event["sessionId"].as_str().map(str::to_owned));
                result_premium = event["usage"]["premiumRequests"].as_u64();
                if event["exitCode"].as_i64().is_some_and(|code| code != 0) {
                    bail!("{ERROR_PREFIX}: CLI exited with code {}", event["exitCode"]);
                }
            }
            _ => {}
        }
    }
    let premium = result_premium.or(premium).unwrap_or(0);
    let text = (!text.is_empty()).then(|| text.join("\n"));
    let mut reply = turn(session.as_deref(), text.as_deref(), Usage::default())?;
    reply.cost_note = Some(format!("premium requests: {premium}"));
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_headless_args_session_model_and_effort() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let config = Config {
            model: Some("gpt-5".into()),
            effort: Some(Effort::Max),
            args: vec!["--fixture".into()],
            ..Config::default()
        };
        let cmd = headless_cmd(&config, &room, Some("session-1"), "prompt");
        let args: Vec<_> = cmd.get_args().collect();
        assert!(args.windows(2).any(|pair| pair == ["-p", "prompt"]));
        assert!(
            args.iter()
                .any(|arg| arg.to_str() == Some("--output-format"))
        );
        assert!(args.iter().any(|arg| arg.to_str() == Some("--no-ask-user")));
        assert!(
            args.iter()
                .any(|arg| arg.to_str() == Some("--allow-all-tools"))
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--resume", "session-1"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--reasoning-effort", "xhigh"])
        );
        assert!(args.windows(2).any(|pair| pair == ["--model", "gpt-5"]));
        Ok(())
    }

    #[test]
    fn parses_reply_and_premium_usage() -> Result<()> {
        let out = br#"{"type":"session.start","data":{"sessionId":"copilot-1"}}
{"type":"assistant.message","data":{"content":"Working","toolRequests":[]}}
{"type":"session.usage_checkpoint","data":{"totalPremiumRequests":3}}
{"type":"assistant.message","data":{"content":"Done","phase":"final_answer","toolRequests":[]}}
{"type":"result","sessionId":"copilot-1","exitCode":0,"usage":{"premiumRequests":1}}
"#;
        let reply = parse(out)?;
        assert_eq!(reply.session_id, "copilot-1");
        assert_eq!(reply.text, "Done");
        assert_eq!(reply.usage, Usage::default());
        assert_eq!(reply.cost_note.as_deref(), Some("premium requests: 1"));
        Ok(())
    }

    #[test]
    fn reports_model_and_exit_errors() {
        let model = br#"{"type":"model.call_final_result","data":{"result":"error","error":"Model unavailable"}}"#;
        assert!(
            parse(model)
                .unwrap_err()
                .to_string()
                .contains("Model unavailable")
        );
        let exit = br#"{"type":"result","sessionId":"copilot-2","exitCode":7,"usage":{"premiumRequests":0}}"#;
        assert!(
            parse(exit)
                .unwrap_err()
                .to_string()
                .contains("Copilot reported")
        );
    }
}

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use roomia_core::{
    adapter::{Config, Effort},
    call_policy::{Mode, RoomPolicy},
    jobs::{self, Jobs},
    room::Room,
    route::{Settings, Tier, infer_tier},
};
use serde_json::{Value, json};

use crate::{Agent, mcp::check_quota, route_task};

#[derive(Default)]
pub struct Options {
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub estimate: Option<f64>,
    pub timeout: Option<Duration>,
    pub background: Option<bool>,
    pub tier: Option<Tier>,
    pub mcp: bool,
}

struct Attempt {
    agent: Agent,
    config: Config,
}

impl Attempt {
    fn to_json(&self) -> Value {
        json!({
            "agent": self.agent.name(),
            "model": self.config.model,
            "args": self.config.args,
            "effort": self.config.effort,
            "estimate": self.config.estimate,
            "timeout_secs": self.config.timeout.as_secs(),
            "timeout_nanos": self.config.timeout.subsec_nanos(),
        })
    }

    fn from_json(value: &Value) -> Result<Self> {
        let seconds = value["timeout_secs"]
            .as_u64()
            .context("missing job timeout")?;
        let nanos = value["timeout_nanos"]
            .as_u64()
            .context("missing job timeout nanoseconds")?;
        ensure!(nanos < 1_000_000_000, "invalid job timeout nanoseconds");
        Ok(Self {
            agent: Agent::parse(value["agent"].as_str().context("missing job agent")?)?,
            config: Config {
                model: value["model"].as_str().map(str::to_owned),
                args: value
                    .get("args")
                    .map(|args| serde_json::from_value(args.clone()))
                    .transpose()?
                    .unwrap_or_default(),
                effort: serde_json::from_value(value["effort"].clone())?,
                estimate: value["estimate"].as_f64(),
                timeout: Duration::new(seconds, nanos as u32),
                ..Config::default()
            },
        })
    }
}

pub fn validate_estimate(minutes: f64) -> Result<f64> {
    ensure!(
        minutes.is_finite() && minutes > 0.0 && (minutes * 60.0).is_finite(),
        "estimate must be a positive number of minutes"
    );
    Ok(minutes)
}

pub fn config(
    agent: Agent,
    options: &Options,
    settings: &Settings,
    policy: &RoomPolicy,
) -> (Config, Mode) {
    let model = options
        .model
        .clone()
        .or_else(|| settings.model(agent.name()).map(str::to_owned));
    let (timeout, mode) = settings.call_limits(agent.name(), policy);
    let config = Config {
        model,
        args: settings.args(agent.name()).to_vec(),
        effort: options.effort.or_else(|| settings.effort(agent.name())),
        estimate: options.estimate,
        timeout: options.timeout.unwrap_or(timeout),
        ..Config::default()
    };
    let mode = match options.background {
        Some(true) => Mode::Background,
        Some(false) => Mode::Sync,
        None => mode,
    };
    (config, mode)
}

pub fn call(room: &Room, name: &str, task: &str, options: Options) -> Result<Value> {
    let settings = Settings::load(room.path())?;
    let policy = RoomPolicy::load(room.path())?;
    let auto = name == "auto";
    let agents = if auto {
        let tier = options.tier.unwrap_or_else(|| infer_tier(task));
        let count = if options.mcp && tier == Tier::Junior {
            2
        } else {
            1
        };
        route_task(room, task, Some(tier), &settings)?
            .ranked
            .into_iter()
            .take(count)
            .map(|candidate| Agent::parse(&candidate.agent))
            .collect::<Result<Vec<_>>>()?
    } else {
        vec![Agent::parse(name)?]
    };
    let mut background = false;
    let mut total = Duration::ZERO;
    let attempts = agents
        .into_iter()
        .map(|agent| {
            let (config, mode) = config(agent, &options, &settings, &policy);
            background |= policy.background(mode, config.timeout);
            total = total.saturating_add(config.timeout);
            Attempt { agent, config }
        })
        .collect::<Vec<_>>();
    let first = attempts.first().context("no agent to call")?;
    if options.mcp {
        if !auto {
            check_quota(&first.agent.adapter(first.config.clone()).quota(room))?;
        }
        background |= policy.max_block.is_some_and(|limit| total > limit);
    }
    if background {
        let plan = json!({
            "attempts": attempts.iter().map(Attempt::to_json).collect::<Vec<_>>(),
            "mcp": options.mcp,
            "auto": auto,
        });
        Jobs::new(room).start(room, first.agent.name(), &first.config, task, plan)
    } else {
        execute(room, task, attempts, options.mcp, auto, None)
    }
}

pub fn run_job(room: &Room, id: &str) -> Result<()> {
    Jobs::new(room).run(id, |task, plan| {
        let attempts = plan["attempts"]
            .as_array()
            .context("missing job attempts")?
            .iter()
            .map(Attempt::from_json)
            .collect::<Result<Vec<_>>>()?;
        execute(
            room,
            task,
            attempts,
            plan["mcp"] == true,
            plan["auto"] == true,
            Some(id),
        )
    })
}

fn execute(
    room: &Room,
    task: &str,
    attempts: Vec<Attempt>,
    mcp: bool,
    auto: bool,
    id: Option<&str>,
) -> Result<Value> {
    let prompt = if mcp {
        format!(
            "You are a subagent in a roomia room at {}. Read board.md and the recent minutes.md first. \
             Write any file deliverable into deliverables/. Reply with a short summary.\n\n{task}",
            room.path().display(),
        )
    } else {
        task.to_owned()
    };
    let first_line = task.lines().next().unwrap_or_default();
    let mut failures = Vec::new();
    let mut attempts = attempts.into_iter().peekable();
    while let Some(Attempt { agent, config }) = attempts.next() {
        let name = agent.name();
        let model = config.effective_model(name);
        let effort = config.effort;
        if let Some(id) = id {
            jobs::check_cancelled()?;
            Jobs::new(room).attempt(id, name, &config)?;
        }
        let turn = match agent.adapter(config).call(room, &prompt) {
            Ok(turn) => turn,
            Err(error) => {
                let failure = format!("{name}: {error:#}");
                if (mcp && auto) || id.is_some() {
                    room.append_minutes(&format!("{name} failed: {first_line}"), &failure)?;
                }
                if id.is_some() {
                    jobs::check_cancelled()?;
                }
                if attempts.peek().is_none() {
                    if !auto {
                        return Err(error);
                    }
                    failures.push(name.to_owned());
                    return Err(error.context(failures.join("\n")));
                }
                failures.push(failure);
                continue;
            }
        };
        if mcp || id.is_some() {
            let summary: String = turn.text.chars().take(200).collect();
            room.append_minutes(&format!("{name} did: {first_line}"), &summary)?;
        }
        return Ok(json!({
            "agent": name,
            "model": model,
            "effort": effort,
            "text": turn.text,
            "session_id": turn.session_id,
            "input_tokens": turn.usage.input_tokens,
            "cached_tokens": turn.usage.cached_tokens,
            "output_tokens": turn.usage.output_tokens,
            "seconds": turn.seconds,
        }));
    }
    anyhow::bail!("no job attempts")
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomia_core::call_policy::parse_duration;
    use std::fs;

    #[test]
    fn call_effort_overrides_agent_default_and_survives_the_job_plan() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(
            dir.path().join("routing.toml"),
            "[codex]\nargs = ['--search']\neffort = 'medium'",
        )?;
        let settings = Settings::load(dir.path())?;
        let policy = RoomPolicy::default();
        let options = Options::default();
        let (defaults, _) = config(Agent::Agy, &options, &settings, &policy);
        assert_eq!(defaults.effort, None);
        let (agent, _) = config(Agent::Codex, &options, &settings, &policy);
        assert_eq!(agent.effort, Some(Effort::Medium));
        let options = Options {
            effort: Some(Effort::Max),
            ..options
        };
        let (config, _) = config(Agent::Codex, &options, &settings, &policy);
        let attempt = Attempt {
            agent: Agent::Codex,
            config,
        };
        let decoded = Attempt::from_json(&attempt.to_json())?;
        assert_eq!(decoded.config.args, ["--search"]);
        assert_eq!(decoded.config.effort, Some(Effort::Max));
        Ok(())
    }

    #[test]
    fn resolves_limits_in_call_agent_room_default_order() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config_for =
            |agent, model: Option<&str>, timeout, background| -> Result<(Config, Mode)> {
                Ok(config(
                    agent,
                    &Options {
                        model: model.map(str::to_owned),
                        timeout,
                        background,
                        ..Options::default()
                    },
                    &Settings::load(dir.path())?,
                    &RoomPolicy::load(dir.path())?,
                ))
            };
        let (defaults, mode) = config_for(Agent::Codex, None, None, None)?;
        assert_eq!(defaults.timeout, parse_duration("10m")?);
        assert_eq!(mode, Mode::Sync);
        fs::write(
            dir.path().join("room.toml"),
            "[calls]\nmode = 'auto'\ntimeout = '30m'\n",
        )?;
        fs::write(
            dir.path().join("routing.toml"),
            r#"
[codex]
model = "gpt-6.2-sol"
timeout = "40m"
mode = "background"
[local]
timeout = "20h"
"#,
        )?;
        let (room, mode) = config_for(Agent::Agy, None, None, None)?;
        assert_eq!(room.timeout, parse_duration("30m")?);
        assert_eq!(mode, Mode::Auto);
        let (agent, mode) = config_for(Agent::Codex, None, None, None)?;
        assert_eq!(agent.timeout, parse_duration("40m")?);
        assert_eq!(mode, Mode::Background);
        let (override_model, override_mode) = config_for(Agent::Codex, Some("other"), None, None)?;
        assert_eq!(override_model.model.as_deref(), Some("other"));
        assert_eq!(override_model.timeout, agent.timeout);
        assert_eq!(override_mode, mode);
        let (local, _) = config_for(Agent::Local, None, None, None)?;
        assert_eq!(local.timeout, parse_duration("20h")?);
        let timeout = parse_duration("90s")?;
        let (explicit, mode) = config_for(Agent::Codex, None, Some(timeout), Some(false))?;
        assert_eq!(explicit.timeout, timeout);
        assert_eq!(mode, Mode::Sync);
        fs::write(dir.path().join("routing.toml"), "[codex]\ntimeout = 'bad'")?;
        assert!(
            format!("{:#}", Settings::load(dir.path()).err().unwrap()).contains("routing.toml")
        );
        fs::write(dir.path().join("room.toml"), "[mcp]\nmax_block = 'bad'")?;
        assert!(format!("{:#}", RoomPolicy::load(dir.path()).err().unwrap()).contains("room.toml"));
        Ok(())
    }
}

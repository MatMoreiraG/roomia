use super::Config;
use crate::merge_queue;
use crate::merge_queue::MergeOutcome;
use crate::roles;
use crate::worker_folders::WorkerCall;
use anyhow::Context;
use anyhow::Result;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
}

impl Usage {
    pub(crate) fn add(&mut self, usage: Self) {
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(usage.cached_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
    }

    pub(crate) fn since(self, previous: Self) -> Self {
        if self.input_tokens < previous.input_tokens {
            return self;
        }
        Self {
            input_tokens: self.input_tokens - previous.input_tokens,
            cached_tokens: self.cached_tokens.saturating_sub(previous.cached_tokens),
            output_tokens: self.output_tokens.saturating_sub(previous.output_tokens),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct CallMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_start: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_end: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<u64>,
}

impl CallMetrics {
    pub(crate) fn request(&mut self, input_tokens: Option<u64>) {
        if self.steps.is_none() {
            self.context_start = input_tokens;
        }
        self.context_end = input_tokens;
        *self.steps.get_or_insert(0) += 1;
    }
}

#[derive(Debug)]
pub struct Turn {
    pub session_id: String,
    pub text: String,
    pub usage: Usage,
    pub seconds: f64,
    pub metrics: CallMetrics,
    pub(crate) session_totals: Option<Usage>,
    pub(crate) warning: Option<TurnReport>,
    pub(crate) verification_denials: Vec<String>,
    pub(crate) worktree_merge_blocked: bool,
    pub(crate) cost_note: Option<String>,
    /// How `[check]` ended in the merge queue for a job checkout (issues 88 and 350).
    pub(crate) check: Option<crate::check::GateOutcome>,
    /// The shell commands the agent ran, where the adapter's output shows them (#247). `None`
    /// when the adapter cannot see them: nothing is recorded then.
    pub(crate) shell_commands: Option<Vec<String>>,
}

/// The warning stays displayable for the worker while the turn carries a structured outcome.
#[derive(Debug, Default)]
pub(crate) struct TurnReport {
    pub(super) warning: Option<String>,
    pub(super) merge: Option<Value>,
}

impl std::fmt::Display for TurnReport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.warning.as_deref().unwrap_or_default())
    }
}

pub(crate) fn merge_warning(outcome: &MergeOutcome) -> Option<String> {
    if outcome.state == merge_queue::MergeState::WaitingForReview {
        return outcome.reason.clone();
    }
    if outcome.state.landed() {
        return outcome.warning.clone();
    }
    let reason = outcome.reason.as_deref().unwrap_or("merge blocked");
    let warning = format!("Automatic merge blocked: {reason}");
    Some(match &outcome.recovery {
        Some(recovery) => format!("{warning}\n{recovery}"),
        None => warning,
    })
}

impl Turn {
    /// Rebuild the turn a waiting caller needs from a finished job's result (`Jobs::wait`), the
    /// inverse of [`Self::result`] for the reply, the session, the usage and a blocked merge.
    /// A job that ended `blocked` counts as a blocked merge.
    pub fn from_job_result(result: &Value) -> Self {
        let text = |name: &str| result[name].as_str().map(str::to_owned);
        let tokens = |name: &str| result[name].as_u64().unwrap_or_default();
        let blocked = result["status"] == "blocked";
        let warning = text("warning").or_else(|| blocked.then(|| text("error")).flatten());
        Self {
            session_id: text("session_id").unwrap_or_default(),
            text: text("text").unwrap_or_default(),
            usage: Usage {
                input_tokens: tokens("input_tokens"),
                cached_tokens: tokens("cached_tokens"),
                output_tokens: tokens("output_tokens"),
            },
            seconds: result["seconds"].as_f64().unwrap_or_default(),
            metrics: CallMetrics::default(),
            session_totals: None,
            warning: (warning.is_some() || !result["merge"].is_null()).then(|| TurnReport {
                warning,
                merge: (!result["merge"].is_null()).then(|| result["merge"].clone()),
            }),
            verification_denials: serde_json::from_value(result["verification_denials"].clone())
                .unwrap_or_default(),
            worktree_merge_blocked: blocked || result["worktree_merge_blocked"] == true,
            cost_note: None,
            check: None,
            shell_commands: None,
        }
    }

    pub fn merge(&self) -> Option<&Value> {
        self.warning.as_ref()?.merge.as_ref()
    }

    pub(crate) fn add_verification_denials(&mut self, denied: impl IntoIterator<Item = String>) {
        let previous = self.verification_denials.len();
        for command in denied {
            if !self.verification_denials.contains(&command) {
                self.verification_denials.push(command);
            }
        }
        let added = &self.verification_denials[previous..];
        if !added.is_empty() {
            self.text = format!(
                "Claude denied permission for {}.\n{}",
                added.join(", "),
                self.text
            );
        }
    }

    /// This turn and the fix round after it as one: the later reply, with the usage and the time
    /// of both.
    pub(crate) fn followed_by(mut self, mut next: Self) -> Self {
        next.add_verification_denials(self.verification_denials.drain(..));
        let mut usage = self.usage;
        usage.add(next.usage);
        Self {
            usage,
            seconds: self.seconds + next.seconds,
            warning: self.warning,
            cost_note: self.cost_note.or(next.cost_note.clone()),
            ..next
        }
    }

    pub fn result(&self, agent: &str, config: &Config) -> Value {
        let mut result = json!({
            "agent": config.agent(agent),
            "role": config.role.as_deref().unwrap_or_else(|| roles::default_role(agent).name()),
            "model": config.effective_model(agent),
            "effort": config.effort,
            "text": self.text,
            "session_id": self.session_id,
            "input_tokens": self.usage.input_tokens,
            "cached_tokens": self.usage.cached_tokens,
            "output_tokens": self.usage.output_tokens,
            "seconds": self.seconds,
        });
        result["account"] = config.account_name(agent).into();
        if let Some(worker) = config.worker.as_ref().and_then(WorkerCall::record) {
            result["worker"] = worker;
        }
        if let (Some(result), Value::Object(metrics)) =
            (result.as_object_mut(), json!(self.metrics))
        {
            result.extend(metrics);
        }
        // One field only: a `warnings` copy of the same text doubled large results.
        if let Some(warning) = self
            .warning
            .as_ref()
            .and_then(|report| report.warning.as_ref())
        {
            result["warning"] = warning.as_str().into();
        }
        if let Some(merge) = self.merge() {
            result["merge"] = merge.clone();
        }
        if !self.verification_denials.is_empty() {
            result["verification_denials"] = json!(self.verification_denials);
        }
        if self.worktree_merge_blocked {
            result["worktree_merge_blocked"] = true.into();
        }
        if let Some(check) = &self.check {
            result["check"] = check.to_value();
        }
        result
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    Ultra,
}

impl Effort {
    pub const ALL: [Self; 5] = [Self::Low, Self::Medium, Self::High, Self::Xhigh, Self::Max];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
        }
    }

    /// Codex can run its catalog's ultra level when the role allows maximum effort.
    pub fn allowed_by(self, adapter: &str, ceiling: Self) -> bool {
        if self == Self::Ultra {
            return adapter == "codex" && ceiling >= Self::Max;
        }
        self <= ceiling
    }
}

impl FromStr for Effort {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .chain([Self::Ultra])
            .find(|level| level.name() == value)
            .with_context(|| {
                format!(
                    "unsupported effort {value:?}; expected low, medium, high, xhigh, max, or ultra"
                )
            })
    }
}

pub(crate) fn json_lines(bytes: &[u8]) -> impl Iterator<Item = Value> + '_ {
    bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
}

pub(crate) fn turn(session: Option<&str>, text: Option<&str>, usage: Usage) -> Result<Turn> {
    Ok(Turn {
        session_id: session
            .filter(|id| !id.trim().is_empty())
            .context("CLI did not return a session ID")?
            .into(),
        text: text
            .filter(|text| !text.trim().is_empty())
            .context("CLI did not return a reply")?
            .into(),
        usage,
        seconds: 0.0,
        metrics: CallMetrics::default(),
        session_totals: None,
        warning: None,
        verification_denials: Vec::new(),
        worktree_merge_blocked: false,
        cost_note: None,
        check: None,
        shell_commands: None,
    })
}

pub(crate) fn tokens(usage: &Value, key: &str) -> u64 {
    usage[key].as_u64().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_carries_its_warning_in_one_field_only() -> Result<()> {
        let mut turn = turn(Some("s"), Some("reply"), Usage::default())?;
        let warning = "Workspace changes between snapshots shared with chair 2";
        turn.warning = Some(TurnReport {
            warning: Some(warning.into()),
            merge: None,
        });
        let result = turn.result("codex", &Config::default());
        assert_eq!(result["warning"], warning);
        assert!(result.get("warnings").is_none(), "{result}");
        Ok(())
    }
}

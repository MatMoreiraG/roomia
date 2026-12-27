use std::{
    collections::BTreeMap,
    fs, io,
    path::{Component, Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    adapter::{Config, Effort},
    platform::SandboxHome,
    profile::ROOM_TOML_TABLES,
    workspace::Access,
};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
pub const DEFAULT_HARD_TIMEOUT: Duration = Duration::from_secs(3600);
pub const DEFAULT_PROGRESS_CHARS: usize = 400;
/// Writing jobs run in their own Git checkout unless the room turns it off (issue 72).
pub const DEFAULT_WORKTREES: bool = true;
/// Days a blocked, failed or cancelled job keeps its build folders after its record ended
/// (#232); `[workspace] build_retention_days = 0` keeps them until the job is dismissed.
pub const DEFAULT_BUILD_RETENTION_DAYS: u32 = 7;
/// The leader must have read an agent's card within this many minutes to call it (issue 142).
pub const DEFAULT_CARD_READ_MINUTES: u64 = 30;

/// What differs between a call's requested model/effort and the account's `call_defaults`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallDefaultDiff {
    pub default_model: Option<String>,
    pub requested_model: Option<String>,
    pub default_effort: Option<String>,
    pub requested_effort: Option<String>,
}

impl CallDefaultDiff {
    /// Human-readable summary of requested vs default model/effort (for the approval card and logs).
    pub fn detail(&self) -> String {
        let mut parts = Vec::new();
        if let (Some(want), Some(got)) = (&self.default_model, &self.requested_model) {
            parts.push(format!("model {got} (default {want})"));
        }
        if let (Some(want), Some(got)) = (&self.default_effort, &self.requested_effort) {
            parts.push(format!("effort {got} (default {want})"));
        }
        parts.join(", ")
    }
}

/// Compare a call's model and effort with the account's default (`call_defaults` in
/// settings.json). No default, or a field the default leaves out, accepts anything and returns
/// `Ok(None)`. A model listed in `approved_models` (exact match), at the account's default effort
/// (or no effort), also returns `Ok(None)`. A difference without a `model_reason` is refused; with
/// a `model_reason`, returns `Ok(Some(diff))` so the caller can ask for approval in the app.
pub fn check_call_default(
    account: &str,
    default: Option<&crate::settings::CallDefault>,
    model: Option<&str>,
    effort: Option<&str>,
    model_reason: Option<&str>,
) -> Result<Option<CallDefaultDiff>> {
    let Some(default) = default else {
        return Ok(None);
    };
    let approved_model =
        model.is_some_and(|got| default.approved_models.iter().any(|entry| entry == got));
    let at_default_or_no_effort = match (default.effort.as_deref(), effort) {
        (_, None) => true,
        (Some(want), Some(got)) => want.eq_ignore_ascii_case(got),
        (None, Some(_)) => false,
    };
    if approved_model && at_default_or_no_effort {
        return Ok(None);
    }
    let model_diff = default
        .first_model()
        .zip(model)
        .filter(|(want, got)| !want.eq_ignore_ascii_case(got));
    let effort_diff = default
        .effort
        .as_deref()
        .zip(effort)
        .filter(|(want, got)| !want.eq_ignore_ascii_case(got));
    if model_diff.is_none() && effort_diff.is_none() {
        return Ok(None);
    }
    if !model_reason.is_some_and(|reason| !reason.trim().is_empty()) {
        match (model_diff, effort_diff) {
            (Some((want, got)), None) => bail!(
                "{account} defaults to {want} in call_defaults. To call {got}, add a model_reason with one or two lines explaining why this model is needed."
            ),
            (None, Some((want, got))) => bail!(
                "{account} defaults to effort {want} in call_defaults. To call with effort {got}, add a model_reason with one or two lines explaining why this effort is needed."
            ),
            (Some((want_model, got_model)), Some((want_effort, got_effort))) => bail!(
                "{account} defaults to {want_model} (effort {want_effort}) in call_defaults. To call {got_model} (effort {got_effort}), add a model_reason with one or two lines explaining why this model and effort are needed."
            ),
            (None, None) => unreachable!(),
        }
    }
    Ok(Some(CallDefaultDiff {
        default_model: model_diff.map(|(want, _)| want.to_owned()),
        requested_model: model_diff.map(|(_, got)| got.to_owned()),
        default_effort: effort_diff.map(|(want, _)| want.to_owned()),
        requested_effort: effort_diff.map(|(_, got)| got.to_owned()),
    }))
}

/// An effort above the account's default effort, which needs an `effort_reason` and an approval
/// card of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortAbove {
    /// The effort in the account's `call_defaults`.
    pub default: String,
    /// The higher effort the call asks for.
    pub requested: String,
}

impl EffortAbove {
    /// Human-readable summary for the approval card and the dry-run preview.
    pub fn detail(&self) -> String {
        format!("effort {} (default {})", self.requested, self.default)
    }
}

/// Whether `effort` is higher than the default effort of `default` (`call_defaults` in
/// settings.json). It follows [`check_call_default`]: an account with no default, or a default
/// with no effort, accepts any effort, and a call that names none asks for nothing. Levels
/// compare in [`Effort`] order; a level that is not one of them is not "above" anything, so it
/// stays with the `model_reason` rule of [`check_call_default`].
pub fn effort_above_default(
    default: Option<&crate::settings::CallDefault>,
    effort: Option<&str>,
) -> Option<EffortAbove> {
    let want = default?.effort.as_deref()?;
    let got = effort?;
    let level = |name: &str| name.to_ascii_lowercase().parse::<Effort>().ok();
    (level(got)? > level(want)?).then(|| EffortAbove {
        default: want.to_owned(),
        requested: got.to_owned(),
    })
}

/// Format a positive duration concisely for approval cards and refusal messages.
pub fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if duration.subsec_nanos() == 0 && secs > 0 {
        if secs.is_multiple_of(60) {
            format!("{}m", secs / 60)
        } else if secs >= 60 {
            format!("{}m{}s", secs / 60, secs % 60)
        } else {
            format!("{secs}s")
        }
    } else {
        format!("{}ms", duration.as_millis())
    }
}

/// A call timeout longer than the time limit of the role it runs under, which needs a
/// `caps_reason` and an approval card of its own (#218).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapsAbove {
    /// The role the call runs under (`intern`, `junior`, `senior`).
    pub role: String,
    /// The role's default time limit (`max_time`).
    pub limit: Duration,
    /// The longer timeout the call asks for.
    pub requested: Duration,
}

impl CapsAbove {
    /// Human-readable summary for the approval card and the dry-run preview.
    pub fn detail(&self) -> String {
        format!(
            "timeout {} ({} limit {})",
            format_duration(self.requested),
            self.role,
            format_duration(self.limit),
        )
    }

    pub fn limit_text(&self) -> String {
        format_duration(self.limit)
    }

    pub fn requested_text(&self) -> String {
        format_duration(self.requested)
    }
}

/// Whether `timeout` is longer than `limit`, the time limit of `role`. A call with no timeout,
/// or one at or below the role's limit, asks for nothing.
pub fn timeout_above_role_limit(
    role: &str,
    limit: Duration,
    timeout: Option<Duration>,
) -> Option<CapsAbove> {
    let requested = timeout?;
    (requested > limit).then(|| CapsAbove {
        role: role.to_owned(),
        limit,
        requested,
    })
}

/// What the model and effort marks of an account say about one call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallVerdict {
    /// Both marks are Direct: the call may run without asking.
    Direct,
    /// The call needs approval; `reason` says why.
    Ask { reason: String },
    /// The call must not run; `reason` says what is blocked.
    Refuse { reason: String },
}

/// Judge a call by the `model_permissions` marks of `account`. A model or effort the call leaves
/// out falls back to the account's `call_defaults` (the "star"). The stricter mark wins: any
/// Blocked refuses, Direct needs both Direct, anything else asks. An effort that is neither named
/// nor defaulted counts as Direct; a missing model asks unless the effort is blocked.
pub fn model_verdict(
    settings: &crate::settings::Settings,
    account: &str,
    default: Option<&crate::settings::CallDefault>,
    model: Option<&str>,
    effort: Option<&str>,
) -> CallVerdict {
    use crate::settings::ModelPermission;

    let star_model = model.is_none();
    let model = model.or_else(|| default.and_then(|default| default.first_model()));
    let star_effort = effort.is_none();
    let effort = effort.or_else(|| default.and_then(|default| default.effort.as_deref()));

    let model_mark = model.map(|model| settings.model_mark(account, model));
    let effort_mark = effort.map(|effort| settings.effort_mark(account, effort));

    for (kind, name, mark, star) in [
        ("model", model, model_mark, star_model),
        ("effort", effort, effort_mark, star_effort),
    ] {
        if let (Some(name), Some(ModelPermission::Blocked)) = (name, mark) {
            let reason = if star {
                format!(
                    "The default {kind} {name} of {account} is blocked. Pick another default {kind} for {account} in Settings."
                )
            } else {
                format!("The {kind} {name} is blocked for {account}.")
            };
            return CallVerdict::Refuse { reason };
        }
    }

    let Some(model) = model else {
        return CallVerdict::Ask {
            reason: format!("No model is set for {account}, so the call needs approval."),
        };
    };
    let model_direct = model_mark == Some(ModelPermission::Direct);
    let effort_direct = effort_mark.is_none_or(|mark| mark == ModelPermission::Direct);
    if model_direct && effort_direct {
        return CallVerdict::Direct;
    }
    let reason = match (model_direct, effort) {
        (false, Some(effort)) if !effort_direct => {
            format!("The model {model} and the effort {effort} need approval for {account}.")
        }
        (false, _) => format!("The model {model} needs approval for {account}."),
        (true, Some(effort)) => format!("The effort {effort} needs approval for {account}."),
        (true, None) => unreachable!("effort_direct is true without an effort"),
    };
    CallVerdict::Ask { reason }
}

/// Check the optional reason of a call outside a plan: any non-empty text is accepted and
/// returned trimmed.
pub fn validate_outside_plan_reason(reason: &str) -> Result<&str> {
    let reason = reason.trim();
    ensure!(!reason.is_empty(), "A reason must not be empty");
    Ok(reason)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Notes {
    #[default]
    Pointer,
    Brief,
    None,
}

impl FromStr for Notes {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "pointer" => Ok(Self::Pointer),
            "brief" => Ok(Self::Brief),
            "none" => Ok(Self::None),
            _ => bail!("notes must be pointer, brief, or none"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptOptions {
    pub notes: Notes,
    pub reply_lines: usize,
    /// The call wants the final reply to be a report (`call_agent` `report`, `roomia call
    /// --no-report`). False for replies a program parses: the prompt keeps the old footer and
    /// the session note is filed with `report: off`. Job files written before it read as true.
    #[serde(default = "report_default", skip_serializing_if = "is_true")]
    pub report: bool,
}

fn report_default() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

impl Default for PromptOptions {
    fn default() -> Self {
        Self {
            notes: Notes::Pointer,
            reply_lines: 5,
            report: true,
        }
    }
}

/// Which report the prompt asks for when the report replaces the footer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportForm {
    /// Five labels, at most `reply_lines + 3` lines.
    Long,
    /// Two lines, for jobs estimated under `report_after_minutes` (or with no estimate).
    Short,
}

impl ReportForm {
    /// The prompt's closing text that asks for the report (vault plan §4.2). It replaces the
    /// verification line and the `Reply in at most N lines` footer; the Draft line is gone too.
    pub fn suffix(self, reply_lines: usize) -> String {
        match self {
            Self::Short => "Your final reply is your report, in two lines: `Done: ...` and `Left: ...` (\"nothing\" is fine). Add `Went wrong:` or `Learned: name: fact` only if there is one. If the task asks for an answer in a set format, give it first.".into(),
            Self::Long => {
                let lines = if reply_lines == 0 {
                    String::new()
                } else {
                    format!(" at most {} lines,", reply_lines + 3)
                };
                format!(
                    "Your final reply is your report. Roomia files it as this job's note in the project log, and the leader reads it. If the task asks for an answer in a set format, give that answer first, then the report. Write plain sentences,{lines} and leave out a label with nothing under it. Name files, commands and concepts exactly as in the code; roomia links them.\n\
                     Done: what you changed or found, and why. Name each file.\n\
                     Went wrong: errors, dead ends, your own mistakes, and any verification step you could not run, with what blocked it.\n\
                     Learned: one line per fact the code does not show, as `name: fact`. If a vault note is wrong, `name: wrong: what is true`.\n\
                     Decisions: a choice you made and the alternative you rejected.\n\
                     Left: what is unfinished or should be checked; \"nothing\" if nothing."
                )
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnMaxContext {
    #[default]
    FreshSummary,
    Compact,
}

impl FromStr for OnMaxContext {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "fresh_summary" => Ok(Self::FreshSummary),
            "compact" => Ok(Self::Compact),
            _ => bail!("on_max_context must be fresh_summary or compact"),
        }
    }
}

pub(crate) fn parse_session(value: &str) -> Result<bool> {
    match value {
        "fresh" => Ok(false),
        "continue" => Ok(true),
        _ => bail!("session must be fresh or continue"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Continue {
    Latest(bool),
    Job(String),
}

impl FromStr for Continue {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        Ok(match value {
            "true" => Self::Latest(true),
            "false" => Self::Latest(false),
            id => Self::Job(id.into()),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOptions {
    pub continuation: Continue,
    pub max_context: u64,
    pub on_max_context: OnMaxContext,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            continuation: Continue::Latest(false),
            max_context: 120_000,
            on_max_context: OnMaxContext::FreshSummary,
        }
    }
}

/// A named set of call options (`call_agent` `preset`, `roomia call --preset`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallPreset {
    pub name: &'static str,
    pub max_context: u64,
    pub reply_lines: usize,
    pub effort: Effort,
    /// The idle timeout, as `--timeout`.
    pub timeout: Duration,
}

const fn preset(
    name: &'static str,
    max_context: u64,
    reply_lines: usize,
    effort: Effort,
    minutes: u64,
) -> CallPreset {
    CallPreset {
        name,
        max_context,
        reply_lines,
        effort,
        timeout: Duration::from_secs(minutes * 60),
    }
}

#[rustfmt::skip]
pub const CALL_PRESETS: [CallPreset; 3] = [
    //     name        max_context  reply_lines  effort          timeout (minutes)
    preset("low",           60_000,           3, Effort::Low,     5),
    preset("standard",     120_000,           5, Effort::Medium, 10),
    preset("high",         200_000,          10, Effort::High,   20),
];

/// What a call passes next to a preset. Each value given wins over the preset's.
#[derive(Clone, Copy, Debug, Default)]
pub struct PresetOverrides {
    pub max_context: Option<u64>,
    pub reply_lines: Option<usize>,
    pub effort: Option<Effort>,
    pub timeout: Option<Duration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresetValues {
    pub max_context: u64,
    pub reply_lines: usize,
    /// None when no effort was passed and the agent takes none.
    pub effort: Option<Effort>,
    pub timeout: Duration,
}

impl CallPreset {
    /// The preset's effort, or None for an agent or model that takes none. agy is left out
    /// because its effort is part of the model name.
    pub fn effort_for(&self, adapter: &str, model: Option<&str>) -> Option<Effort> {
        (adapter != "agy" && Config::takes_effort(adapter, model)).then_some(self.effort)
    }

    pub fn resolve(
        &self,
        explicit: PresetOverrides,
        adapter: &str,
        model: Option<&str>,
    ) -> PresetValues {
        PresetValues {
            max_context: explicit.max_context.unwrap_or(self.max_context),
            reply_lines: explicit.reply_lines.unwrap_or(self.reply_lines),
            effort: explicit.effort.or_else(|| self.effort_for(adapter, model)),
            timeout: explicit.timeout.unwrap_or(self.timeout),
        }
    }
}

impl FromStr for CallPreset {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        CALL_PRESETS
            .into_iter()
            .find(|preset| preset.name == value)
            .context("preset must be low, standard or high")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Sync,
    Background,
    Auto,
}

impl FromStr for Mode {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "sync" => Ok(Self::Sync),
            "background" => Ok(Self::Background),
            "auto" => Ok(Self::Auto),
            _ => bail!("mode must be sync, background, or auto"),
        }
    }
}

/// How a call that its caller waits on runs (`[calls] runner`, comms revamp C11).
/// `Inline` (the default) runs a sync call inside the caller's process. `Detached` sends every
/// call through the one door: a detached `job-run` runner, with a sync call being submit + wait,
/// so the job outlives its caller and the leader's unread lock and quota check apply to the CLI,
/// plan dispatch and the worker as to MCP.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Runner {
    #[default]
    Inline,
    Detached,
}

/// Overrides `[calls] runner` for one process tree; the test suite runs both ways with it.
pub const RUNNER_VAR: &str = "ROOMIA_CALLS_RUNNER";

impl FromStr for Runner {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "inline" => Ok(Self::Inline),
            "detached" => Ok(Self::Detached),
            _ => bail!("runner must be inline or detached"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Overrides {
    pub timeout: Option<Duration>,
    pub hard_timeout: Option<Duration>,
    pub mode: Option<Mode>,
    pub resume: Option<bool>,
    pub max_context: Option<u64>,
    pub on_max_context: Option<OnMaxContext>,
    pub notes: Option<Notes>,
    pub reply_lines: Option<usize>,
}

impl Overrides {
    pub(crate) fn take(table: &mut toml::Table) -> Result<Self> {
        Ok(Self {
            timeout: duration(table, "timeout")?,
            hard_timeout: duration(table, "hard_timeout")?,
            mode: parsed(table, "mode")?,
            resume: field::<String>(table, "session")?
                .map(|value| parse_session(&value))
                .transpose()?,
            max_context: field(table, "max_context")?,
            on_max_context: parsed(table, "on_max_context")?,
            notes: parsed(table, "notes")?,
            reply_lines: field(table, "reply_lines")?,
        })
    }
}

pub(crate) fn field<T: DeserializeOwned>(table: &mut toml::Table, key: &str) -> Result<Option<T>> {
    table
        .remove(key)
        .map(toml::Value::try_into)
        .transpose()
        .with_context(|| format!("invalid {key}"))
}

pub(crate) fn parsed<T: FromStr<Err = anyhow::Error>>(
    table: &mut toml::Table,
    key: &str,
) -> Result<Option<T>> {
    field::<String>(table, key)?
        .map(|value| value.parse())
        .transpose()
        .with_context(|| format!("invalid {key}"))
}

fn duration(table: &mut toml::Table, key: &str) -> Result<Option<Duration>> {
    field::<String>(table, key)?
        .map(|value| parse_duration(&value))
        .transpose()
        .with_context(|| format!("invalid {key}"))
}

pub(crate) fn known_fields(table: &toml::Table, section: &str) -> Result<()> {
    if let Some(key) = table.keys().next() {
        bail!("unknown setting {section}.{key}");
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnConflict {
    #[default]
    AskLeader,
    SameAgent,
    Resolver,
}

impl FromStr for OnConflict {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "ask_leader" => Ok(Self::AskLeader),
            "same_agent" => Ok(Self::SameAgent),
            "resolver" => Ok(Self::Resolver),
            _ => bail!("on_conflict must be ask_leader, same_agent, or resolver"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LandWhenDirty {
    #[default]
    IfDisjoint,
    Never,
}

impl FromStr for LandWhenDirty {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "if_disjoint" => Ok(Self::IfDisjoint),
            "never" => Ok(Self::Never),
            _ => bail!("land_when_dirty must be if_disjoint or never"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewMode {
    None,
    /// Review a job only when it left the files or shell commands it declared.
    #[default]
    Leader,
    /// Review every job that changed something.
    Always,
}

impl FromStr for ReviewMode {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "none" => Ok(Self::None),
            "leader" => Ok(Self::Leader),
            "always" => Ok(Self::Always),
            _ => bail!("review must be none, leader or always"),
        }
    }
}

/// `[merge] approver`: who may approve a job that waits for review before it lands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Approver {
    /// The leader or the user.
    #[default]
    Any,
    /// Only the user.
    User,
}

impl FromStr for Approver {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "any" => Ok(Self::Any),
            "user" => Ok(Self::User),
            _ => bail!("approver must be any or user"),
        }
    }
}

/// `[merge] unanswered_review`: what happens to a job that waits for review when nobody answers
/// within `unanswered_after` (#226).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnansweredReview {
    /// It keeps waiting.
    #[default]
    Wait,
    /// It goes to the merge queue, and stays tagged not reviewed.
    Land,
    /// It leaves review as a parked merge and frees its chair.
    Park,
}

impl FromStr for UnansweredReview {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "wait" => Ok(Self::Wait),
            "land" => Ok(Self::Land),
            "park" => Ok(Self::Park),
            _ => bail!("unanswered_review must be wait, land or park"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergePolicy {
    #[serde(default)]
    pub review: ReviewMode,
    #[serde(default)]
    pub approver: Approver,
    #[serde(default)]
    pub unanswered_review: UnansweredReview,
    /// How long a review waits before `unanswered_review` applies; zero is at once.
    #[serde(default)]
    pub unanswered_after: Duration,
    /// `[merge] auto_review`: a cheap model of another provider reads the diff of a risky job
    /// before a person does (#226). Off unless room.toml turns it on: it spends tokens.
    #[serde(default)]
    pub auto_review: bool,
    /// `[merge] auto_review_agent`: who reads; empty picks a light agent.
    #[serde(default)]
    pub auto_review_agent: String,
    /// `[merge] auto_review_model`: the model of `auto_review_agent`.
    #[serde(default)]
    pub auto_review_model: String,
    pub on_conflict: OnConflict,
    pub resolver_agent: String,
    pub test_timeout: Duration,
    pub retry_failed_test: bool,
    pub max_retests: usize,
    pub excerpt_lines: usize,
    pub land_when_dirty: LandWhenDirty,
    pub sandbox_tests: bool,
    /// `[merge] skip_docs_tests`: a change of documentation only lands without tests (#359).
    /// Off, it is tested like any other change.
    #[serde(default)]
    pub skip_docs_tests: bool,
    /// `[merge] batch`: queued jobs that fit together are tested once and land as one merge commit
    /// (#350). Off, every job merges alone.
    #[serde(default)]
    pub batch: bool,
    /// `[merge] max_parallel_gates`: most gates that run at once, counting the integration
    /// checkout (issue 245). At least 1.
    #[serde(default = "default_max_parallel_gates")]
    pub max_parallel_gates: usize,
    /// `[merge] gate_test_threads`: optional thread limit for gate check commands (issue 268).
    /// When set, adds `RUST_TEST_THREADS` and `CARGO_BUILD_JOBS` unless already set. At least 1.
    #[serde(default)]
    pub gate_test_threads: Option<usize>,
}

fn default_max_parallel_gates() -> usize {
    2
}

impl Default for MergePolicy {
    fn default() -> Self {
        Self {
            review: ReviewMode::default(),
            approver: Approver::default(),
            unanswered_review: UnansweredReview::default(),
            unanswered_after: Duration::ZERO,
            auto_review: false,
            auto_review_agent: String::new(),
            auto_review_model: String::new(),
            on_conflict: OnConflict::AskLeader,
            resolver_agent: String::new(),
            test_timeout: Duration::from_secs(600),
            retry_failed_test: true,
            max_retests: 2,
            excerpt_lines: 40,
            land_when_dirty: LandWhenDirty::IfDisjoint,
            sandbox_tests: true,
            skip_docs_tests: false,
            batch: false,
            max_parallel_gates: default_max_parallel_gates(),
            gate_test_threads: None,
        }
    }
}

impl MergePolicy {
    fn take(table: &mut toml::Table) -> Result<Self> {
        let mut policy = Self::default();
        policy.review = parsed(table, "review")?.unwrap_or(policy.review);
        policy.approver = parsed(table, "approver")?.unwrap_or(policy.approver);
        policy.unanswered_review =
            parsed(table, "unanswered_review")?.unwrap_or(policy.unanswered_review);
        policy.unanswered_after =
            duration(table, "unanswered_after")?.unwrap_or(policy.unanswered_after);
        policy.auto_review = field(table, "auto_review")?.unwrap_or(policy.auto_review);
        policy.auto_review_agent =
            field(table, "auto_review_agent")?.unwrap_or(policy.auto_review_agent);
        policy.auto_review_model =
            field(table, "auto_review_model")?.unwrap_or(policy.auto_review_model);
        policy.on_conflict = parsed(table, "on_conflict")?.unwrap_or(policy.on_conflict);
        policy.resolver_agent = field(table, "resolver_agent")?.unwrap_or(policy.resolver_agent);
        policy.test_timeout = duration(table, "test_timeout")?.unwrap_or(policy.test_timeout);
        policy.retry_failed_test =
            field(table, "retry_failed_test")?.unwrap_or(policy.retry_failed_test);
        policy.max_retests = field(table, "max_retests")?.unwrap_or(policy.max_retests);
        policy.excerpt_lines = field(table, "excerpt_lines")?.unwrap_or(policy.excerpt_lines);
        policy.land_when_dirty =
            parsed(table, "land_when_dirty")?.unwrap_or(policy.land_when_dirty);
        policy.sandbox_tests = field(table, "sandbox_tests")?.unwrap_or(policy.sandbox_tests);
        policy.skip_docs_tests = field(table, "skip_docs_tests")?.unwrap_or(policy.skip_docs_tests);
        policy.batch = field(table, "batch")?.unwrap_or(policy.batch);
        policy.max_parallel_gates =
            field(table, "max_parallel_gates")?.unwrap_or(policy.max_parallel_gates);
        ensure!(
            policy.max_parallel_gates > 0,
            "[merge].max_parallel_gates must be at least 1 (it counts gates running at once, including the integration checkout)"
        );
        policy.gate_test_threads = field(table, "gate_test_threads")?;
        if let Some(threads) = policy.gate_test_threads {
            ensure!(threads > 0, "[merge].gate_test_threads must be at least 1");
        }
        ensure!(
            policy.on_conflict != OnConflict::Resolver || !policy.resolver_agent.trim().is_empty(),
            "[merge].resolver_agent must be non-empty when on_conflict = \"resolver\""
        );
        Ok(policy)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestPolicy {
    pub command: String,
    pub always: Vec<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub folders: BTreeMap<PathBuf, String>,
}

impl TestPolicy {
    fn take(table: &mut toml::Table) -> Result<Self> {
        let mut policy = Self::default();
        policy.command = field(table, "command")?.unwrap_or(policy.command);
        let always: Vec<String> = field(table, "always")?.unwrap_or_default();
        policy.always = always
            .iter()
            .map(|folder| relative_folder(folder, "tests.always"))
            .collect::<Result<_>>()?;
        policy.env = field(table, "env")?.unwrap_or_default();
        let folders: BTreeMap<String, String> = field(table, "folders")?.unwrap_or_default();
        policy.folders = folders
            .into_iter()
            .map(|(folder, command)| Ok((relative_folder(&folder, "tests.folders")?, command)))
            .collect::<Result<_>>()?;
        Ok(policy)
    }
}

/// `[check]`: what follows when the `[tests]` commands fail in the merge queue (issues 88 and
/// 350). The commands come from `[tests]` and always run there; this table only holds the switch
/// and the limits of the fix rounds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckPolicy {
    /// Off unless room.toml turns it on: a fix round spends the agent's tokens.
    pub enabled: bool,
    /// Fix rounds (resumes of the agent's session) after the check fails twice in a row.
    pub max_resumes: usize,
    /// Stop when a fix round leaves exactly the same failures.
    pub stop_without_progress: bool,
    /// Limit the fix rounds to their own token allowance (`check::fix_allowance`: the larger of
    /// 300k and half the first run's tokens); the first run is never counted against it.
    pub token_budget: bool,
    /// Lines kept per failure in the digest sent to the agent and the leader.
    pub error_lines: usize,
}

impl Default for CheckPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            max_resumes: 2,
            stop_without_progress: true,
            token_budget: true,
            error_lines: 3,
        }
    }
}

impl CheckPolicy {
    fn take(table: &mut toml::Table) -> Result<Self> {
        let mut policy = Self::default();
        policy.enabled = field(table, "enabled")?.unwrap_or(policy.enabled);
        policy.max_resumes = field(table, "max_resumes")?.unwrap_or(policy.max_resumes);
        policy.stop_without_progress =
            field(table, "stop_without_progress")?.unwrap_or(policy.stop_without_progress);
        policy.token_budget = field(table, "token_budget")?.unwrap_or(policy.token_budget);
        policy.error_lines = field(table, "error_lines")?.unwrap_or(policy.error_lines);
        ensure!(policy.error_lines > 0, "error_lines must be positive");
        Ok(policy)
    }
}

/// `[admission]`: the gates of a room wait for memory and CPU before a command starts
/// (`admission::acquire`).
#[derive(Clone, Debug, PartialEq)]
pub struct AdmissionPolicy {
    pub enabled: bool,
    pub policy: crate::admission::Policy,
    /// Shared from `[merge] max_parallel_gates` so `gate` enforces the cap atomically.
    pub max_parallel: usize,
}

impl Default for AdmissionPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            policy: Default::default(),
            max_parallel: default_max_parallel_gates(),
        }
    }
}

impl AdmissionPolicy {
    fn take(table: &mut toml::Table) -> Result<Self> {
        let mut policy = Self::default();
        policy.enabled = field(table, "enabled")?.unwrap_or(policy.enabled);
        let limits = &mut policy.policy;
        limits.reserve_desktop_mb =
            field(table, "reserve_desktop_mb")?.unwrap_or(limits.reserve_desktop_mb);
        limits.max_cpu_pressure =
            field(table, "max_cpu_pressure")?.unwrap_or(limits.max_cpu_pressure);
        limits.max_mem_pressure =
            field(table, "max_mem_pressure")?.unwrap_or(limits.max_mem_pressure);
        Ok(policy)
    }

    /// The ledger and limits the gates of `room` share; `None` when `enabled = false`.
    pub fn gate(&self, room: &Path) -> Option<crate::admission::Gate> {
        self.enabled.then(|| crate::admission::Gate {
            dir: room.join("admission"),
            policy: self.policy.clone(),
            max_parallel: self.max_parallel,
            yields: false,
        })
    }
}

fn relative_folder(value: &str, key: &str) -> Result<PathBuf> {
    let path = Path::new(value);
    ensure!(!value.trim().is_empty(), "{key} must not be empty");
    // `has_root` also catches `\x` on Windows, which is absolute on the current drive.
    ensure!(
        !path.is_absolute() && !path.has_root(),
        "{key} must be relative: {value}"
    );
    ensure!(
        !path
            .components()
            .any(|component| component == Component::ParentDir),
        "{key} must not contain ..: {value}"
    );
    Ok(path.to_path_buf())
}

/// A memory size such as `"4G"`, `"512M"` or `"1.5G"` (binary units K, M, G, T; a trailing `B`
/// or `iB` is allowed), in bytes.
pub fn parse_memory(value: &str) -> Result<u64> {
    let text = value.trim();
    let upper = text.to_ascii_uppercase();
    let number = upper
        .strip_suffix("IB")
        .or_else(|| upper.strip_suffix('B'))
        .unwrap_or(&upper);
    let (digits, scale) = match number.chars().last() {
        Some('K') => (&number[..number.len() - 1], 1u64 << 10),
        Some('M') => (&number[..number.len() - 1], 1 << 20),
        Some('G') => (&number[..number.len() - 1], 1 << 30),
        Some('T') => (&number[..number.len() - 1], 1 << 40),
        _ => anyhow::bail!("{value:?} needs a unit: K, M, G or T, as in \"4G\""),
    };
    let amount = digits
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|amount| amount.is_finite() && *amount > 0.0)
        .with_context(|| format!("{value:?} is not a positive size such as \"4G\""))?;
    Ok((amount * scale as f64) as u64)
}

pub struct LeaderPolicy {
    pub require_model_reason: bool,
    pub max_unread: usize,
    /// `[leader] card_read_minutes`: a leader call to an agent is refused when the leader last
    /// read that agent's card longer ago than this. 0 turns the check off.
    pub card_read_minutes: u64,
}

impl Default for LeaderPolicy {
    fn default() -> Self {
        Self {
            require_model_reason: true,
            max_unread: 0,
            card_read_minutes: DEFAULT_CARD_READ_MINUTES,
        }
    }
}

/// The chairs a room gets when `[room] chairs` is unset: 1 on a machine with less than 8 GiB of
/// RAM or fewer than 4 CPU threads, otherwise 2.
pub fn auto_chairs(ram_bytes: u64, threads: usize) -> usize {
    if ram_bytes < 8 << 30 || threads < 4 {
        1
    } else {
        2
    }
}

/// `[room] min_free_mem` when unset: a quarter of the machine's RAM, in bytes.
pub fn auto_min_free_mem(ram_bytes: u64) -> u64 {
    ram_bytes / 4
}

fn machine_threads() -> usize {
    std::thread::available_parallelism().map_or(usize::MAX, |threads| threads.get())
}

pub struct RoomPolicy {
    pub chairs: usize,
    /// `[room] min_free_mem`, in bytes: a queued job takes a chair only while the system has at
    /// least this much memory available, unless no job is running (comms C12).
    pub min_free_mem: Option<u64>,
    pub account_failover: bool,
    pub timeout: Duration,
    pub hard_timeout: Duration,
    /// `[calls] mode`; `None` when room.toml leaves it out, so a caller can tell an explicit
    /// value from the built-in default.
    pub mode: Option<Mode>,
    /// `[calls] runner` as configured; read it through [`Self::runner`], which applies the
    /// environment override.
    pub runner: Runner,
    pub sync_limit: Duration,
    pub report_after_minutes: u64,
    pub max_block: Option<Duration>,
    pub sessions: SessionOptions,
    pub prompt: PromptOptions,
    pub progress_chars: usize,
    pub notes_path: Option<PathBuf>,
    pub default_junior: Access,
    pub default_senior: Access,
    /// `[workspace] worktrees`; `None` when room.toml leaves it out (see [`Self::worktrees`]).
    pub worktrees: Option<bool>,
    /// `[workspace] build_retention_days`: see [`DEFAULT_BUILD_RETENTION_DAYS`]; 0 is off.
    pub build_retention_days: u32,
    pub merge: MergePolicy,
    pub tests: TestPolicy,
    pub check: CheckPolicy,
    pub admission: AdmissionPolicy,
    pub leader: LeaderPolicy,
}

impl Default for RoomPolicy {
    fn default() -> Self {
        Self {
            chairs: crate::platform::total_memory().map_or_else(
                || auto_chairs(u64::MAX, machine_threads()),
                |ram| auto_chairs(ram, machine_threads()),
            ),
            min_free_mem: crate::platform::total_memory().map(auto_min_free_mem),
            account_failover: false,
            timeout: DEFAULT_TIMEOUT,
            hard_timeout: DEFAULT_HARD_TIMEOUT,
            mode: None,
            runner: Runner::Inline,
            sync_limit: Duration::from_secs(300),
            report_after_minutes: 10,
            max_block: None,
            sessions: SessionOptions::default(),
            prompt: PromptOptions::default(),
            progress_chars: DEFAULT_PROGRESS_CHARS,
            notes_path: None,
            default_junior: Access::Exclusive,
            default_senior: Access::Shared,
            worktrees: None,
            build_retention_days: DEFAULT_BUILD_RETENTION_DAYS,
            merge: MergePolicy::default(),
            tests: TestPolicy::default(),
            check: CheckPolicy::default(),
            admission: AdmissionPolicy::default(),
            leader: LeaderPolicy::default(),
        }
    }
}

impl RoomPolicy {
    pub fn load(room: &Path) -> Result<Self> {
        let path = room.join("room.toml");
        let result = match fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        };
        result.with_context(|| format!("reading {}", path.display()))
    }

    /// The runner calls use: `ROOMIA_CALLS_RUNNER` when set, else `[calls] runner`.
    pub fn runner(&self) -> Result<Runner> {
        Self::runner_with(self.runner, std::env::var(RUNNER_VAR).ok().as_deref())
    }

    fn runner_with(configured: Runner, env: Option<&str>) -> Result<Runner> {
        match env.map(str::trim).filter(|value| !value.is_empty()) {
            Some(value) => value
                .parse()
                .with_context(|| format!("{RUNNER_VAR}={value}")),
            None => Ok(configured),
        }
    }

    pub(crate) fn parse(text: &str) -> Result<Self> {
        let mut policy = Self::default();
        let mut root: toml::Table = toml::from_str(text)?;
        for key in root.keys() {
            ensure!(
                ROOM_TOML_TABLES.contains(&key.as_str()),
                "unknown room.toml setting {key}; expected one of {}",
                ROOM_TOML_TABLES.join(", ")
            );
        }
        let mut room = field(&mut root, "room")?.unwrap_or_default();
        policy.chairs = field(&mut room, "chairs")?.unwrap_or(policy.chairs);
        ensure!(policy.chairs > 0, "[room].chairs must be positive");
        // Unset keeps the automatic default; an explicit value, "0" (no limit) included, wins.
        if let Some(value) = field::<String>(&mut room, "min_free_mem")? {
            policy.min_free_mem = Some(if value.trim() == "0" {
                0
            } else {
                parse_memory(&value).context("[room].min_free_mem")?
            });
        }
        known_fields(&room, "room")?;
        let mut accounts = field(&mut root, "accounts")?.unwrap_or_default();
        policy.account_failover = field(&mut accounts, "failover")?.unwrap_or(false);
        known_fields(&accounts, "accounts")?;
        let mut calls = field(&mut root, "calls")?.unwrap_or_default();
        let opts = Overrides::take(&mut calls).context("[calls]")?;
        policy.timeout = opts.timeout.unwrap_or(policy.timeout);
        policy.hard_timeout = opts.hard_timeout.unwrap_or(policy.hard_timeout);
        policy.mode = opts.mode;
        policy.sessions.continuation = Continue::Latest(opts.resume.unwrap_or(false));
        policy.sessions.max_context = opts.max_context.unwrap_or(policy.sessions.max_context);
        policy.sessions.on_max_context = opts.on_max_context.unwrap_or_default();
        policy.prompt.notes = opts.notes.unwrap_or_default();
        policy.prompt.reply_lines = opts.reply_lines.unwrap_or(policy.prompt.reply_lines);
        policy.runner = field::<String>(&mut calls, "runner")?
            .map(|value| value.parse())
            .transpose()?
            .unwrap_or_default();
        policy.sync_limit = duration(&mut calls, "sync_limit")?.unwrap_or(policy.sync_limit);
        policy.report_after_minutes =
            field(&mut calls, "report_after_minutes")?.unwrap_or(policy.report_after_minutes);
        policy.notes_path = field(&mut calls, "notes_path")?;
        if let Some(path) = &policy.notes_path {
            ensure!(
                !path.as_os_str().is_empty() && !path.is_absolute() && !path.has_root(),
                "notes_path must be relative to the workspace"
            );
        }
        known_fields(&calls, "calls")?;
        let mut mcp = field(&mut root, "mcp")?.unwrap_or_default();
        policy.max_block = duration(&mut mcp, "max_block")?;
        policy.progress_chars = field(&mut mcp, "progress_chars")?.unwrap_or(policy.progress_chars);
        known_fields(&mcp, "mcp")?;
        if let Some(toml::Value::Table(mut workspace)) = root.remove("workspace") {
            if let Some(path) = field::<PathBuf>(&mut workspace, "path")? {
                ensure!(
                    !path.as_os_str().is_empty(),
                    "workspace.path must not be empty"
                );
            }
            policy.default_junior =
                field(&mut workspace, "default_junior")?.unwrap_or(policy.default_junior);
            policy.default_senior =
                field(&mut workspace, "default_senior")?.unwrap_or(policy.default_senior);
            policy.worktrees = field(&mut workspace, "worktrees")?;
            policy.build_retention_days = field(&mut workspace, "build_retention_days")?
                .unwrap_or(policy.build_retention_days);
            known_fields(&workspace, "workspace")?;
        }
        let mut merge = field(&mut root, "merge")?.unwrap_or_default();
        policy.merge = MergePolicy::take(&mut merge).context("[merge]")?;
        known_fields(&merge, "merge")?;
        let mut tests = field(&mut root, "tests")?.unwrap_or_default();
        policy.tests = TestPolicy::take(&mut tests).context("[tests]")?;
        known_fields(&tests, "tests")?;
        let mut check = field(&mut root, "check")?.unwrap_or_default();
        policy.check = CheckPolicy::take(&mut check).context("[check]")?;
        known_fields(&check, "check")?;
        let mut admission = field(&mut root, "admission")?.unwrap_or_default();
        policy.admission = AdmissionPolicy::take(&mut admission).context("[admission]")?;
        known_fields(&admission, "admission")?;
        policy.admission.max_parallel = policy.merge.max_parallel_gates;
        let mut leader = field(&mut root, "leader")?.unwrap_or_default();
        policy.leader.require_model_reason = field(&mut leader, "require_model_reason")
            .context("[leader]")?
            .unwrap_or(policy.leader.require_model_reason);
        policy.leader.max_unread = field(&mut leader, "max_unread")
            .context("[leader]")?
            .unwrap_or(policy.leader.max_unread);
        policy.leader.card_read_minutes = field(&mut leader, "card_read_minutes")
            .context("[leader]")?
            .unwrap_or(policy.leader.card_read_minutes);
        // Read by the app (`settings::room_leader_view`); checked here with the other keys.
        parsed::<crate::settings::LeaderViewMode>(&mut leader, "view").context("[leader]")?;
        known_fields(&leader, "leader")?;
        Ok(policy)
    }

    /// Whether writing jobs get their own Git checkout. On unless room.toml sets
    /// `[workspace] worktrees = false`; a call's `worktree` option overrides both.
    pub fn worktrees(&self) -> bool {
        self.worktrees.unwrap_or(DEFAULT_WORKTREES)
    }

    pub fn background(&self, mode: Mode, hard_timeout: Duration) -> bool {
        match mode {
            Mode::Sync => false,
            Mode::Background => true,
            Mode::Auto => hard_timeout > self.sync_limit,
        }
    }

    pub fn requires_short_report(&self, estimate_minutes: Option<f64>) -> bool {
        estimate_minutes.is_some_and(|minutes| minutes >= self.report_after_minutes as f64)
    }

    /// The long report for jobs that require a short report (despite the name, the "short
    /// report" of the Draft era is the long form here); the two-line form otherwise.
    pub fn report_form(&self, estimate_minutes: Option<f64>) -> ReportForm {
        if self.requires_short_report(estimate_minutes) {
            ReportForm::Long
        } else {
            ReportForm::Short
        }
    }
}

pub fn parse_duration(value: &str) -> Result<Duration> {
    parse_duration_inner(value)
        .with_context(|| format!("invalid duration {value:?}; use e.g. 90s, 5m or 2h"))
}

fn parse_duration_inner(mut value: &str) -> Result<Duration> {
    let mut total = Duration::ZERO;
    while !value.trim().is_empty() {
        value = value.trim_start();
        let digits = value.bytes().take_while(u8::is_ascii_digit).count();
        let count: u64 = value[..digits].parse()?;
        value = value[digits..].trim_start();
        let letters = value.bytes().take_while(u8::is_ascii_alphabetic).count();
        let unit = match &value[..letters] {
            "ms" => Duration::from_millis(1),
            "s" => Duration::from_secs(1),
            "m" => Duration::from_secs(60),
            "h" => Duration::from_secs(3600),
            "d" => Duration::from_secs(86400),
            _ => bail!("expected a duration unit"),
        };
        let part = Duration::from_secs(
            count
                .checked_mul(unit.as_secs())
                .context("duration overflow")?,
        )
        .checked_add(Duration::from_millis(
            count
                .checked_mul(u64::from(unit.subsec_millis()))
                .context("duration overflow")?,
        ))
        .context("duration overflow")?;
        total = total.checked_add(part).context("duration overflow")?;
        value = &value[letters..];
    }
    ensure!(!total.is_zero(), "duration must be positive");
    Ok(total)
}

pub(crate) fn sandbox_home(room: &Path) -> Result<(SandboxHome, Vec<PathBuf>)> {
    let mut root: toml::Table = match fs::read_to_string(room.join("room.toml")) {
        Ok(text) => toml::from_str(&text)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(error) => return Err(error.into()),
    };
    sandbox_settings(&mut root)
}

/// `[sandbox]` of a parsed room.toml (or a profile's room settings).
pub(crate) fn sandbox_settings(root: &mut toml::Table) -> Result<(SandboxHome, Vec<PathBuf>)> {
    let mut sandbox = field(root, "sandbox")?.unwrap_or_default();
    let home = field(&mut sandbox, "home")?.unwrap_or_default();
    let hide = field(&mut sandbox, "hide")?.unwrap_or_default();
    known_fields(&sandbox, "sandbox")?;
    Ok((home, hide))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_preset_limit_is_strictly_greater_than_the_previous_one() {
        for pair in CALL_PRESETS.windows(2) {
            let [lower, higher] = pair else {
                unreachable!();
            };
            assert!(lower.max_context < higher.max_context);
            assert!(lower.reply_lines < higher.reply_lines);
            assert!(lower.effort < higher.effort);
            assert!(lower.timeout < higher.timeout);
        }
    }

    #[test]
    fn each_preset_resolves_to_its_table_values() -> Result<()> {
        for (name, max_context, reply_lines, effort, minutes) in [
            ("low", 60_000, 3, Effort::Low, 5),
            ("standard", 120_000, 5, Effort::Medium, 10),
            ("high", 200_000, 10, Effort::High, 20),
        ] {
            let preset: CallPreset = name.parse()?;
            assert_eq!(
                preset.resolve(PresetOverrides::default(), "codex", None),
                PresetValues {
                    max_context,
                    reply_lines,
                    effort: Some(effort),
                    timeout: Duration::from_secs(minutes * 60),
                }
            );
        }
        assert!("medium".parse::<CallPreset>().is_err());
        Ok(())
    }

    #[test]
    fn explicit_values_win_over_a_preset() {
        let explicit = PresetOverrides {
            max_context: Some(0),
            reply_lines: Some(7),
            effort: Some(Effort::Max),
            timeout: Some(Duration::from_secs(90)),
        };
        for preset in CALL_PRESETS {
            // An explicit effort is kept even for an agent the preset would leave without one.
            for adapter in ["codex", "opencode"] {
                assert_eq!(
                    preset.resolve(explicit, adapter, None),
                    PresetValues {
                        max_context: 0,
                        reply_lines: 7,
                        effort: Some(Effort::Max),
                        timeout: Duration::from_secs(90),
                    }
                );
            }
        }
    }

    #[test]
    fn a_preset_drops_the_effort_an_agent_does_not_take() {
        for preset in CALL_PRESETS {
            for (adapter, model) in [
                ("opencode", Some("anthropic/claude")),
                ("agy", Some("gemini-4-neon")),
                ("devin", None),
                ("cursor", Some("auto")),
                ("copilot", None),
                ("copilot", Some("auto")),
            ] {
                let values = preset.resolve(PresetOverrides::default(), adapter, model);
                assert_eq!(values.effort, None, "{adapter} {model:?}");
                assert_eq!(values.max_context, preset.max_context);
            }
            assert_eq!(
                preset.effort_for("copilot", Some("gpt-5")),
                Some(preset.effort)
            );
        }
    }

    fn default_of(model: Option<&str>, effort: Option<&str>) -> crate::settings::CallDefault {
        crate::settings::CallDefault {
            model: model.map(str::to_owned),
            effort: effort.map(str::to_owned),
            models: Vec::new(),
            approved_models: Vec::new(),
        }
    }

    #[test]
    fn effort_above_default_needs_a_default_effort_and_a_higher_level() {
        let medium = default_of(Some("sonnet"), Some("Medium"));
        let above = effort_above_default(Some(&medium), Some("HIGH")).unwrap();
        assert_eq!(above.detail(), "effort HIGH (default Medium)");
        assert!(effort_above_default(Some(&medium), Some("max")).is_some());
        // Same, lower, or no effort asks for nothing extra.
        assert_eq!(effort_above_default(Some(&medium), Some("medium")), None);
        assert_eq!(effort_above_default(Some(&medium), Some("low")), None);
        assert_eq!(effort_above_default(Some(&medium), None), None);
        // No default, or a default without an effort, accepts any effort.
        assert_eq!(effort_above_default(None, Some("max")), None);
        let model_only = default_of(Some("sonnet"), None);
        assert_eq!(effort_above_default(Some(&model_only), Some("max")), None);
        // A level that is not an effort name stays with the model_reason rule.
        assert_eq!(effort_above_default(Some(&medium), Some("turbo")), None);
    }

    #[test]
    fn timeout_above_role_limit_checks_role_limit() {
        let intern_limit = Duration::from_secs(900);
        let senior_limit = Duration::from_secs(3600);
        // No timeout, or one at or below the role limit, asks for nothing.
        assert_eq!(timeout_above_role_limit("intern", intern_limit, None), None);
        assert_eq!(
            timeout_above_role_limit("intern", intern_limit, Some(Duration::from_secs(600))),
            None
        );
        assert_eq!(
            timeout_above_role_limit("intern", intern_limit, Some(intern_limit)),
            None
        );
        assert_eq!(
            timeout_above_role_limit("senior", senior_limit, Some(senior_limit)),
            None
        );

        let above =
            timeout_above_role_limit("intern", intern_limit, Some(Duration::from_secs(1200)))
                .unwrap();
        assert_eq!(above.detail(), "timeout 20m (intern limit 15m)");
        assert_eq!(above.requested_text(), "20m");
        assert_eq!(above.limit_text(), "15m");

        let exact_sec =
            timeout_above_role_limit("intern", intern_limit, Some(Duration::from_secs(901)))
                .unwrap();
        assert_eq!(exact_sec.detail(), "timeout 15m1s (intern limit 15m)");

        let senior =
            timeout_above_role_limit("senior", senior_limit, Some(Duration::from_secs(5400)))
                .unwrap();
        assert_eq!(senior.detail(), "timeout 90m (senior limit 60m)");
    }

    #[test]
    fn approved_models_skip_reason_and_card_at_default_or_no_effort() {
        let mut with_effort = default_of(Some("sonnet"), Some("medium"));
        with_effort.approved_models = vec!["haiku".into()];

        // Listed model at default effort or with no effort skips model_reason and approval card.
        assert_eq!(
            check_call_default("claude2", Some(&with_effort), Some("haiku"), None, None).unwrap(),
            None
        );
        assert_eq!(
            check_call_default(
                "claude2",
                Some(&with_effort),
                Some("haiku"),
                Some("medium"),
                None
            )
            .unwrap(),
            None
        );
        // Exact match only: different case still asks.
        assert!(
            check_call_default("claude2", Some(&with_effort), Some("Haiku"), None, None).is_err()
        );
        // Unlisted model still asks.
        assert!(
            check_call_default("claude2", Some(&with_effort), Some("opus"), None, None).is_err()
        );
        assert!(
            check_call_default(
                "claude2",
                Some(&with_effort),
                Some("opus"),
                None,
                Some("needs deeper reasoning")
            )
            .unwrap()
            .is_some()
        );
        // Listed model at a non-default effort still asks.
        assert!(
            check_call_default(
                "claude2",
                Some(&with_effort),
                Some("haiku"),
                Some("high"),
                None
            )
            .is_err()
        );
        assert!(
            check_call_default(
                "claude2",
                Some(&with_effort),
                Some("haiku"),
                Some("high"),
                Some("needs high effort")
            )
            .unwrap()
            .is_some()
        );
        // No default effort: no effort skips, explicit effort still asks.
        let mut no_effort = default_of(Some("sonnet"), None);
        no_effort.approved_models = vec!["haiku".into()];
        assert_eq!(
            check_call_default("claude2", Some(&no_effort), Some("haiku"), None, None).unwrap(),
            None
        );
        assert!(
            check_call_default(
                "claude2",
                Some(&no_effort),
                Some("haiku"),
                Some("high"),
                None
            )
            .is_err()
        );
        // Empty list changes nothing.
        let empty = default_of(Some("sonnet"), Some("medium"));
        assert!(check_call_default("claude2", Some(&empty), Some("haiku"), None, None).is_err());
    }

    #[test]
    fn call_default_passes_refuses_and_takes_a_model_reason() {
        let both = default_of(Some("sonnet"), Some("high"));
        let check =
            |default: Option<&crate::settings::CallDefault>, model, effort, model_reason| {
                check_call_default("claude2", default, model, effort, model_reason)
            };
        // Same pair passes; omitted fields pass; no default passes.
        assert_eq!(
            check(Some(&both), Some("sonnet"), Some("high"), None).unwrap(),
            None
        );
        assert_eq!(check(Some(&both), None, None, None).unwrap(), None);
        assert_eq!(check(None, Some("opus"), Some("max"), None).unwrap(), None);
        // A model difference without a model_reason is refused with the exact text.
        let message = format!(
            "{:#}",
            check(Some(&both), Some("opus"), Some("high"), None).unwrap_err()
        );
        assert_eq!(
            message,
            "claude2 defaults to sonnet in call_defaults. To call opus, add a model_reason with one or two lines explaining why this model is needed."
        );
        assert!(check(Some(&both), Some("opus"), Some("high"), Some("  ")).is_err());
        // With a model_reason it returns the diff for approval.
        let diff = check(Some(&both), Some("opus"), Some("low"), Some("needs depth"))
            .unwrap()
            .unwrap();
        assert_eq!(
            diff.detail(),
            "model opus (default sonnet), effort low (default high)"
        );
        // One field set compares only that field.
        let only_effort = default_of(None, Some("high"));
        assert_eq!(
            check(Some(&only_effort), Some("opus"), Some("high"), None).unwrap(),
            None
        );
        let message = format!(
            "{:#}",
            check(Some(&only_effort), Some("opus"), Some("low"), None).unwrap_err()
        );
        assert!(
            message.contains("claude2 defaults to effort high in call_defaults")
                && message.contains("effort low")
                && message.contains("model_reason"),
            "{message}"
        );
        let diff = check(
            Some(&only_effort),
            Some("opus"),
            Some("low"),
            Some("quick pass"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(diff.detail(), "effort low (default high)");
    }

    fn marked(
        models: &[(&str, crate::settings::ModelPermission)],
        efforts: &[(&str, crate::settings::ModelPermission)],
    ) -> crate::settings::Settings {
        let mut settings = crate::settings::Settings::default();
        let account = settings
            .model_permissions
            .entry("claude2".into())
            .or_default();
        for (id, mark) in models {
            account.models.insert((*id).into(), *mark);
        }
        for (id, mark) in efforts {
            account.efforts.insert((*id).into(), *mark);
        }
        settings
    }

    fn refusal(verdict: CallVerdict) -> String {
        match verdict {
            CallVerdict::Refuse { reason } => reason,
            other => panic!("expected Refuse, got {other:?}"),
        }
    }

    #[test]
    fn model_verdict_combines_model_and_effort_marks() {
        use crate::settings::ModelPermission::{Ask, Blocked, Direct};
        let verdict = |settings: &crate::settings::Settings, model, effort| {
            model_verdict(settings, "claude2", None, model, effort)
        };
        let both = marked(&[("opus", Direct)], &[("high", Direct)]);
        assert_eq!(
            verdict(&both, Some("opus"), Some("high")),
            CallVerdict::Direct
        );
        // An effort with no name and no default does not weaken the verdict.
        assert_eq!(verdict(&both, Some("opus"), None), CallVerdict::Direct);

        let model_ask = marked(&[("opus", Ask)], &[("high", Direct)]);
        let CallVerdict::Ask { reason } = verdict(&model_ask, Some("opus"), Some("high")) else {
            panic!("expected Ask");
        };
        assert!(
            reason.contains("opus") && reason.contains("claude2"),
            "{reason}"
        );

        let effort_blocked = marked(&[("opus", Direct)], &[("max", Blocked)]);
        let reason = refusal(verdict(&effort_blocked, Some("opus"), Some("max")));
        assert!(
            reason.contains("effort max") && reason.contains("claude2"),
            "{reason}"
        );

        let model_blocked = marked(&[("opus", Blocked)], &[("max", Ask)]);
        let reason = refusal(verdict(&model_blocked, Some("opus"), Some("max")));
        assert!(reason.contains("model opus"), "{reason}");
    }

    #[test]
    fn model_verdict_uses_the_star_when_the_call_names_nothing() {
        use crate::settings::ModelPermission::{Blocked, Direct};
        let settings = marked(
            &[("sonnet", Direct), ("opus", Blocked)],
            &[("high", Direct), ("max", Blocked)],
        );
        let star = default_of(Some("sonnet"), Some("high"));
        // Nothing named: the star is used.
        assert_eq!(
            model_verdict(&settings, "claude2", Some(&star), None, None),
            CallVerdict::Direct
        );
        // No model named and no default model: Ask.
        for default in [None, Some(&default_of(None, Some("high")))] {
            let CallVerdict::Ask { reason } =
                model_verdict(&settings, "claude2", default, None, None)
            else {
                panic!("expected Ask");
            };
            assert!(reason.contains("No model is set"), "{reason}");
        }
        // A blocked star used by a call that names nothing points to Settings.
        let blocked = default_of(Some("opus"), Some("high"));
        let reason = refusal(model_verdict(
            &settings,
            "claude2",
            Some(&blocked),
            None,
            None,
        ));
        assert!(
            reason.contains("Settings") && reason.contains("opus"),
            "{reason}"
        );
        let blocked = default_of(Some("sonnet"), Some("max"));
        let reason = refusal(model_verdict(
            &settings,
            "claude2",
            Some(&blocked),
            None,
            None,
        ));
        assert!(
            reason.contains("Settings") && reason.contains("max"),
            "{reason}"
        );
        // A named model overrides a blocked star; a named effort overrides a blocked star effort.
        assert_eq!(
            model_verdict(&settings, "claude2", Some(&blocked), None, Some("high")),
            CallVerdict::Direct
        );
        let blocked_model = default_of(Some("opus"), None);
        assert_eq!(
            model_verdict(
                &settings,
                "claude2",
                Some(&blocked_model),
                Some("sonnet"),
                None
            ),
            CallVerdict::Direct
        );
        // A named blocked model is refused without the Settings hint.
        let reason = refusal(model_verdict(
            &settings,
            "claude2",
            Some(&star),
            Some("opus"),
            None,
        ));
        assert!(!reason.contains("Settings"), "{reason}");
        // An unlisted model asks; ids are matched exactly, so case matters.
        assert!(matches!(
            model_verdict(&settings, "claude2", Some(&star), Some("haiku"), None),
            CallVerdict::Ask { .. }
        ));
        assert!(matches!(
            model_verdict(&settings, "claude2", Some(&star), Some("Sonnet"), None),
            CallVerdict::Ask { .. }
        ));
        assert!(matches!(
            model_verdict(
                &settings,
                "claude2",
                Some(&star),
                Some("sonnet"),
                Some("HIGH")
            ),
            CallVerdict::Ask { .. }
        ));
    }

    #[test]
    fn outside_plan_reasons_accept_any_non_empty_text() -> Result<()> {
        for reason in [
            "refactor the parser",
            "standalone: refactor the parser",
            "Follow-up: job 123",
            "OUTSIDE THIS GOAL: launch checklist",
        ] {
            assert_eq!(validate_outside_plan_reason(reason)?, reason);
        }
        assert_eq!(validate_outside_plan_reason("  padded  ")?, "padded");
        for reason in ["", "   "] {
            let message = format!("{:#}", validate_outside_plan_reason(reason).unwrap_err());
            assert!(message.contains("A reason must not be empty"), "{message}");
        }
        Ok(())
    }

    #[test]
    fn calls_runner_defaults_inline_and_the_environment_overrides_it() -> Result<()> {
        assert_eq!(RoomPolicy::parse("")?.runner, Runner::Inline);
        let detached = RoomPolicy::parse("[calls]\nrunner = 'detached'\n")?.runner;
        assert_eq!(detached, Runner::Detached);
        assert!(RoomPolicy::parse("[calls]\nrunner = 'thread'\n").is_err());
        assert_eq!(
            RoomPolicy::runner_with(Runner::Inline, Some("detached"))?,
            Runner::Detached
        );
        assert_eq!(
            RoomPolicy::runner_with(Runner::Detached, Some("inline"))?,
            Runner::Inline
        );
        assert_eq!(
            RoomPolicy::runner_with(Runner::Detached, Some(" "))?,
            Runner::Detached
        );
        assert!(RoomPolicy::runner_with(Runner::Inline, Some("on")).is_err());
        Ok(())
    }

    #[test]
    fn parses_notes_and_sandbox_settings_as_toml() -> Result<()> {
        let room = tempfile::tempdir()?;
        let config = room.path().join("room.toml");
        fs::write(
            &config,
            r#"
[calls]
notes_path = 'docs/project # notes.md' # filename includes a hash
[sandbox]
home = "private"
hide = [
    '~/.custom',
    "/absolute/path",
]
"#,
        )?;
        assert_eq!(
            RoomPolicy::load(room.path())?.notes_path,
            Some("docs/project # notes.md".into())
        );
        let (home, hide) = sandbox_home(room.path())?;
        assert_eq!(home, SandboxHome::Private);
        assert_eq!(
            hide,
            [PathBuf::from("~/.custom"), PathBuf::from("/absolute/path")]
        );
        fs::write(&config, "[calls]\nnotes_path = '/outside'\n")?;
        assert!(
            format!("{:#}", RoomPolicy::load(room.path()).err().unwrap()).contains("notes_path")
        );
        fs::write(&config, "[calls]\nreply_lines = -1\n")?;
        assert!(
            format!("{:#}", RoomPolicy::load(room.path()).err().unwrap()).contains("reply_lines")
        );
        Ok(())
    }

    #[test]
    fn parses_durations_and_auto_threshold() -> Result<()> {
        assert_eq!(parse_duration("2h 5m90s")?, Duration::from_secs(7590));
        assert_eq!(parse_duration("250ms")?, Duration::from_millis(250));
        for bad in [
            "",
            "0s",
            "5",
            "garbage",
            "-3m",
            "2hours",
            "18446744073709551615h",
        ] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
        let policy = RoomPolicy::parse(
            "[calls]\nmode = 'auto'\nsync_limit = '5m'\n[mcp]\nmax_block = '9m'",
        )?;
        assert!(!policy.background(policy.mode.unwrap_or_default(), parse_duration("5m")?));
        assert!(policy.background(policy.mode.unwrap_or_default(), parse_duration("301s")?));
        assert_eq!(policy.max_block, Some(parse_duration("9m")?));
        Ok(())
    }

    fn error(text: &str) -> String {
        format!("{:#}", RoomPolicy::parse(text).err().unwrap())
    }

    fn uncommented_template() -> String {
        crate::roles::ROOM_DEFAULTS
            .lines()
            .map(|line| {
                let Some(rest) = line.strip_prefix("# ") else {
                    return line.to_string();
                };
                let trimmed = rest.trim();
                let is_table = trimmed.starts_with('[');
                let is_key = trimmed.split_once('=').is_some_and(|(key, _)| {
                    let key = key.trim();
                    if key.is_empty() {
                        return false;
                    }
                    if let Some(inner) = key.strip_prefix('"').and_then(|key| key.strip_suffix('"'))
                    {
                        return !inner.is_empty();
                    }
                    key.chars().all(|character| {
                        character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.')
                    })
                });
                if is_table || is_key {
                    rest.to_string()
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn config_sections_default_when_missing() -> Result<()> {
        let policy = RoomPolicy::parse("")?;
        assert_eq!(policy.report_after_minutes, 10);
        assert_eq!(policy.merge, MergePolicy::default());
        assert_eq!(policy.merge.review, ReviewMode::Leader);
        assert_eq!(policy.tests, TestPolicy::default());
        assert_eq!(policy.merge.on_conflict, OnConflict::AskLeader);
        assert_eq!(policy.merge.resolver_agent, "");
        assert_eq!(policy.merge.test_timeout, Duration::from_secs(600));
        assert!(policy.merge.retry_failed_test);
        assert_eq!(policy.merge.max_retests, 2);
        assert_eq!(policy.merge.excerpt_lines, 40);
        assert_eq!(policy.merge.land_when_dirty, LandWhenDirty::IfDisjoint);
        assert!(policy.merge.sandbox_tests);
        assert!(!policy.merge.batch);
        assert!(!policy.merge.skip_docs_tests);
        assert!(
            RoomPolicy::parse("[merge]\nskip_docs_tests = true")?
                .merge
                .skip_docs_tests
        );
        assert_eq!(policy.tests.command, "");
        assert!(policy.tests.always.is_empty());
        assert!(policy.tests.env.is_empty());
        assert!(policy.tests.folders.is_empty());
        assert!(policy.worktrees());
        Ok(())
    }

    #[test]
    fn report_after_minutes_changes_the_short_report_threshold() -> Result<()> {
        let policy = RoomPolicy::parse("[calls]\nreport_after_minutes = 5")?;
        assert_eq!(policy.report_after_minutes, 5);
        assert!(!policy.requires_short_report(Some(4.9)));
        assert!(policy.requires_short_report(Some(5.0)));
        assert!(!policy.requires_short_report(None));
        Ok(())
    }

    #[test]
    fn worktrees_default_on_and_each_room_can_turn_them_off() -> Result<()> {
        assert!(RoomPolicy::default().worktrees());
        assert_eq!(RoomPolicy::default().worktrees, None);
        // A [workspace] table without the key keeps the default and records no choice.
        let unset = RoomPolicy::parse("[workspace]\ndefault_junior = \"shared\"")?;
        assert!(unset.worktrees());
        assert_eq!(unset.worktrees, None);
        let off = RoomPolicy::parse("[workspace]\nworktrees = false")?;
        assert!(!off.worktrees());
        assert_eq!(off.worktrees, Some(false));
        assert_eq!(
            RoomPolicy::parse("[workspace]\nworktrees = true")?.worktrees,
            Some(true)
        );
        assert!(error("[workspace]\nworktrees = \"no\"").contains("worktrees"));
        Ok(())
    }

    #[test]
    fn build_retention_days_default_seven_and_zero_turns_it_off() -> Result<()> {
        assert_eq!(RoomPolicy::default().build_retention_days, 7);
        assert_eq!(RoomPolicy::parse("")?.build_retention_days, 7);
        let set = RoomPolicy::parse("[workspace]\nbuild_retention_days = 3")?;
        assert_eq!(set.build_retention_days, 3);
        let off = RoomPolicy::parse("[workspace]\nbuild_retention_days = 0")?;
        assert_eq!(off.build_retention_days, 0);
        assert!(error("[workspace]\nbuild_retention_days = -1").contains("build_retention_days"));
        Ok(())
    }

    #[test]
    fn config_sections_reject_unknown_keys() {
        assert!(error("[unknown]\nsetting = 1").contains("unknown room.toml setting unknown"));
        assert!(error("[merge]\nunknown = 1").contains("unknown setting merge.unknown"));
        assert!(error("[tests]\nunknown = 1").contains("unknown setting tests.unknown"));
    }

    #[test]
    fn test_folders_must_be_relative_without_parent() -> Result<()> {
        assert!(error("[tests.folders]\n\"/absolute\" = \"x\"").contains("tests.folders"));
        assert!(error("[tests.folders]\n\"../outside\" = \"x\"").contains("tests.folders"));
        assert!(error("[tests]\nalways = [\"../outside\"]").contains("tests.always"));

        let policy = RoomPolicy::parse("[tests.folders]\n\"crates/roomia-core\" = \"cargo test\"")?;
        assert_eq!(
            policy.tests.folders.get(Path::new("crates/roomia-core")),
            Some(&"cargo test".to_string())
        );
        let policy = RoomPolicy::parse("[tests]\nalways = [\".\"]")?;
        assert_eq!(policy.tests.always, [PathBuf::from(".")]);
        Ok(())
    }

    #[test]
    fn invalid_merge_duration_names_the_key() {
        let message = error("[merge]\ntest_timeout = \"soon\"");
        assert!(message.contains("test_timeout"), "{message}");
        assert!(message.contains("invalid duration"), "{message}");
        let message = error("[merge]\ntest_timeout = \"0s\"");
        assert!(message.contains("test_timeout"), "{message}");
    }

    #[test]
    fn parses_merge_enums_and_dirty_rule() -> Result<()> {
        assert_eq!(
            RoomPolicy::parse("[merge]\nreview = 'leader'")?
                .merge
                .review,
            ReviewMode::Leader
        );
        assert!(
            error("[merge]\nreview = 'owner'").contains("review must be none, leader or always")
        );
        assert_eq!(
            RoomPolicy::parse("[merge]\nreview = 'always'")?
                .merge
                .review,
            ReviewMode::Always
        );
        for (value, expected) in [
            ("ask_leader", OnConflict::AskLeader),
            ("same_agent", OnConflict::SameAgent),
            ("resolver", OnConflict::Resolver),
        ] {
            let extra = if expected == OnConflict::Resolver {
                "\nresolver_agent = \"fixer\""
            } else {
                ""
            };
            let policy = RoomPolicy::parse(&format!("[merge]\non_conflict = \"{value}\"{extra}"))?;
            assert_eq!(policy.merge.on_conflict, expected);
        }
        let message = error("[merge]\non_conflict = \"later\"");
        assert!(message.contains("on_conflict"), "{message}");
        let message = error("[merge]\nland_when_dirty = \"sometimes\"");
        assert!(message.contains("land_when_dirty"), "{message}");
        assert_eq!(
            RoomPolicy::parse("[merge]\nland_when_dirty = \"never\"")?
                .merge
                .land_when_dirty,
            LandWhenDirty::Never
        );
        Ok(())
    }

    #[test]
    fn resolver_on_conflict_requires_resolver_agent() -> Result<()> {
        let message = error("[merge]\non_conflict = \"resolver\"");
        assert!(message.contains("resolver_agent"), "{message}");
        let message = error("[merge]\non_conflict = \"resolver\"\nresolver_agent = \"  \"");
        assert!(message.contains("resolver_agent"), "{message}");
        let policy =
            RoomPolicy::parse("[merge]\non_conflict = \"resolver\"\nresolver_agent = \"fixer\"")?;
        assert_eq!(policy.merge.resolver_agent, "fixer");
        Ok(())
    }

    #[test]
    fn parses_full_merge_and_test_sections() -> Result<()> {
        let policy = RoomPolicy::parse(
            r#"
[merge]
on_conflict = "same_agent"
resolver_agent = "fixer"
test_timeout = "3m"
retry_failed_test = false
max_retests = 5
excerpt_lines = 12
land_when_dirty = "never"
sandbox_tests = false
batch = true
gate_test_threads = 2
[tests]
command = "cargo test --workspace"
always = ["."]
env = { CARGO_TARGET_DIR = "/var/tmp/target" }
[tests.folders]
"crates/roomia-core" = "cargo test -p roomia-core"
"#,
        )?;
        assert_eq!(policy.merge.on_conflict, OnConflict::SameAgent);
        assert_eq!(policy.merge.resolver_agent, "fixer");
        assert_eq!(policy.merge.test_timeout, Duration::from_secs(180));
        assert!(!policy.merge.retry_failed_test);
        assert_eq!(policy.merge.max_retests, 5);
        assert_eq!(policy.merge.excerpt_lines, 12);
        assert_eq!(policy.merge.land_when_dirty, LandWhenDirty::Never);
        assert!(!policy.merge.sandbox_tests);
        assert!(policy.merge.batch);
        assert_eq!(policy.merge.gate_test_threads, Some(2));
        assert!(error("[merge]\ngate_test_threads = 0").contains("gate_test_threads"));
        assert_eq!(policy.tests.command, "cargo test --workspace");
        assert_eq!(policy.tests.always, [PathBuf::from(".")]);
        assert_eq!(
            policy.tests.env.get("CARGO_TARGET_DIR"),
            Some(&"/var/tmp/target".to_string())
        );
        assert_eq!(
            policy.tests.folders.get(Path::new("crates/roomia-core")),
            Some(&"cargo test -p roomia-core".to_string())
        );
        Ok(())
    }

    #[test]
    fn parses_the_check_gate_limits() -> Result<()> {
        let policy = RoomPolicy::parse("")?;
        assert_eq!(policy.check, CheckPolicy::default());
        assert!(!policy.check.enabled);
        assert_eq!(policy.check.max_resumes, 2);
        let policy = RoomPolicy::parse(
            "[check]\nenabled = true\nmax_resumes = 3\nstop_without_progress = false\n\
             token_budget = false\nerror_lines = 5\n",
        )?;
        assert_eq!(
            policy.check,
            CheckPolicy {
                enabled: true,
                max_resumes: 3,
                stop_without_progress: false,
                token_budget: false,
                error_lines: 5,
            }
        );
        assert!(error("[check]\nunknown = 1").contains("unknown setting check.unknown"));
        assert!(error("[check]\nerror_lines = 0").contains("error_lines"));
        Ok(())
    }

    #[test]
    fn parses_the_admission_limits() -> Result<()> {
        let room = Path::new("/room");
        let policy = RoomPolicy::parse("")?;
        assert_eq!(policy.admission, AdmissionPolicy::default());
        let gate = policy.admission.gate(room).unwrap();
        assert_eq!(gate.dir, Path::new("/room/admission"));
        assert_eq!(gate.policy.reserve_desktop_mb, 3072);
        assert_eq!(gate.max_parallel, 2);
        let policy = RoomPolicy::parse(
            "[merge]\nmax_parallel_gates = 3\n\
             [admission]\nreserve_desktop_mb = 1000\nmax_cpu_pressure = 50.5\nmax_mem_pressure = 20\n",
        )?;
        let gate = policy.admission.gate(room).unwrap();
        assert_eq!(gate.policy.reserve_desktop_mb, 1000);
        assert_eq!(gate.policy.max_cpu_pressure, 50.5);
        assert_eq!(gate.policy.max_mem_pressure, 20.0);
        assert_eq!(gate.max_parallel, 3);
        let policy = RoomPolicy::parse("[admission]\nenabled = false\n")?;
        assert_eq!(policy.admission.gate(room), None);
        assert!(error("[admission]\nunknown = 1").contains("unknown setting admission.unknown"));
        Ok(())
    }

    #[test]
    fn template_parses_when_uncommented() -> Result<()> {
        let policy = RoomPolicy::parse(&uncommented_template())?;
        assert_eq!(
            policy.merge,
            MergePolicy {
                gate_test_threads: Some(2),
                unanswered_after: Duration::from_secs(30 * 60),
                ..MergePolicy::default()
            }
        );
        assert_eq!(policy.check, CheckPolicy::default());
        assert_eq!(policy.tests.command, "");
        assert_eq!(
            policy.tests.folders.get(Path::new("crates/roomia-core")),
            Some(&"cargo test -p roomia-core".to_string())
        );
        assert_eq!(policy.worktrees, Some(true));
        Ok(())
    }
}

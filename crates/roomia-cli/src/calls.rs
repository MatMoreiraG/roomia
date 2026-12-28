use std::{collections::BTreeMap, io::Write, path::PathBuf, time::Duration};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use roomia_core::{
    action_cost::QuotaForecast,
    adapter::{Config, Effort},
    adapters::opencode,
    call_approval,
    call_policy::{
        CallDefaultDiff, CallPreset, CallVerdict, CapsAbove, Continue, EffortAbove, Mode, Notes,
        PresetOverrides, RoomPolicy, Runner, check_call_default, effort_above_default,
        model_verdict, timeout_above_role_limit,
    },
    instances::{self, Instance, LoginCheck},
    jobs::{self, Brief, Conversation, Jobs, ReviewWork, Submission},
    merge_queue,
    prompt_checks::asks_to_run_tests,
    quota::{Budgets, LimitReached, Quota},
    roles::{self, EditScope, Role},
    room::Room,
    route::{ConversationOnLimit, Settings, Tier, infer_tier},
    settings::{
        AboveDefault, AboveModes, ApprovalTimeout, Approvals, CallDefault,
        Settings as GeneralSettings, SettingsFile,
    },
    worker_folders::{self, WorkerCall},
    workspace::{
        self, LeftoverState,
        hunks::{self, LineNote},
    },
};
use serde_json::{Value, json};

use crate::{
    Agent,
    choices::Choices,
    instances::{InstanceLogin, refresh_accounts, refresh_quotas},
    manual,
    mcp::check_quota,
    providers, route_task,
};

const FAILOVER_WARNING: &str = "Account failover is enabled. OpenAI forbids circumventing rate limits and Anthropic's terms bar bypassing protective measures.";
const SMALL_ROLE_TOKEN_CAP: u64 = 150_000;

/// A small role's token warning threshold is easy for one review of a large diff to pass; say
/// so before the job starts instead of after it warns.
fn token_cap_note(room: &Room, attempt: &Attempt, task: &str) -> Option<String> {
    let role = attempt.config.role.as_deref()?;
    let policy = roomia_core::roles::Policy::load(room).ok()?;
    let capabilities = policy.capabilities(role).ok()?;
    small_cap_note(role, capabilities.max_tokens, task.chars().count() > 1_500)
}

/// The job just started shares its agent with a running one while other installed agents hold no
/// chair: the leader should see that before it queues more work behind the busy one.
fn busy_agent_note(room: &Room, jobs: &Jobs, agent: &str, started: &Value) -> Option<String> {
    let id = started["id"].as_str().unwrap_or_default();
    let ahead = jobs
        .seated_for(agent)
        .ok()?
        .into_iter()
        .filter(|label| !label.starts_with(id))
        .count();
    if ahead == 0 {
        return None;
    }
    let settings = Settings::load(room.path()).ok()?;
    let idle: Vec<String> = instances::all(room, &settings)
        .ok()?
        .into_iter()
        .filter(|instance| instance.installed(room) && instance.name() != agent)
        .filter(|instance| {
            jobs.seated_for(instance.name())
                .is_ok_and(|seated| seated.is_empty())
        })
        .map(|instance| instance.name().to_owned())
        .collect();
    idle_agents_note(agent, ahead, &idle)
}

fn idle_agents_note(agent: &str, ahead: usize, idle: &[String]) -> Option<String> {
    (ahead > 0 && !idle.is_empty()).then(|| {
        format!(
            "{agent} already has {ahead} running; idle now: {}. Check route or quota before queuing more behind {agent}.",
            idle.join(", ")
        )
    })
}

/// A role limited to the deliverables folder cannot write to a path the brief names elsewhere;
/// the agent has once written to the repository root instead. Say so before the job starts.
fn output_path_note(room: &Room, attempt: &Attempt, task: &str) -> Option<String> {
    let role = attempt.config.role.as_deref()?;
    let scope = if attempt.config.read_only {
        EditScope::ReadOnly
    } else {
        roles::Policy::load(room)
            .ok()?
            .capabilities(role)
            .ok()?
            .scope()
    };
    outside_deliverables(role, scope, task)
}

fn outside_deliverables(role: &str, scope: EditScope, task: &str) -> Option<String> {
    if scope == EditScope::Workspace {
        return None;
    }
    let path = roomia_core::jobs::brief_output_path(task)?;
    let allowed = path.starts_with(".roomia/deliverables") || path.starts_with("deliverables/");
    (scope == EditScope::ReadOnly || !allowed).then(|| {
        if scope == EditScope::ReadOnly {
            format!("This {role} call is read-only, but the brief asks it to write to {path}.")
        } else {
            format!(
                "Role {role} can write only under .roomia/deliverables, but the brief asks it to write to {path}."
            )
        }
    })
}

fn small_cap_note(role: &str, cap: u64, long_task: bool) -> Option<String> {
    (cap <= SMALL_ROLE_TOKEN_CAP).then(|| {
        if long_task {
            format!(
                "Long task (>1500 characters): role {role} passes its {cap} weighted-token warning threshold; a large review may not fit, use junior or senior, or split it."
            )
        } else {
            format!(
                "Role {role} passes its {cap} weighted-token warning threshold; a large review may not fit, use junior or senior, or split it."
            )
        }
    })
}

/// A review only reads code and writes a report. A leader once sent one as senior,
/// hit the approval gate, and relaunched it as intern; point at the
/// lighter role before that happens.
fn review_role_note(
    settings: &Settings,
    policy: &roles::Policy,
    agent: &str,
    role: &str,
    task: &str,
    kind: Option<&str>,
    paths: &[String],
) -> Option<String> {
    if !is_review_work(task, kind, paths) {
        return None;
    }
    let scope = |name: &str| policy.capabilities(name).ok().map(|caps| caps.scope());
    let allowed = settings.agent_roles(agent, policy).ok()?.allowed_roles;
    lighter_role_note(
        role,
        scope(role)?,
        allowed
            .iter()
            .filter_map(|name| Some((name.as_str(), scope(name)?))),
    )
}

/// Quiet when the call names `paths` to write or the task asks for edits.
fn is_review_work(task: &str, kind: Option<&str>, paths: &[String]) -> bool {
    if !paths.is_empty() {
        return false;
    }
    if kind == Some("review") {
        return true;
    }
    let lower = task.to_lowercase();
    let words: Vec<_> = lower.split(|c: char| !c.is_alphanumeric()).collect();
    let reads = words
        .iter()
        .any(|word| matches!(*word, "review" | "critique" | "audit"))
        || words.windows(2).any(|pair| pair == ["read", "only"]);
    let writes = words.iter().any(|word| {
        matches!(
            *word,
            "fix"
                | "fixes"
                | "implement"
                | "refactor"
                | "apply"
                | "commit"
                | "add"
                | "change"
                | "write"
                | "create"
                | "remove"
                | "update"
                | "rename"
                | "wire"
                | "drop"
        )
    });
    reads && !writes
}

/// `allowed` is ordered from the lowest role up, so the first one that cannot edit the
/// workspace is the one to suggest.
fn lighter_role_note<'a>(
    role: &str,
    scope: roles::EditScope,
    mut allowed: impl Iterator<Item = (&'a str, roles::EditScope)>,
) -> Option<String> {
    if scope != roles::EditScope::Workspace {
        return None;
    }
    let (lighter, _) = allowed.find(|(_, scope)| *scope != roles::EditScope::Workspace)?;
    Some(format!(
        "This reads as review work, and role {role} can edit the whole workspace. Role {lighter} can read the code and needs no approval; call it as {lighter}."
    ))
}

pub(crate) type ApprovalPrompt<'a> =
    dyn Fn(&Room, &call_approval::Request) -> Result<call_approval::State> + 'a;

#[derive(Default)]
pub struct Options<'a> {
    /// The optional `goal`, `decided`, `limits`, `where` and `done` of the call, added to the
    /// task before anything reads it.
    pub brief: Brief,
    /// Only a leader's MCP connection can supply an inline human prompt.
    pub approval_prompt: Option<&'a ApprovalPrompt<'a>>,
    pub approvals: Approvals,
    pub model: Option<String>,
    pub model_reason: Option<String>,
    /// Why a role above the agent's highest role is needed; required for that approval.
    pub role_reason: Option<String>,
    /// Why an effort above the account's default effort is needed; required for that approval.
    pub effort_reason: Option<String>,
    /// Why a timeout above the role's default time limit is needed; required for that approval.
    pub caps_reason: Option<String>,
    /// Why a follow-up turn past a conversation's round-trip limit is needed (#249); required for
    /// that approval when the conversation's `on_limit` is `ask`.
    pub conversation_reason: Option<String>,
    pub allow_unknown_model: bool,
    /// Roomia's own callers (backlog worker, gardener, plan dispatch) leave this and `preset`
    /// unset, so they take the account's `call_defaults` effort and never need an
    /// `effort_reason`. A caller that sets either must also be able to give a reason.
    pub effort: Option<String>,
    /// Sets max_context, reply lines, effort and timeout together; a value passed wins.
    pub preset: Option<CallPreset>,
    pub estimate: Option<f64>,
    pub override_quota_prediction: bool,
    pub worktree: Option<bool>,
    pub read_only: bool,
    /// The reply is for a program to parse (`call_agent` `report: false`, `--no-report`): the
    /// prompt keeps the reply footer instead of asking for the report.
    pub no_report: bool,
    /// The task is a packet roomia built (`vault explain`): source held as data, with the whole
    /// form of the reply. It is not read as a request, and the room's line limit and pointer to
    /// its notes are left out, so they cannot spoil the reply.
    pub packet: bool,
    /// Roomia's own callers (plan dispatch, garden, backlog worker) leave this unset (`None`),
    /// so they never hit `caps_reason` (#218).
    pub timeout: Option<Duration>,
    pub background: Option<bool>,
    pub tier: Option<Tier>,
    /// Kind of work for auto routing; matches `routes` in routing.toml (not the permission `role`).
    pub kind: Option<String>,
    pub mcp: bool,
    /// A leader waits on this call (`roomia call`, MCP `call_agent`, plan dispatch): at a quota
    /// ask level it files an approval request for the app and waits up to 60 s for the answer.
    /// Any other call at the ask level is refused without a request.
    pub interactive: bool,
    /// Optional override of the `call_defaults` approval wait window (tests only).
    pub call_default_wait: Option<chrono::TimeDelta>,
    pub decision: Option<Value>,
    pub continuation: Option<Continue>,
    /// The job whose saved work the call's checkout starts from (C13). Separate from
    /// `continuation`, which only picks the session; the two can be combined.
    pub from_saved: Option<String>,
    pub role: Option<String>,
    pub plan: Option<PlanMembership>,
    pub paths: Vec<String>,
    /// The file access the call declared (`--edit/--move/--read`, MCP `access`, #227),
    /// already validated against the workspace.
    pub access: Option<roomia_core::access::JobAccess>,
    /// Check the call as a real one would (role, model, effort, quota caps, preflight, paths)
    /// and return what would happen. No job, no approval card, no agent run, no quota spent;
    /// quota is read from cached files only.
    pub dry_run: bool,
    /// The leader's MCP session, set only on a leader's `call_agent` (never for a called agent):
    /// the call is refused once when the agent's card text changed since it was last read
    /// (`[leader] card_read_minutes`).
    pub leader_session: Option<String>,
    /// Shell command patterns a senior call expects to run (`cargo fmt*`), checked (#247).
    pub expected_shell: Vec<String>,
    /// A senior call's one-line reason for open investigation instead of a list, checked.
    pub shell_free: Option<String>,
    /// The call comes from `call_agent` or `roomia call`, which take `expected_shell`: a senior
    /// call that declares neither a list nor `shell_free` runs as junior when the agent can.
    pub shell_rule: bool,
    /// Read-only call that keeps its chair for follow-up turns (#249): with `continue` naming
    /// a job it is one turn of that job's open conversation, without it the call opens one.
    pub conversation: bool,
    /// The worker folder a Claude or Codex call runs with (#330); `None` is `default`.
    pub worker: Option<String>,
    /// Additional warnings from the caller (such as calling the leader's own account) attached to
    /// the job and its receipt.
    pub extra_warnings: Vec<String>,
}

/// What a `dry_run` call collects instead of acting: every refusal (not only the first) and
/// every approval the real call would wait for.
#[derive(Default)]
struct DryRun {
    role: Option<Role>,
    role_refusal: Option<String>,
    refusals: Vec<String>,
    asks: Vec<String>,
    shell: ShellNote,
}

impl DryRun {
    fn refuse(&mut self, error: &anyhow::Error) {
        let text = format!("{error:#}");
        if !self.refusals.contains(&text) {
            self.refusals.push(text);
        }
    }

    // Only the primary preview collects failures. Dispatch and fallbacks still
    // stop at the first failure, without turning an invalid attempt into a grant.
    fn check<T>(preview: Option<&mut Self>, result: Result<T>) -> Result<Option<T>> {
        match (preview, result) {
            (Some(dry), Err(error)) => {
                dry.refuse(&error);
                Ok(None)
            }
            (_, result) => result.map(Some),
        }
    }

    fn result(
        self,
        attempts: &[Attempt],
        preflight: Vec<crate::preflight::Check>,
        contract: Option<Value>,
        background: bool,
        warnings: Vec<String>,
    ) -> Value {
        let role_check = self
            .role_refusal
            .as_deref()
            .or(self.shell.role_downgraded.as_deref())
            .unwrap_or("accepted");
        let mut result = json!({
            "dry_run": true,
            "role_check": role_check,
            "agent": attempts.first().map(Attempt::instance_name),
            "would_start": self.refusals.is_empty() && !attempts.is_empty(),
            "refusals": self.refusals,
            "asks": self.asks,
            "preflight": preflight,
            "contract": contract,
            "background": background,
            "attempts": attempts.iter().map(|attempt| json!({
                "agent": attempt.instance_name(),
                "adapter": attempt.agent.name(),
                "role": attempt.config.role,
                "model": attempt.config.model,
                "effort": attempt.config.effort.map(Effort::name),
                "read_only": attempt.config.read_only,
                "fallback_only_on_limit": attempt.limit_only,
                "worker": attempt.config.worker.as_ref().and_then(WorkerCall::record),
            })).collect::<Vec<_>>(),
            "warnings": warnings,
            "note": "Dry run: no job was created, no agent ran and no quota was spent.",
        });
        self.shell.add_to(&mut result);
        result
    }
}

/// What the expected_shell rule (#247) did to a senior call that declared neither a list nor
/// `shell_free`: ran it as junior, or, on an agent that cannot run as junior, kept it senior and
/// noted that no list was given.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ShellNote {
    role_downgraded: Option<String>,
    shell_undeclared: Option<String>,
}

impl ShellNote {
    fn add_to(&self, result: &mut Value) {
        if let Some(reason) = &self.role_downgraded {
            result["role_downgraded"] = reason.as_str().into();
        }
        if let Some(note) = &self.shell_undeclared {
            result["shell_undeclared"] = note.as_str().into();
        }
    }
}

/// The expected_shell rule (#247) for one agent of the call: what it did, and the role the call
/// then asks for. A senior call that declared no shell use runs as junior where the agent can.
/// A role the policy refuses is left to the normal role check.
fn shell_role<'a>(
    settings: &Settings,
    roles: &roles::Policy,
    options: &'a Options<'_>,
    agent: &str,
    adapter: &str,
) -> (ShellNote, Option<&'a str>) {
    let shell = settings
        .authorize_role(roles, agent, adapter, options.role.as_deref())
        .map(|grant| shell_rule(options, agent, adapter, grant.role))
        .unwrap_or_default();
    let role = match shell.role_downgraded {
        Some(_) => Some(Role::Contributor.name()),
        None => options.role.as_deref(),
    };
    (shell, role)
}

/// The expected_shell rule for one agent of the call. `granted` is the role the call would get:
/// the one it names, or the agent's default. Intern and junior calls ignore the rule.
fn shell_rule(options: &Options<'_>, agent: &str, adapter: &str, granted: Role) -> ShellNote {
    if !options.shell_rule
        || granted != Role::Operator
        || !options.expected_shell.is_empty()
        || options.shell_free.is_some()
    {
        return ShellNote::default();
    }
    if roomia_core::agent_limits::role_lock(adapter, Role::Contributor).is_some() {
        return ShellNote {
            role_downgraded: None,
            shell_undeclared: Some(format!(
                "No expected_shell or shell_free was given; {agent} cannot run as junior, so the call stays senior."
            )),
        };
    }
    let source = if options.role.is_some() {
        "role senior"
    } else {
        "the agent's default role, senior,"
    };
    ShellNote {
        role_downgraded: Some(format!(
            "Runs as junior: {source} needs expected_shell or shell_free, and neither was given."
        )),
        shell_undeclared: None,
    }
}

/// Normalize a `model_reason`: trim, keep at most two lines and 300 characters.
pub fn clean_model_reason(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lines = trimmed.lines().take(2).collect::<Vec<_>>().join("\n");
    let cleaned: String = lines.chars().take(300).collect();
    (!cleaned.trim().is_empty()).then_some(cleaned)
}

pub enum PlanMembership {
    Task(roomia_core::plan::TaskRef),
    Outside(String),
}

impl PlanMembership {
    const MCP_HELP: &str = r#"Plan is optional. To link the call to a plan task, set plan to {"id":"PLAN_ID","task":1}. Use plan_dispatch to start ready tasks from a plan."#;
    const CLI_HELP: &str = "--plan is optional. To link the call to a plan task, pass --plan PLAN_ID:TASK. Use plan_dispatch (roomia plan dispatch) to start ready tasks from a plan.";

    /// No plan, or a plan of `none`, is a call outside any plan. A single-line reason is
    /// recorded; no prefix is needed.
    pub fn from_mcp(plan: &Value, reason: Option<&str>) -> Result<Option<Self>> {
        if plan.is_null() || plan.as_str() == Some("none") {
            return Ok(Self::outside(reason));
        }
        let link: roomia_core::plan::TaskRef = serde_json::from_value(plan.clone())
            .map_err(|_| anyhow::anyhow!("Invalid plan. {}", Self::MCP_HELP))?;
        ensure!(link.task > 0, "plan task must be a positive task number");
        Ok(Some(Self::Task(link)))
    }

    pub fn from_cli(plan: Option<&str>, reason: Option<&str>) -> Result<Option<Self>> {
        let Some(plan) = plan.filter(|plan| *plan != "none") else {
            return Ok(Self::outside(reason));
        };
        let (id, task) = plan
            .split_once(':')
            .and_then(|(id, task)| Some((id, task.parse::<usize>().ok()?)))
            .filter(|(id, task)| !id.is_empty() && *task > 0)
            .with_context(|| format!("Invalid plan. {}", Self::CLI_HELP))?;
        Ok(Some(Self::Task(roomia_core::plan::TaskRef {
            id: id.to_owned(),
            task,
        })))
    }

    fn outside(reason: Option<&str>) -> Option<Self> {
        // The record and the lists show the reason on one line: keep its first.
        let reason = reason?.lines().next()?.trim();
        let reason = roomia_core::call_policy::validate_outside_plan_reason(reason).ok()?;
        Some(Self::Outside(reason.to_owned()))
    }
}

struct Attempt {
    agent: Agent,
    config: Config,
    account_dir: Option<PathBuf>,
    limit_only: bool,
    model_warning: Option<String>,
}

impl Attempt {
    /// The name the job records for this attempt: the instance, such as `claude2`.
    fn instance_name(&self) -> &str {
        self.config.agent(self.agent.name())
    }

    fn to_json(&self) -> Value {
        json!({
            "agent": self.agent.name(),
            "role": self.config.role,
            "model": self.config.model,
            "args": self.config.args,
            "effort": self.config.effort,
            "estimate": self.config.estimate,
            "override_quota_prediction": self.config.override_quota_prediction,
            "quota_approved": self.config.quota_approved,
            "role_approved": self.config.role_approved,
            "worktree": self.config.worktree,
            "read_only": self.config.read_only,
            "timeout_secs": self.config.timeout.as_secs(),
            "timeout_nanos": self.config.timeout.subsec_nanos(),
            "hard_timeout": self.config.hard_timeout,
            "sessions": self.config.sessions,
            "prompt": self.config.prompt,
            "account": self.config.account,
            "instance": self.config.instance,
            "config_dir": self.config.config_dir,
            "from_saved": self.config.from_saved,
            "account_dir": self.account_dir,
            "limit_only": self.limit_only,
            "model_warning": self.model_warning,
            "model_row": self.config.model_row,
            "worker": self.config.worker,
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
            limit_only: value["limit_only"] == true,
            model_warning: value["model_warning"].as_str().map(str::to_owned),
            account_dir: serde_json::from_value(value["account_dir"].clone())?,
            config: Config {
                account: value["account"].as_str().map(str::to_owned),
                instance: if value.get("instance").is_some() {
                    value["instance"].as_str().map(str::to_owned)
                } else {
                    value["account"].as_str().map(str::to_owned)
                },
                config_dir: serde_json::from_value(value["config_dir"].clone())?,
                role: value["role"]
                    .as_str()
                    .map(roles::current_name)
                    .map(str::to_owned),
                model: value["model"].as_str().map(str::to_owned),
                args: value
                    .get("args")
                    .map(|args| serde_json::from_value(args.clone()))
                    .transpose()?
                    .unwrap_or_default(),
                effort: serde_json::from_value(value["effort"].clone())?,
                estimate: value["estimate"].as_f64(),
                override_quota_prediction: value["override_quota_prediction"] == true,
                quota_approved: value["quota_approved"] == true,
                role_approved: value["role_approved"] == true,
                worktree: value["worktree"].as_bool(),
                read_only: value["read_only"] == true,
                timeout: Duration::new(seconds, nanos as u32),
                hard_timeout: value
                    .get("hard_timeout")
                    .map(|limit| serde_json::from_value(limit.clone()))
                    .transpose()?
                    .unwrap_or(roomia_core::call_policy::DEFAULT_HARD_TIMEOUT),
                sessions: value
                    .get("sessions")
                    .map(|options| serde_json::from_value(options.clone()))
                    .transpose()?
                    .unwrap_or_default(),
                prompt: value
                    .get("prompt")
                    .map(|options| serde_json::from_value(options.clone()))
                    .transpose()?
                    .unwrap_or_default(),
                from_saved: value["from_saved"].as_str().map(str::to_owned),
                model_row: serde_json::from_value(value["model_row"].clone())?,
                worker: serde_json::from_value(value["worker"].clone())?,
                ..Config::default()
            },
        })
    }

    fn estimate_warning(&self, policy: &roles::Policy) -> Option<String> {
        let minutes = self.config.estimate?;
        // The role's wall time clamps the hard timeout (`Config::apply_role`); name it, so the
        // estimate is not silently cut short.
        let role = self.config.role.as_deref().and_then(|role| {
            let wall = policy.capabilities(role).ok()?.max_time;
            Some((role, wall))
        });
        estimate_message(
            minutes,
            self.config.agent(self.agent.name()),
            self.config.hard_timeout,
            role,
        )
    }
}

/// The warning for an estimate past the call's hard timeout. The idle timeout only counts
/// silence; the hard cap bounds the whole call. When the role's wall time is what limits the
/// call, the text says the call will be stopped there and what to do about it.
fn estimate_message(
    minutes: f64,
    agent: &str,
    limit: Duration,
    role: Option<(&str, Duration)>,
) -> Option<String> {
    if minutes * 60.0 <= limit.as_secs_f64() {
        return None;
    }
    // Senior and junior use the standard hour, which is the hard timeout itself; only a
    // role with a shorter wall time (intern) clamps the call below it.
    let standard = Duration::from_secs(3600);
    Some(
        match role.filter(|(_, wall)| limit >= *wall && *wall < standard) {
            Some((role, wall)) => format!(
                "Estimate of {minutes}m is above the {role} role's wall time of {}m; {agent} will be stopped at {}m, not clamped quietly. Split the job or call a role with a longer wall time.",
                wall.as_secs_f64() / 60.0,
                wall.as_secs_f64() / 60.0,
            ),
            None => format!(
                "Estimate of {minutes}m exceeds the {agent} hard timeout of {}s.",
                limit.as_secs_f64()
            ),
        },
    )
}

pub fn validate_estimate(minutes: f64) -> Result<f64> {
    ensure!(
        minutes.is_finite() && minutes > 0.0 && (minutes * 60.0).is_finite(),
        "estimate must be a positive number of minutes"
    );
    Ok(minutes)
}

/// Ignore only a known level on an adapter with no separate effort control.
/// Typos and invalid levels on a supported model still go through Choices.
fn ignores_effort(adapter: &str, model: Option<&str>, requested: &str) -> bool {
    requested.parse::<Effort>().is_ok() && !Config::takes_effort(adapter, model)
}

/// Put the call's preset on `config`; the values the call passes win. Returns the effort the
/// preset set, if any. One the agent or model does not support is left out without an error.
fn apply_preset(
    config: &mut Config,
    instance: &Instance,
    settings: &Settings,
    options: &Options<'_>,
) -> Option<Effort> {
    let preset = options.preset?;
    let explicit = PresetOverrides {
        timeout: options.timeout,
        ..PresetOverrides::default()
    };
    let adapter = instance.adapter().name();
    let values = preset.resolve(explicit, adapter, config.model.as_deref());
    config.sessions.max_context = values.max_context;
    config.prompt.reply_lines = values.reply_lines;
    config.timeout = values.timeout;
    if options.effort.is_some() {
        return None;
    }
    let effort = values.effort.filter(|effort| {
        Choices::load(instance, settings)
            .efforts(config.model.as_deref(), Effort::Max)
            .contains(effort)
    })?;
    config.effort = Some(effort);
    Some(effort)
}

/// A call that names no model and goes to OpenCode takes the first row of the account's default
/// models whose provider is available, and `config` records the row. Returns the default that a
/// call naming a model is compared with: that same row. `None` for any other agent or no rows.
pub fn choose_model_row(
    config: &mut Config,
    instance: &Instance,
    settings: &Settings,
    requested: Option<&str>,
    auto: bool,
    call_defaults: &std::collections::BTreeMap<String, roomia_core::settings::CallDefault>,
) -> Option<roomia_core::settings::CallDefault> {
    if instance.adapter() != Agent::Opencode {
        return None;
    }
    let default = settings
        .call_default(instance.name(), instance.account_name(), call_defaults)
        .filter(|entry| !entry.rows().is_empty())?;
    let Some(row) = opencode::preferred_row(config, default.rows(), Utc::now()) else {
        if requested.is_none() {
            config.model = None;
        }
        return None;
    };
    let model = default.rows()[row.row - 1].clone();
    if requested.is_none() {
        config.model = Some(model.clone());
        // Auto routing has other agents to go to: it does not push a call past every row's
        // limit, so no row is recorded as taken anyway.
        config.model_row = (!(auto && row.all_unavailable)).then_some(row);
    }
    Some(roomia_core::settings::CallDefault {
        model: Some(model),
        effort: default.effort.clone(),
        models: Vec::new(),
        approved_models: default.approved_models.clone(),
    })
}

/// Whether the call goes ahead although its provider is limited: the preferred row, taken because
/// no row is available.
fn ignores_limit(config: &Config) -> bool {
    config.model_row.is_some_and(|row| row.all_unavailable)
}

/// What the reply says about such a call.
fn unavailable_rows_note(config: &Config) -> Option<String> {
    let model = ignores_limit(config).then_some(config.model.as_deref()?)?;
    Some(format!(
        "OpenCode: no default model has an available provider; used the first one, {model}, anyway."
    ))
}

pub fn config(
    agent: &str,
    account: &str,
    options: &Options<'_>,
    settings: &Settings,
    policy: &RoomPolicy,
    call_defaults: &std::collections::BTreeMap<String, roomia_core::settings::CallDefault>,
) -> (Config, Mode) {
    let model = options.model.clone().or_else(|| {
        settings
            .call_default(agent, account, call_defaults)
            .and_then(|entry| entry.model.clone())
            .or_else(|| {
                settings
                    .default_model(agent, call_defaults)
                    .map(str::to_owned)
            })
    });
    let default_effort = settings.default_effort(agent, account, call_defaults);
    let (timeout, hard_timeout, mode) = settings.call_limits(agent, policy);
    let mut sessions = settings.call_sessions(agent, policy);
    if let Some(continuation) = &options.continuation {
        sessions.continuation = continuation.clone();
    }
    let mut prompt = settings.call_prompt(agent, policy);
    prompt.report &= !options.no_report;
    if options.packet {
        prompt.notes = Notes::None;
        prompt.reply_lines = 0;
    }
    let config = Config {
        model,
        args: settings.args(agent).to_vec(),
        effort: default_effort,
        estimate: options.estimate,
        override_quota_prediction: options.override_quota_prediction,
        worktree: options.worktree,
        read_only: options.read_only
            || options.kind.as_deref() == Some("review")
            || options.conversation,
        timeout: options.timeout.unwrap_or(timeout),
        hard_timeout,
        sessions,
        prompt,
        from_saved: options.from_saved.clone(),
        ..Config::default()
    };
    let mode = match options.background {
        Some(true) => Mode::Background,
        Some(false) => Mode::Sync,
        // An MCP call returns once its job starts unless calls.mode or a routing mode was set;
        // the plain CLI keeps the sync default.
        None => mode.unwrap_or(if options.mcp {
            Mode::Background
        } else {
            Mode::Sync
        }),
    };
    (config, mode)
}

pub fn call(room: &Room, name: &str, task: &str, mut options: Options<'_>) -> Result<Value> {
    let settings = Settings::load(room.path())?;
    // The user may call an account by the name it chose; history and settings use the id.
    let names = roomia_core::names::Names::load();
    let name = instances::id(&settings, &names, name);
    let task = options.brief.prompt(task);
    let task: &str = &task;
    let cx = CallContext::load(room, settings, name, task, &options)?;
    options.approvals = cx
        .settings_file
        .as_ref()
        .map(|file| file.settings().approvals.clone())
        .unwrap_or_default();
    options.expected_shell = roomia_core::expected_shell::clean_patterns(&options.expected_shell)?;
    options.shell_free = options
        .shell_free
        .as_deref()
        .map(roomia_core::expected_shell::clean_reason)
        .transpose()?;
    ensure!(
        options.expected_shell.is_empty() || options.shell_free.is_none(),
        "Pass expected_shell or shell_free, not both: shell_free means open investigation with no list."
    );
    if options.conversation {
        // A conversation is read-only (#249): declared writes would make it a write job.
        ensure!(
            options.access.as_ref().is_none_or(|access| {
                access.edit.is_empty() && access.moved.is_empty() && access.shared.is_empty()
            }),
            "a conversation call is read-only; drop the edit, move and shared access entries"
        );
        // With `continue` naming a job this is a follow-up turn on its open conversation: the
        // agent re-runs on the same job record, so no new attempts, role or model choice.
        if let Some(Continue::Job(selector)) = options.continuation.clone() {
            ensure!(
                options.worker.is_none(),
                "a conversation keeps the worker folder it started with; drop worker"
            );
            if options.dry_run {
                return cx.jobs.conversation_turn_check(&selector);
            }
            // At the round-trip limit, `on_limit = ask` asks the app first and raises the limit once
            // (#249). `cancel` asks nothing: the turn ends the conversation in the core.
            if let Some(limited) = cx.jobs.conversation_limit_reached(&selector)?
                && limited.conversation.on_limit == ConversationOnLimit::Ask
            {
                approve_conversation_limit(room, &limited, task, &options)?;
                // The original limit is the agent's `conversation_round_trips`.
                let by = cx.settings.conversation_round_trips(&limited.agent);
                cx.jobs.raise_conversation_limit(&selector, by)?;
            }
            return roomia_core::adapter::conversation_turn(room, &selector, task);
        }
    }
    let mut dry = options.dry_run.then(DryRun::default);
    // An invalid continuation still leaves a named target whose policy we can preview.
    let mut agents = match choose_agents(&cx, name, &mut options) {
        Err(error) if name != "auto" && matches!(options.continuation, Some(Continue::Job(_))) => {
            let Some(dry) = dry.as_mut() else {
                return Err(error);
            };
            dry.refuse(&error);
            vec![Instance::resolve(room, &cx.settings, name)?]
        }
        result => result?,
    };
    if cx.auto && options.worker.is_some() {
        agents.retain(|agent| worker_folders::supports(agent.adapter().name()));
        ensure!(
            !agents.is_empty(),
            "worker folders are for Claude and Codex, and neither can take this call"
        );
    }
    if options.conversation
        && let Some(primary) = agents.first()
    {
        // `conversation = true` in the agent's routing table allows the back-and-forth (#249).
        ensure!(
            cx.settings.conversation(primary.name()),
            "{} does not allow conversations; set conversation = true in its routing table",
            primary.name()
        );
    }
    let read_cards = check_card_reads(&cx, &agents, &options)?;
    let budgets = Budgets::load(Some(room.path()));
    // A dry run reads only cached quota: a refresh may run a provider CLI.
    let quota_mode = if options.dry_run {
        roomia_core::view::Mode::ReadOnly
    } else {
        roomia_core::view::Mode::Refresh
    };
    resolve_from_saved(&cx, &mut options, &mut dry)?;
    inherit_access(&cx, &mut options);
    let planned = plan_attempts(&cx, &agents, &options, &budgets, quota_mode, &mut dry)?;
    let (preflight, primary_worktree) = run_preflight(&cx, &agents, &planned, &options, &mut dry)?;
    let PlannedAttempts {
        attempts,
        quota_warnings,
        background,
        total,
        primary_quota: _,
        shell,
        above_reasons,
    } = planned;
    if let Some(dry) = &mut dry
        && (options.mcp || (cx.detached && options.interactive))
        && let Err(error) = cx.jobs.check_unread_lock(Some(cx.policy.leader.max_unread))
    {
        dry.refuse(&error);
    }
    if let Some(dry) = dry.take_if(|_| attempts.is_empty()) {
        return Ok(dry.result(&attempts, preflight, None, false, quota_warnings));
    }
    let first = attempts.first().context("no agent to call")?;
    // Jobs record the instance (`claude2`), not the adapter.
    let first_name = first.instance_name().to_owned();
    let Notices {
        background,
        warnings,
        displayed_warnings,
    } = collect_notices(
        &cx,
        &agents,
        &attempts,
        &options,
        dry.is_some(),
        background,
        total,
        quota_warnings,
    );
    if let Some(dry) = dry {
        let contract = Instance::resolve(room, &cx.settings, &first_name)
            .ok()
            .map(|instance| {
                crate::preflight::contract(
                    &instance,
                    &cx.settings,
                    &cx.roles,
                    &first.config,
                    primary_worktree,
                )
            });
        return Ok(dry.result(&attempts, preflight, contract, background, warnings));
    }
    let result = start_job(
        &cx,
        attempts,
        &first_name,
        options,
        shell,
        above_reasons,
        background,
        warnings,
        &displayed_warnings,
    );
    match (result, read_cards) {
        (Ok(mut result), Some(cards)) => {
            if let Some(object) = result.as_object_mut() {
                object.insert("card".into(), cards.into());
            }
            Ok(result)
        }
        (Err(error), Some(cards)) => {
            Err(error.context(format!("The card of the agent is:\n\n{cards}")))
        }
        (result, None) => result,
    }
}

/// What `call` loads once; every later step only reads it.
struct CallContext<'a> {
    room: &'a Room,
    task: &'a str,
    settings: Settings,
    /// One settings.json snapshot for defaults, permissions and subscription plans.
    settings_file: Option<SettingsFile>,
    policy: RoomPolicy,
    roles: roles::Policy,
    jobs: Jobs,
    /// The line of the task that asks to run tests, when the room's `[check]` is on.
    test_request: Option<String>,
    detached: bool,
    strict: bool,
    auto: bool,
    tier: Tier,
}

impl<'a> CallContext<'a> {
    fn load(
        room: &'a Room,
        mut settings: Settings,
        name: &str,
        task: &'a str,
        options: &Options<'_>,
    ) -> Result<Self> {
        let policy = RoomPolicy::load(room.path())?;
        // A packet holds source, where "run the tests" is a line to explain, not a request.
        let test_request = (policy.check.enabled && !options.packet)
            .then(|| asks_to_run_tests(task))
            .flatten();
        let roles = roles::Policy::load(room)?;
        // An untrusted folder cannot turn conversations on from its own routing table (#249).
        if !roles.trusted {
            settings.ignore_conversation_keys();
        }
        let jobs = Jobs::new(room);
        // C11: with `[calls] runner = "detached"` every call takes the one door (`submit`), and every
        // origin gets the quota check MCP has (`strict`).
        let detached = policy.runner()? == Runner::Detached;
        let strict = options.mcp || detached;
        let auto = name == "auto" && !matches!(options.continuation, Some(Continue::Job(_)));
        let tier = options.tier.unwrap_or_else(|| infer_tier(task));
        Ok(Self {
            room,
            task,
            settings,
            settings_file: SettingsFile::load_default().ok(),
            policy,
            roles,
            jobs,
            test_request,
            detached,
            strict,
            auto,
            tier,
        })
    }
}

/// The agents to try, the primary first: the continued session's, the routed ones or the named one.
fn choose_agents(cx: &CallContext, name: &str, options: &mut Options) -> Result<Vec<Instance>> {
    let CallContext {
        room,
        task,
        ref settings,
        ref jobs,
        auto,
        tier,
        ..
    } = *cx;
    let agents = if let Some(Continue::Job(id)) = &mut options.continuation {
        let job = jobs.session_job_with_costs(
            id,
            (name != "auto").then_some(name),
            &room.cost_history()?,
        )?;
        let instance = Instance::resolve(room, settings, &job.agent)?;
        let mut identity = Config::default();
        instance.configure(&mut identity);
        ensure!(
            identity.matches_account(instance.adapter().name(), &job),
            "{} belongs to a different account",
            job.label
        );
        *id = job.id;
        vec![instance]
    } else if auto {
        let decision = route_task(
            room,
            task,
            options
                .tier
                .or_else(|| options.kind.is_none().then_some(tier)),
            options.kind.as_deref(),
            settings,
        )?;
        // Auto skips an agent another room reserved (#178); when every candidate is reserved the
        // call is refused with the first reason, the same words an explicit call gets.
        let mut reserved = None;
        let agents = decision
            .ranked
            .into_iter()
            .map(|candidate| Instance::resolve(room, settings, &candidate.agent))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter(
                |instance| match roomia_core::pin::reserved_elsewhere(room, instance.name()) {
                    Some(reservation) => {
                        let _ = reserved.get_or_insert(reservation);
                        false
                    }
                    None => true,
                },
            )
            .collect::<Vec<_>>();
        if agents.is_empty()
            && let Some(reservation) = reserved
        {
            anyhow::bail!("{}", reservation.reason);
        }
        agents
    } else {
        vec![Instance::resolve(room, settings, name)?]
    };
    anyhow::ensure!(
        !agents.is_empty(),
        "{}",
        roomia_core::route::NO_AGENTS_INSTALLED
    );
    Ok(agents)
}

/// Check the leader read each called agent's current card. Returns the card text of an agent
/// with no recorded read, for this call's result; refuses once with the new text when a card
/// changed.
fn check_card_reads(
    cx: &CallContext,
    agents: &[Instance],
    options: &Options<'_>,
) -> Result<Option<String>> {
    let CallContext {
        room,
        ref policy,
        auto,
        ..
    } = *cx;
    let mut shown = Vec::new();
    if let Some(session) = options
        .leader_session
        .as_deref()
        .filter(|_| !options.dry_run)
    {
        // An auto call is checked against the agent routing ranks first.
        for agent in agents.iter().take(if auto { 1 } else { agents.len() }) {
            let card = manual::current_card(room, agent);
            let hash = roomia_core::card_reads::hash_card(&card);
            if let Some(text) = roomia_core::card_reads::check(
                room.path(),
                session,
                agent.name(),
                &hash,
                &card,
                policy.leader.card_read_minutes,
                chrono::Utc::now(),
            )? {
                shown.push(text);
            }
        }
    }
    Ok((!shown.is_empty()).then(|| shown.join("\n\n")))
}

/// Turn the `from_saved` selector into the ID of the job whose saved work the checkout starts from.
fn resolve_from_saved(
    cx: &CallContext,
    options: &mut Options,
    dry: &mut Option<DryRun>,
) -> Result<()> {
    let CallContext { room, ref jobs, .. } = *cx;
    // `from_saved` (C13) is refused here, before any approval card, job or spend, when the job
    // has no saved work or its branch is gone. There is no fallback to a clean checkout.
    if let Some(selector) = options.from_saved.clone() {
        let start = jobs.saved_start(room, &selector).and_then(|saved| {
            ensure!(
                options.worktree != Some(false),
                "from_saved needs a job checkout; drop worktree: false (the saved work of job {} \
                 stays on its branch)",
                saved.job
            );
            Ok(saved)
        });
        match (start, dry.as_mut()) {
            (Ok(saved), _) => options.from_saved = Some(saved.job),
            (Err(error), Some(dry)) => dry.refuse(&error),
            (Err(error), None) => return Err(error),
        }
    }
    Ok(())
}

/// A call that continues a job, or starts from its saved work, takes that job's declared file
/// access when it declares none of its own (#227). A read-only call takes the paths as reads.
fn inherit_access(cx: &CallContext, options: &mut Options) {
    if options.access.is_some() {
        return;
    }
    let continued = match &options.continuation {
        Some(Continue::Job(id)) => Some(id),
        _ => None,
    };
    let read_only =
        options.read_only || options.conversation || options.kind.as_deref() == Some("review");
    options.access = continued
        .into_iter()
        .chain(&options.from_saved)
        .find_map(|id| cx.jobs.declared_access(id))
        .map(|access| {
            if read_only {
                access.into_read_only()
            } else {
                access
            }
        });
}

/// The attempts of a call and what building them found out.
struct PlannedAttempts {
    attempts: Vec<Attempt>,
    quota_warnings: Vec<String>,
    background: bool,
    total: Duration,
    primary_quota: Option<Quota>,
    /// What the expected_shell rule did to the primary attempt.
    shell: ShellNote,
    /// The primary's reasons for going above a default, by kind.
    above_reasons: BTreeMap<String, String>,
}

/// Only an Ask override needs a model_reason and an approval card. An effort above the
/// account's default effort is left out of that check: it needs an `effort_reason` instead
/// (see [`approve_effort`]).
fn check_model_permissions(
    settings: &GeneralSettings,
    account: &str,
    default: Option<&CallDefault>,
    model: Option<&str>,
    effort: Option<&str>,
    model_reason: Option<&str>,
) -> Result<Option<CallDefaultDiff>> {
    match model_verdict(settings, account, default, model, effort) {
        CallVerdict::Refuse { reason } => anyhow::bail!(reason),
        CallVerdict::Direct => Ok(None),
        // The user already chose the default. With no defaults or marks, Ask has
        // nothing to compare against, so previously accepted calls still pass.
        CallVerdict::Ask { .. } => {
            let effort =
                effort.filter(|level| effort_above_default(default, Some(*level)).is_none());
            check_call_default(account, default, model, effort, model_reason)
        }
    }
}

/// Whether a call above a default still needs the approval card: not when the default is fixed
/// (refused before this is asked) or when its mode takes the written reason.
fn needs_card(mode: AboveDefault, reason: Option<&str>) -> bool {
    match mode {
        AboveDefault::Deny => false,
        AboveDefault::Ask => true,
        AboveDefault::Reason => reason.and_then(clean_model_reason).is_none(),
    }
}

/// The refusal of a call above a default whose mode is `deny`.
fn fixed_refusal(agent: &str, kind: &str, what: String) -> String {
    format!(
        "{agent}: {what}, and above_default {kind} is deny for it in settings.json: the default is \
         fixed, so no reason or approval changes it. Call it within the default."
    )
}

/// Refuses a model off the account's default when the model kind is `deny`. A model the user
/// marked Direct or listed in `approved_models` is already allowed.
fn refuse_fixed_model(
    settings: &GeneralSettings,
    modes: AboveModes,
    agent: &str,
    account: &str,
    default: Option<&CallDefault>,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<()> {
    if modes.model == AboveDefault::Deny
        && matches!(
            model_verdict(settings, account, default, model, effort),
            CallVerdict::Ask { .. }
        )
        && let Some(diff) = check_call_default(account, default, model, None, Some("deny"))?
        && let (Some(want), Some(got)) = (diff.default_model, diff.requested_model)
    {
        anyhow::bail!(fixed_refusal(
            agent,
            "model",
            format!("model {got} is not the default model {want}")
        ));
    }
    Ok(())
}

/// The first of the role, effort and time limit the call goes above whose mode is `deny`.
fn refused_above(
    agent: &str,
    modes: AboveModes,
    grant: Option<&roles::Grant>,
    effort: Option<&EffortAbove>,
    caps: Option<&CapsAbove>,
) -> Option<String> {
    if modes.role == AboveDefault::Deny
        && let Some(grant) = grant
        && let Some(ceiling) = grant.above
    {
        let what = format!("role {} is above its highest role {ceiling}", grant.role);
        return Some(fixed_refusal(agent, "role", what));
    }
    if modes.effort == AboveDefault::Deny
        && let Some(EffortAbove { default, requested }) = effort
    {
        let what = format!("effort {requested} is above its default effort {default}");
        return Some(fixed_refusal(agent, "effort", what));
    }
    if modes.caps == AboveDefault::Deny
        && let Some(above) = caps
    {
        let what = format!(
            "timeout {} is above the {} role's default time limit {}",
            above.requested_text(),
            above.role,
            above.limit_text()
        );
        return Some(fixed_refusal(agent, "caps", what));
    }
    None
}

/// Build one attempt per agent that may take the call. The primary's refusals are the call's;
/// a fallback that does not qualify is left out.
fn plan_attempts(
    cx: &CallContext,
    agents: &[Instance],
    options: &Options<'_>,
    budgets: &Budgets,
    quota_mode: roomia_core::view::Mode,
    dry: &mut Option<DryRun>,
) -> Result<PlannedAttempts> {
    let CallContext {
        room,
        task,
        ref settings,
        ref policy,
        ref jobs,
        auto,
        tier,
        ..
    } = *cx;
    // An explicit call is checked the same way from the CLI and from MCP.
    let checked = !auto;
    let count = if options.mcp && tier == Tier::Light {
        2
    } else {
        1
    };
    let measured = |instance: &Instance| matches!(instance.adapter(), Agent::Claude | Agent::Codex);
    let read_ahead = |instance: &Instance| reads_quota_ahead(instance.adapter());
    // Read after `choose_model_row` resolves the attempt's model: a call naming another
    // provider's model must not be held by OpenCode's own free window.
    let mut primary_quota: Option<Quota> = None;
    let quota_history = agents
        .iter()
        .any(measured)
        .then(|| jobs.quota_history())
        .transpose()?;
    let mut quota_warnings = Vec::new();
    let mut background = false;
    let mut total = Duration::ZERO;
    let mut attempts = Vec::new();
    let mut primary_shell = ShellNote::default();
    let mut above_reasons = BTreeMap::new();
    let mut ordinary = 0;
    let model_reason = options.model_reason.as_deref().and_then(clean_model_reason);
    let fallback;
    let general = match &cx.settings_file {
        Some(file) => file.settings(),
        None => {
            fallback = GeneralSettings::default();
            &fallback
        }
    };
    let call_defaults = &general.call_defaults;
    for (index, instance) in agents.iter().enumerate() {
        let (mut config, mode) = config(
            instance.name(),
            instance.account_name(),
            options,
            settings,
            policy,
            call_defaults,
        );
        instance.configure(&mut config);
        match worker_folders::for_call(
            instance.adapter(),
            &config,
            room,
            cx.roles.trusted,
            options.worker.as_deref(),
            LoginCheck::UseCache,
        ) {
            Ok(worker) => config.worker = worker,
            Err(_) if index != 0 => continue,
            Err(error) => match dry.as_mut() {
                Some(dry) => dry.refuse(&error),
                None => return Err(error),
            },
        }
        let mut default = choose_model_row(
            &mut config,
            instance,
            settings,
            options.model.as_deref(),
            auto,
            call_defaults,
        )
        .or_else(|| call_defaults.get(instance.account_name()).cloned());
        let adapter = instance.adapter().name();
        if !Config::takes_effort(adapter, config.model.as_deref()) {
            config.effort = None;
            // The verdict must not restore an effort this adapter ignores.
            if let Some(default) = &mut default {
                default.effort = None;
            }
        }
        let preset_effort = apply_preset(&mut config, instance, settings, options);
        // A preset's effort counts as a requested level.
        let requested_effort = options
            .effort
            .as_deref()
            .filter(|level| !ignores_effort(adapter, config.model.as_deref(), level))
            .or_else(|| preset_effort.map(Effort::name));
        let effort_above = effort_above_default(default.as_ref(), requested_effort);
        let modes = general.above_modes(instance.name(), instance.account_name());
        // A fallback has no card of its own, so one that would need an effort approval is left
        // out, as a fallback that fails the model check is.
        if index != 0
            && effort_above.is_some()
            && (modes.effort == AboveDefault::Deny
                || needs_card(modes.effort, options.effort_reason.as_deref()))
        {
            continue;
        }
        let call_default_diff = match refuse_fixed_model(
            general,
            modes,
            instance.name(),
            instance.account_name(),
            default.as_ref(),
            options.model.as_deref(),
            requested_effort,
        )
        .and_then(|()| {
            check_model_permissions(
                general,
                instance.account_name(),
                default.as_ref(),
                options.model.as_deref(),
                requested_effort,
                model_reason.as_deref(),
            )
        }) {
            Ok(diff) => diff,
            Err(error) => {
                if index != 0 {
                    continue;
                }
                let Some(dry) = dry.as_mut() else {
                    return Err(error);
                };
                dry.refuse(&error);
                None
            }
        };
        if index == 0 {
            primary_quota = (checked || read_ahead(instance)).then(|| {
                instance.quota_for_call(
                    room.path(),
                    settings,
                    budgets,
                    quota_mode,
                    config.model.as_deref(),
                )
            });
        }
        let (shell, role) = shell_role(settings, &cx.roles, options, instance.name(), adapter);
        if index == 0 {
            if let Some(dry) = dry.as_mut() {
                dry.shell = shell.clone();
            }
            primary_shell = shell;
        }
        let Some((model_warning, grant)) =
            authorize_attempt(cx, instance, index, &mut config, options, role, dry)?
        else {
            continue;
        };
        let caps_above = grant.as_ref().and_then(|grant| {
            timeout_above_role_limit(
                grant.role.name(),
                cx.roles.of(grant.role).max_time,
                options.timeout,
            )
        });
        // A fallback has no card of its own, so one that would need a caps approval is left out,
        // as a fallback that fails the model or effort check is.
        if index != 0
            && caps_above.is_some()
            && (modes.caps == AboveDefault::Deny
                || needs_card(modes.caps, options.caps_reason.as_deref()))
        {
            continue;
        }
        // Refused before the quota card, so the user is not asked about a call that cannot run.
        if let Some(refusal) = refused_above(
            instance.name(),
            modes,
            grant.as_ref(),
            effort_above.as_ref(),
            caps_above.as_ref(),
        ) {
            if index != 0 {
                continue;
            }
            match dry.as_mut() {
                Some(dry) => dry.refuse(&anyhow::anyhow!(refusal)),
                None => anyhow::bail!(refusal),
            }
        }
        let fallback_quota = (index != 0 && read_ahead(instance)).then(|| {
            instance.quota_for_call(
                room.path(),
                settings,
                budgets,
                quota_mode,
                config.model.as_deref(),
            )
        });
        let quota = if index == 0 {
            primary_quota.as_ref()
        } else {
            fallback_quota.as_ref()
        };
        if let Some(quota) = quota {
            let mut quota = quota.for_model(config.model.as_deref());
            if ignores_limit(&config) {
                quota.lift_limit();
            }
            let now = Utc::now();
            let forecast = quota_history
                .as_ref()
                .map_or_else(Default::default, |history| {
                    history.forecast(instance.adapter().name(), &config)
                });
            // Auto can fall back if an attempt is refused. The adapter rechecks at dispatch.
            if index == 0 && checked {
                check_primary_quota(cx, instance, &quota, forecast, &config, now, dry)?;
            }
            if index == 0 {
                let forecast = forecast.for_dispatch(config.override_quota_prediction);
                config.quota_approved = match dry.as_mut() {
                    Some(dry) => {
                        dry_ask(dry, instance, &quota, forecast, now, options)?;
                        false
                    }
                    None => approve_at_ask(room, instance, &quota, forecast, now, task, options)?,
                };
            }
            add_quota_warnings(&mut quota_warnings, index, &quota, forecast, now, options);
        }
        // Only the primary preview continues to quota after a failed check.
        let Some(grant) = grant else {
            continue;
        };
        // Asked last, so the user is not asked about a call that something else refuses.
        if let Some(ceiling) = grant.above {
            if needs_card(modes.role, options.role_reason.as_deref()) {
                approve_role(
                    room,
                    instance,
                    grant.role,
                    ceiling,
                    task,
                    options,
                    dry.as_mut(),
                )?;
            }
            config.role_approved = true;
        }
        if let Some(above) = &effort_above
            && needs_card(modes.effort, options.effort_reason.as_deref())
        {
            approve_effort(room, instance, above, task, options, dry.as_mut())?;
        }
        if let Some(above) = &caps_above
            && needs_card(modes.caps, options.caps_reason.as_deref())
        {
            approve_caps(room, instance, above, task, options, dry.as_mut())?;
        }
        // The reasons that took the call above a default are kept with the job.
        if index == 0 {
            for (kind, above, reason) in [
                ("role", grant.above.is_some(), &options.role_reason),
                ("effort", effort_above.is_some(), &options.effort_reason),
                ("caps", caps_above.is_some(), &options.caps_reason),
            ] {
                if above && let Some(reason) = reason.as_deref().and_then(clean_model_reason) {
                    above_reasons.insert(kind.to_owned(), reason);
                }
            }
        }
        if index == 0
            && let Some(diff) = &call_default_diff
            && let Some(reason) = model_reason.as_deref()
            && !(modes.model == AboveDefault::Reason && diff.default_model.is_some())
        {
            approve_call_default(room, instance, diff, reason, task, options, dry.as_mut())?;
        }
        if let Some(warning) = budgets.warning(instance.account_name())
            && !quota_warnings.iter().any(|existing| existing == warning)
        {
            quota_warnings.push(warning.to_owned());
        }
        let limit_only = ordinary >= count;
        if !limit_only
            && (index == 0 || policy.account_failover || instance.adapter() != agents[0].adapter())
        {
            ordinary += 1;
            background |= policy.background(mode, config.hard_timeout);
            total = total.saturating_add(config.hard_timeout);
        }
        attempts.push(Attempt {
            agent: instance.adapter(),
            account_dir: config.account_dir(instance.adapter().name()),
            config,
            limit_only,
            model_warning,
        });
    }
    Ok(PlannedAttempts {
        attempts,
        quota_warnings,
        background,
        total,
        primary_quota,
        shell: primary_shell,
        above_reasons,
    })
}

/// A call to an agent another room reserved for itself is refused with the reason (#178). The
/// owner room is never refused, and a stale pin (its owner room is gone) does not hold.
fn reservation_refusal(cx: &CallContext, instance: &Instance) -> Result<()> {
    match roomia_core::pin::reserved_elsewhere(cx.room, instance.name()) {
        Some(reservation) => anyhow::bail!("{}", reservation.reason),
        None => Ok(()),
    }
}

/// Check model and role for one attempt and put effort and role limits on `config`. `None` leaves
/// a fallback out. The grant is missing only in a dry run whose primary was refused.
/// `requested_role` is the call's role, or junior when the expected_shell rule lowered it.
fn authorize_attempt(
    cx: &CallContext,
    instance: &Instance,
    index: usize,
    config: &mut Config,
    options: &Options<'_>,
    requested_role: Option<&str>,
    dry: &mut Option<DryRun>,
) -> Result<Option<(Option<String>, Option<roles::Grant>)>> {
    let CallContext {
        task,
        ref settings,
        ref roles,
        ref test_request,
        ..
    } = *cx;
    let mut prepare = || -> Result<_> {
        let mut preview = dry.as_mut().filter(|_| index == 0);
        let adapter = instance.adapter().name();
        let plan = DryRun::check(
            preview.as_deref_mut(),
            refuse_model_above_plan(cx.settings_file.as_ref(), instance, config.model.as_deref()),
        )?;
        let choices = Choices::load(instance, settings);
        let model = DryRun::check(
            preview.as_deref_mut(),
            choices.model_warning(
                instance.name(),
                config.model.as_deref(),
                options.allow_unknown_model,
            ),
        )?;
        // A room reserved this agent for another room (#178): refuse with the reason the owner
        // room can act on. An explicit call and a reserved fallback both stop here.
        let reserved = DryRun::check(preview.as_deref_mut(), reservation_refusal(cx, instance))?;
        let mut valid = plan.is_some() && model.is_some() && reserved.is_some();
        let mut model_warning = model.flatten();
        let grant = settings
            .authorize_role(roles, instance.name(), adapter, requested_role)
            .inspect_err(|error| {
                if let Some(dry) = preview.as_deref_mut() {
                    dry.role_refusal = Some(format!("{error:#}"));
                }
            })?;
        if let Some(dry) = preview.as_deref_mut() {
            // Contract preflight reports locks even if some other check removes
            // the attempt. A locked role must never generate an approval request.
            dry.role = Some(grant.role);
            dry.role_refusal = roomia_core::contract::role_refusal(adapter, grant.role);
            valid &= dry.role_refusal.is_none() || grant.above.is_none();
        } else {
            refuse_locked_role(adapter, &grant)?;
        }
        valid &= DryRun::check(
            preview.as_deref_mut(),
            config.check_sandbox_settings(adapter, cx.room, settings, roles, grant.role),
        )?
        .is_some();
        valid &= DryRun::check(
            preview.as_deref_mut(),
            roomia_core::sandbox_ack::check_call(
                instance.name(),
                cx.room,
                settings,
                roles,
                grant.role,
            ),
        )?
        .is_some();
        // A fallback must already qualify for the requested role. Ask only for the primary.
        ensure!(
            index == 0 || grant.above.is_none(),
            "{}: role {} is above its highest role",
            instance.name(),
            grant.role
        );
        let role = grant.role.name();
        let cap = roles.of(grant.role);
        if let Some(requested) = options
            .effort
            .as_deref()
            .or_else(|| config.effort.map(Effort::name))
        {
            if ignores_effort(
                instance.adapter().name(),
                config.model.as_deref(),
                requested,
            ) {
                let note = format!(
                    "{}: ignored effort {requested}. This model has no separate effort setting.",
                    instance.name()
                );
                model_warning = Some(match model_warning {
                    Some(warning) => format!("{warning}\n{note}"),
                    None => note,
                });
            } else {
                config.effort = DryRun::check(
                    preview,
                    choices.effort(
                        instance.name(),
                        config.model.as_deref(),
                        role,
                        cap.max_effort,
                        requested,
                    ),
                )?;
                valid &= config.effort.is_some();
            }
        }
        config.apply_role(adapter, role, cap)?;
        Ok((model_warning, valid.then_some(grant)))
    };
    let (model_warning, grant) = match prepare() {
        Ok(result) => result,
        Err(error) if index == 0 => {
            let note = requested_role.map(roles::current_name).and_then(|role| {
                review_role_note(
                    settings,
                    roles,
                    instance.name(),
                    role,
                    task,
                    options.kind.as_deref(),
                    &options.paths,
                )
            });
            let error = match note {
                Some(note) => error.context(note),
                None => error,
            };
            // A dry run goes on to the quota check, to report every refusal at once.
            let Some(dry) = dry.as_mut() else {
                return Err(error);
            };
            dry.refuse(&error);
            (None, None)
        }
        Err(_) => return Ok(None),
    };
    // The role after every default and downgrade.
    let resolved = grant
        .as_ref()
        .map(|grant| grant.role)
        .or_else(|| dry.as_ref().filter(|_| index == 0).and_then(|dry| dry.role));
    // Junior and senior calls declare their file access (#227), before any card or spend.
    if let Some(role) = resolved
        && let Err(error) = roomia_core::access::require(role, options.access.as_ref())
    {
        if index != 0 {
            return Ok(None);
        }
        match dry.as_mut() {
            Some(dry) => dry.refuse(&error),
            None => return Err(error),
        }
    }
    if let Some(line) = test_request
        && resolved.is_some_and(|role| matches!(role, Role::Operator | Role::Contributor))
    {
        // A routed fallback must also be allowed to take this prompt in its own role.
        if index != 0 {
            return Ok(None);
        }
        let error = anyhow::anyhow!(
            "The merge queue runs this room's tests when the job finishes and \
                 sends failures back to the agent. Remove the request to run tests or clippy \
                 from the task. Ask for cargo fmt only. Test counts come from the merge record \
                 in job_result.\nThe offending line is \"{line}\""
        );
        match dry.as_mut() {
            Some(dry) => dry.refuse(&error),
            None => return Err(error),
        }
    }
    Ok(Some((model_warning, grant)))
}

/// Refuse an explicit call whose primary agent is at a cap or limit.
fn check_primary_quota(
    cx: &CallContext,
    instance: &Instance,
    quota: &Quota,
    forecast: QuotaForecast,
    config: &Config,
    now: DateTime<Utc>,
    dry: &mut Option<DryRun>,
) -> Result<()> {
    let caps = quota.check_caps(forecast.for_dispatch(config.override_quota_prediction), now);
    let limits = if cx.strict {
        check_quota(quota)
    } else {
        quota.check_limited()
    };
    if let Some(warning) = quota.limits.warning() {
        eprintln!("Warning: {warning}");
    }
    for check in [caps, limits] {
        DryRun::check(
            dry.as_mut(),
            providers::agy::quota_refusal(check, instance.adapter()),
        )?;
    }
    Ok(())
}

/// Add what this attempt's quota reading says; a fallback's warning names itself as one.
fn add_quota_warnings(
    quota_warnings: &mut Vec<String>,
    index: usize,
    quota: &Quota,
    forecast: QuotaForecast,
    now: DateTime<Utc>,
    options: &Options<'_>,
) {
    quota_warnings.extend(
        quota
            .call_warnings(options.estimate, forecast.five_hour, now)
            .into_iter()
            .map(|warning| {
                if index == 0 {
                    warning
                } else {
                    format!("If used as a fallback, {warning}")
                }
            }),
    );
    if let Some(warning) = quota.weekly_call_warning(forecast.weekly, now) {
        let warning = if index == 0 {
            warning
        } else {
            format!("If used as a fallback, {warning}")
        };
        quota_warnings.push(warning);
    }
}

/// Preflight (comms C12): the explicit agent's commands and login, its quota reading and,
/// for a call in its own checkout, the room checkout. An explicit call whose agent is
/// missing or logged out is refused here, before a job record exists; auto routing already
/// picks among installed agents. Also returns whether the primary attempt uses a checkout.
fn run_preflight(
    cx: &CallContext,
    agents: &[Instance],
    planned: &PlannedAttempts,
    options: &Options<'_>,
    dry: &mut Option<DryRun>,
) -> Result<(Vec<crate::preflight::Check>, bool)> {
    let CallContext {
        room,
        task,
        ref policy,
        ref roles,
        auto,
        ..
    } = *cx;
    let checked = !auto;
    let PlannedAttempts {
        attempts,
        primary_quota,
        ..
    } = planned;
    let primary_worktree = attempts
        .first()
        .is_some_and(|attempt| uses_worktree(roles, policy, &attempt.config));
    // The reading of the model the call will use, like the check above.
    let preflight_quota = primary_quota.as_ref().map(|quota| {
        let mut quota = quota.for_model(
            attempts
                .first()
                .and_then(|attempt| attempt.config.model.as_deref()),
        );
        if attempts
            .first()
            .is_some_and(|attempt| ignores_limit(&attempt.config))
        {
            quota.lift_limit();
        }
        quota
    });
    let mut preflight = crate::preflight::checks(
        room,
        &agents[0],
        preflight_quota.as_ref(),
        // `git status` on every call is not worth it: a dirty checkout only parks the merge.
        primary_worktree && options.dry_run,
    );
    // The adapter's contract binds routed calls too: the adapter would fail the job anyway.
    let primary = match dry.as_ref() {
        Some(dry) => dry
            .role
            .map(|role| (agents[0].adapter(), Some(role.name()))),
        None => attempts
            .first()
            .map(|first| (first.agent, first.config.role.as_deref())),
    };
    if let Some((agent, role)) = primary {
        preflight.insert(
            0,
            crate::preflight::contract_check(agent, role, roles, task),
        );
    }
    // A local call the machine cannot run now (battery, lid, heat) is refused before a job record
    // exists, so it never shows as a failed job. The backlog worker waits for the machine instead.
    // Checked before the preflight refusals: it is the more specific reason.
    if !auto
        && let Some(first) = attempts.first()
        && first.agent == Agent::Local
        && !roomia_core::adapters::Local(first.config.clone()).available(room)
    {
        let error = anyhow::Error::new(roomia_core::adapters::local::LocalPowerUnavailable)
            .context(
                "local model unavailable now; no job was started. Queue the task with \
                 `roomia backlog add --agent local` and the worker runs it once the machine allows",
            );
        match dry.as_mut() {
            Some(dry) => dry.refuse(&error),
            None => return Err(error),
        }
    }
    for check in preflight
        .iter()
        .filter(|check| check.refuses() && (checked || check.check == "contract"))
    {
        let error = anyhow::anyhow!("{}; no job was started", check.detail);
        match dry.as_mut() {
            Some(dry) => dry.refuse(&error),
            None => return Err(error),
        }
    }
    Ok((preflight, primary_worktree))
}

/// The warnings a started or dry-run call reports.
struct Notices {
    background: bool,
    warnings: Vec<String>,
    /// Those already printed, so they are not repeated at the end of the call.
    displayed_warnings: Vec<String>,
}

/// Gather the call's warnings and decide whether it starts in the background.
#[allow(clippy::too_many_arguments)]
fn collect_notices(
    cx: &CallContext,
    agents: &[Instance],
    attempts: &[Attempt],
    options: &Options<'_>,
    dry_run: bool,
    mut background: bool,
    total: Duration,
    mut quota_warnings: Vec<String>,
) -> Notices {
    let CallContext {
        room,
        task,
        ref settings,
        ref policy,
        ref roles,
        ref jobs,
        ..
    } = *cx;
    // The room's first job checkout gets a disk estimate, shown before the job starts.
    let mut checkout_notice = attempts
        .iter()
        .any(|attempt| uses_worktree(roles, policy, &attempt.config))
        .then(|| workspace::first_checkout_notice(room).ok().flatten())
        .flatten();
    let disk_warning = attempts
        .iter()
        .any(|attempt| uses_worktree(roles, policy, &attempt.config))
        .then(workspace::disk_warning)
        .flatten();
    let mut displayed_warnings = Vec::new();
    if options.mcp {
        background |= policy.max_block.is_some_and(|limit| total > limit);
        // A blocking call would only show the quota warning once the work is done; start it in
        // the background so the leader reads the warning first and can cancel the job.
        background |= !quota_warnings.is_empty() || checkout_notice.is_some();
    } else if !background && !dry_run {
        // The CLI prints the warning before a blocking call starts, not after it ends.
        for warning in quota_warnings.drain(..) {
            displayed_warnings.push(warning.clone());
            eprintln!("Warning: {warning}");
        }
        if let Some(notice) = checkout_notice.take() {
            eprintln!("Note: {notice}");
        }
    }
    let warnings = policy
        .account_failover
        .then_some(FAILOVER_WARNING.to_owned())
        .into_iter()
        .chain(
            attempts
                .iter()
                .filter_map(|attempt| attempt.estimate_warning(roles)),
        )
        .chain(
            attempts
                .first()
                .and_then(|attempt| unavailable_rows_note(&attempt.config)),
        )
        .chain(
            (background || dry_run)
                .then(|| {
                    attempts.iter().enumerate().flat_map(|(index, attempt)| {
                        attempt
                            .model_warning
                            .as_deref()
                            .into_iter()
                            .flat_map(str::lines)
                            .map(move |warning| {
                                if index == 0 {
                                    warning.to_owned()
                                } else {
                                    format!("If used as a fallback, {warning}")
                                }
                            })
                    })
                })
                .into_iter()
                .flatten(),
        )
        .chain(quota_warnings)
        .chain(checkout_notice)
        .chain(disk_warning)
        .chain(
            attempts
                .first()
                .and_then(|attempt| token_cap_note(room, attempt, task)),
        )
        .chain(attempts.first().and_then(|attempt| {
            review_role_note(
                settings,
                roles,
                agents[0].name(),
                attempt.config.role.as_deref()?,
                task,
                options.kind.as_deref(),
                &options.paths,
            )
        }))
        .chain(
            attempts
                .first()
                .and_then(|attempt| output_path_note(room, attempt, task)),
        )
        .chain(
            attempts
                .first()
                .map(|attempt| {
                    let read_only = attempt.config.read_only
                        || attempt.config.role.as_deref().is_some_and(|role| {
                            roles
                                .capabilities(role)
                                .ok()
                                .is_some_and(|cap| cap.scope() == EditScope::ReadOnly)
                        });
                    crate::prompt_check::prompt_warnings(task, read_only)
                })
                .into_iter()
                .flatten(),
        )
        .chain(attempts.first().and_then(|attempt| {
            roomia_core::adapter::max_context_fresh_warning(
                room,
                jobs,
                attempt.agent.name(),
                &attempt.config,
            )
        }))
        .chain(options.extra_warnings.iter().cloned())
        .collect::<Vec<_>>();
    Notices {
        background,
        warnings,
        displayed_warnings,
    }
}

/// What the receipt says about the values the call took from the account's `call_defaults`
/// because it passed no `model` or `effort`: "model and effort inherited from call_defaults".
fn inherited_defaults(cx: &CallContext, options: &Options<'_>, first: &Attempt) -> Option<String> {
    let fallback;
    let general = match &cx.settings_file {
        Some(file) => file.settings(),
        None => {
            fallback = GeneralSettings::default();
            &fallback
        }
    };
    let call_defaults = &general.call_defaults;
    let account = first.config.account_name(first.agent.name());
    let name = first.instance_name();
    let mut inherited = Vec::new();
    if options.model.is_none() && first.config.model.is_some() {
        let listed = [account, name].into_iter().any(|key| {
            call_defaults
                .get(key)
                .and_then(|entry| entry.first_model())
                .is_some_and(|model| Some(model) == first.config.model.as_deref())
        });
        if first.config.model_row.is_some() || listed {
            inherited.push("model");
        }
    }
    if options.effort.is_none() && first.config.effort.is_some() {
        let default = call_defaults
            .get(account)
            .and_then(|entry| entry.effort.as_deref())
            .and_then(|value| value.parse::<Effort>().ok());
        if default.is_some() && default == first.config.effort {
            inherited.push("effort");
        }
    }
    match inherited.len() {
        0 => None,
        1 => Some(format!("{} inherited from call_defaults", inherited[0])),
        _ => Some(format!(
            "{} inherited from call_defaults",
            inherited.join(" and ")
        )),
    }
}

/// Start the job, in the background or waiting for it, and attach the warnings to the reply.
#[allow(clippy::too_many_arguments)]
fn start_job(
    cx: &CallContext,
    attempts: Vec<Attempt>,
    first_name: &str,
    options: Options<'_>,
    shell: ShellNote,
    above_reasons: BTreeMap<String, String>,
    background: bool,
    warnings: Vec<String>,
    displayed_warnings: &[String],
) -> Result<Value> {
    let CallContext {
        room,
        task,
        ref policy,
        ref jobs,
        detached,
        strict,
        auto,
        ..
    } = *cx;
    let first = attempts.first().context("no agent to call")?;
    let inherited = inherited_defaults(cx, &options, first);
    let model_reason = options.model_reason.as_deref().and_then(clean_model_reason);
    let warning = warnings
        .iter()
        .filter(|warning| !displayed_warnings.contains(warning))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    let (plan_task, outside_plan_reason) = match options.plan {
        Some(PlanMembership::Task(link)) => (Some(link), None),
        Some(PlanMembership::Outside(reason)) => (None, Some(reason)),
        None => (None, None),
    };
    // A leader waits on an interactive call (MCP, `roomia call`, plan dispatch): through the door
    // they all meet the unread lock. The worker and the gardener are unattended and skip it.
    let leader_lock = options.mcp || (detached && options.interactive);
    let shown = warnings.clone();
    // The list (or the shell_free reason) is kept only for a call that runs senior; an intern
    // or junior call ignores it.
    let senior = first.config.role.as_deref() == Some(Role::Operator.name());
    // The conversation the job opens when this first turn finishes `done` (#249); the limit
    // and the on-limit behaviour come from the agent's routing table.
    let conversation = options
        .conversation
        .then(|| {
            let name = first.instance_name();
            anyhow::ensure!(
                cx.settings.conversation(name),
                "{name} does not allow conversations; set conversation = true in its routing table"
            );
            Ok::<_, anyhow::Error>(Conversation {
                round_trips: 1,
                limit: cx.settings.conversation_round_trips(name),
                on_limit: cx.settings.conversation_on_limit(name),
            })
        })
        .transpose()?;
    let submission = Submission {
        brief: options.brief,
        plan_task,
        outside_plan_reason,
        model_reason,
        above_default_reasons: above_reasons,
        warnings,
        paths: options.paths,
        access: options.access.clone(),
        max_unread: leader_lock.then_some(policy.leader.max_unread),
        decision: options.decision,
        shell: roomia_core::expected_shell::ShellDeclaration {
            expected_shell: if senior {
                options.expected_shell
            } else {
                Vec::new()
            },
            shell_free: options.shell_free.filter(|_| senior),
            role_downgraded: shell.role_downgraded.clone(),
            shell_undeclared: shell.shell_undeclared.clone(),
        },
        conversation,
        // A called agent that delegates blocks itself, not the leader.
        leader_waits: options.interactive
            && !background
            && std::env::var_os("ROOMIA_ROLE").is_none(),
    };
    let result = if background || detached {
        // A sync call through the door is submit + wait: the job outlives a caller that dies
        // and stays unread until the wait delivers it.
        submit(
            room,
            jobs,
            &attempts,
            task,
            options.mcp,
            strict,
            auto,
            submission,
        )
        .and_then(|started| {
            if background {
                Ok(started)
            } else {
                wait_submitted(jobs, &started, &shown)
            }
        })
    } else {
        jobs.run_sync_with(
            first.agent.name(),
            &first.config.clone(),
            task,
            |id| execute(room, task, attempts, options.mcp, auto, false, id),
            Value::clone,
            submission,
        )
    };
    let mut result = result;
    if let Ok(value) = result.as_mut() {
        if let Some(access) = &options.access {
            value["access"] = json!(access);
        }
        shell.add_to(value);
        if let Some(note) = inherited {
            value["inherited"] = note.into();
        }
    }
    if background
        && let Ok(value) = result.as_mut()
        && let Some(note) = busy_agent_note(room, jobs, first_name, value)
    {
        append_warning(value, note);
    }
    if warning.is_empty() {
        return result;
    }
    match result {
        Ok(mut result) => {
            append_warning(&mut result, warning);
            Ok(result)
        }
        Err(error) => {
            if !options.mcp {
                eprintln!("Warning: {warning}");
            }
            Err(error)
        }
    }
}

/// The one door every detached call starts through (comms revamp C11): one job record under the
/// jobs lock, the unread lock in `submission`, and a detached `job-run` runner that executes the
/// attempts. `strict` makes the runner recheck quota as MCP does (`check_quota`).
#[allow(clippy::too_many_arguments)]
fn submit(
    room: &Room,
    jobs: &Jobs,
    attempts: &[Attempt],
    task: &str,
    mcp: bool,
    strict: bool,
    auto: bool,
    submission: Submission,
) -> Result<Value> {
    let first = attempts.first().context("no agent to call")?;
    let plan = json!({
        "attempts": attempts.iter().map(Attempt::to_json).collect::<Vec<_>>(),
        "mcp": mcp,
        "strict": strict,
        "auto": auto,
    });
    jobs.start_with(
        room,
        first.agent.name(),
        &first.config,
        task,
        plan,
        submission,
    )
}

/// The backlog worker's call through the door: a sync, unattended call (no ask card, no unread
/// lock) that returns the agent and the turn the worker records, as its inline loop does.
#[cfg(target_os = "linux")]
pub fn worker_call(
    room: &Room,
    agent: &str,
    prompt: &str,
    access: Option<roomia_core::access::JobAccess>,
) -> Result<(String, Result<roomia_core::adapter::Turn>)> {
    let options = Options {
        access,
        background: Some(false),
        interactive: false,
        ..Default::default()
    };
    Ok(match call(room, agent, prompt, options) {
        Ok(result) => (
            result["agent"].as_str().unwrap_or(agent).to_owned(),
            Ok(roomia_core::adapter::Turn::from_job_result(&result)),
        ),
        Err(error) => (agent.to_owned(), Err(error)),
    })
}

/// The wait half of a sync call through the door: block until the job ends and return its
/// result as an inline call would, marking it read. A failed job is an error with the job's own
/// error text (no chair label in front), as the inline path returned it. Warnings the job added
/// while it ran (a role's token threshold on a failure) went to the runner's log; they are
/// printed here, where the inline adapter printed them, unless the call already showed them.
fn wait_submitted(jobs: &Jobs, started: &Value, shown: &[String]) -> Result<Value> {
    let id = started["id"].as_str().context("submitted job has no ID")?;
    let selector = format!("id {id}");
    let finished = jobs.wait_finish(&selector, None)?;
    if matches!(
        finished["status"].as_str(),
        Some("done" | "blocked" | "review")
    ) {
        return jobs.result(&selector);
    }
    let failure = jobs.peek_result_with_note(&selector, None)?;
    let late = failure["warnings"].as_array().into_iter().flatten();
    for warning in late.filter_map(Value::as_str) {
        if !shown.iter().any(|known| known == warning) {
            eprintln!("Warning: {warning}");
        }
    }
    jobs.mark_selected_seen(&selector)?;
    anyhow::bail!("{}", finished["error"].as_str().unwrap_or("failed"))
}

/// A standing decision applies only to an attended call that passed the ordinary gates.
fn settled(
    options: &Options<'_>,
    account: &str,
    kind: call_approval::Kind,
    dry: Option<&mut DryRun>,
) -> Result<bool> {
    match options.approvals.policy(account, kind) {
        None => Ok(false),
        Some(ApprovalTimeout::Allow) => Ok(true),
        Some(ApprovalTimeout::Deny) => {
            let error = anyhow::anyhow!(
                "The user's {} policy for {account} denies this call.",
                kind.name()
            );
            if let Some(dry) = dry {
                dry.refuse(&error);
                return Ok(true);
            }
            Err(error)
        }
    }
}

fn wait_for_approval(
    room: &Room,
    request: &call_approval::Request,
    options: &Options<'_>,
) -> Result<()> {
    let state = match options.approval_prompt {
        Some(prompt) => prompt(room, request)?,
        None => call_approval::wait(room.path(), request)?,
    };
    if let Some(refused) = call_approval::refusal(request, state, ApprovalTimeout::Deny) {
        if state == call_approval::State::Expired {
            anyhow::bail!(
                "{refused} For a new request, the user can run \
                 `roomia --room {} approvals answer ID approve` (or `deny`) in another terminal \
                 while it is pending. To decide automatically, use \
                 `roomia approvals policy {} {} allow` or `deny`.",
                crate::shell_quote(&room.path().to_string_lossy()),
                crate::shell_quote(&request.account),
                request.kind.name()
            );
        }
        return Err(refused.into());
    }
    Ok(())
}

/// The quota cap is checked before the ask level and stays a hard stop.
/// What [`approve_at_ask`] would do, for a dry run: the approval it would wait for, or the
/// refusal of an unattended call. Asks nothing.
fn dry_ask(
    dry: &mut DryRun,
    instance: &Instance,
    quota: &Quota,
    forecast: QuotaForecast,
    now: DateTime<Utc>,
    options: &Options<'_>,
) -> Result<()> {
    let Ok(Some(ask)) = quota.check_gate(forecast, now) else {
        return Ok(());
    };
    if options.interactive {
        if settled(
            options,
            instance.account_name(),
            call_approval::Kind::QuotaAsk,
            Some(dry),
        )? {
            return Ok(());
        }
        dry.asks.push(format!(
            "{} is at its quota ask level ({}): the call would wait up to {} s for approval in \
             the Roomia app",
            instance.name(),
            ask.details,
            call_approval::WAIT.num_seconds()
        ));
    } else {
        dry.refuse(&anyhow::anyhow!(
            "{}",
            call_approval::unattended(instance.name(), &ask.details)
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn approve_at_ask(
    room: &Room,
    instance: &Instance,
    quota: &Quota,
    forecast: QuotaForecast,
    now: DateTime<Utc>,
    task: &str,
    options: &Options<'_>,
) -> Result<bool> {
    let Ok(Some(ask)) = quota.check_gate(forecast, now) else {
        return Ok(false);
    };
    ensure!(
        options.interactive,
        "{}",
        call_approval::unattended(instance.name(), &ask.details)
    );
    if settled(
        options,
        instance.account_name(),
        call_approval::Kind::QuotaAsk,
        None,
    )? {
        return Ok(true);
    }
    let request = call_approval::file(
        room.path(),
        call_approval::New {
            kind: call_approval::Kind::QuotaAsk,
            agent: instance.name(),
            account: instance.account_name(),
            detail: ask.details.clone(),
            percent: ask.percent,
            role: None,
            reason: None,
            task,
        },
    )?;
    if !options.mcp {
        eprintln!(
            "{} is at its quota ask level ({}). Waiting up to {} s for approval. {}",
            instance.name(),
            ask.details,
            call_approval::WAIT.num_seconds(),
            answer_hint(room, &request)
        );
    }
    wait_for_approval(room, &request, options)?;
    Ok(true)
}

/// Where the user answers a filed request, printed while its call waits. The command names the
/// room, because a room without jobs yet is not in the registry `roomia approvals` reads.
fn answer_hint(room: &Room, request: &call_approval::Request) -> String {
    format!(
        "The user answers in the Roomia app, or in another terminal with `roomia --room {} \
         approvals answer {id} approve` (or `deny`).",
        crate::shell_quote(&room.path().to_string_lossy()),
        id = request.id
    )
}

struct ReasonedCard<'a> {
    kind: call_approval::Kind,
    detail: String,
    role: Option<&'a str>,
    raw_reason: Option<&'a str>,
    missing_reason: String,
    unattended: String,
    dry_ask: String,
    waiting_note: String,
}

/// Asks the user about a call's reasoned override (`role_reason`, `effort_reason`, `caps_reason`,
/// `conversation_reason`): the card is filed and waited for, and a denial refuses the call.
#[allow(clippy::too_many_arguments)]
fn approve_reasoned_card(
    room: &Room,
    agent: &str,
    account: &str,
    task: &str,
    options: &Options<'_>,
    dry: Option<&mut DryRun>,
    card: ReasonedCard<'_>,
) -> Result<()> {
    let reason = card.raw_reason.and_then(clean_model_reason);
    if let Some(dry) = dry {
        if options.interactive && reason.is_none() {
            dry.refuse(&anyhow::anyhow!("{}", card.missing_reason));
        } else if options.interactive {
            if !settled(options, account, card.kind, Some(dry))? {
                dry.asks.push(card.dry_ask);
            }
        } else {
            dry.refuse(&anyhow::anyhow!("{}", card.unattended));
        }
        return Ok(());
    }
    if !options.interactive {
        anyhow::bail!("{}", card.unattended);
    }
    let Some(reason) = reason else {
        anyhow::bail!("{}", card.missing_reason);
    };
    if settled(options, account, card.kind, None)? {
        return Ok(());
    }
    let request = call_approval::file(
        room.path(),
        call_approval::New {
            kind: card.kind,
            agent,
            account,
            detail: card.detail,
            percent: None,
            role: card.role,
            reason: Some(&reason),
            task,
        },
    )?;
    if !options.mcp {
        eprintln!("{} {}", card.waiting_note, answer_hint(room, &request));
    }
    wait_for_approval(room, &request, options)
}

/// A role above the ceiling needs a reason and a decision.
#[allow(clippy::too_many_arguments)]
fn approve_role(
    room: &Room,
    instance: &Instance,
    role: roles::Role,
    ceiling: roles::Role,
    task: &str,
    options: &Options<'_>,
    dry: Option<&mut DryRun>,
) -> Result<()> {
    let agent = instance.name();
    let detail = format!("above {agent}'s highest role, {ceiling}");
    let wait_secs = call_approval::WAIT.num_seconds();
    approve_reasoned_card(
        room,
        instance.name(),
        instance.account_name(),
        task,
        options,
        dry,
        ReasonedCard {
            kind: call_approval::Kind::Role,
            role: Some(role.name()),
            raw_reason: options.role_reason.as_deref(),
            missing_reason: format!(
                "{agent} asks for role {role}, above its highest role {ceiling}. Add a role_reason with one or two lines explaining why this role is needed."
            ),
            unattended: format!(
                "{agent}: role {role} is {detail}. Not started: approval is asked in the Roomia app only \
                 while a leader's call waits for it."
            ),
            dry_ask: format!(
                "{agent}: role {role} is {detail}; the call would wait up to {wait_secs} s for approval in the \
                 Roomia app"
            ),
            waiting_note: format!(
                "{agent} asks for role {role}, above its highest role {ceiling}. Waiting up to {wait_secs} s for \
                 approval."
            ),
            detail,
        },
    )
}
/// An effort above the account default needs a reason and a decision.
/// by itself: the leader decides.
fn approve_effort(
    room: &Room,
    instance: &Instance,
    above: &EffortAbove,
    task: &str,
    options: &Options<'_>,
    dry: Option<&mut DryRun>,
) -> Result<()> {
    let agent = instance.name();
    let EffortAbove { default, requested } = above;
    let wait_secs = call_approval::WAIT.num_seconds();
    approve_reasoned_card(
        room,
        instance.name(),
        instance.account_name(),
        task,
        options,
        dry,
        ReasonedCard {
            kind: call_approval::Kind::Effort,
            detail: above.detail(),
            role: None,
            raw_reason: options.effort_reason.as_deref(),
            missing_reason: format!(
                "{agent} asks for effort {requested}, above its default effort {default}. Add an effort_reason with one or two lines explaining why this effort is needed."
            ),
            unattended: format!(
                "{agent}: effort {requested} is above its default effort {default}. Not started: approval \
                 is asked in the Roomia app only while a leader's call waits for it."
            ),
            dry_ask: format!(
                "{agent}: effort {requested} is above its default effort {default}; the call would \
                 wait up to {wait_secs} s for approval in the Roomia app"
            ),
            waiting_note: format!(
                "{agent} asks for effort {requested}, above its default effort {default}. Waiting up to \
                 {wait_secs} s for approval."
            ),
        },
    )
}

/// A longer timeout needs a reason and a decision.
fn approve_caps(
    room: &Room,
    instance: &Instance,
    above: &CapsAbove,
    task: &str,
    options: &Options<'_>,
    dry: Option<&mut DryRun>,
) -> Result<()> {
    let agent = instance.name();
    let role = &above.role;
    let requested = above.requested_text();
    let limit = above.limit_text();
    let wait_secs = call_approval::WAIT.num_seconds();
    approve_reasoned_card(
        room,
        instance.name(),
        instance.account_name(),
        task,
        options,
        dry,
        ReasonedCard {
            kind: call_approval::Kind::Caps,
            detail: above.detail(),
            role: Some(role),
            raw_reason: options.caps_reason.as_deref(),
            missing_reason: format!(
                "{agent} asks for timeout {requested}, above the {role} role's default time limit {limit}. Add a caps_reason with one or two lines explaining why this time limit is needed."
            ),
            unattended: format!(
                "{agent}: timeout {requested} is above the {role} role's default time limit {limit}. Not started: approval \
                 is asked in the Roomia app only while a leader's call waits for it."
            ),
            dry_ask: format!(
                "{agent}: timeout {requested} is above the {role} role's default time limit {limit}; the call would \
                 wait up to {wait_secs} s for approval in the Roomia app"
            ),
            waiting_note: format!(
                "{agent} asks for timeout {requested}, above the {role} role's default time limit {limit}. Waiting up to \
                 {wait_secs} s for approval."
            ),
        },
    )
}

/// Refusal leaves the conversation open at its limit.
fn approve_conversation_limit(
    room: &Room,
    limited: &jobs::LimitedConversation,
    task: &str,
    options: &Options<'_>,
) -> Result<()> {
    let agent = limited.agent.as_str();
    let limit = limited.conversation.limit;
    let turn = limited.conversation.round_trips + 1;
    let wait_secs = call_approval::WAIT.num_seconds();
    approve_reasoned_card(
        room,
        agent,
        &limited.account,
        task,
        options,
        None,
        ReasonedCard {
            kind: call_approval::Kind::ConversationLimit,
            detail: format!("turn {turn}, limit {limit} round trips"),
            role: None,
            raw_reason: options.conversation_reason.as_deref(),
            missing_reason: format!(
                "{agent} asks for turn {turn}, past its conversation limit of {limit} round trips. Add a conversation_reason with one or two lines explaining why another round trip is needed."
            ),
            unattended: format!(
                "{agent}: turn {turn} is past its conversation limit of {limit} round trips. Not started: approval \
                 is asked in the Roomia app only while a leader's call waits for it."
            ),
            dry_ask: format!(
                "{agent}: turn {turn} is past its conversation limit of {limit} round trips; the call would \
                 wait up to {wait_secs} s for approval in the Roomia app"
            ),
            waiting_note: format!(
                "{agent} asks for turn {turn}, past its conversation limit of {limit} round trips. Waiting up to \
                 {wait_secs} s for approval."
            ),
        },
    )
}

/// A model or lower effort override in Ask mode needs a decision.
#[allow(clippy::too_many_arguments)]
fn approve_call_default(
    room: &Room,
    instance: &Instance,
    diff: &CallDefaultDiff,
    model_reason: &str,
    task: &str,
    options: &Options<'_>,
    mut dry: Option<&mut DryRun>,
) -> Result<()> {
    if !options.interactive {
        return Ok(());
    }
    let detail = diff.detail();
    let wait = options.call_default_wait.unwrap_or(call_approval::WAIT);
    if settled(
        options,
        instance.account_name(),
        call_approval::Kind::CallDefault,
        dry.as_deref_mut(),
    )? {
        return Ok(());
    }
    let unanswered = "refused if unanswered";
    if let Some(dry) = dry {
        dry.asks.push(format!(
            "{} overrides {}'s call_defaults ({detail}): the call would open an approval card \
             for up to {} s ({unanswered})",
            instance.name(),
            instance.account_name(),
            wait.num_seconds()
        ));
        return Ok(());
    }
    let request = call_approval::file_with_wait(
        room.path(),
        call_approval::New {
            kind: call_approval::Kind::CallDefault,
            agent: instance.name(),
            account: instance.account_name(),
            detail: detail.clone(),
            percent: None,
            role: None,
            reason: Some(model_reason),
            task,
        },
        wait,
    )?;
    if !options.mcp {
        eprintln!(
            "{} overrides {}'s call_defaults ({detail}). Waiting up to {} s for approval \
             ({unanswered}). {}",
            instance.name(),
            instance.account_name(),
            wait.num_seconds(),
            answer_hint(room, &request)
        );
    }
    wait_for_approval(room, &request, options)
}

/// Whether the call would run in its own Git checkout: the room or call turns worktrees on and
/// the role writes the workspace beyond `deliverables/` (the same test as the adapter's).
fn uses_worktree(roles: &roles::Policy, policy: &RoomPolicy, config: &Config) -> bool {
    if config.read_only || !config.worktree.unwrap_or(policy.worktrees()) {
        return false;
    }
    let Some(capabilities) = config
        .role
        .as_deref()
        .and_then(|role| roles.capabilities(role).ok())
    else {
        return false;
    };
    match capabilities.scope() {
        roles::EditScope::Workspace => true,
        roles::EditScope::Deliverables => false,
        roles::EditScope::ReadOnly => capabilities.can.contains(&roles::Action::Commit),
    }
}

fn append_warning(result: &mut Value, warning: String) {
    result["warning"] = match result["warning"].as_str() {
        Some(existing) => format!("{existing}\n{warning}"),
        None => warning,
    }
    .into();
}

pub fn worktrees(room: &Room, clean: bool) -> Result<()> {
    if clean {
        // #232: build output of jobs that can no longer return, left by earlier versions.
        for release in workspace::build_cache::sweep(room)? {
            for (folder, bytes) in &release.deleted {
                let size = workspace::human_bytes(*bytes);
                println!(
                    "deleted build output  {}  {} ({size})",
                    release.id,
                    folder.display()
                );
            }
            if let Some(error) = &release.error {
                println!("could not delete build output  {}  {error}", release.id);
            }
        }
    }
    let leftovers = workspace::list_leftovers(room)?;
    if !RoomPolicy::load(room.path())?.worktrees() {
        println!("Worktrees are off for this room ([workspace] worktrees = false).");
    }
    if let Ok(estimate) = workspace::checkout_estimate(room) {
        println!("{}", estimate.summary());
    }
    if leftovers.is_empty() {
        println!("No leftover worktrees.");
    }
    for leftover in leftovers {
        let state = match &leftover.state {
            LeftoverState::Merged => "merged",
            LeftoverState::Unsaved => "unsaved",
            LeftoverState::Unmerged => "unmerged",
            LeftoverState::Unreadable(_) => "unreadable",
            LeftoverState::PinOnly => "pin only",
        };
        let orphan = if leftover.job_record {
            ""
        } else {
            ", orphaned"
        };
        let path = leftover.path.display();
        let id = &leftover.id;
        println!("{state}{orphan}  {id}  {path}");
        if let LeftoverState::Unreadable(reason) = &leftover.state {
            println!("  {reason}");
        }
        if clean && leftover.clean(room)? {
            println!("  removed {path}");
        }
    }
    Ok(())
}

pub fn remove_worktree(room: &Room, id: &str, yes: bool) -> Result<()> {
    let plan = workspace::Removal::plan(room, id)?;
    println!("Removing job {id} deletes:");
    let gone = "(already gone)".to_owned();
    let shown = |path: &Option<PathBuf>| {
        path.as_ref()
            .map_or_else(|| gone.clone(), |path| path.display().to_string())
    };
    println!("  checkout      {}", shown(&plan.checkout));
    println!("  private repo  {}", shown(&plan.private_git));
    println!(
        "  ref           {}",
        plan.base_ref.as_ref().unwrap_or(&gone)
    );
    let at_least = if plan.partial { "at least " } else { "" };
    let size = workspace::human_bytes(plan.bytes);
    println!("  size          {at_least}{size}");
    match &plan.unlanded {
        Ok(commits) if commits.is_empty() => {}
        Ok(commits) => {
            println!(
                "This checkout holds commits that never landed ({}); they will be lost:",
                commits.len()
            );
            for commit in commits {
                println!("  {commit}");
            }
        }
        Err(reason) => println!("Could not check for commits that never landed: {reason}"),
    }
    match plan.uncommitted {
        Some(0) => {}
        Some(count) => println!("Uncommitted files in the checkout, also lost: {count}"),
        None if plan.checkout.is_some() => {
            println!("Could not check the checkout for uncommitted files.")
        }
        None => {}
    }
    if !yes {
        print!("Delete? [y/N] ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        ensure!(
            matches!(line.trim(), "y" | "Y" | "yes"),
            "cancelled; nothing was deleted (--yes skips the question)"
        );
    }
    plan.remove(room)?;
    println!("Removed job {id}.");
    Ok(())
}

pub fn retry_merge(room: &Room, id: &str) -> Result<Value> {
    let jobs = Jobs::new(room);
    let (id, pending) = jobs.begin_merge_retry(room, id)?;
    let outcome = merge_queue::land(room, &jobs, &id, pending);
    crate::plan::advance(room, &id);
    Ok(json!({"id": id, "merge": outcome?}))
}

/// `roomia merge revert`: take back a landed job's own changes, or those of `--only`, through the
/// merge queue.
pub fn revert_job(
    room: &Room,
    by: jobs::Reviewer,
    id: &str,
    only: Option<&[usize]>,
) -> Result<Value> {
    let result = merge_queue::revert_job(room, by, id, only)?;
    if let Some(id) = result["id"].as_str() {
        crate::plan::advance(room, id);
    }
    Ok(result)
}

/// `merge_close` / `roomia merge close`: close a parked or blocked job as accepted, with a reason.
pub fn close_merge(room: &Room, id: &str, reason: &str) -> Result<Value> {
    Jobs::new(room)
        .close_merge(room, id, reason, false)?
        .context("the job was not closed")
}

/// `roomia job dismiss` on a parked or blocked job whose branch adds nothing: closes it as
/// accepted with the reason "no changes" first. Any other job is left as it is.
pub fn close_unchanged(room: &Room, jobs: &Jobs, id: &str) -> Result<bool> {
    Ok(jobs.close_merge(room, id, "no changes", true)?.is_some())
}

/// `merge_ack` / `roomia merge ack`: acknowledge a landing outside the merge queue.
/// With `fixed` (`--job`), the leader fixed that job by hand: it is closed as accepted.
pub fn acknowledge_outside(
    room: &Room,
    id: &str,
    note: &str,
    fixed: Option<&str>,
) -> Result<Value> {
    ensure!(!note.trim().is_empty(), "the acknowledgement needs a note");
    let jobs = Jobs::new(room);
    let id = jobs.resolve_job_id(id)?;
    let fixed = fixed
        .map(|fixed| {
            jobs.resolve_job_id(fixed)
                .with_context(|| format!("job {fixed} is unknown"))
        })
        .transpose()?;
    jobs.acknowledge_hand_fix(&id, note, fixed.as_deref())
}

pub fn approve_review(
    room: &Room,
    by: jobs::Reviewer,
    id: &str,
    receipt: &str,
    reason: &str,
    drop: &[usize],
) -> Result<Value> {
    let result = merge_queue::approve_review_by(room, by, id, receipt, reason, drop)?;
    if let Some(id) = result["id"].as_str() {
        crate::plan::advance(room, id);
    }
    Ok(result)
}

/// The send-back note with the line notes of `--line FILE:LINE NOTE`, given as pairs in `lines`.
/// Each file must be one the diff in review changes.
pub fn send_back_note(room: &Room, id: &str, note: &str, lines: &[String]) -> Result<String> {
    if lines.is_empty() {
        return Ok(note.into());
    }
    let notes = lines
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[line, note]| LineNote::parse(line, note))
        .collect::<Result<Vec<_>>>()?;
    let shown = Jobs::new(room).show_diff(room, id)?;
    ensure!(
        shown["waiting"] == true,
        "job {id} is not waiting for review"
    );
    let units = Jobs::new(room).review_units(
        room,
        &format!("id {}", shown["id"].as_str().unwrap_or_default()),
        shown["commit"].as_str().unwrap_or_default(),
    )?;
    for note in &notes {
        ensure!(
            units
                .iter()
                .any(|unit| unit.spans.iter().any(|span| span.path == note.path)),
            "the diff of job {id} does not change {}",
            note.path
        );
    }
    Ok(hunks::send_back_note(note, &notes))
}

pub fn send_back_review(room: &Room, id: &str, note: &str) -> Result<Value> {
    let result = roomia_core::adapter::send_back_for_review(room, id, note)?;
    if let Some(id) = result["id"].as_str() {
        crate::plan::advance(room, id);
    }
    Ok(result)
}

/// `job_salvage` / `roomia merge salvage` (comms C12): land what a job that died mid-work left
/// in its kept checkout, through the same merge queue as a finished job. To let the
/// agent finish instead, call it again with `continue` set to the job ID.
pub fn salvage(room: &Room, id: &str) -> Result<Value> {
    let jobs = Jobs::new(room);
    let (id, pending) = jobs.begin_salvage(room, id)?;
    let outcome = merge_queue::land(room, &jobs, &id, pending);
    crate::plan::advance(room, &id);
    Ok(json!({"id": id, "salvaged": true, "merge": outcome?}))
}

/// Runs the job, or the review decision its record holds, then lets its plan start the task
/// ordered after it, if the job landed.
pub fn run_job(room: &Room, id: &str) -> Result<()> {
    let result = match Jobs::new(room).review_work(id)? {
        Some(ReviewWork::Merge) => merge_queue::run_handed_off_approval(room, id),
        Some(ReviewWork::Revision(note)) => {
            roomia_core::adapter::run_handed_off_send_back(room, id, &note)
        }
        None => run_recorded(room, id),
    };
    crate::plan::advance(room, id);
    result
}

fn run_recorded(room: &Room, id: &str) -> Result<()> {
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
            plan["mcp"] == true || plan["strict"] == true,
            plan["auto"] == true,
            true,
            id,
        )
    })
}

/// Whether an auto call reads this adapter's quota before it starts, for the same stale-reading
/// and overrun warnings an explicit call gives. These readers only read local files; Copilot's
/// and OpenCode's refresh their reading, so auto routing leaves them to the dispatch check.
fn reads_quota_ahead(adapter: Agent) -> bool {
    matches!(
        adapter,
        Agent::Claude | Agent::Codex | Agent::Agy | Agent::Cursor | Agent::Devin
    )
}

/// Record that `agent` failed (`None` for a refusal by roomia's own cap, which may move to another
/// account) and drop the next attempts on any service that already failed, so the retry that
/// follows is on another service.
fn skip_failed_services(
    failed: &mut Vec<Agent>,
    agent: Option<Agent>,
    attempts: &mut std::iter::Peekable<impl Iterator<Item = Attempt>>,
) {
    if let Some(agent) = agent
        && !failed.contains(&agent)
    {
        failed.push(agent);
    }
    while attempts
        .next_if(|next| failed.contains(&next.agent))
        .is_some()
    {}
}

/// A job can wait for a chair longer than a quota reading stays usable. When a cap cannot be
/// verified, refresh the account as `roomia quota --refresh` does. An account already at its cap
/// is left alone. Returns whether a refresh ran so the caller re-reads the quota; the cap check
/// that follows still refuses a reading that stayed stale.
fn refresh_unverified_quota(
    room: &Room,
    settings: &Settings,
    instance: &Instance,
    quota: &Quota,
) -> bool {
    let now = Utc::now();
    if quota.check_reported_caps(Default::default(), now).is_err()
        || quota.check_caps(Default::default(), now).is_ok()
    {
        return false;
    }
    let workspace = room.workspace();
    let selected = std::slice::from_ref(instance);
    if let Err(error) = refresh_quotas(room.path(), &workspace, settings, selected) {
        eprintln!("warning: quota refresh failed: {error:#}");
    }
    for line in refresh_accounts(room.path(), &workspace, settings, selected, false, false) {
        eprintln!("quota refresh: {line}");
    }
    true
}

/// The runner's quota check just before an attempt starts, after any wait for a chair.
fn dispatch_quota(
    room: &Room,
    settings: &Settings,
    instance: &Instance,
    config: &Config,
    mcp: bool,
    auto: bool,
) -> Result<()> {
    let agent = instance.adapter();
    if mcp && auto && agent != Agent::Opencode {
        let budgets = Budgets::load(Some(room.path()));
        let read = || {
            instance
                .quota(room.path(), settings, &budgets)
                .for_model(config.model.as_deref())
        };
        let mut quota = read();
        if refresh_unverified_quota(room, settings, instance, &quota) {
            quota = read();
        }
        quota.check_limits().and_then(|()| check_quota(&quota))
    } else if !auto {
        // A queued explicit job can wait while quota fills: recheck before it starts.
        let budgets = Budgets::load(Some(room.path()));
        let read = || {
            let mut quota = instance
                .quota_for_call(
                    room.path(),
                    settings,
                    &budgets,
                    roomia_core::view::Mode::Refresh,
                    config.model.as_deref(),
                )
                .for_model(config.model.as_deref());
            if ignores_limit(config) {
                quota.lift_limit();
            }
            quota
        };
        let mut quota = read();
        if !ignores_limit(config) && refresh_unverified_quota(room, settings, instance, &quota) {
            quota = read();
        }
        quota.check_limits().and_then(|()| {
            if mcp {
                check_quota(&quota)
            } else {
                quota.check_limited()
            }
        })
    } else {
        Ok(())
    }
}

fn execute(
    room: &Room,
    task: &str,
    attempts: Vec<Attempt>,
    mcp: bool,
    auto: bool,
    background: bool,
    id: &str,
) -> Result<Value> {
    let first_line = task.lines().next().unwrap_or_default();
    let settings = Settings::load(room.path())?;
    let policy = RoomPolicy::load(room.path())?;
    let mut failed = Vec::new();
    let first = attempts.first().map(|attempt| attempt.agent);
    let mut remaining = attempts
        .iter()
        .take_while(|attempt| !attempt.limit_only)
        .enumerate()
        .filter(|(index, attempt)| {
            *index == 0 || policy.account_failover || Some(attempt.agent) != first
        })
        .count();
    let mut failures = Vec::new();
    let mut limit_hit = false;
    let mut attempts = attempts.into_iter().peekable();
    while let Some(Attempt {
        agent,
        mut config,
        account_dir,
        model_warning,
        ..
    }) = attempts.next()
    {
        let instance = Instance::resolve(room, &settings, config.agent(agent.name()))?;
        let mut current = Config::default();
        instance.configure(&mut current);
        let legacy_plan = config.config_dir.is_none() && config.account.is_some();
        ensure!(
            instance.adapter() == agent
                && config.account == current.account
                && (legacy_plan || config.config_dir == current.config_dir)
                && account_dir
                    .as_ref()
                    .is_none_or(|dir| Some(dir) == current.account_dir(agent.name()).as_ref()),
            "agent {} changed since the job was queued; submit the job again",
            instance.name()
        );
        instance.configure(&mut config);
        let name = instance.name();
        if let Some(warning) = &model_warning {
            Jobs::new(room).append_warning(id, warning.clone())?;
        }
        if background {
            jobs::check_cancelled()?;
        }
        let chair = Jobs::new(room).attempt(id, agent.name(), &config)?;
        let available = dispatch_quota(room, &settings, &instance, &config, mcp, auto);
        let (result, retry_safe) = match available {
            Ok(()) => {
                instance.bind_login(&mut config)?;
                config.hidden_account_dirs.extend(settings.config_dirs());
                let adapter = agent.adapter(config.clone());
                let result = adapter.call(room, task);
                let retry_safe = result
                    .as_ref()
                    .is_err_and(|error| error.is::<LimitReached>())
                    || jobs::fallback_allowed();
                (result, retry_safe)
            }
            Err(error) => (Err(error), true),
        };
        let turn = match result {
            Ok(turn) => turn,
            Err(error) => {
                let limited = roomia_core::adapter::provider_refusal(&error).is_some();
                let reserved = error.is::<LimitReached>();
                limit_hit |= limited;
                let failure = format!("{name}: {error:#}");
                if limited || (mcp && auto) || background {
                    let outcome = if limited { "limit hit" } else { "failed" };
                    if retry_safe {
                        room.append_minutes(&format!("{name} {outcome}: {first_line}"), &failure)?;
                    } else {
                        let _ = room
                            .append_minutes(&format!("{name} {outcome}: {first_line}"), &failure);
                    }
                }
                if background {
                    jobs::check_cancelled()?;
                }
                if !retry_safe {
                    return Err(error);
                }
                if !reserved {
                    remaining = remaining.saturating_sub(1);
                }
                // Without failover, no retry moves to another account of any service that
                // failed. A refusal by roomia's own cap (`LimitReached`) never reached the
                // provider, so auto may still try another account of it.
                if !policy.account_failover {
                    skip_failed_services(&mut failed, (!reserved).then_some(agent), &mut attempts);
                }
                if attempts.peek().is_none() || !(limited || reserved || remaining > 0) {
                    if !auto {
                        return Err(error);
                    }
                    failures.push(name.to_owned());
                    return Err(error.context(failures.join("\n")));
                }
                Jobs::new(room).note_attempt_stop(id, &error);
                failures.push(failure);
                continue;
            }
        };
        if mcp || background {
            let summary: String = turn.text.chars().take(200).collect();
            room.append_minutes(&format!("{name} did: {first_line}"), &summary)?;
        }
        let mut result = turn.result(agent.name(), &config);
        if let Some(warning) = model_warning {
            append_warning(&mut result, warning);
        }
        result["id"] = id.into();
        result["chair"] = chair.into();
        result["label"] = jobs::Status::Done.label(chair).into();
        if limit_hit {
            result["limit_hit"] = true.into();
        }
        return Ok(result);
    }
    anyhow::bail!("no job attempts")
}

/// The refusal text: names the models the Free plan accepts and points at the agent manual.
fn model_refusal(account: &str, adapter: &str, model: &str, plan: &str) -> String {
    let why = roomia_core::agent_limits::model_lock(adapter, plan, model)
        .map(|limit| format!(" {}", limit.reason))
        .unwrap_or_default();
    let free = roomia_core::plans::free_models(adapter);
    let accepted = match adapter {
        "copilot" => " Retry with model: auto and omit effort.".to_owned(),
        _ if !free.is_empty() => format!(
            " Accepted on the Free plan: {}. Retry with model: {}.",
            free.join(", "),
            free[0]
        ),
        _ => String::new(),
    };
    format!(
        "{account}: model {model} is not available on its Free plan. Pick another model or an \
         agent whose plan includes it; no job was started.{why}{accepted} Read the manual first: \
         agent_manual for {adapter}."
    )
}

/// A role that `agent_limits` locks for the agent (above its highest one, or the fallback role
/// when the senior role is disabled) cannot work, so it is refused
/// before any approval or spend; the reason is the table's.
fn refuse_locked_role(adapter: &str, grant: &roles::Grant) -> Result<()> {
    if let Some(reason) = roomia_core::contract::role_refusal(adapter, grant.role) {
        anyhow::bail!("{reason} No job was started.");
    }
    Ok(())
}

/// Refuses a model the account's plan cannot use, before a chair or a worktree is taken. The
/// rule is `plans::refused_on_plan`: a model the research does not list goes through.
fn refuse_model_above_plan(
    settings: Option<&SettingsFile>,
    instance: &Instance,
    model: Option<&str>,
) -> Result<()> {
    let (Some(settings), Some(model)) = (settings, model) else {
        return Ok(());
    };
    let account = instance.account_name();
    let adapter = instance.adapter().name();
    let plan = roomia_core::plans::plan_label_in(settings, account, Some(adapter));
    if let Some(plan) =
        plan.filter(|plan| roomia_core::plans::refused_on_plan(plan, adapter, model))
    {
        anyhow::bail!(model_refusal(account, adapter, model, &plan));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_an_unknown_job_by_hand_is_refused_before_anything_changes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(temp.path())?;
        let error = acknowledge_outside(&room, "abcde", "fixed", Some("abcde")).unwrap_err();
        assert!(!format!("{error:#}").is_empty());
        let error = acknowledge_outside(&room, "abcde", "  ", Some("abcde")).unwrap_err();
        assert!(error.to_string().contains("needs a note"));
        assert!(!room.path().join("jobs").exists() || Jobs::new(&room).overview()?.is_empty());
        Ok(())
    }

    #[test]
    fn a_locked_role_above_the_ceiling_is_refused_with_the_table_reason() {
        let above = roles::Grant {
            role: roles::Role::Operator,
            above: Some(roles::Role::Viewer),
        };
        let error = refuse_locked_role("local", &above).unwrap_err().to_string();
        assert!(error.contains("no tools") && error.contains("agent_manual for local"));
        assert!(refuse_locked_role("codex", &above).is_ok());
        assert!(refuse_locked_role("agy", &above).is_ok());
        let inside = roles::Grant {
            role: roles::Role::Viewer,
            above: None,
        };
        assert!(refuse_locked_role("local", &inside).is_ok());
    }

    #[test]
    fn a_fallback_role_locked_for_devin_is_refused_up_front() {
        let locked = roles::Role::ALL
            .into_iter()
            .find(|role| roomia_core::contract::role_refusal("devin", *role).is_some())
            .expect("devin locks a role");
        let grant = roles::Grant {
            role: locked,
            above: None,
        };
        let error = refuse_locked_role("devin", &grant).unwrap_err().to_string();
        assert!(error.contains("No job was started."));
    }
    use roomia_core::call_policy::{
        Notes, OnMaxContext, PromptOptions, SessionOptions, parse_duration,
    };
    use std::fs;

    #[test]
    fn model_refusal_names_free_models_and_the_manual() {
        assert!(roomia_core::plans::refused_on_plan(
            "Free",
            "devin",
            "swe-2-flash-high"
        ));
        let text = model_refusal("devin", "devin", "swe-2-flash-high", "Free");
        assert!(text.contains("Accepted on the Free plan: swe-2-flash, swe-2-flash-medium."));
        assert!(text.contains("Read the manual first: agent_manual for devin."));
        assert!(text.contains("Retry with model: swe-2-flash."));
        assert!(model_refusal("copilot", "copilot", "gpt", "Free").contains("model: auto"));
        let other = model_refusal("claude", "claude", "x", "Free");
        assert!(!other.contains("Accepted on the Free plan"));
        assert!(other.contains("agent_manual for claude."));
    }

    #[test]
    fn review_work_on_an_editing_role_points_to_the_lighter_role() {
        use roomia_core::roles::EditScope::{Deliverables, Workspace};
        assert!(is_review_work(
            "Critique the plan in docs/plan.md",
            None,
            &[]
        ));
        assert!(is_review_work("Look over the diff", Some("review"), &[]));
        assert!(!is_review_work("Review the bug and fix it", None, &[]));
        assert!(!is_review_work("Add a flag to the CLI", None, &[]));
        // An edit task or a call with paths gets no warning; a review task does.
        assert!(!is_review_work(
            "Review the module and update its docs",
            None,
            &[]
        ));
        assert!(!is_review_work(
            "Audit the parser",
            None,
            &["src".to_owned()]
        ));
        assert!(is_review_work("Audit the parser", None, &[]));
        let allowed = || [("intern", Deliverables), ("junior", Workspace)].into_iter();
        let note = lighter_role_note("senior", Workspace, allowed()).unwrap();
        assert!(note.contains("role senior can edit"));
        assert!(note.contains("call it as intern"));
        assert_eq!(lighter_role_note("intern", Deliverables, allowed()), None);
        assert_eq!(
            lighter_role_note("senior", Workspace, [("junior", Workspace)].into_iter()),
            None
        );
    }

    #[test]
    fn review_work_is_not_pointed_at_a_role_the_adapter_contract_refuses() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path())?;
        let policy = roles::Policy::load(&room)?;
        for adapter in ["devin", "cursor"] {
            assert!(
                review_role_note(
                    &Settings::default(),
                    &policy,
                    adapter,
                    "senior",
                    "review",
                    Some("review"),
                    &[]
                )
                .is_none()
            );
        }
        Ok(())
    }

    #[test]
    fn an_estimate_past_the_role_wall_time_says_so() {
        let wall = Duration::from_secs(900);
        let note = estimate_message(20.0, "opencode", wall, Some(("intern", wall))).unwrap();
        assert!(note.contains("intern role's wall time of 15m"), "{note}");
        assert!(note.contains("20m"), "{note}");
        assert_eq!(
            estimate_message(10.0, "opencode", wall, Some(("intern", wall))),
            None
        );
        // A timeout the user set lower than the role's wall time keeps the plain wording.
        let low = Duration::from_secs(300);
        let note = estimate_message(20.0, "claude", low, Some(("intern", wall))).unwrap();
        assert!(note.contains("hard timeout of 300s"), "{note}");
    }

    fn attempt(agent: Agent, instance: Option<&str>) -> Attempt {
        Attempt {
            agent,
            config: Config {
                instance: instance.map(str::to_owned),
                ..Config::default()
            },
            account_dir: None,
            limit_only: false,
            model_warning: None,
        }
    }

    #[test]
    fn without_failover_a_retry_never_reaches_another_account_of_a_failed_service() {
        let mut attempts = [
            attempt(Agent::Claude, Some("claude2")),
            attempt(Agent::Codex, None),
            attempt(Agent::Claude, Some("claude3")),
            attempt(Agent::Codex, Some("codex2")),
            attempt(Agent::Agy, None),
        ]
        .into_iter()
        .peekable();
        let mut failed = Vec::new();
        let first = attempts.next().unwrap();
        skip_failed_services(&mut failed, Some(first.agent), &mut attempts);
        let second = attempts.next().unwrap();
        assert_eq!(second.agent, Agent::Codex);
        // The codex fallback fails too: neither claude3 nor codex2 is tried. Before, only the
        // first failed service was remembered and codex2 ran.
        skip_failed_services(&mut failed, Some(second.agent), &mut attempts);
        assert_eq!(
            attempts.next().map(|attempt| attempt.agent),
            Some(Agent::Agy)
        );
        assert_eq!(failed, [Agent::Claude, Agent::Codex]);
    }

    #[test]
    fn a_refusal_by_roomias_cap_may_move_to_another_account_but_not_back() {
        let mut attempts = [
            attempt(Agent::Codex, None),
            attempt(Agent::Claude, None),
            attempt(Agent::Claude, Some("claude2")),
            attempt(Agent::Codex, Some("codex2")),
        ]
        .into_iter()
        .peekable();
        let mut failed = Vec::new();
        // codex fails at the provider; claude is then refused by roomia's own cap.
        attempts.next();
        skip_failed_services(&mut failed, Some(Agent::Codex), &mut attempts);
        attempts.next();
        skip_failed_services(&mut failed, None, &mut attempts);
        let next = attempts.next().unwrap();
        assert_eq!(next.instance_name(), "claude2");
        // claude2 fails too: codex2 is still a retry on a failed service.
        skip_failed_services(&mut failed, Some(Agent::Claude), &mut attempts);
        assert!(attempts.next().is_none());
    }

    #[test]
    fn the_busy_note_looks_for_the_instance_not_the_adapter() {
        assert_eq!(
            attempt(Agent::Claude, Some("claude2")).instance_name(),
            "claude2"
        );
        assert_eq!(attempt(Agent::Claude, None).instance_name(), "claude");
    }

    #[test]
    fn auto_calls_read_every_local_quota_before_they_start() {
        for agent in [
            Agent::Claude,
            Agent::Codex,
            Agent::Agy,
            Agent::Cursor,
            Agent::Devin,
        ] {
            assert!(reads_quota_ahead(agent), "{agent:?}");
        }
        assert!(!reads_quota_ahead(Agent::Copilot));
        assert!(!reads_quota_ahead(Agent::Opencode));
    }

    #[test]
    fn a_busy_agent_note_names_the_idle_ones_and_stays_quiet_otherwise() {
        let idle = vec!["copilot".to_owned(), "local".to_owned()];
        let note = idle_agents_note("claude3", 1, &idle).unwrap();
        assert!(note.contains("claude3 already has 1 running") && note.contains("copilot, local"));
        assert_eq!(idle_agents_note("claude3", 0, &idle), None);
        assert_eq!(idle_agents_note("claude3", 1, &[]), None);
    }

    #[test]
    fn an_output_path_the_role_cannot_write_is_flagged_before_the_call() {
        use roomia_core::roles::EditScope::{Deliverables, ReadOnly, Workspace};
        let outside = "Review it and write to docs/review.md when done.";
        assert!(
            outside_deliverables("intern", Deliverables, outside)
                .unwrap()
                .contains("docs/review.md")
        );
        assert!(
            outside_deliverables("intern", ReadOnly, outside)
                .unwrap()
                .contains("read-only")
        );
        assert!(
            outside_deliverables("senior", ReadOnly, "Write to `.roomia/deliverables/a.md`.")
                .unwrap()
                .contains("read-only")
        );
        assert_eq!(outside_deliverables("junior", Workspace, outside), None);
        assert_eq!(
            outside_deliverables(
                "intern",
                Deliverables,
                "Write to `.roomia/deliverables/a.md`."
            ),
            None
        );
        assert_eq!(
            outside_deliverables("intern", Deliverables, "Read crates/a.rs."),
            None
        );
    }

    #[test]
    fn only_small_role_caps_are_announced_before_the_call() {
        let note = small_cap_note("intern", 120_000, false).unwrap();
        assert!(note.contains("intern") && note.contains("120000"));
        assert_eq!(
            small_cap_note("intern", 120_000, true)
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert_eq!(small_cap_note("senior", 3_000_000, false), None);
    }

    #[test]
    fn call_effort_overrides_agent_default_and_survives_the_job_plan() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path())?;
        fs::write(
            dir.path().join("routing.toml"),
            "[codex]\nargs = ['--search']\neffort = 'medium'\nnotes = 'none'\nreply_lines = 0",
        )?;
        let settings = Settings::load(dir.path())?;
        let policy = RoomPolicy::default();
        let options = Options::default();
        let empty_defaults = std::collections::BTreeMap::new();
        let (defaults, _) = config("agy", "agy", &options, &settings, &policy, &empty_defaults);
        assert_eq!(defaults.effort, None);
        let (agent, _) = config(
            "codex",
            "codex",
            &options,
            &settings,
            &policy,
            &empty_defaults,
        );
        assert_eq!(agent.effort, Some(Effort::Medium));
        let choices = Choices::load(&Instance::resolve(&room, &settings, "codex")?, &settings);
        let mut config = agent;
        config.effort = Some(choices.effort("codex", None, "senior", Effort::Max, "max")?);
        let attempt = Attempt {
            account_dir: None,
            agent: Agent::Codex,
            config,
            limit_only: false,
            model_warning: None,
        };
        let decoded = Attempt::from_json(&attempt.to_json())?;
        assert_eq!(decoded.config.args, ["--search"]);
        assert_eq!(decoded.config.effort, Some(Effort::Max));
        assert_eq!(
            decoded.config.prompt,
            PromptOptions {
                notes: Notes::None,
                reply_lines: 0,
                report: true,
            }
        );
        // `report: false` / `--no-report` survives the job file of a background call.
        let no_report = Options {
            no_report: true,
            ..Options::default()
        };
        let (config, _) = super::config(
            "codex",
            "codex",
            &no_report,
            &settings,
            &policy,
            &empty_defaults,
        );
        assert!(!config.prompt.report);
        let attempt = Attempt {
            account_dir: None,
            agent: Agent::Codex,
            config,
            limit_only: false,
            model_warning: None,
        };
        assert!(!Attempt::from_json(&attempt.to_json())?.config.prompt.report);
        Ok(())
    }

    #[test]
    fn resolves_session_settings_and_preserves_them_in_the_job_plan() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = RoomPolicy::load(dir.path())?;
        assert_eq!(room.sessions, SessionOptions::default());
        fs::write(
            dir.path().join("room.toml"),
            "[calls]\nsession = 'continue'\nmax_context = 95000\non_max_context = 'compact'\n",
        )?;
        fs::write(
            dir.path().join("routing.toml"),
            "[codex]\nsession = 'fresh'\nmax_context = 0\non_max_context = 'fresh_summary'\n[claude]\nmax_context = 125000\n",
        )?;
        let settings = Settings::load(dir.path())?;
        let room = RoomPolicy::load(dir.path())?;
        let options = Options::default();
        let empty_defaults = std::collections::BTreeMap::new();
        let session = |agent| {
            config(agent, agent, &options, &settings, &room, &empty_defaults)
                .0
                .sessions
        };
        assert_eq!(session("agy"), room.sessions);
        assert_eq!(
            session("claude"),
            SessionOptions {
                continuation: Continue::Latest(true),
                max_context: 125_000,
                on_max_context: OnMaxContext::Compact,
            }
        );
        assert_eq!(
            session("codex"),
            SessionOptions {
                continuation: Continue::Latest(false),
                max_context: 0,
                on_max_context: OnMaxContext::FreshSummary,
            }
        );
        let (config, _) = config(
            "codex",
            "codex",
            &Options {
                continuation: Some(Continue::Latest(true)),
                from_saved: Some("saved1".into()),
                ..Options::default()
            },
            &settings,
            &room,
            &empty_defaults,
        );
        let attempt = Attempt {
            account_dir: None,
            agent: Agent::Codex,
            config,
            limit_only: false,
            model_warning: None,
        };
        let restored = Attempt::from_json(&attempt.to_json())?;
        assert_eq!(
            restored.config.sessions.continuation,
            Continue::Latest(true)
        );
        assert_eq!(restored.config.sessions, attempt.config.sessions);
        // A background job keeps where its checkout starts (C13).
        assert_eq!(restored.config.from_saved.as_deref(), Some("saved1"));
        Ok(())
    }

    #[test]
    fn resolves_limits_in_call_agent_room_default_order() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let empty_defaults = std::collections::BTreeMap::new();
        let config_for =
            |agent, model: Option<&str>, timeout, background| -> Result<(Config, Mode)> {
                Ok(config(
                    agent,
                    agent,
                    &Options {
                        model: model.map(str::to_owned),
                        timeout,
                        background,
                        ..Options::default()
                    },
                    &Settings::load(dir.path())?,
                    &RoomPolicy::load(dir.path())?,
                    &empty_defaults,
                ))
            };
        let (defaults, mode) = config_for("codex", None, None, None)?;
        assert_eq!(defaults.timeout, parse_duration("10m")?);
        assert_eq!(defaults.hard_timeout, parse_duration("60m")?);
        assert_eq!(mode, Mode::Sync);
        fs::write(
            dir.path().join("room.toml"),
            "[calls]\nmode = 'auto'\ntimeout = '30m'\nhard_timeout = '90m'\nnotes = 'brief'\nreply_lines = 3\n",
        )?;
        fs::write(
            dir.path().join("routing.toml"),
            r#"
[codex]
model = "gpt-6.2-sol"
timeout = "40m"
hard_timeout = "3h"
mode = "background"
[local]
timeout = "20h"
hard_timeout = "21h"
reply_lines = 6
"#,
        )?;
        let (room, mode) = config_for("agy", None, None, None)?;
        assert_eq!(room.timeout, parse_duration("30m")?);
        assert_eq!(room.hard_timeout, parse_duration("90m")?);
        assert_eq!(
            room.prompt,
            PromptOptions {
                notes: Notes::Brief,
                reply_lines: 3,
                report: true,
            }
        );
        assert_eq!(mode, Mode::Auto);
        let (agent, mode) = config_for("codex", None, None, None)?;
        assert_eq!(agent.timeout, parse_duration("40m")?);
        assert_eq!(agent.hard_timeout, parse_duration("3h")?);
        assert_eq!(mode, Mode::Background);
        let (override_model, override_mode) = config_for("codex", Some("other"), None, None)?;
        assert_eq!(override_model.model.as_deref(), Some("other"));
        assert_eq!(override_model.timeout, agent.timeout);
        assert_eq!(override_mode, mode);
        let (local, _) = config_for("local", None, None, None)?;
        assert_eq!(local.timeout, parse_duration("20h")?);
        assert_eq!(local.hard_timeout, parse_duration("21h")?);
        assert_eq!(
            local.prompt,
            PromptOptions {
                notes: Notes::Brief,
                reply_lines: 6,
                report: true,
            }
        );
        let timeout = parse_duration("90s")?;
        let (explicit, mode) = config_for("codex", None, Some(timeout), Some(false))?;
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

    #[test]
    fn mcp_calls_run_in_the_background_unless_a_mode_is_set() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let empty_defaults = std::collections::BTreeMap::new();
        let mode_for = |options: &Options<'_>| -> Result<Mode> {
            let (_, mode) = config(
                "codex",
                "codex",
                options,
                &Settings::load(dir.path())?,
                &RoomPolicy::load(dir.path())?,
                &empty_defaults,
            );
            Ok(mode)
        };
        // call_agent and job_continue (which forwards to it) omit background: background.
        let mcp = Options {
            mcp: true,
            ..Options::default()
        };
        assert_eq!(mode_for(&mcp)?, Mode::Background);
        let continued = Options {
            mcp: true,
            continuation: Some(Continue::Job("abc123".into())),
            ..Options::default()
        };
        assert_eq!(mode_for(&continued)?, Mode::Background);
        // background: false stays the opt-in foreground wait.
        let foreground = Options {
            mcp: true,
            background: Some(false),
            ..Options::default()
        };
        assert_eq!(mode_for(&foreground)?, Mode::Sync);
        // The plain CLI keeps its sync default.
        assert_eq!(mode_for(&Options::default())?, Mode::Sync);
        // An explicit calls.mode wins over the MCP default, room-wide and per agent.
        fs::write(dir.path().join("room.toml"), "[calls]\nmode = 'sync'\n")?;
        assert_eq!(mode_for(&mcp)?, Mode::Sync);
        fs::write(dir.path().join("room.toml"), "")?;
        fs::write(dir.path().join("routing.toml"), "[codex]\nmode = 'auto'\n")?;
        assert_eq!(mode_for(&mcp)?, Mode::Auto);
        Ok(())
    }

    #[test]
    fn call_default_approval_refuses_on_timeout_and_on_deny() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path().join("room"))?;
        let settings = Settings::load(room.path())?;
        let instance = Instance::resolve(&room, &settings, "codex")?;
        let default = roomia_core::settings::CallDefault {
            model: Some("sonnet".into()),
            effort: None,
            models: Vec::new(),
            approved_models: Vec::new(),
        };
        // Refusal without model_reason.
        let err = roomia_core::call_policy::check_call_default(
            instance.account_name(),
            Some(&default),
            Some("opus"),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "codex defaults to sonnet in call_defaults. To call opus, add a model_reason with one or two lines explaining why this model is needed."
        );
        // A reason opens the card. Silence refuses the call.
        let diff = roomia_core::call_policy::check_call_default(
            instance.account_name(),
            Some(&default),
            Some("opus"),
            None,
            Some("Needs deeper reasoning"),
        )?
        .unwrap();
        let short_options = Options {
            interactive: true,
            call_default_wait: Some(chrono::TimeDelta::milliseconds(80)),
            ..Options::default()
        };
        let unanswered = approve_call_default(
            &room,
            &instance,
            &diff,
            "Needs deeper reasoning",
            "Design the scheduler",
            &short_options,
            None,
        )
        .unwrap_err();
        assert!(unanswered.to_string().contains("roomia approvals policy"));
        assert!(unanswered.to_string().contains("approvals answer"));
        // Explicit deny cancels the call.
        let room_path = room.path().to_owned();
        let denier = std::thread::spawn(move || {
            for _ in 0..200 {
                let pending = call_approval::pending(&room_path, Utc::now());
                if let Some(req) = pending
                    .into_iter()
                    .find(|req| req.kind == call_approval::Kind::CallDefault)
                {
                    let _ = call_approval::answer(
                        &room_path,
                        &req.id,
                        call_approval::Answer::Deny,
                        "test",
                    );
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let deny_options = Options {
            interactive: true,
            call_default_wait: Some(chrono::TimeDelta::seconds(5)),
            ..Options::default()
        };
        let denied = approve_call_default(
            &room,
            &instance,
            &diff,
            "Needs deeper reasoning",
            "Design the scheduler",
            &deny_options,
            None,
        )
        .unwrap_err();
        denier.join().unwrap();
        assert!(format!("{denied:#}").contains("DENIED"), "{denied:#}");
        // Only-effort default compares only effort.
        let only_effort = roomia_core::settings::CallDefault {
            model: None,
            effort: Some("high".into()),
            models: Vec::new(),
            approved_models: Vec::new(),
        };
        assert!(
            roomia_core::call_policy::check_call_default(
                "codex",
                Some(&only_effort),
                Some("opus"),
                Some("high"),
                None,
            )?
            .is_none()
        );
        assert!(
            roomia_core::call_policy::check_call_default(
                "codex",
                Some(&only_effort),
                Some("opus"),
                Some("low"),
                None,
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn an_effort_above_the_default_is_refused_without_a_reason_and_never_asks_unattended()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path().join("room"))?;
        let settings = Settings::load(room.path())?;
        let instance = Instance::resolve(&room, &settings, "codex")?;
        let above = EffortAbove {
            default: "medium".into(),
            requested: "high".into(),
        };
        let missing = "codex asks for effort high, above its default effort medium. Add an effort_reason with one or two lines explaining why this effort is needed.";
        let options = |interactive: bool, reason: Option<&str>| Options {
            interactive,
            effort_reason: reason.map(str::to_owned),
            ..Options::default()
        };
        let reason = Some("The parser needs a long chain of checks.");
        let attended = options(true, None);
        let reasoned = options(true, reason);
        let unattended = options(false, reason);
        let approve = |options: &Options<'_>, dry: Option<&mut DryRun>| {
            approve_effort(
                &room,
                &instance,
                &above,
                "Design the scheduler",
                options,
                dry,
            )
        };

        // A real call without a reason is refused and no card is filed.
        let error = approve(&attended, None).unwrap_err();
        assert_eq!(error.to_string(), missing);
        // So is a call nobody waits on, reason or not.
        let error = approve(&unattended, None).unwrap_err();
        assert!(error.to_string().contains("Not started"), "{error}");
        assert!(call_approval::pending(room.path(), Utc::now()).is_empty());

        // A dry run lists the same refusals and, with a reason, the approval it would ask.
        let mut dry = DryRun::default();
        approve(&attended, Some(&mut dry))?;
        assert_eq!(dry.refusals, [missing]);
        let mut dry = DryRun::default();
        approve(&unattended, Some(&mut dry))?;
        assert!(
            dry.refusals[0].contains("Not started"),
            "{:?}",
            dry.refusals
        );
        let mut dry = DryRun::default();
        approve(&reasoned, Some(&mut dry))?;
        assert!(dry.refusals.is_empty(), "{:?}", dry.refusals);
        assert!(dry.asks[0].contains("up to 60 s"), "{:?}", dry.asks);
        assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
        Ok(())
    }

    #[test]
    fn a_timeout_above_the_role_limit_is_refused_without_a_reason_and_never_asks_unattended()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path().join("room"))?;
        let settings = Settings::load(room.path())?;
        let instance = Instance::resolve(&room, &settings, "codex")?;
        let above = CapsAbove {
            role: "intern".into(),
            limit: Duration::from_secs(900),
            requested: Duration::from_secs(1200),
        };
        let missing = "codex asks for timeout 20m, above the intern role's default time limit 15m. Add a caps_reason with one or two lines explaining why this time limit is needed.";
        let options = |interactive: bool, reason: Option<&str>| Options {
            interactive,
            caps_reason: reason.map(str::to_owned),
            ..Options::default()
        };
        let reason = Some("The log file is large and takes longer to inspect.");
        let attended = options(true, None);
        let reasoned = options(true, reason);
        let unattended = options(false, reason);
        let approve = |options: &Options<'_>, dry: Option<&mut DryRun>| {
            approve_caps(
                &room,
                &instance,
                &above,
                "Inspect the state log",
                options,
                dry,
            )
        };

        // A real call without a reason is refused and no card is filed.
        let error = approve(&attended, None).unwrap_err();
        assert_eq!(error.to_string(), missing);
        // So is a call nobody waits on, reason or not.
        let error = approve(&unattended, None).unwrap_err();
        assert!(error.to_string().contains("Not started"), "{error}");
        assert!(call_approval::pending(room.path(), Utc::now()).is_empty());

        // A dry run lists the same refusals and, with a reason, the approval it would ask.
        let mut dry = DryRun::default();
        approve(&attended, Some(&mut dry))?;
        assert_eq!(dry.refusals, [missing]);
        let mut dry = DryRun::default();
        approve(&unattended, Some(&mut dry))?;
        assert!(
            dry.refusals[0].contains("Not started"),
            "{:?}",
            dry.refusals
        );
        let mut dry = DryRun::default();
        approve(&reasoned, Some(&mut dry))?;
        assert!(dry.refusals.is_empty(), "{:?}", dry.refusals);
        assert!(dry.asks[0].contains("up to 60 s"), "{:?}", dry.asks);
        assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
        Ok(())
    }

    fn shell_call(role: Option<&str>, expected: &[&str], free: Option<&str>) -> Options<'static> {
        Options {
            role: role.map(str::to_owned),
            expected_shell: expected.iter().map(|item| (*item).to_owned()).collect(),
            shell_free: free.map(str::to_owned),
            shell_rule: true,
            ..Options::default()
        }
    }

    /// No agent is senior by default, so these tests raise the ceiling in routing.toml.
    fn senior_settings(dir: &std::path::Path) -> Result<Settings> {
        Settings::parse_at(
            "[codex]\nrole = 'senior'\n[claude]\nrole = 'senior'\n[cursor]\nrole = 'senior'\n[devin]\nrole = 'senior'\n",
            dir,
        )
    }

    #[test]
    fn a_senior_call_without_expected_shell_runs_as_junior_and_says_so() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path())?;
        let settings = senior_settings(dir.path())?;
        let mut roles = roles::Policy::load(&room)?;
        // An untrusted folder ignores a ceiling above the built-in one.
        roles.trusted = true;
        if !roles.senior {
            return Ok(());
        }
        // Senior by name and senior as the agent's default both run as junior.
        for options in [
            shell_call(Some("senior"), &[], None),
            shell_call(None, &[], None),
        ] {
            let (note, role) = shell_role(&settings, &roles, &options, "claude", "claude");
            assert_eq!(role, Some("junior"));
            let reason = note.role_downgraded.as_deref().unwrap();
            assert!(reason.starts_with("Runs as junior"), "{reason}");
            assert_eq!(note.shell_undeclared, None);
            let mut response = json!({});
            note.add_to(&mut response);
            assert_eq!(response["role_downgraded"], reason);
        }
        // The dry run's role_check shows the same reason.
        let (note, _) = shell_role(
            &settings,
            &roles,
            &shell_call(None, &[], None),
            "codex",
            "codex",
        );
        let dry = DryRun {
            shell: note.clone(),
            ..DryRun::default()
        }
        .result(&[], Vec::new(), None, false, Vec::new());
        assert_eq!(dry["role_check"], note.role_downgraded.clone().unwrap());
        assert_eq!(dry["role_downgraded"], note.role_downgraded.unwrap());
        Ok(())
    }

    #[test]
    fn a_senior_call_with_a_list_or_shell_free_stays_senior() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path())?;
        let settings = senior_settings(dir.path())?;
        let mut roles = roles::Policy::load(&room)?;
        // An untrusted folder ignores a ceiling above the built-in one.
        roles.trusted = true;
        if !roles.senior {
            return Ok(());
        }
        let listed = shell_call(Some("senior"), &["cargo fmt*", "git log*"], None);
        assert_eq!(
            shell_role(&settings, &roles, &listed, "codex", "codex"),
            (ShellNote::default(), Some("senior"))
        );
        let free = shell_call(None, &[], Some("open investigation of a flaky test"));
        assert_eq!(
            shell_role(&settings, &roles, &free, "claude", "claude"),
            (ShellNote::default(), None)
        );
        // Intern and junior ignore the rule, and so do calls from plan dispatch or the garden.
        let junior = shell_call(Some("junior"), &[], None);
        assert_eq!(
            shell_role(&settings, &roles, &junior, "claude", "claude"),
            (ShellNote::default(), Some("junior"))
        );
        let dispatch = Options {
            role: Some("senior".into()),
            ..Options::default()
        };
        assert_eq!(
            shell_role(&settings, &roles, &dispatch, "claude", "claude"),
            (ShellNote::default(), Some("senior"))
        );
        Ok(())
    }

    #[test]
    fn a_senior_only_agent_is_not_downgraded_and_the_missing_list_is_noted() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path())?;
        let settings = senior_settings(dir.path())?;
        let mut roles = roles::Policy::load(&room)?;
        // An untrusted folder ignores a ceiling above the built-in one.
        roles.trusted = true;
        if !roles.senior {
            return Ok(());
        }
        let undeclared = shell_call(None, &[], None);
        for agent in ["cursor", "devin"] {
            let (note, role) = shell_role(&settings, &roles, &undeclared, agent, agent);
            assert_eq!(role, None, "{agent}");
            assert_eq!(note.role_downgraded, None, "{agent}");
            let undeclared = note.shell_undeclared.as_deref().unwrap();
            assert!(undeclared.contains("cannot run as junior"), "{undeclared}");
            let mut response = json!({});
            note.add_to(&mut response);
            assert_eq!(response["shell_undeclared"], undeclared);
            assert!(response.get("role_downgraded").is_none());
        }
        Ok(())
    }

    #[test]
    fn ignored_effort_is_distinct_from_a_bad_level_or_a_real_override() {
        for adapter in ["opencode", "devin", "cursor", "local", "copilot"] {
            assert!(ignores_effort(adapter, None, "high"), "{adapter}");
            assert!(!ignores_effort(adapter, None, "typo"));
        }
        assert!(ignores_effort("agy", Some("gemini-4-carbon-low"), "medium"));
        assert!(ignores_effort("copilot", Some("auto"), "high"));
        assert!(!ignores_effort("copilot", Some("gpt"), "high"));
        assert!(!ignores_effort("codex", None, "high"));
    }

    fn load_general_settings(dir: &tempfile::TempDir, text: &str) -> Result<SettingsFile> {
        let path = dir.path().join("settings.json");
        fs::write(&path, text)?;
        SettingsFile::load(&path)
    }

    fn test_call_context<'a>(
        room: &'a Room,
        settings: Settings,
        settings_file: SettingsFile,
    ) -> Result<CallContext<'a>> {
        Ok(CallContext {
            room,
            task: "Check model permissions",
            settings,
            settings_file: Some(settings_file),
            policy: RoomPolicy::load(room.path())?,
            roles: roles::Policy::load(room)?,
            jobs: Jobs::new(room),
            test_request: None,
            detached: false,
            strict: false,
            auto: false,
            tier: Tier::Light,
        })
    }

    /// #338: a reading that went stale while the job was queued is refreshed before the cap
    /// applies, and a failed refresh still refuses.
    #[cfg(unix)]
    #[test]
    fn a_queued_job_refreshes_a_stale_reading_before_the_cap() {
        crate::with_test_home(
            "calls::tests::a_queued_job_refreshes_a_stale_reading_before_the_cap",
            |home| {
                use std::os::unix::fs::PermissionsExt;

                let config_root = home.join(".config/roomia");
                fs::create_dir_all(&config_root).unwrap();
                fs::write(
                    config_root.join("budgets.toml"),
                    "[codex]\nweekly_cap = 100\n",
                )
                .unwrap();
                let room = Room::init(home.join("room")).unwrap();
                let settings = Settings::load(room.path()).unwrap();
                let instance = Instance::resolve(&room, &settings, "codex").unwrap();
                let mut config = Config::default();
                instance.configure(&mut config);
                let reset = (Utc::now() + chrono::TimeDelta::days(2)).timestamp();
                roomia_core::quota::cache_codex_rates(
                    home,
                    None,
                    &json!({"secondary": {"used_percent": 20, "resets_at": reset}}),
                    Utc::now() - chrono::TimeDelta::minutes(45),
                )
                .unwrap();
                // The fixture's PATH is the test home.
                let codex = |script: String| {
                    let path = home.join("codex");
                    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
                };
                let check = || dispatch_quota(&room, &settings, &instance, &config, true, false);

                codex("exit 1".into());
                let error = check().unwrap_err().to_string();
                assert!(
                    error.contains("cannot verify cap 100") && error.contains("is stale"),
                    "{error}"
                );

                let reply = json!({"id": 2, "result": {"rateLimits": {
                    "secondary": {"usedPercent": 30, "resetsAt": reset},
                }}});
                codex(format!(
                    "read -r a; read -r b; read -r c\nprintf '%s\\n' '{reply}'"
                ));
                check().unwrap();
            },
        );
    }

    /// #353: dispatch_quota refreshes only on paths that check the reading, so CLI auto calls and
    /// limit-ignoring calls do not trigger a paid Claude quota refresh.
    #[cfg(unix)]
    #[test]
    fn dispatch_quota_skips_refresh_when_no_cap_is_checked() {
        crate::with_test_home(
            "calls::tests::dispatch_quota_skips_refresh_when_no_cap_is_checked",
            |home| {
                use std::os::unix::fs::PermissionsExt;

                let config_root = home.join(".config/roomia");
                fs::create_dir_all(&config_root).unwrap();
                fs::write(
                    config_root.join("budgets.toml"),
                    "[claude]\nweekly_cap = 100\n",
                )
                .unwrap();
                let room = Room::init(home.join("room")).unwrap();
                let settings = Settings::load(room.path()).unwrap();
                let instance = Instance::resolve(&room, &settings, "claude").unwrap();
                let mut config = Config::default();
                instance.configure(&mut config);
                let marker = home.join("claude-called");
                let claude = home.join("claude");
                fs::write(
                    &claude,
                    "#!/bin/sh\nprintf called > \"$HOME/claude-called\"\nexit 1\n",
                )
                .unwrap();
                fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();

                dispatch_quota(&room, &settings, &instance, &config, false, true).unwrap();
                assert!(!marker.exists(), "CLI auto call triggered a quota refresh");

                let mut ignored = config.clone();
                ignored.model_row = Some(roomia_core::adapter::ModelRow {
                    row: 1,
                    rows: 1,
                    all_unavailable: true,
                });
                assert!(
                    dispatch_quota(&room, &settings, &instance, &ignored, false, false).is_err()
                );
                assert!(
                    !marker.exists(),
                    "ignores_limit call triggered a quota refresh"
                );

                let error = dispatch_quota(&room, &settings, &instance, &config, true, true)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("cannot verify cap 100"), "{error}");
                assert!(marker.exists(), "MCP auto call did not trigger refresh");
            },
        );
    }

    #[test]
    fn model_permissions_refuse_blocked_model_and_blocked_effort() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = load_general_settings(
            &dir,
            r#"{
                "model_permissions": {
                    "accounts": {
                        "claude": {
                            "models": { "opus": "blocked", "sonnet": "direct" },
                            "efforts": { "max": "blocked" }
                        }
                    }
                }
            }"#,
        )?;
        let settings = file.settings();

        let err = check_model_permissions(settings, "claude", None, Some("opus"), None, None)
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("claude") && text.contains("opus"), "{text}");
        assert_eq!(text, "The model opus is blocked for claude.");

        let err =
            check_model_permissions(settings, "claude", None, Some("sonnet"), Some("max"), None)
                .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("claude") && text.contains("max"), "{text}");
        assert_eq!(text, "The effort max is blocked for claude.");
        Ok(())
    }

    #[test]
    fn model_permissions_direct_passes_without_reason_even_when_differing_from_default()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = load_general_settings(
            &dir,
            r#"{
                "call_defaults": {
                    "claude": { "model": "sonnet", "effort": "medium" }
                },
                "model_permissions": {
                    "accounts": {
                        "claude": {
                            "models": { "opus": "direct" },
                            "efforts": { "high": "direct" }
                        }
                    }
                }
            }"#,
        )?;
        let settings = file.settings();
        let default = settings.call_defaults.get("claude");
        assert!(
            check_model_permissions(
                settings,
                "claude",
                default,
                Some("opus"),
                Some("high"),
                None
            )?
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn model_permissions_ask_on_differing_model_requires_reason_and_returns_diff() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = load_general_settings(
            &dir,
            r#"{
                "call_defaults": {
                    "claude": { "model": "sonnet" }
                },
                "model_permissions": {
                    "accounts": {
                        "claude": {
                            "models": { "opus": "ask" }
                        }
                    }
                }
            }"#,
        )?;
        let settings = file.settings();
        let default = settings.call_defaults.get("claude");

        let err = check_model_permissions(settings, "claude", default, Some("opus"), None, None)
            .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "claude defaults to sonnet in call_defaults. To call opus, add a model_reason with one or two lines explaining why this model is needed."
        );

        let diff = check_model_permissions(
            settings,
            "claude",
            default,
            Some("opus"),
            None,
            Some("Needs deeper reasoning"),
        )?
        .unwrap();
        assert_eq!(
            diff,
            CallDefaultDiff {
                default_model: Some("sonnet".into()),
                requested_model: Some("opus".into()),
                default_effort: None,
                requested_effort: None,
            }
        );
        Ok(())
    }

    #[test]
    fn model_permissions_default_ask_passes_default_blocked_refuses_and_empty_passes() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let file = load_general_settings(
            &dir,
            r#"{
                "call_defaults": {
                    "claude": { "model": "sonnet" },
                    "codex": { "model": "gpt-5" }
                },
                "model_permissions": {
                    "accounts": {
                        "claude": { "models": { "sonnet": "ask" } },
                        "codex": { "models": { "gpt-5": "blocked" } }
                    }
                }
            }"#,
        )?;
        let settings = file.settings();

        // Naming nothing with an Ask default passes without a reason.
        assert!(
            check_model_permissions(
                settings,
                "claude",
                settings.call_defaults.get("claude"),
                None,
                None,
                None,
            )?
            .is_none()
        );

        // Naming nothing with a Blocked default refuses.
        let err = check_model_permissions(
            settings,
            "codex",
            settings.call_defaults.get("codex"),
            None,
            None,
            None,
        )
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("codex") && text.contains("gpt-5"), "{text}");
        assert_eq!(
            text,
            "The default model gpt-5 of codex is blocked. Pick another default model for codex in Settings."
        );

        // No call_defaults entry and no marks is accepted as before.
        let empty_dir = tempfile::tempdir()?;
        let empty = load_general_settings(&empty_dir, "{}")?;
        assert!(
            check_model_permissions(empty.settings(), "claude", None, None, None, None)?.is_none()
        );
        assert!(
            check_model_permissions(
                empty.settings(),
                "claude",
                None,
                Some("opus"),
                Some("high"),
                None,
            )?
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn plan_attempts_clears_blocked_default_effort_for_adapter_ignoring_effort() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path().join("room"))?;
        let settings = Settings::load(room.path())?;
        let instance = Instance::resolve(&room, &settings, "local")?;
        let settings_file = load_general_settings(
            &dir,
            r#"{
                "call_defaults": {
                    "local": { "model": "llama", "effort": "high" }
                },
                "model_permissions": {
                    "accounts": {
                        "local": {
                            "models": { "llama": "direct" },
                            "efforts": { "high": "blocked" }
                        }
                    }
                }
            }"#,
        )?;
        let cx = test_call_context(&room, settings, settings_file)?;
        let options = Options {
            role: Some("viewer".into()),
            allow_unknown_model: true,
            ..Options::default()
        };
        let planned = plan_attempts(
            &cx,
            &[instance],
            &options,
            &Budgets::default(),
            roomia_core::view::Mode::ReadOnly,
            &mut None,
        )?;
        assert_eq!(planned.attempts.len(), 1);
        assert_eq!(planned.attempts[0].config.model.as_deref(), Some("llama"));
        assert_eq!(planned.attempts[0].config.effort, None);
        Ok(())
    }

    #[test]
    fn plan_attempts_dry_run_refuses_blocked_model_with_same_text() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path().join("room"))?;
        let settings = Settings::load(room.path())?;
        let instance = Instance::resolve(&room, &settings, "local")?;
        let settings_file = load_general_settings(
            &dir,
            r#"{
                "model_permissions": {
                    "accounts": {
                        "local": {
                            "models": { "blocked-model": "blocked" }
                        }
                    }
                }
            }"#,
        )?;
        let cx = test_call_context(&room, settings, settings_file)?;
        let options = Options {
            model: Some("blocked-model".into()),
            role: Some("viewer".into()),
            allow_unknown_model: true,
            ..Options::default()
        };
        let agents = [instance];
        let err = plan_attempts(
            &cx,
            &agents,
            &options,
            &Budgets::default(),
            roomia_core::view::Mode::ReadOnly,
            &mut None,
        )
        .err()
        .expect("blocked model should refuse");
        let refusal = format!("{err:#}");
        assert_eq!(refusal, "The model blocked-model is blocked for local.");

        let mut dry = Some(DryRun::default());
        let planned = plan_attempts(
            &cx,
            &agents,
            &options,
            &Budgets::default(),
            roomia_core::view::Mode::ReadOnly,
            &mut dry,
        )?;
        let preview = dry.unwrap().result(
            &planned.attempts,
            Vec::new(),
            None,
            planned.background,
            Vec::new(),
        );
        assert_eq!(preview["would_start"], false);
        assert_eq!(preview["refusals"], json!([refusal]));
        Ok(())
    }

    #[test]
    fn plan_attempts_approved_models_skips_reason_and_card() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path().join("room"))?;
        let settings = Settings::load(room.path())?;
        let instance = Instance::resolve(&room, &settings, "codex")?;
        let settings_file = load_general_settings(
            &dir,
            r#"{
                "call_defaults": {
                    "codex": {
                        "model": "gpt-6-astra",
                        "effort": "medium",
                        "approved_models": ["gpt-6-mini"]
                    }
                }
            }"#,
        )?;
        let cx = test_call_context(&room, settings, settings_file)?;
        let agents = [instance];
        let run_dry = |options: &Options<'_>| -> Result<Value> {
            let mut dry = Some(DryRun::default());
            let planned = plan_attempts(
                &cx,
                &agents,
                options,
                &Budgets::default(),
                roomia_core::view::Mode::ReadOnly,
                &mut dry,
            )?;
            Ok(dry.unwrap().result(
                &planned.attempts,
                Vec::new(),
                None,
                planned.background,
                Vec::new(),
            ))
        };

        // Listed model with no effort or default effort skips model_reason and approval card.
        for effort in [None, Some("medium")] {
            let preview = run_dry(&Options {
                model: Some("gpt-6-mini".into()),
                effort: effort.map(str::to_owned),
                role: Some("viewer".into()),
                allow_unknown_model: true,
                interactive: true,
                ..Options::default()
            })?;
            assert_eq!(preview["refusals"], json!([]), "{preview}");
            assert_eq!(preview["asks"], json!([]), "{preview}");
        }

        // Unlisted model still refuses without model_reason and asks for approval with it.
        let unlisted = run_dry(&Options {
            model: Some("gpt-6-pro".into()),
            role: Some("viewer".into()),
            allow_unknown_model: true,
            ..Options::default()
        })?;
        assert!(
            unlisted["refusals"]
                .to_string()
                .contains("add a model_reason"),
            "{unlisted}"
        );
        let unlisted_with_reason = run_dry(&Options {
            model: Some("gpt-6-pro".into()),
            model_reason: Some("needs stronger model".into()),
            role: Some("viewer".into()),
            allow_unknown_model: true,
            interactive: true,
            ..Options::default()
        })?;
        assert_eq!(unlisted_with_reason["refusals"], json!([]));
        assert!(
            unlisted_with_reason["asks"]
                .to_string()
                .contains("call_defaults"),
            "{unlisted_with_reason}"
        );

        // Listed model at a non-default effort still asks.
        let bad_effort = run_dry(&Options {
            model: Some("gpt-6-mini".into()),
            effort: Some("low".into()),
            role: Some("viewer".into()),
            allow_unknown_model: true,
            ..Options::default()
        })?;
        assert!(
            bad_effort["refusals"]
                .to_string()
                .contains("add a model_reason"),
            "{bad_effort}"
        );
        let bad_effort_with_reason = run_dry(&Options {
            model: Some("gpt-6-mini".into()),
            effort: Some("low".into()),
            model_reason: Some("needs low effort".into()),
            role: Some("viewer".into()),
            allow_unknown_model: true,
            interactive: true,
            ..Options::default()
        })?;
        assert_eq!(bad_effort_with_reason["refusals"], json!([]));
        assert!(
            bad_effort_with_reason["asks"]
                .to_string()
                .contains("call_defaults"),
            "{bad_effort_with_reason}"
        );

        // Empty approved_models list changes nothing.
        let empty_dir = tempfile::tempdir()?;
        let empty_file = load_general_settings(
            &empty_dir,
            r#"{
                "call_defaults": {
                    "codex": {
                        "model": "gpt-6-astra",
                        "effort": "medium",
                        "approved_models": []
                    }
                }
            }"#,
        )?;
        let empty_cx = test_call_context(&room, Settings::load(room.path())?, empty_file)?;
        let mut dry = Some(DryRun::default());
        let planned = plan_attempts(
            &empty_cx,
            &agents,
            &Options {
                model: Some("gpt-6-mini".into()),
                role: Some("viewer".into()),
                allow_unknown_model: true,
                ..Options::default()
            },
            &Budgets::default(),
            roomia_core::view::Mode::ReadOnly,
            &mut dry,
        )?;
        let preview = dry.unwrap().result(
            &planned.attempts,
            Vec::new(),
            None,
            planned.background,
            Vec::new(),
        );
        assert!(
            preview["refusals"]
                .to_string()
                .contains("add a model_reason"),
            "{preview}"
        );
        Ok(())
    }

    #[test]
    fn collect_notices_carries_extra_warnings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path().join("room"))?;
        let settings = Settings::load(room.path())?;
        let instance = Instance::resolve(&room, &settings, "local")?;
        let settings_file = load_general_settings(&dir, "{}")?;
        let cx = test_call_context(&room, settings, settings_file)?;
        let agents = [instance];
        let options = Options {
            role: Some("viewer".into()),
            extra_warnings: vec!["this call spends the leader's own quota".into()],
            ..Options::default()
        };
        let planned = plan_attempts(
            &cx,
            &agents,
            &options,
            &Budgets::default(),
            roomia_core::view::Mode::ReadOnly,
            &mut None,
        )?;
        let notices = collect_notices(
            &cx,
            &agents,
            &planned.attempts,
            &options,
            true,
            planned.background,
            planned.total,
            planned.quota_warnings,
        );
        assert!(
            notices
                .warnings
                .iter()
                .any(|warning| warning == "this call spends the leader's own quota"),
            "{:?}",
            notices.warnings
        );
        Ok(())
    }
}

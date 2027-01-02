use std::{collections::BTreeMap, io::Write, path::PathBuf, time::Duration};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use roomia_core::{
    action_cost::QuotaForecast,
    adapter::{Config, Effort},
    call_approval,
    call_policy::{
        CallPreset, CallVerdict, CapsAbove, Continue, Mode, Notes, PresetOverrides, RoomPolicy,
        Runner, model_verdict, timeout_above_role_limit,
    },
    instances::{self, Instance, LoginCheck},
    jobs::{self, Brief, Conversation, Jobs, ReviewWork, Submission},
    merge_queue,
    prompt_checks::asks_to_run_tests,
    quota::{Budgets, LimitReached, Quota},
    roles::{self, EditScope, Role},
    room::Room,
    route::{ConversationOnLimit, Settings},
    scores::Level,
    settings::{
        AboveDefault, AboveModes, ApprovalTimeout, Approvals, Settings as GeneralSettings,
        SettingsFile,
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
    menu, providers, route_task,
};

mod approvals;
mod attempt;
mod checks;
mod context;
mod merge;
mod model_menu;
mod notes;
mod options;
mod planning;
mod runner;
mod submit;

use approvals::*;
use attempt::*;
use checks::*;
use context::*;
use model_menu::*;
use notes::*;
use options::*;
use planning::*;
use runner::*;
use submit::*;

pub use attempt::{config, validate_estimate};
pub(crate) use checks::refuse_model_above_plan;
pub use merge::{
    acknowledge_outside, approve_review, close_merge, close_unchanged, remove_worktree,
    retry_merge, revert_job, salvage, send_back_note, send_back_review, worktrees,
};
pub(crate) use options::ApprovalPrompt;
pub use options::{Options, PlanMembership, clean_model_reason};
pub use runner::run_job;
#[cfg(target_os = "linux")]
pub use submit::worker_call;

const FAILOVER_WARNING: &str = "Account failover is enabled. OpenAI forbids circumventing rate limits and Anthropic's terms bar bypassing protective measures.";
const SMALL_ROLE_TOKEN_CAP: u64 = 150_000;

pub fn call(room: &Room, name: &str, task: &str, options: Options<'_>) -> Result<Value> {
    dispatch(room, name, task, options, None)
}

pub(crate) fn call_meeting_edit(
    room: &Room,
    name: &str,
    meeting: &str,
    edit: &roomia_core::meeting::edits::EditRequest,
    mut options: Options<'_>,
) -> Result<Value> {
    options.meeting_guest = true;
    options.access = Some(edit.access.clone());
    options.worktree = Some(true);
    options.background = Some(true);
    options.continuation = Some(Continue::Latest(false));
    dispatch(room, name, &edit.task, options, Some((meeting, &edit.id)))
}

fn dispatch(
    room: &Room,
    name: &str,
    task: &str,
    mut options: Options<'_>,
    edit: Option<(&str, &str)>,
) -> Result<Value> {
    ensure!(
        !options.meeting_guest || options.read_only || edit.is_some(),
        "a writing guest needs a meeting edit request"
    );
    let settings = Settings::load(room.path())?;
    // The user may call an account by the name it chose; history and settings use the id.
    let names = roomia_core::names::Names::load();
    let name = instances::id(&settings, &names, name);
    let task = options.brief.prompt(task);
    let task: &str = &task;
    let mut cx = CallContext::load(room, settings, name, task, &options)?;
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
    let mut started = false;
    if edit.is_some() {
        ensure!(
            !options.conversation && !cx.auto,
            "a meeting edit needs a separate call to its guest"
        );
        return run_call(&mut cx, name, &mut options, &mut started, edit);
    }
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
            // Pin the open job before an approval wait. A chair can be reused in the meantime.
            let selector = cx.jobs.resolve_job_id(&selector)?;
            let record = cx.jobs.status(Some(&format!("id {selector}")))?;
            ensure!(
                name == "auto" || record["agent"] == name,
                "the conversation belongs to {}, expected {name}",
                record["agent"]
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
            // As any continuation: MCP waits only for `background: false`, the CLI waits
            // unless `--background`.
            return if options.background.unwrap_or(options.mcp) {
                roomia_core::adapter::start_conversation_turn(room, &selector, task, cx.strict)
            } else {
                roomia_core::adapter::conversation_turn(room, &selector, task, cx.strict)
            };
        }
    }
    let (kind, row) = match menu_step(&cx, name, &mut options)? {
        MenuStep::Reply(menu) => return Ok(menu),
        MenuStep::Run => return run_call(&mut cx, name, &mut options, &mut started, None),
        MenuStep::Start(kind, row) => (kind, row),
    };
    // The pick goes the normal way, as a call that names the row's agent, model and effort.
    cx.level = kind.level;
    let auto = std::mem::replace(&mut cx.auto, false);
    options.model = Some(row.model.clone());
    options.effort.clone_from(&row.effort);
    options.exact = true;
    let error = match run_call(&mut cx, &row.agent, &mut options, &mut started, None) {
        // A denial or timeout returns control immediately. The leader still has
        // the menu and can pick another row without another quota refresh.
        Err(error) if error.is::<call_approval::Refused>() => return Err(error),
        Err(error) if !started => error,
        result => return result,
    };
    // Nothing started. When the row itself is gone, the leader gets the rows there are now;
    // any other refusal (a denied approval, a role) is the call's own.
    cx.auto = auto;
    match new_menu(&cx, name, &options, kind) {
        Ok(Some(menu)) if !menu.still_offers(&row) => {
            let why = format!("row {} no longer holds: {error:#}", row.number);
            Ok(show_menu(menu, &options, Some(&why)))
        }
        _ => Err(error),
    }
}

/// The call once its model is settled. `started` is set just before a job is.
fn run_call(
    cx: &mut CallContext,
    name: &str,
    options: &mut Options<'_>,
    started: &mut bool,
    edit: Option<(&str, &str)>,
) -> Result<Value> {
    let room = cx.room;
    let mut dry = options.dry_run.then(DryRun::default);
    // An invalid continuation still leaves a named target whose policy we can preview.
    let mut agents = match choose_agents(cx, name, options) {
        Err(error) if name != "auto" && matches!(options.continuation, Some(Continue::Job(_))) => {
            DryRun::refuse_or_fail(&mut dry, error)?;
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
    let read_cards = check_card_reads(cx, &agents, options)?;
    let budgets = Budgets::load(Some(room.path()));
    // A dry run reads only cached quota: a refresh may run a provider CLI.
    let quota_mode = if options.dry_run {
        roomia_core::view::Mode::ReadOnly
    } else {
        roomia_core::view::Mode::Refresh
    };
    resolve_from_saved(cx, options, &mut dry)?;
    inherit_access(cx, options);
    inherit_model(cx, options);
    let planned = plan_attempts(cx, &agents, options, &budgets, quota_mode, &mut dry)?;
    // Both modes pin the finished session during planning. Check it again before a
    // background receipt, then revalidate at dispatch after any wait for a chair.
    if planned.background
        && let Some(Continue::Job(id)) = &options.continuation
        && let Some(attempt) = planned.attempts.first()
        && let Err(error) = attempt.check_reply(room, &cx.jobs, id, options.fresh)
    {
        DryRun::refuse_or_fail(&mut dry, error)?;
    }
    let (preflight, primary_worktree) = run_preflight(cx, &agents, &planned, options, &mut dry)?;
    let PlannedAttempts {
        attempts,
        quota_warnings,
        background,
        total,
        primary_quota,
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
        cx,
        &agents,
        &attempts,
        options,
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
    let usage = primary_quota
        .filter(|_| options.leader.is_some())
        .map(|quota| {
            quota
                .for_model(first.config.model.as_deref())
                .call_usage(Utc::now())
        });
    *started = true;
    let result = start_job(
        cx,
        attempts,
        &first_name,
        std::mem::take(options),
        shell,
        above_reasons,
        background,
        warnings,
        &displayed_warnings,
        edit,
    );
    let result = result.map(|mut reply| {
        if let Some(usage) = usage {
            reply["quota"] = usage.into();
        }
        reply
    });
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

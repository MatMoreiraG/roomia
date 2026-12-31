//! Comms revamp C12: what a call may do (the capability contract) and the checks made before a
//! job exists (preflight). Both read what roomia already knows (the role policy `room_status`
//! shows, the model choices, the quota reading `call_agent` makes); nothing here runs an agent.

use std::path::Path;

use anyhow::Result;
use roomia_core::{
    adapter::{Config, Effort},
    adapters::{cursor, devin},
    instances::{self, Instance},
    quota::{Quota, Reading},
    roles,
    room::Room,
    route::Settings,
    test_runner, workspace,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{Agent, choices::Choices};

/// One preflight check. `ok: None` means roomia cannot tell without spending or without reading
/// a CLI's credentials; it never blocks a call.
#[derive(Debug, Serialize)]
pub struct Check {
    pub check: &'static str,
    pub ok: Option<bool>,
    pub detail: String,
    /// A failed blocking check refuses the call before a job exists.
    pub blocking: bool,
}

impl Check {
    fn new(check: &'static str, ok: Option<bool>, detail: String, blocking: bool) -> Self {
        Self {
            check,
            ok,
            detail,
            blocking,
        }
    }

    pub fn refuses(&self) -> bool {
        self.blocking && self.ok == Some(false)
    }
}

/// The checks for one instance: its commands are on PATH, it is logged in where roomia can tell
/// from a cached status, its quota reading is usable, and (for a call in its own checkout) the
/// room checkout is clean enough to land the job. Reads only local files and `git status`.
pub fn checks(
    room: &Room,
    instance: &Instance,
    quota: Option<&Quota>,
    uses_worktree: bool,
) -> Vec<Check> {
    let workspace = room.workspace();
    let commands = instance.commands();
    let missing = commands
        .iter()
        .filter(|command| !instances::executable(&workspace, command))
        .map(|command| command.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let mut checks = vec![Check::new(
        "installed",
        Some(missing.is_empty()),
        if missing.is_empty() {
            format!(
                "{} found on PATH",
                commands
                    .iter()
                    .map(|command| command.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        } else {
            format!(
                "{}: {} not found on PATH; install it or remove the agent from routing.toml",
                instance.name(),
                missing.join(", ")
            )
        },
        true,
    )];
    let home = Config::default().home;
    let login = match instance.adapter() {
        Agent::Cursor => cursor::logged_in_cached(&home),
        Agent::Devin => devin::logged_in_cached(&home),
        _ => None,
    };
    checks.push(Check::new(
        "logged_in",
        login,
        match login {
            Some(true) => "the CLI's last status check says logged in".into(),
            Some(false) => format!(
                "{}: the CLI's last status check says logged out; log in with its own command",
                instance.name()
            ),
            None if matches!(instance.adapter(), Agent::Cursor | Agent::Devin) => {
                "no cached status check yet".into()
            }
            None => "not checked: roomia never reads this CLI's credentials".into(),
        },
        true,
    ));
    checks.push(match quota {
        None => Check::new(
            "quota_readable",
            None,
            "not read before the call; the dispatch check reads it".into(),
            false,
        ),
        Some(quota) => {
            let known = quota
                .windows
                .iter()
                .any(|window| !matches!(window.used, Reading::Unknown));
            let ok = known && quota.error.is_none();
            let detail = match (&quota.error, known) {
                (Some(error), _) => error.clone(),
                (None, false) => "no window could be read".into(),
                (None, true) => format!("{} window(s) read", quota.windows.len()),
            };
            Check::new("quota_readable", Some(ok), detail, false)
        }
    });
    if uses_worktree {
        checks.push(match workspace::room_checkout_dirty(room) {
            Ok(dirty) if dirty.is_empty() => Check::new(
                "checkout_clean",
                Some(true),
                "no uncommitted tracked changes in the room checkout".into(),
                false,
            ),
            Ok(dirty) => Check::new(
                "checkout_clean",
                Some(false),
                format!(
                    "the room checkout has uncommitted changes in {} tracked file(s) ({}); the \
                     job's merge parks if it touches them",
                    dirty.len(),
                    dirty.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
                ),
                false,
            ),
            Err(error) => Check::new("checkout_clean", None, format!("{error:#}"), false),
        });
    }
    checks
}

/// The adapter's capability contract (`roomia_core::contract`) against the call's role and
/// prompt: a role the CLI cannot run without its shell, or a prompt whose fixed overhead already
/// reaches the role's token cap, is refused before a job exists. Spends nothing.
pub fn contract_check(
    agent: Agent,
    role: Option<&str>,
    roles: &roles::Policy,
    task: &str,
) -> Check {
    let contract = roomia_core::contract::of(agent);
    let Some((role, capabilities)) =
        role.and_then(|role| Some((role, roles.capabilities(role).ok()?)))
    else {
        return Check::new(
            "contract",
            None,
            "no role resolved; the role check reports it".into(),
            true,
        );
    };
    let refusals = contract.refusals(role, capabilities, task);
    Check::new(
        "contract",
        Some(refusals.is_empty()),
        if refusals.is_empty() {
            format!("{} can run the {role} role", contract.adapter)
        } else {
            refusals.join("; ")
        },
        true,
    )
}

/// A room or workspace under a path the sandbox hides: refused before a job exists. `None`
/// when there is nothing to report.
pub fn hidden_project_check(room: &Room, agent: Agent, config: &Config) -> Option<Check> {
    let error = roomia_core::platform::refuse_hidden_project(
        room,
        agent.name(),
        config,
        config.role.as_deref(),
    )
    .err()?;
    let detail = format!("{error:#}");
    Some(Check::new("project_path", Some(false), detail, true))
}

/// The CLI configuration the call reaches through symbolic links: refused before a job exists
/// when the sandbox can't protect it. `None` when there is no link to report.
pub fn linked_config_check(room: &Room, agent: Agent, config: &Config) -> Option<Check> {
    let found = roomia_core::platform::linked_cli_config(
        room,
        agent.name(),
        config,
        config.role.as_deref(),
    );
    let (ok, detail) = match found {
        Ok(links) if links.is_empty() => return None,
        Ok(links) => (true, links.join("; ")),
        Err(error) => (false, format!("{error:#}")),
    };
    Some(Check::new("cli_config", Some(ok), detail, true))
}

/// `roomia doctor`: the preflight checks of every agent of the room, without a call.
pub fn doctor(room_path: &Path) -> Result<()> {
    // Before the room opens: the limit is the process's, not the room's.
    if let Some(found) = roomia_core::realtime::status() {
        println!("system");
        println!("{}", roomia_core::realtime::doctor_line(found));
    }
    let room = Room::open(room_path)?;
    let settings = Settings::load(room.path())?;
    for name in settings.agents() {
        println!("{name}");
        let instance = match Instance::resolve(&room, &settings, name) {
            Ok(instance) => instance,
            Err(error) => {
                println!("  FAIL  {error:#}");
                continue;
            }
        };
        let mut config = Config::default();
        instance.configure(&mut config);
        let mut found = checks(&room, &instance, None, false);
        found.extend(hidden_project_check(&room, instance.adapter(), &config));
        found.extend(linked_config_check(&room, instance.adapter(), &config));
        for check in found.iter().filter(|check| check.ok.is_some()) {
            let mark = if check.ok == Some(true) {
                "ok  "
            } else {
                "FAIL"
            };
            println!("  {mark}  {}: {}", check.check, check.detail);
        }
    }
    if test_runner::nextest_hint_wanted(&room) {
        println!(
            "hint  cargo-nextest is missing or too old; it is optional and runs the merge \
             gate's tests side by side. Install it with: {}",
            test_runner::NEXTEST_INSTALL
        );
    }
    Ok(())
}

/// What this call may do once it starts, from the role policy, the agent's model choices and
/// the resolved call settings: the contract the leader checks before spending.
pub fn contract(
    instance: &Instance,
    settings: &Settings,
    roles: &roles::Policy,
    config: &Config,
    uses_worktree: bool,
) -> Value {
    let choices = Choices::load(instance, settings);
    let allowed = settings
        .agent_roles(instance.name(), roles)
        .ok()
        .and_then(|rules| serde_json::to_value(rules).ok());
    let role = config.role.as_deref();
    let capabilities = role.and_then(|role| roles.capabilities(role).ok());
    let scope = capabilities.as_ref().map(|caps| match caps.scope() {
        roles::EditScope::ReadOnly => "read_only",
        roles::EditScope::Deliverables => "deliverables",
        roles::EditScope::Workspace => "workspace",
    });
    let max_effort = capabilities
        .as_ref()
        .map_or(Effort::Max, |caps| caps.max_effort);
    let mut contract = json!({
        "agent": instance.name(),
        "adapter": instance.adapter().name(),
        "role": role,
        "roles": allowed,
        "edits": if config.read_only { Some("read_only") } else { scope },
        "shell": capabilities.as_ref().map(|caps| !caps.shell.is_empty()),
        "own_checkout": uses_worktree,
        "session_continue": capabilities.as_ref().map(|caps| caps.session_continue),
        "model": config.model,
        "models": choices.listed_models(config.model.as_deref()),
        "models_total": choices.models().map(|models| models.len()),
        "models_source": choices.model_source(),
        "effort": config.effort.map(Effort::name),
        "efforts": choices
            .efforts(config.model.as_deref(), max_effort)
            .into_iter()
            .map(Effort::name)
            .collect::<Vec<_>>(),
        "token_warning": capabilities.as_ref().map(|caps| caps.max_tokens),
        "token_cap": capabilities.as_ref().map(|caps| caps.hard_max_tokens.unwrap_or(caps.max_tokens)),
        "idle_timeout_secs": config.timeout.as_secs(),
        "hard_timeout_secs": config.hard_timeout.as_secs(),
        "adapter_contract": roomia_core::contract::of(instance.adapter()),
    });
    if instance.adapter() == Agent::Codex
        && let Some(caps) = capabilities
    {
        contract["shell_enforced_off"] =
            roomia_core::adapters::Codex::shell_enforced_off(caps).into();
    }
    contract
}

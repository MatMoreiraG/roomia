use std::{
    io::{self, IsTerminal},
    path::Path,
    time::Duration,
};

use anyhow::Result;
use chrono::Utc;
use roomia_core::{
    adapters::Local,
    call_policy::{Continue, RoomPolicy},
    instances as core_instances, roles,
    room::Room,
    route::{Decision, Settings},
    trust,
};

use super::{common::can_delegate, jobs::untested_note, rooms::cli_trust_notice};
use crate::{Agent, briefing, calls, handoff, menu, providers};

pub(crate) fn route_task(
    room: &Room,
    task: &str,
    kind: Option<&str>,
    settings: &Settings,
) -> Result<Decision> {
    let mut installed: Vec<_> = core_instances::all(room, settings)?
        .into_iter()
        .filter(|instance| instance.installed(room))
        .collect();
    // Among equals, routing keeps this order: the user's account preference, primary first.
    installed.sort_by_cached_key(core_instances::preference_rank);
    let quotas: Vec<_> = core_instances::quotas(room.path(), settings, &installed)?
        .into_iter()
        .flat_map(|group| {
            group.agents.into_iter().map(move |agent| {
                let mut quota = group.quota.clone();
                quota.agent = agent;
                quota
            })
        })
        .collect();
    let general = crate::instances::general_settings();
    let decision = roomia_core::route::route(task, kind, &quotas, settings, Utc::now(), || {
        Local::default().available(room)
    });
    // #218 step 2: the answer also carries the defaults a call to each ranked agent would get.
    // The policy is optional so a room whose room.toml cannot be read still routes as before.
    let policy = roles::Policy::load(room).ok();
    let decision =
        decision.map(|decision| decision.with_defaults(settings, policy.as_ref(), &general));
    // #178: an agent another room reserved stays listed with the reason but is never the pick.
    let decision = decision.and_then(|decision| {
        decision
            .with_reservations(|agent| {
                roomia_core::pin::reserved_elsewhere(room, agent)
                    .map(|reservation| reservation.reason)
            })
            .map_err(|reason| anyhow::anyhow!("{reason}"))
    });
    let hint = quotas.iter().find_map(|quota| {
        let is_agy = installed
            .iter()
            .any(|agent| agent.name() == quota.agent && agent.adapter().name() == "agy");
        quota
            .windows
            .iter()
            .find_map(|window| window.gemini_chat_hint(is_agy))
    });
    match (decision, hint) {
        (Ok(mut decision), Some(hint)) => {
            decision.reason.push_str(&format!(" · {hint}"));
            Ok(decision)
        }
        (Err(error), Some(hint)) if error.to_string().starts_with("no eligible installed") => {
            Err(anyhow::anyhow!("{error}. {hint}"))
        }
        (decision, _) => decision,
    }
}

/// `roomia pin AGENT [--remove]`: reserve an agent for this room (#178), or remove this room's
/// reservation. The pin is written on the agent's `routing.toml` entry and in the user-wide
/// registry every room reads.
pub(crate) fn pin_command(agent: String, remove: bool, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    if remove {
        let removed = roomia_core::pin::clear_pin(&room, &agent)?;
        println!(
            "Unreserved {agent} (this room held it since {}).",
            removed.pinned_at.to_rfc3339()
        );
    } else {
        roomia_core::pin::set_pin(&room, &agent)?;
        println!(
            "Reserved {agent} for this room. No other room can call it until the reservation is \
             removed with `roomia pin {agent} --remove`."
        );
    }
    Ok(())
}

pub(crate) fn agent_roles(room: &Room) -> Result<serde_json::Value> {
    let settings = Settings::load(room.path())?;
    let policy = RoomPolicy::load(room.path())?;
    let roles = roles::Policy::load(room)?;
    // #178: an agent another room reserved is never hidden; each entry says so, and the owner
    // room's entry is marked pinned.
    let pins = roomia_core::pin::Registry::read();
    let agents = core_instances::names(&settings)
        .map(|name| {
            let mut value = match settings.agent_roles(name, &roles) {
                Ok(rules) => serde_json::to_value(rules)?,
                Err(error) => serde_json::json!({"permission_error": error.to_string()}),
            };
            value["agent"] = name.into();
            value["adapter"] = settings.adapter(name).into();
            if let Some(label) = settings.label(name) {
                value["label"] = label.into();
            }
            if let Some(reservation) = pins.reserved_for(room, name) {
                value["reserved"] = reservation.reason.into();
                value["reserved_for"] = serde_json::json!(reservation.room);
                value["reserved_stale"] = reservation.stale.into();
            }
            // The registry is the cross-room authority; the room's own routing.toml marker is
            // the owner's record and keeps the mark visible if the registry was removed.
            if pins.pinned_for(room, name) || settings.pinned(name) {
                value["pinned"] = true.into();
            }
            if roles.trusted && settings.conversation(name) {
                value["conversation"] = serde_json::json!({
                    "round_trips": settings.conversation_round_trips(name),
                    "on_limit": settings.conversation_on_limit(name).as_str(),
                });
            }
            Ok(value)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(serde_json::json!({
        "agents": agents,
        "trusted": roles.trusted,
        "trust_notice": (!roles.trusted).then(|| trust::notice(room)),
        "ignored_settings": settings.ignored_settings(&policy, &roles),
        "senior_enabled": roles.senior,
        // [roles.NAME] tables from before #98: roles are fixed in code now.
        "obsolete_settings": roles.obsolete,
    }))
}

pub(crate) fn handoff_gemini(task: String, room_path: &Path) -> Result<()> {
    can_delegate()?;
    println!("{}", handoff::gemini(&Room::open(room_path)?, &task)?);
    Ok(())
}

pub(crate) fn route_command(
    task: String,
    kind: Option<String>,
    session_hours: Option<f64>,
    room_path: &Path,
) -> Result<()> {
    let room = Room::open(room_path)?;
    let decision = route_task(&room, &task, kind.as_deref(), &Settings::load(room.path())?)?;
    let picks: Vec<_> = decision
        .ranked
        .iter()
        .take(2)
        .map(|candidate| candidate.agent.clone())
        .collect();
    let decision = decision.shown(&roomia_core::names::Names::load());
    println!("{}", decision.reason);
    for candidate in decision.ranked {
        let model = candidate
            .model
            .as_deref()
            .map(|model| format!("model {model}, "))
            .unwrap_or_default();
        println!(
            "{} ({model}weight {}, {})",
            candidate.agent,
            candidate.weight,
            candidate.headroom_description()
        );
        if let Some(reason) = &candidate.reserved {
            println!("  reserved, not chosen: {reason}");
        }
        if let Some(defaults) = &candidate.defaults {
            let mut fields = Vec::new();
            if let Some(effort) = &defaults.effort {
                fields.push(format!("effort {effort}"));
            }
            if let Some(role) = &defaults.role {
                let max = defaults
                    .max_role
                    .as_deref()
                    .map(|max| format!(" (max {max})"))
                    .unwrap_or_default();
                fields.push(format!("role {role}{max}"));
            }
            if let (Some(token_cap), Some(time_limit_secs)) =
                (defaults.token_cap, defaults.time_limit_secs)
            {
                fields.push(format!("{token_cap} tokens / {time_limit_secs}s"));
            }
            if !fields.is_empty() {
                println!("  call defaults: {}", fields.join(", "));
            }
        }
    }
    let leader = providers::claude_code::running_leader();
    let picks: Vec<_> = picks.iter().map(String::as_str).collect();
    let ask = roomia_core::action_cost::Ask {
        session_hours,
        reasoned: false,
    };
    if let Ok(estimate) = briefing::estimate(&room, leader, &picks, &task, ask) {
        println!("{estimate}");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn call_command(
    agent: String,
    (task, brief): (String, roomia_core::jobs::Brief),
    model: Option<String>,
    menu: menu::Ask,
    model_reason: Option<String>,
    role_reason: Option<String>,
    caps_reason: Option<String>,
    allow_unknown_model: bool,
    role: Option<String>,
    effort: Option<String>,
    preset: Option<roomia_core::call_policy::CallPreset>,
    (max_context, fresh): (Option<u64>, bool),
    estimate: Option<f64>,
    override_quota_prediction: bool,
    read_only: bool,
    worktree: Option<bool>,
    no_report: bool,
    timeout: Option<Duration>,
    paths: Vec<String>,
    (edit, moved, read): (Vec<String>, Vec<String>, Vec<String>),
    (expected_shell, shell_free): (Vec<String>, Option<String>),
    background: bool,
    continuation: Option<Continue>,
    conversation: bool,
    conversation_reason: Option<String>,
    from_saved: Option<String>,
    worker: Option<String>,
    session_hours: Option<f64>,
    plan: Option<String>,
    reason: Option<String>,
    dry_run: bool,
    room_path: &Path,
) -> Result<()> {
    can_delegate()?;
    let terminal = io::stdout().is_terminal() && io::stderr().is_terminal();
    let plan =
        calls::PlanMembership::from_cli(plan.as_deref(), reason.as_deref()).map_err(|error| {
            if terminal {
                cli_error(error, &agent, true)
            } else {
                error
            }
        })?;
    let room = Room::open(room_path)?;
    let workspace = room.workspace();
    let access = roomia_core::access::JobAccess::declare(workspace.as_path(), edit, moved, read)?;
    let permissions = agent_roles(&room)?;
    if permissions["trust_notice"].is_string() {
        eprintln!(
            "{}; ignored settings: {}",
            cli_trust_notice(&room),
            permissions["ignored_settings"]
        );
    }
    let reason = reason
        .as_deref()
        .and_then(|reason| reason.lines().next())
        .map(|line| line.trim().chars().take(300).collect::<String>())
        .filter(|line| !line.is_empty());
    // The leader's windows before the call, kept with its reason and guess.
    let decision = (reason.is_some() || session_hours.is_some()).then(|| {
        let leader = providers::claude_code::running_leader();
        let setup = briefing::estimate_inputs(&room, leader)
            .ok()
            .map(|(setup, _)| setup);
        let ask = roomia_core::action_cost::Ask {
            session_hours,
            reasoned: reason.is_some(),
        };
        briefing::decision(setup.as_ref(), ask, reason.as_deref())
    });
    if model.is_none() && !dry_run {
        refresh_model_list(&room, &agent);
    }
    let result = calls::call(
        &room,
        &agent,
        &task,
        calls::Options {
            brief,
            model,
            model_reason,
            role_reason,
            caps_reason,
            allow_unknown_model,
            role,
            effort,
            preset,
            max_context,
            fresh,
            estimate: estimate.map(calls::validate_estimate).transpose()?,
            override_quota_prediction,
            read_only,
            worktree,
            no_report,
            timeout,
            paths,
            access,
            background: background.then_some(true),
            continuation,
            conversation,
            conversation_reason,
            from_saved,
            worker,
            plan,
            decision,
            interactive: true,
            dry_run,
            expected_shell,
            shell_free,
            shell_rule: true,
            // A called agent that delegates is not a leader and gets no menu.
            leader: std::env::var_os("ROOMIA_ROLE").is_none().then_some(menu),
            ..Default::default()
        },
    )
    .map_err(|error| cli_error(error, &agent, terminal))?;
    if menu::is_menu(&result) {
        println!("{}", menu::table(&result));
    } else if dry_run {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else if let Some(text) = result["text"].as_str() {
        if let Some(quota) = result["quota"].as_str() {
            eprintln!("Quota at call: {quota}");
        }
        if let Some(role) = result["role"].as_str() {
            eprintln!("Role: {role}");
        }
        for key in ["role_downgraded", "shell_undeclared"] {
            if let Some(note) = result[key].as_str() {
                if terminal {
                    eprintln!("{}", cli_words(note, &agent, true));
                } else {
                    eprintln!("{note}");
                }
            }
        }
        if let Some(instructions) = result["worker"]["instructions"].as_str() {
            eprintln!("Instructions: {instructions}");
        }
        if let Some(note) = result["worker"]["note"].as_str() {
            eprintln!("{note}");
        }
        if let Some(warning) = result["warning"].as_str() {
            eprintln!("Warning: {warning}");
        }
        if let Some(warnings) = result["warnings"].as_array() {
            for warning in warnings.iter().filter_map(serde_json::Value::as_str) {
                if !result["warning"]
                    .as_str()
                    .is_some_and(|existing| existing.contains(warning))
                {
                    eprintln!("Warning: {warning}");
                }
            }
        }
        if let Some(note) = untested_note(&result["merge"], &room, terminal) {
            eprintln!("{note}");
        }
        println!("{text}");
    } else {
        println!("{result}");
    }
    Ok(())
}

/// OpenCode's models are read from a cached list only. Before a person is shown them, read it
/// from the CLI when it is missing or old.
pub(crate) fn refresh_model_list(room: &Room, agent: &str) {
    let Ok(settings) = Settings::load(room.path()) else {
        return;
    };
    let Ok(instance) = roomia_core::instances::Instance::resolve(room, &settings, agent) else {
        return;
    };
    if instance.adapter() == Agent::Opencode {
        let mut config = roomia_core::adapter::Config {
            hidden_account_dirs: settings.config_dirs().collect(),
            ..Default::default()
        };
        instance.configure(&mut config);
        roomia_core::adapters::opencode::listed_models(&config);
    }
}

/// A call's error in the words of the command line: flags and commands, not MCP names.
pub(super) fn cli_error(error: anyhow::Error, agent: &str, terminal: bool) -> anyhow::Error {
    let text = format!("{error:#}");
    let shown = cli_words(&text, agent, terminal);
    if shown == text {
        error
    } else {
        anyhow::anyhow!(shown)
    }
}

pub(super) fn cli_words(text: &str, agent: &str, terminal: bool) -> String {
    if let Some((call, _)) = text.split_once(" call must declare its file access") {
        return format!(
            "{call} call must declare its file access; no job was started. Name the files with \
             --edit, --move or --read PATH, for example:\n  roomia call {agent} \"task\" --edit \
             src/a.rs --read docs/\nA call that only reads declares --read. A trailing / marks a \
             folder and . is the whole workspace."
        );
    }
    let mut text = text.to_owned();
    if terminal {
        for (source, command) in [
            (
                "plan_dispatch (roomia plan dispatch)",
                "roomia plan dispatch",
            ),
            ("Retry with model: ", "Retry with --model "),
            ("and omit effort.", "and omit --effort."),
            ("in job_result.", "in `roomia job ID`."),
            ("from_saved", "--from-saved"),
            ("worktree: false", "--worktree false"),
            ("conversation_reason", "--conversation-reason"),
        ] {
            text = text.replace(source, command);
        }
        if let Some((before, rest)) = text.split_once("agent_manual for ")
            && let Some(end) = rest.find([',', '.'])
            && !rest[..end].contains(char::is_whitespace)
        {
            let (name, suffix) = rest.split_at(end);
            text = format!("{before}`roomia agents --manual {name}`{suffix}");
        }
        text = terminal_notice(&text);
    }
    // A kept checkout with nothing to save: the cause first, then where the checkout is.
    if let Some(start) = text.find("Job worktree retained at ")
        && text[start..].contains(" (nothing to save). Git steps: ")
        && let Some(end) = text[start..].find("`.: ")
    {
        let place = &text[start..start + end + 2];
        let place = if terminal {
            place
                .split_once(". Git steps: ")
                .map_or(place, |(path, _)| path)
        } else {
            place
        };
        let cause = format!("{}{}", &text[..start], &text[start + end + 4..]);
        text = format!("{cause}\n{place}");
    }
    for (mcp, cli) in [
        (
            "allow_unknown_model (CLI --allow-unknown-model)",
            "--allow-unknown-model",
        ),
        ("agent_manual for ", "`roomia agents --manual` for "),
        ("agent_manual", "`roomia agents --manual`"),
        ("call_agent", "roomia call"),
        ("model_reason", "--model-reason"),
        ("role_reason", "--role-reason"),
        ("caps_reason", "--caps-reason"),
        ("expected_shell", "--expected-shell"),
        ("shell_free", "--shell-free"),
        ("override_quota_prediction", "--override-quota-prediction"),
        ("allow_unknown_model", "--allow-unknown-model"),
    ] {
        text = text.replace(mcp, cli);
    }
    text
}

pub(super) fn terminal_notice(text: &str) -> String {
    text.replace(
        "untrusted: ask the user to run",
        "untrusted: to trust this folder, run",
    )
}

pub(crate) fn agents_text(value: &serde_json::Value) -> String {
    let header = ["agent", "adapter", "role", "max", ""];
    let mut cells = vec![header.map(str::to_owned).to_vec()];
    for agent in value["agents"].as_array().into_iter().flatten() {
        let text = |key: &str| agent[key].as_str().unwrap_or_default().to_owned();
        let mut marks = Vec::new();
        if agent["pinned"] == true {
            marks.push("pinned".to_owned());
        }
        if let Some(reason) = agent["reserved"].as_str() {
            marks.push(format!("reserved: {reason}"));
        }
        if let Some(error) = agent["permission_error"].as_str() {
            marks.push(error.to_owned());
        }
        cells.push(vec![
            text("agent"),
            text("adapter"),
            text("default_role"),
            text("max_role"),
            marks.join("; "),
        ]);
    }
    let mut lines = menu::aligned(&cells);
    lines.extend(value["trust_notice"].as_str().map(terminal_notice));
    lines.push("Models and manual of one: roomia agents --manual AGENT (--json: all)".to_owned());
    lines.join("\n")
}

pub(crate) fn manual_text(value: &serde_json::Value) -> String {
    if let Some(agents) = value["agents"].as_array() {
        let mut lines: Vec<String> = agents
            .iter()
            .map(|agent| {
                format!(
                    "{}: {}",
                    agent["agent"].as_str().unwrap_or_default(),
                    agent["summary"].as_str().unwrap_or_default()
                )
            })
            .collect();
        lines.push("One card: roomia agents --manual AGENT".to_owned());
        return lines.join("\n");
    }
    let agent = value["agent"].as_str().unwrap_or_default();
    let mut lines = vec![value["card"].as_str().unwrap_or_default().trim().to_owned()];
    // The leader card has no models.
    if value.get("efforts").is_none() {
        return lines.join("\n");
    }
    let list = |key: &str| {
        value[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>()
    };
    let models = list("models");
    lines.push(String::new());
    if models.is_empty() {
        lines.push("Models: no list from this CLI; --model takes any name it accepts.".to_owned());
    } else {
        let total = value["models_total"].as_u64().unwrap_or_default();
        lines.push(format!("Models ({} of {total}):", models.len()));
        lines.extend(models.iter().map(|model| {
            format!("  roomia call {agent} \"TASK\" --model {model} --model-reason \"WHY\"")
        }));
    }
    let efforts = list("efforts");
    if !efforts.is_empty() {
        lines.push(format!("Efforts (--effort): {}", efforts.join(", ")));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_call_keeps_the_cause_and_path_without_empty_recovery_steps() {
        let error = "Job worktree retained at '/my work' (nothing to save). Git steps: `roomia job a --recover`.: startup failed";
        let shown = cli_words(error, "opencode", true);
        assert_eq!(
            shown,
            "startup failed\nJob worktree retained at '/my work' (nothing to save)"
        );
        assert!(cli_words(error, "opencode", false).contains("--recover"));
    }

    #[test]
    fn terminal_refusal_gives_a_complete_manual_command() {
        let error = "Retry with model: auto and omit effort. Read the manual first: agent_manual for copilot.";
        assert_eq!(
            cli_words(error, "copilot", true),
            "Retry with --model auto and omit --effort. Read the manual first: `roomia agents --manual copilot`."
        );
        assert!(cli_words(error, "copilot", false).contains("Retry with model: auto"));
    }

    #[test]
    fn terminal_agents_list_shows_roles_and_reservations() {
        let value = serde_json::json!({"trust_notice": "untrusted: ask the user to run `roomia trust .`", "agents": [{
            "agent": "codex2", "adapter": "codex", "default_role": "junior",
            "max_role": "senior", "reserved": "another room"
        }]});
        let shown = agents_text(&value);
        assert!(
            shown.lines().any(|line| line.split_whitespace().eq([
                "codex2",
                "codex",
                "junior",
                "senior",
                "reserved:",
                "another",
                "room"
            ])),
            "{shown}"
        );
        assert!(shown.contains("roomia agents --manual AGENT"));
        assert!(shown.contains("to trust this folder, run `roomia trust .`"));
    }
}

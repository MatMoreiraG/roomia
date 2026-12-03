//! Gathers the room's setup for the leader's posture and briefing (`roomia_core::posture`).

use std::{env, path::PathBuf};

use anyhow::Result;
use chrono::Utc;
use roomia_core::{
    action_cost,
    adapters::local::{Local, LocalStatus},
    burn,
    posture::{self, Account, Posture, Rules, Setup},
    quota::{self, Budgets},
    room::{CostEntry, Room},
    route::Settings,
    worker,
};

use roomia_core::names::Names;

use crate::{account, instances};

/// The account a leader session asks for by name: `ROOMIA_LEADER` (set by `roomia lead`) first,
/// then `[posture] leader`.
fn named_leader(rules: &Rules) -> Option<String> {
    env::var(instances::LEADER_VAR)
        .ok()
        .filter(|name| !name.is_empty())
        .or_else(|| rules.leader.clone())
}

/// Installed accounts, plus the leader's own even when the room never calls it. `client` is the
/// MCP client name, which tells the leader's adapter; its account comes from the session the
/// client started roomia in (`instances::session_account`), so a leader running from its own
/// interactive config dir is still recognised as that account and not listed again as an agent.
fn setup(room: &Room, client: Option<&str>, rules: &Rules, leader_only: bool) -> Result<Setup> {
    let settings = Settings::load(room.path())?;
    let instances = instances::quota_instances(room.path(), &settings, None)?;
    let budgets = Budgets::load(Some(room.path()));
    let names = Names::load();
    let named = named_leader(rules).and_then(|name| {
        let name = instances::id(&settings, &names, &name).to_owned();
        instances
            .iter()
            .find(|instance| instance.name == name || instance.account_name() == name)
    });
    let adapter = named
        .map(|instance| instance.adapter.name())
        .or_else(|| client.and_then(posture::leader_adapter));
    let session = named
        .is_none()
        .then(|| adapter.map(instances::session_account))
        .flatten();
    let leader_key = named
        .map(instances::Instance::quota_key)
        .or_else(|| adapter.map(|adapter| (adapter, session.clone().and_then(|(_, dir)| dir))));
    let mut accounts = Vec::<(Account, _)>::new();
    for instance in &instances {
        let key = instance.quota_key();
        let leader = Some(&key) == leader_key.as_ref();
        if !leader && (leader_only || !instance.installed(room)) {
            continue;
        }
        let free = posture::is_free(
            instance.adapter.name(),
            None,
            settings.model(&instance.name),
        );
        if let Some((account, _)) = accounts.iter_mut().find(|(_, other)| *other == key) {
            account.agents.push(instance.name.clone());
            account.free &= free || is_free_plan(&account.quota, instance.adapter.name());
            continue;
        }
        let quota = instance.quota(room.path(), &settings, &budgets);
        let free = free || is_free_plan(&quota, instance.adapter.name());
        let primary = instance.dir.is_none()
            && quota::primary_dir(instance.adapter.name()).is_some()
            && account::preference(instance.adapter.name()).len() > 1;
        accounts.push((
            Account {
                name: names.show(&quota.agent).to_owned(),
                quota,
                agents: vec![instance.name.clone()],
                config_dir: quota::account_dir(instance.adapter.name(), key.1.as_deref()),
                free,
                leader,
                primary,
            },
            key,
        ));
    }
    let mut accounts: Vec<_> = accounts.into_iter().map(|(account, _)| account).collect();
    let (local_status, worker_status) = if leader_only {
        (None, None)
    } else {
        runtime_status(room, &instances)
    };
    let home = env::var_os("HOME").map(PathBuf::from);
    let history = home
        .as_deref()
        .zip(leader_key.as_ref())
        .map(|(home, (adapter, dir))| burn::path(home, adapter, dir.as_deref()));
    if !accounts.iter().any(|account| account.leader)
        && let Some((adapter, dir)) = leader_key
        && let Some(home) = home
    {
        let now = Utc::now();
        let mut quota = match adapter {
            "claude" => quota::read_claude_account(&home, room.path(), dir.as_deref(), now),
            "codex" => quota::read_codex_account(&home, dir.as_deref(), now),
            _ => quota::Quota {
                agent: String::new(),
                windows: Vec::new(),
                limits: Default::default(),
                plan: None,
                error: None,
            },
        };
        // Not an account roomia knows: name it by its directory so it is not mistaken for the
        // primary.
        quota.agent = session
            .and_then(|(name, _)| name)
            .or_else(|| {
                dir.as_deref()
                    .and_then(|dir| instances::registered_name(adapter, dir))
            })
            .unwrap_or_else(|| match dir.as_deref() {
                Some(dir) => format!("{adapter} ({})", dir.display()),
                None => adapter.to_owned(),
            });
        let limits =
            settings.account_limits(room.path(), adapter, &quota.agent, dir.as_deref(), &budgets);
        let quota = quota.with_limits(limits);
        accounts.insert(
            0,
            Account {
                name: names.show(&quota.agent).to_owned(),
                agents: vec![quota.agent.clone()],
                config_dir: quota::account_dir(adapter, dir.as_deref()),
                quota,
                free: false,
                leader: true,
                primary: false,
            },
        );
    }
    // Keep the leader's reading in its history; the burn rate needs a series.
    let leader_readings = match (&history, accounts.iter().find(|account| account.leader)) {
        (Some(path), Some(leader)) => {
            let _ = burn::record(path, &leader.quota);
            burn::load(path)
        }
        _ => Vec::new(),
    };
    Ok(Setup {
        accounts,
        leader_adapter: adapter.map(str::to_owned),
        local_status,
        worker_status,
        leader_readings,
        ..Setup::default()
    })
}

fn is_free_plan(quota: &quota::Quota, adapter: &str) -> bool {
    posture::is_free(adapter, quota.plan.as_deref(), None)
}

/// At most three lines on doing the work itself against delegating it to each of `agents`
/// (ids), from this room's job history, the leader's reading history and the paying accounts'
/// windows (`roomia_core::action_cost`).
pub fn estimate(
    room: &Room,
    client: Option<&str>,
    agents: &[&str],
    task: &str,
    ask: action_cost::Ask,
) -> Result<String> {
    let (setup, costs) = estimate_inputs(room, client)?;
    let names = Names::load();
    let settings = Settings::load(room.path())?;
    Ok(action_cost::estimate(
        &setup,
        &costs,
        agents.iter().map(|&agent| action_cost::Delegate {
            agent,
            name: names.show(agent),
            free: None,
            model: settings.model(agent),
            effort: settings.effort(agent),
        }),
        task,
        ask,
        Utc::now(),
    ))
}

/// The leader's note on a delegate-or-do choice, kept with the job: its reason, its guess of the
/// session left and its own windows now, to compare later with what happened.
pub fn decision(
    setup: Option<&Setup>,
    ask: action_cost::Ask,
    reason: Option<&str>,
) -> serde_json::Value {
    let leader = setup.and_then(Setup::leader);
    let windows: Vec<_> = leader
        .map(|leader| {
            leader
                .quota
                .windows
                .iter()
                .map(|window| {
                    serde_json::json!({
                        "name": window.name,
                        "used": window.used.to_string(),
                        "resets_at": window.resets_at,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    serde_json::json!({
        "at": Utc::now(),
        "leader": leader.map(|leader| &leader.quota.agent),
        "reason": reason,
        "session_hours": ask.session_hours,
        "windows": windows,
    })
}

/// Capture the estimate inputs before a call adds any of its own usage.
pub fn estimate_inputs(room: &Room, client: Option<&str>) -> Result<(Setup, Vec<CostEntry>)> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let rules = Rules::load(home.as_deref(), room.path());
    let mut setup = setup(room, client, &rules, false)?;
    setup.quota_history = roomia_core::jobs::Jobs::new(room).quota_history()?;
    Ok((setup, room.cost_history()?))
}

/// The leader's posture now and the rules behind it, without the briefing text.
pub fn posture(room: &Room, client: Option<&str>) -> Result<(Posture, Rules)> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let rules = Rules::load(home.as_deref(), room.path());
    let setup = setup(room, client, &rules, true)?;
    Ok((posture::assess(&setup, &rules, Utc::now()), rules))
}

pub(crate) fn runtime_status(
    room: &Room,
    agents: &[instances::Instance],
) -> (Option<LocalStatus>, Option<worker::Status>) {
    let local = agents
        .iter()
        .any(|agent| agent.adapter.name() == "local" && agent.installed(room))
        .then(|| Local::default().status(room).ok())
        .flatten();
    (local, worker::status(room).ok())
}

/// The posture and the briefing text for the leader of `room`.
pub fn brief(room: &Room, client: Option<&str>) -> Result<(Posture, String)> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let rules = Rules::load(home.as_deref(), room.path());
    let setup = setup(room, client, &rules, false)?;
    let now = Utc::now();
    let posture = posture::assess(&setup, &rules, now);
    let text = posture::briefing(&setup, &posture, &rules, now);
    Ok((posture, text))
}

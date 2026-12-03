//! Gathers the room's setup for the leader's posture and briefing (`roomia_core::posture`).

use std::{env, path::PathBuf};

use anyhow::Result;
use chrono::Utc;
use roomia_core::{
    action_cost,
    posture::{self, Account, Posture, Rules, Setup},
    quota::{self, Budgets},
    room::{CostEntry, Room},
    route::Settings,
};

use crate::instances;

/// Installed accounts, plus the leader's own even when the room never calls it. `client` is the
/// MCP client name, which tells the leader's adapter; its config dir comes from the environment
/// the client started roomia with (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`).
pub fn setup(room: &Room, client: Option<&str>, rules: &Rules) -> Result<Setup> {
    let settings = Settings::load(room.path())?;
    let instances = instances::quota_instances(room.path(), &settings, None)?;
    let budgets = Budgets::load()?;
    let named = rules.leader.as_deref().and_then(|name| {
        instances
            .iter()
            .find(|instance| instance.name == name || instance.account_name() == name)
    });
    let adapter = named
        .map(|instance| instance.adapter.name())
        .or_else(|| client.and_then(posture::leader_adapter));
    let leader_key = named
        .map(instances::Instance::quota_key)
        .or_else(|| adapter.map(|adapter| (adapter, quota::account_dir(adapter, None))));
    let mut accounts = Vec::<(Account, bool, _)>::new();
    for instance in &instances {
        let key = instance.quota_key();
        let free = posture::is_free(
            instance.adapter.name(),
            None,
            settings.model(&instance.name),
        );
        let installed = instance.installed(room);
        if let Some((account, seen, _)) = accounts.iter_mut().find(|(_, _, other)| *other == key) {
            account.agents.push(instance.name.clone());
            account.free &= free || is_free_plan(&account.quota, instance.adapter.name());
            *seen |= installed;
            continue;
        }
        let quota = instance.quota(room.path(), &settings, &budgets);
        let free = free || is_free_plan(&quota, instance.adapter.name());
        accounts.push((
            Account {
                quota,
                agents: vec![instance.name.clone()],
                free,
                leader: Some(&key) == leader_key.as_ref(),
            },
            installed,
            key,
        ));
    }
    let mut accounts: Vec<_> = accounts
        .into_iter()
        .filter(|(account, installed, _)| account.leader || *installed)
        .map(|(account, _, _)| account)
        .collect();
    if !accounts.iter().any(|account| account.leader)
        && let Some((adapter, dir)) = leader_key
        && let Some(home) = env::var_os("HOME").map(PathBuf::from)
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
        quota.agent = dir
            .as_deref()
            .and_then(|dir| instances::registered_name(adapter, dir))
            .unwrap_or_else(|| adapter.to_owned());
        accounts.insert(
            0,
            Account {
                agents: vec![quota.agent.clone()],
                quota,
                free: false,
                leader: true,
            },
        );
    }
    Ok(Setup {
        accounts,
        leader_adapter: adapter.map(str::to_owned),
    })
}

fn is_free_plan(quota: &quota::Quota, adapter: &str) -> bool {
    posture::is_free(adapter, quota.plan.as_deref(), None)
}

/// A few lines comparing "do it yourself" with "delegate to" each of `agents`, from this room's
/// job history and the paying accounts' windows (`roomia_core::action_cost`).
pub fn estimate(room: &Room, client: Option<&str>, agents: &[&str], task: &str) -> Result<String> {
    let (setup, costs) = estimate_inputs(room, client)?;
    Ok(action_cost::estimate(
        &setup,
        &costs,
        agents,
        task,
        Utc::now(),
    ))
}

/// Capture the estimate inputs before a call adds any of its own usage.
pub fn estimate_inputs(room: &Room, client: Option<&str>) -> Result<(Setup, Vec<CostEntry>)> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let rules = Rules::load(home.as_deref(), room.path());
    Ok((setup(room, client, &rules)?, room.cost_history()?))
}

/// The leader's posture now and the rules behind it, without the briefing text.
pub fn posture(room: &Room, client: Option<&str>) -> Result<(Posture, Rules)> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let rules = Rules::load(home.as_deref(), room.path());
    let setup = setup(room, client, &rules)?;
    Ok((posture::assess(&setup, &rules, Utc::now()), rules))
}

/// The posture and the briefing text for the leader of `room`.
pub fn brief(room: &Room, client: Option<&str>) -> Result<(Posture, String)> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let rules = Rules::load(home.as_deref(), room.path());
    let setup = setup(room, client, &rules)?;
    let now = Utc::now();
    let posture = posture::assess(&setup, &rules, now);
    let text = posture::briefing(&setup, &posture, &rules, now);
    Ok((posture, text))
}

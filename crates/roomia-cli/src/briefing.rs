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
    let budgets = Budgets::load()?;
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
                free,
                leader,
                primary,
            },
            key,
        ));
    }
    let mut accounts: Vec<_> = accounts.into_iter().map(|(account, _)| account).collect();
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
        accounts.insert(
            0,
            Account {
                name: names.show(&quota.agent).to_owned(),
                agents: vec![quota.agent.clone()],
                quota,
                free: false,
                leader: true,
                primary: false,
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
        agents.iter().map(|&agent| (agent, None)),
        task,
        Utc::now(),
    ))
}

/// Capture the estimate inputs before a call adds any of its own usage.
pub fn estimate_inputs(room: &Room, client: Option<&str>) -> Result<(Setup, Vec<CostEntry>)> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let rules = Rules::load(home.as_deref(), room.path());
    Ok((setup(room, client, &rules, false)?, room.cost_history()?))
}

/// The leader's posture now and the rules behind it, without the briefing text.
pub fn posture(room: &Room, client: Option<&str>) -> Result<(Posture, Rules)> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let rules = Rules::load(home.as_deref(), room.path());
    let setup = setup(room, client, &rules, true)?;
    Ok((posture::assess(&setup, &rules, Utc::now()), rules))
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

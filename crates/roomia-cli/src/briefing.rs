//! Gathers the room's setup for the leader's posture and briefing (`roomia_core::posture`).

use std::{
    env,
    path::{Path, PathBuf},
};

use anyhow::Result;
use chrono::Utc;
use roomia_core::{
    action_cost, burn, events, instances,
    posture::{self, Account, Posture, Rules, Setup},
    quota::{self, Budgets},
    room::{CostEntry, Room},
    route::Settings,
    spend,
    view::{self, Mode},
};

use roomia_core::names::Names;

use crate::account;

/// A delegated account's id, its agents in this room and its reading history, for spend without
/// job (`roomia_core::spend`).
struct Watched {
    account: String,
    agents: Vec<String>,
    samples: Vec<burn::Sample>,
}

/// Installed accounts, plus the leader's own even when the room never calls it. Unless
/// `leader_only`, each other account's reading joins its history and is returned as watched.
fn setup(
    room: &Room,
    client: Option<&str>,
    rules: &Rules,
    leader_only: bool,
) -> Result<(Setup, Vec<Watched>)> {
    let settings = Settings::load(room.path())?;
    let call_defaults = roomia_core::settings::SettingsFile::load_default()
        .map(|file| file.settings().call_defaults.clone())
        .unwrap_or_default();
    let instances = instances::quota_instances(room.path(), &settings, None)?;
    let budgets = Budgets::load(Some(room.path()));
    let names = Names::load();
    let (leader, leader_issue) = match instances::leader(
        room.path(),
        &settings,
        rules,
        client.and_then(posture::leader_adapter),
    ) {
        Ok(leader) => (leader, None),
        Err(error) => (None, Some(error.to_string())),
    };
    let leader_key = leader.as_ref().map(instances::Instance::quota_key);
    let mut accounts = Vec::<(Account, _)>::new();
    for instance in &instances {
        let key = instance.quota_key();
        let leader = Some(&key) == leader_key.as_ref();
        if !leader && (leader_only || !instance.installed(room)) {
            continue;
        }
        let free = posture::is_free(
            instance.adapter().name(),
            None,
            settings.default_model(instance.account_name(), &call_defaults),
        );
        if let Some((account, _)) = accounts.iter_mut().find(|(_, other)| *other == key) {
            account.agents.push(instance.name().to_owned());
            account.free &= free || is_free_plan(&account.quota, instance.adapter().name());
            continue;
        }
        let quota = instance.quota(room.path(), &settings, &budgets);
        let free = free || is_free_plan(&quota, instance.adapter().name());
        let primary = instance.dir().is_none()
            && quota::primary_dir(instance.adapter().name()).is_some()
            && account::preference(instance.adapter().name()).len() > 1;
        accounts.push((
            Account {
                name: names.show(&quota.agent).to_owned(),
                quota,
                agents: vec![instance.name().to_owned()],
                config_dir: quota::account_dir(instance.adapter().name(), key.1.as_deref()),
                free,
                leader,
                primary,
            },
            key,
        ));
    }
    let home = env::var_os("HOME").map(PathBuf::from);
    let watched: Vec<_> = match (&home, leader_only) {
        (Some(home), false) => accounts
            .iter()
            .filter(|(account, _)| !account.leader)
            .map(|(account, (adapter, dir))| {
                let path = burn::path(home, adapter, dir.as_deref());
                let _ = burn::record(&path, &account.quota);
                Watched {
                    account: account.quota.agent.clone(),
                    agents: account.agents.clone(),
                    samples: burn::load(&path),
                }
            })
            .collect(),
        _ => Vec::new(),
    };
    let mut accounts: Vec<_> = accounts.into_iter().map(|(account, _)| account).collect();
    let (local_status, worker_status) = if leader_only {
        (None, None)
    } else {
        view::runtime(room, &instances, Mode::Refresh)
    };
    let now = Utc::now();
    let mut providers = std::collections::BTreeMap::new();
    for account in &accounts {
        let Some(instance) = instances.iter().find(|instance| {
            instance.adapter().name() == "opencode"
                && account.agents.first().map(String::as_str) == Some(instance.name())
        }) else {
            continue;
        };
        let mut config = roomia_core::adapter::Config::default();
        instance.configure(&mut config);
        let found = quota::opencode_providers(&config, room.path(), now);
        if !found.is_empty() {
            providers.insert(account.quota.agent.clone(), found);
        }
    }
    // OpenCode exposes one window per provider row: the briefing then names the limited
    // providers instead of marking the whole account limited.
    for account in &mut accounts {
        if let Some(found) = providers.get(&account.quota.agent) {
            account.quota.windows = found
                .iter()
                .map(|provider| provider.briefing_window(now))
                .collect();
        }
    }
    let history = home
        .as_deref()
        .zip(leader_key.as_ref())
        .map(|(home, (adapter, dir))| burn::path(home, adapter, dir.as_deref()));
    if !accounts.iter().any(|account| account.leader)
        && let Some(leader) = &leader
    {
        let quota = leader.quota(room.path(), &settings, &budgets);
        accounts.insert(
            0,
            Account {
                name: names.show(&quota.agent).to_owned(),
                config_dir: leader.quota_key().1,
                free: is_free_plan(&quota, leader.adapter().name()),
                quota,
                agents: Vec::new(),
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
    let setup = Setup {
        accounts,
        leader_adapter: leader.map(|leader| leader.adapter().name().to_owned()),
        leader_issue,
        local_status,
        worker_status,
        leader_readings,
        providers,
        ..Setup::default()
    };
    Ok((setup, watched))
}

/// The briefing's warning line on spend without job of `watched` in the last day, after
/// finding and keeping new entries; `None` when there is none.
fn spend_line(room: &Room, watched: &[Watched], now: chrono::DateTime<Utc>) -> Option<String> {
    let home = env::var_os("HOME").map(PathBuf::from)?;
    if watched.is_empty() {
        return None;
    }
    let since = now - chrono::TimeDelta::hours(spend::SHOW_HOURS + 1);
    let spans = spend::spans(room.path(), since);
    for account in watched {
        spend::detect(
            &home,
            &account.account,
            &account.agents,
            &account.samples,
            &spans,
            now,
        );
    }
    let ids: Vec<_> = watched
        .iter()
        .map(|account| account.account.clone())
        .collect();
    let names = Names::load();
    let kept = spend::load(&spend::path(&home));
    let recent = spend::recent(&kept, &ids, now);
    // Queue only the newest rises, in chronological order for the inbox.
    let newest: Vec<_> = recent.iter().take(spend::SHOW_MAX).rev().copied().collect();
    let _ = events::append(
        room.path(),
        events::spend(&newest, |id| names.show(id).to_owned()),
    );
    spend::briefing_line(&recent, |id| names.show(id).to_owned())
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
    let call_defaults = roomia_core::settings::SettingsFile::load_default()
        .map(|file| file.settings().call_defaults.clone())
        .unwrap_or_default();
    Ok(action_cost::estimate(
        &setup,
        &costs,
        agents.iter().map(|&agent| action_cost::Delegate {
            agent,
            name: names.show(agent),
            free: None,
            model: settings.default_model(agent, &call_defaults),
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
    let (mut setup, _) = setup(room, client, &rules, false)?;
    if let Some(leader) = setup.leader()
        && setup.leader_adapter.as_deref() == Some("claude")
        && let Some(home) = home.as_deref()
    {
        let key = roomia_core::leader_usage::account_key(leader.config_dir.as_deref());
        setup.leader_usage = roomia_core::leader_usage::for_room(
            home,
            room.path(),
            Utc::now(),
            Some((&key, &setup.leader_readings)),
        );
    }
    setup.quota_history = roomia_core::jobs::Jobs::new(room).quota_history()?;
    Ok((setup, room.cost_history()?))
}

/// The posture rules behind the leader's briefing and reminders: an untrusted room's
/// `[posture]` advice strings stay unread, since they are room-authored text.
fn rules(home: Option<&Path>, room: &Room) -> Rules {
    // An unreadable trust state counts as untrusted.
    if roomia_core::trust::is_trusted(room).unwrap_or(false) {
        Rules::load(home, room.path())
    } else {
        Rules::load_untrusted(home, room.path())
    }
}

/// The leader's posture now and the rules behind it, without the briefing text.
pub fn posture(room: &Room, client: Option<&str>) -> Result<(Posture, Rules)> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let rules = rules(home.as_deref(), room);
    let (setup, _) = setup(room, client, &rules, true)?;
    Ok((posture::assess(&setup, &rules, Utc::now()), rules))
}

/// The posture and the briefing text for the leader of `room`.
pub fn brief(room: &Room, client: Option<&str>) -> Result<(Posture, String)> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let rules = rules(home.as_deref(), room);
    let (setup, watched) = setup(room, client, &rules, false)?;
    let now = Utc::now();
    let posture = posture::assess(&setup, &rules, now);
    let mut text = posture::briefing(&setup, &posture, &rules, now);
    if let Some(line) = spend_line(room, &watched, now) {
        text.push('\n');
        text.push_str(&line);
    }
    let vault = roomia_core::vault::Vault::at(room.path(), &room.workspace());
    if let Ok(proposed) = vault.proposed_decisions_count()
        && proposed > 0
    {
        text.push_str(&format!(
            "\nVault: {proposed} proposed decision{} waiting; ask the person, then `roomia note status SLUG... accepted|rejected` (list: `roomia note list --status proposed`).",
            if proposed == 1 { "" } else { "s" }
        ));
    }
    Ok((posture, text))
}

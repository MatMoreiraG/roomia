use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read},
    os::unix::fs::OpenOptionsExt,
};

use anyhow::Result;
use chrono::Utc;
use roomia_core::{
    quota::{Budgets, Quota},
    roles,
    room::Room,
    route::{Settings, valid_agent_name},
};
use serde_json::{Value, json};

use crate::instances::{self, Instance};

const MAX_LINES: usize = 25;
const OWN_ACCOUNTS: &str =
    "Use accounts you own. Each instance with a separate login is for one of your own accounts.";

fn card(adapter: &str) -> Option<&'static str> {
    Some(match adapter {
        "agy" => include_str!("../../roomia-core/agents/agy.md"),
        "claude" => include_str!("../../roomia-core/agents/claude.md"),
        "codex" => include_str!("../../roomia-core/agents/codex.md"),
        "local" => include_str!("../../roomia-core/agents/local.md"),
        "opencode" => include_str!("../../roomia-core/agents/opencode.md"),
        _ => return None,
    })
}

fn summary(card: &str) -> &str {
    card.lines()
        .next()
        .and_then(|line| line.strip_prefix("summary: "))
        .unwrap_or("No manual card is available.")
}

fn quota_state(quota: &Quota) -> String {
    if quota.windows.is_empty() {
        return quota.plan.as_deref().unwrap_or("unknown").into();
    }
    quota
        .windows
        .iter()
        .map(|window| {
            if let Some(limit) = quota.limits.for_window(window) {
                limit.display(window)
            } else {
                format!("{} {}", window.name, quota.display(window, Utc::now()))
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn room_notes(room: &Room, name: &str) -> Option<File> {
    let path = room
        .path()
        .join("agents")
        .join(format!("{name}.md"))
        .canonicalize()
        .ok()?;
    if !path.starts_with(room.path()) {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

pub fn read(room: &Room, name: Option<&str>) -> Result<Value> {
    let settings = Settings::load(room.path())?;
    let policy = roles::Policy::load(room)?;
    let Some(name) = name else {
        let agents = instances::all(room, &settings)?;
        let quotas = instances::quotas(room.path(), &settings, &agents)?;
        let entries = agents
            .iter()
            .map(|agent| {
                let adapter = agent.adapter.name();
                let quota = quotas
                    .iter()
                    .find(|quota| quota.agents.contains(&agent.name))
                    .map(|quota| quota_state(&quota.quota));
                json!({
                    "agent": agent.name,
                    "adapter": adapter,
                    "label": settings.label(&agent.name),
                    "summary": summary(card(adapter).unwrap_or_default()),
                    "roles": settings.agent_roles(&agent.name, &policy).ok(),
                    "quota": quota,
                })
            })
            .collect::<Vec<_>>();
        return Ok(json!({"agents": entries}));
    };
    let agent = valid_agent_name(name)
        .then(|| Instance::resolve(room, &settings, name).ok())
        .flatten();
    let Some(agent) = agent else {
        return Ok(json!({"agent": name, "card": summary("")}));
    };
    let card = card(agent.adapter.name()).unwrap_or_default();
    let quota = agent.quota(room.path(), &settings, &Budgets::load()?);
    let mut lines: Vec<_> = card
        .lines()
        .take(MAX_LINES - 3)
        .map(str::to_owned)
        .collect();
    lines.push(OWN_ACCOUNTS.into());
    if let Some(file) = room_notes(room, name) {
        let mut notes = BufReader::new(file.take(4096))
            .lines()
            .map_while(Result::ok)
            .peekable();
        if notes.peek().is_some() {
            lines.push("## Room notes".into());
            lines.extend(notes.take(MAX_LINES - lines.len()));
        }
    }
    Ok(json!({
        "agent": name, "label": settings.label(name), "card": lines.join("\n"),
        "quota": quota_state(&quota)
    }))
}

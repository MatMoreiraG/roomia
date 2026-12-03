use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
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

/// Lines kept from the bundled card.
const CARD_LINES: usize = 22;
/// The bundled card plus the notes; user and room notes share what the card leaves.
const MAX_LINES: usize = 40;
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

/// The notes file `<dir>/agents/<name>.md`, if it is a regular file that stays inside `dir`.
fn notes_file(dir: &Path, name: &str) -> Option<File> {
    let dir = dir.canonicalize().ok()?;
    let path = dir
        .join("agents")
        .join(format!("{name}.md"))
        .canonicalize()
        .ok()?;
    if !path.starts_with(&dir) {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

/// Appends a notes section, cut to the line budget; an empty or missing file adds nothing.
fn push_notes(lines: &mut Vec<String>, title: &str, file: Option<File>) {
    let Some(file) = file else { return };
    let mut notes = BufReader::new(file.take(4096))
        .lines()
        .map_while(Result::ok)
        .peekable();
    if notes.peek().is_some() && lines.len() + 1 < MAX_LINES {
        lines.push(title.into());
        lines.extend(notes.take(MAX_LINES - lines.len()));
    }
}

/// The card for one agent: the bundled text, then the user's notes from
/// `~/.config/roomia/agents/<name>.md` (seen in every room), then this room's notes.
fn compose(card: &str, user: Option<&Path>, room: &Path, name: &str) -> String {
    let mut lines: Vec<_> = card.lines().take(CARD_LINES).map(str::to_owned).collect();
    lines.push(OWN_ACCOUNTS.into());
    push_notes(
        &mut lines,
        "## Your notes",
        user.and_then(|dir| notes_file(dir, name)),
    );
    push_notes(&mut lines, "## Room notes", notes_file(room, name));
    lines.join("\n")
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
    let user = roomia_core::quota::config_root();
    let card = compose(card, user.as_deref(), room.path(), name);
    Ok(json!({
        "agent": name, "label": settings.label(name), "card": card,
        "quota": quota_state(&quota)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_notes(dir: &Path, name: &str, text: &str) {
        fs::create_dir_all(dir.join("agents")).unwrap();
        fs::write(dir.join("agents").join(format!("{name}.md")), text).unwrap();
    }

    #[test]
    fn card_includes_user_notes_before_room_notes() {
        let root = tempfile::tempdir().unwrap();
        let (user, room) = (root.path().join("user"), root.path().join("room"));
        write_notes(&user, "claude2", "slow on big diffs");
        write_notes(&room, "claude2", "knows this repo");
        let card = compose("summary: test", Some(&user), &room, "claude2");
        let user_at = card.find("## Your notes\nslow on big diffs").unwrap();
        let room_at = card.find("## Room notes\nknows this repo").unwrap();
        assert!(user_at < room_at, "{card}");
    }

    #[test]
    fn missing_notes_add_nothing_and_long_notes_stay_in_budget() {
        let root = tempfile::tempdir().unwrap();
        let (user, room) = (root.path().join("user"), root.path().join("room"));
        fs::create_dir_all(&room).unwrap();
        let card = compose("summary: test", Some(&user), &room, "codex");
        assert!(!card.contains("notes"), "{card}");
        write_notes(&user, "codex", &"line\n".repeat(100));
        write_notes(&room, "codex", "room line");
        let card = compose("summary: test", Some(&user), &room, "codex");
        assert_eq!(card.lines().count(), MAX_LINES);
        assert!(!card.contains("## Room notes"), "{card}");
    }

    #[test]
    fn notes_outside_the_dir_are_ignored() {
        let root = tempfile::tempdir().unwrap();
        let (user, room) = (root.path().join("user"), root.path().join("room"));
        fs::create_dir_all(user.join("agents")).unwrap();
        fs::write(root.path().join("secret.md"), "secret").unwrap();
        std::os::unix::fs::symlink(root.path().join("secret.md"), user.join("agents/codex.md"))
            .unwrap();
        let card = compose("summary: test", Some(&user), &room, "codex");
        assert!(!card.contains("secret"), "{card}");
    }
}

use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use anyhow::Result;
use chrono::Utc;
use roomia_core::{
    adapter::Effort,
    lessons::{self, LESSON_CHARS},
    quota::{Budgets, Quota},
    roles,
    room::Room,
    route::{Settings, valid_agent_name},
};
use serde_json::{Value, json};

use crate::{
    choices::Choices,
    instances::{self, Instance},
};

/// Lines kept from the bundled card.
const CARD_LINES: usize = 22;
/// Newest lessons shown on the card.
const CARD_LESSONS: usize = 8;
/// The bundled card plus the notes; user and room notes share what the card leaves.
const MAX_LINES: usize = 40;
/// Pseudo agent name whose manual is the leader's own card; it is never callable.
const LEADER: &str = "leader";
const OWN_ACCOUNTS: &str =
    "Use accounts you own. Each instance with a separate login is for one of your own accounts.";
const TEST_COUNTS: &str = "\"Tests pass\" is not a result: a sandbox can skip tests. Ask for passed, \
     failed and ignored/skipped counts; job_result shows `tests` when the reply quotes cargo's \
     `test result:` lines.";

fn card(adapter: &str) -> Option<&'static str> {
    Some(match adapter {
        "agy" => include_str!("../../roomia-core/agents/agy.md"),
        "claude" => include_str!("../../roomia-core/agents/claude.md"),
        "codex" => include_str!("../../roomia-core/agents/codex.md"),
        "copilot" => include_str!("../../roomia-core/agents/copilot.md"),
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
    agents_file(dir, &format!("{name}.md"))
}

/// The lessons the leader noted about an agent after its jobs, `<dir>/agents/<name>.lessons.md`.
fn lessons_file(dir: &Path, name: &str) -> Option<File> {
    agents_file(dir, &format!("{name}.lessons.md"))
}

fn agents_file(dir: &Path, file: &str) -> Option<File> {
    let dir = dir.canonicalize().ok()?;
    let path = dir.join("agents").join(file).canonicalize().ok()?;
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

/// Appends a notes section, cut so the card stays within `budget` lines; an empty or missing
/// file adds nothing.
fn push_notes(lines: &mut Vec<String>, title: &str, file: Option<File>, budget: usize) {
    let Some(file) = file else { return };
    let mut notes = BufReader::new(file.take(4096))
        .lines()
        .map_while(Result::ok)
        .peekable();
    if notes.peek().is_some() && lines.len() + 1 < budget {
        lines.push(title.into());
        lines.extend(notes.take(budget - lines.len()));
    }
}

/// The newest lessons in `file`, oldest first.
fn newest_lessons(file: Option<File>) -> Vec<String> {
    let Some(file) = file else {
        return Vec::new();
    };
    let lessons: Vec<String> = BufReader::new(file.take(lessons::FILE_BYTES))
        .lines()
        .map_while(Result::ok)
        .filter(|line| !line.trim().is_empty())
        .collect();
    lessons[lessons.len().saturating_sub(CARD_LESSONS)..]
        .iter()
        .map(|line| lessons::display(line))
        .collect()
}

/// The card for one agent: the bundled text, then the user's notes from
/// `~/.config/roomia/agents/<name>.md` and the newest lessons from `<name>.lessons.md` there
/// (both seen in every room), then this room's notes. The user's notes leave room for the
/// lessons.
fn compose(card: &str, user: Option<&Path>, room: &Path, name: &str) -> String {
    let mut lines: Vec<_> = card.lines().take(CARD_LINES).map(str::to_owned).collect();
    lines.push(OWN_ACCOUNTS.into());
    lines.push(TEST_COUNTS.into());
    let lessons = newest_lessons(user.and_then(|dir| lessons_file(dir, name)));
    let reserved = if lessons.is_empty() {
        0
    } else {
        lessons.len() + 1
    };
    push_notes(
        &mut lines,
        "## Your notes",
        user.and_then(|dir| notes_file(dir, name)),
        MAX_LINES - reserved,
    );
    if !lessons.is_empty() && lines.len() + 1 < MAX_LINES {
        lines.push("## Lessons from past jobs".into());
        let left = MAX_LINES - lines.len();
        lines.extend(lessons.into_iter().take(left));
    }
    push_notes(
        &mut lines,
        "## Room notes",
        notes_file(room, name),
        MAX_LINES,
    );
    lines.join("\n")
}

/// Records what a job taught about an agent in the user's config, so the agent's card shows it
/// in every room. Only the leader or the user may write it.
pub fn add_lesson(room: &Room, name: &str, lesson: &str) -> Result<Value> {
    anyhow::ensure!(
        std::env::var_os("ROOMIA_ROLE").is_none(),
        "only the room leader or user can note lessons"
    );
    let settings = Settings::load(room.path())?;
    anyhow::ensure!(valid_agent_name(name), "unknown agent {name}");
    let agent = Instance::resolve(room, &settings, name)?;
    let lesson: String = lesson
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(LESSON_CHARS)
        .collect();
    anyhow::ensure!(!lesson.is_empty(), "the lesson is empty");
    lessons::add_judgment(&agent.name, &lesson)?;
    Ok(json!({"ok": true, "agent": name, "lesson": lesson}))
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
    if name == LEADER {
        return Ok(
            json!({"agent": LEADER, "card": include_str!("../../roomia-core/agents/leader.md")}),
        );
    }
    let agent = valid_agent_name(name)
        .then(|| Instance::resolve(room, &settings, name).ok())
        .flatten();
    let Some(agent) = agent else {
        return Ok(json!({"agent": name, "card": summary("")}));
    };
    let card = card(agent.adapter.name()).unwrap_or_default();
    let quota = agent.quota(room.path(), &settings, &Budgets::load(Some(room.path())));
    let user = roomia_core::quota::config_root();
    let card = compose(card, user.as_deref(), room.path(), &agent.name);
    let choices = Choices::load(&agent, &settings);
    let rules = settings
        .agent_roles(
            if settings.adapter(&agent.name).is_some() {
                &agent.name
            } else {
                agent.adapter.name()
            },
            &policy,
        )
        .ok();
    let max = rules
        .as_ref()
        .and_then(|rules| policy.capabilities(&rules.default_role).ok())
        .map_or(Effort::Max, |capabilities| capabilities.max_effort);
    let model = settings.model(&agent.name);
    Ok(json!({
        "agent": name, "label": settings.label(name), "card": card,
        "quota": quota_state(&quota),
        "quota_policy": "At ask, ask the user to rerun the call in their terminal with roomia call --confirm-quota. At cap, Roomia refuses or stops the call. Run roomia limits for effective levels.",
        "model": model, "models": choices.models(),
        "efforts": choices.efforts(model, max).into_iter().map(|effort| effort.name()).collect::<Vec<_>>(),
        "roles": rules,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomia_core::lessons::{KEPT_LESSONS, write_judgment as write_lesson};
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
        assert!(card.contains("failed and ignored/skipped counts"), "{card}");
        write_notes(&user, "codex", &"line\n".repeat(100));
        write_notes(&room, "codex", "room line");
        let card = compose("summary: test", Some(&user), &room, "codex");
        assert_eq!(card.lines().count(), MAX_LINES);
        assert!(!card.contains("## Room notes"), "{card}");
    }

    #[test]
    fn lessons_show_the_newest_and_keep_room_after_long_notes() {
        let root = tempfile::tempdir().unwrap();
        let (user, room) = (root.path().join("user"), root.path().join("room"));
        fs::create_dir_all(&room).unwrap();
        for index in 0..12 {
            write_lesson(&user.join("agents"), "claude3", &format!("lesson {index}")).unwrap();
        }
        let card = compose("summary: test", Some(&user), &room, "claude3");
        assert!(card.contains("## Lessons from past jobs"), "{card}");
        assert!(
            card.contains(": lesson 11") && card.contains(": lesson 4"),
            "{card}"
        );
        assert!(!card.contains(": lesson 3\n"), "{card}");
        // Long user notes still leave the newest lessons on the card.
        write_notes(&user, "claude3", &"line\n".repeat(100));
        let card = compose("summary: test", Some(&user), &room, "claude3");
        assert_eq!(card.lines().count(), MAX_LINES);
        assert!(card.ends_with(": lesson 11"), "{card}");
        // The file keeps only the newest lessons.
        for index in 0..KEPT_LESSONS {
            write_lesson(&user.join("agents"), "claude3", &format!("more {index}")).unwrap();
        }
        let text = fs::read_to_string(user.join("agents/claude3.lessons.md")).unwrap();
        assert_eq!(text.lines().count(), KEPT_LESSONS);
        assert!(!text.contains("lesson 11"));
    }

    #[test]
    fn newest_lessons_survive_a_full_file_of_multibyte_text() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let prefix = "𐐀".repeat(LESSON_CHARS - 3);
        for index in 0..KEPT_LESSONS {
            write_lesson(dir, "codex", &format!("{prefix} {index:02}")).unwrap();
        }
        let path = dir.join("codex.lessons.md");
        assert!(path.metadata().unwrap().len() > 64 * 1024);
        let lessons = newest_lessons(Some(File::open(path).unwrap()));
        assert_eq!(lessons.len(), CARD_LESSONS);
        assert!(lessons[0].ends_with(" 92"));
        assert!(lessons[7].ends_with(" 99"));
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

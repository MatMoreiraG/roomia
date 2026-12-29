use super::*;

pub(super) fn instructions(room: &Room, connection: &Connection) -> String {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let config = roomia_core::statusline::Config::load(home.as_deref(), room.path());
    let mut text = INSTRUCTIONS.to_owned();
    if connection.claude_channel() {
        text.push_str(job_channel::INSTRUCTION);
    } else if config.on_finish_report {
        text.push_str("\nRoomia cannot wake an idle leader.");
    }
    if config.on_finish_report {
        text.push_str(ON_FINISH);
    }
    if !connection.called_agent {
        let program = leader_program(room, connection.client().as_deref());
        let cards = manual::startup_cards(room, program.as_deref());
        // The startup cards count as a read of each agent at session start (issues 142, 256).
        let reads = cards
            .iter()
            .filter_map(|section| {
                let name = card_name(section)?;
                let body = card_body(section)?;
                Some((name.to_owned(), roomia_core::card_reads::hash_card(body)))
            })
            .collect::<Vec<_>>();
        let _ = roomia_core::card_reads::record(
            room.path(),
            &connection.session,
            reads
                .iter()
                .map(|(name, hash)| (name.as_str(), hash.as_str())),
            Utc::now(),
        );
        for card in cards {
            text.push_str(&card);
        }
    }
    // Room-authored text stays out until the room is trusted; an unreadable trust state counts
    // as untrusted.
    if !trust::is_trusted(room).unwrap_or(false) {
        text.push_str("\n\n");
        text.push_str(UNTRUSTED_ROOM);
    }
    // A setup that cannot be read must not keep the leader from connecting.
    if let Some(briefing) = connection.brief(room) {
        text.push_str("\n\n");
        text.push_str(&briefing);
    }
    text
}

/// The agent a startup card section is about (`leader` for the leader card).
fn card_name(card: &str) -> Option<&str> {
    if card.contains("<roomia-leader-card>") {
        return Some("leader");
    }
    let rest = card.split_once("<roomia-agent-card name=\"")?.1;
    Some(rest.split_once('"')?.0)
}

/// The card text inside a startup card section, without its wrapper tags.
fn card_body(section: &str) -> Option<&str> {
    if let Some((_, rest)) = section.split_once("<roomia-leader-card>\n") {
        return rest.strip_suffix("</roomia-leader-card>");
    }
    let (_, rest) = section.split_once("<roomia-agent-card name=\"")?;
    let (_, body) = rest.split_once(">\n")?;
    body.strip_suffix("\n</roomia-agent-card>")
}

/// The program (`claude`, `codex`, ...) of the leader this server or command serves, resolved
/// from `ROOMIA_LEADER`, the room's configured leader or the MCP client's adapter. `None` when
/// no leader resolves; the leader card then carries no wake instruction.
fn leader_program(room: &Room, client: Option<&str>) -> Option<String> {
    let settings = Settings::load(room.path()).ok()?;
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let rules = if trust::is_trusted(room).unwrap_or(false) {
        posture::Rules::load(home.as_deref(), room.path())
    } else {
        posture::Rules::load_untrusted(home.as_deref(), room.path())
    };
    instances::leader(
        room.path(),
        &settings,
        &rules,
        client.and_then(posture::leader_adapter),
    )
    .ok()
    .flatten()
    .map(|leader| leader.adapter().name().to_owned())
}

pub(crate) fn startup_sections(room: &Room) -> Vec<String> {
    startup_sections_for(room, leader_program(room, None).as_deref())
}

/// Startup sections for the leader `program` names; `None` adds no wake instruction. `roomia
/// lead` passes its own service, since `ROOMIA_LEADER` is only set in the CLI's environment.
pub(crate) fn startup_sections_for(room: &Room, program: Option<&str>) -> Vec<String> {
    let mut sections = vec![INSTRUCTIONS.to_owned()];
    sections.extend(manual::startup_cards(room, program));
    if !trust::is_trusted(room).unwrap_or(false) {
        sections.push(format!("\n\n{UNTRUSTED_ROOM}"));
    }
    sections
}

pub(super) fn prompts() -> Vec<Value> {
    vec![
        json!({
            "name": "lead",
            "title": "Lead the room",
            "description": "The leader playbook: how to run this room and delegate to agents.",
            "arguments": []
        }),
        json!({
            "name": "handoff",
            "title": "Hand a task to Gemini",
            "description": "Have the user run a task in Gemini themselves via gemini_handoff.",
            "arguments": [{"name": "task", "description": "What Gemini should do.", "required": false}]
        }),
    ]
}

pub(super) fn prompt(
    room: &Room,
    params: &Value,
    connection: &Connection,
) -> Result<Value, String> {
    let text = match params["name"].as_str() {
        Some("lead") => instructions(room, connection),
        Some("handoff") => {
            let task_arg = match params.get("arguments") {
                None => None,
                Some(Value::Object(args)) => args.get("task"),
                Some(_) => return Err("arguments must be an object".into()),
            };
            let task = match task_arg {
                None => None,
                Some(Value::String(task)) if task.trim().is_empty() => {
                    return Err("handoff task must not be empty".into());
                }
                Some(Value::String(task)) => Some(task.as_str()),
                Some(_) => return Err("task must be a string".into()),
            };
            let mut text = String::from(
                "The user wants to run this task in Gemini themselves. Call gemini_handoff with the task, then show its returned message to the user verbatim. Roomia tracks the handoff until the result file appears; read it with job_result.",
            );
            match task {
                Some(task) => text.push_str(&format!("\n\nTask:\n{task}")),
                None => text.push_str(
                    "\n\nAsk the user for the task first if the conversation does not already say what it is.",
                ),
            }
            text
        }
        Some(name) => return Err(format!("Unknown prompt: {name}")),
        None => return Err("expected a prompt name".into()),
    };
    Ok(json!({
        "messages": [{"role": "user", "content": {"type": "text", "text": text}}]
    }))
}

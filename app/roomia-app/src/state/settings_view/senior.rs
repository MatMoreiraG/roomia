use super::*;

/// An edit held back until the user answers the senior-without-sandbox question.
#[derive(Clone, Debug, PartialEq)]
pub enum PendingEdit {
    Routing(MiscAction),
    Room(RoomAction),
    /// routing.toml or room.toml changed outside the app: nothing of the user's to save.
    Disk,
}

/// Whose sandbox the edit puts in question.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SeniorScope {
    Agent(String),
    AllAgents,
}

const ROLE_KEYS: [&str; 4] = ["role", "default_role", "max_role", "roles"];

/// `(agent, key)` of a routing role row (`routing.AGENT.role` and its siblings).
fn role_row(key: &str) -> Option<(&str, &str)> {
    let (agent, field) = key.strip_prefix("routing.")?.split_once('.')?;
    ROLE_KEYS.contains(&field).then_some((agent, field))
}

impl PendingEdit {
    /// Which edits can give an agent a senior ceiling: a role row of one agent, the room's
    /// `[roles] senior` switch turned on, or a change already on disk.
    pub fn senior_scope(&self) -> Option<SeniorScope> {
        match self {
            PendingEdit::Routing(action) => {
                role_row(&action.key).map(|(agent, _)| SeniorScope::Agent(agent.to_owned()))
            }
            PendingEdit::Room(RoomAction::Set(key, toml::Value::Boolean(true)))
                if *key == roles::SENIOR_SWITCH =>
            {
                Some(SeniorScope::AllAgents)
            }
            PendingEdit::Disk => Some(SeniorScope::AllAgents),
            _ => None,
        }
    }
}

/// The question on screen: which agents, where the edit is in the dialog.
#[derive(Clone, Debug, PartialEq)]
pub struct SeniorPrompt {
    pub edit: PendingEdit,
    pub agents: Vec<String>,
    pub dialog: SeniorConfirmation,
    /// The room files the edit was made on; the save refuses when they changed since.
    pub seen: Option<Seen>,
}

impl SeniorPrompt {
    pub fn new(edit: PendingEdit, agents: Vec<String>, seen: Option<Seen>) -> Self {
        Self {
            edit,
            agents,
            dialog: SeniorConfirmation::new(),
            seen,
        }
    }
}

/// `text` with one routing key set (or removed), read the way the room reads routing.toml.
pub(super) fn routing_with(
    text: &str,
    agent: &str,
    field: &str,
    value: Option<&toml::Value>,
) -> anyhow::Result<String> {
    let mut document: toml_edit::DocumentMut = text.parse().context("reading routing.toml")?;
    roles::canonicalize_routing(document.as_table_mut());
    if value.is_some() {
        route::link_unlisted_account(&mut document, agent)?;
    }
    let table = document
        .as_table_mut()
        .entry(agent)
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .with_context(|| format!("routing.toml: {agent} is not a table"))?;
    match value {
        Some(value) => {
            let value: toml_edit::Value = value.to_string().parse()?;
            table.insert(field, toml_edit::Item::Value(value));
            if field == "role" {
                roles::drop_legacy_role_keys(table);
            }
        }
        None => {
            table.remove(field);
        }
    }
    Ok(document.to_string())
}

/// The routing and role policy the room would have once `edit` is saved, with the sandbox of
/// `sandbox_on` agents required.
fn proposed_state(
    room: &Path,
    seen: &Seen,
    edit: &PendingEdit,
    sandbox_on: &[String],
) -> anyhow::Result<(route::Settings, roles::Policy)> {
    let mut text = seen.routing_text().to_owned();
    if let PendingEdit::Routing(action) = edit
        && let Some((agent, field)) = role_row(&action.key)
    {
        text = routing_with(&text, agent, field, action.value.as_ref())?;
    }
    let required = toml::Value::String("required".into());
    for agent in sandbox_on {
        text = routing_with(&text, agent, "sandbox", Some(&required))?;
    }
    let routing = route::Settings::parse_at(&text, room)?;
    let mut policy = roles::Policy::load(&Room::open(room)?)?;
    if let PendingEdit::Room(RoomAction::Set(_, toml::Value::Boolean(on))) = edit {
        policy.senior = *on;
    }
    Ok((routing, policy))
}

/// The agents the edit would leave senior without a sandbox and without a recorded
/// confirmation. Empty: save as usual.
pub fn senior_gate(room: &Path, seen: &Seen, edit: &PendingEdit) -> anyhow::Result<Vec<String>> {
    let Some(scope) = edit.senior_scope() else {
        return Ok(Vec::new());
    };
    let (routing, policy) = proposed_state(room, seen, edit, &[])?;
    let candidates = match scope {
        SeniorScope::Agent(agent) => vec![agent],
        SeniorScope::AllAgents => {
            sandbox_ack::senior_without_sandbox(&routing, &policy, policy.trusted)
        }
    };
    let room = Room::open(room)?;
    let mut agents = Vec::new();
    for agent in candidates {
        if sandbox_ack::needs_confirmation(&agent, &room, &routing, &policy)? {
            agents.push(agent);
        }
    }
    Ok(agents)
}

/// A fingerprint of the two room files, to ask about one change once.
pub fn senior_stamp(room: &Path) -> anyhow::Result<String> {
    use std::hash::{Hash, Hasher};
    let seen = Seen::read(room)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (room, seen.room_text(), seen.routing_text()).hash(&mut hasher);
    Ok(format!("{:016x}", hasher.finish()))
}

fn record_difference(room: &Path) -> anyhow::Result<()> {
    if let Some(profile) = leader::room_profile_of(room)? {
        let difference = custom::compare(room, &profile, account_dir)?;
        custom::record(room, &difference)?;
    }
    Ok(())
}

fn save_pending(room: &Path, seen: &Seen, edit: &PendingEdit) -> anyhow::Result<()> {
    match edit {
        PendingEdit::Disk => Ok(()),
        PendingEdit::Routing(action) => {
            match &action.value {
                Some(value) => {
                    custom::set_one(room, &action.key, value.clone(), seen, custom::BY_APP)?;
                }
                None => {
                    custom::unset_routing(room, &action.key, seen, custom::BY_APP)?;
                }
            }
            Ok(())
        }
        PendingEdit::Room(RoomAction::Set(key, value)) => {
            custom::set_one(room, key, value.clone(), seen, custom::BY_APP)?;
            Ok(())
        }
        PendingEdit::Room(other) => Err(anyhow!("{} waits for no confirmation", other.label())),
    }
}

/// Carries out what the dialog decided. `seen` is the room as the edit was made on (`None`: read
/// it now). Cancelled touches nothing. Turning the sandbox on writes each agent's `sandbox` row
/// as required, then the held edit, each against files read just before. Continuing without it
/// records the user's confirmation with core, then saves the held edit.
pub fn run_senior(
    room: &Path,
    seen: Option<Seen>,
    prompt: &SeniorPrompt,
    outcome: Outcome,
) -> anyhow::Result<()> {
    if outcome == Outcome::Cancelled {
        return Ok(());
    }
    let mut first = seen;
    let mut next = || -> anyhow::Result<Seen> {
        match first.take() {
            Some(seen) => Ok(seen),
            None => Seen::read(room),
        }
    };
    match outcome {
        Outcome::Cancelled => {}
        Outcome::SeniorWithSandbox => {
            let required = toml::Value::String("required".into());
            for agent in &prompt.agents {
                let key = format!("routing.{agent}.sandbox");
                custom::set_one(room, &key, required.clone(), &next()?, custom::BY_APP)?;
            }
            save_pending(room, &next()?, &prompt.edit)?;
        }
        Outcome::SeniorWithoutSandbox => {
            let seen = next()?;
            let (routing, policy) = proposed_state(room, &seen, &prompt.edit, &[])?;
            let opened = Room::open(room)?;
            for agent in &prompt.agents {
                sandbox_ack::confirm(agent, &opened, &routing, &policy)?;
            }
            save_pending(room, &seen, &prompt.edit)?;
        }
    }
    record_difference(room)
}

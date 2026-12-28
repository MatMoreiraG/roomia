//! The 'leader may change' checkbox (#67, part 2).
//!
//! A profile marks settings with `leader_may_change = ["room.chairs", "routing.claude.weight"]`.
//! The leader may change a marked setting at any time ([`change`]): roomia writes the new value
//! to the room file every reader uses (room.toml, or routing.toml for `routing.AGENT.KEY`),
//! checks the file with the room's readers, and appends what, when, why and by whom to the
//! room's [`LOG`]. The room still follows its profile: [`super::custom`] does not count a marked
//! setting as a custom difference. An unmarked setting is fixed and the attempt is refused with
//! the reason ('room.chairs is fixed by profile X').
//!
//! Only reversible settings are offered ([`never_offered`]): quota, folder trust, the sandbox and
//! the senior switch (`roles.senior`), commit or push permission (an agent's role, its CLI
//! arguments and the merge rules that land commits), `[tests]`, the workspace path and the leader
//! itself never are, and a profile that marks one is refused.

use roomia_platform::fs::FileLock as _;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{Profile, ROOM_TABLES, check_room_settings, edit_item, room_profile};
use crate::{roles, room::atomic_write, route::Settings};

/// The room's log of leader changes and resets, one JSON object per line.
pub const LOG: &str = "profile-changes.jsonl";
/// The longest reason kept with a change.
pub const MAX_REASON: usize = 300;

const QUOTA: &str = "quota is never offered: spending an account window cannot be undone";
const TRUST: &str = "folder trust, the sandbox and the senior role are never offered: they are \
                     the user's trust choices";
const PERMISSION: &str = "commit or push permission is never offered: what a role or an agent \
                          may do stays fixed by the profile";
const MERGE: &str = "commit or push permission is never offered: the merge rules decide how \
                     commits land";
const ROOM_OWNED: &str = "it is not part of a profile";
const MEMBERS: &str = "the agents in the room and the description are not offered";
const RESERVATION: &str =
    "the agent reservation is changed with `roomia pin`, not by a profile setting";

/// Role settings the leader may be offered: budgets of time, effort and tokens.
const ROLE_BUDGETS: [&str; 4] = ["max_time", "max_effort", "max_tokens", "hard_max_tokens"];
/// Merge settings the leader may be offered: how tests run, not how commits land.
const MERGE_TESTS: [&str; 4] = [
    "test_timeout",
    "retry_failed_test",
    "max_retests",
    "excerpt_lines",
];

/// Why `setting` can never be marked 'leader may change', or `None` when it can be.
pub fn never_offered(setting: &str) -> Option<&'static str> {
    let setting = roles::current_setting(setting);
    let parts: Vec<&str> = setting.split('.').collect();
    match parts.as_slice() {
        ["agents" | "description"] => Some(MEMBERS),
        ["limits", ..] | ["accounts", ..] => Some(QUOTA),
        [
            "routing",
            _,
            "limits" | "plan" | "monthly_cap" | "pace_credits" | "overage",
            ..,
        ] => Some(QUOTA),
        ["routing", _, "pinned"] => Some(RESERVATION),
        ["tests", ..] | ["workspace", "path"] | ["posture", "leader"] | ["profile", ..] => {
            Some(ROOM_OWNED)
        }
        ["routing", _, "config_dir" | "adapter"] => Some(ROOM_OWNED),
        ["sandbox", ..] | ["protect", ..] | ["merge", "sandbox_tests"] => Some(TRUST),
        ["routing", _, "sandbox"] | ["roles", "senior"] | ["roles", "senior", "enabled"] => {
            Some(TRUST)
        }
        // Role tables from before #98 load but do nothing; their budgets stay markable so old
        // profiles still load.
        ["roles", _, key] if !ROLE_BUDGETS.contains(key) => Some(PERMISSION),
        ["roles", ..] if parts.len() != 3 => Some(PERMISSION),
        [
            "routing",
            _,
            "role"
            | "default_role"
            | "max_role"
            | "lock_role"
            | "roles"
            | "args"
            | "allow_connected_apps"
            | "conversation"
            | "conversation_round_trips"
            | "conversation_on_limit",
        ] => Some(PERMISSION),
        ["merge", key] if !MERGE_TESTS.contains(key) => Some(MERGE),
        _ => None,
    }
}

/// The file a setting lives in, and its keys there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RoomFile {
    Room,
    Routing,
}

impl RoomFile {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Room => "room.toml",
            Self::Routing => "routing.toml",
        }
    }

    pub(crate) fn canonicalize(self, document: &mut toml_edit::DocumentMut) {
        match self {
            Self::Room => roles::canonicalize_room(document),
            Self::Routing => roles::canonicalize_routing(document.as_table_mut()),
        }
    }

    pub(crate) fn document(self, text: &str) -> Result<toml_edit::DocumentMut> {
        let mut document = text.parse()?;
        self.canonicalize(&mut document);
        Ok(document)
    }
}

/// Where `setting` lives: room.toml for the room tables, routing.toml for `routing.AGENT.KEY`.
pub(crate) fn target(setting: &str) -> Result<(RoomFile, Vec<String>)> {
    let setting = roles::current_setting(setting);
    let parts: Vec<String> = setting.split('.').map(str::to_owned).collect();
    ensure!(
        parts.iter().all(|part| !part.is_empty()) && parts.len() >= 2,
        "{setting:?} is not a setting: name one such as room.chairs or routing.claude.weight"
    );
    if parts[0] == "routing" {
        ensure!(
            parts.len() == 3
                || matches!(
                    parts
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .as_slice(),
                    ["routing", _, "limits", "five_hour" | "weekly"]
                ),
            "{setting:?} is not a setting: an agent's setting is routing.AGENT.KEY"
        );
        return Ok((RoomFile::Routing, parts[1..].to_vec()));
    }
    // `[admission]` is in no profile, but the user sets it in the room's own room.toml.
    ensure!(
        ROOM_TABLES.contains(&parts[0].as_str()) || parts[0] == "admission",
        "{setting:?} is not a setting: it starts with routing or a room table ({})",
        ROOM_TABLES.join(", ")
    );
    Ok((RoomFile::Room, parts))
}

pub(crate) fn lookup<'a, S: AsRef<str>>(
    table: &'a toml::Table,
    keys: &[S],
) -> Option<&'a toml::Value> {
    let (last, parents) = keys.split_last()?;
    let mut table = table;
    for key in parents {
        table = table.get(key.as_ref())?.as_table()?;
    }
    let value = table.get(last.as_ref())?;
    if last.as_ref() == "senior"
        && parents.len() == 1
        && parents[0].as_ref() == "roles"
        && let Some(table) = value.as_table()
    {
        return table.get("enabled");
    }
    Some(value)
}

/// Checks a profile's marks: each names one offered setting the profile gives a value.
pub(super) fn check_marks(
    marks: &[String],
    room: &toml::Table,
    routing: &toml::Table,
) -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for setting in marks {
        ensure!(
            seen.insert(setting),
            "leader_may_change names {setting} twice"
        );
        if let Some(reason) = never_offered(setting) {
            bail!("leader_may_change names {setting}, which is never offered: {reason}");
        }
        let (file, keys) =
            target(setting).with_context(|| format!("leader_may_change names {setting:?}"))?;
        let table = match file {
            RoomFile::Room => room,
            RoomFile::Routing => routing,
        };
        match lookup(table, &keys) {
            None => bail!(
                "leader_may_change names {setting}, which the profile does not set; give it a \
                 value next to its mark"
            ),
            Some(toml::Value::Table(_)) => bail!(
                "leader_may_change names {setting}, a table; mark one setting such as \
                 {setting}.KEY"
            ),
            Some(_) => {}
        }
    }
    Ok(())
}

/// One line of the room's [`LOG`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Change {
    pub at: DateTime<Utc>,
    pub profile: String,
    pub setting: String,
    /// The value before; `None` when the room file did not set it.
    pub from: Option<serde_json::Value>,
    /// The value after; `None` when the setting was removed from the room file.
    pub to: Option<serde_json::Value>,
    pub reason: String,
    pub by: String,
}

/// A value as typed on the command line: TOML (`3`, `true`, `"x"`, `["a"]`), else a string.
pub fn value_from_text(text: &str) -> toml::Value {
    toml::from_str::<toml::Table>(&format!("value = {text}"))
        .ok()
        .and_then(|mut table| table.remove("value"))
        .unwrap_or_else(|| toml::Value::String(text.to_owned()))
}

/// A value from a JSON tool call.
pub fn value_from_json(value: &serde_json::Value) -> Result<toml::Value> {
    ensure!(!value.is_null(), "value must not be null");
    toml::Value::try_from(value).context("value cannot be written as a room setting")
}

fn json(value: &toml::Value) -> Option<serde_json::Value> {
    serde_json::to_value(value).ok()
}

/// Opens the room's log, locked, so changes and resets do not interleave.
pub(crate) fn lock_log(room: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(room.join(LOG))
        .with_context(|| format!("opening {}", room.join(LOG).display()))?;
    file.lock_file()?;
    Ok(file)
}

pub(crate) fn append(log: &mut File, change: &Change) -> Result<()> {
    let mut line = serde_json::to_string(change)?;
    line.push('\n');
    log.write_all(line.as_bytes())?;
    Ok(())
}

/// The room's log of changes, oldest first. Unreadable lines are skipped.
pub fn history(room: &Path) -> Result<Vec<Change>> {
    let text = match fs::read_to_string(room.join(LOG)) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    Ok(text
        .lines()
        .filter_map(|line| serde_json::from_str::<Change>(line).ok())
        .map(|mut change| {
            change.setting = roles::current_setting(&change.setting).into_owned();
            let mut path = change.setting.split('.');
            if path.next() == Some("routing") && path.next().is_some() {
                let key = path.next();
                for value in [&mut change.from, &mut change.to].into_iter().flatten() {
                    match (key, value) {
                        (
                            Some("role" | "default_role" | "max_role"),
                            serde_json::Value::String(name),
                        ) => {
                            normalize_role_name(name);
                        }
                        (Some("roles"), serde_json::Value::Array(names)) => {
                            for name in names {
                                if let serde_json::Value::String(name) = name {
                                    normalize_role_name(name);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            change
        })
        .collect())
}

fn normalize_role_name(name: &mut String) {
    if let Ok(role) = name.parse::<roles::Role>()
        && role.name() != name
    {
        *name = role.name().into();
    }
}

/// Sets `keys` in a TOML document, adding the tables on the way.
pub(crate) fn set_item(
    document: &mut toml_edit::DocumentMut,
    keys: &[String],
    item: toml_edit::Item,
) -> Result<()> {
    if let [roles, senior, ..] = keys
        && roles == "roles"
        && senior == "senior"
        && let Some(roles) = document
            .get_mut(roles)
            .and_then(toml_edit::Item::as_table_like_mut)
    {
        if keys.len() == 2
            && roles
                .get(senior)
                .is_some_and(toml_edit::Item::is_table_like)
        {
            return set_item(
                document,
                &["roles".into(), "senior".into(), "enabled".into()],
                item,
            );
        }
        if keys.len() > 2 && roles.get(senior).is_some_and(|item| !item.is_table_like()) {
            let switch = roles.remove(senior).expect("senior switch exists");
            let mut table = toml_edit::Table::new();
            table.insert("enabled", switch);
            roles.insert(senior, toml_edit::Item::Table(table));
        }
    }
    let (last, parents) = keys.split_last().context("empty setting")?;
    let mut table: &mut dyn toml_edit::TableLike = document.as_table_mut();
    for key in parents {
        table = table
            .entry(key)
            .or_insert_with(|| {
                let mut table = toml_edit::Table::new();
                table.set_implicit(true);
                toml_edit::Item::Table(table)
            })
            .as_table_like_mut()
            .with_context(|| format!("{key} must be a table"))?;
    }
    table.insert(last, item);
    Ok(())
}

/// Removes `keys` from a TOML document, when present.
pub(crate) fn remove_item(document: &mut toml_edit::DocumentMut, keys: &[String]) {
    if keys == ["roles", "senior"]
        && let Some(table) = document
            .get_mut("roles")
            .and_then(toml_edit::Item::as_table_like_mut)
            .and_then(|roles| roles.get_mut("senior"))
            .and_then(toml_edit::Item::as_table_like_mut)
    {
        table.remove("enabled");
        return;
    }
    let Some((last, parents)) = keys.split_last() else {
        return;
    };
    let mut table: &mut dyn toml_edit::TableLike = document.as_table_mut();
    for key in parents {
        match table.get_mut(key).and_then(|item| item.as_table_like_mut()) {
            Some(inner) => table = inner,
            None => return,
        }
    }
    table.remove(last);
}

/// Runs the readers of `file` over its new text.
pub(crate) fn check_file(file: RoomFile, text: &str, room: &Path) -> Result<()> {
    match file {
        RoomFile::Room => check_room_settings(&toml::from_str(text)?),
        RoomFile::Routing => Settings::parse_at(text, room).map(drop),
    }
    .with_context(|| format!("the new {} would not be valid", file.name()))
}

pub(crate) fn read_file(room: &Path, file: RoomFile) -> Result<String> {
    let path = room.join(file.name());
    match fs::read_to_string(&path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// The reason kept with a change: one line, at most [`MAX_REASON`] characters.
fn reason_line(reason: &str) -> Result<String> {
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    ensure!(
        !reason.is_empty(),
        "give a reason: the change log keeps what, when, why and by whom"
    );
    ensure!(
        reason.chars().count() <= MAX_REASON,
        "the reason is over {MAX_REASON} characters"
    );
    Ok(reason)
}

/// The room's profile, from room.toml `[profile] name`.
pub fn room_profile_of(room: &Path) -> Result<Option<Profile>> {
    let text = read_file(room, RoomFile::Room)?;
    room_profile(&text)
        .context("reading room.toml")?
        .map(|name| Profile::load(&name))
        .transpose()
}

/// The leader changes `setting` to `value` for `reason`. Refused unless the room's profile marks
/// the setting; the change is written to the room file and logged.
pub fn change(
    room: &Path,
    setting: &str,
    value: toml::Value,
    reason: &str,
    by: &str,
) -> Result<Change> {
    let setting = roles::current_setting(setting);
    let setting = setting.as_ref();
    let profile = room_profile_of(room)?.context(
        "this room has no profile, so no setting is marked 'leader may change'; the user edits \
         room.toml",
    )?;
    let name = &profile.name;
    if let Some(why) = never_offered(setting) {
        bail!("{setting} is fixed by profile {name}: {why}");
    }
    if !profile.leader_may_change(setting) {
        let marked = if profile.leader_may_change.is_empty() {
            "it marks no setting".to_owned()
        } else {
            format!(
                "the leader may change {}",
                profile.leader_may_change.join(", ")
            )
        };
        bail!(
            "{setting} is fixed by profile {name} ({marked}). The user can mark it in the \
             profile's leader_may_change, or edit the room file, which makes the room custom"
        );
    }
    ensure!(!value.is_table(), "{setting} takes one value, not a table");
    let reason = reason_line(reason)?;
    let by = by.split_whitespace().collect::<Vec<_>>().join(" ");
    ensure!(!by.is_empty(), "say who makes the change");
    let (file, keys) = target(setting)?;
    let mut log = lock_log(room)?;
    let text = read_file(room, file)?;
    let mut document = file.document(&text)?;
    let current: toml::Table = toml::from_str(&document.to_string())
        .with_context(|| format!("reading {}", room.join(file.name()).display()))?;
    let from = lookup(&current, &keys).cloned();
    set_item(&mut document, &keys, edit_item(&value)?)?;
    file.canonicalize(&mut document);
    let updated = document.to_string();
    check_file(file, &updated, room)?;
    atomic_write(&room.join(file.name()), updated.as_bytes())?;
    let change = Change {
        at: Utc::now(),
        profile: name.clone(),
        setting: setting.to_owned(),
        from: from.as_ref().and_then(json),
        to: json(&value),
        reason,
        by,
    };
    append(&mut log, &change)?;
    Ok(change)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offers_only_reversible_settings() {
        for offered in [
            "room.chairs",
            "workspace.worktrees",
            "calls.timeout",
            "leader.max_unread",
            "roles.senior.max_time",
            "merge.test_timeout",
            "routing.claude.effort",
            "routing.codex.weight",
            "routing.codex.enabled",
        ] {
            assert_eq!(never_offered(offered), None, "{offered}");
        }
        for (never, why) in [
            ("limits.claude.weekly_cap", "quota"),
            ("routing.claude.limits", "quota"),
            ("routing.copilot.monthly_cap", "quota"),
            ("accounts.failover", "quota"),
            ("sandbox.home", "trust"),
            ("protect.paths", "trust"),
            ("merge.sandbox_tests", "trust"),
            ("routing.codex.sandbox", "trust"),
            ("roles.senior", "trust"),
            ("routing.codex.role", "commit or push"),
            ("roles.senior.can", "commit or push"),
            ("roles.junior.shell", "commit or push"),
            ("routing.codex.max_role", "commit or push"),
            ("routing.codex.args", "commit or push"),
            ("merge.land_when_dirty", "commit or push"),
            ("tests.command", "not part of a profile"),
            ("workspace.path", "not part of a profile"),
            ("posture.leader", "not part of a profile"),
            ("agents", "agents"),
        ] {
            let reason = never_offered(never).unwrap_or_else(|| panic!("{never} is offered"));
            assert!(reason.contains(why), "{never}: {reason}");
        }
    }

    #[test]
    fn values_from_text_and_json() -> Result<()> {
        assert_eq!(value_from_text("3"), toml::Value::Integer(3));
        assert_eq!(value_from_text("false"), toml::Value::Boolean(false));
        assert_eq!(value_from_text("opus"), toml::Value::String("opus".into()));
        assert_eq!(
            value_from_text("\"10m\""),
            toml::Value::String("10m".into())
        );
        assert_eq!(value_from_text("10m"), toml::Value::String("10m".into()));
        assert_eq!(
            value_from_json(&serde_json::json!(5))?,
            toml::Value::Integer(5)
        );
        assert!(value_from_json(&serde_json::Value::Null).is_err());
        Ok(())
    }

    #[test]
    fn set_and_remove_keep_the_rest_of_the_file() -> Result<()> {
        let mut document: toml_edit::DocumentMut =
            "# kept\n[room]\nchairs = 4 # four\n[tests]\ncommand = \"x\"\n".parse()?;
        let keys = |setting: &str| target(setting).map(|(_, keys)| keys);
        set_item(&mut document, &keys("room.chairs")?, toml_edit::value(6))?;
        set_item(
            &mut document,
            &keys("roles.senior.max_time")?,
            toml_edit::value("30m"),
        )?;
        let text = document.to_string();
        assert!(text.starts_with("# kept\n[room]\nchairs = 6"), "{text}");
        assert!(
            text.contains("[roles.senior]\nmax_time = \"30m\""),
            "{text}"
        );
        assert!(!text.contains("[roles]\n"), "{text}");
        remove_item(&mut document, &keys("roles.senior.max_time")?);
        remove_item(&mut document, &keys("calls.timeout")?);
        assert!(!document.to_string().contains("max_time"));
        assert!(document.to_string().contains("command = \"x\""));
        Ok(())
    }

    #[test]
    fn target_names_the_file() -> Result<()> {
        assert_eq!(
            target("routing.claude.effort")?,
            (RoomFile::Routing, vec!["claude".into(), "effort".into()])
        );
        assert_eq!(target("room.chairs")?.0, RoomFile::Room);
        for bad in ["chairs", "room.", "routing.claude", "nope.x", ""] {
            assert!(target(bad).is_err(), "{bad}");
        }
        Ok(())
    }
}

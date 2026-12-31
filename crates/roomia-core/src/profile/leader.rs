//! Editing the room files and logging each change (#67, part 2).
//!
//! The pieces [`super::custom`] and other writers share: where a setting lives (room.toml, or routing.toml for
//! `routing.AGENT.KEY`), editing and checking those files, and the room's [`LOG`] of what, when, why and by whom.

use roomia_platform::fs::FileLock as _;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{Profile, ROOM_TABLES, check_room_settings, room_profile};
use crate::{roles, route::Settings};

/// The room's log of setting changes and resets, one JSON object per line.
pub const LOG: &str = "profile-changes.jsonl";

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

/// The room's profile, from room.toml `[profile] name`.
pub fn room_profile_of(room: &Path) -> Result<Option<Profile>> {
    let text = read_file(room, RoomFile::Room)?;
    room_profile(&text)
        .context("reading room.toml")?
        .map(|name| Profile::load(&name))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_from_text() {
        assert_eq!(value_from_text("3"), toml::Value::Integer(3));
        assert_eq!(value_from_text("false"), toml::Value::Boolean(false));
        assert_eq!(value_from_text("opus"), toml::Value::String("opus".into()));
        assert_eq!(
            value_from_text("\"10m\""),
            toml::Value::String("10m".into())
        );
        assert_eq!(value_from_text("10m"), toml::Value::String("10m".into()));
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

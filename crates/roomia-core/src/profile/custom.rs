//! The custom-difference file (#67, part 2).
//!
//! A room made from a profile keeps rendered settings in room.toml and routing.toml, which every reader uses.
//! [`compare`] renders the profile again and compares setting by setting, leaving out what the room owns:
//! `profile` (link to its profile), `[tests]`, `[limits]`, the workspace path (also legacy top-level `workspace`),
//! `[posture] leader`, an agent's `config_dir` and `limits`, and a linked account's `adapter` and `label`; [`reset`]
//! and [`apply`] leave those. A difference in a setting the profile marks 'leader may change' keeps the room on its
//! profile; any other makes it 'profile X (custom)'. [`record`] keeps those differences, and only those, in the
//! room's [`FILE`] (naming the profile it differs from), removed once the room matches again. [`reset`] puts the
//! profile's values into the room files, keeping comments and the link, logs each restored setting, removes
//! [`FILE`]; the profile file is never rewritten.
//!
//! The Settings window edits one setting at a time: [`set_one`] writes a value, [`reset_one`] restores one profile
//! value, [`link`] points the room at another profile keeping its values, [`apply`] points it at a profile and
//! drops every difference. Each logs to `profile-changes.jsonl` and refuses to write when a room file changed on
//! disk since it was read ([`Seen`]). [`profile_text`] is the settings as a new profile ("Save as profile").

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use chrono::Utc;

use super::{
    AccountDir, LEADER_MAY_CHANGE, Profile, edit_item,
    leader::{
        self, Change, RoomFile, check_file, lock_log, lookup, read_file, remove_item, set_item,
        target,
    },
    room_profile,
};
use crate::{room::atomic_write, settings::SaveError};

/// Who a change made in the app's Settings window is logged as.
pub const BY_APP: &str = "user (app)";

/// The room's difference from its profile.
pub const FILE: &str = "profile-custom.toml";

/// One setting whose room value differs from the profile's.
#[derive(Clone, Debug, PartialEq)]
pub struct Setting {
    /// The keys from the top: `["room", "chairs"]` or `["routing", "claude", "weight"]`.
    pub path: Vec<String>,
    /// The profile's value; `None` when the profile does not set it.
    pub profile: Option<toml::Value>,
    /// The room's value; `None` when the room no longer sets it.
    pub room: Option<toml::Value>,
}

impl Setting {
    pub fn name(&self) -> String {
        self.path.join(".")
    }
}

/// A setting's value as TOML, or `(not set)`.
pub fn shown(value: Option<&toml::Value>) -> String {
    value.map_or_else(|| "(not set)".to_owned(), ToString::to_string)
}

#[derive(Debug)]
pub struct Difference {
    pub profile: String,
    /// Fixed settings that differ: these make the room custom.
    pub custom: Vec<Setting>,
    /// Settings the profile lets the leader change that differ: the room still follows it.
    pub leader: Vec<Setting>,
}

impl Difference {
    pub fn is_custom(&self) -> bool {
        !self.custom.is_empty()
    }

    /// `profile X` or `profile X (custom)`.
    pub fn label(&self) -> String {
        let custom = if self.is_custom() { " (custom)" } else { "" };
        format!("profile {}{custom}", self.profile)
    }

    /// The text of [`FILE`]: the profile it links to and only the settings that differ.
    pub fn file_text(&self) -> Result<String> {
        let mut root = toml::Table::new();
        root.insert("profile".into(), toml::Value::String(self.profile.clone()));
        let unset: Vec<toml::Value> = self
            .custom
            .iter()
            .filter(|setting| setting.room.is_none())
            .map(|setting| toml::Value::String(setting.name()))
            .collect();
        if !unset.is_empty() {
            root.insert("unset".into(), toml::Value::Array(unset));
        }
        for setting in &self.custom {
            let Some(value) = &setting.room else {
                continue;
            };
            let (last, parents) = setting.path.split_last().context("empty setting")?;
            let mut table = &mut root;
            for key in parents {
                table = table
                    .entry(key.clone())
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                    .as_table_mut()
                    .context("a setting and a table share a name")?;
            }
            table.insert(last.clone(), value.clone());
        }
        Ok(format!(
            "# How this room differs from profile {}. roomia keeps this file up to date from \
             room.toml and\n# routing.toml (the files the room reads); `roomia profile diff` \
             shows it and\n# `roomia profile reset` puts the profile's values back. unset lists \
             settings the profile\n# sets that the room no longer does.\n{}",
            self.profile,
            toml::to_string(&root)?
        ))
    }
}

/// Settings the comparison leaves out because the room owns them: the profile link (`profile`
/// or `[profile]`), `[languages]`, `[tests]`, `[limits]` (room quota overrides), the workspace path,
/// `[posture] leader`, `[leader] view`, an agent's `config_dir`, `pinned` (#178) and legacy
/// `limits`, and the `adapter` and `label` of an agent table that has a `config_dir` (a linked
/// account, written by `roomia account link`). `linked` names those agents. A reset or apply never
/// rewrites these.
fn owned_by_room(path: &[String], linked: &BTreeSet<String>) -> bool {
    let keys: Vec<&str> = path.iter().map(String::as_str).collect();
    match keys.as_slice() {
        [table, ..] if super::NOT_IN_PROFILES.iter().any(|(name, _)| table == name) => true,
        ["tests", ..]
        | ["limits", ..]
        | ["workspace", "path"]
        | ["posture", "leader"]
        | ["leader", "view"]
        | ["routing", _, "config_dir"]
        | ["routing", _, "pinned"]
        // Nothing reads it any more; rooms made before still hold it.
        | ["routing", _, "tiers"]
        | ["routing", _, "limits", ..] => true,
        ["routing", agent, "adapter" | "label"] => linked.contains(*agent),
        _ => false,
    }
}

/// The agents whose table in `settings` has a `config_dir`.
fn linked_agents(settings: &BTreeMap<Vec<String>, toml::Value>) -> BTreeSet<String> {
    settings
        .keys()
        .filter_map(|path| match path.as_slice() {
            [routing, agent, key] if routing == "routing" && key == "config_dir" => {
                Some(agent.clone())
            }
            _ => None,
        })
        .collect()
}

fn flatten(
    table: &toml::Table,
    prefix: &mut Vec<String>,
    out: &mut BTreeMap<Vec<String>, toml::Value>,
) {
    for (key, value) in table {
        prefix.push(key.clone());
        match value {
            toml::Value::Table(inner) => flatten(inner, prefix, out),
            value => {
                out.insert(prefix.clone(), value.clone());
            }
        }
        prefix.pop();
    }
}

fn workspace_key() -> Vec<String> {
    vec!["workspace".to_owned(), "path".to_owned()]
}

/// Every profile setting a room.toml and routing.toml hold, by path.
fn settings(room: &str, routing: &str) -> Result<BTreeMap<Vec<String>, toml::Value>> {
    let mut out = BTreeMap::new();
    let room = RoomFile::Room.document(room).context("reading room.toml")?;
    flatten(
        &toml::from_str(&room.to_string()).context("reading room.toml")?,
        &mut Vec::new(),
        &mut out,
    );
    // Legacy top-level `workspace = "/path"` is the same setting as `[workspace] path = "/path"`.
    if let Some(legacy) = out.remove(&vec!["workspace".to_owned()]) {
        out.entry(workspace_key()).or_insert(legacy);
    }
    // The senior switch defaults by platform, so a value equal to the default counts as unset:
    // only a value that differs from it makes the room custom, and a reset removes the key
    // instead of writing this machine's default into room.toml.
    let senior: Vec<String> = crate::roles::SENIOR_SWITCH
        .split('.')
        .map(str::to_owned)
        .collect();
    let mut nested = senior.clone();
    nested.push("enabled".into());
    if let Some(switch) = out.remove(&nested) {
        out.insert(senior.clone(), switch);
    }
    if out.get(&senior) == Some(&toml::Value::Boolean(crate::roles::SENIOR_DEFAULT)) {
        out.remove(&senior);
    }
    let routing = RoomFile::Routing
        .document(routing)
        .context("reading routing.toml")?;
    flatten(
        &toml::from_str(&routing.to_string()).context("reading routing.toml")?,
        &mut vec!["routing".to_owned()],
        &mut out,
    );
    Ok(out)
}

/// Compares the room files at `room` with `profile`. `account` looks up the accounts the profile
/// names, as for [`Profile::render`].
pub fn compare(
    room: &Path,
    profile: &Profile,
    account: impl Fn(&str) -> Result<Option<AccountDir>>,
) -> Result<Difference> {
    let rendered = profile.render(room, account)?;
    let mut expected = settings(&rendered.room, &rendered.routing)?;
    let mut actual = settings(
        &read_file(room, RoomFile::Room)?,
        &read_file(room, RoomFile::Routing)?,
    )?;
    let mut linked = linked_agents(&expected);
    linked.extend(linked_agents(&actual));
    expected.retain(|path, _| !owned_by_room(path, &linked));
    actual.retain(|path, _| !owned_by_room(path, &linked));
    let mut difference = Difference {
        profile: profile.name.clone(),
        custom: Vec::new(),
        leader: Vec::new(),
    };
    let mut add = |setting: Setting| {
        if profile.leader_may_change(&setting.name()) {
            difference.leader.push(setting);
        } else {
            difference.custom.push(setting);
        }
    };

    for (path, value) in actual {
        let profile = expected.remove(&path);
        if profile.as_ref() != Some(&value) {
            add(Setting {
                path,
                profile,
                room: Some(value),
            });
        }
    }
    for (path, value) in expected {
        add(Setting {
            path,
            profile: Some(value),
            room: None,
        });
    }
    difference.custom.sort_by(|a, b| a.path.cmp(&b.path));
    difference.leader.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(difference)
}

/// Keeps [`FILE`] in step with `difference`: written when the room is custom, removed when not.
/// Returns whether the file changed.
pub fn record(room: &Path, difference: &Difference) -> Result<bool> {
    let path = room.join(FILE);
    if !difference.is_custom() {
        return match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
        };
    }
    let text = difference.file_text()?;
    if fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) {
        return Ok(false);
    }
    atomic_write(&path, text.as_bytes())?;
    Ok(true)
}

/// Puts the room back on `profile`: every differing setting, fixed or changed by the leader,
/// gets the profile's value again (or is removed when the profile does not set it). Each one is
/// logged; returns them.
pub fn reset(
    room: &Path,
    profile: &Profile,
    account: impl Fn(&str) -> Result<Option<AccountDir>>,
    by: &str,
) -> Result<Vec<Setting>> {
    let mut log = lock_log(room)?;
    let difference = compare(room, profile, account)?;
    let restored: Vec<Setting> = difference
        .custom
        .into_iter()
        .chain(difference.leader)
        .collect();
    write_profile_values(room, &restored)?;
    match fs::remove_file(room.join(FILE)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    log_restored(&mut log, profile, &restored, by)?;
    Ok(restored)
}

/// Writes the profile's value of each setting into the room files (or removes the setting when
/// the profile does not set it), after the room's readers accept the new files.
fn write_profile_values(room: &Path, restored: &[Setting]) -> Result<()> {
    let mut files = Vec::new();
    for file in [RoomFile::Room, RoomFile::Routing] {
        let text = read_file(room, file)?;
        let mut document = file.document(&text)?;
        for setting in restored {
            let routing = setting.path.first().is_some_and(|key| key == "routing");
            let keys = match (file, routing) {
                (RoomFile::Room, false) => &setting.path[..],
                (RoomFile::Routing, true) => &setting.path[1..],
                _ => continue,
            };
            if file == RoomFile::Room {
                drop_legacy_workspace(&mut document, keys);
            }
            match &setting.profile {
                Some(value) => set_item(&mut document, keys, edit_item(value)?)?,
                None => remove_item(&mut document, keys),
            }
        }
        let updated = document.to_string();
        check_file(file, &updated, room)?;
        if updated != text {
            files.push((file, updated));
        }
    }
    for (file, text) in files {
        atomic_write(&room.join(file.name()), text.as_bytes())?;
    }
    Ok(())
}

fn json(value: Option<&toml::Value>) -> Option<serde_json::Value> {
    value.and_then(|value| serde_json::to_value(value).ok())
}

fn log_restored(
    log: &mut fs::File,
    profile: &Profile,
    restored: &[Setting],
    by: &str,
) -> Result<()> {
    let at = Utc::now();
    for setting in restored {
        leader::append(
            log,
            &Change {
                at,
                profile: profile.name.clone(),
                setting: setting.name(),
                from: json(setting.room.as_ref()),
                to: json(setting.profile.as_ref()),
                reason: format!("back to profile {}", profile.name),
                by: by.to_owned(),
            },
        )?;
    }
    Ok(())
}

/// The legacy top-level `workspace = "/path"` becomes `[workspace]` before a `workspace.*`
/// setting is written: it is removed, and kept as `path` unless `path` itself is being written.
/// Returns the legacy value when `path` is.
fn drop_legacy_workspace(
    document: &mut toml_edit::DocumentMut,
    keys: &[String],
) -> Option<toml::Value> {
    if keys.first().map(String::as_str) != Some("workspace") {
        return None;
    }
    let legacy = document
        .get("workspace")
        .filter(|item| !item.is_table_like())?;
    let path = legacy.as_str().map(str::to_owned);
    document.remove("workspace");
    let path = path?;
    if keys != ["workspace", "path"] {
        // Cannot fail: the legacy value was just removed, so `workspace` is free for a table.
        let _ = set_item(
            document,
            &["workspace".to_owned(), "path".to_owned()],
            toml_edit::value(path.as_str()),
        );
        return None;
    }
    Some(toml::Value::String(path))
}

/// The room files as a caller read them. The writes below first compare them with the disk and
/// refuse with [`SaveError::ChangedOnDisk`] when either file changed since, so an edit made by
/// hand or by the leader in between is never overwritten.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    room: String,
    routing: String,
}

impl Seen {
    pub fn read(room: &Path) -> Result<Self> {
        Ok(Self {
            room: read_file(room, RoomFile::Room)?,
            routing: read_file(room, RoomFile::Routing)?,
        })
    }

    /// The room.toml text as read.
    pub fn room_text(&self) -> &str {
        &self.room
    }

    /// The routing.toml text as read.
    pub fn routing_text(&self) -> &str {
        &self.routing
    }

    /// Refuses with [`SaveError::ChangedOnDisk`] when a room file changed since the read.
    pub fn check(&self, room: &Path) -> Result<()> {
        if *self != Self::read(room)? {
            return Err(SaveError::ChangedOnDisk.into());
        }
        Ok(())
    }
}

/// Whether `error` is the refusal of a write over a room file changed on disk.
pub fn changed_on_disk(error: &anyhow::Error) -> bool {
    error.downcast_ref::<SaveError>() == Some(&SaveError::ChangedOnDisk)
}

/// The user sets one room setting (`room.chairs`, `routing.claude.weight`) to `value`. The name
/// must be a room setting and the new file must pass the room's readers, so an unknown key or a
/// bad value writes nothing. Logged with the reason 'set in Settings'.
pub fn set_one(
    room: &Path,
    setting: &str,
    value: toml::Value,
    seen: &Seen,
    by: &str,
) -> Result<Change> {
    ensure!(!value.is_table(), "{setting} takes one value, not a table");
    edit_one(room, setting, Some(value), seen, by)
}

/// Removes one routing override so the routing reader's default applies.
pub fn unset_routing(room: &Path, setting: &str, seen: &Seen, by: &str) -> Result<Change> {
    let (file, keys) = target(setting)?;
    ensure!(
        file == RoomFile::Routing && !matches!(keys[1].as_str(), "adapter" | "config_dir"),
        "{setting} is not a routing override"
    );
    edit_one(room, setting, None, seen, by)
}

/// Removes one room.toml setting so its reader's default applies.
pub fn unset_room(room: &Path, setting: &str, seen: &Seen, by: &str) -> Result<Change> {
    let (file, _) = target(setting)?;
    ensure!(file == RoomFile::Room, "{setting} is not a room setting");
    edit_one(room, setting, None, seen, by)
}

fn edit_one(
    room: &Path,
    setting: &str,
    value: Option<toml::Value>,
    seen: &Seen,
    by: &str,
) -> Result<Change> {
    let setting = crate::roles::current_setting(setting);
    let (file, keys) = target(&setting)?;
    let mut log = lock_log(room)?;
    seen.check(room)?;
    let text = read_file(room, file)?;
    let mut document = file.document(&text)?;
    let current: toml::Table = toml::from_str(&document.to_string())
        .with_context(|| format!("reading {}", room.join(file.name()).display()))?;
    let legacy = match file {
        RoomFile::Room => drop_legacy_workspace(&mut document, &keys),
        RoomFile::Routing => None,
    };
    let from = lookup(&current, &keys).cloned().or(legacy);
    if let Some(value) = &value {
        if file == RoomFile::Routing {
            crate::route::link_unlisted_account(&mut document, &keys[0])?;
        }
        set_item(&mut document, &keys, edit_item(value)?)?;
        if file == RoomFile::Routing
            && keys.len() == 2
            && keys[1] == "role"
            && let Some(agent) = document
                .get_mut(&keys[0])
                .and_then(toml_edit::Item::as_table_like_mut)
        {
            crate::roles::drop_legacy_role_keys(agent);
        }
    } else {
        remove_item(&mut document, &keys);
    }
    file.canonicalize(&mut document);
    let updated = document.to_string();
    check_file(file, &updated, room)?;
    if updated != text {
        atomic_write(&room.join(file.name()), updated.as_bytes())?;
    }
    let updated_table: toml::Table = toml::from_str(&updated)?;
    let change = Change {
        at: Utc::now(),
        profile: room_profile(&seen.room)?.unwrap_or_default(),
        setting: setting.into_owned(),
        from: json(from.as_ref()),
        to: json(lookup(&updated_table, &keys)),
        reason: "set in Settings".into(),
        by: by.to_owned(),
    };
    leader::append(&mut log, &change)?;
    Ok(change)
}

/// Puts one setting back to `profile`'s value (removing it when the profile does not set it).
/// Returns the setting, or `None` when the room already matches the profile there.
pub fn reset_one(
    room: &Path,
    profile: &Profile,
    account: impl Fn(&str) -> Result<Option<AccountDir>>,
    setting: &str,
    seen: &Seen,
    by: &str,
) -> Result<Option<Setting>> {
    let setting = crate::roles::current_setting(setting);
    target(&setting)?;
    let mut log = lock_log(room)?;
    seen.check(room)?;
    let difference = compare(room, profile, account)?;
    let Some(found) = difference
        .custom
        .into_iter()
        .chain(difference.leader)
        .find(|found| found.name() == setting)
    else {
        return Ok(None);
    };
    let restored = [found];
    write_profile_values(room, &restored)?;
    log_restored(&mut log, profile, &restored, by)?;
    let [found] = restored;
    Ok(Some(found))
}

/// Points the room to `profile` and keeps every value it has: what differs from the new profile
/// shows as `(custom)`. Logged as the setting `profile.name`.
pub fn link(room: &Path, profile: &Profile, seen: &Seen, by: &str) -> Result<Change> {
    let mut log = lock_log(room)?;
    seen.check(room)?;
    let text = read_file(room, RoomFile::Room)?;
    let from = room_profile(&text)?;
    let mut document = RoomFile::Room.document(&text)?;
    if document
        .get("profile")
        .is_some_and(|item| !item.is_table_like())
    {
        document.remove("profile");
    }
    set_item(
        &mut document,
        &["profile".to_owned(), "name".to_owned()],
        toml_edit::value(profile.name.as_str()),
    )?;
    let updated = document.to_string();
    check_file(RoomFile::Room, &updated, room)?;
    if updated != text {
        atomic_write(&room.join(RoomFile::Room.name()), updated.as_bytes())?;
    }
    let change = Change {
        at: Utc::now(),
        profile: profile.name.clone(),
        setting: "profile.name".into(),
        from: from.map(serde_json::Value::String),
        to: Some(serde_json::Value::String(profile.name.clone())),
        reason: format!("room now on profile {}, keeping its values", profile.name),
        by: by.to_owned(),
    };
    leader::append(&mut log, &change)?;
    Ok(change)
}

/// Points the room to `profile` and puts every one of its values in, dropping the room's
/// differences. Returns the settings it restored.
pub fn apply(
    room: &Path,
    profile: &Profile,
    account: impl Fn(&str) -> Result<Option<AccountDir>>,
    seen: &Seen,
    by: &str,
) -> Result<Vec<Setting>> {
    link(room, profile, seen, by)?;
    reset(room, profile, account, by)
}

/// The room's settings as a profile: `base` (the room's profile) with every difference the room
/// has from it. An account's directory and legacy routing limits are left out, as a profile
/// refuses them; a mark of a setting the room dropped goes with it. The text is checked as a
/// profile.
pub fn profile_text(
    room: &Path,
    base: &Profile,
    account: impl Fn(&str) -> Result<Option<AccountDir>>,
    description: Option<&str>,
) -> Result<String> {
    let difference = compare(room, base, account)?;
    let mut tables = toml::to_string(base.room_table())?.parse()?;
    let mut routing = toml::to_string(base.routing_table())?.parse()?;
    for setting in difference.custom.iter().chain(&difference.leader) {
        let (table, keys) = match setting.path.split_first() {
            Some((first, rest)) if first == "routing" => {
                if rest.len() > 1 && matches!(rest[1].as_str(), "config_dir" | "limits") {
                    continue;
                }
                (&mut routing, rest)
            }
            _ => (&mut tables, &setting.path[..]),
        };
        match &setting.room {
            Some(value) => set_item(table, keys, edit_item(value)?)?,
            None => remove_item(table, keys),
        }
    }
    let tables: toml::Table = toml::from_str(&tables.to_string())?;
    let routing: toml::Table = toml::from_str(&routing.to_string())?;
    let marks: Vec<toml::Value> = base
        .leader_may_change
        .iter()
        .filter(|mark| {
            let keys: Vec<&str> = mark.split('.').collect();
            match keys.split_first() {
                Some((&"routing", rest)) => lookup(&routing, rest).is_some(),
                _ => lookup(&tables, &keys[..]).is_some(),
            }
        })
        .map(|mark| toml::Value::String(mark.clone()))
        .collect();
    let mut root = toml::Table::new();
    if let Some(description) = description.or(base.description.as_deref()) {
        root.insert("description".into(), description.into());
    }
    if let Some(agents) = &base.agents {
        root.insert(
            "agents".into(),
            toml::Value::Array(agents.iter().map(|agent| agent.as_str().into()).collect()),
        );
    }
    root.insert(LEADER_MAY_CHANGE.into(), toml::Value::Array(marks));
    for (key, value) in tables {
        root.insert(key, value);
    }
    if !routing.is_empty() {
        root.insert("routing".into(), toml::Value::Table(routing));
    }
    let text = format!(
        "# Saved from a room on profile {} with the room's own settings. Every setting is fixed\n\
         # unless leader_may_change names it.\n{}",
        base.name,
        toml::to_string(&root)?
    );
    Profile::parse("saved", super::Source::Builtin, &text)?;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Source;

    fn no_accounts(_: &str) -> Result<Option<AccountDir>> {
        Ok(None)
    }

    /// A room made from `text`, as `roomia init` makes it.
    fn room(text: &str) -> Result<(tempfile::TempDir, Profile)> {
        let dir = tempfile::tempdir()?;
        let profile = Profile::parse("mine", Source::Builtin, text)?;
        let rendered = profile.render(dir.path(), no_accounts)?;
        fs::write(dir.path().join("room.toml"), &rendered.room)?;
        fs::write(dir.path().join("routing.toml"), &rendered.routing)?;
        Ok((dir, profile))
    }

    fn edit(path: &Path, from: &str, to: &str) -> Result<()> {
        let text = fs::read_to_string(path)?;
        assert!(text.contains(from), "{from:?} not in {text}");
        fs::write(path, text.replacen(from, to, 1))?;
        Ok(())
    }

    const PROFILE: &str = "leader_may_change = [\"room.chairs\"]\n[room]\nchairs = 2\n\
                           [calls]\ntimeout = \"5m\"\n[routing.codex]\nweight = 4\n";

    #[test]
    fn a_new_room_matches_its_profile() -> Result<()> {
        let (dir, profile) = room(PROFILE)?;
        let difference = compare(dir.path(), &profile, no_accounts)?;
        assert!(difference.custom.is_empty(), "{difference:?}");
        assert!(difference.leader.is_empty(), "{difference:?}");
        assert_eq!(difference.label(), "profile mine");
        assert!(!record(dir.path(), &difference)?);
        assert!(!dir.path().join(FILE).exists());
        Ok(())
    }

    /// Room-owned settings (tests, room quota overrides, the workspace path, the leader posture,
    /// a linked account) never make a room custom, and reset or apply keep them.
    #[test]
    fn room_owned_settings_are_not_custom_and_reset_keeps_them() -> Result<()> {
        let (dir, profile) = room(PROFILE)?;
        let elsewhere = tempfile::tempdir()?;
        let path = dir.path().join("room.toml");
        let text = fs::read_to_string(&path)?;
        fs::write(
            &path,
            format!(
                "{text}\n[tests]\ncommand = \"cargo test\"\n[limits.claude]\nweekly_cap = 50\n\
                 five_hour_cap = 60\n[posture]\nleader = \"claude2\"\n"
            ),
        )?;
        let workspace = format!("path = {:?}", elsewhere.path());
        edit(
            &path,
            "\n[room]\nchairs",
            &format!("\n[workspace]\n{workspace}\n[room]\nchairs"),
        )?;
        let routing = dir.path().join("routing.toml");
        let linked = tempfile::tempdir()?;
        let routing_text = fs::read_to_string(&routing)?;
        fs::write(
            &routing,
            format!(
                "{routing_text}\n[claude2]\nadapter = \"claude\"\nconfig_dir = {:?}\n\
                 label = \"Work\"\n\n[codex.limits]\nweekly = 80\n",
                linked.path()
            ),
        )?;
        // One fixed change so reset has something to do.
        edit(&path, "timeout = \"5m\"", "timeout = \"9m\"")?;
        let difference = compare(dir.path(), &profile, no_accounts)?;
        let names: Vec<String> = difference.custom.iter().map(Setting::name).collect();
        assert_eq!(names, ["calls.timeout"], "{difference:?}");

        let before_room = fs::read_to_string(&path)?;
        let restored = reset(dir.path(), &profile, no_accounts, "user")?;
        assert_eq!(restored.len(), 1, "{restored:?}");
        let after_room = fs::read_to_string(&path)?;
        let after_routing = fs::read_to_string(&routing)?;
        assert_eq!(after_room, before_room.replace("\"9m\"", "\"5m\""));
        for kept in [
            workspace.as_str(),
            "weekly_cap = 50",
            "leader = \"claude2\"",
            "command = \"cargo test\"",
        ] {
            assert!(after_room.contains(kept), "{kept} lost: {after_room}");
        }
        for kept in ["[claude2]", "config_dir", "label = \"Work\"", "weekly = 80"] {
            assert!(after_routing.contains(kept), "{kept} lost: {after_routing}");
        }

        let seen = Seen::read(dir.path())?;
        let restored = apply(dir.path(), &profile, no_accounts, &seen, BY_APP)?;
        assert!(restored.is_empty(), "{restored:?}");
        assert_eq!(fs::read_to_string(&routing)?, after_routing);
        let applied = fs::read_to_string(&path)?;
        assert!(applied.contains(&workspace), "{applied}");
        assert!(applied.contains("weekly_cap = 50"), "{applied}");
        Ok(())
    }

    #[test]
    fn old_room_with_absolute_workspace_equal_to_project_is_not_custom() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = dir.path().join("project");
        let other = dir.path().join("other");
        let room_dir = project.join(".roomia");
        fs::create_dir_all(&room_dir)?;
        fs::create_dir_all(&other)?;
        let profile = Profile::load(crate::profile::STANDARD)?;
        let rendered = profile.render(&room_dir, no_accounts)?;
        let project_abs = roomia_platform::fs::canonicalize(&project)?;

        // Legacy top-level `workspace = "/abs/project"`.
        fs::write(
            room_dir.join("room.toml"),
            format!("workspace = {:?}\n{}", project_abs, rendered.room),
        )?;
        fs::write(room_dir.join("routing.toml"), &rendered.routing)?;
        let difference = compare(&room_dir, &profile, no_accounts)?;
        assert!(!difference.is_custom(), "{difference:?}");
        assert_eq!(difference.label(), "profile standard");

        // Legacy `[workspace] path = "/abs/project"`.
        fs::write(
            room_dir.join("room.toml"),
            format!("{}\n[workspace]\npath = {:?}\n", rendered.room, project_abs),
        )?;
        let difference = compare(&room_dir, &profile, no_accounts)?;
        assert!(!difference.is_custom(), "{difference:?}");

        // A workspace elsewhere is the room's own: not custom, and reset leaves it.
        let other_line = format!(
            "workspace = {:?}\n",
            roomia_platform::fs::canonicalize(&other)?
        );
        fs::write(
            room_dir.join("room.toml"),
            format!("{other_line}{}", rendered.room),
        )?;
        let difference = compare(&room_dir, &profile, no_accounts)?;
        assert!(!difference.is_custom(), "{difference:?}");
        reset(&room_dir, &profile, no_accounts, "user")?;
        let after = fs::read_to_string(room_dir.join("room.toml"))?;
        assert!(after.starts_with(&other_line), "{after}");
        Ok(())
    }

    #[test]
    fn a_fixed_change_makes_the_room_custom_and_reset_goes_back() -> Result<()> {
        let (dir, profile) = room(PROFILE)?;
        let room_toml = dir.path().join("room.toml");
        let routing = dir.path().join("routing.toml");
        let before = (
            fs::read_to_string(&room_toml)?,
            fs::read_to_string(&routing)?,
        );
        edit(&room_toml, "timeout = \"5m\"\n", "")?;
        edit(&room_toml, "chairs = 2", "chairs = 3\n# mine")?;
        let text = fs::read_to_string(&room_toml)?;
        fs::write(&room_toml, format!("{text}[mcp]\nprogress_chars = 100\n"))?;
        edit(&routing, "weight = 4", "weight = 9")?;

        let difference = compare(dir.path(), &profile, no_accounts)?;
        assert_eq!(difference.label(), "profile mine (custom)");
        let names: Vec<String> = difference.custom.iter().map(Setting::name).collect();
        assert_eq!(
            names,
            [
                "calls.timeout",
                "mcp.progress_chars",
                "routing.codex.weight"
            ]
        );
        // room.chairs is marked, so it is the leader's to change.
        assert_eq!(difference.leader.len(), 1);
        assert_eq!(difference.leader[0].name(), "room.chairs");

        assert!(record(dir.path(), &difference)?);
        let file = fs::read_to_string(dir.path().join(FILE))?;
        let stored: toml::Table = toml::from_str(&file)?;
        assert_eq!(stored["profile"].as_str(), Some("mine"));
        assert_eq!(
            stored["unset"],
            toml::Value::Array(vec!["calls.timeout".into()])
        );
        assert_eq!(stored["mcp"]["progress_chars"].as_integer(), Some(100));
        assert_eq!(stored["routing"]["codex"]["weight"].as_integer(), Some(9));
        assert!(stored.get("room").is_none(), "{file}");
        assert!(
            !record(dir.path(), &difference)?,
            "unchanged is not rewritten"
        );

        let restored = reset(dir.path(), &profile, no_accounts, "user")?;
        assert_eq!(restored.len(), 4);
        assert!(!dir.path().join(FILE).exists());
        let difference = compare(dir.path(), &profile, no_accounts)?;
        assert!(difference.custom.is_empty() && difference.leader.is_empty());
        let after = fs::read_to_string(&room_toml)?;
        assert!(after.contains("# mine"), "comments are kept: {after}");
        assert_eq!(fs::read_to_string(&routing)?, before.1);
        let log = leader::history(dir.path())?;
        assert_eq!(log.len(), 4);
        assert!(log.iter().all(|change| change.by == "user"));
        assert_eq!(log[0].reason, "back to profile mine");
        Ok(())
    }

    fn custom_names(dir: &Path, profile: &Profile) -> Result<Vec<String>> {
        Ok(compare(dir, profile, no_accounts)?
            .custom
            .iter()
            .map(Setting::name)
            .collect())
    }

    #[test]
    fn set_one_makes_a_setting_custom_and_reset_one_puts_it_back() -> Result<()> {
        let (dir, profile) = room(PROFILE)?;
        let room_toml = dir.path().join("room.toml");
        fs::write(
            &room_toml,
            format!("# mine\n{}", fs::read_to_string(&room_toml)?),
        )?;
        let seen = Seen::read(dir.path())?;
        let change = set_one(
            dir.path(),
            "calls.timeout",
            toml::Value::String("7m".into()),
            &seen,
            BY_APP,
        )?;
        assert_eq!(change.from, Some(serde_json::json!("5m")));
        assert_eq!(change.to, Some(serde_json::json!("7m")));
        assert_eq!(change.profile, "mine");
        assert_eq!(custom_names(dir.path(), &profile)?, ["calls.timeout"]);
        let seen = Seen::read(dir.path())?;
        set_one(
            dir.path(),
            "routing.codex.weight",
            toml::Value::Integer(7),
            &seen,
            BY_APP,
        )?;
        assert_eq!(
            custom_names(dir.path(), &profile)?,
            ["calls.timeout", "routing.codex.weight"]
        );

        let seen = Seen::read(dir.path())?;
        let restored = reset_one(
            dir.path(),
            &profile,
            no_accounts,
            "calls.timeout",
            &seen,
            BY_APP,
        )?
        .context("calls.timeout differed")?;
        assert_eq!(restored.profile, Some(toml::Value::String("5m".into())));
        let names = custom_names(dir.path(), &profile)?;
        assert_eq!(names, ["routing.codex.weight"]);
        let text = fs::read_to_string(&room_toml)?;
        assert!(text.starts_with("# mine\n"), "comments are kept: {text}");
        // A setting that already matches is left alone.
        let seen = Seen::read(dir.path())?;
        let same = reset_one(
            dir.path(),
            &profile,
            no_accounts,
            "room.chairs",
            &seen,
            BY_APP,
        )?;
        assert!(same.is_none());

        let log = leader::history(dir.path())?;
        assert_eq!(log.len(), 3);
        assert!(log.iter().all(|change| change.by == BY_APP));
        assert_eq!(log[2].setting, "calls.timeout");
        assert_eq!(log[2].reason, "back to profile mine");
        Ok(())
    }

    #[test]
    fn set_one_refuses_unknown_settings_and_bad_values() -> Result<()> {
        let (dir, _) = room(PROFILE)?;
        let before = Seen::read(dir.path())?;
        for (setting, value) in [
            ("room.chair", toml::Value::Integer(2)),
            ("nope.x", toml::Value::Integer(2)),
            ("profile.name", toml::Value::String("other".into())),
            ("room.chairs", toml::Value::Integer(0)),
            ("calls.timeout", toml::Value::String("soon".into())),
        ] {
            let refused = set_one(dir.path(), setting, value, &before, BY_APP);
            assert!(refused.is_err(), "{setting}");
        }
        assert_eq!(Seen::read(dir.path())?, before);
        assert!(leader::history(dir.path())?.is_empty());
        Ok(())
    }

    #[test]
    fn routing_cap_edits_validate_and_preserve_the_other_window() -> Result<()> {
        let (dir, _) = room(PROFILE)?;
        let room = dir.path();
        let key = "routing.codex.limits.weekly";
        let seen = Seen::read(room)?;
        assert!(set_one(room, key, toml::Value::Integer(101), &seen, BY_APP).is_err());
        set_one(room, key, toml::Value::Integer(80), &seen, BY_APP)?;
        let error = unset_routing(room, key, &seen, BY_APP).unwrap_err();
        assert!(changed_on_disk(&error));
        let seen = Seen::read(room)?;
        set_one(
            room,
            "routing.codex.limits.five_hour",
            toml::Value::Integer(70),
            &seen,
            BY_APP,
        )?;
        let seen = Seen::read(room)?;
        unset_routing(room, key, &seen, BY_APP)?;
        let after = Seen::read(room)?;
        assert!(after.routing_text().contains("five_hour = 70"));
        assert!(!after.routing_text().contains("weekly = 80"));
        Ok(())
    }

    #[test]
    fn writes_refuse_an_edit_made_on_disk_since_the_read() -> Result<()> {
        let (dir, profile) = room(PROFILE)?;
        let seen = Seen::read(dir.path())?;
        let routing = dir.path().join("routing.toml");
        edit(&routing, "weight = 4", "weight = 5")?;
        let after_edit = Seen::read(dir.path())?;
        let error = set_one(
            dir.path(),
            "room.chairs",
            toml::Value::Integer(3),
            &seen,
            BY_APP,
        )
        .err()
        .context("should refuse")?;
        assert!(changed_on_disk(&error), "{error:#}");
        let error = reset_one(
            dir.path(),
            &profile,
            no_accounts,
            "routing.codex.weight",
            &seen,
            BY_APP,
        )
        .err()
        .context("should refuse")?;
        assert!(changed_on_disk(&error), "{error:#}");
        let error = link(dir.path(), &profile, &seen, BY_APP)
            .err()
            .context("should refuse")?;
        assert!(changed_on_disk(&error), "{error:#}");
        assert_eq!(Seen::read(dir.path())?, after_edit);
        // Read again, then the change lands on top of the other edit.
        set_one(
            dir.path(),
            "room.chairs",
            toml::Value::Integer(3),
            &after_edit,
            BY_APP,
        )?;
        assert!(fs::read_to_string(&routing)?.contains("weight = 5"));
        Ok(())
    }

    #[test]
    fn link_keeps_the_values_and_apply_drops_the_differences() -> Result<()> {
        let (dir, mine) = room(PROFILE)?;
        let other = Profile::parse(
            "other",
            Source::Builtin,
            "[room]\nchairs = 6\n[routing.codex]\nweight = 4\n",
        )?;
        let seen = Seen::read(dir.path())?;
        let change = link(dir.path(), &other, &seen, BY_APP)?;
        assert_eq!(change.from, Some(serde_json::json!("mine")));
        let text = fs::read_to_string(dir.path().join("room.toml"))?;
        assert_eq!(room_profile(&text)?.as_deref(), Some("other"));
        // The room keeps mine's values, which now differ from other.
        assert_eq!(
            custom_names(dir.path(), &other)?,
            ["calls.timeout", "room.chairs"]
        );

        let seen = Seen::read(dir.path())?;
        let restored = apply(dir.path(), &mine, no_accounts, &seen, BY_APP)?;
        assert!(restored.is_empty(), "{restored:?}");
        let seen = Seen::read(dir.path())?;
        let restored = apply(dir.path(), &other, no_accounts, &seen, BY_APP)?;
        let names: Vec<String> = restored.iter().map(Setting::name).collect();
        assert_eq!(names, ["calls.timeout", "room.chairs"]);
        assert!(!compare(dir.path(), &other, no_accounts)?.is_custom());
        let policy = crate::call_policy::RoomPolicy::load(dir.path())?;
        assert_eq!(policy.chairs, 6);
        Ok(())
    }

    #[test]
    fn save_as_round_trips_vault_settings() -> Result<()> {
        let (dir, base) = room("")?;
        let room_file = dir.path().join("room.toml");
        let text = fs::read_to_string(&room_file)?;
        fs::write(
            &room_file,
            text + r#"
[vault]
garden_daily_tokens = 20000000

[languages.approved]
rust = "cargo check"
"#,
        )?;
        let profiles = tempfile::tempdir()?;
        let path = crate::profile::save_as_in(
            profiles.path(),
            dir.path(),
            &base,
            no_accounts,
            "copy",
            None,
        )?;
        let text = fs::read_to_string(&path)?;
        let saved = Profile::parse("copy", Source::File(path), &text)?;
        assert_eq!(
            saved.room_value("vault.garden_daily_tokens"),
            Some(&toml::Value::Integer(20_000_000))
        );
        let new_room = tempfile::tempdir()?;
        let rendered = saved.render(new_room.path(), no_accounts)?;
        fs::write(new_room.path().join("room.toml"), &rendered.room)?;
        let vault = crate::vault::Vault::at(new_room.path(), new_room.path());
        assert_eq!(vault.garden_daily_tokens(), 20_000_000);
        assert!(!rendered.room.contains("[languages.approved]"));
        Ok(())
    }

    #[test]
    fn save_as_writes_the_room_as_a_profile_it_matches() -> Result<()> {
        let (dir, profile) = room(PROFILE)?;
        let seen = Seen::read(dir.path())?;
        set_one(
            dir.path(),
            "calls.timeout",
            toml::Value::String("9m".into()),
            &seen,
            BY_APP,
        )?;
        let seen = Seen::read(dir.path())?;
        set_one(
            dir.path(),
            "room.chairs",
            toml::Value::Integer(5),
            &seen,
            BY_APP,
        )?;
        let profiles = tempfile::tempdir()?;
        let path = crate::profile::save_as_in(
            profiles.path(),
            dir.path(),
            &profile,
            no_accounts,
            "copy",
            Some("from a room"),
        )?;
        assert_eq!(path, profiles.path().join("copy.toml"));
        let text = fs::read_to_string(&path)?;
        let saved = Profile::parse("copy", Source::File(path.clone()), &text)?;
        assert_eq!(saved.description.as_deref(), Some("from a room"));
        assert_eq!(saved.leader_may_change, ["room.chairs"]);
        assert_eq!(
            saved.room_value("room.chairs"),
            Some(&toml::Value::Integer(5))
        );
        assert_eq!(
            saved.room_value("calls.timeout"),
            Some(&toml::Value::String("9m".into()))
        );
        // The room matches the saved profile.
        let difference = compare(dir.path(), &saved, no_accounts)?;
        assert!(difference.custom.is_empty() && difference.leader.is_empty());
        // A profile is never replaced.
        let again = crate::profile::save_as_in(
            profiles.path(),
            dir.path(),
            &profile,
            no_accounts,
            "copy",
            None,
        );
        assert!(again.is_err());
        assert_eq!(fs::read_to_string(&path)?, text);
        Ok(())
    }
}

//! The custom-difference file (#67, part 2).
//!
//! A room made from a profile keeps the rendered settings in room.toml and routing.toml, which
//! stay the files every reader uses. [`compare`] renders the profile again and compares setting
//! by setting, leaving out only `profile` (the room's link to its profile). `workspace.path`
//! (and the legacy top-level `workspace`) are compared by their resolved paths so an older room
//! whose absolute path matches the project directory shows no `(custom)`. A difference in a
//! setting the profile marks 'leader may change' keeps the room on its profile; any other makes
//! it 'profile X (custom)'. [`record`] keeps those differences, and only those, in the room's
//! [`FILE`], which names the profile it differs from; it is removed once the room matches again.
//! [`reset`] is the way back: it puts the profile's values into the room files, keeping their
//! comments and the profile link, logs each setting it restored and removes [`FILE`]. The profile
//! file is never rewritten.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use chrono::Utc;

use super::{
    AccountDir, Profile, edit_item,
    leader::{self, Change, RoomFile, check_file, lock_log, read_file, remove_item, set_item},
};
use crate::room::atomic_write;

/// The room's difference from its profile.
pub const FILE: &str = "profile-custom.toml";

/// One setting whose room value differs from the profile's.
#[derive(Clone, Debug, PartialEq)]
pub struct Setting {
    /// The keys from the top: `["room", "chairs"]` or `["routing", "claude", "model"]`.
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

/// Settings the comparison leaves out: only the profile link itself (`profile` or `[profile]`).
fn owned_by_room(path: &[String]) -> bool {
    matches!(path.first().map(String::as_str), Some("profile"))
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
    flatten(
        &toml::from_str(room).context("reading room.toml")?,
        &mut Vec::new(),
        &mut out,
    );
    // Legacy top-level `workspace = "/path"` is the same setting as `[workspace] path = "/path"`.
    if let Some(legacy) = out.remove(&vec!["workspace".to_owned()]) {
        out.entry(workspace_key()).or_insert(legacy);
    }
    flatten(
        &toml::from_str(routing).context("reading routing.toml")?,
        &mut vec!["routing".to_owned()],
        &mut out,
    );
    out.retain(|path, _| !owned_by_room(path));
    Ok(out)
}

fn resolved_workspace(room: &Path, value: Option<&str>, fallback: &Path) -> PathBuf {
    let path = match value {
        Some(raw) => crate::room::resolve_workspace(room, Path::new(raw)),
        None => fallback.to_path_buf(),
    };
    fs::canonicalize(&path).unwrap_or(path)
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

    // Compare `workspace.path` by resolved path so an absolute path equal to the project matches
    // the profile's default `"."`.
    let ws_key = workspace_key();
    let expected_ws = expected.remove(&ws_key);
    let actual_ws = actual.remove(&ws_key);
    if expected_ws.is_some() || actual_ws.is_some() {
        let room_canon = fs::canonicalize(room).unwrap_or_else(|_| room.to_path_buf());
        let base = crate::room::workspace_base(&room_canon);
        let expected_str = expected_ws.as_ref().and_then(toml::Value::as_str);
        let actual_str = actual_ws.as_ref().and_then(toml::Value::as_str);
        let same = if (expected_ws.is_none() || expected_str.is_some())
            && (actual_ws.is_none() || actual_str.is_some())
        {
            resolved_workspace(&room_canon, expected_str, &base)
                == resolved_workspace(&room_canon, actual_str, &room_canon)
        } else {
            expected_ws == actual_ws
        };
        if !same {
            add(Setting {
                path: ws_key,
                profile: Some(expected_ws.unwrap_or_else(|| toml::Value::String(".".into()))),
                room: actual_ws,
            });
        }
    }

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
    let mut files = Vec::new();
    for file in [RoomFile::Room, RoomFile::Routing] {
        let text = read_file(room, file)?;
        let mut document: toml_edit::DocumentMut = text.parse()?;
        for setting in &restored {
            let routing = setting.path.first().is_some_and(|key| key == "routing");
            let keys = match (file, routing) {
                (RoomFile::Room, false) => &setting.path[..],
                (RoomFile::Routing, true) => &setting.path[1..],
                _ => continue,
            };
            if file == RoomFile::Room
                && keys == ["workspace", "path"]
                && document
                    .get("workspace")
                    .is_some_and(|item| !item.is_table_like())
            {
                document.remove("workspace");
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
    match fs::remove_file(room.join(FILE)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let at = Utc::now();
    let json = |value: &Option<toml::Value>| {
        value
            .as_ref()
            .and_then(|value| serde_json::to_value(value).ok())
    };
    for setting in &restored {
        leader::append(
            &mut log,
            &Change {
                at,
                profile: profile.name.clone(),
                setting: setting.name(),
                from: json(&setting.room),
                to: json(&setting.profile),
                reason: format!("back to profile {}", profile.name),
                by: by.to_owned(),
            },
        )?;
    }
    Ok(restored)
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

    #[test]
    fn tests_limits_posture_and_workspace_elsewhere_make_a_room_custom() -> Result<()> {
        let (dir, profile) = room(PROFILE)?;
        let path = dir.path().join("room.toml");
        let text = fs::read_to_string(&path)?;
        fs::write(
            &path,
            format!(
                "{text}\n[tests]\ncommand = \"cargo test\"\n[limits.claude]\nweekly_cap = 50\n\
                 [posture]\nleader = \"claude2\"\n"
            ),
        )?;
        edit(
            &path,
            "\n[room]\nchairs",
            "\n[workspace]\npath = \"/elsewhere\"\n[room]\nchairs",
        )?;
        let difference = compare(dir.path(), &profile, no_accounts)?;
        assert!(difference.is_custom(), "{difference:?}");
        let names: Vec<String> = difference.custom.iter().map(Setting::name).collect();
        assert_eq!(
            names,
            [
                "limits.claude.weekly_cap",
                "posture.leader",
                "tests.command",
                "workspace.path",
            ]
        );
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
        let project_abs = project.canonicalize()?;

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

        // Legacy top-level `workspace` pointing elsewhere shows `(custom)` and resets to `"."`.
        fs::write(
            room_dir.join("room.toml"),
            format!("workspace = {:?}\n{}", other.canonicalize()?, rendered.room),
        )?;
        let difference = compare(&room_dir, &profile, no_accounts)?;
        assert!(difference.is_custom());
        assert_eq!(difference.custom.len(), 1);
        assert_eq!(difference.custom[0].name(), "workspace.path");
        assert_eq!(
            difference.custom[0].profile,
            Some(toml::Value::String(".".into()))
        );
        reset(&room_dir, &profile, no_accounts, "user")?;
        let after = compare(&room_dir, &profile, no_accounts)?;
        assert!(!after.is_custom(), "{after:?}");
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
}

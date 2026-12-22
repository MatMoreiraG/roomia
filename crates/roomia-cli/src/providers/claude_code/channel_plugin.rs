//! The local plugin that loads Roomia's channel into a Claude Code leader without the
//! development-channels confirmation screen: `roomia` in the marketplace `roomia-local`
//! (`channel-plugin/` in the repository, embedded here). `roomia lead` writes the marketplace into
//! roomia's data dir, adds it with `claude plugin marketplace add`, and installs the plugin in
//! local scope in the folder the leader starts in, all with the leader's program, environment
//! (its `CLAUDE_CONFIG_DIR`) and folder. Local scope, not user scope: the plugin's server needs
//! `ROOMIA_CHANNEL_ROOM`, which only `roomia lead` sets, so it must not load in every session.

use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::Value;

use super::job_channel::{first_line, run_claude};

/// `--channels plugin:ID` loads the channel from the installed plugin.
pub(crate) const ID: &str = "roomia@roomia-local";
const LEGACY_ID: &str = "roomia-channel@roomia-local";
const MARKETPLACE: &str = "roomia-local";
const PLUGIN_MANIFEST: &str = ".claude-plugin/plugin.json";
const SKILL_PATH: &str = "skills/lead/SKILL.md";

const MARKETPLACE_JSON: &str =
    include_str!("../../../../../channel-plugin/.claude-plugin/marketplace.json");
const PLUGIN_JSON: &str =
    include_str!("../../../../../channel-plugin/roomia/.claude-plugin/plugin.json");
const SKILL_MD: &str = include_str!("../../../../../channel-plugin/roomia/skills/lead/SKILL.md");

/// The variables the plugin's server reads (`plugin.json`); `roomia lead` sets them on Claude Code.
pub(crate) const ROOM_VAR: &str = "ROOMIA_CHANNEL_ROOM";
pub(crate) const APP_RECORD_VAR: &str = "ROOMIA_APP_RECORD";

/// Where the marketplace is written: `$XDG_DATA_HOME/roomia/channel-plugin`, by default
/// `~/.local/share/roomia/channel-plugin`.
pub(crate) fn directory(home: &Path) -> PathBuf {
    env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".local/share"))
        .join("roomia/channel-plugin")
}

/// Writes the marketplace files into `dir`, leaving files that are already current alone.
fn materialize(dir: &Path) -> Result<(), String> {
    sync_file(&dir.join("roomia").join(PLUGIN_MANIFEST), PLUGIN_JSON)?;
    sync_file(&dir.join("roomia").join(SKILL_PATH), SKILL_MD)?;
    sync_file(
        &dir.join(".claude-plugin/marketplace.json"),
        MARKETPLACE_JSON,
    )
}

fn sync_file(path: &Path, text: &str) -> Result<(), String> {
    let bytes = text.as_bytes();
    match fs::read(path) {
        Ok(current) if current == bytes => return Ok(()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("reading {}: {error}", path.display())),
    }
    let parent = path.parent().expect("plugin file has a parent");
    fs::create_dir_all(parent)
        .map_err(|error| format!("creating {}: {error}", parent.display()))?;
    roomia_core::room::atomic_write(path, bytes)
        .map_err(|error| format!("writing {}: {error}", path.display()))
}

fn refresh_installed<'a>(local: impl Iterator<Item = &'a Value>) -> Result<(), String> {
    for dir in local
        .filter(|entry| entry["id"].as_str() == Some(ID))
        .filter_map(|entry| entry["installPath"].as_str().map(Path::new))
        .filter(|path| path.is_absolute())
    {
        sync_file(&dir.join(PLUGIN_MANIFEST), PLUGIN_JSON)?;
        sync_file(&dir.join(SKILL_PATH), SKILL_MD)?;
    }
    Ok(())
}

/// The plugin as `claude plugin list --json` shows it for the leader's folder.
#[derive(Debug, PartialEq)]
enum Installed {
    Enabled,
    Disabled,
    /// Not installed in local scope for this folder, or the list could not be read.
    Unknown,
}

/// Removes the legacy local install and makes the current plugin available and enabled in the
/// leader's folder.
pub(crate) fn ensure(base: &Command, home: &Path) -> Result<(), String> {
    let plugins = list(base, &["plugin", "list", "--json"]).unwrap_or(Value::Null);
    let folder = leader_folder(base);
    let local = || local_installations(&plugins, folder.as_deref());
    if local().any(|entry| entry["id"].as_str() == Some(LEGACY_ID)) {
        run(
            base,
            &["plugin", "uninstall", LEGACY_ID, "--scope", "local"],
        )?;
    }
    let dir = directory(home);
    // Claude can load from the marketplace directory or from an installed copy.
    materialize(&dir)?;
    refresh_installed(local())?;
    match installed(local(), ID) {
        Installed::Enabled => return Ok(()),
        Installed::Disabled => return enable(base),
        Installed::Unknown => {}
    }
    if !marketplace_added(base) {
        let dir = dir.display().to_string();
        tolerating_already(run(base, &["plugin", "marketplace", "add", &dir]))?;
    }
    match run(base, &["plugin", "install", ID, "--scope", "local"]) {
        Err(reason) if reason.to_lowercase().contains("already") => enable(base),
        result => result,
    }?;
    // An install can reuse a cache directory left by an earlier installation.
    if let Some(plugins) = list(base, &["plugin", "list", "--json"]) {
        refresh_installed(local_installations(&plugins, folder.as_deref()))?;
    }
    Ok(())
}

/// With job notices off, disables either version of the plugin in the leader's folder, so a
/// launch without `ROOMIA_CHANNEL_ROOM` does not start its server.
pub(crate) fn disable_leftover(base: &Command) {
    let Some(plugins) = list(base, &["plugin", "list", "--json"]) else {
        return;
    };
    let folder = leader_folder(base);
    for id in [ID, LEGACY_ID] {
        if installed(local_installations(&plugins, folder.as_deref()), id) == Installed::Enabled
            && let Err(reason) = run(base, &["plugin", "disable", id, "--scope", "local"])
        {
            eprintln!("roomia: could not disable the Roomia channel plugin: {reason}");
        }
    }
}

fn enable(base: &Command) -> Result<(), String> {
    tolerating_already(run(base, &["plugin", "enable", ID, "--scope", "local"]))
}

/// A command that failed because what it would do is already done counts as done.
fn tolerating_already(result: Result<(), String>) -> Result<(), String> {
    match result {
        Err(reason) if reason.to_lowercase().contains("already") => Ok(()),
        result => result,
    }
}

fn installed<'a>(local: impl Iterator<Item = &'a Value>, id: &str) -> Installed {
    local
        .filter(|entry| entry["id"].as_str() == Some(id))
        .find_map(|entry| entry["enabled"].as_bool())
        .map_or(Installed::Unknown, |enabled| {
            if enabled {
                Installed::Enabled
            } else {
                Installed::Disabled
            }
        })
}

/// An entry with a `projectPath` belongs only to that folder.
fn local_installations<'a>(
    list: &'a Value,
    folder: Option<&Path>,
) -> impl Iterator<Item = &'a Value> {
    let same_folder =
        move |path: &str| folder.is_some_and(|folder| same_path(Path::new(path), folder));
    entries(list)
        .filter(|entry| entry["scope"].as_str() == Some("local"))
        .filter(move |entry| entry["projectPath"].as_str().is_none_or(same_folder))
}

fn marketplace_added(base: &Command) -> bool {
    list(base, &["plugin", "marketplace", "list", "--json"])
        .is_some_and(|list| entries(&list).any(|entry| entry["name"].as_str() == Some(MARKETPLACE)))
}

/// The objects of a JSON list, or of the first list in an object (`{"plugins": [...]}`).
fn entries(list: &Value) -> impl Iterator<Item = &Value> {
    let items = match list {
        Value::Array(items) => Some(items),
        Value::Object(map) => map.values().find_map(Value::as_array),
        _ => None,
    };
    items.into_iter().flatten()
}

fn list(base: &Command, args: &[&str]) -> Option<Value> {
    let output = run_claude(base, args).ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

fn run(base: &Command, args: &[&str]) -> Result<(), String> {
    let output = run_claude(base, args)?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "`claude {}` failed: {}",
        args.join(" "),
        first_line(
            &String::from_utf8_lossy(&output.stderr),
            &String::from_utf8_lossy(&output.stdout)
        )
    ))
}

/// The same path, or two paths that resolve to the same existing file.
fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (roomia_core::platform::os::fs::canonicalize(a), roomia_core::platform::os::fs::canonicalize(b)),
            (Ok(a), Ok(b)) if a == b
        )
}

/// roomia's own plugin entries in a project's local settings, and its install records, for one
/// Claude Code account. Only roomia's `enabledPlugins` entries are kept, never the rest of the
/// settings file: that file can hold the user's own keys, and this snapshot is written to the
/// rename journal on disk.
#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct PluginSnapshot {
    pub folder: PathBuf,
    registry: PathBuf,
    enabled: std::collections::BTreeMap<String, Value>,
    installs: std::collections::BTreeMap<String, Vec<Value>>,
}

#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
fn settings_path(folder: &Path) -> PathBuf {
    folder.join(".claude/settings.local.json")
}

#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
pub(crate) fn snapshot(folder: &Path, registry: &Path) -> Result<PluginSnapshot, String> {
    let enabled = match read_settings(folder)? {
        Some(settings) => roomia_entries(&settings),
        None => std::collections::BTreeMap::new(),
    };
    let mut installs = std::collections::BTreeMap::new();
    if let Some(file) = read_registry(registry)? {
        for id in [ID, LEGACY_ID] {
            let rows = rows_for(&file, id, folder)?;
            if !rows.is_empty() {
                installs.insert(id.to_owned(), rows);
            }
        }
    }
    let snapshot = PluginSnapshot {
        folder: folder.to_owned(),
        registry: registry.to_owned(),
        enabled,
        installs,
    };
    Ok(snapshot)
}

#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
impl PluginSnapshot {
    pub(crate) fn at(&self, folder: &Path, registry: PathBuf) -> Self {
        let mut moved = self.clone();
        moved.registry = registry;
        moved.folder = folder.to_owned();
        for rows in moved.installs.values_mut() {
            for row in rows {
                row["projectPath"] = serde_json::json!(folder);
            }
        }
        moved
    }

    /// Remove roomia's entries before a move, or put them back after it. Fails when someone else
    /// changed them meanwhile.
    fn change_settings(&self, restore: bool) -> Result<(), String> {
        if self.enabled.is_empty() {
            return Ok(());
        }
        let path = settings_path(&self.folder);
        let mut settings = read_settings(&self.folder)?
            .ok_or_else(|| format!("plugin settings disappeared at {}", path.display()))?;
        let current = roomia_entries(&settings);
        if current == self.enabled && restore || current.is_empty() && !restore {
            return Ok(());
        }
        if !current.is_empty() && current != self.enabled {
            return Err(format!("plugin settings changed at {}", path.display()));
        }
        let enabled = settings
            .entry("enabledPlugins")
            .or_insert_with(|| Value::Object(serde_json::Map::new()))
            .as_object_mut()
            .ok_or_else(|| format!("plugin settings changed at {}", path.display()))?;
        for (id, value) in &self.enabled {
            if restore {
                enabled.insert(id.clone(), value.clone());
            } else {
                enabled.remove(id);
            }
        }
        let mut text = serde_json::to_vec_pretty(&settings).map_err(|error| error.to_string())?;
        text.push(b'\n');
        write_replacing(&path, &text)
    }

    fn change_installations(&self, restore: bool) -> Result<(), String> {
        if self.installs.is_empty() {
            return Ok(());
        }
        let mut file = read_registry(&self.registry)?
            .ok_or_else(|| format!("plugin registry disappeared at {}", self.registry.display()))?;
        let mut changed = false;
        for (id, saved) in &self.installs {
            let current = rows_for(&file, id, &self.folder)?;
            if !current.is_empty() && current != *saved {
                return Err(format!(
                    "local plugin {id} changed at {}",
                    self.folder.display()
                ));
            }
            if restore != current.is_empty() {
                continue;
            }
            let rows = file["plugins"]
                .as_object_mut()
                .expect("validated plugin registry")
                .entry(id.clone())
                .or_insert_with(|| Value::Array(Vec::new()));
            let rows = rows.as_array_mut().expect("validated plugin entries");
            if restore {
                rows.extend(saved.iter().cloned());
            } else {
                rows.retain(|row| !for_project(row, &self.folder));
            }
            changed = true;
        }
        if changed {
            let bytes = serde_json::to_vec_pretty(&file).map_err(|error| error.to_string())?;
            write_replacing(&self.registry, &bytes)?;
        }
        Ok(())
    }
}

#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let read = || {
        fs::read(path)
            .map(Some)
            .map_err(|error| format!("reading {}: {error}", path.display()))
    };
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => read(),
        Ok(_) => Err(format!("expected a regular file at {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("reading {}: {error}", path.display())),
    }
}

/// The project's local settings, held in memory only while roomia changes its own entries.
#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
fn read_settings(folder: &Path) -> Result<Option<serde_json::Map<String, Value>>, String> {
    let path = settings_path(folder);
    let Some(bytes) = read_optional(&path)? else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| format!("reading {}: {error}", path.display()))
}

/// roomia's own `enabledPlugins` entries.
#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
fn roomia_entries(
    settings: &serde_json::Map<String, Value>,
) -> std::collections::BTreeMap<String, Value> {
    let enabled = settings.get("enabledPlugins").and_then(Value::as_object);
    [ID, LEGACY_ID]
        .into_iter()
        .filter_map(|id| Some((id.to_owned(), enabled?.get(id)?.clone())))
        .collect()
}

#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
fn read_registry(path: &Path) -> Result<Option<Value>, String> {
    let Some(bytes) = read_optional(path)? else {
        return Ok(None);
    };
    let file: Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("reading {}: {error}", path.display()))?;
    if let Some(plugins) = file["plugins"].as_object() {
        if [ID, LEGACY_ID].iter().all(|id| !plugins.contains_key(*id)) {
            return Ok(None);
        }
        if file["version"].as_u64() == Some(2) {
            return Ok(Some(file));
        }
    }
    Err(format!(
        "unsupported Claude Code plugin registry at {}",
        path.display()
    ))
}

#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
fn rows_for(file: &Value, id: &str, folder: &Path) -> Result<Vec<Value>, String> {
    let Some(rows) = file["plugins"].get(id) else {
        return Ok(Vec::new());
    };
    Ok(rows
        .as_array()
        .ok_or_else(|| format!("invalid Claude Code plugin registry entry for {id}"))?
        .iter()
        .filter(|row| for_project(row, folder))
        .cloned()
        .collect())
}

#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
fn for_project(row: &Value, folder: &Path) -> bool {
    row["scope"].as_str() == Some("local")
        && row["projectPath"]
            .as_str()
            .is_some_and(|path| same_path(Path::new(path), folder))
}

/// Clear the Roomia install and enablement before the workspace moves.
#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
pub(crate) fn clear_for_move(snapshot: &PluginSnapshot) -> Result<(), String> {
    snapshot.change_installations(false)?;
    snapshot.change_settings(false)
}

/// Restore the snapshot at its original or remapped folder.
#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
pub(crate) fn restore(snapshot: &PluginSnapshot) -> Result<(), String> {
    if !snapshot.folder.is_dir() {
        return Err(format!(
            "plugin folder no longer exists: {}",
            snapshot.folder.display()
        ));
    }
    snapshot.change_installations(true)?;
    snapshot.change_settings(true)
}

#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
fn write_replacing(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;

    let write = || -> std::io::Result<()> {
        let parent = path.parent().expect("Claude state file has a parent");
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        staged
            .as_file()
            .set_permissions(fs::metadata(path)?.permissions())?;
        staged.write_all(bytes)?;
        staged.as_file().sync_all()?;
        staged.persist(path)?;
        #[cfg(unix)]
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    };
    write().map_err(|error| format!("writing {}: {error}", path.display()))
}

fn leader_folder(base: &Command) -> Option<PathBuf> {
    base.get_current_dir()
        .map(Path::to_owned)
        .or_else(|| env::current_dir().ok())
}

/// `PATH` for the leader when the plugin's `roomia` command would not find `exe`: `exe`'s folder
/// first. `None` when `PATH` already leads to it, or `exe` is not named `roomia`.
pub(crate) fn path_to(exe: &Path, path: Option<OsString>) -> Option<OsString> {
    if exe.file_name()? != "roomia" {
        return None;
    }
    let dirs = env::split_paths(&path.unwrap_or_default())
        .filter(|dir| !dir.as_os_str().is_empty())
        .collect::<Vec<_>>();
    let found = dirs
        .iter()
        .map(|dir| dir.join("roomia"))
        .find(|candidate| candidate.is_file());
    if let Some(found) = found
        && same_path(&found, exe)
    {
        return None;
    }
    let dir = exe.parent()?.to_owned();
    env::join_paths(std::iter::once(dir).chain(dirs)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_embedded_plugin_names_the_marketplace_and_server_roomia_uses() {
        let marketplace: Value = serde_json::from_str(MARKETPLACE_JSON).unwrap();
        let plugin: Value = serde_json::from_str(PLUGIN_JSON).unwrap();
        assert_eq!(
            format!(
                "{}@{}",
                marketplace["plugins"][0]["name"].as_str().unwrap(),
                marketplace["name"].as_str().unwrap()
            ),
            ID
        );
        assert_eq!(plugin["name"], marketplace["plugins"][0]["name"]);
        assert_eq!(plugin["channels"], json!([{"server": "room"}]));
        let server = &plugin["mcpServers"]["room"];
        assert!(server["args"].to_string().contains(ROOM_VAR));
        assert!(server["env"].to_string().contains(APP_RECORD_VAR));
        assert_eq!(server["args"][3], super::super::job_channel::FLAG);
    }

    #[test]
    fn the_lead_skill_body_is_the_lead_prompt_text() {
        let body = SKILL_MD
            .strip_prefix("---\n")
            .and_then(|rest| rest.split_once("\n---\n"))
            .map(|(front, body)| {
                assert!(front.contains("name: lead\n"));
                assert!(front.contains("\ndescription: "));
                body
            })
            .expect("SKILL.md has frontmatter");
        assert_eq!(body.trim(), crate::mcp::INSTRUCTIONS);
    }

    #[test]
    fn materializes_the_marketplace_once() {
        let dir = tempfile::tempdir().unwrap();
        materialize(dir.path()).unwrap();
        let plugin = dir.path().join("roomia/.claude-plugin/plugin.json");
        assert_eq!(fs::read_to_string(&plugin).unwrap(), PLUGIN_JSON);
        fs::write(&plugin, "old").unwrap();
        materialize(dir.path()).unwrap();
        assert_eq!(fs::read_to_string(&plugin).unwrap(), PLUGIN_JSON);
    }

    #[test]
    fn reads_whether_the_plugin_is_enabled_in_local_scope_for_the_folder() {
        let folder = Path::new("/work");
        let entry = |scope: &str, path: Option<&str>, enabled: bool| {
            let mut entry = json!({"id": ID, "scope": scope, "enabled": enabled});
            if let Some(path) = path {
                entry["projectPath"] = json!(path);
            }
            entry
        };
        let read = |list: Value| installed(local_installations(&list, Some(folder)), ID);
        assert_eq!(
            read(json!([entry("local", Some("/work"), true)])),
            Installed::Enabled
        );
        assert_eq!(
            read(json!([entry("local", None, false)])),
            Installed::Disabled
        );
        assert_eq!(
            read(json!({"plugins": [entry("local", Some("/work"), true)]})),
            Installed::Enabled
        );
        for other in [
            json!([entry("user", None, true)]),
            json!([entry("local", Some("/elsewhere"), true)]),
            json!([{"id": ID, "scope": "local"}]),
            json!([{"id": "other@roomia-local", "scope": "local", "enabled": true}]),
            json!("not a list"),
        ] {
            assert_eq!(read(other.clone()), Installed::Unknown, "{other}");
        }
    }

    #[test]
    fn clearing_for_a_move_keeps_only_roomia_entries_and_restore_puts_them_back() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("installed_plugins.json");
        let empty = snapshot(dir.path(), &registry).unwrap();
        assert!(empty.enabled.is_empty());

        let settings = dir.path().join(".claude/settings.local.json");
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        let original = "{\n  \"permissions\": {\"allow\": [\"Bash(ls)\"]},\n  \
                        \"enabledPlugins\": {\"roomia@roomia-local\": true, \"other@market\": true},\n  \
                        \"env\": {\"ANTHROPIC_API_KEY\": \"sk-never-kept\"},\n  \
                        \"theme\": \"dark\"\n}\n";
        fs::write(&settings, original).unwrap();
        let before = snapshot(dir.path(), &registry).unwrap();
        clear_for_move(&before).unwrap();
        let kept = serde_json::to_string(&before).unwrap();
        assert!(
            !kept.contains("sk-never-kept") && !kept.contains("Bash(ls)"),
            "{kept}"
        );
        let cleared: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        assert_eq!(
            cleared,
            json!({
                "permissions": {"allow": ["Bash(ls)"]},
                "enabledPlugins": {"other@market": true},
                "env": {"ANTHROPIC_API_KEY": "sk-never-kept"},
                "theme": "dark",
            })
        );

        restore(&before).unwrap();
        let restored: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        assert_eq!(restored, serde_json::from_str::<Value>(original).unwrap());
        // Someone else's change to roomia's entry stops the move.
        clear_for_move(&before).unwrap();
        fs::write(
            &settings,
            "{\"enabledPlugins\": {\"roomia@roomia-local\": false}}",
        )
        .unwrap();
        assert!(restore(&before).is_err());
        let gone = before.at(&dir.path().join("moved-away"), registry);
        assert!(restore(&gone).is_err());
        assert!(!dir.path().join("moved-away").exists());
    }

    #[test]
    fn puts_roomia_first_on_path_only_when_it_is_not_found_there() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let other = dir.path().join("other");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&other).unwrap();
        let exe = bin.join("roomia");
        fs::write(&exe, "").unwrap();
        let path = |dirs: &[&Path]| Some(env::join_paths(dirs).unwrap());
        assert_eq!(path_to(&exe, path(&[&bin])), None);
        assert_eq!(path_to(&exe, path(&[&other])), path(&[&bin, &other]));
        fs::write(other.join("roomia"), "").unwrap();
        assert_eq!(
            path_to(&exe, path(&[&other, &bin])),
            path(&[&bin, &other, &bin])
        );
        assert_eq!(path_to(&exe, None), path(&[&bin]));
        assert_eq!(path_to(&bin.join("roomia-dev"), None), None);
    }
}

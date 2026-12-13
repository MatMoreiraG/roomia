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

const MARKETPLACE_JSON: &str =
    include_str!("../../../../../channel-plugin/.claude-plugin/marketplace.json");
const PLUGIN_JSON: &str =
    include_str!("../../../../../channel-plugin/roomia/.claude-plugin/plugin.json");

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
    for (path, text) in [
        ("roomia/.claude-plugin/plugin.json", PLUGIN_JSON),
        (".claude-plugin/marketplace.json", MARKETPLACE_JSON),
    ] {
        let path = dir.join(path);
        if fs::read_to_string(&path).is_ok_and(|current| current == text) {
            continue;
        }
        let parent = path.parent().expect("a file under the marketplace dir");
        fs::create_dir_all(parent)
            .and_then(|()| fs::write(&path, text))
            .map_err(|error| format!("could not write {}: {error}", path.display()))?;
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
    match installed(local(), ID) {
        Installed::Enabled => return Ok(()),
        Installed::Disabled => return enable(base),
        Installed::Unknown => {}
    }
    let dir = directory(home);
    // An existing registration reads the marketplace manifest from this directory.
    materialize(&dir)?;
    if !marketplace_added(base) {
        let dir = dir.display().to_string();
        tolerating_already(run(base, &["plugin", "marketplace", "add", &dir]))?;
    }
    match run(base, &["plugin", "install", ID, "--scope", "local"]) {
        Err(reason) if reason.to_lowercase().contains("already") => enable(base),
        result => result,
    }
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
            (a.canonicalize(), b.canonicalize()),
            (Ok(a), Ok(b)) if a == b
        )
}

/// The plugin's local-scope state in one folder, kept by `roomia room rename` so it can be put
/// back: the raw bytes of the folder's `.claude/settings.local.json` (or that there was none) and
/// whether the plugin was enabled there.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PluginSnapshot {
    pub folder: PathBuf,
    pub settings_path: PathBuf,
    pub prior_bytes: Option<Vec<u8>>,
    pub roomia_enabled: bool,
}

fn settings_path(folder: &Path) -> PathBuf {
    folder.join(".claude").join("settings.local.json")
}

/// The plugin's settings in `base`'s folder (`Command::current_dir`, which must be set).
pub(crate) fn snapshot(base: &Command) -> Result<PluginSnapshot, String> {
    let folder = base
        .get_current_dir()
        .map(Path::to_owned)
        .ok_or("the leader's folder is not set")?;
    let settings_path = settings_path(&folder);
    let prior_bytes = match fs::read(&settings_path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(format!(
                "could not read {}: {error}",
                settings_path.display()
            ));
        }
    };
    let roomia_enabled = prior_bytes
        .as_deref()
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
        .is_some_and(|settings| settings["enabledPlugins"][ID].as_bool() == Some(true));
    Ok(PluginSnapshot {
        folder,
        settings_path,
        prior_bytes,
        roomia_enabled,
    })
}

/// Before a room's folders move: take the plugin's enablement (either version) out of `base`'s
/// folder settings, keeping every other key as it is. Returns the settings as they were.
pub(crate) fn clear_for_move(base: &Command) -> Result<PluginSnapshot, String> {
    let snapshot = snapshot(base)?;
    let Some(bytes) = &snapshot.prior_bytes else {
        return Ok(snapshot);
    };
    let unreadable = |error: serde_json::Error| {
        format!(
            "could not read {}: {error}",
            snapshot.settings_path.display()
        )
    };
    let mut settings: serde_json::Map<String, Value> =
        serde_json::from_slice(bytes).map_err(unreadable)?;
    let Some(enabled) = settings
        .get_mut("enabledPlugins")
        .and_then(Value::as_object_mut)
    else {
        return Ok(snapshot);
    };
    let removed = [ID, LEGACY_ID].map(|id| enabled.remove(id).is_some());
    if !removed.contains(&true) {
        return Ok(snapshot);
    }
    let mut text = serde_json::to_vec_pretty(&settings).map_err(unreadable)?;
    text.push(b'\n');
    write_replacing(&snapshot.settings_path, &text)?;
    Ok(snapshot)
}

/// Put a folder's settings back byte for byte (or remove the file it did not have). Refuses a
/// folder that no longer exists rather than creating it.
pub(crate) fn restore(snapshot: &PluginSnapshot) -> Result<(), String> {
    if !snapshot.folder.is_dir() {
        return Err(format!(
            "could not restore {}: the folder no longer exists",
            snapshot.settings_path.display()
        ));
    }
    match &snapshot.prior_bytes {
        Some(bytes) => {
            if fs::read(&snapshot.settings_path).is_ok_and(|current| current == *bytes) {
                return Ok(());
            }
            if let Some(parent) = snapshot.settings_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
            }
            write_replacing(&snapshot.settings_path, bytes)
        }
        None => match fs::remove_file(&snapshot.settings_path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!(
                "could not remove {}: {error}",
                snapshot.settings_path.display()
            )),
        },
    }
}

/// Write `bytes` to a file beside `path`, then rename it over `path`.
fn write_replacing(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut staged = path.as_os_str().to_owned();
    staged.push(".roomia-new");
    let staged = PathBuf::from(staged);
    fs::write(&staged, bytes)
        .and_then(|()| fs::rename(&staged, path))
        .map_err(|error| {
            let _ = fs::remove_file(&staged);
            format!("could not write {}: {error}", path.display())
        })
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
    fn clearing_for_a_move_keeps_unrelated_settings_and_restore_puts_back_the_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let mut base = Command::new("claude");
        base.current_dir(dir.path());
        let empty = snapshot(&base).unwrap();
        assert_eq!(empty.prior_bytes, None);
        assert!(!empty.roomia_enabled);

        let settings = dir.path().join(".claude/settings.local.json");
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        let original = "{\n  \"permissions\": {\"allow\": [\"Bash(ls)\"]},\n  \
                        \"enabledPlugins\": {\"roomia@roomia-local\": true, \"other@market\": true},\n  \
                        \"theme\": \"dark\"\n}\n";
        fs::write(&settings, original).unwrap();
        let before = clear_for_move(&base).unwrap();
        assert!(before.roomia_enabled);
        assert_eq!(before.prior_bytes.as_deref(), Some(original.as_bytes()));
        let cleared: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        assert_eq!(
            cleared,
            json!({
                "permissions": {"allow": ["Bash(ls)"]},
                "enabledPlugins": {"other@market": true},
                "theme": "dark",
            })
        );
        assert!(!snapshot(&base).unwrap().roomia_enabled);

        restore(&before).unwrap();
        assert_eq!(fs::read_to_string(&settings).unwrap(), original);
        restore(&empty).unwrap();
        assert!(!settings.exists());
        let gone = PluginSnapshot {
            folder: dir.path().join("moved-away"),
            ..before
        };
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

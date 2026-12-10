//! The local plugin that loads Roomia's channel into a Claude Code leader without the
//! development-channels confirmation screen: `roomia-channel` in the marketplace `roomia-local`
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
pub(crate) const ID: &str = "roomia-channel@roomia-local";
const MARKETPLACE: &str = "roomia-local";

const MARKETPLACE_JSON: &str =
    include_str!("../../../../../channel-plugin/.claude-plugin/marketplace.json");
const PLUGIN_JSON: &str =
    include_str!("../../../../../channel-plugin/roomia-channel/.claude-plugin/plugin.json");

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
        (".claude-plugin/marketplace.json", MARKETPLACE_JSON),
        ("roomia-channel/.claude-plugin/plugin.json", PLUGIN_JSON),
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

/// Makes the plugin installed and enabled in local scope for the leader's folder: adds the
/// marketplace when Claude Code does not list it, then installs (or enables) the plugin. Does
/// nothing when the plugin is already enabled there.
pub(crate) fn ensure(base: &Command, home: &Path) -> Result<(), String> {
    match installed(base) {
        Installed::Enabled => return Ok(()),
        Installed::Disabled => return enable(base),
        Installed::Unknown => {}
    }
    if !marketplace_added(base) {
        let dir = directory(home);
        materialize(&dir)?;
        let dir = dir.display().to_string();
        tolerating_already(run(base, &["plugin", "marketplace", "add", &dir]))?;
    }
    match run(base, &["plugin", "install", ID, "--scope", "local"]) {
        Err(reason) if reason.to_lowercase().contains("already") => enable(base),
        result => result,
    }
}

/// With job notices off, disables the plugin where it is enabled for the leader's folder, so a
/// launch without `ROOMIA_CHANNEL_ROOM` does not start its server. Says nothing when Claude Code
/// cannot list plugins.
pub(crate) fn disable_leftover(base: &Command) {
    if installed(base) != Installed::Enabled {
        return;
    }
    if let Err(reason) = run(base, &["plugin", "disable", ID, "--scope", "local"]) {
        eprintln!("roomia: could not disable the Roomia channel plugin: {reason}");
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

fn installed(base: &Command) -> Installed {
    let Some(list) = list(base, &["plugin", "list", "--json"]) else {
        return Installed::Unknown;
    };
    let folder = leader_folder(base);
    parse_installed(&list, folder.as_deref())
}

/// Reads the `claude plugin list --json` entry for [`ID`] in local scope. An entry with a
/// `projectPath` counts only for that folder; anything not recognized is `Unknown`, so the
/// install runs and Claude Code decides.
fn parse_installed(list: &Value, folder: Option<&Path>) -> Installed {
    let same_folder = |path: &str| folder.is_some_and(|folder| same_path(Path::new(path), folder));
    entries(list)
        .filter(|entry| entry["id"].as_str() == Some(ID))
        .filter(|entry| entry["scope"].as_str() == Some("local"))
        .filter(|entry| entry["projectPath"].as_str().is_none_or(same_folder))
        .find_map(|entry| entry["enabled"].as_bool())
        .map_or(Installed::Unknown, |enabled| {
            if enabled {
                Installed::Enabled
            } else {
                Installed::Disabled
            }
        })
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
        assert_eq!(plugin["channels"], json!([{"server": "roomia"}]));
        let server = &plugin["mcpServers"]["roomia"];
        assert!(server["args"].to_string().contains(ROOM_VAR));
        assert!(server["env"].to_string().contains(APP_RECORD_VAR));
        assert_eq!(server["args"][3], super::super::job_channel::FLAG);
    }

    #[test]
    fn materializes_the_marketplace_once() {
        let dir = tempfile::tempdir().unwrap();
        materialize(dir.path()).unwrap();
        let plugin = dir.path().join("roomia-channel/.claude-plugin/plugin.json");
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
        let read = |list: Value| parse_installed(&list, Some(folder));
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

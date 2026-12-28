//! Reads Obsidian's own `obsidian.json` (never writes it) to tell whether Obsidian already
//! knows a room's vault, so the app only opens `obsidian://` links Obsidian can resolve.

use std::path::{Path, PathBuf};

/// What Obsidian's config says about one vault folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObsidianVault {
    /// The folder is registered in a readable `obsidian.json`.
    Known,
    /// A config was read and the folder is not in it.
    Unknown,
    /// No config could be read (missing, unparsable, or not in a known location).
    Unreadable,
}

/// The `obsidian.json` locations to try, under `home` and `config_home`
/// (`$XDG_CONFIG_HOME`, or `~/.config` when unset): native, Flatpak and Snap.
pub fn config_paths(home: &Path, config_home: Option<&Path>) -> Vec<PathBuf> {
    let native = match config_home {
        Some(dir) => dir.to_path_buf(),
        None => home.join(".config"),
    };
    vec![
        native.join("obsidian/obsidian.json"),
        home.join(".var/app/md.obsidian.Obsidian/config/obsidian/obsidian.json"),
        home.join("snap/obsidian/current/.config/obsidian/obsidian.json"),
    ]
}

/// Looks for `vault` in the given `obsidian.json` files. Paths are compared after
/// canonicalizing, so a trailing slash or a symlink does not matter.
pub fn vault_status(configs: &[PathBuf], vault: &Path) -> ObsidianVault {
    let wanted = normalize(vault);
    let mut read_any = false;
    for config in configs {
        let Some(paths) = registered_paths(config) else {
            continue;
        };
        read_any = true;
        if paths.iter().any(|path| normalize(path) == wanted) {
            return ObsidianVault::Known;
        }
    }
    if read_any {
        ObsidianVault::Unknown
    } else {
        ObsidianVault::Unreadable
    }
}

/// The `path` of every vault in one `obsidian.json`; `None` when it cannot be read or parsed.
fn registered_paths(config: &Path) -> Option<Vec<PathBuf>> {
    let text = std::fs::read_to_string(config).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    let vaults = json.get("vaults")?.as_object()?;
    Some(
        vaults
            .values()
            .filter_map(|vault| vault.get("path")?.as_str().map(PathBuf::from))
            .collect(),
    )
}

/// Canonical form when the folder exists; otherwise the path without a trailing slash.
fn normalize(path: &Path) -> PathBuf {
    roomia_platform::fs::canonicalize(path).unwrap_or_else(|_| path.components().collect())
}

/// Asks the real Obsidian config files (read only) whether `vault` is registered.
pub fn status(vault: &Path) -> ObsidianVault {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return ObsidianVault::Unreadable;
    };
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from);
    vault_status(&config_paths(&home, config_home.as_deref()), vault)
}

/// The `obsidian://` link that opens `vault`.
pub fn open_link(vault: &Path) -> String {
    use std::fmt::Write as _;
    let mut link = String::from("obsidian://open?path=");
    for byte in vault.to_string_lossy().bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            link.push(char::from(byte));
        } else {
            let _ = write!(link, "%{byte:02X}");
        }
    }
    link
}

/// The short help shown instead of opening the link when the vault is not known.
pub fn help_text(vault: &Path) -> String {
    format!(
        "Obsidian does not know this vault yet. In Obsidian choose \"Open folder as vault\" and pick this folder: {}",
        vault.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn config(dir: &Path, name: &str, json: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, json).unwrap();
        path
    }

    fn registry(vault: &Path) -> String {
        format!(
            r#"{{"vaults":{{"a1":{{"path":{:?},"ts":1}}}}}}"#,
            vault.to_str().unwrap()
        )
    }

    #[test]
    fn known_vault() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("room/.roomia/vault");
        fs::create_dir_all(&vault).unwrap();
        let cfg = config(dir.path(), "obsidian.json", &registry(&vault));
        assert_eq!(vault_status(&[cfg], &vault), ObsidianVault::Known);
    }

    #[test]
    fn unknown_vault() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("room/.roomia/vault");
        let other = dir.path().join("other");
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&other).unwrap();
        let cfg = config(dir.path(), "obsidian.json", &registry(&other));
        assert_eq!(vault_status(&[cfg], &vault), ObsidianVault::Unknown);
    }

    #[test]
    fn missing_file_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("v");
        fs::create_dir_all(&vault).unwrap();
        let missing = dir.path().join("nope.json");
        assert_eq!(vault_status(&[missing], &vault), ObsidianVault::Unreadable);
        assert_eq!(vault_status(&[], &vault), ObsidianVault::Unreadable);
    }

    #[test]
    fn broken_json_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("v");
        fs::create_dir_all(&vault).unwrap();
        let cfg = config(dir.path(), "obsidian.json", "{ not json");
        assert_eq!(vault_status(&[cfg], &vault), ObsidianVault::Unreadable);
    }

    #[test]
    fn json_without_vaults_object_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("v");
        fs::create_dir_all(&vault).unwrap();
        let cfg = config(dir.path(), "obsidian.json", r#"{"other":1}"#);
        assert_eq!(vault_status(&[cfg], &vault), ObsidianVault::Unreadable);
    }

    #[test]
    fn trailing_slash_is_tolerated() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("v");
        fs::create_dir_all(&vault).unwrap();
        let slashed = format!("{}/", vault.display());
        let cfg = config(dir.path(), "obsidian.json", &registry(Path::new(&slashed)));
        assert_eq!(vault_status(&[cfg], &vault), ObsidianVault::Known);
    }

    #[test]
    fn symlinked_path_is_known() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("real");
        fs::create_dir_all(&vault).unwrap();
        #[cfg(unix)]
        let link = dir.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&vault, &link).unwrap();
        #[cfg(unix)]
        {
            let cfg = config(dir.path(), "obsidian.json", &registry(&link));
            assert_eq!(
                vault_status(std::slice::from_ref(&cfg), &vault),
                ObsidianVault::Known
            );
            assert_eq!(vault_status(&[cfg], &link), ObsidianVault::Known);
        }
    }

    #[test]
    fn later_readable_config_is_used_after_a_broken_one() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("v");
        fs::create_dir_all(&vault).unwrap();
        let broken = config(dir.path(), "a.json", "{");
        let good = config(dir.path(), "b.json", &registry(&vault));
        assert_eq!(vault_status(&[broken, good], &vault), ObsidianVault::Known);
    }

    #[test]
    fn config_paths_cover_native_flatpak_and_snap() {
        let paths = config_paths(Path::new("/h"), None);
        assert_eq!(paths[0], Path::new("/h/.config/obsidian/obsidian.json"));
        assert!(paths[1].ends_with("md.obsidian.Obsidian/config/obsidian/obsidian.json"));
        assert!(paths[2].ends_with("snap/obsidian/current/.config/obsidian/obsidian.json"));
        let xdg = config_paths(Path::new("/h"), Some(Path::new("/x")));
        assert_eq!(xdg[0], Path::new("/x/obsidian/obsidian.json"));
    }

    #[test]
    fn help_text_names_the_folder() {
        let text = help_text(Path::new("/r/.roomia/vault"));
        assert!(text.contains("Open folder as vault"));
        assert!(text.contains("/r/.roomia/vault"));
    }
}

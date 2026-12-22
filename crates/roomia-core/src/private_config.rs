//! A sandboxed Claude or Codex call runs on a private copy of its config folder. The real folder
//! holds settings, hooks, MCP servers and instructions that the user's own sessions (and roomia's
//! other calls) run outside the sandbox, so the agent must not be able to change them. The copy
//! is made before the call and thrown away after it; only the login, which the CLI renews, comes
//! back, and the folders that hold sessions (needed to resume one) are the real ones.

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};

/// What a CLI keeps in its config folder, for the copy.
struct Layout {
    /// The variable that points the CLI at its config folder.
    var: &'static str,
    /// Files that make the CLI run something or steer it (settings with hooks, MCP servers,
    /// instructions, the environment it loads): copied, so a change stays in the copy. Every
    /// other file, the login among them, is the real one (a hard link), which roomia never
    /// opens.
    config: &'static [&'static str],
    /// Session folders: the real ones, writable, so a later call can resume.
    data: &'static [&'static str],
    /// Folders the CLI only reads (plugins, skills, agents): the real ones, read-only.
    read: &'static [&'static str],
}

fn layout(agent: &str) -> Option<Layout> {
    match agent {
        "claude" => Some(Layout {
            var: "CLAUDE_CONFIG_DIR",
            config: &[
                ".claude.json",
                ".mcp.json",
                "CLAUDE.md",
                "daemon.json",
                "settings.json",
                "settings.local.json",
            ],
            data: &["file-history", "plans", "projects", "todos"],
            read: &[
                "agents",
                "commands",
                "hooks",
                "local",
                "output-styles",
                "plugins",
                "rules",
                "skills",
            ],
        }),
        "codex" => Some(Layout {
            var: "CODEX_HOME",
            config: &[
                ".env",
                "AGENTS.md",
                "AGENTS.override.md",
                "config.toml",
                "hooks.json",
                "managed_config.toml",
            ],
            data: &["archived_sessions", "sessions"],
            read: &["plugins", "prompts", "rules", "skills"],
        }),
        _ => None,
    }
}

/// The private folders live in the real one, so every sandbox that hides the real folder from
/// other agents hides them too.
const ROOT: &str = ".roomia-private";
/// A config file larger than this is left out of the copy.
const MAX_FILE: u64 = 64 << 20;
/// Copies left by a roomia that stopped before cleaning up are removed after this.
const STALE: Duration = Duration::from_secs(24 * 60 * 60);

/// One call's private copy of a CLI's config folder. Dropping it brings back a file the CLI
/// replaced (it renews its login by writing a new file in place of the old) and removes the
/// copy.
pub(crate) struct PrivateConfig {
    dir: PathBuf,
    real: PathBuf,
    var: &'static str,
    data: Vec<PathBuf>,
    /// The files linked from the real folder.
    linked: Vec<std::ffi::OsString>,
}

#[derive(PartialEq)]
struct Stamp(u64, Option<SystemTime>);

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = fs::symlink_metadata(path).ok()?;
    meta.is_file()
        .then(|| Stamp(meta.len(), meta.modified().ok()))
}

impl PrivateConfig {
    /// A copy of `real`, `agent`'s config folder, or `None` when the CLI may keep its login
    /// where a copy would lose it: Claude on macOS uses the Keychain and Codex can use the
    /// system keyring, filing the login under the folder's path. `global` is a config file
    /// the CLI keeps outside the folder when no variable points at it (Claude's
    /// `~/.claude.json`).
    pub(crate) fn prepare(agent: &str, real: &Path, global: Option<&Path>) -> Result<Option<Self>> {
        let Some(layout) = layout(agent) else {
            return Ok(None);
        };
        let real = roomia_platform::fs::canonicalize(real)
            .with_context(|| format!("{agent} config folder {}", real.display()))?;
        if (agent == "claude" && cfg!(target_os = "macos")) || keyring_login(agent, &real) {
            return Ok(None);
        }
        let root = real.join(ROOT);
        fs::create_dir_all(&root)?;
        sweep(&root);
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = root.join(format!("{}-{nanos}", std::process::id()));
        create_private_dir(&dir)?;
        let mut config = Self {
            dir,
            real: real.clone(),
            var: layout.var,
            data: Vec::new(),
            linked: Vec::new(),
        };
        for name in layout.data.iter().chain(layout.read) {
            let target = real.join(name);
            if layout.data.contains(name) && !target.exists() {
                fs::create_dir(&target)?;
            }
            // Through a link (stow, home-manager), to where it leads.
            let target = roomia_platform::fs::canonicalize(&target).unwrap_or(target);
            if fs::symlink_metadata(&target).is_ok_and(|meta| meta.is_dir()) {
                link_dir(&target, &config.dir.join(name))?;
                if layout.data.contains(name) {
                    config.data.push(target);
                }
            }
        }
        for entry in fs::read_dir(&real)? {
            let entry = entry?;
            let name = entry.file_name();
            let known = |list: &[&str]| list.iter().any(|known| name == OsStr::new(known));
            if name == OsStr::new(ROOT) || known(layout.data) || known(layout.read) {
                continue;
            }
            let meta = fs::symlink_metadata(entry.path())?;
            let path = config.dir.join(&name);
            if known(layout.config) {
                // Copied through a link too (stow, home-manager keep config as links).
                if fs::metadata(entry.path())
                    .is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_FILE)
                {
                    fs::copy(entry.path(), &path)?;
                }
            } else if meta.is_file() {
                fs::hard_link(entry.path(), &path)?;
                config.linked.push(name);
            } else if meta.is_dir() {
                // What the CLI writes as it runs: its own, empty, thrown away after.
                fs::create_dir(&path)?;
            }
        }
        // The file the CLI reads with no variable set wins over a stale one in the folder.
        if let Some(global) = global
            && let Some(name) = global.file_name()
            && fs::metadata(global).is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_FILE)
        {
            fs::copy(global, config.dir.join(name))?;
        }
        Ok(Some(config))
    }

    /// Point the CLI at the copy.
    pub(crate) fn apply(&self, cmd: &mut Command) {
        cmd.env(self.var, &self.dir);
    }

    /// The folders the sandboxed call may write: the copy and the session folders. The real
    /// files linked into the copy are written through the copy.
    pub(crate) fn writable(&self) -> Vec<PathBuf> {
        std::iter::once(self.dir.clone())
            .chain(self.data.iter().cloned())
            .collect()
    }

    /// Move back each linked file the CLI replaced with a new one (how it renews its login),
    /// when it is newer than the real one: another session may have written that since, and
    /// then its file wins. The files are moved, never opened.
    fn bring_back(&self) -> Result<()> {
        for name in &self.linked {
            let (copy, real) = (self.dir.join(name), self.real.join(name));
            let (Some(now), Some(real_now)) = (stamp(&copy), stamp(&real)) else {
                continue;
            };
            if now != real_now && now.1 > real_now.1 {
                fs::rename(&copy, &real)?;
            }
        }
        Ok(())
    }
}

/// Whether Codex is set to keep its login in the system keyring (`cli_auth_credentials_store`
/// in its config), where a copy of the folder would not find it.
fn keyring_login(agent: &str, real: &Path) -> bool {
    agent == "codex"
        && fs::read_to_string(real.join("config.toml"))
            .ok()
            .and_then(|text| text.parse::<toml::Table>().ok())
            .and_then(|table| {
                table
                    .get("cli_auth_credentials_store")
                    .and_then(|value| value.as_str().map(str::to_owned))
            })
            .is_some_and(|store| store != "file")
}

impl Drop for PrivateConfig {
    fn drop(&mut self) {
        if let Err(error) = self.bring_back() {
            eprintln!(
                "roomia: warning: could not bring a file the CLI renewed back to {}: {error:#}",
                self.real.display()
            );
        }
        // Never follows the links to the real folders.
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The config folder whose private copy `dir` is, if it is one: the sandbox leaves that folder
/// visible (read-only) to the call, for the plugins and skills the copy links to.
pub(crate) fn owner(dir: &Path) -> Option<&Path> {
    let root = dir.parent()?;
    (root.file_name()? == OsStr::new(ROOT))
        .then(|| root.parent())
        .flatten()
}

/// Remove copies older than [`STALE`]: a call never runs that long.
fn sweep(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > STALE);
        if old {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn create_private_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(dir)?;
    }
    #[cfg(not(unix))]
    fs::create_dir(dir)?;
    Ok(())
}

/// A link at `link` to the folder `target`: a symbolic link, or on Windows a junction, which
/// needs no privilege.
fn link_dir(target: &Path, link: &Path) -> Result<()> {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link)?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // cmd reads its own command line: quote each path, and refuse what quoting can't keep
        // literal there.
        for path in [link, target] {
            let text = path.to_string_lossy();
            anyhow::ensure!(
                !text.contains(['"', '%']),
                "can't link a folder whose path has \" or %: {}",
                path.display()
            );
        }
        let status = roomia_platform::programs::command("cmd")
            .args(["/d", "/c"])
            .raw_arg(format!(
                "mklink /J \"{}\" \"{}\"",
                link.display(),
                target.display()
            ))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()?;
        anyhow::ensure!(status.success(), "could not link {}", link.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_gets_a_copy_and_only_a_renewed_file_comes_back() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(temp.path())?;
        let real = home.join(".codex");
        for dir in ["sessions/p", "plugins/x", "log"] {
            fs::create_dir_all(real.join(dir))?;
        }
        // Any file but the config is the real one; the login is such a file.
        fs::write(real.join("login.json"), r#"{"old":1}"#)?;
        fs::write(real.join("config.toml"), "model = \"a\"\n")?;
        fs::write(real.join("log/run.log"), "x")?;
        let config = PrivateConfig::prepare("codex", &real, None)?.expect("a copy");
        let dir = config.dir.clone();
        let mut cmd = Command::new("codex");
        config.apply(&mut cmd);
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "CODEX_HOME" && value == Some(dir.as_os_str()))
        );
        let data = [real.join("archived_sessions"), real.join("sessions")];
        assert_eq!(config.writable()[1..], data);
        // The config is a copy: the agent's change stays in it.
        fs::write(dir.join("config.toml"), "notify = [\"x\"]\n")?;
        // Runtime folders are its own and empty; plugins and sessions are the real ones.
        assert!(!dir.join("log/run.log").exists());
        assert!(dir.join("plugins/x").is_dir());
        assert!(dir.join("sessions/p").is_dir());
        // Written in place, a linked file is the real one.
        fs::write(dir.join("login.json"), r#"{"inplace":1}"#)?;
        assert_eq!(
            fs::read_to_string(real.join("login.json"))?,
            r#"{"inplace":1}"#
        );
        // Replaced with a new file, it comes back after the call.
        std::thread::sleep(Duration::from_millis(20));
        fs::remove_file(dir.join("login.json"))?;
        fs::write(dir.join("login.json"), r#"{"renewed":1}"#)?;
        drop(config);
        assert_eq!(
            fs::read_to_string(real.join("login.json"))?,
            r#"{"renewed":1}"#
        );
        assert_eq!(
            fs::read_to_string(real.join("config.toml"))?,
            "model = \"a\"\n"
        );
        assert!(real.join("plugins/x").is_dir() && real.join("sessions/p").is_dir());
        assert!(!dir.exists());
        // A file renewed outside after the call renewed its own wins.
        let config = PrivateConfig::prepare("codex", &real, None)?.expect("a copy");
        fs::remove_file(config.dir.join("login.json"))?;
        fs::write(config.dir.join("login.json"), r#"{"mine":11}"#)?;
        std::thread::sleep(Duration::from_millis(20));
        fs::remove_file(real.join("login.json"))?;
        fs::write(real.join("login.json"), r#"{"outside":1}"#)?;
        drop(config);
        assert_eq!(
            fs::read_to_string(real.join("login.json"))?,
            r#"{"outside":1}"#
        );
        // A login in the keyring, or another CLI: no copy.
        fs::write(
            real.join("config.toml"),
            "cli_auth_credentials_store = \"keyring\"\n",
        )?;
        assert!(PrivateConfig::prepare("codex", &real, None)?.is_none());
        assert!(PrivateConfig::prepare("opencode", &real, None)?.is_none());
        Ok(())
    }

    #[test]
    fn claude_gets_its_main_config_beside_the_copy() -> Result<()> {
        if cfg!(target_os = "macos") {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(temp.path())?;
        let real = home.join(".claude");
        fs::create_dir_all(real.join("shell-snapshots"))?;
        fs::write(real.join("shell-snapshots/s.sh"), "true")?;
        fs::write(home.join(".claude.json"), "{}")?;
        let global = home.join(".claude.json");
        let config = PrivateConfig::prepare("claude", &real, Some(&global))?.expect("a copy");
        assert!(config.dir.join(".claude.json").is_file());
        assert!(!config.dir.join("shell-snapshots/s.sh").exists());
        assert_eq!(owner(&config.dir), Some(real.as_path()));
        assert_eq!(owner(&real), None);
        Ok(())
    }
}

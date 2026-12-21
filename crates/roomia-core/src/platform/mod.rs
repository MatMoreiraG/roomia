use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::Result;

/// The neutral OS layer, re-exported for crates that do not depend on it directly.
pub use roomia_platform as os;

#[cfg(target_os = "linux")]
pub(crate) mod keyring;
#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(any(windows, target_os = "macos", test))]
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub mod roomwrap;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod terminal;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use terminal::user_terminal;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn user_terminal() -> Result<std::fs::File> {
    anyhow::bail!("verifying an interactive terminal requires Linux or macOS")
}

pub(crate) const SECRET_PATHS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".codex",
    ".claude",
    ".claude.json",
    ".gemini",
    ".config/gh",
    ".cursor",
    ".config/cursor",
    ".grok",
    ".local/share/devin",
    ".config/devin",
    ".config/roomia/accounts",
    ".aws",
    ".azure",
    ".config/gcloud",
    ".kube",
    ".docker",
    ".netrc",
    ".git-credentials",
    ".config/git/credentials",
    ".password-store",
    // Package registry logins.
    ".cargo/credentials.toml",
    ".cargo/credentials",
    ".npmrc",
    ".yarnrc.yml",
    ".pypirc",
    ".gem/credentials",
    ".m2/settings.xml",
    ".gradle/gradle.properties",
    ".config/pip/pip.conf",
    ".terraform.d/credentials.tfrc.json",
    ".config/hub",
    ".config/github-copilot",
    ".vault-token",
    ".pgpass",
];

/// Whether a secret path resolved to a device (a dotfile pointed at `/dev/null`): nothing to hide.
pub(crate) fn is_device(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(path).is_ok_and(|meta| {
            meta.file_type().is_char_device() || meta.file_type().is_block_device()
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// Secrets outside the home's usual places: Cargo's login under a custom `CARGO_HOME`.
pub(crate) fn extra_secret_paths() -> Vec<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .into_iter()
        .flat_map(|dir| [dir.join("credentials.toml"), dir.join("credentials")])
        .collect()
}

/// Bytes of memory the system can give new work without swapping (`MemAvailable`), or `None`
/// where roomia cannot read it. Used by the chair memory admission (comms C12).
pub fn available_memory() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        mem_available(&text)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Bytes of RAM in the machine (`MemTotal`), or `None` where roomia cannot read it.
pub fn total_memory() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        mem_total(&text)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn mem_total(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let kib = line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?;
    kib.checked_mul(1024)
}

/// Resident memory in MB of process `pid` and its descendants, or `None` where roomia cannot
/// read it or the process is gone. Used to learn what a gate command costs (`admission_costs`).
pub fn process_tree_rss_mb(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        linux::process_tree_rss_mb(pid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn mem_available(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib = line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?;
    kib.checked_mul(1024)
}

/// Hand the terminal to an interactive CLI: replace this process with `cmd`, so the CLI gets the
/// terminal's signals directly. Returns only on failure.
pub fn exec(cmd: Command) -> std::io::Error {
    roomia_platform::process::exec_replace(cmd)
}

pub trait Platform {
    fn foreground_pid(&self, pty_leader_pid: u32) -> Option<u32>;
    fn freeze(&self, pid: u32) -> Result<()>;
    fn thaw(&self, pid: u32) -> Result<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SandboxMode {
    Required,
    BestEffort,
    Off,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SandboxHome {
    #[default]
    HideSecrets,
    Private,
    Real,
}

pub(crate) struct HomeMounts<'a> {
    pub home: &'a Path,
    pub mode: SandboxHome,
    pub hide: &'a [PathBuf],
}

#[cfg(any(target_os = "linux", test, feature = "test-support"))]
pub(crate) fn test_fixture_cache(home: &Path) -> PathBuf {
    home.join(".cache/roomia/test-fixtures")
}

/// Build variables of the toolchains: (marker files, variable, subfolder of the scratch folder).
/// A variable is exported only when one of its marker files is in the checkout. Another
/// language is one more row.
const BUILD_VARS: &[(&[&str], &str, &str)] = &[
    (&["Cargo.toml"], "CARGO_TARGET_DIR", "cargo-target"),
    (&["go.mod"], "GOCACHE", "go-cache"),
    (&["package.json"], "npm_config_cache", "npm-cache"),
    (&["CMakeLists.txt", "Makefile"], "CCACHE_DIR", "ccache"),
];

/// The build variables (and their scratch subfolders) of the toolchains `checkout` uses.
pub(crate) fn build_vars(checkout: &Path) -> Vec<(&'static str, &'static str)> {
    build_vars_in(BUILD_VARS, checkout)
}

fn build_vars_in(
    table: &[(&[&str], &'static str, &'static str)],
    checkout: &Path,
) -> Vec<(&'static str, &'static str)> {
    table
        .iter()
        .filter(|(markers, ..)| markers.iter().any(|marker| checkout.join(marker).is_file()))
        .map(|&(_, var, sub)| (var, sub))
        .collect()
}

/// Folders a CLI keeps its own program code in, inside its state folder: Cursor's (Grok Build)
/// `downloads`, `runtime`, `bin`, `bundled` and `agent-host` in `~/.grok`; agy's `bin`,
/// `builtin` and `plugin_cli_shims`; Claude's `local` install and `plugins`; Copilot's
/// `installed-plugins` and `pkg`; installed packages (`node_modules`, `versions`).
const PROGRAM_FOLDERS: &[&str] = &[
    "agent-host",
    "bin",
    "builtin",
    "bundled",
    "downloads",
    "extensions",
    "installed-plugins",
    "local",
    "node_modules",
    "pkg",
    "plugin_cli_shims",
    "plugins",
    "runtime",
    "versions",
];

/// What to bind read-only so an agent can't replace the code of a CLI that is installed inside
/// its own writable state (Cursor's `agent` runs `~/.grok/downloads/agent-host-…`): the user and
/// roomia run that CLI outside the sandbox. Two parts: the [`PROGRAM_FOLDERS`] in each writable
/// folder, and, for any other layout, the folder right below a writable folder holding a file on
/// the way from `program` (looked up in `path`, else this process's PATH) to the file that runs,
/// or that file itself when it sits there directly.
pub(crate) fn installed_program_mounts(
    program: &OsStr,
    path: Option<&OsStr>,
    writable: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    let path = path
        .map(OsStr::to_owned)
        .or_else(|| std::env::var_os("PATH"));
    let mut path_dirs: Vec<PathBuf> = path
        .iter()
        .chain(std::env::var_os("PATH").iter())
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .collect();
    path_dirs.dedup();
    let found = if Path::new(program).components().count() > 1 {
        Some(PathBuf::from(program))
    } else {
        path.as_deref().and_then(|path| {
            std::env::split_paths(path)
                .filter(|dir| dir.is_absolute())
                .find_map(|dir| roomia_platform::fs::program_in(&dir, program))
        })
    };
    // Every name on the way to the program, and every PATH folder: a folder in PATH inside a
    // writable folder could take another program of any name.
    let mut names = path_dirs;
    let mut next = found;
    while let Some(link) = next.take() {
        if names.len() > 1000 || names.contains(&link) {
            break;
        }
        next = std::fs::read_link(&link)
            .ok()
            .map(|target| link.parent().unwrap_or(Path::new("/")).join(target));
        names.push(link);
    }
    let writable: Vec<(PathBuf, PathBuf)> = writable
        .iter()
        .map(|dir| {
            let real = roomia_platform::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
            (dir.clone(), real)
        })
        .collect();
    let mut mounts = std::collections::BTreeSet::new();
    for (_, dir) in &writable {
        for name in PROGRAM_FOLDERS {
            let folder = dir.join(name);
            if std::fs::symlink_metadata(&folder).is_ok_and(|meta| meta.is_dir()) {
                mounts.insert(folder);
            }
        }
    }
    for name in names {
        // As written and with its folders' links followed: a link to a folder in the writable
        // folder could be pointed elsewhere.
        let real = name
            .parent()
            .and_then(|dir| roomia_platform::fs::canonicalize(dir).ok())
            .zip(name.file_name())
            .map(|(dir, file)| dir.join(file));
        for candidate in std::iter::once(name.clone()).chain(real) {
            for (written, dir) in &writable {
                let Some((base, rest)) = [dir, written]
                    .into_iter()
                    .find_map(|base| Some((base, candidate.strip_prefix(base).ok()?)))
                else {
                    continue;
                };
                let Some(first) = rest.components().next() else {
                    continue;
                };
                let entry = dir.join(first);
                anyhow::ensure!(
                    !std::fs::symlink_metadata(base.join(first))
                        .is_ok_and(|meta| meta.is_symlink()),
                    "{} reaches its program through a link inside the folder it may write ({}), \
                     which the agent could point elsewhere; install it outside that folder or \
                     replace the link with the folder",
                    program.to_string_lossy(),
                    entry.display()
                );
                if entry.exists() {
                    mounts.insert(entry);
                }
            }
        }
    }
    Ok(mounts.into_iter().collect())
}

/// [`installed_program_mounts`] for the program `cmd` runs, looked up in its PATH.
pub(crate) fn program_mounts(cmd: &Command, writable: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let path = cmd
        .get_envs()
        .find(|(key, _)| {
            if cfg!(windows) {
                key.eq_ignore_ascii_case("PATH")
            } else {
                *key == "PATH"
            }
        })
        .and_then(|(_, value)| value);
    installed_program_mounts(cmd.get_program(), path, writable)
}

#[derive(Clone, Copy)]
pub(crate) struct SandboxPolicy<'a> {
    pub routing: &'a Path,
    pub role: Option<&'a crate::roles::Resolved>,
    pub hooks: Option<&'a Path>,
    pub native: bool,
    /// The agent reaches the desktop keyring over a filtered session bus (Linux only).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub keyring: bool,
}

/// A role that is not a plain workspace editor with network always gets the required sandbox.
pub(crate) fn effective_sandbox_mode(
    role: Option<&crate::roles::Resolved>,
    mode: SandboxMode,
) -> SandboxMode {
    if role.is_some_and(|role| {
        role.capabilities.scope() != crate::roles::EditScope::Workspace
            || !role.capabilities.network
    }) {
        SandboxMode::Required
    } else {
        mode
    }
}

pub(crate) fn sandbox(
    cmd: Command,
    room: &Path,
    workspace: &Path,
    policy: SandboxPolicy<'_>,
    mode: SandboxMode,
    home: HomeMounts<'_>,
    writable_dirs: impl FnOnce() -> Result<Vec<PathBuf>>,
) -> Result<Command> {
    let mode = effective_sandbox_mode(policy.role, mode);
    if mode == SandboxMode::Off {
        return Ok(cmd);
    }
    #[cfg(target_os = "linux")]
    let result = linux::prepare_sandbox(room, workspace, policy, home, &cmd, writable_dirs)
        .map(|wrap| -> Box<dyn FnOnce(Command) -> Command> { Box::new(wrap) });
    #[cfg(any(windows, target_os = "macos"))]
    let result = roomwrap::prepare_sandbox(room, workspace, policy, home, &cmd, writable_dirs)
        .map(|wrap| -> Box<dyn FnOnce(Command) -> Command> { Box::new(wrap) });
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let result: Result<Box<dyn FnOnce(Command) -> Command>> = {
        let _ = (room, workspace, policy, home, writable_dirs);
        Err(anyhow::anyhow!(
            "the OpenCode sandbox requires Linux, Windows or macOS"
        ))
    };
    match result {
        Ok(wrap) => Ok(wrap(cmd)),
        Err(_) if mode == SandboxMode::BestEffort => Ok(cmd),
        Err(error) if policy.native => Err(error.context("provider role sandbox unavailable")),
        Err(error) => Err(error.context("OpenCode sandbox unavailable")),
    }
}

/// Prepare the platform sandbox for all test commands in an integration checkout.
pub(crate) fn test_sandbox(
    room: &crate::room::Room,
    checkout: &Path,
) -> Result<impl Fn(Command) -> Command> {
    #[cfg(target_os = "linux")]
    {
        use anyhow::Context;

        let home = std::env::var_os("HOME").context("no home directory for the test sandbox")?;
        let (mode, mut hide) = crate::call_policy::sandbox_home(room.path())?;
        let settings = crate::route::Settings::load(room.path())?;
        hide.extend(
            settings
                .agents()
                .filter_map(|name| settings.config_dir(name).map(Path::to_owned)),
        );
        linux::prepare_test_sandbox(
            checkout,
            HomeMounts {
                home: Path::new(&home),
                mode,
                hide: &hide,
            },
        )
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        use anyhow::Context;

        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .or_else(|| std::env::var_os("HOME"))
            .context("no home directory for the test sandbox")?;
        let (mode, mut hide) = crate::call_policy::sandbox_home(room.path())?;
        let settings = crate::route::Settings::load(room.path())?;
        hide.extend(
            settings
                .agents()
                .filter_map(|name| settings.config_dir(name).map(Path::to_owned)),
        );
        roomwrap::prepare_test_sandbox(
            checkout,
            HomeMounts {
                home: Path::new(&home),
                mode,
                hide: &hide,
            },
        )
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        let _ = (room, checkout);
        Err::<fn(Command) -> Command, _>(anyhow::anyhow!(
            "the test sandbox requires Linux, Windows or macOS"
        ))
    }
}

/// The primary account's state for a call without its own config dir; the leader session's
/// `CLAUDE_CONFIG_DIR` or `CODEX_HOME` never decides it.
pub(crate) fn native_state(agent: &str, home: &Path) -> Result<Vec<PathBuf>> {
    use std::io;
    let primary =
        |default: &str| crate::quota::primary_dir(agent).unwrap_or_else(|| home.join(default));
    let paths = match agent {
        "codex" => vec![primary(".codex")],
        "claude" => vec![primary(".claude"), home.join(".claude.json")],
        "agy" => vec![home.join(".gemini/antigravity-cli")],
        _ => Vec::new(),
    };
    paths
        .into_iter()
        .filter_map(|path| match roomia_platform::fs::canonicalize(&path) {
            Ok(path) => Some(Ok(path)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => Some(Err(error.into())),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn a_cli_installed_in_its_writable_state_is_bound_read_only() -> Result<()> {
        use std::{fs, os::unix::fs::symlink};
        let root = tempfile::tempdir()?;
        let root = roomia_platform::fs::canonicalize(root.path())?;
        let (bin, grok) = (root.join("bin"), root.join(".grok"));
        for dir in [&bin, &grok.join("versions/1"), &grok.join("sessions")] {
            fs::create_dir_all(dir)?;
        }
        let writable = std::slice::from_ref(&grok);
        let path = std::ffi::OsString::from(&bin);
        let mounts = |program: &OsStr| installed_program_mounts(program, Some(&path), writable);
        // Program folders by name, state left writable, even with no CLI found.
        assert_eq!(mounts(OsStr::new("agent"))?, [grok.join("versions")]);
        // PATH's `agent` -> ~/.grok/odd/agent-host: a layout the names don't cover.
        fs::create_dir(grok.join("odd"))?;
        let real = grok.join("odd/agent-host");
        fs::write(&real, "")?;
        crate::make_test_program(&real)?;
        symlink(&real, bin.join("agent"))?;
        assert_eq!(
            mounts(OsStr::new("agent"))?,
            [grok.join("odd"), grok.join("versions")]
        );
        // A program right in the writable folder is bound itself.
        let direct = grok.join("direct");
        fs::write(&direct, "")?;
        assert!(mounts(direct.as_os_str())?.contains(&direct));
        // A link in the writable folder on the way can be pointed elsewhere: refused.
        symlink(grok.join("odd"), grok.join("current"))?;
        fs::remove_file(bin.join("agent"))?;
        symlink(grok.join("current/agent-host"), bin.join("agent"))?;
        assert!(mounts(OsStr::new("agent")).is_err());
        // Not inside a writable folder: nothing to bind.
        assert!(
            installed_program_mounts(OsStr::new("agent"), Some(&path), &[root.join("other")])?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn build_vars_follow_the_marker_files_of_the_checkout() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(build_vars(dir.path()).is_empty());
        for (marker, var, sub) in [
            ("Cargo.toml", "CARGO_TARGET_DIR", "cargo-target"),
            ("go.mod", "GOCACHE", "go-cache"),
            ("package.json", "npm_config_cache", "npm-cache"),
            ("CMakeLists.txt", "CCACHE_DIR", "ccache"),
            ("Makefile", "CCACHE_DIR", "ccache"),
        ] {
            let checkout = tempfile::tempdir()?;
            std::fs::write(checkout.path().join(marker), "")?;
            assert_eq!(build_vars(checkout.path()), [(var, sub)], "{marker}");
        }
        let both = tempfile::tempdir()?;
        for marker in ["Cargo.toml", "package.json", "Makefile", "CMakeLists.txt"] {
            std::fs::write(both.path().join(marker), "")?;
        }
        let vars: Vec<_> = build_vars(both.path())
            .iter()
            .map(|(var, _)| *var)
            .collect();
        assert_eq!(vars, ["CARGO_TARGET_DIR", "npm_config_cache", "CCACHE_DIR"]);
        // A directory named like a marker is not one.
        let folder = tempfile::tempdir()?;
        std::fs::create_dir(folder.path().join("Cargo.toml"))?;
        assert!(build_vars(folder.path()).is_empty());
        // Another language is one more row.
        let table: &[(&[&str], &'static str, &'static str)] = &[
            (&["Cargo.toml"], "X", "x"),
            (&["mix.exs"], "MIX_BUILD_PATH", "mix"),
        ];
        std::fs::write(folder.path().join("mix.exs"), "")?;
        assert_eq!(
            build_vars_in(table, folder.path()),
            [("MIX_BUILD_PATH", "mix")]
        );
        Ok(())
    }

    use super::*;

    #[test]
    fn mem_total_reads_kibibytes_from_meminfo() {
        assert_eq!(
            mem_total("MemTotal: 8388608 kB\nMemFree: 1 kB\n"),
            Some(8 << 30)
        );
        assert_eq!(mem_total("MemAvailable: 1 kB\n"), None);
    }

    #[test]
    fn mem_available_reads_kibibytes_from_meminfo() {
        let meminfo =
            "MemTotal:       32617516 kB\nMemFree:  1000 kB\nMemAvailable:    4194304 kB\n";
        assert_eq!(mem_available(meminfo), Some(4 << 30));
        assert_eq!(mem_available("MemTotal: 1 kB\n"), None);
        assert_eq!(mem_available("MemAvailable: lots\n"), None);
    }

    #[test]
    fn sandbox_modes_control_setup_failure() -> Result<()> {
        let room = Path::new("/unused");
        let policy = room.join("routing.toml");
        let unavailable = || anyhow::bail!("fixture setup failure");
        let required = sandbox(
            Command::new("opencode"),
            room,
            room,
            SandboxPolicy {
                routing: &policy,
                role: None,
                hooks: None,
                native: false,
                keyring: false,
            },
            SandboxMode::Required,
            HomeMounts {
                home: room,
                mode: SandboxHome::Real,
                hide: &[],
            },
            unavailable,
        )
        .unwrap_err();
        assert!(
            required
                .to_string()
                .contains("OpenCode sandbox unavailable")
        );
        let fallback = sandbox(
            Command::new("opencode"),
            room,
            room,
            SandboxPolicy {
                routing: &policy,
                role: None,
                hooks: None,
                native: false,
                keyring: false,
            },
            SandboxMode::BestEffort,
            HomeMounts {
                home: room,
                mode: SandboxHome::Real,
                hide: &[],
            },
            unavailable,
        )?;
        assert_eq!(fallback.get_program(), "opencode");
        let disabled = sandbox(
            Command::new("opencode"),
            room,
            room,
            SandboxPolicy {
                routing: &policy,
                role: None,
                hooks: None,
                native: false,
                keyring: false,
            },
            SandboxMode::Off,
            HomeMounts {
                home: room,
                mode: SandboxHome::Real,
                hide: &[],
            },
            || panic!("disabled sandbox attempted setup"),
        )?;
        assert_eq!(disabled.get_program(), "opencode");
        Ok(())
    }
}

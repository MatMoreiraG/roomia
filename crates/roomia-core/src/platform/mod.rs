use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::Result;

/// The neutral OS layer, re-exported for crates that do not depend on it directly.
pub use roomia_platform as os;

#[cfg(any(target_os = "linux", windows, target_os = "macos", test))]
mod git_config;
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
    // The socket of git-credential-cache hands out the logins it holds.
    ".git-credential-cache",
    ".cache/git/credential",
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

/// Secrets outside the home's usual places: Cargo's login under a custom `CARGO_HOME`, and
/// git-credential-cache's socket under a custom `XDG_CACHE_HOME`.
pub(crate) fn extra_secret_paths() -> Vec<PathBuf> {
    [
        ("CARGO_HOME", "credentials.toml"),
        ("CARGO_HOME", "credentials"),
        ("XDG_CACHE_HOME", "git/credential"),
    ]
    .into_iter()
    .filter_map(|(var, name)| Some(PathBuf::from(std::env::var_os(var)?).join(name)))
    .filter(|path| path.is_absolute())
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

/// Program code each CLI keeps in its own state, which the user and roomia also run outside the
/// sandbox, so these are bound read-only: Cursor's (Grok Build) `agent` runs
/// `~/.grok/downloads/agent-host-…`; agy keeps its shims in `bin`, `builtin` and
/// `plugin_cli_shims`; Copilot imports a newer `pkg/*/index.js` and its plugins; Claude its
/// `local` install and `plugins`; OpenCode installs packages and ripgrep and loads every
/// `plugin`/`tool` script of its config. Rows are (CLI, state folder, names): the state folder is
/// the CLI's own (the first writable one, a second account's included) when empty, every
/// writable folder when `*`, else the one of that name. A missing name is not bound, so the CLI's
/// adapter makes empty the ones it loads once present (Copilot's `pkg`, OpenCode's loaders).
const STATE_CODE: &[(&str, &str, &[&str])] = &[
    ("agy", "", &["bin", "builtin", "plugin_cli_shims"]),
    ("claude", "", &["local", "plugins"]),
    ("copilot", "", &["installed-plugins", "pkg"]),
    ("cursor", ".cursor", &["extensions"]),
    (
        "cursor",
        ".grok",
        &[
            "agent-host",
            "bin",
            "bundled",
            "downloads",
            "runtime",
            "versions",
        ],
    ),
    (
        "opencode",
        "*",
        &[
            "bin",
            "node_modules",
            "packages",
            "plugin",
            "plugins",
            "tool",
            "tools",
        ],
    ),
];

/// Folders, in the same form, whose files a running session of the CLI executes or trusts, shared
/// by every run: Claude's shell snapshot, sourced before each Bash command, its session
/// environment, the jobs and service its background service starts, and the editor lock files
/// holding the token of the editor's local server. Linux gives each sandboxed run an empty one of
/// its own; roomwrap can only deny them.
const STATE_PRIVATE: &[(&str, &str, &[&str])] = &[(
    "claude",
    "",
    &["daemon", "ide", "jobs", "session-env", "shell-snapshots"],
)];

/// Create each of `names` in `dir` that doesn't exist, as an empty folder: a CLI loads code from
/// it once present, so it must exist for the sandbox to bind it read-only. A link is left for the
/// sandbox to refuse.
pub(crate) fn make_missing(dir: &Path, names: &[&str]) -> Result<()> {
    for name in names {
        let folder = dir.join(name);
        match std::fs::symlink_metadata(&folder) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&folder)?
            }
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
    }
    Ok(())
}

/// A layout the sandbox can't make safe: never run the CLI unsandboxed over it, even best-effort,
/// since the agent may have made it.
#[derive(Debug)]
pub(crate) struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Whether `error` is a layout that must not run unsandboxed: the CLI's state or a program folder.
fn is_refusal(error: &anyhow::Error) -> bool {
    error.is::<Refused>() || error.is::<program_folders::Refused>()
}

/// What a sandbox binds over the CLI's writable state, see [`installed_program_mounts`].
#[derive(Debug, Default, PartialEq)]
pub(crate) struct StateMounts {
    pub read_only: Vec<PathBuf>,
    pub private: Vec<PathBuf>,
}

/// Keep code the user and roomia run outside the sandbox out of the agent's reach when it lies
/// in a writable folder: the [`STATE_CODE`] folders, the folder right below a writable folder
/// holding a PATH folder (created empty when missing, so no program of any name can be planted
/// there), and the one holding a file on the way from `program` (looked up in `path`, else this
/// process's PATH) to the file that runs, or that file itself. A link at that level is refused:
/// the agent could point it elsewhere.
pub(crate) fn installed_program_mounts(
    cli: Option<&str>,
    program: &OsStr,
    path: Option<&OsStr>,
    writable: &[PathBuf],
) -> Result<StateMounts> {
    let path = path
        .map(OsStr::to_owned)
        .or_else(|| std::env::var_os("PATH"));
    let mut path_dirs: Vec<PathBuf> = path
        .iter()
        .chain(std::env::var_os("PATH").iter())
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .collect();
    path_dirs.sort();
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
    let mut chain = Vec::new();
    let mut next = found;
    while let Some(link) = next.take() {
        if chain.len() > 100 || chain.contains(&link) {
            break;
        }
        next = std::fs::read_link(&link)
            .ok()
            .map(|target| link.parent().unwrap_or(Path::new("/")).join(target));
        chain.push(link);
    }
    let mut mounts = StateMounts::default();
    let mut read_only = std::collections::BTreeSet::new();
    let link_refused = |entry: &Path, why: &str| -> Result<()> {
        if std::fs::symlink_metadata(entry).is_ok_and(|meta| meta.is_symlink()) {
            return Err(Refused(format!(
                "{} is a link in a folder the sandboxed agent may write, so the agent could \
                 point it elsewhere ({why}); replace the link with the folder it points to",
                entry.display()
            ))
            .into());
        }
        Ok(())
    };
    for (index, dir) in writable.iter().enumerate() {
        let real = roomia_platform::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        let named = |table: &[(&str, &str, &'static [&'static str])]| {
            table
                .iter()
                .filter(|(of, state, _)| {
                    cli == Some(*of)
                        && match *state {
                            "" => index == 0 && real.is_dir(),
                            "*" => true,
                            name => real.file_name() == Some(OsStr::new(name)),
                        }
                })
                .flat_map(|(_, _, names)| names.iter())
                .map(|sub| real.join(sub))
                .collect::<Vec<_>>()
        };
        for folder in named(STATE_CODE) {
            link_refused(&folder, "the CLI runs code from it")?;
            if folder.is_dir() {
                read_only.insert(folder);
            }
        }
        for folder in named(STATE_PRIVATE) {
            link_refused(&folder, "the CLI acts on what it finds there")?;
            std::fs::create_dir_all(&folder)?;
            mounts.private.push(folder);
        }
        // Each name as written, with its folders' links followed, and wholly resolved.
        let candidates = |name: &Path| {
            let parent = resolved(name.parent().unwrap_or(name))
                .zip(name.file_name())
                .map(|(dir, file)| dir.join(file));
            // `..` taken as written too: a folder roomia makes would change where it leads.
            let lexical = name.components().fold(PathBuf::new(), |mut path, part| {
                match part {
                    std::path::Component::ParentDir => _ = path.pop(),
                    part => path.push(part),
                }
                path
            });
            [Some(name.to_owned()), parent, resolved(name), Some(lexical)]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
        };
        let first_level = |candidate: &Path| {
            [&real, dir].into_iter().find_map(|base| {
                let first = candidate.strip_prefix(base).ok()?.components().next();
                match first {
                    None => Some((base.clone(), None)),
                    Some(std::path::Component::Normal(first)) => {
                        Some((base.clone(), Some(first.to_owned())))
                    }
                    // `..` names no folder below this one.
                    Some(_) => None,
                }
            })
        };
        for (names, is_path) in [(&path_dirs, true), (&chain, false)] {
            for name in names {
                for candidate in candidates(name) {
                    let Some((base, first)) = first_level(&candidate) else {
                        continue;
                    };
                    let Some(first) = first else {
                        // The writable folder itself: only a CLI's own file may sit there.
                        if is_path {
                            return Err(Refused(format!(
                                "{} is in PATH but the sandboxed agent may write it, so it \
                                 could plant a program there; take it out of PATH",
                                name.display()
                            ))
                            .into());
                        }
                        continue;
                    };
                    link_refused(
                        &base.join(&first),
                        &format!("on the way to {}", name.display()),
                    )?;
                    let entry = real.join(&first);
                    if is_path && !entry.exists() {
                        std::fs::create_dir(&entry)?;
                    }
                    if entry.exists() {
                        read_only.insert(entry);
                    }
                }
            }
        }
    }
    mounts.read_only = read_only.into_iter().collect();
    Ok(mounts)
}

/// `path` with links followed as far as it exists, the rest appended as written: a PATH folder
/// may not exist yet below a link.
fn resolved(path: &Path) -> Option<PathBuf> {
    let mut rest = Vec::new();
    let mut base = path;
    loop {
        if let Ok(real) = roomia_platform::fs::canonicalize(base) {
            return Some(rest.iter().rev().fold(real, |dir, name| dir.join(name)));
        }
        rest.push(base.file_name()?);
        base = base.parent()?;
    }
}

/// Any failure to make the CLI's state safe: the agent may have caused it, so it never falls back
/// to an unsandboxed run.
pub(crate) fn refused(error: anyhow::Error) -> anyhow::Error {
    if error.is::<Refused>() {
        error
    } else {
        Refused(format!("{error:#}")).into()
    }
}

/// [`installed_program_mounts`] for the program `cmd` runs, looked up in its PATH.
pub(crate) fn program_mounts(
    cli: Option<&str>,
    cmd: &Command,
    writable: &[PathBuf],
) -> Result<StateMounts> {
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
    installed_program_mounts(cli, cmd.get_program(), path, writable).map_err(refused)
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
    /// The CLI whose state the writable folders are, for [`STATE_CODE`].
    pub cli: Option<&'a str>,
}

/// The check that no sandbox can write where roomia runs programs from outside it, shared by
/// bubblewrap (Linux) and roomwrap (Windows, macOS), which take the same options.
#[cfg_attr(
    not(any(target_os = "linux", windows, target_os = "macos")),
    allow(dead_code)
)]
mod program_folders {
    use std::{
        ffi::OsStr,
        fmt,
        path::{Path, PathBuf},
    };

    use anyhow::Result;

    use crate::roles::{EditScope, Resolved};

    /// What a mount option makes of a folder and all below it (`rw`, `ro` or `hidden`).
    pub(super) type Rule = (&'static str, PathBuf);

    /// The sandbox would leave a program folder writable. Unlike a setup failure, this never
    /// makes a `best-effort` call run without the sandbox, where even more is writable.
    #[derive(Debug)]
    pub(super) struct Refused {
        dir: PathBuf,
        writable: PathBuf,
    }

    impl fmt::Display for Refused {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "roomia looks in {} for programs it runs outside the sandbox, and {} would be \
                 writable inside it, so a program put there could run outside the sandbox on the \
                 next call; use a room and workspace that don't overlap that folder, or run \
                 roomia from a folder the call can't write",
                self.dir.display(),
                self.writable.display()
            )
        }
    }

    impl std::error::Error for Refused {}

    /// The error for a sandbox that could not be set up before its mounts were known: the refusal
    /// when a writable `workspace` alone calls for it, so that no other failure hides it from a
    /// `best-effort` call, else `error`.
    pub(super) fn refusal_or(
        error: anyhow::Error,
        sandbox: &Path,
        workspace: &Path,
        role: Option<&Resolved>,
    ) -> anyhow::Error {
        if role.is_some_and(|role| role.capabilities.scope() != EditScope::Workspace) {
            return error;
        }
        let workspace = workspace.as_os_str();
        ensure_stay_read_only(sandbox, [OsStr::new("--bind"), workspace, workspace])
            .err()
            .filter(|refusal| refusal.is::<Refused>())
            .unwrap_or(error)
    }

    /// The folders roomia runs programs from outside the sandbox (its own, the sandbox tool's,
    /// Git's and every folder searched for a program or a helper such as `gh`, see
    /// `roomia_platform::programs`) must not be writable from inside: a program put there would
    /// run outside the sandbox on the next call. `args` are the sandbox's options, `sandbox` the
    /// tool that takes them.
    pub(super) fn ensure_stay_read_only<'a>(
        sandbox: &Path,
        args: impl IntoIterator<Item = &'a OsStr>,
    ) -> Result<()> {
        let own = std::env::current_exe()?;
        let git = roomia_platform::programs::git_path();
        let beside = [Some(own.as_path()), Some(sandbox), git.as_deref()]
            .into_iter()
            .flatten()
            .filter_map(|program| program.parent().map(Path::to_path_buf));
        let home = roomia_platform::dirs::home()
            .and_then(|home| roomia_platform::fs::canonicalize(home).ok());
        let rules = mount_rules(args);
        // The helper folders include every install folder.
        for dir in beside.chain(roomia_platform::programs::helper_dirs()) {
            ensure_folder(&dir, home.as_deref(), &rules)?;
        }
        Ok(())
    }

    /// Refuse a program folder that is in a writable folder or holds one (programs also load
    /// files from the folders below their own). One that doesn't exist yet counts by the nearest
    /// folder above it, where it could be made, and a link also by the folder it is in, where it
    /// could be pointed elsewhere.
    pub(super) fn ensure_folder(dir: &Path, home: Option<&Path>, rules: &[Rule]) -> Result<()> {
        let nearest = dir
            .ancestors()
            .find_map(|dir| roomia_platform::fs::canonicalize(dir).ok());
        let links = dir
            .ancestors()
            .filter(|path| path.is_symlink())
            .filter_map(|link| roomia_platform::fs::canonicalize(link.parent()?).ok());
        let around = nearest
            .into_iter()
            .chain(links)
            .find_map(|folder| writable_at(rules, &folder));
        // A program dropped straight in the home (or above it) doesn't make every project there
        // part of a program folder.
        let inside = || {
            let real = roomia_platform::fs::canonicalize(dir)
                .ok()
                .filter(|real| home.is_none_or(|home| !home.starts_with(real)))?;
            rules
                .iter()
                .filter(|(_, target)| target.starts_with(&real))
                .find_map(|(_, target)| writable_at(rules, target))
        };
        if let Some(target) = around.or_else(inside) {
            return Err(Refused {
                dir: dir.to_path_buf(),
                writable: target.to_path_buf(),
            }
            .into());
        }
        Ok(())
    }

    /// The writable folder that makes `path` writable, if one does. As in bwrap, the last option
    /// that covers a path decides.
    fn writable_at<'a>(rules: &'a [Rule], path: &Path) -> Option<&'a Path> {
        rules
            .iter()
            .rfind(|(_, target)| path.starts_with(target))
            .filter(|(rule, _)| *rule == "rw")
            .map(|(_, target)| target.as_path())
    }

    /// The mounts in `args`, in order, by their real paths.
    ///
    /// A writable `/` is left out. Only the Linux sandbox of a provider that brings its own
    /// sandbox has one (`linux::sandbox_root`), every other mount of `/` being refused, and
    /// counting it would refuse all those calls.
    pub(super) fn mount_rules<'a>(args: impl IntoIterator<Item = &'a OsStr>) -> Vec<Rule> {
        let mut rules = Vec::new();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let (rule, target) = match arg.to_str() {
                Some("--bind" | "--dev-bind") => ("rw", args.nth(1)),
                Some("--ro-bind") => ("ro", args.nth(1)),
                Some("--tmpfs" | "--dev" | "--proc") => ("hidden", args.next()),
                Some("--profile" | "--chdir" | "--perms" | "--size") => {
                    args.next();
                    continue;
                }
                _ => continue,
            };
            let Some(target) = target.map(Path::new) else {
                break;
            };
            if rule == "rw" && target.parent().is_none() {
                continue;
            }
            let real = roomia_platform::fs::canonicalize(target);
            rules.push((rule, real.unwrap_or_else(|_| target.to_path_buf())));
        }
        rules
    }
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
    let best_effort = mode == SandboxMode::BestEffort;
    match result {
        Ok(wrap) => Ok(wrap(cmd)),
        Err(error) if best_effort && !is_refusal(&error) => Ok(cmd),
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
        let mounts = |program: &OsStr, path: &OsStr| {
            installed_program_mounts(Some("cursor"), program, Some(path), writable)
                .map(|m| m.read_only)
        };
        let refused = |result: Result<Vec<PathBuf>>| result.is_err_and(|e| e.is::<Refused>());
        let path = bin.as_os_str();
        // The CLI's code folders by name, its state left writable, even with no CLI found.
        assert_eq!(mounts(OsStr::new("agent"), path)?, [grok.join("versions")]);
        // PATH's `agent` -> ~/.grok/odd/agent-host: a layout the names don't cover.
        fs::create_dir(grok.join("odd"))?;
        let real = grok.join("odd/agent-host");
        fs::write(&real, "")?;
        crate::make_test_program(&real)?;
        symlink(&real, bin.join("agent"))?;
        let both = [grok.join("odd"), grok.join("versions")];
        assert_eq!(mounts(OsStr::new("agent"), path)?, both);
        // A program right in the writable folder is bound itself.
        let direct = grok.join("direct");
        fs::write(&direct, "")?;
        assert!(mounts(direct.as_os_str(), path)?.contains(&direct));
        // A link in the writable folder on the way, or as a code folder, could be pointed
        // elsewhere: refused, even for a best-effort sandbox.
        symlink(grok.join("odd"), grok.join("current"))?;
        fs::remove_file(bin.join("agent"))?;
        symlink(grok.join("current/agent-host"), bin.join("agent"))?;
        assert!(refused(mounts(OsStr::new("agent"), path)));
        fs::remove_file(bin.join("agent"))?;
        symlink(grok.join("sessions"), grok.join("runtime"))?;
        assert!(refused(mounts(OsStr::new("agent"), path)));
        fs::remove_file(grok.join("runtime"))?;
        // A PATH folder in the writable folder, also through a link from outside, and also
        // before it exists: no program of any name may be planted there.
        let joined = |dirs: &[PathBuf]| std::env::join_paths(dirs).unwrap();
        let tools = grok.join("tools/bin");
        assert!(!tools.exists());
        let path = joined(&[bin.clone(), tools]);
        assert!(mounts(OsStr::new("agent"), &path)?.contains(&grok.join("tools")));
        assert!(grok.join("tools").is_dir());
        symlink(grok.join("odd"), root.join("bin2"))?;
        let path = joined(&[root.join("bin2")]);
        assert!(mounts(OsStr::new("agent"), &path)?.contains(&grok.join("odd")));
        // The writable folder itself in PATH can't be protected: refused.
        assert!(refused(mounts(
            OsStr::new("agent"),
            &joined(std::slice::from_ref(&grok))
        )));
        // A PATH folder below a link, not made yet: bound by where it would be.
        let path = joined(&[root.join("bin2/later/bin")]);
        assert!(mounts(OsStr::new("agent"), &path)?.contains(&grok.join("odd")));
        // `..` names no folder below the writable one.
        let up = joined(&[grok.join("../bin")]);
        assert!(
            !mounts(OsStr::new("agent"), &up)?
                .iter()
                .any(|dir| !dir.starts_with(&grok))
        );
        // A `..` past a folder roomia makes leads where it says.
        let back = joined(&[grok.join("made/../sessions")]);
        assert!(mounts(OsStr::new("agent"), &back)?.contains(&grok.join("sessions")));
        // Claude's own folder missing: its names go nowhere else, not into its file.
        let file = root.join(".claude.json");
        fs::write(&file, "{}")?;
        let state = installed_program_mounts(
            Some("claude"),
            OsStr::new("claude"),
            Some(bin.as_os_str()),
            &[file],
        )?;
        assert_eq!(state, StateMounts::default());
        // Claude's shell snapshots and the like are its own per sandboxed run, in whatever folder
        // its account keeps (a second account's `claude2`), and its plugins are read-only.
        let claude = root.join("claude2");
        fs::create_dir_all(claude.join("plugins"))?;
        let state = installed_program_mounts(
            Some("claude"),
            OsStr::new("claude"),
            Some(bin.as_os_str()),
            &[claude.clone(), grok.clone()],
        )?;
        assert_eq!(state.read_only, [claude.join("plugins")]);
        assert_eq!(state.private.len(), 5);
        assert!(
            state
                .private
                .iter()
                .all(|dir| dir.starts_with(&claude) && dir.is_dir())
        );
        // Another CLI's names, or no CLI: only what PATH and the program need.
        for cli in [None, Some("copilot")] {
            let other = installed_program_mounts(
                cli,
                OsStr::new("agent"),
                Some(bin.as_os_str()),
                std::slice::from_ref(&grok),
            )?;
            assert_eq!(other, StateMounts::default());
        }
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
    fn a_program_in_the_home_itself_does_not_refuse_the_projects_there() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(temp.path())?;
        let project = home.join("project");
        std::fs::create_dir(&project)?;
        let check = |dir: &Path, home: Option<&Path>, writable: &Path| {
            program_folders::ensure_folder(dir, home, &[("rw", writable.to_path_buf())])
        };
        check(&home, Some(&home), &project)?;
        // Any other program folder may hold no writable one, and the home must not be writable.
        assert!(check(&home, None, &project).is_err());
        assert!(check(&home, Some(&home), &home).is_err());
        Ok(())
    }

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

    /// Here the program folder is the one roomia itself (the test) runs from.
    #[test]
    fn best_effort_refuses_a_writable_program_folder() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(temp.path())?;
        let room = home.join("room");
        let routing = room.join("routing.toml");
        let exe = roomia_platform::fs::canonicalize(std::env::current_exe()?)?;
        let own = exe.parent().unwrap();
        let run = |mode: SandboxMode, setup_fails: bool| {
            sandbox(
                Command::new("opencode"),
                &room,
                own,
                SandboxPolicy {
                    routing: &routing,
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: None,
                },
                mode,
                HomeMounts {
                    home: &home,
                    mode: SandboxHome::Real,
                    hide: &[],
                },
                move || {
                    anyhow::ensure!(!setup_fails, "fixture setup failure");
                    Ok(Vec::new())
                },
            )
        };
        // Another failure on the way does not hide the refusal.
        for setup_fails in [false, true] {
            for mode in [SandboxMode::BestEffort, SandboxMode::Required] {
                let error = run(mode, setup_fails).expect_err("a writable program folder");
                assert!(error.is::<program_folders::Refused>(), "{error:#}");
            }
        }
        assert_eq!(run(SandboxMode::Off, false)?.get_program(), "opencode");
        Ok(())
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
                cli: None,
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
                cli: None,
            },
            SandboxMode::BestEffort,
            HomeMounts {
                home: room,
                mode: SandboxHome::Real,
                hide: &[],
            },
            || Ok(Vec::new()),
        )?;
        assert_eq!(fallback.get_program(), "opencode");
        // The CLI's state that can't be made safe is refused even best-effort: the agent may
        // have caused it. (roomwrap is looked up first: with none, nothing runs sandboxed.)
        #[cfg(target_os = "linux")]
        let refused = sandbox(
            Command::new("opencode"),
            room,
            room,
            SandboxPolicy {
                routing: &policy,
                role: None,
                hooks: None,
                native: false,
                keyring: false,
                cli: None,
            },
            SandboxMode::BestEffort,
            HomeMounts {
                home: room,
                mode: SandboxHome::Real,
                hide: &[],
            },
            unavailable,
        );
        #[cfg(target_os = "linux")]
        assert!(refused.unwrap_err().is::<Refused>());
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
                cli: None,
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

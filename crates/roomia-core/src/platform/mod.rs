use std::{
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
    let result = linux::prepare_sandbox(room, workspace, policy, home, writable_dirs)
        .map(|wrap| -> Box<dyn FnOnce(Command) -> Command> { Box::new(wrap) });
    #[cfg(any(windows, target_os = "macos"))]
    let result = roomwrap::prepare_sandbox(room, workspace, policy, home, writable_dirs)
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
        Err(error) if best_effort && !error.is::<program_folders::Refused>() => Ok(cmd),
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

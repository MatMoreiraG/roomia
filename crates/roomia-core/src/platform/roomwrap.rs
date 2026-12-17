//! The role and test sandboxes on Windows and macOS: roomwrap, which takes bubblewrap's options.
//!
//! roomwrap runs the command in a sandbox that starts with access to none of the user's files,
//! apart from the system's own folders: a fresh app container on Windows, a Seatbelt profile on
//! macOS. Where bubblewrap mounts `/` read-only and hides secrets with empty mounts, this binds the
//! user's home read-only (or read-write where the Linux root is read-write) and hides the same
//! secrets inside it. Programs outside the home and the system's own folders (`C:\Windows` and
//! `Program Files` on Windows; `/usr`, `/opt`, `/Applications` and the like on macOS) are not
//! visible.

use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Context, Result, ensure};

use super::{HomeMounts, SandboxHome, SandboxPolicy};
use crate::roles::{Action, EditScope};

/// roomwrap's own name for the grants roomia's runs share.
const PROFILE: &str = "roomia";

/// The first run on a home grants the sandbox read access to all of it, which rewrites the
/// permissions of every file there once; later runs only check them.
const PROBE_TIMEOUT: Duration = Duration::from_secs(600);

/// What differs between Windows and macOS. Unit tests on Linux use the Windows side.
#[cfg(not(target_os = "macos"))]
mod os {
    use std::{path::PathBuf, process::Command};

    pub const BINARY: &str = "roomwrap.exe";

    /// Secrets that only exist under these names on Windows, hidden besides
    /// [`super::super::SECRET_PATHS`].
    pub const SECRET_PATHS: &[&str] = &[
        "AppData/Roaming/GitHub CLI",
        "_netrc",
        "AppData/Roaming/gnupg",
        "AppData/Roaming/gcloud",
        "AppData/Roaming/Cursor",
        "AppData/Roaming/Microsoft/Credentials",
        "AppData/Roaming/Microsoft/Protect",
        "AppData/Roaming/Microsoft/Vault",
        "AppData/Local/Microsoft/Credentials",
        "AppData/Local/Microsoft/Vault",
    ];

    /// Where programs look for the home; the last is the one Windows programs use.
    pub const HOME_VARS: &[&str] = &["HOME", "USERPROFILE"];

    /// A command that does nothing, for the probe.
    pub fn noop() -> Command {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/d", "/c", "exit 0"]);
        cmd
    }

    /// Windows' own folders, which every app container can already read and roomwrap need not
    /// (and often may not) grant.
    pub fn system_dirs() -> Vec<PathBuf> {
        [
            "SystemRoot",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
        ]
        .iter()
        .filter_map(std::env::var_os)
        .filter_map(|dir| roomia_platform::fs::canonicalize(PathBuf::from(dir)).ok())
        .collect()
    }
}

#[cfg(target_os = "macos")]
mod os {
    use std::{path::PathBuf, process::Command};

    pub const BINARY: &str = "roomwrap";

    /// Secrets that only exist under these names on macOS, hidden besides
    /// [`super::super::SECRET_PATHS`].
    pub const SECRET_PATHS: &[&str] = &[
        "Library/Keychains",
        "Library/Cookies",
        "Library/Application Support/Cursor",
        "Library/Application Support/Google/Chrome",
        "Library/Application Support/Firefox",
        "Library/Application Support/gcloud",
    ];

    pub const HOME_VARS: &[&str] = &["HOME"];

    /// A command that does nothing, for the probe.
    pub fn noop() -> Command {
        Command::new("/usr/bin/true")
    }

    /// macOS' own folders, which roomwrap already lets every sandbox read.
    pub fn system_dirs() -> Vec<PathBuf> {
        [
            "/System",
            "/usr",
            "/bin",
            "/sbin",
            "/Library",
            "/Applications",
            "/opt",
        ]
        .iter()
        .filter_map(|dir| roomia_platform::fs::canonicalize(dir).ok())
        .collect()
    }
}

/// roomwrap next to roomia's own executable, else the first one on `PATH`.
pub fn find_roomwrap() -> Option<PathBuf> {
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join(os::BINARY)));
    let on_path = std::env::var_os("PATH").into_iter().flat_map(|path| {
        std::env::split_paths(&path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(os::BINARY))
            .collect::<Vec<_>>()
    });
    beside.into_iter().chain(on_path).find(|bin| bin.is_file())
}

fn roomwrap() -> Result<PathBuf> {
    find_roomwrap().with_context(|| {
        format!(
            "{}, roomia's sandbox, was not found next to roomia or on PATH (see INSTALL.md)",
            os::BINARY
        )
    })
}

pub(super) fn prepare_sandbox(
    room: &Path,
    workspace: &Path,
    policy: SandboxPolicy<'_>,
    home: HomeMounts<'_>,
    writable_dirs: impl FnOnce() -> Result<Vec<PathBuf>>,
) -> Result<impl FnOnce(Command) -> Command> {
    let roomwrap = roomwrap()?;
    let mounts = sandbox_args(room, workspace, policy, home, &writable_dirs()?)?;
    probe(&roomwrap, &mounts)?;
    Ok(move |cmd| wrap(&roomwrap, &mounts, cmd))
}

pub(super) fn prepare_test_sandbox(
    checkout: &Path,
    home: HomeMounts<'_>,
) -> Result<impl Fn(Command) -> Command + use<>> {
    let roomwrap = roomwrap()?;
    let mounts = test_sandbox_args(checkout, home)?;
    probe(&roomwrap, &mounts)?;
    Ok(move |cmd: Command| {
        let mut mounts = mounts.clone();
        if let Some(dir) = cmd.get_current_dir() {
            mounts.args.push("--chdir".into());
            mounts.args.push(dir.into());
        }
        wrap(&roomwrap, &mounts, cmd)
    })
}

/// Run the sandbox once with the same options before handing it the real command, so a setup
/// failure (a missing grant, a path roomwrap refuses) shows here.
fn probe(roomwrap: &Path, mounts: &Mounts) -> Result<()> {
    crate::adapter::spawn(
        wrap(roomwrap, mounts, os::noop()),
        PROBE_TIMEOUT,
        |_| Ok(()),
    )
    .and_then(|output| output.ensure_success("roomwrap"))
}

/// roomwrap's options for one sandbox, and the environment the command gets on top of its own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Mounts {
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

impl Mounts {
    fn new() -> Self {
        let mut mounts = Self::default();
        mounts.flag("--profile");
        mounts.args.push(PROFILE.into());
        mounts
    }

    fn flag(&mut self, flag: &str) {
        self.args.push(flag.into());
    }

    fn bind(&mut self, flag: &str, path: &Path) {
        // roomwrap takes bubblewrap's SRC DEST pairs and needs them equal.
        self.args.push(flag.into());
        self.args.push(path.into());
        self.args.push(path.into());
    }

    fn hide(&mut self, path: &Path) {
        self.args.push("--tmpfs".into());
        self.args.push(path.into());
    }
}

/// Folders of programs the sandbox must be able to start that may lie outside every bind: the
/// command's own program when given by path, and roomia itself, which git hooks call. Not those
/// in the system's own folders or under a hidden path.
fn program_dirs(mounts: &Mounts, program: &OsStr) -> Vec<PathBuf> {
    let hidden: Vec<&Path> = mounts
        .args
        .windows(2)
        .filter(|pair| pair[0] == "--tmpfs")
        .map(|pair| Path::new(&pair[1]))
        .collect();
    let system = os::system_dirs();
    let mut dirs = Vec::new();
    let candidates = [Some(PathBuf::from(program)), std::env::current_exe().ok()];
    for program in candidates.into_iter().flatten() {
        if !program.is_absolute() {
            continue;
        }
        let Some(dir) = program
            .parent()
            .and_then(|dir| roomia_platform::fs::canonicalize(dir).ok())
        else {
            continue;
        };
        if dir.parent().is_none()
            || system.iter().any(|root| dir.starts_with(root))
            || hidden.iter().any(|mask| dir.starts_with(mask))
            || dirs.contains(&dir)
        {
            continue;
        }
        dirs.push(dir);
    }
    dirs
}

fn wrap(roomwrap: &Path, mounts: &Mounts, cmd: Command) -> Command {
    let mut wrapper = Command::new(roomwrap);
    // The program's folders first: as in bwrap, a later rule covers the ones before it on the
    // same path or below, so the role's own rules, hides included, win over these.
    for dir in program_dirs(mounts, cmd.get_program()) {
        wrapper.arg("--ro-bind-try").arg(&dir).arg(&dir);
    }
    wrapper.args(&mounts.args);
    for (key, value) in &mounts.env {
        wrapper.env(key, value);
    }
    for (key, value) in cmd.get_envs() {
        match value {
            Some(value) => wrapper.env(key, value),
            None => wrapper.env_remove(key),
        };
    }
    wrapper
        .arg("--")
        .arg(cmd.get_program())
        .args(cmd.get_args());
    wrapper
}

fn valid_mount(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute() && path.parent().is_some(),
        "invalid sandbox mount: {}",
        path.display()
    );
    Ok(())
}

fn canonical(path: &Path) -> Result<Option<PathBuf>> {
    match roomia_platform::fs::canonicalize(path) {
        Ok(path) => Ok(Some(path)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The home as the sandbox sees it. Returns the canonical home when it is bound, so later rules
/// can skip what it already covers.
fn mount_home(mounts: &mut Mounts, home: &HomeMounts<'_>, writable: bool) -> Result<PathBuf> {
    let base = roomia_platform::fs::canonicalize(home.home)?;
    valid_mount(&base)?;
    match home.mode {
        SandboxHome::Private => {
            // An empty home of the run's own, like bubblewrap's tmpfs on HOME.
            let private = private_home()?;
            mounts.bind("--bind", &private);
            for key in os::HOME_VARS {
                mounts.env.push((key.into(), private.clone().into()));
            }
        }
        SandboxHome::HideSecrets | SandboxHome::Real => {
            mounts.bind(if writable { "--bind" } else { "--ro-bind" }, &base);
        }
    }
    Ok(base)
}

/// A fresh empty directory under roomia's state for a private home. Homes older than a week are
/// removed first: a run never lasts that long.
fn private_home() -> Result<PathBuf> {
    let root = crate::state::base()?.join("private-homes");
    fs::create_dir_all(&root)?;
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let old = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(7 * 24 * 3600));
            if old {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|time| time.as_nanos())
        .unwrap_or_default();
    let dir = root.join(format!("{}-{nanos}", std::process::id()));
    fs::create_dir(&dir)?;
    Ok(roomia_platform::fs::canonicalize(&dir)?)
}

/// The secrets to hide inside the home, outermost only. `required` paths must stay visible and
/// `agent_dirs` (the called agent's own state) are left out.
fn hidden_paths(
    home: &HomeMounts<'_>,
    required: &[&Path],
    agent_dirs: &[PathBuf],
) -> Result<BTreeSet<PathBuf>> {
    let base = roomia_platform::fs::canonicalize(home.home)?;
    let mut paths = BTreeSet::new();
    for path in super::SECRET_PATHS
        .iter()
        .chain(os::SECRET_PATHS)
        .map(|path| base.join(path))
        .chain(home.hide.iter().map(|path| match path.strip_prefix("~") {
            Ok(relative) => base.join(relative),
            Err(_) => base.join(path),
        }))
    {
        let Some(resolved) = canonical(&path)? else {
            continue;
        };
        valid_mount(&resolved)?;
        if agent_dirs.iter().any(|dir| resolved.starts_with(dir)) {
            continue;
        }
        ensure!(
            !required.iter().any(|dir| dir.starts_with(&resolved)),
            "sandbox hide path contains the room or workspace: {}",
            resolved.display()
        );
        paths.insert(resolved);
    }
    // Hiding a folder also hides what is in it.
    let mut hidden = BTreeSet::new();
    for path in paths {
        if !hidden
            .iter()
            .any(|parent: &PathBuf| path.starts_with(parent))
        {
            hidden.insert(path);
        }
    }
    Ok(hidden)
}

pub(crate) fn test_sandbox_args(checkout: &Path, home: HomeMounts<'_>) -> Result<Mounts> {
    valid_mount(checkout)?;
    let mut mounts = Mounts::new();
    mounts.flag("--unshare-net");
    let base = mount_home(&mut mounts, &home, false)?;
    if home.mode == SandboxHome::Private {
        ensure!(
            !base.starts_with(checkout),
            "private home cannot be inside the integration checkout"
        );
    }
    mounts.bind("--bind", checkout);
    if home.mode == SandboxHome::HideSecrets {
        for path in hidden_paths(&home, &[checkout], &[])? {
            mounts.hide(&path);
        }
    }
    Ok(mounts)
}

/// The same rules as the Linux role sandbox (`linux::sandbox_command`), as roomwrap options.
/// roomwrap applies them in order, as bwrap does: a later rule covers the earlier ones on the
/// same path or below it, so a read-only path or hide after a writable folder holding it wins.
pub(crate) fn sandbox_args(
    room: &Path,
    workspace: &Path,
    policy: SandboxPolicy<'_>,
    home: HomeMounts<'_>,
    writable_dirs: &[PathBuf],
) -> Result<Mounts> {
    let isolated = policy
        .role
        .and_then(|role| role.protection.isolated.as_ref());
    // Where Linux binds `/` read-write for the provider's own sandbox, bind the home read-write.
    let native_workspace = policy.native
        && isolated.is_none()
        && policy
            .role
            .is_some_and(|role| role.capabilities.scope() == EditScope::Workspace);
    let mut mounts = Mounts::new();
    if policy.role.is_some_and(|role| !role.capabilities.network) {
        mounts.flag("--unshare-net");
    }
    let base = mount_home(&mut mounts, &home, native_workspace)?;
    let private = home.mode == SandboxHome::Private;
    if private {
        let real = base.as_path();
        ensure!(
            real != room && real != workspace,
            "private home cannot also be the room or workspace"
        );
    }

    let dirs = [room, workspace].into_iter().collect::<BTreeSet<_>>();
    let mount = |dir: &Path| {
        if policy.role.is_none_or(|role| {
            (dir == workspace && role.capabilities.scope() == EditScope::Workspace)
                || role.room_writable()
        }) {
            "--bind"
        } else {
            "--ro-bind"
        }
    };
    for dir in dirs {
        valid_mount(dir)?;
        mounts.bind(mount(dir), dir);
    }
    if isolated.is_some() || policy.hooks.is_some() {
        let state = crate::state::base()?;
        valid_mount(&state)?;
        mounts.bind("--ro-bind", &state);
    }

    let mut role_config = BTreeSet::new();
    if policy.role.is_some() {
        let mut paths = vec![home.home.join(".config/roomia")];
        paths.extend(crate::quota::config_root());
        for path in paths {
            fs::create_dir_all(&path)?;
            let Some(root) = canonical(&path)? else {
                continue;
            };
            valid_mount(&root)?;
            ensure!(
                writable_dirs.iter().all(|dir| !root.starts_with(dir)),
                "provider state overlaps Roomia configuration: {}",
                root.display()
            );
            for name in ["budgets.toml", "budgets"] {
                if let Some(path) = canonical(&root.join(name))? {
                    role_config.insert(path);
                }
            }
            role_config.insert(root);
        }
    }

    if let Some(isolated) = isolated {
        for dir in [
            &isolated.shared_git,
            &isolated.shared_objects,
            &isolated.common_git,
        ] {
            valid_mount(dir)?;
            mounts.bind("--ro-bind", dir);
        }
        if policy
            .role
            .is_some_and(|role| role.capabilities.can.contains(&Action::Commit))
        {
            for dir in &isolated.writable_git {
                valid_mount(dir)?;
                mounts.bind("--bind", dir);
            }
            valid_mount(&isolated.objects_info)?;
            mounts.bind("--ro-bind", &isolated.objects_info);
        }
    }

    let hidden = if home.mode == SandboxHome::HideSecrets {
        hidden_paths(&home, &[room, workspace], writable_dirs)?
    } else {
        BTreeSet::new()
    };
    for path in &hidden {
        mounts.hide(path);
    }

    for dir in writable_dirs {
        valid_mount(dir)?;
        if policy.role.is_some() {
            let state = crate::state::base()?;
            ensure!(
                !state.starts_with(dir)
                    && !dir.starts_with(&state)
                    && !room.starts_with(dir)
                    && !workspace.starts_with(dir)
                    && !dir.starts_with(room)
                    && !dir.starts_with(workspace)
                    && isolated.is_none_or(|isolated| {
                        [
                            &isolated.project,
                            &isolated.shared_git,
                            &isolated.shared_objects,
                        ]
                        .into_iter()
                        .all(|path| !dir.starts_with(path) && !path.starts_with(dir))
                    }),
                "provider state overlaps roomia state or the project: {}",
                dir.display()
            );
        }
        mounts.bind("--bind", dir);
    }
    let covered = |path: &Path| hidden.iter().any(|mask| path.starts_with(mask));
    if let Some(role) = policy.role {
        if let Some(draft) = crate::vault::active_draft(room, role)
            && let Some(dir) = draft.parent()
        {
            valid_mount(dir)?;
            mounts.bind("--bind", dir);
        }
        if role.capabilities.scope() == EditScope::Deliverables {
            for path in role.protection.delivery_dirs() {
                if !path.try_exists()? {
                    fs::create_dir(&path)?;
                }
                ensure!(
                    fs::symlink_metadata(&path)?.is_dir(),
                    "deliverables must be a real directory"
                );
                mounts.bind("--bind", &path);
            }
        }
        for path in role
            .protection
            .mounts(role.capabilities.can.contains(&Action::Commit))?
        {
            valid_mount(&path)?;
            if !covered(&path) {
                mounts.bind("--ro-bind", &path);
            }
        }
    }
    if let Some(path) = policy.hooks {
        valid_mount(path)?;
        mounts.bind("--ro-bind", path);
    }
    for path in role_config {
        if !covered(&path) {
            mounts.bind("--ro-bind", &path);
        }
    }
    mounts.bind("--ro-bind", policy.routing);
    mounts.flag("--chdir");
    mounts.args.push(workspace.into());
    Ok(mounts)
}

/// The rule roomwrap applies at `path`, by the options in `args`: the last bind or hide that
/// covers it, as in bwrap. For tests.
#[cfg(test)]
fn rule_at(args: &[OsString], path: &Path) -> Option<&'static str> {
    let mut rule: Option<&'static str> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (flag, target): (&'static str, &OsStr) = match arg.to_str() {
            Some("--bind") => ("rw", iter.nth(1).unwrap()),
            Some("--ro-bind") => ("ro", iter.nth(1).unwrap()),
            Some("--tmpfs") => ("hidden", iter.next().unwrap()),
            Some("--profile" | "--chdir") => {
                iter.next();
                continue;
            }
            _ => continue,
        };
        if path.starts_with(Path::new(target)) {
            rule = Some(flag);
        }
    }
    rule
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn home_with_secrets() -> Result<tempfile::TempDir> {
        let home = tempfile::tempdir()?;
        for dir in [".ssh", ".codex", os::SECRET_PATHS[0], "code"] {
            fs::create_dir_all(home.path().join(dir))?;
        }
        fs::write(home.path().join(".claude.json"), "{}")?;
        Ok(home)
    }

    #[test]
    fn test_sandbox_hides_secrets_in_a_read_only_home_and_cuts_the_network() -> Result<()> {
        let home = home_with_secrets()?;
        let base = roomia_platform::fs::canonicalize(home.path())?;
        let checkout = base.join("code");
        let mounts = test_sandbox_args(
            &checkout,
            HomeMounts {
                home: home.path(),
                mode: SandboxHome::HideSecrets,
                hide: &[],
            },
        )?;
        let args = &mounts.args;
        assert!(args.iter().any(|arg| arg == "--unshare-net"));
        assert_eq!(rule_at(args, &base.join("notes.txt")), Some("ro"));
        assert_eq!(rule_at(args, &checkout.join("src")), Some("rw"));
        for secret in [".ssh", ".codex", ".claude.json", os::SECRET_PATHS[0]] {
            let path = roomia_platform::fs::canonicalize(base.join(secret))?;
            assert_eq!(rule_at(args, &path), Some("hidden"), "{secret}");
        }
        Ok(())
    }

    #[test]
    fn a_real_home_hides_nothing_and_a_private_home_is_empty_and_writable() -> Result<()> {
        let home = home_with_secrets()?;
        let state = tempfile::tempdir()?;
        let _state = crate::state::test_state::StateHome::set(state.path().to_path_buf());
        let base = roomia_platform::fs::canonicalize(home.path())?;
        let checkout = base.join("code");
        let real = test_sandbox_args(
            &checkout,
            HomeMounts {
                home: home.path(),
                mode: SandboxHome::Real,
                hide: &[],
            },
        )?;
        assert_eq!(rule_at(&real.args, &base.join(".ssh")), Some("ro"));
        assert!(!real.args.iter().any(|arg| arg == "--tmpfs"));

        let private = test_sandbox_args(
            &checkout,
            HomeMounts {
                home: home.path(),
                mode: SandboxHome::Private,
                hide: &[],
            },
        )?;
        assert_eq!(rule_at(&private.args, &base.join(".ssh")), None);
        let home_var = os::HOME_VARS.last().unwrap();
        let (_, dir) = private
            .env
            .iter()
            .find(|(key, _)| key == home_var)
            .expect("a private home");
        let dir = Path::new(dir);
        assert_eq!(rule_at(&private.args, &dir.join("x")), Some("rw"));
        assert_eq!(fs::read_dir(dir)?.count(), 0);
        Ok(())
    }

    #[test]
    fn extra_hide_paths_count_from_the_home_and_must_not_cover_the_checkout() -> Result<()> {
        let home = home_with_secrets()?;
        let base = roomia_platform::fs::canonicalize(home.path())?;
        fs::create_dir(base.join("private"))?;
        let checkout = base.join("code");
        let mounts = test_sandbox_args(
            &checkout,
            HomeMounts {
                home: home.path(),
                mode: SandboxHome::HideSecrets,
                hide: &[PathBuf::from("~/private")],
            },
        )?;
        assert_eq!(
            rule_at(&mounts.args, &base.join("private/x")),
            Some("hidden")
        );
        let error = test_sandbox_args(
            &checkout,
            HomeMounts {
                home: home.path(),
                mode: SandboxHome::HideSecrets,
                hide: std::slice::from_ref(&base),
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("contains the room or workspace"));
        Ok(())
    }

    #[test]
    fn wrap_passes_the_command_after_the_options_with_its_environment() {
        let mounts = Mounts {
            args: vec!["--profile".into(), PROFILE.into()],
            env: vec![("HOME".into(), "h".into())],
        };
        let mut cmd = Command::new("agent");
        cmd.arg("--flag").env("KEY", "value").env_remove("GONE");
        let wrapped = wrap(Path::new(os::BINARY), &mounts, cmd);
        assert_eq!(wrapped.get_program(), os::BINARY);
        let args: Vec<_> = wrapped.get_args().collect();
        // The program's folders come before the role's rules, so those win.
        let profile = args.iter().position(|a| *a == "--profile").unwrap();
        assert_eq!(args[profile + 1], PROFILE);
        assert!(args[..profile].iter().all(|a| *a != "--"));
        assert!(
            args[profile..]
                .iter()
                .take_while(|a| **a != "--")
                .all(|a| *a != "--ro-bind-try")
        );
        assert_eq!(args[args.len() - 3..], ["--", "agent", "--flag"]);
        // roomia's own folder, for git hooks, and never the relative program's.
        let exe_dir =
            roomia_platform::fs::canonicalize(std::env::current_exe().unwrap().parent().unwrap())
                .unwrap();
        assert!(args.windows(3).any(|three| three
            == [
                OsStr::new("--ro-bind-try"),
                exe_dir.as_os_str(),
                exe_dir.as_os_str()
            ]));
        let envs: BTreeMap<_, _> = wrapped.get_envs().collect();
        assert_eq!(envs[OsStr::new("HOME")], Some(OsStr::new("h")));
        assert_eq!(envs[OsStr::new("KEY")], Some(OsStr::new("value")));
        assert_eq!(envs[OsStr::new("GONE")], None);
    }
}

/// End to end through the real roomwrap.exe. Skipped where it is missing, unless
/// `ROOMIA_REQUIRE_ROOMWRAP` is set, as in CI.
#[cfg(all(test, windows))]
mod roomwrap_tests {
    use super::*;

    fn roomwrap_or_skip() -> bool {
        if find_roomwrap().is_some() {
            return true;
        }
        assert!(
            std::env::var_os("ROOMIA_REQUIRE_ROOMWRAP").is_none(),
            "roomwrap.exe is required here but was not found next to the test or on PATH"
        );
        eprintln!("skipping: roomwrap.exe not found");
        false
    }

    fn powershell(script: &str) -> Command {
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        cmd
    }

    #[test]
    fn test_sandbox_reads_home_writes_checkout_and_hides_secrets() -> Result<()> {
        if !roomwrap_or_skip() {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(dir.path())?.join("home");
        let checkout = home.join("src").join("repo");
        fs::create_dir_all(&checkout)?;
        fs::create_dir_all(home.join(".ssh"))?;
        fs::write(home.join(".ssh").join("id_ed25519"), "secret-key")?;
        fs::write(home.join("notes.txt"), "host notes")?;

        let wrap = prepare_test_sandbox(
            &checkout,
            HomeMounts {
                home: &home,
                mode: SandboxHome::HideSecrets,
                hide: &[],
            },
        )?;
        let script = format!(
            "$ErrorActionPreference = 'Continue'
             Write-Output ('notes=' + (Get-Content -Raw '{notes}'))
             try {{ Set-Content -Path '{notes}' -Value changed -ErrorAction Stop; Write-Output 'home-write=yes' }} catch {{ Write-Output 'home-write=no' }}
             try {{ Get-Content -Raw '{key}' -ErrorAction Stop | Out-Null; Write-Output 'secret=seen' }} catch {{ Write-Output 'secret=hidden' }}
             Set-Content -Path built.txt -Value built
             Write-Output 'done'",
            notes = home.join("notes.txt").display(),
            key = home.join(".ssh").join("id_ed25519").display(),
        );
        let mut cmd = powershell(&script);
        cmd.current_dir(&checkout);
        let output = wrap(cmd).output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("notes=host notes"), "{stdout}\n{stderr}");
        assert!(stdout.contains("home-write=no"), "{stdout}\n{stderr}");
        assert!(stdout.contains("secret=hidden"), "{stdout}\n{stderr}");
        assert!(stdout.contains("done"), "{stdout}\n{stderr}");
        assert_eq!(fs::read_to_string(home.join("notes.txt"))?, "host notes");
        assert!(fs::read_to_string(checkout.join("built.txt"))?.starts_with("built"));
        // The secret is back to normal once the run ends.
        assert_eq!(
            fs::read_to_string(home.join(".ssh").join("id_ed25519"))?,
            "secret-key"
        );
        Ok(())
    }
}

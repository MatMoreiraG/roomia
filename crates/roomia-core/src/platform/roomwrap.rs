//! The role and test sandboxes on Windows and macOS: roomwrap, which takes bubblewrap's options.
//! roomwrap runs the command in a sandbox starting with access to none of the user's files apart from system folders:
//! a fresh app container on Windows, a Seatbelt profile on macOS. Where bubblewrap mounts `/` read-only and hides
//! secrets with empty mounts, this binds the user's home read-only (or read-write where the Linux root is read-write)
//! and hides the same secrets inside it. Programs outside home and system folders (`C:\Windows`, `Program Files` on
//! Windows; `/usr`, `/opt`, `/Applications` and the like on macOS) are not visible.

use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Context, Result, ensure};

use super::{
    HomeMounts, SandboxHome, SandboxPolicy,
    git_config::{self, Cover},
    program_folders,
};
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

    pub const INSTALL_HINT: &str = r"to install it, run `powershell -ExecutionPolicy Bypass -File packaging\windows\install.ps1` in a clone of the roomia repository (see INSTALL.md)";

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

    /// Folders under the home that Windows programs find by their own variable.
    pub const HOME_DIR_VARS: &[(&str, &str)] = &[
        ("APPDATA", "AppData/Roaming"),
        ("LOCALAPPDATA", "AppData/Local"),
    ];

    /// Variables a Windows logon sets that the base allow list leaves out, and that Windows
    /// PowerShell may need. They name the machine, the user and system folders, never a login.
    pub const SYSTEM_VARS: &[&str] = &[
        "COMPUTERNAME",
        "DriverData",
        "HOMEDRIVE",
        "HOMEPATH",
        "USERDOMAIN",
    ];

    /// Whether Claude Code needs a temporary folder named for it: no, it uses the app
    /// container's own TEMP.
    pub const CLAUDE_TEMP: bool = false;

    /// What OpenCode has to load first to work in an app container. Bun, which OpenCode is built
    /// with, takes the file from BUN_INSPECT_PRELOAD. Bun doesn't document it, but a built program
    /// ignores its other ways to do this (tried with 2.5.0 and 2.6.7).
    pub const OPENCODE_PRELOAD: Option<&str> = Some(include_str!("opencode-windows.js"));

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

    pub const INSTALL_HINT: &str = "to install it, run `sh packaging/macos/install.sh` in a clone of the roomia repository (see INSTALL.md)";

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

    pub const HOME_DIR_VARS: &[(&str, &str)] = &[];

    pub const SYSTEM_VARS: &[&str] = &[];

    /// Whether Claude Code needs a temporary folder named for it: yes, it makes its own under
    /// `/tmp` whatever TMPDIR says, outside the sandbox, unless CLAUDE_CODE_TMPDIR names another.
    /// roomwrap's own per-run TMPDIR is not known before the run.
    pub const CLAUDE_TEMP: bool = true;

    pub const OPENCODE_PRELOAD: Option<&str> = None;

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

/// roomwrap next to roomia's own executable, else in the system's install folders. Never from
/// `PATH`, where a folder an agent can write could hold another one.
pub fn find_roomwrap() -> Option<PathBuf> {
    // This crate's own tests can name the roomwrap CI built; nothing else reads the variable.
    #[cfg(test)]
    if let Some(path) = std::env::var_os("ROOMIA_TEST_ROOMWRAP") {
        return Some(path.into());
    }
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.to_path_buf()));
    let dirs: Vec<PathBuf> = beside
        .into_iter()
        .chain(roomia_platform::programs::install_dirs())
        .collect();
    roomia_platform::programs::find("roomwrap", &dirs)
}

fn roomwrap() -> Result<PathBuf> {
    find_roomwrap().with_context(|| {
        format!(
            "{}, roomia's sandbox, was not found next to roomia or in the system's program folders; {}",
            os::BINARY,
            os::INSTALL_HINT
        )
    })
}

pub(super) fn prepare_sandbox<W: FnOnce() -> Result<Vec<PathBuf>>>(
    room: &Path,
    workspace: &Path,
    policy: SandboxPolicy<'_>,
    home: HomeMounts<'_>,
    program: &Command,
    writable_dirs: W,
) -> Result<impl FnOnce(Command) -> Command + use<W>> {
    let roomwrap = roomwrap().map_err(|error| {
        program_folders::refusal_or(error, Path::new(os::BINARY), workspace, policy.role)
    })?;
    let writable = writable_dirs().map_err(|error| {
        let error = super::refused(error);
        program_folders::refusal_or(error, &roomwrap, workspace, policy.role)
    })?;
    let (home_dir, home_mode) = (home.home, home.mode);
    let mut mounts = sandbox_args(room, workspace, policy, home, &writable)
        .map_err(|error| program_folders::refusal_or(error, &roomwrap, workspace, policy.role))?;
    // Last, so no writable rule uncovers them.
    let state = super::program_mounts(policy.cli, program, &writable)?;
    // Its rules go by path, with no mount point to stop a rename, so a folder that holds the
    // program and state (`pinned`) stays read-only whole.
    for dir in state.pinned.iter().chain(&state.read_only) {
        mounts.bind("--ro-bind", dir);
    }
    for dir in &state.private {
        mounts.hide(dir);
    }
    if home_mode != SandboxHome::Real {
        // `git_hooks` makes git ignore these files for a role without an unrestricted shell, and
        // roomia's own run of a CLI (no role) needs no login of the user's Git.
        let cover = match policy.role {
            Some(role) if role.capabilities.unrestricted_shell() => Cover::Never,
            _ => Cover::Always,
        };
        hide_git_config(&mut mounts, home_dir, workspace, cover);
    }
    program_folders::ensure_stay_read_only(&roomwrap, mounts.options())?;
    probe(&roomwrap, &mounts)?;
    Ok(move |cmd| wrap(&roomwrap, &mounts, cmd))
}

pub(super) fn prepare_test_sandbox(
    checkout: &Path,
    home: HomeMounts<'_>,
) -> Result<impl Fn(Command) -> Command + use<>> {
    let roomwrap = roomwrap()?;
    let (home_dir, home_mode) = (home.home, home.mode);
    let mut mounts = test_sandbox_args(checkout, home)?;
    if home_mode != SandboxHome::Real {
        hide_git_config(&mut mounts, home_dir, checkout, Cover::Always);
    }
    program_folders::ensure_stay_read_only(&roomwrap, mounts.options())?;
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

/// Hides the user's git config files that hold a secret. roomwrap can't show another file in a
/// path's place, so there is no cleaned copy as on Linux: the whole file is hidden, and git is
/// told to skip the user's config, since it stops at an included file it can't read. A file inside
/// a writable `workspace` stays as it is.
fn hide_git_config(mounts: &mut Mounts, home: &Path, workspace: &Path, cover: Cover) {
    let kept = git_config::writable(mounts.options(), workspace);
    let files = git_config::to_cover(home, kept.as_deref(), cover, |path| {
        git_config::shows(mounts.options(), path)
    });
    for file in &files {
        mounts.hide(&file.path);
    }
    if !files.is_empty() {
        let none = roomia_platform::dirs::null_device();
        mounts.env.push(("GIT_CONFIG_GLOBAL".into(), none.into()));
    }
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

    fn options(&self) -> impl Iterator<Item = &OsStr> {
        self.args.iter().map(OsString::as_os_str)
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
    // roomwrap hands its whole environment to the command, and the wrapper would inherit all of
    // roomia's (provider keys, tokens): as with bubblewrap on Linux, only the base allow list,
    // the sandbox's own variables and what the command sets explicitly go through.
    for key in os::SYSTEM_VARS {
        if let Some(value) = std::env::var_os(key) {
            wrapper.env(key, value);
        }
    }
    for (key, value) in cmd.get_envs() {
        match value {
            Some(value) => wrapper.env(key, value),
            None => wrapper.env_remove(key),
        };
    }
    // After the command's own, which can remove a variable the user has set.
    for (key, value) in &mounts.env {
        wrapper.env(key, value);
    }
    // Last, so what was set on the command loses a proxy login too.
    crate::adapter::restrict_env(&mut wrapper, &[], &[]);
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

/// The home as the sandbox sees it. Returns the canonical real home and, in private mode, the
/// run's own empty home.
fn mount_home(mounts: &mut Mounts, home: &HomeMounts<'_>) -> Result<(PathBuf, Option<PathBuf>)> {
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
            for (key, dir) in os::HOME_DIR_VARS {
                let dir = private.join(dir);
                std::fs::create_dir_all(&dir)?;
                mounts.env.push((key.into(), dir.into()));
            }
            // The same home split in drive and path, over the real one in `os::SYSTEM_VARS`.
            #[cfg(windows)]
            if let Some((drive, path)) = private.to_str().and_then(|home| home.split_once(':')) {
                mounts
                    .env
                    .push(("HOMEDRIVE".into(), format!("{drive}:").into()));
                mounts.env.push(("HOMEPATH".into(), path.into()));
            }
            Ok((base, Some(private)))
        }
        SandboxHome::HideSecrets | SandboxHome::Real => {
            mounts.bind("--ro-bind", &base);
            Ok((base, None))
        }
    }
}

/// Where private homes live: under roomia's state.
fn private_homes_root() -> Result<PathBuf> {
    state_folder("private-homes")
}

/// Where each Claude Code run's temporary folder lives: under roomia's state.
fn claude_temps_root() -> Result<PathBuf> {
    state_folder("claude-temps")
}

fn state_folder(name: &str) -> Result<PathBuf> {
    let root = crate::state::base()?.join(name);
    fs::create_dir_all(&root)?;
    Ok(roomia_platform::fs::canonicalize(&root)?)
}

/// A fresh empty directory under roomia's state for a private home.
fn private_home() -> Result<PathBuf> {
    fresh_dir(&private_homes_root()?)
}

/// A fresh empty directory in `root`, for one run. Those older than a week are removed first: a
/// run never lasts that long.
fn fresh_dir(root: &Path) -> Result<PathBuf> {
    if let Ok(entries) = fs::read_dir(root) {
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
pub(super) fn hidden_paths(
    home: &HomeMounts<'_>,
    required: &[&Path],
    agent_dirs: &[PathBuf],
    cli: Option<&str>,
) -> Result<BTreeSet<PathBuf>> {
    let base = roomia_platform::fs::canonicalize(home.home)?;
    // Compared with resolved paths below, as in `linux::hidden_paths`.
    let real =
        |path: &Path| roomia_platform::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let required: Vec<_> = required.iter().map(|path| real(path)).collect();
    let agent_dirs: Vec<_> = agent_dirs.iter().map(|dir| real(dir)).collect();
    let mut paths = BTreeSet::new();
    for path in super::SECRET_PATHS
        .iter()
        .chain(os::SECRET_PATHS)
        .map(|path| base.join(path))
        .chain(super::extra_secret_paths(cli))
        .chain(home.hide.iter().map(|path| match path.strip_prefix("~") {
            Ok(relative) => base.join(relative),
            Err(_) => base.join(path),
        }))
    {
        let Some(resolved) = canonical(&path)? else {
            continue;
        };
        if super::is_device(&resolved) {
            continue;
        }
        valid_mount(&resolved)?;
        if agent_dirs.iter().any(|dir| resolved.starts_with(dir)) {
            continue;
        }
        ensure!(
            !required.iter().any(|dir| dir.starts_with(&resolved)),
            "sandbox hide path contains the room or workspace: {}; agents cannot work there, so \
             move the project out of that folder",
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
    let (base, own_home) = mount_home(&mut mounts, &home)?;
    if home.mode == SandboxHome::Private {
        ensure!(
            !base.starts_with(checkout),
            "private home cannot be inside the integration checkout"
        );
    }
    mounts.bind("--bind", checkout);
    if home.mode != SandboxHome::Real {
        for path in hidden_paths(&home, &[checkout], &[], None)? {
            if needs_mask(&base, own_home.as_deref(), &mounts, &path) {
                mounts.hide(&path);
            }
        }
    }
    Ok(mounts)
}

/// Whether the sandbox has to hide `path`, one of [`hidden_paths`]. A private home leaves the
/// real one, `base`, unbound, so inside it only what a bind shows again, whole or in part, needs
/// a rule; a rule for the rest would break the private home's own promise of an empty home.
fn needs_mask(base: &Path, own_home: Option<&Path>, mounts: &Mounts, path: &Path) -> bool {
    own_home.is_none_or(|own| {
        !path.starts_with(base)
            || program_folders::mount_rules(mounts.options())
                .iter()
                .any(|(rule, target)| {
                    *rule != "hidden"
                        && target != own
                        && (path.starts_with(target) || target.starts_with(path))
                })
    })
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
    let mut mounts = Mounts::new();
    if policy.role.is_some_and(|role| !role.capabilities.network) {
        mounts.flag("--unshare-net");
    }
    // Where Linux binds `/` read-write for the provider's own sandbox, the home stays read-only:
    // Windows and macOS have no provider sandbox inside this one, and a writable home would let
    // the command change what runs outside it (startup items, git config, roomia's own folder).
    let (base, own_home) = mount_home(&mut mounts, &home)?;
    let private = home.mode == SandboxHome::Private;
    if private {
        let real = base.as_path();
        ensure!(
            real != room && real != workspace,
            "private home cannot also be the room or workspace"
        );
    }
    // The order follows `linux::sandbox_command`: roomwrap applies rules as bwrap does, so a
    // later rule covers every earlier one on the same path or below it.
    if isolated.is_some() {
        let state = crate::state::base()?;
        valid_mount(&state)?;
        mounts.bind("--ro-bind", &state);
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

    // roomia's configuration read-only before the hides and the provider's own folders, so
    // neither is undone by it; only the budgets are bound again at the very end.
    let mut budgets = BTreeSet::new();
    if policy.role.is_some() {
        let mut paths = vec![home.home.join(".config/roomia")];
        paths.extend(crate::quota::config_root());
        let mut config = BTreeSet::new();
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
                    budgets.insert(path);
                }
            }
            config.insert(root);
        }
        for root in config {
            mounts.bind("--ro-bind", &root);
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

    let hidden = if home.mode != SandboxHome::Real {
        hidden_paths(&home, &[room, workspace], writable_dirs, policy.cli)?
    } else {
        BTreeSet::new()
    };
    for path in &hidden {
        if needs_mask(&base, own_home.as_deref(), &mounts, path) {
            mounts.hide(path);
        }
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
        for path in role.protection.mounts(
            role.capabilities.can.contains(&Action::Commit),
            role.capabilities.scope() == EditScope::Workspace,
        )? {
            valid_mount(&path)?;
            if !covered(&path) {
                mounts.bind("--ro-bind", &path);
            }
        }
    }
    if let Some(path) = policy.hooks {
        valid_mount(path)?;
        if isolated.is_none() {
            let state = crate::state::base()?;
            valid_mount(&state)?;
            mounts.bind("--ro-bind", &state);
        }
        mounts.bind("--ro-bind", path);
    }
    // A private home lives under roomia's state, which is read-only by now: hide every run's
    // private home and give this run its own again, writable.
    if let Some(own) = &own_home {
        mounts.hide(&private_homes_root()?);
        mounts.bind("--bind", own);
    }
    // Claude Code's temporary folder, of the run's own; every other run's stays hidden.
    if os::CLAUDE_TEMP && policy.cli == Some("claude") {
        let temp = fresh_dir(&claude_temps_root()?)?;
        mounts.hide(&claude_temps_root()?);
        mounts.bind("--bind", &temp);
        mounts.env.push(("CLAUDE_CODE_TMPDIR".into(), temp.into()));
    }
    for path in budgets {
        if !covered(&path) {
            mounts.bind("--ro-bind", &path);
        }
    }
    mounts.bind("--ro-bind", policy.routing);
    // A file of the run's own: roomwrap keeps it open, so another run couldn't replace it.
    if let Some(preload) = os::OPENCODE_PRELOAD
        && super::runs_opencode(policy.cli)
    {
        let given: Vec<_> = mounts
            .args
            .windows(2)
            .filter(|pair| pair[0] == "--bind" || pair[0] == "--ro-bind")
            .map(|pair| pair[1].to_string_lossy())
            .collect();
        let packages = std::env::var_os("LOCALAPPDATA").unwrap_or_default();
        let packages = Path::new(&packages).join("Packages");
        // Without it Windows has made no run's folder there either.
        let packages = canonical(&packages)?.unwrap_or(packages);
        let head = format!(
            "const given = {}, packages = {};\n",
            serde_json::to_string(&given)?,
            serde_json::to_string(&packages.to_string_lossy())?
        );
        let path = fresh_dir(&state_folder("opencode-preload")?)?.join("preload.js");
        fs::write(&path, head + preload)?;
        mounts.bind("--ro-bind", &path);
        mounts.env.push(("BUN_INSPECT_PRELOAD".into(), path.into()));
    }
    mounts.flag("--chdir");
    mounts.args.push(workspace.into());
    Ok(mounts)
}

/// The rule roomwrap applies at `path`, by the options in `args`: the last bind or hide that
/// covers it, as in bwrap.
#[cfg(test)]
fn rule_at(args: &[OsString], path: &Path) -> Option<&'static str> {
    program_folders::mount_rules(args.iter().map(OsString::as_os_str))
        .into_iter()
        .rfind(|(_, target)| path.starts_with(target))
        .map(|(rule, _)| rule)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn a_writable_program_folder_is_refused() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = roomia_platform::fs::canonicalize(temp.path())?;
        // roomwrap in a folder the run may write, or in one that doesn't exist yet inside it.
        for roomwrap in [dir.join(os::BINARY), dir.join("later/bin").join(os::BINARY)] {
            let mut mounts = Mounts::new();
            mounts.bind("--bind", &dir);
            assert!(program_folders::ensure_stay_read_only(&roomwrap, mounts.options()).is_err());
            let mut mounts = Mounts::new();
            mounts.bind("--ro-bind", &dir);
            program_folders::ensure_stay_read_only(&roomwrap, mounts.options())?;
        }
        Ok(())
    }

    fn home_with_secrets() -> Result<tempfile::TempDir> {
        let home = tempfile::tempdir()?;
        for dir in [".ssh", ".codex", os::SECRET_PATHS[0], "code"] {
            fs::create_dir_all(home.path().join(dir))?;
        }
        fs::create_dir_all(home.path().join(".cargo"))?;
        fs::create_dir_all(home.path().join(".config/git"))?;
        for file in [
            ".claude.json",
            ".npmrc",
            ".cargo/credentials.toml",
            ".config/git/credentials",
        ] {
            fs::write(home.path().join(file), "{}")?;
        }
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
        for secret in [
            ".ssh",
            ".codex",
            ".claude.json",
            os::SECRET_PATHS[0],
            ".npmrc",
            ".cargo/credentials.toml",
            ".config/git/credentials",
        ] {
            let path = roomia_platform::fs::canonicalize(base.join(secret))?;
            assert_eq!(rule_at(args, &path), Some("hidden"), "{secret}");
        }
        Ok(())
    }

    #[test]
    fn a_git_config_with_a_secret_is_hidden_whole() -> Result<()> {
        let home = tempfile::tempdir()?;
        let base = roomia_platform::fs::canonicalize(home.path())?;
        let config = base.join(".gitconfig");
        fs::write(&config, "[http]\nextraHeader = X: FAKE\n")?;
        let hidden = |cover| {
            let mut mounts = Mounts::new();
            mounts.bind("--ro-bind", &base);
            hide_git_config(&mut mounts, &base, &base, cover);
            (rule_at(&mounts.args, &config), mounts.env.len())
        };
        assert_eq!(hidden(Cover::Always), (Some("hidden"), 1));
        assert_eq!(hidden(Cover::Never), (Some("ro"), 0));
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
        // Empty but for the program folders its variables point to.
        for (key, sub) in os::HOME_DIR_VARS {
            assert!(private.env.contains(&((*key).into(), dir.join(sub).into())));
        }
        let entries = fs::read_dir(dir)?.count();
        assert_eq!(entries, usize::from(!os::HOME_DIR_VARS.is_empty()));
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

    /// A secret dotfile linked to a device (`.npmrc -> /dev/null`) has nothing to hide and must
    /// not stop the sandbox.
    #[cfg(unix)]
    #[test]
    fn secrets_linked_to_a_device_are_skipped() -> Result<()> {
        let home = tempfile::tempdir()?;
        std::os::unix::fs::symlink("/dev/null", home.path().join(".npmrc"))?;
        let mounts = HomeMounts {
            home: home.path(),
            mode: SandboxHome::HideSecrets,
            hide: &[],
        };
        let hidden = hidden_paths(&mounts, &[], &[], None)?;
        assert!(
            !hidden.iter().any(|path| path.ends_with(".npmrc")),
            "{hidden:?}"
        );
        Ok(())
    }

    #[test]
    fn wrap_passes_the_command_after_the_options_with_its_environment() {
        let mounts = Mounts {
            args: vec!["--profile".into(), PROFILE.into()],
            env: vec![("HOME".into(), "h".into())],
        };
        let mut cmd = Command::new("agent");
        cmd.arg("--flag").env("KEY", "value");
        cmd.env_remove("GONE").env_remove("HOME");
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
        // Inherited variables off the allow list never reach roomwrap or the command, even when
        // the caller left them in place; cargo sets this one for every test.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        assert_eq!(envs[OsStr::new("CARGO_MANIFEST_DIR")], None);
        assert!(
            !envs
                .iter()
                .any(|(key, value)| value.is_none() && key.eq_ignore_ascii_case("PATH"))
        );
    }

    #[test]
    fn other_accounts_stay_hidden_and_the_calls_own_stays_writable() -> Result<()> {
        use crate::{room::Room, route::Settings};

        let fixture = crate::sandbox_fixture_dir()?;
        let home = fixture.path().join("home");
        let accounts = home.join(".config/roomia/accounts");
        fs::create_dir_all(accounts.join("claude2"))?;
        fs::write(accounts.join("claude2/.credentials.json"), "token")?;
        fs::create_dir_all(accounts.join("codex2"))?;
        let state = tempfile::tempdir()?;
        let _state = crate::state::test_state::StateHome::set(state.path().to_path_buf());

        let project = home.join("code/project");
        fs::create_dir_all(&project)?;
        let room = Room::init(&project)?;
        let settings = Settings::load(room.path())?;
        let mut policy = crate::roles::Policy::load(&room)?;
        // Off by default outside Linux; these tests are about what it gets.
        policy.senior = true;
        let role = settings.resolve_adapter_role(
            &room,
            &policy,
            "codex",
            "codex",
            Some("senior"),
            true,
        )?;
        let workspace = roomia_platform::fs::canonicalize(&project)?;
        let own = roomia_platform::fs::canonicalize(accounts.join("codex2"))?;
        let mounts = sandbox_args(
            room.path(),
            &workspace,
            SandboxPolicy {
                routing: &room.path().join("routing.toml"),
                role: Some(&role),
                hooks: None,
                native: true,
                keyring: false,
                cli: None,
            },
            HomeMounts {
                home: &home,
                mode: SandboxHome::HideSecrets,
                hide: &[accounts.join("claude2")],
            },
            std::slice::from_ref(&own),
        )?;
        let secret = roomia_platform::fs::canonicalize(accounts.join("claude2/.credentials.json"))?;
        assert_eq!(
            rule_at(&mounts.args, &secret),
            Some("hidden"),
            "other account readable"
        );
        assert_eq!(
            rule_at(&mounts.args, &own.join("auth.json")),
            Some("rw"),
            "own account read-only"
        );
        Ok(())
    }

    #[test]
    fn a_native_call_without_a_worktree_keeps_the_home_read_only() -> Result<()> {
        use crate::{room::Room, route::Settings};

        let fixture = crate::sandbox_fixture_dir()?;
        let home = fixture.path().join("home");
        fs::create_dir_all(home.join(".cargo/bin"))?;
        let state = tempfile::tempdir()?;
        let _state = crate::state::test_state::StateHome::set(state.path().to_path_buf());
        let project = home.join("code/project");
        fs::create_dir_all(&project)?;
        let room = Room::init(&project)?;
        let settings = Settings::load(room.path())?;
        let mut policy = crate::roles::Policy::load(&room)?;
        // Off by default outside Linux; these tests are about what it gets.
        policy.senior = true;
        let role = settings.resolve_adapter_role(
            &room,
            &policy,
            "claude",
            "claude",
            Some("senior"),
            true,
        )?;
        let workspace = roomia_platform::fs::canonicalize(&project)?;
        let base = roomia_platform::fs::canonicalize(&home)?;
        let mounts = sandbox_args(
            room.path(),
            &workspace,
            SandboxPolicy {
                routing: &room.path().join("routing.toml"),
                role: Some(&role),
                hooks: None,
                native: true,
                keyring: false,
                cli: None,
            },
            HomeMounts {
                home: &home,
                mode: SandboxHome::HideSecrets,
                hide: &[],
            },
            &[],
        )?;
        for path in [
            "AppData/Roaming/Microsoft/Windows/Start Menu/Programs/Startup/x.bat",
            ".gitconfig",
            ".cargo/bin/roomwrap.exe",
            ".cargo/bin/git.exe",
            ".cargo/credentials.toml",
            ".npmrc",
            "AppData/Roaming/Mozilla/Firefox/Profiles/p/logins.json",
            "Library/LaunchAgents/x.plist",
            ".zshrc",
        ] {
            assert_ne!(
                rule_at(&mounts.args, &base.join(path)),
                Some("rw"),
                "{path} writable"
            );
        }
        Ok(())
    }

    #[test]
    fn a_private_home_and_claudes_temporary_folder_stay_writable_and_others_stay_hidden()
    -> Result<()> {
        use crate::{room::Room, route::Settings};

        let fixture = crate::sandbox_fixture_dir()?;
        let home = fixture.path().join("home");
        fs::create_dir_all(&home)?;
        let state = tempfile::tempdir()?;
        let _state = crate::state::test_state::StateHome::set(state.path().to_path_buf());
        let project = fixture.path().join("project");
        fs::create_dir_all(&project)?;
        let room = Room::init(&project)?;
        let settings = Settings::load(room.path())?;
        let policy = crate::roles::Policy::load(&room)?;
        let role = settings.resolve_adapter_role(
            &room,
            &policy,
            "opencode",
            "opencode",
            Some("junior"),
            true,
        )?;
        let workspace = roomia_platform::fs::canonicalize(&project)?;
        let hooks = state.path().join("hooks");
        fs::create_dir_all(&hooks)?;
        let mounts = sandbox_args(
            room.path(),
            &workspace,
            SandboxPolicy {
                routing: &room.path().join("routing.toml"),
                role: Some(&role),
                hooks: Some(&hooks),
                native: false,
                keyring: false,
                cli: Some("claude"),
            },
            HomeMounts {
                home: &home,
                mode: SandboxHome::Private,
                hide: &[],
            },
            &[],
        )?;
        let (_, private) = mounts
            .env
            .iter()
            .find(|(k, _)| {
                os::HOME_VARS
                    .last()
                    .is_some_and(|v| k.as_os_str() == OsStr::new(v))
            })
            .unwrap();
        let private = Path::new(private);
        assert_eq!(
            rule_at(&mounts.args, &private.join("x")),
            Some("rw"),
            "private home not writable"
        );
        let other = private.parent().unwrap().join("another-run");
        assert_eq!(
            rule_at(&mounts.args, &other),
            Some("hidden"),
            "another run's home readable"
        );

        let temp = mounts
            .env
            .iter()
            .find(|(key, _)| key.as_os_str() == OsStr::new("CLAUDE_CODE_TMPDIR"))
            .map(|(_, value)| PathBuf::from(value));
        assert_eq!(temp.is_some(), os::CLAUDE_TEMP);
        if let Some(temp) = temp {
            assert!(temp.starts_with(state.path().canonicalize()?));
            assert_eq!(rule_at(&mounts.args, &temp.join("x")), Some("rw"));
            let other = temp.parent().unwrap().join("another-run");
            assert_eq!(rule_at(&mounts.args, &other), Some("hidden"));
        }
        Ok(())
    }
}

/// End to end through the real roomwrap. Skipped where it is missing, unless
/// `ROOMIA_REQUIRE_ROOMWRAP` is set, as in CI.
#[cfg(all(test, any(windows, target_os = "macos")))]
mod roomwrap_tests {
    use super::*;

    fn roomwrap_or_skip() -> bool {
        if find_roomwrap().is_some() {
            return true;
        }
        assert!(
            std::env::var_os("ROOMIA_REQUIRE_ROOMWRAP").is_none(),
            "roomwrap is required here but was not found next to the test or in the program folders"
        );
        eprintln!("skipping: roomwrap not found");
        false
    }

    /// `cmd.exe /c LINE`: roomwrap takes the line as one argument. Values go in through
    /// variables, never into the line.
    #[cfg(windows)]
    fn cmd_line(line: &str) -> Command {
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let mut cmd = Command::new(Path::new(&system).join(r"System32\cmd.exe"));
        // cmd.exe reads its own command line, not argv, so the line goes in unquoted.
        std::os::windows::process::CommandExt::raw_arg(cmd.args(["/d", "/c"]), line);
        cmd
    }

    #[cfg(windows)]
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

        let mut cmd = cmd_line(
            r#"(for /f "usebackq delims=" %l in ("%NOTES%") do @echo notes=%l) & ((echo changed>"%NOTES%") 2>nul && echo home-write=yes || echo home-write=no) & ((type "%KEY%" >nul 2>&1) && echo secret=seen || echo secret=hidden) & (echo built>built.txt) & echo done"#,
        );
        cmd.env("NOTES", home.join("notes.txt"))
            .env("KEY", home.join(".ssh").join("id_ed25519"))
            .current_dir(&checkout);
        let wrap = prepare_test_sandbox(
            &checkout,
            HomeMounts {
                home: &home,
                mode: SandboxHome::HideSecrets,
                hide: &[],
            },
        )?;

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

    /// Windows PowerShell loads `Get-Content` and `Write-Output` from its own modules on first
    /// use.
    #[cfg(windows)]
    #[test]
    #[ignore = "fails on the GitHub Windows runner, see #415"]
    fn powershell_finds_its_built_in_cmdlets() -> Result<()> {
        if !roomwrap_or_skip() {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(dir.path())?.join("home");
        let checkout = home.join("repo");
        fs::create_dir_all(&checkout)?;
        fs::write(home.join("notes.txt"), "host notes")?;

        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let mut cmd = Command::new(
            Path::new(&system).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
        );
        // The first two lines need no cmdlet, so they say why if the last one fails.
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "'mode=' + $ExecutionContext.SessionState.LanguageMode; \
             'modules=' + $env:PSModulePath; \
             Write-Output ('notes=' + (Get-Content -LiteralPath $env:NOTES))",
        ])
        .env("NOTES", home.join("notes.txt"))
        .current_dir(&checkout);
        let wrap = prepare_test_sandbox(
            &checkout,
            HomeMounts {
                home: &home,
                mode: SandboxHome::HideSecrets,
                hide: &[],
            },
        )?;

        let output = wrap(cmd).output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("notes=host notes"), "{stdout}\n{stderr}");
        Ok(())
    }

    /// Tries to change `board` by writing, renaming it away, renaming another file over it and
    /// writing through a hard link made in the temporary folder. Every step may fail; the
    /// command always succeeds.
    fn change_board(board: &Path) -> Command {
        #[cfg(windows)]
        {
            let mut cmd = cmd_line(
                r#"(echo written>>"%BOARD%") & (ren "%BOARD%" moved.md) & (echo replaced>"%TEMP%\new.md") & (if exist "%TEMP%\new.md" echo temp-ok) & (move /Y "%TEMP%\new.md" "%BOARD%" >nul 2>&1) & (mklink /H "%TEMP%\hard.md" "%BOARD%" >nul 2>&1) & (echo linked>>"%TEMP%\hard.md") & echo done"#,
            );
            cmd.env("BOARD", board);
            cmd
        }
        #[cfg(not(windows))]
        {
            let mut cmd = roomia_platform::shell::posix();
            cmd.args([
                "-c",
                r#"
                board=$1
                temp=${TMPDIR:-/tmp}
                printf written >> "$board"
                mv "$board" "$(dirname "$board")/moved.md"
                printf replaced > "$temp/new.md" && echo temp-ok
                mv -f "$temp/new.md" "$board"
                ln "$board" "$temp/hard.md" && printf linked >> "$temp/hard.md"
                echo done
                exit 0
                "#,
                "sh",
            ]);
            cmd.arg(board);
            cmd
        }
    }

    /// The file's content, identity and number of names: a rename over it gives it another
    /// identity, a hard link another name.
    fn board_state(board: &Path) -> Result<(String, String)> {
        let meta = fs::metadata(board)?;
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            format!("{}:{} links={}", meta.dev(), meta.ino(), meta.nlink())
        };
        #[cfg(windows)]
        let identity = {
            let links = Command::new("fsutil.exe")
                .args(["hardlink", "list"])
                .arg(board)
                .output()?;
            let links = String::from_utf8_lossy(&links.stdout).lines().count();
            format!("{:?} links={links}", meta.created()?)
        };
        Ok((fs::read_to_string(board)?, identity))
    }

    #[test]
    fn a_read_only_call_cannot_change_the_rooms_files() -> Result<()> {
        use crate::{adapter::Config, roles, room::Room, route::Settings};

        if !roomwrap_or_skip() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let base = roomia_platform::fs::canonicalize(temp.path())?;
        let home = base.join("home");
        fs::create_dir_all(&home)?;
        let room = Room::init(base.join("room"))?;
        let board = room.path().join("board.md");
        fs::write(&board, "made-up board")?;
        let before = board_state(&board)?;

        // The same steps outside the sandbox change a copy, so the checks below would see it.
        let copy = base.join("copy");
        fs::create_dir_all(&copy)?;
        fs::write(copy.join("board.md"), "made-up board")?;
        let copy_before = board_state(&copy.join("board.md"))?;
        let mut control = change_board(&copy.join("board.md"));
        control.env("TMPDIR", &copy).env("TEMP", &copy);
        let out = control.output()?;
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(said.contains("temp-ok") && said.contains("done"), "{said}");
        let after = board_state(&copy.join("board.md"))?;
        assert_ne!(after, copy_before);
        assert!(
            after.0.contains("replaced") && after.0.contains("linked"),
            "{after:?}"
        );
        assert!(after.1.ends_with("links=2"), "{after:?}");
        assert!(fs::read_to_string(copy.join("moved.md"))?.contains("written"));

        let settings = Settings::load(room.path())?;
        let policy = roles::Policy::load(&room)?;
        let mut role = settings.resolve_adapter_role(
            &room,
            &policy,
            "opencode",
            "opencode",
            Some("junior"),
            true,
        )?;
        role.capabilities.restrict_to_read_only();
        let config = Config {
            home: home.clone(),
            ..Config::default()
        };
        let cmd = crate::adapter::role_command(
            change_board(&board),
            "opencode",
            &config,
            &room,
            &role,
            || Ok(vec![]),
        )?;
        let output = crate::adapter::spawn(cmd, Duration::from_secs(120), |_| Ok(()))?;
        let detail = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{detail}");
        // Every step ran: the temporary folder was writable and the script reached its end.
        assert!(
            detail.contains("temp-ok") && detail.contains("done"),
            "{detail}"
        );
        assert_eq!(board_state(&board)?, before, "{detail}");
        assert!(!room.path().join("moved.md").exists(), "{detail}");
        Ok(())
    }

    /// `node` stands in for OpenCode: it has the same functions, and the container refuses them
    /// the same way.
    #[cfg(windows)]
    #[test]
    fn opencodes_preload_does_what_the_container_refuses() -> Result<()> {
        const SCRIPT: &str = r#"
            const fs = require("fs"), path = require("path"), { exec, execFile, spawn } = require("child_process");
            const assert = require("assert"), { promisify } = require("util");
            (async () => {
                assert.throws(() => fs.statSync("C:\\Users"), { code: "EPERM" });
                const target = process.argv[2];
                for (const name of [target, path.join("link", "sub")]) {
                    assert.equal(fs.realpathSync.native(name), target);
                    assert.equal(await fs.promises.realpath(name), target);
                    assert.equal(await promisify(fs.realpath)(name), target);
                }
                await assert.rejects(fs.promises.realpath("none"), { code: "ENOENT" });
                await promisify(fs.access)("C:\\Users");
                await assert.rejects(fs.promises.access("C:\\Users", fs.constants.R_OK));
                await assert.rejects(fs.promises.access("none"), { code: "ENOENT" });
                // Windows says what is at a refused name, or that nothing is. Where a link leads,
                // and whether a file in a closed folder is there, it doesn't.
                const real = [fs.realpathSync, fs.realpathSync.native, promisify(fs.realpath), fs.promises.realpath];
                for (const name of ["closed-link", "closed-link\\sub", "closed\\there"]) {
                    for (const f of real) await assert.rejects(async () => f(name), { code: "EPERM" }, name);
                }
                for (const f of real) await assert.rejects(async () => f("closed\\none"), { code: "ENOENT" });
                await assert.rejects(fs.promises.access("closed\\there"), { code: "EPERM" });
                await assert.rejects(fs.promises.access("closed\\none"), { code: "ENOENT" });
                await assert.rejects(fs.promises.realpath("loop"), { code: "ELOOP" });
                // With a private home, Windows names one there but doesn't make it.
                fs.mkdirSync(process.env.TEMP, { recursive: true });
                assert.equal(await fs.promises.realpath(process.env.TEMP), path.resolve(process.env.TEMP));
                for (const stop of [
                    (pid, done) => exec(`taskkill /pid ${pid} /T /F`, { windowsHide: true }, done),
                    (pid, done) => execFile("taskkill", ["/pid", String(pid), "/T", "/F"], {}, done),
                    (pid, done) => promisify(exec)(`taskkill /pid ${pid} /T /F`).then(() => done(null), done),
                    (pid, done) => promisify(execFile)("taskkill", ["/pid", String(pid)]).then(() => done(null), done),
                ]) {
                    const child = spawn("cmd.exe", ["/d", "/c", "for /l %i in (1,0,1) do @rem"], { stdio: "ignore" });
                    assert(child.pid);
                    const ended = new Promise((done) => child.once("exit", done));
                    await promisify(stop)(child.pid);
                    await ended;
                    await assert.rejects(promisify(stop)(child.pid), { code: "ESRCH" });
                }
                console.log("all good");
            })();
        "#;
        if find_roomwrap().is_none() {
            assert!(std::env::var_os("ROOMIA_REQUIRE_ROOMWRAP").is_none());
            eprintln!("skipping: roomwrap not found");
            return Ok(());
        }
        let Some(node) = roomia_platform::programs::find(
            "node",
            &std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .collect::<Vec<_>>(),
        ) else {
            assert!(std::env::var_os("ROOMIA_REQUIRE_ROOMWRAP").is_none());
            eprintln!("skipping: node not found");
            return Ok(());
        };
        let fixture = crate::canonical_tempdir()?;
        let state = fixture.path().join("state");
        fs::create_dir(&state)?;
        let _state = crate::state::test_state::StateHome::set(state);
        let home = fixture.path().join("made up");
        let work = home.join("work");
        fs::create_dir_all(work.join("real/sub"))?;
        let routing = work.join("routing.toml");
        fs::write(&routing, "")?;
        fs::create_dir(work.join("closed"))?;
        fs::write(work.join("closed/there"), "")?;
        // Only for its owner and administrators, not for the container.
        let closed = "/inheritance:r /grant:r *S-1-3-4:F *S-1-5-32-544:F";
        for script in [
            "mklink /j link real".to_owned(),
            "mklink /j closed-link real".to_owned(),
            "mklink /j loop loop".to_owned(),
            format!("icacls closed /t {closed}"),
            format!("icacls closed-link /l {closed}"),
        ] {
            let done = Command::new("cmd.exe")
                .args(["/d", "/c", &script])
                .current_dir(&work)
                .output()?;
            assert!(done.status.success(), "{done:?}");
        }
        for mode in [SandboxHome::HideSecrets, SandboxHome::Private] {
            let mounts = sandbox_args(
                &work,
                &work,
                SandboxPolicy {
                    routing: &routing,
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: Some("opencode"),
                },
                HomeMounts {
                    home: &home,
                    mode,
                    hide: &[],
                },
                &[],
            )?;
            let (_, preload) = mounts
                .env
                .iter()
                .find(|(key, _)| key.as_os_str() == OsStr::new("BUN_INSPECT_PRELOAD"))
                .context("no preload")?;
            let mut cmd = Command::new(&node);
            let script = work.join("test.js");
            fs::write(&script, SCRIPT)?;
            // Without these flags, Node itself looks at `C:\\` before it loads a file.
            cmd.args(["--preserve-symlinks", "--preserve-symlinks-main", "-r"]);
            cmd.arg(preload)
                .arg(script)
                .arg(work.join("real").join("sub"));
            let output = wrap(&roomwrap()?, &mounts, cmd).output()?;
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("all good"),
                "{output:?}"
            );
            assert_eq!(rule_at(&mounts.args, Path::new(preload)), Some("ro"));
        }
        Ok(())
    }
}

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

/// roomwrap next to roomia's own executable, else the one [`roomia_platform::programs`] finds on
/// `PATH`.
pub fn find_roomwrap() -> Option<PathBuf> {
    roomwrap_search().path
}

/// Where roomwrap was found and the folders searched for it.
fn roomwrap_search() -> roomia_platform::programs::Found {
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.to_owned()))
        .and_then(|dir| roomia_platform::fs::canonicalize(dir).ok())
        && dir.join(os::BINARY).is_file()
    {
        return roomia_platform::programs::Found {
            path: Some(dir.join(os::BINARY)),
            searched: vec![dir],
        };
    }
    roomia_platform::programs::find("roomwrap")
}

fn roomwrap() -> Result<(PathBuf, Vec<PathBuf>)> {
    let found = roomwrap_search();
    let path = found.path.with_context(|| {
        format!(
            "{}, roomia's sandbox, was not found next to roomia or on PATH (see INSTALL.md)",
            os::BINARY
        )
    })?;
    Ok((path, found.searched))
}

pub(super) fn prepare_sandbox(
    room: &Path,
    workspace: &Path,
    policy: SandboxPolicy<'_>,
    home: HomeMounts<'_>,
    writable_dirs: impl FnOnce() -> Result<Vec<PathBuf>>,
) -> Result<impl FnOnce(Command) -> Command> {
    let (roomwrap, searched) = roomwrap()?;
    let mut mounts = sandbox_args(room, workspace, policy, home, &writable_dirs()?)?;
    keep_programs_read_only(
        &program_dirs_outside(&roomwrap, searched),
        &std::env::var_os("PATH").unwrap_or_default(),
        &[room, workspace],
        &mut mounts,
    )?;
    probe(&roomwrap, &mounts)?;
    Ok(move |cmd| wrap(&roomwrap, &mounts, cmd))
}

pub(super) fn prepare_test_sandbox(
    checkout: &Path,
    home: HomeMounts<'_>,
) -> Result<impl Fn(Command) -> Command + use<>> {
    let (roomwrap, searched) = roomwrap()?;
    let mut mounts = test_sandbox_args(checkout, home)?;
    keep_programs_read_only(
        &program_dirs_outside(&roomwrap, searched),
        &std::env::var_os("PATH").unwrap_or_default(),
        &[checkout],
        &mut mounts,
    )?;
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

/// The folders roomia runs programs from outside the sandbox: its own (Windows looks there first
/// for every program started by name), roomwrap's, Git's and the POSIX shell's, and every folder
/// on `PATH`: Git and the other programs roomia starts by name (and the ones they start, such as
/// a Git LFS filter) look in all of them.
fn program_dirs_outside(roomwrap: &Path, roomwrap_searched: Vec<PathBuf>) -> Vec<PathBuf> {
    let git = roomia_platform::programs::git_search();
    let shell = roomia_platform::shell::posix();
    let mut dirs = roomwrap_searched;
    dirs.extend(git.searched.iter().cloned());
    dirs.extend(roomia_platform::programs::path_dirs(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    for program in [
        std::env::current_exe().ok(),
        Some(roomwrap.to_owned()),
        git.path.clone(),
        Some(PathBuf::from(shell.get_program())),
    ]
    .into_iter()
    .flatten()
    .filter(|program| program.is_absolute())
    {
        if let Some(dir) = program
            .parent()
            .and_then(|dir| roomia_platform::fs::canonicalize(dir).ok())
        {
            dirs.push(dir);
        }
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

/// Every folder on `PATH` and every program folder, and for each the folders that hold the links
/// on the way to it: an agent that could swap such a link could point a folder roomia trusts
/// at one it wrote. For each program in a `PATH` folder that is a link, the same for the
/// links on its way and the folder of the file it reaches (Devin's installer links
/// `~/.local/bin/devin` into its own state folder, which a Devin call may write).
fn protected_dirs(dirs: &[PathBuf], path: &OsStr) -> Vec<PathBuf> {
    use roomia_platform::programs::links_on_the_way;
    let mut out = dirs.to_vec();
    let link_parents = |links: Vec<PathBuf>, out: &mut Vec<PathBuf>| {
        out.extend(
            links
                .into_iter()
                .filter_map(|link| link.parent().map(Path::to_owned)),
        );
    };
    for entry in std::env::split_paths(path).filter(|dir| dir.is_absolute()) {
        link_parents(links_on_the_way(&entry), &mut out);
    }
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                continue;
            }
            let link = entry.path();
            link_parents(links_on_the_way(&link), &mut out);
            if let Some(parent) = roomia_platform::programs::real_path(&link)
                .as_deref()
                .and_then(Path::parent)
            {
                out.push(parent.to_owned());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Keep every folder [`protected_dirs`] gives read-only inside the sandbox: a program put
/// there would run outside it on the next call. One the rules would leave writable is
/// remounted read-only at the end, which keeps the deeper rules (hides, writable folders) as
/// they are; a missing one is made first, as the command could make it. Refused when that would
/// take writes from a folder the command must write, when a file stands where a folder should
/// be, or when `PATH` has an entry that names no fixed folder.
///
/// A folder inside the project (`room`, `workspace`, a test checkout) is refused too: a program
/// there, such as a virtual environment's `python` or a `node_modules/.bin` script, loads code
/// from the rest of the project, which the call writes.
fn keep_programs_read_only(
    dirs: &[PathBuf],
    path: &OsStr,
    project: &[&Path],
    mounts: &mut Mounts,
) -> Result<()> {
    let project: Vec<PathBuf> = project
        .iter()
        .map(|dir| roomia_platform::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()))
        .collect();
    let relative = roomia_platform::programs::relative_entries(path);
    ensure!(
        relative.is_empty(),
        "PATH has entries that name no fixed folder ({}), so programs roomia runs outside the \
         sandbox would look in the folder they run in, which the call can write; remove them \
         from PATH",
        relative
            .iter()
            .map(|dir| format!("{:?}", dir.display().to_string()))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let writable: Vec<PathBuf> = {
        let mut targets = Vec::new();
        let mut iter = mounts.args.iter();
        while let Some(arg) = iter.next() {
            match arg.to_str() {
                Some("--bind") => {
                    iter.next();
                    targets.extend(iter.next().map(PathBuf::from));
                }
                Some("--ro-bind" | "--ro-bind-try") => {
                    iter.nth(1);
                }
                Some("--profile" | "--chdir" | "--tmpfs" | "--remount-ro") => {
                    iter.next();
                }
                _ => {}
            }
        }
        targets
    };
    for dir in protected_dirs(dirs, path) {
        if rule_at(&mounts.args, &dir) != Some("rw") {
            continue;
        }
        ensure!(
            !project.iter().any(|project| dir.starts_with(project)),
            "{} is on PATH (or holds a program or link found there) inside the project, which \
             the call can write; programs there (a virtual environment, node_modules/.bin) load \
             code from the project, which would then run outside the sandbox when roomia or Git \
             start them. Take it off PATH before running roomia",
            dir.display()
        );
        ensure!(
            !writable.contains(&dir),
            "{} is on PATH (or holds a program or link found there), and the call must write it, \
             so a program put there could run outside the sandbox on the next call; move it off \
             PATH or run roomia from a folder the call can't write",
            dir.display()
        );
        ensure!(
            !fs::symlink_metadata(&dir).is_ok_and(|meta| !meta.is_dir()),
            "{} is on PATH but is not a folder, and the call could make it one; remove it",
            dir.display()
        );
        fs::create_dir_all(&dir)?;
        mounts.flag("--remount-ro");
        mounts.args.push(dir.into());
    }
    Ok(())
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
    let root = crate::state::base()?.join("private-homes");
    fs::create_dir_all(&root)?;
    Ok(roomia_platform::fs::canonicalize(&root)?)
}

/// A fresh empty directory under roomia's state for a private home. Homes older than a week are
/// removed first: a run never lasts that long.
fn private_home() -> Result<PathBuf> {
    let root = private_homes_root()?;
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
    let (base, _) = mount_home(&mut mounts, &home)?;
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
    for path in budgets {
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
/// covers it, as in bwrap. A `--remount-ro` makes what is writable at its path read-only and
/// leaves the deeper rules before it as they are, as roomwrap's `apply_remounts` does.
fn rule_at(args: &[OsString], path: &Path) -> Option<&'static str> {
    let mut rules: Vec<(PathBuf, &'static str)> = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (flag, target): (&'static str, Option<&OsString>) = match arg.to_str() {
            Some("--bind") => ("rw", iter.nth(1)),
            Some("--ro-bind") => ("ro", iter.nth(1)),
            Some("--tmpfs") => ("hidden", iter.next()),
            Some("--remount-ro") => ("remount", iter.next()),
            Some("--profile" | "--chdir") => {
                iter.next();
                continue;
            }
            _ => continue,
        };
        let Some(target) = target else {
            break;
        };
        let target = PathBuf::from(target);
        if flag != "remount" {
            rules.push((target, flag));
            continue;
        }
        let covering = rules
            .iter()
            .rev()
            .find(|(root, _)| target.starts_with(root));
        if covering.is_some_and(|(_, flag)| *flag == "rw") {
            let deeper: Vec<_> = rules
                .iter()
                .filter(|(inner, _)| *inner != target && inner.starts_with(&target))
                .cloned()
                .collect();
            rules.push((target, "ro"));
            rules.extend(deeper);
        }
    }
    rules
        .iter()
        .rev()
        .find(|(root, _)| path.starts_with(root))
        .map(|(_, flag)| *flag)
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
    fn program_folders_stay_read_only_inside_the_sandbox() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = roomia_platform::fs::canonicalize(temp.path())?;
        let workspace = root.join("work");
        let state = root.join("home/.claude");
        fs::create_dir_all(&state)?;
        let base = || {
            let mut mounts = Mounts::new();
            mounts.bind("--ro-bind", &root);
            mounts.bind("--bind", &workspace);
            mounts.bind("--bind", &state);
            mounts
        };
        let path = OsString::new();
        // A folder on PATH inside a writable one, even one that doesn't exist yet, is made and
        // bound read-only at the end; a read-only one is left alone.
        let local = state.join("local");
        let tools = workspace.join("node_modules/.bin");
        let keys = tools.join("keys");
        let mut mounts = base();
        mounts.hide(&keys);
        keep_programs_read_only(
            &[local.clone(), tools.clone(), root.join("usr/bin")],
            &path,
            &[],
            &mut mounts,
        )?;
        assert!(local.is_dir() && tools.is_dir());
        for dir in [&local, &tools] {
            assert_eq!(rule_at(&mounts.args, dir), Some("ro"), "{}", dir.display());
            assert_eq!(rule_at(&mounts.args, &dir.join("git.exe")), Some("ro"));
        }
        assert_eq!(rule_at(&mounts.args, &workspace.join("src")), Some("rw"));
        assert_eq!(rule_at(&mounts.args, &state.join("auth.json")), Some("rw"));
        assert_eq!(rule_at(&mounts.args, &root.join("usr/bin")), Some("ro"));
        // A hide inside stays hidden.
        assert_eq!(rule_at(&mounts.args, &keys), Some("hidden"));
        // Refused where that would take writes from the workspace or the provider's state.
        for dir in [&workspace, &state] {
            let error = keep_programs_read_only(std::slice::from_ref(dir), &path, &[], &mut base())
                .unwrap_err();
            assert!(error.to_string().contains("must write it"), "{error}");
        }
        // And when PATH has a relative entry.
        let path = std::env::join_paths(["bin", root.to_str().unwrap()])?;
        let error = keep_programs_read_only(&[], &path, &[], &mut base()).unwrap_err();
        assert!(
            error.to_string().contains("name no fixed folder"),
            "{error}"
        );
        // Every folder on PATH is among those kept read-only.
        let dirs = program_dirs_outside(Path::new("/opt/roomwrap/roomwrap"), vec![]);
        for dir in
            roomia_platform::programs::path_dirs(&std::env::var_os("PATH").unwrap_or_default())
        {
            assert!(dirs.contains(&dir), "{}", dir.display());
        }
        Ok(())
    }

    /// A link on the way to a `PATH` folder, or a program on `PATH` that links into a folder
    /// the call may write, has its folder kept read-only; a file where a `PATH` folder should
    /// be is refused.
    #[cfg(unix)]
    #[test]
    fn links_to_program_folders_stay_read_only() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = roomia_platform::fs::canonicalize(temp.path())?;
        let workspace = root.join("work");
        let devin = root.join("home/.local/share/devin");
        let versions = devin.join("cli/_versions/1");
        let bin = root.join("home/.local/bin");
        let usr = root.join("usr/bin");
        for dir in [&workspace, &versions, &bin, &usr] {
            fs::create_dir_all(dir)?;
        }
        std::os::unix::fs::symlink(&usr, workspace.join("tools"))?;
        fs::write(versions.join("devin"), "")?;
        std::os::unix::fs::symlink(devin.join("cli/current"), bin.join("devin"))?;
        std::os::unix::fs::symlink(&versions, devin.join("cli/current"))?;
        fs::write(workspace.join("file"), "")?;
        let base = || {
            let mut mounts = Mounts::new();
            mounts.bind("--ro-bind", &root);
            mounts.bind("--bind", &workspace);
            mounts.bind("--bind", &devin);
            mounts
        };
        let path = std::env::join_paths([workspace.join("tools/sub/.."), bin.clone()])?;
        let dirs = roomia_platform::programs::path_dirs(&path);
        let mut mounts = base();
        let error = keep_programs_read_only(&dirs, &path, &[], &mut mounts).unwrap_err();
        // The link `work/tools` sits in the workspace itself, which the call must write.
        assert!(error.to_string().contains("must write it"), "{error}");
        // In a folder below the workspace, the link's folder is kept read-only instead.
        fs::create_dir(workspace.join("nm"))?;
        std::os::unix::fs::symlink(&usr, workspace.join("nm/bin"))?;
        let path = std::env::join_paths([workspace.join("nm/bin"), bin.clone()])?;
        let dirs = roomia_platform::programs::path_dirs(&path);
        // A folder inside the project itself is refused: what its programs load stays writable.
        let error = keep_programs_read_only(&dirs, &path, &[&workspace], &mut base()).unwrap_err();
        assert!(error.to_string().contains("inside the project"), "{error}");
        keep_programs_read_only(&dirs, &path, &[], &mut mounts)?;
        assert_eq!(rule_at(&mounts.args, &workspace.join("nm/bin")), Some("ro"));
        assert_eq!(rule_at(&mounts.args, &workspace.join("src")), Some("rw"));
        // Devin's link and the folder of its program are read-only; the rest of its state isn't.
        assert_eq!(
            rule_at(&mounts.args, &devin.join("cli/current")),
            Some("ro")
        );
        assert_eq!(rule_at(&mounts.args, &versions.join("devin")), Some("ro"));
        assert_eq!(rule_at(&mounts.args, &devin.join("sessions")), Some("rw"));
        // A file where a PATH folder should be.
        let path = std::env::join_paths([workspace.join("file")])?;
        let dirs = roomia_platform::programs::path_dirs(&path);
        let error = keep_programs_read_only(&dirs, &path, &[], &mut base()).unwrap_err();
        assert!(error.to_string().contains("not a folder"), "{error}");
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
    fn a_private_home_stays_writable_and_others_stay_hidden() -> Result<()> {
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
        Ok(())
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

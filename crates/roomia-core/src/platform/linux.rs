use std::{
    ffi::{CString, OsStr},
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use nix::{
    libc,
    sys::signal::{Signal, killpg},
    unistd::Pid,
};

use super::{
    HomeMounts, Platform, SandboxHome, SandboxPolicy,
    git_config::{self, Cover},
    keyring::Proxy,
    program_folders,
};
use crate::{
    roles::{Action, EditScope},
    settings::BuildScratch,
};

pub struct Linux;

pub(crate) fn read_resource_counters() -> io::Result<[String; 3]> {
    let meminfo = fs::read_to_string("/proc/meminfo")?;
    let cpu = read_pressure("/proc/pressure/cpu")?;
    let memory = read_pressure("/proc/pressure/memory")?;
    Ok([meminfo, cpu, memory])
}

fn read_pressure(path: &str) -> io::Result<String> {
    match fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        result => result,
    }
}

/// Resident memory in MB (rounded up) of process `root` and all its descendants, or `None` when
/// `root` is gone or `/proc` cannot be read. Shared pages count once per process that maps them,
/// so this can read high for a tree of workers.
pub(crate) fn process_tree_rss_mb(root: u32) -> Option<u64> {
    // SAFETY: sysconf only reads a system constant.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
        .ok()
        .filter(|page| *page > 0)?;
    let mut procs = Vec::new();
    for entry in fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        // A process can end between the listing and the read: skip it.
        let (Ok(stat), Ok(statm)) = (
            fs::read_to_string(entry.path().join("stat")),
            fs::read_to_string(entry.path().join("statm")),
        ) else {
            continue;
        };
        if let (Some(parent), Some(pages)) = (stat_parent(&stat), statm_resident_pages(&statm)) {
            procs.push((pid, parent, pages));
        }
    }
    let pages = tree_resident_pages(&procs, root)?;
    Some((pages * page).div_ceil(1024 * 1024))
}

/// The parent pid in `/proc/<pid>/stat`. The command name sits in parentheses and may hold
/// spaces and parentheses, so the fields are counted from the last `)`.
fn stat_parent(stat: &str) -> Option<u32> {
    let after = &stat[stat.rfind(')')? + 1..];
    after.split_whitespace().nth(1)?.parse().ok()
}

/// The resident page count (second field) in `/proc/<pid>/statm`.
fn statm_resident_pages(statm: &str) -> Option<u64> {
    statm.split_whitespace().nth(1)?.parse().ok()
}

/// The resident pages of `root` and everything below it in `(pid, parent, pages)` rows; `None`
/// when `root` is not listed.
fn tree_resident_pages(procs: &[(u32, u32, u64)], root: u32) -> Option<u64> {
    let mut total = procs
        .iter()
        .find(|(pid, _, _)| *pid == root)
        .map(|(_, _, pages)| *pages)?;
    let mut seen = vec![root];
    let mut next = 0;
    while let Some(&parent) = seen.get(next) {
        next += 1;
        for &(pid, _, pages) in procs.iter().filter(|(_, ppid, _)| *ppid == parent) {
            if !seen.contains(&pid) {
                seen.push(pid);
                total += pages;
            }
        }
    }
    Some(total)
}

impl Platform for Linux {
    fn foreground_pid(&self, pty_leader_pid: u32) -> Option<u32> {
        let stat = fs::read_to_string(format!("/proc/{pty_leader_pid}/stat")).ok()?;
        let (_, fields) = stat.rsplit_once(')')?;
        let group: i32 = fields.split_whitespace().nth(5)?.parse().ok()?;
        (group > 0).then_some(group as u32)
    }

    fn freeze(&self, pid: u32) -> Result<()> {
        signal_group(pid, Signal::SIGSTOP)
    }

    fn thaw(&self, pid: u32) -> Result<()> {
        signal_group(pid, Signal::SIGCONT)
    }
}

fn signal_group(pid: u32, signal: Signal) -> Result<()> {
    let group = roomia_platform::process::checked_group(i64::from(pid))?;
    killpg(Pid::from_raw(group), signal)?;
    Ok(())
}

pub(crate) const BWRAP: &str = "/usr/bin/bwrap";
const RUN: &str = "/run";
const VAR_RUN: &str = "/var/run";
const PLUGIN_SANDBOX_HOST: &str = "/run/roomia-plugin-host";
pub const PLUGIN_SANDBOX_DIR: &str = "/plugin";

/// Bubblewrap from the system's program folders, never from `PATH`, where a folder an agent can
/// write could hold another one.
pub fn find_bwrap() -> Option<PathBuf> {
    let dirs = roomia_platform::programs::install_dirs();
    roomia_platform::programs::find("bwrap", &dirs)
}

/// Start the plugin host with a private root and only the mounts needed to load the component.
pub fn plugin_sandbox_command(bwrap: &Path, dir: &Path, host: &Path) -> Result<Command> {
    let wrapper = plugin_sandbox_mounts(bwrap, dir, host)?;
    let mut runtime = Command::new(PLUGIN_SANDBOX_HOST);
    runtime.args(["--plugin", PLUGIN_SANDBOX_DIR]);
    Ok(wrap(wrapper, runtime))
}

fn plugin_sandbox_mounts(bwrap: &Path, dir: &Path, host: &Path) -> Result<Command> {
    let dir = roomia_platform::fs::canonicalize(dir)?;
    let host = roomia_platform::fs::canonicalize(host)?;
    valid_mount(&dir)?;
    valid_mount(&host)?;
    let mut wrapper = Command::new(bwrap);
    wrapper
        .env_clear()
        .args(["--unshare-all", "--die-with-parent", "--new-session"])
        .args(["--ro-bind", "/usr", "/usr", "--ro-bind", "/lib", "/lib"])
        .args(["--ro-bind-try", "/lib64", "/lib64"])
        .arg("--ro-bind")
        .arg(host)
        .arg(PLUGIN_SANDBOX_HOST)
        .arg("--ro-bind")
        .arg(dir)
        .arg(PLUGIN_SANDBOX_DIR)
        .args([
            "--proc", "/proc", "--dev", "/dev", "--perms", "0700", "--tmpfs", "/tmp",
        ])
        .args(["--clearenv", "--cap-drop", "ALL"]);
    Ok(wrapper)
}

pub(super) fn prepare_sandbox<W: FnOnce() -> Result<Vec<PathBuf>>>(
    room: &Path,
    workspace: &Path,
    policy: SandboxPolicy<'_>,
    home: HomeMounts<'_>,
    program: &Command,
    writable_dirs: W,
) -> Result<impl FnOnce(Command) -> Command + use<W>> {
    let mut writable = writable_dirs().map_err(|error| {
        let error = super::refused(error);
        program_folders::refusal_or(error, Path::new(BWRAP), workspace, policy.role)
    })?;
    let mut state = state_mounts(policy, program, &writable).map_err(|error| {
        program_folders::refusal_or(error, Path::new(BWRAP), workspace, policy.role)
    })?;
    let config = super::links::config_folders(policy.cli, home.home).map_err(|error| {
        program_folders::refusal_or(error, Path::new(BWRAP), workspace, policy.role)
    })?;
    state.linked.extend(config);
    // A link can't be protected without a sandbox: from here on, no failure may run it
    // unsandboxed, even best-effort.
    let is_linked = !state.linked.is_empty();
    let keep = |error: anyhow::Error| {
        if is_linked {
            super::refused(error)
        } else {
            error
        }
    };
    // What the links lead to is bound read-only, so its adapter's writable bind goes.
    let declared = writable.clone();
    writable.retain(|dir| {
        !state
            .linked
            .iter()
            .any(|found| found.path == *dir || found.target == *dir)
            && !super::is_linked_global_file(dir)
    });
    // Bound with the state folders they are in, so before every mount that protects something.
    writable.extend(state.pinned.iter().cloned());
    let (home_dir, home_mode) = (home.home, home.mode);
    let hidden = if is_linked && home_mode != SandboxHome::Real {
        let home = HomeMounts {
            home: home_dir,
            mode: home_mode,
            hide: home.hide,
        };
        hidden_paths(home, &[room, workspace], &declared, policy.cli)
            .map_err(keep)?
            .into_keys()
            .collect()
    } else {
        Vec::new()
    };
    let mut mounts =
        sandbox_command(room, workspace, policy, home, &writable).map_err(|error| {
            program_folders::refusal_or(keep(error), Path::new(BWRAP), workspace, policy.role)
        })?;
    ensure_links_protected(&state.linked, &mounts, room, workspace, policy, &hidden)?;
    let sockets = super::keyring::bus_sockets();
    last_mounts(&mut mounts, &state, sockets).map_err(keep)?;
    // `git_hooks` makes git ignore the user's config for a role without an unrestricted shell,
    // and a role without network must not get one through the gate.
    let (copies, gate, gated_urls) = match (home_mode, policy.role) {
        (SandboxHome::Real, _) => (Copies::default(), None, false),
        (_, Some(role))
            if !role.capabilities.unrestricted_shell() || !role.capabilities.network =>
        {
            let copies =
                clean_git_config(&mut mounts, home_dir, workspace, Cover::Always).map_err(keep)?;
            (copies, None, false)
        }
        (_, role) => {
            let push = role.is_none_or(|role| role.capabilities.can.contains(&Action::Push));
            let set = set_value(program, CARGO_GIT_CLI).map(OsStr::to_owned);
            let set = set.or_else(|| std::env::var_os(CARGO_GIT_CLI));
            let urls = cargo_may_use_git(set.as_deref(), home_dir, workspace);
            gate_git_config(&mut mounts, home_dir, workspace, push, urls).map_err(keep)?
        }
    };
    // The keyring adds only a read-only socket, so this holds with and without it.
    program_folders::ensure_stay_read_only(Path::new(BWRAP), mounts.get_args()).map_err(keep)?;
    let keyring = match policy.keyring {
        true => Proxy::start(),
        false => None,
    };
    if let Some(gate) = &gate
        && keyring.is_none()
    {
        use std::os::fd::AsRawFd;
        // bwrap keeps one such descriptor from the agent. With the keyring's there, the CLI
        // inherits the gate's: a pipe nobody reads, which closes with the sandbox all the same.
        mounts.arg("--sync-fd").arg(gate.as_raw_fd().to_string());
    }
    let pins = Pins::new(&state.linked).map_err(keep)?;
    let attach = move |cmd: &mut Command| {
        pins.attach(cmd);
        copies.attach(cmd);
        if let Some(gate) = &gate {
            super::keyring::keep_in_child(cmd, Arc::clone(gate));
        }
    };
    let (mounts, keyring) = probe_mounts(mounts, keyring, |mut probe| {
        attach(&mut probe);
        probe_sandbox(probe)
    })
    .map_err(keep)?;
    Ok(move |cmd: Command| {
        let mut cmd = wrap(mounts, cmd);
        attach(&mut cmd);
        if gated_urls {
            use_git_in_cargo(&mut cmd);
        }
        if let Some(proxy) = &keyring {
            proxy.attach(&mut cmd);
        }
        cmd
    })
}

/// What to bind over the CLI's `writable` state to keep its code safe.
fn state_mounts(
    policy: SandboxPolicy<'_>,
    program: &Command,
    writable: &[PathBuf],
) -> Result<super::StateMounts> {
    // A native workspace still needs to protect the files that the next CLI run
    // will obey, even when the provider handles its own program and session state.
    if native_workspace(policy) && policy.cli != Some("codex-worker") {
        let (read_only, linked) =
            super::cli_input_mounts(policy.cli, writable).map_err(super::refused)?;
        return Ok(super::StateMounts {
            read_only,
            linked,
            ..Default::default()
        });
    }
    super::program_mounts(policy.cli, program, writable)
}

/// The mounts that come last, so no writable bind uncovers what they protect: the CLI's own code
/// and, after it, the session bus `sockets`.
fn last_mounts(
    mounts: &mut Command,
    state: &super::StateMounts,
    sockets: Vec<PathBuf>,
) -> Result<()> {
    for dir in &state.read_only {
        valid_mount(dir)?;
        mounts.arg("--ro-bind").arg(dir).arg(dir);
    }
    for dir in &state.private {
        valid_mount(dir)?;
        mounts.args(["--perms", "0700", "--tmpfs"]).arg(dir);
    }
    bind(&state.linked, mounts);
    mount_hidden(mounts, &bus_masks(sockets));
    Ok(())
}

/// Check each linked configuration against what `mounts` leaves writable. The workspace, the room
/// and, for a call in its own checkout, the project count even where this call only reads them:
/// another call writes them.
fn ensure_links_protected(
    linked: &[super::links::Linked],
    mounts: &Command,
    room: &Path,
    workspace: &Path,
    policy: SandboxPolicy<'_>,
    hidden: &[PathBuf],
) -> Result<()> {
    if linked.is_empty() {
        return Ok(());
    }
    let mut writable: Vec<_> = program_folders::mount_rules(mounts.get_args())
        .into_iter()
        .filter(|(rule, _)| *rule == "rw")
        .map(|(_, target)| target)
        .collect();
    let project = policy
        .role
        .and_then(|role| role.protection.isolated.as_ref())
        .map(|isolated| isolated.project.as_path());
    let state = crate::state::base()?;
    writable.extend(
        [room, workspace, state.as_path()]
            .into_iter()
            .chain(project)
            .map(canonical_or_self),
    );
    linked
        .iter()
        .try_for_each(|found| super::links::ensure_protected(found, &writable, hidden))
}

/// The descriptor a linked target was checked with, kept open so the sandbox binds that very
/// file (see [`super::links::Linked`]).
pub(super) type PinnedFile = Arc<std::os::fd::OwnedFd>;

pub(super) fn follow_link(
    path: &Path,
    kind: super::links::Kind,
) -> Result<Option<super::links::Linked>> {
    use std::{collections::VecDeque, ffi::OsString, fs, io, os::unix::fs::MetadataExt};

    use super::links::Kind;

    use nix::{
        fcntl::{OFlag, open},
        sys::stat::Mode,
    };

    let parts = |path: &Path| -> Vec<OsString> {
        path.components()
            .map(|part| part.as_os_str().to_owned())
            .collect()
    };
    // SAFETY: it only reads the process's own id.
    let user = unsafe { libc::geteuid() };
    let mut rest: VecDeque<_> = parts(path).into();
    let mut real = PathBuf::new();
    let mut links: Vec<(PathBuf, PathBuf)> = Vec::new();
    // How many parts follow the text of the outermost link still being followed.
    let mut after_link = None;
    while let Some(part) = rest.pop_front() {
        if after_link.is_some_and(|after| rest.len() < after) {
            after_link = None;
        }
        if part == "." {
            continue;
        }
        if part == ".." {
            real.pop();
            continue;
        }
        // `/` replaces what came before.
        let next = real.join(&part);
        let metadata = match fs::symlink_metadata(&next) {
            Ok(metadata) => metadata,
            Err(_) if links.is_empty() => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound && after_link.is_none() => {
                return Ok(None);
            }
            Err(error) => {
                let why = format!(" that leads to {}: {error}", next.display());
                return Err(super::links::refusal(path, kind, &why));
            }
        };
        if !metadata.is_symlink() {
            real = next;
            continue;
        }
        if links.len() >= 40 {
            return Err(super::links::refusal(
                path,
                kind,
                " that leads through too many links",
            ));
        }
        // A system's own links, such as /home on some distributions, belong to root.
        if metadata.uid() != user && metadata.uid() != 0 {
            let why = format!(" through {}, which another user owns", next.display());
            return Err(super::links::refusal(path, kind, &why));
        }
        let written = fs::read_link(&next)?;
        after_link.get_or_insert(rest.len());
        for part in parts(&written).into_iter().rev() {
            rest.push_front(part);
        }
        links.push((next, written));
    }
    if links.is_empty() {
        return Ok(None);
    }
    let target = real;
    let file = open(
        &target,
        OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .with_context(|| format!("could not open {}", target.display()))?;
    let file = fs::File::from(file);
    let metadata = file.metadata()?;
    let refused = |problem: &str| {
        let why = format!(" to {}, which {problem}", target.display());
        Err(super::links::refusal(path, kind, &why))
    };
    if metadata.uid() != user {
        return refused("another user owns");
    }
    match kind {
        Kind::File if !metadata.is_file() => return refused("is not a regular file"),
        // Another name of the file could be one the agent writes.
        Kind::File if metadata.nlink() != 1 => return refused("has other hard links"),
        Kind::Folder if !metadata.is_dir() => return refused("is not a folder"),
        _ => {}
    }
    Ok(Some(super::links::Linked {
        path: path.to_owned(),
        target,
        kind,
        links,
        file: Arc::new(file.into()),
    }))
}

/// What a command needs to run in mounts of its own where every link is mounted on itself, so
/// nothing run in them can remove, rename or repoint it, and every folder on the way to a link
/// or a target is a mount point, which can't be renamed either. Bubblewrap, run there, copies
/// these mounts and can't undo them.
#[derive(Default)]
pub(super) struct Pins {
    plan: Option<Arc<Plan>>,
    /// The targets' descriptors, for [`bind`].
    files: Vec<PinnedFile>,
}

/// [`Pins`] as the system calls take it, made before the fork.
struct Plan {
    /// Sorted, so each folder comes after the ones it is in.
    folders: Vec<std::ffi::CString>,
    /// Each link and what it said when checked.
    links: Vec<(std::ffi::CString, Vec<u8>)>,
    /// Each target and the device and inode it had when checked.
    targets: Vec<(std::ffi::CString, (u64, u64))>,
    uid_map: Vec<u8>,
    gid_map: Vec<u8>,
}

impl Pins {
    pub(super) fn new(linked: &[super::links::Linked]) -> Result<Self> {
        use std::{
            collections::{BTreeMap, BTreeSet},
            ffi::{CString, NulError},
            os::unix::{ffi::OsStrExt, fs::MetadataExt},
        };

        use nix::unistd::{AccessFlags, access};

        if linked.is_empty() {
            return Ok(Self::default());
        }
        // SAFETY: they only read the process's own ids.
        let (user, group) = unsafe { (libc::geteuid(), libc::getegid()) };
        // Whether the user, and so the agent, can rename what is in `folder`.
        let replaceable = |folder: &Path| {
            std::fs::metadata(folder).is_ok_and(|metadata| metadata.uid() == user)
                || access(folder, AccessFlags::W_OK).is_ok()
        };
        let text = |path: &Path| CString::new(path.as_os_str().as_bytes());
        let mut folders = BTreeSet::new();
        let mut links = BTreeMap::new();
        let mut targets = BTreeMap::new();
        let mut files = Vec::new();
        for found in linked {
            let ends = found.links.iter().map(|(link, _)| link);
            for end in ends.chain([&found.target]) {
                folders.extend(
                    end.ancestors()
                        .skip(1)
                        .filter(|folder| folder.parent().is_some_and(replaceable)),
                );
            }
            for (link, written) in &found.links {
                if link.parent().is_some_and(replaceable) {
                    links.insert(link, written);
                }
            }
            let metadata = std::fs::File::from(found.file.try_clone()?).metadata()?;
            targets.insert(&found.target, (metadata.dev(), metadata.ino()));
            files.push(Arc::clone(&found.file));
        }
        let plan = Plan {
            folders: folders.into_iter().map(text).collect::<Result<_, _>>()?,
            links: links
                .into_iter()
                .map(|(link, written)| Ok((text(link)?, written.as_os_str().as_bytes().to_vec())))
                .collect::<Result<_, NulError>>()?,
            targets: targets
                .into_iter()
                .map(|(target, id)| Ok((text(target)?, id)))
                .collect::<Result<_, NulError>>()?,
            uid_map: format!("{user} {user} 1").into_bytes(),
            gid_map: format!("{group} {group} 1").into_bytes(),
        };
        Ok(Self {
            plan: Some(Arc::new(plan)),
            files,
        })
    }

    /// `cmd` then fails to start when a link or a target changed since it was checked.
    pub(super) fn attach(&self, cmd: &mut std::process::Command) {
        use std::os::unix::process::CommandExt;

        let Some(plan) = self.plan.clone() else {
            return;
        };
        for file in &self.files {
            super::keyring::keep_in_child(cmd, Arc::clone(file));
        }
        // SAFETY: only system calls run after fork, on memory made before it; no allocation.
        unsafe {
            cmd.pre_exec(move || plan.mount());
        }
    }
}

impl Plan {
    /// Runs between fork and exec.
    fn mount(&self) -> std::io::Result<()> {
        use std::{ffi::CStr, io};

        const OPEN_TREE_CLONE: libc::c_uint = 1;
        const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 4;
        /// `MOUNT_ATTR_RDONLY`, `NOSUID` and `NODEV`: what bubblewrap would otherwise remount
        /// the link with, which it can't, since `mount` follows links.
        const ATTRIBUTES: u64 = 1 | 2 | 4;

        fn check(result: libc::c_long) -> io::Result<libc::c_long> {
            if result < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(result)
        }

        fn put(file: &CStr, bytes: &[u8]) -> io::Result<()> {
            // SAFETY: `file` is NUL terminated and `bytes` is valid for its length.
            unsafe {
                let fd = libc::open(file.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                check(fd.into())?;
                let written = check(libc::write(fd, bytes.as_ptr().cast(), bytes.len()) as _);
                libc::close(fd);
                written.map(drop)
            }
        }

        let changed = || io::Error::from_raw_os_error(libc::ESTALE);
        // SAFETY: every path is NUL terminated and every buffer is passed with its length.
        unsafe {
            check(libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS).into())?;
            put(c"/proc/self/setgroups", b"deny")?;
            put(c"/proc/self/uid_map", &self.uid_map)?;
            put(c"/proc/self/gid_map", &self.gid_map)?;
            for folder in &self.folders {
                check(
                    libc::mount(
                        folder.as_ptr(),
                        folder.as_ptr(),
                        std::ptr::null(),
                        libc::MS_BIND | libc::MS_REC,
                        std::ptr::null(),
                    )
                    .into(),
                )?;
            }
            for (link, written) in &self.links {
                let fd = check(libc::syscall(
                    libc::SYS_open_tree,
                    libc::AT_FDCWD,
                    link.as_ptr(),
                    OPEN_TREE_CLONE
                        | libc::O_CLOEXEC as libc::c_uint
                        | libc::AT_SYMLINK_NOFOLLOW as libc::c_uint,
                ))? as libc::c_int;
                let mut said = [0u8; libc::PATH_MAX as usize];
                let length =
                    libc::readlinkat(fd, c"".as_ptr(), said.as_mut_ptr().cast(), said.len());
                if usize::try_from(length)
                    .ok()
                    .and_then(|length| said.get(..length))
                    != Some(written.as_slice())
                {
                    return Err(changed());
                }
                // `struct mount_attr`: set, clear, propagation and user namespace.
                let attributes: [u64; 4] = [ATTRIBUTES, 0, 0, 0];
                check(libc::syscall(
                    libc::SYS_mount_setattr,
                    fd,
                    c"".as_ptr(),
                    libc::AT_EMPTY_PATH,
                    attributes.as_ptr(),
                    size_of_val(&attributes),
                ))?;
                check(libc::syscall(
                    libc::SYS_move_mount,
                    fd,
                    c"".as_ptr(),
                    libc::AT_FDCWD,
                    link.as_ptr(),
                    MOVE_MOUNT_F_EMPTY_PATH,
                ))?;
                libc::close(fd);
            }
            for (target, (device, inode)) in &self.targets {
                let mut now: libc::stat = std::mem::zeroed();
                check(libc::lstat(target.as_ptr(), &mut now).into())?;
                if (now.st_dev as u64, now.st_ino as u64) != (*device, *inode) {
                    return Err(changed());
                }
            }
        }
        Ok(())
    }
}

/// The options that bind each target of `linked` read-only, by the descriptor it was checked
/// with ([`Pins`] keeps them open in the child).
fn bind(linked: &[super::links::Linked], cmd: &mut Command) {
    use std::os::fd::AsRawFd;

    for found in linked {
        cmd.arg("--ro-bind-fd")
            .arg(found.file.as_raw_fd().to_string())
            .arg(&found.target);
    }
}

/// Run a command with `linked` pinned, to learn whether this system allows it.
pub(super) fn probe(linked: &[super::links::Linked]) -> Result<()> {
    let Some(first) = linked.first() else {
        return Ok(());
    };
    let why = |problem: String| super::links::refusal(&first.path, first.kind, &problem);
    if find_bwrap().is_none() {
        return Err(why(" and there is no bubblewrap to protect it".into()));
    }
    let mut cmd = std::process::Command::new("/bin/true");
    Pins::new(linked)?.attach(&mut cmd);
    match cmd.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(why(format!(" that could not be protected ({status})"))),
        Err(error) => Err(why(format!(
            " that could not be protected (unprivileged user namespaces and Linux 5.12 are \
             needed: {error})"
        ))),
    }
}

/// Mounts a copy without secrets over each of the user's git config files that shows in the
/// sandbox, after every other mount, so none uncovers the file. One inside a writable `workspace`
/// stays as it is. Every command run with `mounts` needs the copies attached.
fn clean_git_config(
    mounts: &mut Command,
    home: &Path,
    workspace: &Path,
    cover: Cover,
) -> Result<Copies> {
    let kept = git_config::writable(mounts.get_args(), workspace);
    let files = git_config::to_cover(home, kept.as_deref(), cover, |path| {
        git_config::shows(mounts.get_args(), path)
    });
    Copies::mount(mounts, &files)
}

/// As [`clean_git_config`] for a role whose git uses the user's config: what git needs to reach a
/// server is added by the gate, which runs while a copy of the returned descriptor is open. Also
/// returns whether the gate serves URLs, which it doesn't without `urls`.
fn gate_git_config(
    mounts: &mut Command,
    home: &Path,
    workspace: &Path,
    push: bool,
    urls: bool,
) -> Result<(Copies, Option<Arc<std::os::fd::OwnedFd>>, bool)> {
    let kept = git_config::writable(mounts.get_args(), workspace);
    let gated = git_config::to_gate(home, workspace, kept.as_deref(), push, urls, |path| {
        git_config::shows(mounts.get_args(), path)
    });
    let copies = Copies::mount(mounts, &gated.files)?;
    let alive: Option<std::os::fd::OwnedFd> = gated.alive.map(Into::into);
    Ok((copies, alive.map(Arc::new), gated.urls))
}

/// Cargo's `net.git-fetch-with-cli`. Its built-in libgit2 follows the gate's rewrites but doesn't
/// send the gate's login, so it can't fetch from a host the gate serves; git can.
const CARGO_GIT_CLI: &str = "CARGO_NET_GIT_FETCH_WITH_CLI";

/// The value set on `cmd` itself for the variable `name`.
fn set_value<'a>(cmd: &'a Command, name: &str) -> Option<&'a OsStr> {
    cmd.get_envs()
        .find(|(key, _)| *key == OsStr::new(name))
        .and_then(|(_, value)| value)
}

/// Whether the user left cargo free to fetch with git: `set` is [`CARGO_GIT_CLI`], which counts
/// before the config files cargo reads above `workspace` and in `home`. If not, the gate must
/// serve no URL. A file inside `workspace` doesn't count: an agent could write one to see the
/// secret, and the variable set in the sandbox overrides it.
fn cargo_may_use_git(set: Option<&OsStr>, home: &Path, workspace: &Path) -> bool {
    if let Some(value) = set {
        return value == OsStr::new("true");
    }
    let inside = canonical_or_self(workspace);
    let in_file = |path: PathBuf| -> Option<bool> {
        // By its real path, so a link doesn't lead back in.
        let path = canonical_or_self(path);
        if path.starts_with(&inside) {
            return None;
        }
        // Reading a pipe could hang.
        fs::metadata(&path).ok().filter(fs::Metadata::is_file)?;
        let config: toml::Table = toml::from_str(&fs::read_to_string(&path).ok()?).ok()?;
        config.get("net")?.get("git-fetch-with-cli")?.as_bool()
    };
    workspace
        .ancestors()
        .chain([home])
        .flat_map(|dir| [dir.join(".cargo/config"), dir.join(".cargo/config.toml")])
        .find_map(in_file)
        .unwrap_or(true)
}

/// Makes cargo fetch with git in the sandbox `cmd` starts, unless the agent's command says.
fn use_git_in_cargo(cmd: &mut Command) {
    if set_value(cmd, CARGO_GIT_CLI).is_none() {
        cmd.env(CARGO_GIT_CLI, "true");
    }
}

/// Adds `option` with a file that only `cmd`'s child can read: what is written to the returned
/// pipe end. Drop `cmd` once it is spawned.
pub(super) fn piped_option(cmd: &mut Command, option: &str) -> io::Result<io::PipeWriter> {
    use std::os::fd::{AsRawFd, OwnedFd};

    let (reader, writer) = io::pipe()?;
    let reader = Arc::new(OwnedFd::from(reader));
    cmd.arg(option)
        .arg(format!("/dev/fd/{}", reader.as_raw_fd()));
    roomia_platform::process::close_extra_fds_on_exec(cmd);
    super::keyring::keep_in_child(cmd, reader);
    Ok(writer)
}

/// Private configuration files in memory have no path an agent could write and are gone
/// with the last process that holds them, however it ends.
#[derive(Default)]
struct Copies(Vec<Arc<fs::File>>);

impl Copies {
    /// Mounts a cleaned copy over each of `files`, read-only. Every command started with these
    /// mounts needs [`Copies::attach`].
    fn mount(mounts: &mut Command, files: &[git_config::Found]) -> Result<Self> {
        let mut copies = Self::default();
        for file in files {
            copies.add(mounts, &file.path, &file.text)?;
        }
        Ok(copies)
    }

    fn add(&mut self, mounts: &mut Command, path: &Path, data: &[u8]) -> Result<()> {
        use nix::sys::memfd::{MFdFlags, memfd_create};
        use std::{io::Write, os::fd::AsRawFd};
        let mut copy = fs::File::from(memfd_create(c"sandbox-config", MFdFlags::MFD_CLOEXEC)?);
        copy.write_all(data)?;
        mounts
            .arg("--ro-bind-data")
            .arg(copy.as_raw_fd().to_string())
            .arg(path);
        self.0.push(Arc::new(copy));
        Ok(())
    }

    /// Hands the copies to `cmd`'s child, after roomia's own descriptor cleanup. bwrap reads a
    /// descriptor to its end, so each child opens the file again, at its start.
    fn attach(&self, cmd: &mut Command) {
        use std::os::{fd::AsRawFd, unix::process::CommandExt};

        for copy in &self.0 {
            let copy = Arc::clone(copy);
            let path = CString::new(format!("/proc/self/fd/{}", copy.as_raw_fd()))
                .expect("a number holds no NUL");
            // SAFETY: only open and dup2 run after fork, on a descriptor the closure keeps open
            // and a string made before.
            unsafe {
                cmd.pre_exec(move || {
                    let own = libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
                    if own == -1 || libc::dup2(own, copy.as_raw_fd()) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
    }
}

/// The files to mask among the session bus `sockets`: a private /run hides those in it, and a
/// read-only bind does not stop a connection to the others.
fn bus_masks(sockets: Vec<PathBuf>) -> std::collections::BTreeMap<PathBuf, bool> {
    sockets
        .into_iter()
        .filter(|socket| !socket.starts_with(RUN) && !socket.starts_with(VAR_RUN))
        .map(|socket| (socket, false))
        .collect()
}

/// Probe with identical mounts before handing bwrap any worker arguments. A sandbox that doesn't
/// start with the keyring (a bwrap without `--ro-bind-fd`) is probed again without it: the
/// keyring may cost the CLI its login, never the sandbox. Returns the mounts that work, and the
/// proxy when they hold it.
fn probe_mounts(
    mounts: Command,
    keyring: Option<Proxy>,
    mut probe: impl FnMut(Command) -> Result<()>,
) -> Result<(Command, Option<Proxy>)> {
    let mut run = |mounts: &Command, keyring: Option<&Proxy>| {
        let mut cmd = Command::new(BWRAP);
        cmd.args(mounts.get_args()).args(["--", "/bin/true"]);
        roomia_platform::process::close_extra_fds_on_exec(&mut cmd);
        if let Some(proxy) = keyring {
            proxy.attach(&mut cmd);
        }
        probe(cmd)
    };
    let mut keyring_error = None;
    if let Some(proxy) = keyring {
        let mut with_keyring = copy_mounts(&mounts);
        proxy.mount(&mut with_keyring);
        match run(&with_keyring, Some(&proxy)) {
            Ok(()) => return Ok((with_keyring, Some(proxy))),
            Err(error) => keyring_error = Some(error),
        }
    }
    run(&mounts, None)?;
    if let Some(error) = keyring_error {
        eprintln!(
            "roomia: the sandbox failed with the keyring, running it without the keyring: {error:#}"
        );
    }
    Ok((mounts, None))
}

/// A new bwrap command with the options and environment of `mounts`.
fn copy_mounts(mounts: &Command) -> Command {
    let mut wrapper = Command::new(BWRAP);
    wrapper.args(mounts.get_args()).envs(
        mounts
            .get_envs()
            .filter_map(|(key, value)| value.map(|value| (key, value))),
    );
    wrapper
}

pub(super) fn prepare_test_sandbox(
    checkout: &Path,
    home: HomeMounts<'_>,
) -> Result<impl Fn(Command) -> Command + use<>> {
    let (home_dir, home_mode) = (home.home, home.mode);
    let mut mounts = test_sandbox_command(checkout, home)?;
    // Its private network stops only abstract sockets, not one with a path.
    mount_hidden(&mut mounts, &bus_masks(super::keyring::bus_sockets()));
    let copies = match home_mode {
        SandboxHome::Real => Copies::default(),
        _ => clean_git_config(&mut mounts, home_dir, checkout, Cover::Always)?,
    };
    program_folders::ensure_stay_read_only(Path::new(BWRAP), mounts.get_args())?;
    let sandbox = move |cmd| {
        let mut cmd = wrap_test(&mounts, cmd);
        copies.attach(&mut cmd);
        cmd
    };
    let mut probe = Command::new("/bin/true");
    probe.current_dir(checkout);
    probe_sandbox(sandbox(probe))?;
    Ok(sandbox)
}

const APPARMOR_USERNS: &str = "/proc/sys/kernel/apparmor_restrict_unprivileged_userns";

fn probe_sandbox(probe: Command) -> Result<()> {
    crate::adapter::spawn(probe, Duration::from_secs(5), |_| Ok(()))
        .and_then(|output| output.ensure_success("bubblewrap"))
        .map_err(
            |err| match apparmor_hint(fs::read_to_string(APPARMOR_USERNS).ok().as_deref()) {
                Some(hint) => anyhow::anyhow!("{err:#}\n{hint}"),
                None => err,
            },
        )
}

/// A hint for a failed bubblewrap probe, given the content of the AppArmor sysctl file (`None`
/// when the file does not exist). Ubuntu 24.04 sets it to 1, which blocks bubblewrap's user
/// namespaces.
fn apparmor_hint(content: Option<&str>) -> Option<&'static str> {
    (content?.trim() == "1").then_some(
        "AppArmor restricts unprivileged user namespaces, which bubblewrap needs. Fix: \
         `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0` (see INSTALL.md).",
    )
}

pub(super) fn test_sandbox_command(checkout: &Path, home: HomeMounts<'_>) -> Result<Command> {
    valid_mount(checkout)?;
    let mut wrapper = sandbox_root(false, false, BuildScratch::Disk);
    wrapper.arg("--unshare-net");
    let private = if home.mode == SandboxHome::Private {
        let home = roomia_platform::fs::canonicalize(home.home)?;
        valid_mount(&home)?;
        ensure!(
            !home.starts_with(checkout),
            "private home cannot be inside the integration checkout"
        );
        wrapper
            .args(["--perms", "0700", "--tmpfs"])
            .arg(&home)
            .env("HOME", &home);
        Some(home)
    } else {
        None
    };
    wrapper.arg("--bind").arg(checkout).arg(checkout);
    mount_test_fixture_cache(&mut wrapper, &home, &[checkout]);
    if home.mode != SandboxHome::Real {
        let hidden = hidden_paths(home, &[checkout], &[], None)?;
        let masks: Vec<_> = hidden
            .iter()
            .filter(|(path, _)| needs_mask(private.as_deref(), &wrapper, path))
            .collect();
        mount_hidden(&mut wrapper, masks);
    }
    Ok(wrapper)
}

/// Whether the role or test sandbox has to mount `mask`. The empty private HOME already hides
/// what is in it, and a mount there would recreate the host path, so there only a mask that a
/// bind shows again, whole or in part, is needed.
fn needs_mask(private: Option<&Path>, mounts: &Command, mask: &Path) -> bool {
    private.is_none_or(|home| {
        !mask.starts_with(home)
            || git_config::shows(mounts.get_args(), mask)
            || program_folders::mount_rules(mounts.get_args())
                .iter()
                .any(|(rule, target)| *rule != "hidden" && target.starts_with(mask))
    })
}

fn wrap_test(mounts: &Command, cmd: Command) -> Command {
    let mut wrapper = copy_mounts(mounts);
    if let Some(dir) = cmd.get_current_dir() {
        wrapper.arg("--chdir").arg(dir).env("PWD", dir);
    }
    wrap(wrapper, cmd)
}

pub(crate) fn sandbox_command(
    room: &Path,
    workspace: &Path,
    policy: SandboxPolicy<'_>,
    home: HomeMounts<'_>,
    writable_dirs: &[PathBuf],
) -> Result<Command> {
    let isolated = policy
        .role
        .and_then(|role| role.protection.isolated.as_ref());
    let native_workspace = native_workspace(policy);
    let scratch = BuildScratch::load(home.home);
    let mut wrapper = sandbox_root(policy.native, native_workspace, scratch);
    let dirs = [room, workspace]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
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
    if policy.role.is_some_and(|role| !role.capabilities.network) {
        wrapper.arg("--unshare-net");
    }
    if scratch != BuildScratch::Disk {
        export_build_env(
            &mut wrapper,
            scratch_dir(policy.native, native_workspace),
            workspace,
        );
    }
    let private = if home.mode == SandboxHome::Private {
        let canonical = roomia_platform::fs::canonicalize(home.home)?;
        valid_mount(&canonical)?;
        anyhow::ensure!(
            !dirs.contains(canonical.as_path()),
            "private home cannot also be the room or workspace"
        );
        Some(canonical)
    } else {
        None
    };
    if let Some(home) = &private {
        // Mount a parent workspace first so it cannot uncover HOME afterward.
        for &dir in dirs.iter().filter(|dir| home.starts_with(dir)) {
            valid_mount(dir)?;
            wrapper.arg(mount(dir)).arg(dir).arg(dir);
        }
        wrapper
            .args(["--perms", "0700", "--tmpfs"])
            .arg(home)
            .env("HOME", home);
    }
    if isolated.is_some() {
        mount_test_fixture_cache(&mut wrapper, &home, &[room, workspace]);
    }

    if isolated.is_some() {
        let state = crate::state::base()?;
        valid_mount(&state)?;
        wrapper.arg("--ro-bind").arg(&state).arg(&state);
    }
    for dir in dirs {
        if private.as_ref().is_some_and(|home| home.starts_with(dir)) {
            continue;
        }
        valid_mount(dir)?;
        wrapper.arg(mount(dir)).arg(dir).arg(dir);
    }
    let role_config = if policy.role.is_some() {
        let mut paths = vec![home.home.join(".config/roomia")];
        paths.extend(crate::quota::config_root());
        let mut config = std::collections::BTreeSet::new();
        let mut budgets = std::collections::BTreeSet::new();
        for path in paths {
            if !private.as_ref().is_some_and(|home| path.starts_with(home)) {
                fs::create_dir_all(&path)?;
            }
            let Ok(root) = roomia_platform::fs::canonicalize(&path) else {
                continue;
            };
            if private.as_ref().is_some_and(|home| root.starts_with(home)) {
                continue;
            }
            valid_mount(&root)?;
            ensure!(
                writable_dirs.iter().all(|dir| !root.starts_with(dir)),
                "provider state overlaps Roomia configuration: {}",
                root.display()
            );
            for name in ["budgets.toml", "budgets"] {
                match roomia_platform::fs::canonicalize(root.join(name)) {
                    Ok(path) => {
                        budgets.insert(path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            config.insert(root);
        }
        for path in config {
            wrapper.arg("--ro-bind").arg(&path).arg(&path);
        }
        budgets
    } else {
        Default::default()
    };
    if let Some(isolated) = isolated {
        // A room bind at the checkout root can hide earlier mounts beneath it.
        for dir in [
            &isolated.shared_git,
            &isolated.shared_objects,
            &isolated.common_git,
        ] {
            valid_mount(dir)?;
            wrapper.arg("--ro-bind").arg(dir).arg(dir);
        }
        if policy
            .role
            .is_some_and(|role| role.capabilities.can.contains(&Action::Commit))
        {
            for dir in &isolated.writable_git {
                valid_mount(dir)?;
                wrapper.arg("--bind").arg(dir).arg(dir);
            }
            valid_mount(&isolated.objects_info)?;
            wrapper
                .arg("--ro-bind")
                .arg(&isolated.objects_info)
                .arg(&isolated.objects_info);
        }
    }
    // Finding (#248): `hidden_paths` excludes paths at or under `writable_dirs` on purpose, and
    // a mask on an ancestor of a provider `writable_dir` (such as `~/.gemini` or
    // `~/.config/roomia/accounts`) must run before `--bind` so only that deliberate exception is
    // bound inside the empty tmpfs. Later non-provider `--bind` mounts (`active_draft` and
    // `EditScope::Deliverables` `delivery_dirs`) and `--ro-bind` mounts would re-expose earlier
    // masks beneath them, so masks that do not contain a `writable_dir` are emitted last.
    let mut hidden = std::collections::BTreeMap::new();
    let canonical_writable: Vec<_> = if home.mode != SandboxHome::Real {
        writable_dirs.iter().map(canonical_or_self).collect()
    } else {
        Vec::new()
    };
    let contains_writable =
        |mask: &Path| canonical_writable.iter().any(|dir| dir.starts_with(mask));
    if home.mode != SandboxHome::Real {
        hidden = hidden_paths(home, &[room, workspace], writable_dirs, policy.cli)?;
        let masks: Vec<_> = hidden
            .iter()
            .filter(|(path, _)| {
                contains_writable(path) && needs_mask(private.as_deref(), &wrapper, path)
            })
            .collect();
        mount_hidden(&mut wrapper, masks);
    }
    for dir in writable_dirs {
        valid_mount(dir)?;
        if policy.role.is_some() {
            let state = crate::state::base()?;
            anyhow::ensure!(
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
        wrapper.arg("--bind").arg(dir).arg(dir);
    }
    if let Some(role) = policy.role {
        if let Some(draft) = crate::vault::active_draft(room, role)
            && let Some(dir) = draft.parent()
        {
            valid_mount(dir)?;
            wrapper.arg("--bind").arg(dir).arg(dir);
        }
        if role.capabilities.scope() == EditScope::Deliverables {
            for path in role.protection.delivery_dirs() {
                if !path.try_exists()? {
                    fs::create_dir(&path)?;
                }
                anyhow::ensure!(
                    fs::symlink_metadata(&path)?.is_dir(),
                    "deliverables must be a real directory"
                );
                wrapper.arg("--bind").arg(&path).arg(&path);
            }
        }
        for path in role.protection.mounts(
            role.capabilities.can.contains(&Action::Commit),
            role.capabilities.scope() == EditScope::Workspace,
        )? {
            valid_mount(&path)?;
            let canonical_path = canonical_or_self(&path);
            if !hidden.keys().any(|mask| canonical_path.starts_with(mask)) {
                wrapper.arg("--ro-bind").arg(&path).arg(&path);
            }
        }
    }
    if let Some(path) = policy.hooks {
        valid_mount(path)?;
        if isolated.is_none() {
            let state = crate::state::base()?;
            valid_mount(&state)?;
            let canonical_state = canonical_or_self(&state);
            if !hidden.keys().any(|mask| canonical_state.starts_with(mask)) {
                wrapper.arg("--ro-bind").arg(&state).arg(&state);
            }
        }
        wrapper.arg("--ro-bind").arg(path).arg(path);
    }
    for path in role_config {
        valid_mount(&path)?;
        if !hidden.keys().any(|mask| path.starts_with(mask))
            && !private.as_ref().is_some_and(|home| path.starts_with(home))
        {
            // Also protect a symlink target or a file beneath a later writable mount.
            wrapper.arg("--ro-bind").arg(&path).arg(&path);
        }
    }
    wrapper
        .arg("--ro-bind")
        .arg(policy.routing)
        .arg(policy.routing);
    let masks: Vec<_> = hidden
        .iter()
        .filter(|(path, _)| {
            !contains_writable(path) && needs_mask(private.as_deref(), &wrapper, path)
        })
        .collect();
    mount_hidden(&mut wrapper, masks);
    wrapper.arg("--chdir").arg(workspace).env("PWD", workspace);
    Ok(wrapper)
}

// OAuth endpoints in Claude Code 2.1.358 (/v1/oauth/token) and codex-cli
// 0.180.0 (/oauth/token, production and staging). Recheck on CLI upgrades.
pub(crate) const CLAUDE_TOKEN_HOSTS: &[&str] = &["platform.claude.com"];
pub(crate) const CODEX_TOKEN_HOSTS: &[&str] = &["auth.openai.com", "auth.api.openai.org"];

/// A refresh can invalidate the user's login before a read-only CLI fails
/// to save the replacement. Resolve token hosts locally in both families.
/// Call after descriptor cleanup and environment setup, once per command.
pub(crate) fn block_login_refresh(cmd: &mut Command, hosts: &[&str]) -> Result<()> {
    let mut entries = String::from("127.0.0.1 localhost\n::1 localhost\n");
    for host in hosts {
        entries.push_str(&format!("127.0.0.2 {host}\n::1 {host}\n"));
    }
    let mut copies = Copies::default();
    // bwrap cannot mount on a symlink, and Fedora's nsswitch.conf is one.
    let hosts_file = canonical_or_self(Path::new("/etc/hosts"));
    let nsswitch = canonical_or_self(Path::new("/etc/nsswitch.conf"));
    copies.add(cmd, &hosts_file, entries.as_bytes())?;
    copies.add(cmd, &nsswitch, b"hosts: files dns\n")?;
    copies.attach(cmd);
    // Reviews otherwise inherit proxies, which can resolve names remotely.
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
    ] {
        cmd.env_remove(key);
    }
    Ok(())
}

const REVIEW_HOME: &str = "/tmp/roomia-home";
const REVIEW_READY: &[u8] = b"{\"roomia_codex_ready\":true}\n";

/// The only code running before the supervisor pins and seeds the private HOME.
/// Pass the entire provider command as positional arguments, never as shell text.
const REVIEW_START: &str = r#"
printf '%s\n' '{"roomia_codex_ready":true}'
while [ ! -f "$HOME/.ready" ]; do /bin/sleep 0.01 || exit 1; done
exec "$@"
"#;

pub(crate) fn codex_review(
    cmd: Command,
    room: &Path,
    workspace: &Path,
    role: &crate::roles::Resolved,
    hooks: &Path,
    home: HomeMounts<'_>,
    account: &Path,
) -> Result<Command> {
    let path = std::env::var_os("PATH").context("missing PATH for Codex")?;
    let binary = std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| roomia_platform::fs::program_in(&dir, cmd.get_program()))
        .context("codex is not installed on an absolute PATH")?;
    let binary = roomia_platform::fs::canonicalize(binary)?;
    let home_dir = home.home;
    let mut wrapper = codex_review_mounts(room, workspace, role, hooks, home, account, &binary)?;
    let copies = clean_git_config(&mut wrapper, home_dir, workspace, Cover::Always)?;
    // Keep the launcher as bwrap's direct child for the supervisor's /proc lookup.
    wrapper.arg("--as-pid-1");
    program_folders::ensure_stay_read_only(Path::new(BWRAP), wrapper.get_args())?;
    let mut probe = Command::new(BWRAP);
    probe.args(wrapper.get_args()).args(["--", "/bin/true"]);
    roomia_platform::process::close_extra_fds_on_exec(&mut probe);
    copies.attach(&mut probe);
    probe_sandbox(probe)?;

    roomia_platform::process::close_extra_fds_on_exec(&mut wrapper);
    copies.attach(&mut wrapper);
    copy_env(&mut wrapper, &cmd);
    if let Some(name) = codex_login_file(&wrapper, &copies, &binary, account)? {
        bind_codex_login(&mut wrapper, account, &name)?;
        block_login_refresh(&mut wrapper, CODEX_TOKEN_HOSTS)?;
    }
    bind_codex_config(&mut wrapper, account, &[room, workspace])?;
    wrapper
        .arg("--chdir")
        .arg(workspace)
        .env("PWD", workspace)
        .args(["--", "/bin/sh", "-c", REVIEW_START, "sh"])
        .arg(binary)
        .args(cmd.get_args());
    Ok(wrapper)
}

/// Make a child output pipe readable without waiting past a session deadline.
pub(crate) fn set_nonblocking(pipe: &impl std::os::fd::AsFd) -> Result<()> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    fcntl(pipe, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
    Ok(())
}

/// With --unshare-pid --as-pid-1, bubblewrap's only child is the namespace init.
pub(crate) fn sandbox_init(pid: u32) -> Result<u32> {
    let children = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))?;
    Ok(children.trim().parse()?)
}

/// The namespace init is still our fixed launcher, blocked until we create .ready.
pub(crate) fn review_home(pid: u32, line: &[u8]) -> Result<fs::File> {
    use std::os::unix::fs::MetadataExt;
    ensure!(line == REVIEW_READY, "unexpected Codex sandbox startup");
    let child = sandbox_init(pid).context("locating Codex sandbox")?;
    let root = PathBuf::from(format!("/proc/{child}/root"));
    let home =
        roomia_platform::fs::open_dir_nofollow(&root.join(REVIEW_HOME.trim_start_matches('/')))?;
    ensure!(
        home.metadata()?.dev() != fs::metadata(root.join("tmp"))?.dev(),
        "missing private Codex HOME"
    );
    Ok(home)
}

/// Discover the CLI's file-backed login without reading any account files.
/// Only empty placeholders exist in the offline status probe. Watch that
/// private directory, so activity from other calls cannot select a file.
fn codex_login_file(
    wrapper: &Command,
    copies: &Copies,
    binary: &Path,
    account: &Path,
) -> Result<Option<std::ffi::OsString>> {
    use crate::adapter::{ProcessLimits, spawn_checked_observed};
    use std::{cell::Cell, os::fd::AsRawFd};

    if !account.try_exists()? {
        return Ok(None);
    }
    let Some(files) = LoginProbe::new(account, "Codex", |_| true)? else {
        return Ok(None);
    };
    let mut probe = Command::new(BWRAP);
    roomia_platform::process::close_extra_fds_on_exec(&mut probe);
    copies.attach(&mut probe);
    probe
        .env_clear()
        .args(wrapper.get_args())
        .args([
            "--unshare-net",
            "--chdir",
            REVIEW_HOME,
            "--",
            "/bin/sh",
            "-c",
            REVIEW_START,
            "sh",
        ])
        .arg(binary)
        .args(["login", "status"]);
    let pid = Cell::new(0);
    let mut started = false;
    let output = spawn_checked_observed(
        probe,
        ProcessLimits::from(Duration::from_secs(5)).silent(),
        |child| pid.set(child),
        |line| {
            if !started {
                let home = review_home(pid.get(), line)?;
                let root = PathBuf::from(format!("/proc/self/fd/{}", home.as_raw_fd()));
                let dir = root.join(".codex");
                files.watch(&dir)?;
                fs::File::create_new(root.join(".ready"))?;
                started = true;
            }
            Ok(())
        },
        || Ok(()),
    )?;
    // Empty placeholders normally cause the CLI to report a logged-out account.
    ensure!(
        started && matches!(output.status.code(), Some(0 | 1)),
        "Codex login probe unavailable"
    );
    files.selected()
}

/// The status command sees empty placeholders only. The real account directory
/// is never mounted, and concurrent logins cannot affect the inotify events.
pub(crate) struct LoginProbe {
    service: &'static str,
    candidates: std::collections::BTreeSet<std::ffi::OsString>,
    watch: nix::sys::inotify::Inotify,
}

impl LoginProbe {
    pub(crate) fn new(
        account: &Path,
        service: &'static str,
        include: impl Fn(&OsStr) -> bool,
    ) -> Result<Option<Self>> {
        use nix::sys::inotify::{InitFlags, Inotify};
        let mut candidates = std::collections::BTreeSet::new();
        for entry in fs::read_dir(account)? {
            let entry = entry?;
            if entry.path().extension() == Some(OsStr::new("json")) && include(&entry.file_name()) {
                candidates.insert(entry.file_name());
                ensure!(candidates.len() <= 128, "too many {service} account files");
            }
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        let watch = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK)?;
        Ok(Some(Self {
            service,
            candidates,
            watch,
        }))
    }

    pub(crate) fn watch(&self, dir: &Path) -> Result<()> {
        for name in &self.candidates {
            fs::File::create_new(dir.join(name))?;
        }
        self.watch
            .add_watch(dir, nix::sys::inotify::AddWatchFlags::IN_OPEN)?;
        Ok(())
    }

    pub(crate) fn selected(&self) -> Result<Option<std::ffi::OsString>> {
        use nix::{errno::Errno, sys::inotify::AddWatchFlags};
        use std::collections::BTreeSet;
        let Self {
            service,
            watch,
            candidates,
        } = self;
        let mut opened = BTreeSet::new();
        loop {
            match watch.read_events() {
                Ok(events) => {
                    for event in events {
                        ensure!(
                            !event.mask.contains(AddWatchFlags::IN_Q_OVERFLOW),
                            "{service} login probe overflow"
                        );
                        if let Some(name) = event.name
                            && candidates.contains(&name)
                        {
                            opened.insert(name);
                        }
                    }
                }
                Err(Errno::EAGAIN) => break,
                Err(Errno::EINTR) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        ensure!(opened.len() <= 1, "ambiguous {service} login probe");
        Ok(opened.pop_first())
    }
}

/// Pin the selected file without read access. bwrap consumes the path descriptor
/// while building the namespace, before either the launcher or Codex runs.
fn bind_codex_login(wrapper: &mut Command, account: &Path, name: &OsStr) -> Result<()> {
    bind_login(
        wrapper,
        account,
        name,
        &Path::new(REVIEW_HOME).join(".codex"),
    )
}

pub(crate) fn bind_login(
    wrapper: &mut Command,
    account: &Path,
    name: &OsStr,
    dest: &Path,
) -> Result<()> {
    bind_file(wrapper, account, name, dest, name)
}

/// [`bind_login`] for a file that shows as `shown` in `dest`.
fn bind_file(
    wrapper: &mut Command,
    account: &Path,
    name: &OsStr,
    dest: &Path,
    shown: &OsStr,
) -> Result<()> {
    use nix::fcntl::{OFlag, openat};
    use std::os::{
        fd::AsRawFd,
        unix::{fs::MetadataExt, process::CommandExt},
    };
    let dir = roomia_platform::fs::open_dir_nofollow(&roomia_platform::fs::canonicalize(account)?)?;
    let file = fs::File::from(openat(
        &dir,
        name,
        OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )?);
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.len() <= 1024 * 1024,
        "unsafe or oversized {} account file",
        if dest.ends_with(".codex") {
            "Codex"
        } else {
            "Claude"
        }
    );
    wrapper
        .arg("--ro-bind-fd")
        .arg(file.as_raw_fd().to_string())
        .arg(dest.join(shown));
    // SAFETY: only fcntl runs after fork. Keep the descriptor owned by the
    // command and clear CLOEXEC only in the bwrap child, after close_extra_fds.
    unsafe {
        wrapper.pre_exec(move || {
            if libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

/// The CLI's settings are pinned read-only the same way, when present, and never read or copied
/// by roomia: the file can hold the user's own keys. A hard-linked file is refused, and so is a
/// link into the account or a `writable` folder.
fn bind_codex_config(wrapper: &mut Command, account: &Path, writable: &[&Path]) -> Result<()> {
    let config = OsStr::new("config.toml");
    match roomia_platform::fs::canonicalize(account)
        .and_then(|dir| Ok((fs::symlink_metadata(dir.join(config))?, dir)))
    {
        Ok((meta, dir)) if meta.is_symlink() => {
            let Some(linked) = super::links::follow(&dir.join(config), super::links::Kind::File)?
            else {
                return Ok(());
            };
            let folders: Vec<_> = writable
                .iter()
                .copied()
                .chain([dir.as_path()])
                .map(canonical_or_self)
                .collect();
            super::links::ensure_protected(&linked, &folders, &[])?;
            let (parent, name) = linked
                .target
                .parent()
                .zip(linked.target.file_name())
                .context("invalid Codex config")?;
            let shown = Path::new(REVIEW_HOME).join(".codex");
            bind_file(wrapper, parent, name, &shown, config)
        }
        Ok(_) => bind_codex_login(wrapper, account, config),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// The host folders a Codex review gets empty ones for. `var_run` is [`VAR_RUN`].
fn review_scratch(var_run: &str) -> Vec<&str> {
    let mut dirs = vec!["/tmp", "/var/tmp", "/dev/shm", RUN];
    if is_own_folder(Path::new(var_run)) {
        dirs.push(var_run);
    }
    dirs
}

/// Deliberately separate from the writable role mounts. Even an account with its
/// own config_dir, or a room with sandbox = "off", gets no writable host bind.
fn codex_review_mounts(
    room: &Path,
    workspace: &Path,
    role: &crate::roles::Resolved,
    hooks: &Path,
    home: HomeMounts<'_>,
    account: &Path,
    binary: &Path,
) -> Result<Command> {
    ensure!(
        crate::adapters::Codex::private_review(role),
        "expected a read-only Codex role"
    );
    let real_home = roomia_platform::fs::canonicalize(home.home)?;
    valid_mount(&real_home)?;
    let account = match roomia_platform::fs::canonicalize(account) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let parent = account.parent().context("invalid Codex account")?;
            roomia_platform::fs::canonicalize(parent)?
                .join(account.file_name().context("invalid Codex account")?)
        }
        Err(e) => return Err(e.into()),
    };
    valid_mount(&account)?;
    ensure!(
        !overlaps(&account, &crate::state::base()?) && !real_home.starts_with(&account),
        "Codex account overlaps HOME or Roomia state"
    );
    for root in [
        Some(real_home.join(".config/roomia")),
        crate::quota::config_root(),
    ]
    .into_iter()
    .flatten()
    {
        let root = roomia_platform::fs::canonicalize(&root).unwrap_or(root);
        ensure!(
            !root.starts_with(&account),
            "Codex account contains Roomia configuration"
        );
    }
    let mut mounts = std::collections::BTreeSet::from([
        room.to_owned(),
        workspace.to_owned(),
        hooks.to_owned(),
        binary.to_owned(),
        room.join("routing.toml"),
    ]);
    let mut hidden = hidden_paths(home, &[room, workspace, hooks, binary], &[], None)?;
    // Masked below only where the review could see it, such as in the workspace.
    for (socket, directory) in bus_masks(super::keyring::bus_sockets()) {
        if !hidden.keys().any(|mask| socket.starts_with(mask)) {
            hidden.insert(socket, directory);
        }
    }
    // A hidden path needs no read-only bind. Keep checking account overlaps.
    for path in role.protection.mounts(false, false)? {
        if overlaps(&path, &account) || !hidden.keys().any(|mask| path.starts_with(mask)) {
            mounts.insert(path);
        }
    }
    if let Some(git) = &role.protection.isolated {
        ensure!(
            !overlaps(&account, &git.project),
            "Codex account overlaps project"
        );
        mounts.extend([
            git.shared_git.clone(),
            git.shared_objects.clone(),
            git.common_git.clone(),
        ]);
    }
    if account.try_exists()? {
        ensure!(account.is_dir(), "invalid Codex account folder");
        if !hidden.keys().any(|mask| account.starts_with(mask)) {
            hidden.retain(|mask, _| !mask.starts_with(&account));
            hidden.insert(account.clone(), true);
        }
    }

    let mut wrapper = Command::new(BWRAP);
    wrapper.args([
        "--unshare-user",
        "--unshare-pid",
        "--unshare-ipc",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
    ]);
    if !role.capabilities.network {
        wrapper.arg("--unshare-net");
    }
    let private = Path::new(REVIEW_HOME);
    let scratch = review_scratch(VAR_RUN);
    for &dir in &scratch {
        wrapper.args(["--perms", "0700", "--size", "67108864", "--tmpfs", dir]);
    }
    if let Ok(dns) = roomia_platform::fs::canonicalize("/etc/resolv.conf")
        && (dns.starts_with(RUN) || dns.starts_with(VAR_RUN))
    {
        mounts.insert(dns);
    }
    ensure!(
        !overlaps(&real_home, private)
            && !overlaps(&account, private)
            && !scratch
                .iter()
                .any(|dir| Path::new(dir).starts_with(&real_home)
                    || Path::new(dir).starts_with(&account)),
        "overlapping private HOME or scratch mount"
    );
    wrapper.args([
        "--perms",
        "0700",
        "--size",
        "134217728",
        "--tmpfs",
        REVIEW_HOME,
    ]);
    let mask_home = !scratch.iter().any(|dir| real_home.starts_with(dir));
    if mask_home {
        wrapper
            .args(["--perms", "0700", "--size", "1048576", "--tmpfs"])
            .arg(&real_home);
    }
    for dir in &mounts {
        valid_mount(dir)?;
        ensure!(
            roomia_platform::fs::canonicalize(dir)? == *dir
                && !overlaps(dir, private)
                && !real_home.starts_with(dir)
                && !overlaps(dir, &account)
                && !scratch.iter().any(|path| Path::new(path).starts_with(dir))
                && !hidden.keys().any(|mask| dir.starts_with(mask)),
            "overlapping or noncanonical Codex review mount: {}",
            dir.display()
        );
        wrapper.arg("--ro-bind").arg(dir).arg(dir);
    }
    if mask_home {
        wrapper.arg("--remount-ro").arg(&real_home);
    }
    // Mask secrets inside re-exposed trees last. Elsewhere the empty filesystems
    // already hide them, so do not recreate their host paths there.
    for (path, directory) in hidden {
        if (path.starts_with(&real_home) || scratch.iter().any(|dir| path.starts_with(dir)))
            && !mounts.iter().any(|dir| path.starts_with(dir))
        {
            continue;
        }
        if directory {
            wrapper
                .args(["--perms", "0700", "--size", "4096", "--tmpfs"])
                .arg(&path)
                .arg("--remount-ro")
                .arg(&path);
        } else {
            wrapper.args(["--ro-bind", "/dev/null"]).arg(&path);
        }
    }
    wrapper.args([
        "--setenv",
        "HOME",
        REVIEW_HOME,
        "--unsetenv",
        "DBUS_SESSION_BUS_ADDRESS",
    ]);
    for (key, folder) in [
        ("CODEX_HOME", ".codex"),
        ("XDG_CACHE_HOME", ".cache"),
        ("XDG_CONFIG_HOME", ".config"),
        ("XDG_DATA_HOME", ".local/share"),
        ("XDG_STATE_HOME", ".local/state"),
        ("XDG_RUNTIME_DIR", ".runtime"),
    ] {
        let dir = private.join(folder);
        wrapper
            .args(["--perms", "0700", "--dir"])
            .arg(&dir)
            .args(["--setenv", key])
            .arg(dir);
    }
    for key in ["TMPDIR", "TMP", "TEMP"] {
        wrapper.args(["--setenv", key, "/var/tmp"]);
    }
    wrapper.args(["--setenv", "PATH", "/usr/local/bin:/usr/bin:/bin"]);
    Ok(wrapper)
}

/// Where the sandbox keeps RAM build scratch: the private /var/tmp when the sandbox has one
/// (read-only root, native provider), else /tmp.
fn scratch_dir(native: bool, native_workspace: bool) -> &'static str {
    if native && !native_workspace {
        "/var/tmp/roomia-build"
    } else {
        "/tmp/roomia-build"
    }
}

/// `--size` for the next `--tmpfs`, only for the RAM build scratch.
fn size_tmpfs(wrapper: &mut Command, scratch: BuildScratch) {
    if let BuildScratch::Ram(mb) = scratch {
        wrapper
            .arg("--size")
            .arg(mb.saturating_mul(1024 * 1024).to_string());
    }
}

/// Export the build variables of the toolchains the checkout uses, under the RAM scratch
/// folder. With `disk` nothing is exported, so each tool keeps its own default.
fn export_build_env(wrapper: &mut Command, dir: &str, workspace: &Path) {
    for (var, sub) in super::build_vars(workspace) {
        wrapper.env(var, Path::new(dir).join(sub));
    }
}

/// A native provider editing the workspace in place keeps its own sandbox over a writable root.
fn native_workspace(policy: SandboxPolicy<'_>) -> bool {
    policy.native
        && policy.role.is_some_and(|role| {
            role.protection.isolated.is_none() && role.capabilities.scope() == EditScope::Workspace
        })
}

fn sandbox_root(native: bool, native_workspace: bool, scratch: BuildScratch) -> Command {
    let mut wrapper = Command::new(BWRAP);
    wrapper.arg("--unshare-user");
    if !native {
        wrapper.arg("--disable-userns");
    }
    wrapper.args([
        "--unshare-pid",
        "--unshare-ipc",
        "--die-with-parent",
        "--new-session",
    ]);
    if native_workspace {
        // Keep the provider's own workspace sandbox and login/session paths available.
        wrapper.args(["--bind", "/", "/", "--dev-bind", "/dev", "/dev"]);
    } else {
        wrapper.args(["--ro-bind", "/", "/", "--dev", "/dev"]);
    }
    wrapper.args(["--proc", "/proc"]);
    private_run(&mut wrapper);
    if !native {
        wrapper.args(["--perms", "0700"]);
        size_tmpfs(&mut wrapper, scratch);
        wrapper.args(["--tmpfs", "/tmp"]);
    } else if !native_workspace {
        // Codex's own bubblewrap treats /tmp as a writable root and creates /tmp/.git as a
        // protected mount point there. Under the read-only root that fails with
        // "Can't create file /tmp/.git: Read-only file system", so give it a private /tmp.
        wrapper.args(["--perms", "0700", "--tmpfs", "/tmp"]);
        wrapper.args(["--perms", "0700"]);
        size_tmpfs(&mut wrapper, scratch);
        wrapper
            .args(["--tmpfs", "/var/tmp"])
            .env("TMPDIR", "/var/tmp");
    } else if scratch != BuildScratch::Disk {
        // The root is the host's: give the build scratch its own capped RAM folder.
        wrapper.args(["--perms", "0700"]);
        size_tmpfs(&mut wrapper, scratch);
        wrapper
            .arg("--tmpfs")
            .arg(scratch_dir(native, native_workspace));
    }
    wrapper
}

/// Hide the host's /run: its sockets reach the session bus (and through it systemd, which runs
/// programs outside the sandbox), Docker and the rest of the desktop. Keep what programs only
/// read there: the files /etc links into it (resolv.conf) and NixOS's links and wrappers. The
/// agent gets an empty runtime folder of its own and no session bus.
fn private_run(wrapper: &mut Command) {
    wrapper.args(["--perms", "0700", "--tmpfs", "/run", "--dir", "/run/lock"]);
    for entry in fs::read_dir("/run").into_iter().flatten().flatten() {
        let path = entry.path();
        if let Ok(target) = fs::read_link(&path) {
            wrapper.arg("--symlink").arg(target).arg(&path);
        } else if path == Path::new("/run/wrappers") {
            wrapper.arg("--ro-bind").arg(&path).arg(&path);
        }
    }
    for path in run_files_in_etc() {
        wrapper.arg("--ro-bind").arg(&path).arg(&path);
    }
    hide_own_var_run(wrapper, Path::new(VAR_RUN));
    let runtime = super::keyring::runtime_dir();
    wrapper
        .args(["--perms", "0700", "--dir"])
        .arg(&runtime)
        .args(["--setenv", "XDG_RUNTIME_DIR"])
        .arg(&runtime)
        .args(["--unsetenv", "DBUS_SESSION_BUS_ADDRESS"]);
}

/// Hide `var_run` ([`VAR_RUN`]) too where the private /run does not already cover it.
fn hide_own_var_run(wrapper: &mut Command, var_run: &Path) {
    if is_own_folder(var_run) {
        wrapper.args(["--perms", "0700", "--tmpfs"]).arg(var_run);
    }
}

/// Whether `path` is a folder of its own (or another one mounted again) and not a link: a
/// /var/run linked to /run is hidden with it.
fn is_own_folder(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// The files in /run that links in /etc point to, such as resolv.conf.
fn run_files_in_etc() -> std::collections::BTreeSet<PathBuf> {
    fs::read_dir("/etc")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_symlink()))
        .filter_map(|entry| roomia_platform::fs::canonicalize(entry.path()).ok())
        .filter(|target| target.starts_with("/run") && target.is_file())
        .collect()
}

/// Keep fixture scratch space outside a checkout without opening the host cache for writes.
fn mount_test_fixture_cache(wrapper: &mut Command, home: &HomeMounts<'_>, checkouts: &[&Path]) {
    if home.mode == SandboxHome::Private {
        return;
    }
    let Ok(home) = roomia_platform::fs::canonicalize(home.home) else {
        return;
    };
    let cache = super::test_fixture_cache(&home);
    if cache.starts_with("/tmp")
        || cache.starts_with("/var/tmp")
        || valid_mount(&cache).is_err()
        || checkouts
            .iter()
            .any(|path| cache.starts_with(path) || path.starts_with(&cache))
    {
        return;
    }
    // A read-only root needs an existing mount point. Reject symlinks along the way.
    let mut dir = home.clone();
    for name in cache.strip_prefix(&home).expect("fixture cache is in HOME") {
        dir.push(name);
        if fs::create_dir(&dir).is_err()
            && !fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir())
        {
            return;
        }
    }
    wrapper.args(["--perms", "0700", "--tmpfs"]).arg(cache);
}

/// Whether the sandbox may bind `path` from the host. The runtime folders hold the raw session
/// bus, so binding one would undo the private /run, and the call must not run unsandboxed over
/// it either. The rest of /run stays allowed: desktops mount external disks in /run/media.
pub(super) fn valid_mount(path: &Path) -> Result<()> {
    valid_mask(path)?;
    let real = canonical_or_self(path);
    let is_runtime = |path: &Path| {
        [RUN, VAR_RUN]
            .into_iter()
            .map(Path::new)
            .any(|run| path == run || path.starts_with(run.join("user")))
    };
    if is_runtime(path) || is_runtime(&real) {
        return Err(super::Refused(format!(
            "the sandbox can't use {}: /run and /run/user hold the desktop's session bus, which \
             runs programs outside the sandbox; move the room, workspace or writable folder \
             somewhere else, such as your home folder (an external disk in /run/media is fine)",
            path.display()
        ))
        .into());
    }
    Ok(())
}

/// Whether the sandbox may hide `path` with an empty mount.
fn valid_mask(path: &Path) -> Result<()> {
    anyhow::ensure!(
        path.is_absolute()
            && path != Path::new("/")
            && path != Path::new("/tmp")
            && !path.starts_with("/dev")
            && !path.starts_with("/proc")
            && !path.starts_with("/sys"),
        "invalid sandbox mount: {}",
        path.display()
    );
    Ok(())
}

fn canonical_or_self(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    roomia_platform::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub(super) fn hidden_paths(
    home: HomeMounts<'_>,
    required: &[&Path],
    agent_dirs: &[PathBuf],
    cli: Option<&str>,
) -> Result<std::collections::BTreeMap<PathBuf, bool>> {
    let base = roomia_platform::fs::canonicalize(home.home)?;
    let required: Vec<_> = required.iter().map(canonical_or_self).collect();
    let agent_dirs: Vec<_> = agent_dirs.iter().map(canonical_or_self).collect();
    let mut paths = std::collections::BTreeMap::new();
    for path in super::SECRET_PATHS
        .iter()
        .map(|path| base.join(path))
        .chain(super::extra_secret_paths(cli))
        .chain(home.hide.iter().map(|path| {
            if let Ok(relative) = path.strip_prefix("~") {
                base.join(relative)
            } else {
                base.join(path)
            }
        }))
    {
        let resolved = match roomia_platform::fs::canonicalize(&path) {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if super::is_device(&resolved) {
            continue;
        }
        valid_mask(&resolved)?;
        if agent_dirs.iter().any(|dir| resolved.starts_with(dir)) {
            continue;
        }
        anyhow::ensure!(
            !required.iter().any(|dir| dir.starts_with(&resolved)),
            "sandbox hide path contains the room or workspace: {}; agents cannot work there, so \
             move the project out of that folder",
            resolved.display()
        );
        paths.insert(resolved.clone(), fs::metadata(resolved)?.is_dir());
    }
    // Mounting an ancestor also hides its children.
    let mut hidden = std::collections::BTreeMap::new();
    for (path, is_dir) in paths {
        if !hidden.keys().any(|parent| path.starts_with(parent)) {
            hidden.insert(path, is_dir);
        }
    }
    Ok(hidden)
}

fn mount_hidden<'a>(
    wrapper: &mut Command,
    hidden: impl IntoIterator<Item = (&'a PathBuf, &'a bool)>,
) {
    for (path, directory) in hidden {
        if *directory {
            wrapper.args(["--perms", "0700", "--tmpfs"]).arg(path);
        } else {
            wrapper.args(["--ro-bind", "/dev/null"]).arg(path);
        }
    }
}

fn copy_env(wrapper: &mut Command, cmd: &Command) {
    // bwrap would hand its whole environment to the agent; only what the agent's command sets
    // explicitly (see `Config::env_args`) and the base allow list go through.
    for (key, value) in cmd.get_envs() {
        match value {
            Some(value) => wrapper.env(key, value),
            None => wrapper.env_remove(key),
        };
    }
    // Last, so what was set on the command loses a proxy login too.
    crate::adapter::restrict_env(wrapper, &[], &[]);
}

fn wrap(mut wrapper: Command, cmd: Command) -> Command {
    roomia_platform::process::close_extra_fds_on_exec(&mut wrapper);
    copy_env(&mut wrapper, &cmd);
    wrapper
        .arg("--")
        .arg(cmd.get_program())
        .args(cmd.get_args());
    wrapper
}

pub fn worker_stop_requested() -> bool {
    roomia_platform::process::stop_requested()
}

#[cfg(test)]
pub(crate) fn set_worker_stop(stop: bool) {
    roomia_platform::process::set_stop_requested(stop);
}

pub fn install_worker_shutdown() -> Result<()> {
    Ok(roomia_platform::process::install_stop_flag()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::spawn;

    /// Whether this host can start the user-namespace mounts the link pins need. Some hosts
    /// (CI runners, restricted kernels) refuse them.
    fn userns_works() -> bool {
        use std::os::unix::process::CommandExt;

        let mut probe = Command::new("/bin/true");
        // SAFETY: only unshare runs after fork.
        unsafe {
            probe.pre_exec(|| match libc::unshare(libc::CLONE_NEWUSER) {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            });
        }
        probe.status().is_ok_and(|status| status.success())
    }

    #[test]
    fn reads_the_parent_and_resident_pages_of_proc_files() {
        assert_eq!(stat_parent("42 (bash) S 7 42 42 0 -1"), Some(7));
        assert_eq!(stat_parent("42 (a b) c) R 9 42"), Some(9));
        assert_eq!(stat_parent("garbage"), None);
        assert_eq!(statm_resident_pages("100 25 10 1 0 5 0\n"), Some(25));
        assert_eq!(statm_resident_pages("100"), None);
    }

    #[test]
    fn sums_a_process_and_its_descendants_only() {
        let procs = [(10, 1, 5), (11, 10, 7), (12, 11, 11), (13, 1, 100)];
        assert_eq!(tree_resident_pages(&procs, 10), Some(23));
        assert_eq!(tree_resident_pages(&procs, 12), Some(11));
        assert_eq!(tree_resident_pages(&procs, 99), None);
    }

    #[test]
    fn reads_the_resident_memory_of_this_process() {
        assert!(process_tree_rss_mb(std::process::id()).is_some_and(|mb| mb > 0));
    }

    #[test]
    fn a_failed_probe_hints_at_apparmor_only_when_the_sysctl_reads_one() {
        let hint = apparmor_hint(Some("1\n")).unwrap();
        assert!(hint.contains("sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0"));
        assert!(hint.contains("INSTALL.md"));
        assert_eq!(apparmor_hint(Some("0\n")), None);
        assert_eq!(apparmor_hint(Some("")), None);
        assert_eq!(apparmor_hint(None), None);
    }

    #[test]
    fn plugin_sandbox_isolates_network_home_and_plugin_writes() -> Result<()> {
        let Some(bwrap) = find_bwrap() else {
            eprintln!("skipping plugin sandbox probe: bwrap is missing");
            return Ok(());
        };
        let userns = Command::new(&bwrap)
            .env_clear()
            .args(["--unshare-user", "--ro-bind", "/", "/", "--", "/bin/true"])
            .output()?;
        if !userns.status.success() {
            let error = String::from_utf8_lossy(&userns.stderr);
            if (error.contains("namespace")
                || error.contains("uid map")
                || error.contains("gid map"))
                && [
                    "No permissions",
                    "Operation not permitted",
                    "Permission denied",
                    "Invalid argument",
                    "No space left on device",
                ]
                .iter()
                .any(|&reason| error.contains(reason))
            {
                eprintln!("skipping plugin sandbox probe: user namespaces are unavailable");
                return Ok(());
            }
            anyhow::bail!("bubblewrap user namespace probe failed: {error}");
        }

        let root = tempfile::tempdir()?;
        let plugin = root.path().join("plugin");
        let home = root.path().join("home");
        fs::create_dir(&plugin)?;
        fs::create_dir(&home)?;
        let marker = plugin.join("marker");
        fs::write(&marker, "plugin files are visible\n")?;
        let secret = home.join("secret");
        fs::write(&secret, "home files are hidden")?;

        let wrapper = plugin_sandbox_mounts(&bwrap, &plugin, Path::new("/bin/sh"))?;
        let mut probe = Command::new(PLUGIN_SANDBOX_HOST);
        probe
            .args([
                "-eu",
                "-c",
                r#"
                netns=$(/usr/bin/readlink /proc/self/ns/net)
                test "$netns" != "$1"
                while IFS=: read -r interface counters; do
                    if [ -n "$counters" ]; then
                        (set -- $interface; test "$#" -eq 1 && test "$1" = lo)
                    fi
                done </proc/net/dev
                test -z "${HOME+x}"
                test ! -e /home
                test ! -e "$2"
                IFS= read -r marker </plugin/marker
                test "$marker" = "plugin files are visible"
                if (printf changed >/plugin/marker) 2>/dev/null; then
                    exit 1
                fi
                "#,
                "plugin-sandbox-probe",
            ])
            .arg(fs::read_link("/proc/self/ns/net")?)
            .arg(roomia_platform::fs::canonicalize(&secret)?);
        let output = wrap(wrapper, probe).output()?;
        ensure!(
            output.status.success(),
            "plugin sandbox probe failed ({}): {:?}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read_to_string(marker)?, "plugin files are visible\n");
        Ok(())
    }

    #[test]
    fn isolated_native_sandbox_lets_codex_create_its_tmp_git_mount_point() -> Result<()> {
        use crate::{roles, room::Room, route::Settings, workspace::Worktree};

        let fixture = crate::sandbox_fixture_dir()?;
        let project = fixture.path().join("project");
        let room = Room::init(&project)?;
        for args in [
            &["init", "-q", "-b", "main"][..],
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "base",
            ],
        ] {
            let output = crate::test_git(room.path()).args(args).output()?;
            assert!(output.status.success(), "{:?}", output.stderr);
        }
        let worktree = Worktree::create(&room, "tmp-git")?;
        let settings = Settings::load(room.path())?;
        let policy = roles::Policy::load(&room)?;
        let mut role = settings.resolve_adapter_role(
            &room,
            &policy,
            "codex",
            "codex",
            Some("senior"),
            // Senior is above the built-in junior ceiling: the user approved it.
            true,
        )?;
        role.protection.use_worktree(&worktree);
        let wrapper = sandbox_command(
            room.path(),
            &worktree.path,
            SandboxPolicy {
                routing: &room.path().join("routing.toml"),
                role: Some(&role),
                hooks: None,
                native: true,
                keyring: false,
                cli: None,
            },
            HomeMounts {
                home: fixture.path(),
                mode: SandboxHome::Real,
                hide: &[],
            },
            &[],
        )?;
        // The job's checkout is the writable workspace and /tmp is not the shared host one.
        let args: Vec<_> = wrapper.get_args().collect();
        let checkout = worktree.path.as_os_str();
        assert!(
            args.windows(3)
                .any(|args| args == [std::ffi::OsStr::new("--bind"), checkout, checkout])
        );
        assert!(args.windows(2).any(|args| args == ["--tmpfs", "/tmp"]));

        if nested_bwrap_works(&wrapper, tmp_git_inner_bwrap) {
            // Codex's workspace-write mode runs its own bubblewrap with /tmp as a writable root
            // and mounts /dev/null on /tmp/.git. That needs a /tmp it may create files in.
            spawn(
                wrap(sandbox_outer(&wrapper), tmp_git_inner_bwrap()),
                Duration::from_secs(5),
                |_| Ok(()),
            )?
            .ensure_success("nested bubblewrap with /tmp/.git")?;
        }
        Ok(())
    }

    /// A fresh outer bwrap command carrying the room sandbox's mounts and environment, so a
    /// `wrapper` built by [`sandbox_command`] can be spawned more than once.
    fn sandbox_outer(wrapper: &Command) -> Command {
        let mut outer = Command::new(BWRAP);
        outer.args(wrapper.get_args()).envs(
            wrapper
                .get_envs()
                .filter_map(|(key, value)| value.map(|value| (key, value))),
        );
        outer
    }

    /// The tests below run the provider's own bubblewrap inside the room sandbox, which some
    /// hosts (CI runners, restricted kernels) refuse even though a single level works. Probe
    /// with the same nested invocation the test needs, inside the same wrapper; when it cannot
    /// run, the environment cannot support the provider's nested sandbox either.
    fn nested_bwrap_works(wrapper: &Command, inner: impl FnOnce() -> Command) -> bool {
        let works = spawn(
            wrap(sandbox_outer(wrapper), inner()),
            Duration::from_secs(5),
            |_| Ok(()),
        )
        .is_ok_and(|out| out.status.success());
        if !works {
            eprintln!("skipping nested bubblewrap checks: this host refuses nesting");
        }
        works
    }

    /// The last exact mount of `path` in the wrapper: `--bind` or `--ro-bind`.
    fn mount_of<'a>(wrapper: &'a Command, path: &Path) -> Option<&'a std::ffi::OsStr> {
        let args: Vec<_> = wrapper.get_args().collect();
        args.windows(3)
            .filter(|mount| {
                (mount[0] == "--bind" || mount[0] == "--ro-bind")
                    && mount[1] == path.as_os_str()
                    && mount[2] == path.as_os_str()
            })
            .map(|mount| mount[0])
            .next_back()
    }

    /// Codex's workspace-write mode runs its own bubblewrap with /tmp as a writable root and
    /// mounts /dev/null on /tmp/.git, which bwrap must first create there.
    fn tmp_git_inner_bwrap() -> Command {
        let mut inner = Command::new(BWRAP);
        inner.args([
            "--unshare-user",
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--bind",
            "/tmp",
            "/tmp",
            "--ro-bind",
            "/dev/null",
            "/tmp/.git",
            "--",
            "/bin/true",
        ]);
        inner
    }

    /// What Codex's workspace-write sandbox does with each writable root: bind it writable and
    /// mount over a protected name inside it, which bwrap must first create.
    fn codex_inner_bwrap(root: &Path) -> Command {
        let mut inner = Command::new(BWRAP);
        inner
            .args(["--unshare-user", "--ro-bind", "/", "/", "--dev", "/dev"])
            .arg("--bind")
            .arg(root)
            .arg(root)
            .args(["--ro-bind", "/dev/null"])
            .arg(root.join(".aws"))
            .args(["--", "/bin/true"]);
        inner
    }

    #[test]
    fn isolated_codex_gets_no_room_writable_root_the_sandbox_mounts_read_only() -> Result<()> {
        use crate::{
            adapter::{Config, SessionRun},
            adapters::Codex,
            roles,
            room::Room,
            route::Settings,
            workspace::Worktree,
        };

        let fixture = crate::sandbox_fixture_dir()?;
        let project = fixture.path().join("project");
        fs::create_dir(&project)?;
        fs::write(project.join(".gitignore"), "/.roomia/\n")?;
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", ".gitignore"],
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-q",
                "-m",
                "base",
            ],
        ] {
            let output = crate::test_git(&project).args(args).output()?;
            assert!(output.status.success(), "{:?}", output.stderr);
        }
        // A room inside the project with the project as its workspace, as `roomia init` makes.
        let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
        let room_dir = roomia_platform::fs::canonicalize(room.path())?;
        let settings = Settings::load(room.path())?;
        let policy = roles::Policy::load(&room)?;
        let mut role = settings.resolve_adapter_role(
            &room,
            &policy,
            "codex",
            "codex",
            Some("senior"),
            // Senior is above the built-in junior ceiling: the user approved it.
            true,
        )?;
        let codex = Codex(Config::default());
        let add_dirs = |cmd: &Command| -> Vec<PathBuf> {
            let args: Vec<_> = cmd.get_args().collect();
            args.windows(2)
                .filter(|pair| pair[0] == "--add-dir")
                .map(|pair| PathBuf::from(pair[1]))
                .collect()
        };
        let home = || HomeMounts {
            home: fixture.path(),
            mode: SandboxHome::Real,
            hide: &[],
        };

        // In the room checkout the role writes the room, so Codex may use it as a writable root.
        assert!(role.room_writable());
        let shared = codex.headless_cmd(&room, &SessionRun::default(), "echo ok", Some(&role));
        assert_eq!(
            add_dirs(&shared)
                .iter()
                .map(roomia_platform::fs::canonicalize)
                .collect::<std::io::Result<Vec<_>>>()?,
            std::slice::from_ref(&room_dir)
        );

        // In an isolated checkout the room is read-only, so Codex must not get it (#79).
        let worktree = Worktree::create(&room, "codex-room")?;
        role.protection.use_worktree(&worktree);
        assert!(!role.room_writable());
        let isolated = room.in_worktree(&worktree.path);
        let cmd = codex.headless_cmd(&isolated, &SessionRun::default(), "echo ok", Some(&role));
        assert!(add_dirs(&cmd).is_empty(), "{:?}", cmd.get_args());
        let wrapper = sandbox_command(
            &room_dir,
            &worktree.path,
            SandboxPolicy {
                routing: &room_dir.join("routing.toml"),
                role: Some(&role),
                hooks: None,
                native: true,
                keyring: false,
                cli: None,
            },
            home(),
            &[],
        )?;
        assert_eq!(mount_of(&wrapper, &room_dir), Some("--ro-bind".as_ref()));
        assert_eq!(mount_of(&wrapper, &worktree.path), Some("--bind".as_ref()));

        if nested_bwrap_works(&wrapper, || codex_inner_bwrap(&worktree.path)) {
            let outer = || sandbox_outer(&wrapper);
            // The failure the issue reports: a writable root on the read-only room.
            let error = spawn(
                wrap(outer(), codex_inner_bwrap(&room_dir)),
                Duration::from_secs(5),
                |_| Ok(()),
            )?
            .ensure_success("room as a Codex writable root")
            .expect_err("the room is read-only in an isolated checkout");
            assert!(
                format!("{error:#}").contains("Read-only file system"),
                "{error:#}"
            );
            // The checkout Codex does get stays usable.
            spawn(
                wrap(outer(), codex_inner_bwrap(&worktree.path)),
                Duration::from_secs(5),
                |_| Ok(()),
            )?
            .ensure_success("checkout as a Codex writable root")?;
        }
        Ok(())
    }

    #[test]
    fn checkout_root_room_keeps_the_private_git_mounts() -> Result<()> {
        use crate::{roles, room::Room, route::Settings, workspace::Worktree};

        let fixture = crate::sandbox_fixture_dir()?;
        let project = fixture.path().join("project");
        let room = Room::init(&project)?;
        for args in [
            &["init", "-q", "-b", "main"][..],
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "base",
            ],
        ] {
            let output = crate::test_git(room.path()).args(args).output()?;
            assert!(output.status.success(), "{:?}", output.stderr);
        }
        let worktree = Worktree::create(&room, "mounts")?;
        let settings = Settings::load(room.path())?;
        let policy = roles::Policy::load(&room)?;
        let mut role = settings.resolve_adapter_role(
            &room,
            &policy,
            "codex",
            "codex",
            Some("senior"),
            // Senior is above the built-in junior ceiling: the user approved it.
            true,
        )?;
        role.protection.use_worktree(&worktree);
        let sandboxed = |role: &roles::Resolved| {
            sandbox_command(
                room.path(),
                &worktree.path,
                SandboxPolicy {
                    routing: &room.path().join("routing.toml"),
                    role: Some(role),
                    hooks: None,
                    native: true,
                    keyring: false,
                    cli: None,
                },
                HomeMounts {
                    home: fixture.path(),
                    mode: SandboxHome::Real,
                    hide: &[],
                },
                &[],
            )
        };
        let mounts = worktree.mounts();
        // No called role commits since #98: a senior sees the checkout's Git data read-only,
        // and roomia commits the job's diff itself.
        assert!(!role.capabilities.can.contains(&Action::Commit));
        let senior = sandboxed(&role)?;
        let senior: Vec<_> = senior.get_args().collect();
        for dir in &mounts.writable_git {
            assert!(
                !senior
                    .windows(3)
                    .any(|entry| entry[0] == "--bind" && entry[1] == dir.as_os_str()),
                "{} is writable",
                dir.display()
            );
        }
        // The sandbox still handles a role that may commit.
        role.capabilities.can.insert(Action::Commit);
        let wrapper = sandboxed(&role)?;
        let args: Vec<_> = wrapper.get_args().collect();
        let mount_position = |kind, path: &Path| {
            args.windows(3)
                .position(|entry| {
                    entry
                        == [
                            std::ffi::OsStr::new(kind),
                            path.as_os_str(),
                            path.as_os_str(),
                        ]
                })
                .unwrap_or_else(|| panic!("missing {kind} {}", path.display()))
        };
        let room_bind = mount_position("--ro-bind", room.path());
        let shared = mount_position("--ro-bind", &mounts.shared_objects);
        let private = mount_position("--ro-bind", &mounts.common_git);
        assert!(room_bind < shared && room_bind < private);
        for dir in &mounts.writable_git {
            assert!(private < mount_position("--bind", dir));
            assert!(!dir.starts_with(&mounts.shared_git));
        }
        assert!(
            mount_position("--bind", &mounts.common_git.join("objects"))
                < mount_position("--ro-bind", &mounts.objects_info)
        );

        let mut probe = Command::new(BWRAP);
        probe.args([
            "--unshare-user",
            "--unshare-pid",
            "--ro-bind",
            "/",
            "/",
            "--",
            "/bin/true",
        ]);
        if spawn(probe, Duration::from_secs(5), |_| Ok(())).is_ok_and(|out| out.status.success()) {
            let mut shell = roomia_platform::shell::posix();
            shell
                .args([
                    "-eu",
                    "-c",
                    r#"
                test -w "$(/usr/bin/git rev-parse --absolute-git-dir)"
                test -w "$2/objects"
                test ! -w "$2/objects/info/alternates"
                test ! -w "$1"
                /usr/bin/git -c user.name=Fixture -c user.email=fixture@example.invalid \
                    commit --allow-empty -m 'sandbox commit'
            "#,
                    "sh",
                ])
                .arg(&mounts.shared_objects)
                .arg(&mounts.common_git)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null");
            spawn(wrap(wrapper, shell), Duration::from_secs(5), |_| Ok(()))?
                .ensure_success("checkout-root room Git mounts")?;
        }
        Ok(())
    }

    #[test]
    fn test_sandbox_wraps_each_command_with_the_candidate_and_private_scratch() -> Result<()> {
        let fixture = crate::sandbox_fixture_dir()?;
        let home = roomia_platform::fs::canonicalize(fixture.path())?;
        let secret = home.join(".ssh");
        fs::create_dir(&secret)?;
        let checkout = home.join("checkout");
        let folder = checkout.join("checks");
        let mounts = test_sandbox_command(
            &checkout,
            HomeMounts {
                home: &home,
                mode: SandboxHome::HideSecrets,
                hide: &[],
            },
        )?;
        let mut shell = roomia_platform::shell::posix();
        shell
            .args(["-c", "make test"])
            .current_dir(&folder)
            .env("CI", "1");

        let command = wrap_test(&mounts, shell);
        let args: Vec<_> = command.get_args().collect();
        let os = std::ffi::OsStr::new;
        assert_eq!(command.get_program(), BWRAP);
        assert_eq!(
            args.windows(3)
                .filter(|entry| entry[0] == "--bind")
                .collect::<Vec<_>>(),
            [&[os("--bind"), checkout.as_os_str(), checkout.as_os_str()]]
        );
        assert!(args.windows(3).any(|args| args == ["--ro-bind", "/", "/"]));
        assert!(args.contains(&os("--unshare-net")));
        let fixture_cache = super::super::test_fixture_cache(&home);
        assert!(
            args.windows(2)
                .any(|args| args == [os("--tmpfs"), fixture_cache.as_os_str(),])
        );
        assert!(
            args.windows(2)
                .any(|args| args == [os("--tmpfs"), secret.as_os_str()])
        );
        assert!(args.ends_with(&[
            os("--chdir"),
            folder.as_os_str(),
            os("--"),
            os("/bin/sh"),
            os("-c"),
            os("make test")
        ]));
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "CI" && value == Some(os("1")))
        );
        Ok(())
    }

    #[test]
    fn a_test_sandbox_shows_the_git_config_without_its_secrets() -> Result<()> {
        let mut probe = Command::new(BWRAP);
        probe
            .args(["--unshare-user", "--unshare-pid", "--ro-bind", "/", "/"])
            .args(["--", "/bin/true"]);
        if !spawn(probe, Duration::from_secs(5), |_| Ok(())).is_ok_and(|out| out.status.success()) {
            eprintln!("skipping: bubblewrap can't start here");
            return Ok(());
        }
        let fixture = crate::sandbox_fixture_dir()?;
        let home = roomia_platform::fs::canonicalize(fixture.path())?;
        let checkout = home.join("checkout");
        fs::create_dir(&checkout)?;
        let real = home.join("dotfile");
        let secret = "[http]\n\textraHeader = \"Authorization: Basic FAKE\"\n";
        fs::write(&real, format!("[user]\n\tname = Ada\n{secret}"))?;
        std::os::unix::fs::symlink(&real, home.join(".gitconfig"))?;
        let sandbox = prepare_test_sandbox(
            &checkout,
            HomeMounts {
                home: &home,
                mode: SandboxHome::HideSecrets,
                hide: &[],
            },
        )?;
        // Each command gets the whole copy, not what the one before left of it.
        for _ in 0..2 {
            for name in [".gitconfig", "dotfile"] {
                let mut cat = Command::new("/bin/cat");
                cat.arg(home.join(name)).current_dir(&checkout);
                let output = sandbox(cat).output()?;
                assert!(output.status.success(), "{output:?}");
                assert_eq!(
                    String::from_utf8(output.stdout)?,
                    "[user]\n\tname = \"Ada\"\n"
                );
            }
        }
        assert!(fs::read_to_string(&real)?.contains("FAKE"));
        Ok(())
    }

    #[test]
    fn cargo_fetches_with_git_unless_the_user_says_otherwise() -> Result<()> {
        let mut cmd = Command::new("true");
        // Removed is not set: `restrict_env` removes what the sandbox doesn't pass on.
        cmd.env_remove(CARGO_GIT_CLI);
        use_git_in_cargo(&mut cmd);
        assert_eq!(set_value(&cmd, CARGO_GIT_CLI), Some(OsStr::new("true")));
        let mut cmd = Command::new("true");
        cmd.env(CARGO_GIT_CLI, "false");
        use_git_in_cargo(&mut cmd);
        assert_eq!(set_value(&cmd, CARGO_GIT_CLI), Some(OsStr::new("false")));

        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let workspace = temp.path().join("work/project");
        fs::create_dir_all(home.join(".cargo"))?;
        fs::create_dir_all(workspace.join(".cargo"))?;
        let may = |set: Option<&str>| cargo_may_use_git(set.map(OsStr::new), &home, &workspace);
        assert!(may(None) && may(Some("true")) && !may(Some("false")));
        let off = "[net]\ngit-fetch-with-cli = false\n";
        let on = "[net]\ngit-fetch-with-cli = true\n";
        // An agent can write the workspace's own files, so they don't turn the gate off.
        fs::write(workspace.join(".cargo/config"), off)?;
        fs::write(workspace.join(".cargo/config.toml"), off)?;
        assert!(may(None));
        fs::write(home.join(".cargo/config.toml"), off)?;
        assert!(!may(None) && may(Some("true")));
        // Nor do they hide what the user's own say, of which the nearest counts.
        fs::write(workspace.join(".cargo/config"), on)?;
        assert!(!may(None));
        let above = temp.path().join("work/.cargo");
        fs::create_dir(&above)?;
        fs::write(above.join("config.toml"), on)?;
        assert!(may(None));
        Ok(())
    }

    /// The setting comes with the gate's URLs only, never with a proxy or without the gate.
    #[test]
    fn the_git_config_gate_says_whether_it_serves_urls() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(temp.path())?;
        let gated = |config: &str, urls: bool| -> Result<bool> {
            fs::write(home.join(".gitconfig"), config)?;
            let mut mounts = Command::new(BWRAP);
            mounts.args(["--ro-bind", "/", "/"]);
            Ok(gate_git_config(&mut mounts, &home, &home, true, urls)?.2)
        };
        let header = "[http \"https://h.invalid\"]\nextraHeader = X: FAKE\n";
        let curl = roomia_platform::programs::command("curl");
        let has_curl = Path::new(curl.get_program()).is_file();
        assert_eq!(gated(header, true)?, has_curl);
        assert!(!gated(header, false)?);
        assert!(!gated(
            "[http]\nproxy = ada:FAKE@proxy.invalid:8080\n",
            true
        )?);
        assert!(!gated("[user]\nname = Ada\n", true)?);
        Ok(())
    }

    #[test]
    fn codex_config_is_pinned_read_only_or_refused() -> Result<()> {
        let account = tempfile::tempdir()?;
        let mut wrapper = Command::new(BWRAP);
        bind_codex_config(&mut wrapper, account.path(), &[])?;
        assert_eq!(wrapper.get_args().count(), 0, "no file, no mount");
        let outside = account.path().join("elsewhere.toml");
        fs::write(&outside, "fixture")?;
        std::os::unix::fs::symlink(&outside, account.path().join("config.toml"))?;
        assert!(bind_codex_config(&mut wrapper, account.path(), &[]).is_err());
        fs::remove_file(account.path().join("config.toml"))?;
        fs::rename(&outside, account.path().join("config.toml"))?;
        bind_codex_config(&mut wrapper, account.path(), &[])?;
        let args: Vec<_> = wrapper.get_args().collect();
        assert_eq!(args[0], "--ro-bind-fd");
        assert_eq!(
            args[2],
            Path::new(REVIEW_HOME)
                .join(".codex/config.toml")
                .as_os_str()
        );
        Ok(())
    }

    #[test]
    fn codex_login_mount_pins_a_regular_file_without_read_access() -> Result<()> {
        use std::os::unix::fs::symlink;
        let account = tempfile::tempdir()?;
        let name = OsStr::new("auth.json");
        let login = account.path().join(name);
        fs::write(&login, "fixture")?;
        let mut wrapper = Command::new(BWRAP);
        bind_codex_login(&mut wrapper, account.path(), name)?;
        let args: Vec<_> = wrapper.get_args().collect();
        assert_eq!(args.len(), 3);
        assert_eq!(args[0], "--ro-bind-fd");
        assert_eq!(
            args[2],
            Path::new(REVIEW_HOME).join(".codex").join(name).as_os_str()
        );
        let fd = args[1].to_str().unwrap().parse::<i32>()?;
        // SAFETY: F_GETFL only queries the descriptor owned by wrapper.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(flags >= 0 && flags & libc::O_PATH != 0);
        let alias = OsStr::new("linked.json");
        symlink(&login, account.path().join(alias))?;
        assert!(bind_codex_login(&mut wrapper, account.path(), alias).is_err());
        fs::hard_link(&login, account.path().join("another.json"))?;
        assert!(bind_codex_login(&mut wrapper, account.path(), name).is_err());
        Ok(())
    }

    #[test]
    fn codex_review_keeps_private_scratch_and_read_only_binds_without_granting_a_shell()
    -> Result<()> {
        use crate::{
            adapter::SessionRun, adapters::Codex, roles::Policy, room::Room, route::Settings,
        };
        let fixture = tempfile::tempdir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let _state = crate::state::test_state::StateHome::set(base.join("state"));
        let home = base.join("home");
        let workspace = home.join("project");
        fs::create_dir_all(&workspace)?;
        let room = Room::init_with_workspace(workspace.join(".roomia"), Some(&workspace))?;
        let git = workspace.join(".git");
        let hooks = base.join("hooks");
        let account = base.join("selected");
        let sibling = base.join("other");
        // The default protect glob also matches this hidden file.
        let secret = workspace.join(".env");
        fs::write(&secret, "")?;
        let binary = home.join("codex");
        for path in [&git, &hooks, &account, &sibling] {
            fs::create_dir_all(path)?;
        }
        fs::write(&binary, "")?;
        fs::write(account.join("auth.json"), "fixture")?;
        fs::write(
            room.path().join("routing.toml"),
            "[codex]\nrole='intern'\nsandbox='off'\n",
        )?;
        let settings = Settings::load(room.path())?;
        let policy = Policy::load(&room)?;
        let resolve = |role, approved| {
            settings.resolve_adapter_role(&room, &policy, "codex", "codex", Some(role), approved)
        };
        assert!(resolve("junior", false).is_err());
        for name in ["intern", "junior"] {
            let mut role = resolve(name, true)?;
            let private = |role: &crate::roles::Resolved, selected: &Path| {
                codex_review_mounts(
                    room.path(),
                    &workspace,
                    role,
                    &hooks,
                    HomeMounts {
                        home: &home,
                        mode: SandboxHome::Real,
                        hide: &[sibling.clone(), secret.clone()],
                    },
                    selected,
                    &binary,
                )
            };
            let headless = |role: &crate::roles::Resolved| {
                Codex::default().headless_cmd(&room, &SessionRun::default(), "review", Some(role))
            };
            assert!(
                headless(&role)
                    .get_args()
                    .any(|a| a == "features.shell_tool=false")
            );
            assert!(private(&role, &account).is_err());
            role.capabilities.restrict_to_read_only();
            assert!(!role.capabilities.unrestricted_shell());
            let cmd = headless(&role);
            assert!(cmd.get_args().any(|a| a == "features.shell_tool=false"));
            assert!(!cmd.get_args().any(|a| a == "features.shell_tool=true"));
            assert!(cmd.get_args().any(|a| a == "read-only"));
            let wrapper = private(&role, &account)?;
            let args: Vec<_> = wrapper.get_args().collect();
            assert!(!args.windows(3).any(|a| a
                == [
                    OsStr::new("--ro-bind"),
                    secret.as_os_str(),
                    secret.as_os_str()
                ]));
            for flag in [
                "--bind",
                "--bind-try",
                "--bind-fd",
                "--dev-bind",
                "--dev-bind-try",
            ] {
                assert!(!args.contains(&OsStr::new(flag)));
            }
            for path in [
                Path::new("/"),
                room.path(),
                &workspace,
                &git,
                &binary,
                &hooks,
            ] {
                assert_eq!(mount_of(&wrapper, path), Some(OsStr::new("--ro-bind")));
            }
            for path in review_scratch(VAR_RUN).into_iter().chain([REVIEW_HOME]) {
                assert!(
                    args.windows(4)
                        .any(|a| a[0] == "--size" && a[2] == "--tmpfs" && a[3] == path)
                );
            }
            assert!(
                args.windows(3)
                    .any(|a| a == ["--setenv", "HOME", REVIEW_HOME])
            );
            assert!(args.windows(3).any(|a| a
                == [
                    OsStr::new("--ro-bind"),
                    OsStr::new("/dev/null"),
                    secret.as_os_str()
                ]));
            for key in [
                "CODEX_HOME",
                "XDG_CACHE_HOME",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_STATE_HOME",
                "XDG_RUNTIME_DIR",
            ] {
                assert!(args.windows(3).any(|a| a[0] == "--setenv"
                    && a[1] == key
                    && Path::new(a[2]).starts_with(REVIEW_HOME)));
            }
            for path in [&account, &sibling] {
                assert_eq!(mount_of(&wrapper, path), None);
            }
            assert!(private(&role, &git).is_err());
            assert!(private(&role, &workspace).is_err());
            assert!(private(&role, &home).is_err());
        }
        Ok(())
    }

    #[test]
    fn ram_build_scratch_caps_the_sandbox_tmpfs_and_disk_does_not() {
        let args = |native, workspace, scratch| {
            sandbox_root(native, workspace, scratch)
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let cap = BuildScratch::Ram(2);
        let bytes = (2u64 * 1024 * 1024).to_string();
        let has = |args: &[String], size: &str, tmpfs: &str| {
            args.windows(3)
                .any(|w| w[0] == "--size" && w[1] == size && w[2] == "--tmpfs")
                && args.iter().any(|arg| arg == tmpfs)
        };
        let args_ram = args(false, false, cap);
        assert!(has(&args_ram, &bytes, "/tmp"));
        for disk in [(false, false), (true, false), (true, true)] {
            assert!(!args(disk.0, disk.1, BuildScratch::Disk).contains(&"--size".to_owned()));
        }
        let native = args(true, false, cap);
        let tmpfs = native.iter().position(|arg| arg == "/var/tmp").unwrap();
        assert_eq!(
            native[tmpfs - 3..tmpfs],
            ["--size", bytes.as_str(), "--tmpfs"]
        );
        assert_eq!(native.iter().filter(|arg| *arg == "--size").count(), 1);
        let workspace = args(true, true, cap);
        assert!(has(&workspace, &bytes, "/tmp/roomia-build"));
    }

    #[test]
    fn sandbox_root_isolates_ipc_and_session() {
        for (native, native_workspace) in [(false, false), (true, false), (true, true)] {
            let wrapper = sandbox_root(native, native_workspace, BuildScratch::Disk);
            assert!(wrapper.get_args().any(|arg| arg == "--unshare-ipc"));
            assert!(wrapper.get_args().any(|arg| arg == "--new-session"));
        }
    }

    #[test]
    fn a_private_run_covers_the_root_and_comes_before_binds_beneath_it() -> Result<()> {
        let position = |wrapper: &Command, mount: &[&OsStr]| {
            let args: Vec<_> = wrapper.get_args().collect();
            args.windows(mount.len())
                .position(|entry| entry == mount)
                .unwrap_or_else(|| panic!("missing {mount:?} in {args:?}"))
        };
        let tmpfs = [OsStr::new("--tmpfs"), OsStr::new(RUN)];
        for (native, native_workspace) in [(false, false), (true, false), (true, true)] {
            let wrapper = sandbox_root(native, native_workspace, BuildScratch::Disk);
            let root = [OsStr::new("/"), OsStr::new("/")];
            assert!(position(&wrapper, &root) < position(&wrapper, &tmpfs));
        }

        // A project on an external disk: desktops mount those under /run/media.
        let disk = Path::new("/run/media/disk");
        let [room, workspace, state] = ["room", "workspace", "state"].map(|name| disk.join(name));
        let wrapper = sandbox_command(
            &room,
            &workspace,
            SandboxPolicy {
                routing: &room.join("routing.toml"),
                role: None,
                hooks: None,
                native: false,
                keyring: false,
                cli: None,
            },
            HomeMounts {
                home: Path::new("/home/test"),
                mode: SandboxHome::Real,
                hide: &[],
            },
            std::slice::from_ref(&state),
        )?;
        for dir in [&room, &workspace, &state] {
            let bind = [OsStr::new("--bind"), dir.as_os_str(), dir.as_os_str()];
            assert!(position(&wrapper, &tmpfs) < position(&wrapper, &bind));
        }
        Ok(())
    }

    #[test]
    fn a_session_bus_outside_run_is_masked_after_every_other_mount() -> Result<()> {
        let fixture = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let workspace = base.join("project");
        let state = base.join("state");
        let bin = state.join("bin");
        for dir in [&workspace, &bin] {
            fs::create_dir_all(dir)?;
        }
        let program = bin.join("agent");
        fs::write(&program, "")?;
        let routing = workspace.join("routing.toml");
        let policy = SandboxPolicy {
            routing: &routing,
            role: None,
            hooks: None,
            native: false,
            keyring: false,
            cli: None,
        };
        let home = HomeMounts {
            home: &base,
            mode: SandboxHome::Real,
            hide: &[],
        };
        let writable = [state];
        let mut wrapper = sandbox_command(&workspace, &workspace, policy, home, &writable)?;
        let bus = workspace.join("bus");
        let in_run = [RUN, VAR_RUN].map(|run| Path::new(run).join("user/1000/bus"));
        let sockets = in_run.iter().chain([&bus]).cloned().collect();
        let state = state_mounts(policy, &Command::new(&program), &writable)?;
        last_mounts(&mut wrapper, &state, sockets)?;

        assert_eq!(mount_of(&wrapper, &bin), Some(OsStr::new("--ro-bind")));
        let args: Vec<_> = wrapper.get_args().collect();
        assert!(
            args.ends_with(&[
                OsStr::new("--ro-bind"),
                OsStr::new("/dev/null"),
                bus.as_os_str()
            ]),
            "{args:?}"
        );
        for socket in &in_run {
            assert!(!args.contains(&socket.as_os_str()), "{args:?}");
        }
        Ok(())
    }

    #[test]
    fn runtime_folders_are_refused_and_external_disks_are_not() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(RUN, &link)?;
        for path in [
            Path::new("/run"),
            Path::new("/run/"),
            Path::new("/run/user"),
            Path::new("/run/user/1000"),
            Path::new("/run/user/1000/project"),
            Path::new("/var/run"),
            Path::new("/var/run/user/1000"),
            &link,
        ] {
            let error = valid_mount(path).expect_err("a runtime folder");
            // A best-effort call stops on it too, instead of running without the sandbox.
            assert!(error.is::<super::super::Refused>(), "{error:#}");
            let error = error.to_string();
            assert!(error.contains(&path.display().to_string()), "{error}");
            assert!(error.contains("move the room, workspace"), "{error}");
        }
        for path in [
            "/run/media/x/disk",
            "/var/run/media/x/disk",
            "/run/username",
            "/run/systemd/resolve/stub-resolv.conf",
        ] {
            valid_mount(Path::new(path))?;
        }
        Ok(())
    }

    #[test]
    fn builds_bwrap_arguments() -> Result<()> {
        let mut cmd = Command::new("opencode");
        cmd.args(["run", "a prompt"])
            .env("OPENCODE_CONFIG_CONTENT", "{}");
        let cmd = wrap(
            sandbox_command(
                Path::new("/tmp/room"),
                Path::new("/tmp/workspace"),
                SandboxPolicy {
                    routing: Path::new("/tmp/room/routing.toml"),
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: None,
                },
                HomeMounts {
                    home: Path::new("/home/test"),
                    mode: SandboxHome::Real,
                    hide: &[],
                },
                &[PathBuf::from("/home/test/.cache/opencode")],
            )?,
            cmd,
        );
        assert_eq!(cmd.get_program(), BWRAP);
        // The private /run keeps what the host links there; see `private_run`.
        let mut args: Vec<_> = cmd.get_args().collect();
        let run = args.iter().position(|arg| *arg == "/run").unwrap() - 3;
        let end = args
            .windows(2)
            .position(|pair| pair == ["--unsetenv", "DBUS_SESSION_BUS_ADDRESS"])
            .unwrap();
        args.drain(run..end + 2);
        assert_eq!(
            args,
            [
                "--unshare-user",
                "--disable-userns",
                "--unshare-pid",
                "--unshare-ipc",
                "--die-with-parent",
                "--new-session",
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--perms",
                "0700",
                "--tmpfs",
                "/tmp",
                "--bind",
                "/tmp/room",
                "/tmp/room",
                "--bind",
                "/tmp/workspace",
                "/tmp/workspace",
                "--bind",
                "/home/test/.cache/opencode",
                "/home/test/.cache/opencode",
                "--ro-bind",
                "/tmp/room/routing.toml",
                "/tmp/room/routing.toml",
                "--chdir",
                "/tmp/workspace",
                "--",
                "opencode",
                "run",
                "a prompt",
            ]
        );
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "PWD" && value.is_some_and(|v| v == "/tmp/workspace"))
        );
        assert!(cmd.get_envs().any(
            |(key, value)| key == "OPENCODE_CONFIG_CONTENT" && value.is_some_and(|v| v == "{}")
        ));
        Ok(())
    }

    /// Issue #307: a program folder the sandbox could write is refused, as roomwrap does. The
    /// tests put `bwrap` in the folder they check; the real program folders are checked too.
    #[test]
    fn a_writable_program_folder_is_refused() -> Result<()> {
        use std::os::unix::fs::symlink;

        let fixture = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let home = base.join("home");
        let tools = home.join(".local/bin");
        let inside = tools.join("project");
        let sibling = home.join(".local/bin-old");
        let project = home.join("project");
        let outside = base.join("outside");
        for dir in [&inside, &sibling, &project, &outside] {
            fs::create_dir_all(dir)?;
        }
        let home_link = base.join("home-link");
        symlink(&home, &home_link)?;
        let tools_link = base.join("tools-link");
        symlink(&tools, &tools_link)?;
        let profile = home.join("profile");
        symlink(&outside, &profile)?;

        let room = base.join("room");
        let check = |tools: &Path, workspace: &Path, writable: &[PathBuf]| {
            let mounts = sandbox_command(
                &room,
                workspace,
                SandboxPolicy {
                    routing: &room.join("routing.toml"),
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: None,
                },
                HomeMounts {
                    home: &base,
                    mode: SandboxHome::Real,
                    hide: &[],
                },
                writable,
            )?;
            program_folders::ensure_stay_read_only(&tools.join("bwrap"), mounts.get_args())
        };

        for (tools, workspace) in [
            // The workspace holds the folder, is the folder, or is in it.
            (&tools, &home),
            (&tools, &tools),
            (&tools, &inside),
            // The folder doesn't exist yet and could be made.
            (&home.join("later/bin"), &home),
            // Either one is named by a link.
            (&tools, &home_link),
            (&tools_link, &home),
            // The folder is elsewhere, but the link to it could be replaced.
            (&profile, &home),
        ] {
            let error = check(tools, workspace, &[])
                .expect_err("a writable program folder")
                .to_string();
            assert!(error.contains(&tools.display().to_string()), "{error}");
            assert!(error.contains("outside the sandbox"), "{error}");
        }
        // A provider's own writable folder counts like the workspace.
        assert!(check(&tools, &project, std::slice::from_ref(&home)).is_err());

        for workspace in [&project, &sibling] {
            check(&tools, workspace, &[])?;
            check(&tools_link, workspace, &[])?;
        }
        Ok(())
    }

    #[test]
    fn the_last_mount_over_a_program_folder_decides() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let tools = base.join("bin");
        fs::create_dir(&tools)?;
        let check = |mounts: &[(&str, &Path)]| {
            // The provider's own sandbox: its writable root alone refuses nothing.
            let mut wrapper = sandbox_root(true, true, BuildScratch::Disk);
            for (flag, path) in mounts {
                wrapper.arg(flag).arg(path);
                if *flag != "--tmpfs" {
                    wrapper.arg(path);
                }
            }
            program_folders::ensure_stay_read_only(&tools.join("bwrap"), wrapper.get_args())
        };
        check(&[])?;
        check(&[("--bind", &base), ("--ro-bind", &tools)])?;
        check(&[("--bind", &base), ("--tmpfs", &tools)])?;
        assert!(check(&[("--ro-bind", &tools), ("--bind", &base)]).is_err());
        Ok(())
    }

    /// Both ways to a sandbox check the folder roomia itself (here, the test) runs from, before
    /// they start bubblewrap.
    #[test]
    fn sandboxes_that_could_replace_roomia_are_refused() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let exe = roomia_platform::fs::canonicalize(std::env::current_exe()?)?;
        let own = exe.parent().context("the test's folder")?;
        let home = || HomeMounts {
            home: &base,
            mode: SandboxHome::Real,
            hide: &[],
        };
        let room = base.join("room");
        let routing = room.join("routing.toml");
        let call = prepare_sandbox(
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
            home(),
            &Command::new("sh"),
            || Ok(Vec::new()),
        );
        let test = prepare_test_sandbox(own, home());
        for error in [call.err(), test.err()] {
            let error = error.context("the sandbox was not refused")?;
            assert!(error.is::<program_folders::Refused>(), "{error:#}");
            let error = error.to_string();
            assert!(error.contains(&own.display().to_string()), "{error}");
            assert!(error.contains("outside the sandbox"), "{error}");
        }
        Ok(())
    }

    /// roomia runs `gh` and other helpers from `~/.local/bin` too. The check reads HOME, so it
    /// runs in a child process with a HOME of its own.
    #[test]
    fn a_writable_helper_folder_is_refused() -> Result<()> {
        const CHILD: &str = "ROOMIA_HELPER_FOLDER_TEST_CHILD";
        const NAME: &str = "platform::linux::tests::a_writable_helper_folder_is_refused";
        if std::env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir()?;
            let output = Command::new(std::env::current_exe()?)
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, "1")
                .env("HOME", home.path())
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            // The child must have run this test, not matched nothing and passed.
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }

        let home = PathBuf::from(std::env::var_os("HOME").context("the test's HOME")?);
        let base = roomia_platform::fs::canonicalize(&home)?;
        let helpers = home.join(".local/bin");
        let project = base.join("project");
        fs::create_dir_all(project.join("bin"))?;
        let room = base.join("room");
        let routing = room.join("routing.toml");
        let refused = |workspace: &Path| -> Result<()> {
            let error = prepare_sandbox(
                &room,
                workspace,
                SandboxPolicy {
                    routing: &routing,
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: None,
                },
                HomeMounts {
                    home: &base,
                    mode: SandboxHome::Real,
                    hide: &[],
                },
                &Command::new("sh"),
                || Ok(Vec::new()),
            )
            .err()
            .context("the sandbox was not refused")?;
            assert!(error.is::<program_folders::Refused>(), "{error:#}");
            let error = error.to_string();
            assert!(error.contains(&helpers.display().to_string()), "{error}");
            Ok(())
        };
        // The folder links into the workspace, then is the workspace.
        fs::create_dir(home.join(".local"))?;
        std::os::unix::fs::symlink(project.join("bin"), &helpers)?;
        refused(&project)?;
        fs::remove_file(&helpers)?;
        fs::create_dir(&helpers)?;
        refused(&base.join(".local/bin"))?;
        Ok(())
    }

    #[test]
    fn a_sandbox_that_fails_with_the_keyring_runs_without_it() -> Result<()> {
        let mounts = || {
            let mut mounts = Command::new(BWRAP);
            mounts
                .args(["--ro-bind", "/", "/"])
                .env("PWD", "/workspace");
            mounts
        };
        let has_keyring = |cmd: &Command| {
            let has = |flag: &str| cmd.get_args().any(|arg| arg == flag);
            assert_eq!(has("--ro-bind-fd"), has("--sync-fd"));
            has("--ro-bind-fd")
        };
        let has_env = |cmd: &Command| {
            cmd.get_envs()
                .any(|(key, value)| key == "PWD" && value == Some(OsStr::new("/workspace")))
        };

        // A bwrap that knows `--ro-bind-fd`: one probe, and the call gets the keyring.
        let mut probes = Vec::new();
        let (kept, proxy) = probe_mounts(mounts(), Some(Proxy::fake()?), |cmd| {
            probes.push(has_keyring(&cmd));
            Ok(())
        })?;
        assert_eq!(probes, [true]);
        assert!(proxy.is_some() && has_keyring(&kept) && has_env(&kept));

        // One that doesn't: the same sandbox without the keyring.
        let mut probes = Vec::new();
        let (plain, proxy) = probe_mounts(mounts(), Some(Proxy::fake()?), |cmd| {
            probes.push(has_keyring(&cmd));
            ensure!(!has_keyring(&cmd), "Unknown option --ro-bind-fd");
            Ok(())
        })?;
        assert_eq!(probes, [true, false]);
        assert!(proxy.is_none() && has_env(&plain));
        assert_eq!(plain.get_program(), BWRAP);
        assert!(plain.get_args().eq(mounts().get_args()));

        // A sandbox that fails either way is still an error.
        let failed = probe_mounts(mounts(), Some(Proxy::fake()?), |_| {
            anyhow::bail!("no user namespaces")
        });
        assert!(failed.is_err());
        Ok(())
    }

    #[test]
    fn a_var_run_that_is_no_link_is_hidden_with_0700() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let own = temp.path().join("own");
        fs::create_dir(&own)?;
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&own, &link)?;
        let missing = temp.path().join("missing");

        let hide = |var_run: &Path| {
            let mut wrapper = Command::new(BWRAP);
            hide_own_var_run(&mut wrapper, var_run);
            wrapper
        };
        assert!(hide(&own).get_args().eq([
            OsStr::new("--perms"),
            OsStr::new("0700"),
            OsStr::new("--tmpfs"),
            own.as_os_str(),
        ]));
        let own = own.to_str().context("a UTF-8 temp folder")?;
        assert_eq!(
            review_scratch(own),
            ["/tmp", "/var/tmp", "/dev/shm", RUN, own]
        );
        for path in [&link, &missing] {
            assert_eq!(hide(path).get_args().count(), 0);
            let path = path.to_str().context("a UTF-8 temp folder")?;
            assert!(!review_scratch(path).contains(&path));
        }
        Ok(())
    }

    #[test]
    fn repeats_0700_perms_before_every_private_tmpfs() -> Result<()> {
        use crate::{roles::Policy, room::Room, route::Settings};

        let assert_private_tmpfs = |cmd: &Command| {
            let args: Vec<_> = cmd.get_args().collect();
            let mut count = 0usize;
            for (index, &arg) in args.iter().enumerate() {
                if arg != "--tmpfs" {
                    continue;
                }
                count += 1;
                let unsized_ok =
                    index >= 2 && args[index - 2] == "--perms" && args[index - 1] == "0700";
                let sized_ok = index >= 4
                    && args[index - 4] == "--perms"
                    && args[index - 3] == "0700"
                    && args[index - 2] == "--size";
                assert!(
                    unsized_ok || sized_ok,
                    "--tmpfs at {index} lacks its own --perms 0700: {args:?}"
                );
            }
            assert!(count > 0, "expected at least one --tmpfs in {args:?}");
            count
        };

        for (native, native_workspace, scratch, expected) in [
            (false, false, BuildScratch::Disk, 2),
            (false, false, BuildScratch::Ram(2), 2),
            (true, false, BuildScratch::Disk, 3),
            (true, false, BuildScratch::Ram(2), 3),
            (true, true, BuildScratch::Disk, 1),
            (true, true, BuildScratch::Ram(2), 2),
        ] {
            let root = sandbox_root(native, native_workspace, scratch);
            // One more on a host whose /var/run is not a link to /run.
            let expected = expected + usize::from(is_own_folder(Path::new(VAR_RUN)));
            assert_eq!(assert_private_tmpfs(&root), expected);
        }

        let fixture = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let _state = crate::state::test_state::StateHome::set(base.join("state"));
        let plugin = base.join("plugin");
        let host = base.join("host");
        let home = base.join("home");
        let workspace = home.join("project");
        let git = workspace.join(".git");
        let checkout = base.join("checkout");
        let hooks = base.join("hooks");
        let account = base.join("account");
        let binary = home.join("codex");
        let secret_dir = workspace.join("secrets");
        for dir in [
            &plugin,
            &home,
            &workspace,
            &git,
            &checkout,
            &hooks,
            &account,
            &secret_dir,
            &home.join(".ssh"),
            &home.join(".gnupg"),
        ] {
            fs::create_dir_all(dir)?;
        }
        for file in [&host, &binary] {
            fs::write(file, "")?;
        }
        let room = Room::init_with_workspace(workspace.join(".roomia"), Some(&workspace))?;

        let plugin_cmd = plugin_sandbox_mounts(Path::new(BWRAP), &plugin, &host)?;
        assert_eq!(assert_private_tmpfs(&plugin_cmd), 1);

        for mode in [SandboxHome::Private, SandboxHome::HideSecrets] {
            let general = sandbox_command(
                room.path(),
                &workspace,
                SandboxPolicy {
                    routing: &room.path().join("routing.toml"),
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: None,
                },
                HomeMounts {
                    home: &home,
                    mode,
                    hide: &[],
                },
                &[],
            )?;
            assert!(assert_private_tmpfs(&general) >= 2);

            let test_cmd = test_sandbox_command(
                &checkout,
                HomeMounts {
                    home: &home,
                    mode,
                    hide: &[],
                },
            )?;
            assert!(assert_private_tmpfs(&test_cmd) >= 2);
        }

        let settings = Settings::load(room.path())?;
        let policy = Policy::load(&room)?;
        let mut role = settings.resolve_adapter_role(
            &room,
            &policy,
            "codex",
            "codex",
            Some("intern"),
            true,
        )?;
        role.capabilities.restrict_to_read_only();
        let review = codex_review_mounts(
            room.path(),
            &workspace,
            &role,
            &hooks,
            HomeMounts {
                home: &home,
                mode: SandboxHome::HideSecrets,
                hide: std::slice::from_ref(&secret_dir),
            },
            &account,
            &binary,
        )?;
        assert!(assert_private_tmpfs(&review) >= 7);
        Ok(())
    }

    #[test]
    fn closes_inherited_fds_on_exec_without_launching_bwrap() -> Result<()> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let null = fs::File::open("/dev/null")?;
        // SAFETY: F_DUPFD duplicates an open descriptor to >= 64 with FD_CLOEXEC cleared.
        let raw = unsafe { libc::fcntl(null.as_raw_fd(), libc::F_DUPFD, 64) };
        ensure!(raw >= 64, "expected duplicate descriptor >= 64, got {raw}");
        // SAFETY: `raw` is a fresh descriptor owned solely by `leaked`.
        let leaked = unsafe { OwnedFd::from_raw_fd(raw) };
        let fd_arg = leaked.as_raw_fd().to_string();
        let cloexec_set = || {
            // SAFETY: F_GETFD only reads the descriptor flags of `leaked`.
            unsafe { libc::fcntl(leaked.as_raw_fd(), libc::F_GETFD) & libc::FD_CLOEXEC != 0 }
        };
        assert!(!cloexec_set());

        // Without the sandbox wrapper, a child process inherits the non-CLOEXEC descriptor.
        let mut unsanitized = roomia_platform::shell::posix();
        unsanitized
            .args(["-eu", "-c", r#"test -L "/proc/self/fd/$1""#, "sh"])
            .arg(&fd_arg);
        spawn(unsanitized, Duration::from_secs(5), |_| Ok(()))?
            .ensure_success("unsanitized child inherits descriptor")?;

        // `wrap` marks descriptors >= 3 close-on-exec in the child without altering the parent.
        let mut fake_wrapper = roomia_platform::shell::posix();
        fake_wrapper.args([
            "-eu",
            "-c",
            r#"test "$1" = "--" && shift && exec "$@""#,
            "sh",
        ]);
        let mut check = roomia_platform::shell::posix();
        check
            .args([
                "-eu",
                "-c",
                r#"test -e /proc/self/fd/0 && test -e /proc/self/fd/1 && test -e /proc/self/fd/2 && test ! -L "/proc/self/fd/$1""#,
                "sh",
            ])
            .arg(&fd_arg);
        spawn(
            wrap(fake_wrapper, check),
            Duration::from_secs(5),
            |_| Ok(()),
        )?
        .ensure_success("wrapped child closes extra descriptors on exec")?;
        assert!(!cloexec_set());

        // `bind_codex_login` after `close_extra_fds_on_exec` keeps only its intentional --ro-bind-fd.
        let account = tempfile::tempdir()?;
        fs::write(account.path().join("auth.json"), "fixture")?;
        let mut review_like = roomia_platform::shell::posix();
        review_like
            .args([
                "-eu",
                "-c",
                r#"test ! -L "/proc/self/fd/$1" && test "$2" = "--ro-bind-fd" && test -L "/proc/self/fd/$3""#,
                "sh",
            ])
            .arg(&fd_arg);
        roomia_platform::process::close_extra_fds_on_exec(&mut review_like);
        bind_codex_login(&mut review_like, account.path(), OsStr::new("auth.json"))?;
        spawn(review_like, Duration::from_secs(5), |_| Ok(()))?
            .ensure_success("codex login fd stays open across exec while leaked fds close")?;
        assert!(!cloexec_set());
        Ok(())
    }

    #[test]
    fn home_policies_mask_fixture_paths_and_keep_agent_state() -> Result<()> {
        // The sandbox mounts its own /tmp, so put this mock HOME elsewhere.
        let home = crate::sandbox_fixture_dir()?;
        let workspace = home.path().join("project");
        let room = home.path().join("room");
        let config = home.path().join(".config/opencode");
        for path in [&workspace, &room, &config, &home.path().join(".ssh")] {
            fs::create_dir_all(path)?;
        }
        let policy = room.join("routing.toml");
        fs::write(&policy, "")?;
        fs::write(home.path().join(".ssh/fixture"), "test fixture")?;
        fs::write(home.path().join(".netrc"), "test fixture")?;
        fs::write(home.path().join("extra"), "test fixture")?;
        fs::write(home.path().join("visible"), "test fixture")?;
        fs::write(config.join("settings"), "test fixture")?;
        let hide = ["extra".into(), ".config/opencode".into()];

        let mount = |mode| HomeMounts {
            home: home.path(),
            mode,
            hide: &hide,
        };
        let masked = sandbox_command(
            &room,
            &workspace,
            SandboxPolicy {
                routing: &policy,
                role: None,
                hooks: None,
                native: false,
                keyring: false,
                cli: None,
            },
            mount(SandboxHome::HideSecrets),
            std::slice::from_ref(&config),
        )?;
        let args = masked.get_args().collect::<Vec<_>>();
        assert!(
            args.windows(2)
                .any(|args| args == ["--tmpfs", home.path().join(".ssh").to_str().unwrap()])
        );
        for file in [".netrc", "extra"] {
            assert!(args.windows(3).any(|args| args
                == [
                    "--ro-bind",
                    "/dev/null",
                    home.path().join(file).to_str().unwrap()
                ]));
        }
        assert!(
            args.windows(3)
                .any(|args| args == ["--bind", config.to_str().unwrap(), config.to_str().unwrap()])
        );
        assert!(
            !args
                .windows(2)
                .any(|args| args == ["--tmpfs", config.to_str().unwrap()])
        );
        assert!(!args.contains(&std::ffi::OsStr::new("--unshare-net")));

        for (mode, checks) in [
            (
                SandboxHome::HideSecrets,
                r#"test -d "$HOME/.ssh" && test ! -e "$HOME/.ssh/fixture" && test ! -s "$HOME/.netrc" && test ! -s "$HOME/extra" && test -f "$HOME/visible""#,
            ),
            (
                SandboxHome::Private,
                r#"test ! -e "$HOME/.ssh" && test ! -e "$HOME/.netrc" && test ! -e "$HOME/visible""#,
            ),
            (
                SandboxHome::Real,
                r#"test -f "$HOME/.ssh/fixture" && test -s "$HOME/.netrc" && test -s "$HOME/extra""#,
            ),
        ] {
            let wrapper = sandbox_command(
                &room,
                &workspace,
                SandboxPolicy {
                    routing: &policy,
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: None,
                },
                mount(mode),
                std::slice::from_ref(&config),
            )?;
            let mut shell = roomia_platform::shell::posix();
            let verify = format!(
                r#"{checks} && test -f "$HOME/.config/opencode/settings" && test -w . && test -w "$1""#
            );
            shell
                .args(["-c", &verify, "sh"])
                .arg(&room)
                .env("HOME", home.path());
            let mut probe = Command::new(BWRAP);
            probe.args([
                "--unshare-user",
                "--disable-userns",
                "--unshare-pid",
                "--ro-bind",
                "/",
                "/",
                "--",
                "/bin/true",
            ]);
            if spawn(probe, Duration::from_secs(5), |_| Ok(()))
                .is_ok_and(|output| output.status.success())
            {
                spawn(wrap(wrapper, shell), Duration::from_secs(5), |_| Ok(()))?
                    .ensure_success(&format!("{mode:?} sandbox home policy fixture"))?;
            }
        }
        Ok(())
    }

    #[test]
    fn cursor_sandbox_binds_grok_writable_and_hides_other_credentials() -> Result<()> {
        let home = crate::sandbox_fixture_dir()?;
        let workspace = home.path().join("project");
        let room = home.path().join("room");
        for path in [
            &workspace,
            &room,
            &home.path().join(".ssh"),
            &home.path().join(".claude"),
            &home.path().join(".grok/bin"),
        ] {
            fs::create_dir_all(path)?;
        }
        let policy = room.join("routing.toml");
        fs::write(&policy, "")?;
        let base = roomia_platform::fs::canonicalize(home.path())?;
        let mounts = || HomeMounts {
            home: home.path(),
            mode: SandboxHome::HideSecrets,
            hide: &[],
        };
        let plan = |dirs: &[PathBuf]| {
            sandbox_command(
                &room,
                &workspace,
                SandboxPolicy {
                    routing: &policy,
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: None,
                },
                mounts(),
                dirs,
            )
        };

        let cursor = plan(&crate::adapters::cursor::state_dirs(home.path())?)?;
        let args = cursor.get_args().collect::<Vec<_>>();
        let grok = base.join(".grok");
        assert!(
            args.windows(3)
                .any(|args| args == ["--bind", grok.to_str().unwrap(), grok.to_str().unwrap()])
        );
        // Nothing wider than the agent's own folders is writable, and no other login is exposed.
        assert!(!args.iter().any(|arg| *arg == base.as_os_str()));
        assert!(
            !args
                .windows(2)
                .any(|args| args == ["--tmpfs", grok.to_str().unwrap()])
        );
        for hidden in [".ssh", ".claude"] {
            assert!(
                args.windows(2)
                    .any(|args| args == ["--tmpfs", base.join(hidden).to_str().unwrap()])
            );
        }

        // Every other agent's sandbox hides ~/.grok.
        let other = plan(&[])?;
        let args = other.get_args().collect::<Vec<_>>();
        assert!(
            args.windows(2)
                .any(|args| args == ["--tmpfs", grok.to_str().unwrap()])
        );
        assert!(
            !args
                .windows(3)
                .any(|args| args == ["--bind", grok.to_str().unwrap(), grok.to_str().unwrap()])
        );
        Ok(())
    }

    #[test]
    fn hides_instance_config_dirs_and_binds_only_the_selected_login() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let home = fixture.path().join("home");
        let room = fixture.path().join("room");
        let workspace = fixture.path().join("project");
        let selected = fixture.path().join("selected");
        let sibling = fixture.path().join("sibling");
        let default = home.join(".claude");
        for dir in [&room, &workspace, &selected, &sibling, &default] {
            fs::create_dir_all(dir)?;
        }
        let routing = room.join("routing.toml");
        fs::write(
            &routing,
            format!(
                "[claude2]\nadapter = 'claude'\nconfig_dir = '{}'\n[claude3]\nadapter = 'claude'\nconfig_dir = '{}'\n",
                selected.display(),
                sibling.display()
            ),
        )?;
        let settings = crate::route::Settings::load(&room)?;
        let hide: Vec<_> = settings
            .agents()
            .filter_map(|name| settings.config_dir(name).map(Path::to_owned))
            .collect();
        let command = sandbox_command(
            &room,
            &workspace,
            SandboxPolicy {
                routing: &routing,
                role: None,
                hooks: None,
                native: true,
                keyring: false,
                cli: None,
            },
            HomeMounts {
                home: &home,
                mode: SandboxHome::HideSecrets,
                hide: &hide,
            },
            std::slice::from_ref(&selected),
        )?;
        let args: Vec<_> = command.get_args().collect();
        for masked in [&default, &sibling] {
            assert!(
                args.windows(2)
                    .any(|args| args == ["--tmpfs", masked.to_str().unwrap()])
            );
        }
        let selected = selected.to_str().unwrap();
        assert!(!args.windows(2).any(|args| args == ["--tmpfs", selected]));
        assert!(
            args.windows(3)
                .any(|args| args == ["--bind", selected, selected])
        );
        Ok(())
    }

    /// Issue #135: a job for one account must not see another configured account's folder.
    /// The test above hand-builds the mask list; this drives the real `adapter::role_command`
    /// path, so a regression that drops a `config_dir` from the job's mask is caught.
    #[test]
    fn job_sandbox_masks_other_accounts_config_folders() -> Result<()> {
        use crate::{adapter::Config, room::Room, route::Settings};

        let mut probe = Command::new(BWRAP);
        probe.args([
            "--unshare-user",
            "--disable-userns",
            "--ro-bind",
            "/",
            "/",
            "--",
            "/bin/true",
        ]);
        if !spawn(probe, Duration::from_secs(5), |_| Ok(()))
            .is_ok_and(|output| output.status.success())
        {
            return Ok(());
        }

        // The sandbox gives itself a private /tmp, so keep the fixture dirs elsewhere.
        let fixture = crate::sandbox_fixture_dir()?;
        let home = fixture.path().join("home");
        fs::create_dir_all(&home)?;
        let room = Room::init(fixture.path().join("room"))?;
        let root = room.path();
        let selected = fixture.path().join("accounts/selected");
        let sibling = fixture.path().join("accounts/sibling");
        fs::create_dir_all(&selected)?;
        fs::create_dir_all(&sibling)?;
        let selected = roomia_platform::fs::canonicalize(&selected)?;
        let sibling = roomia_platform::fs::canonicalize(&sibling)?;
        fs::write(
            root.join("routing.toml"),
            format!(
                "[claude2]\nadapter = 'claude'\nconfig_dir = '{}'\n\
                 [claude3]\nadapter = 'claude'\nconfig_dir = '{}'\n",
                selected.display(),
                sibling.display()
            ),
        )?;
        let settings = Settings::load(root)?;
        let policy = crate::roles::Policy::load(&room)?;
        let role = settings.resolve_adapter_role(
            &room,
            &policy,
            "claude2",
            "claude",
            Some("intern"),
            false,
        )?;
        let config = Config {
            home,
            config_dir: Some(selected.clone()),
            ..Config::default()
        };
        let command = crate::adapter::role_command(
            Command::new("/bin/true"),
            "claude",
            &config,
            &room,
            &role,
            || Ok(Vec::new()),
        )?;
        let args: Vec<_> = command.get_args().collect();
        let sibling = sibling.to_str().unwrap();
        let selected = selected.to_str().unwrap();
        assert!(
            args.windows(2).any(|args| args == ["--tmpfs", sibling]),
            "another account's config folder was not masked: {args:?}"
        );
        assert!(
            args.windows(3)
                .any(|args| args == ["--bind", selected, selected]),
            "the selected account's config folder was not bound: {args:?}"
        );
        assert!(!args.windows(2).any(|args| args == ["--tmpfs", selected]));
        Ok(())
    }

    /// #330: the root is writable for a call that edits the shared checkout, so the user's own CLI
    /// configuration needs mounts of its own, also where it does not exist yet. Of the worker
    /// login, only Codex's instructions and rules are read-only.
    #[test]
    fn a_shared_checkout_call_cannot_write_the_users_cli_config() -> Result<()> {
        use crate::{
            adapter::{Config, worker_read_only},
            roles::Policy,
            room::Room,
            route::Settings,
            worker_folders::WorkerCall,
        };

        let fixture = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let _state = crate::state::test_state::StateHome::set(base.join("state"));
        let room = Room::init(base.join("room"))?;
        let workspace = roomia_platform::fs::canonicalize(room.workspace())?;
        let mut role = Settings::load(room.path())?.resolve_adapter_role(
            &room,
            &Policy::load(&room)?,
            "codex",
            "codex",
            Some("junior"),
            false,
        )?;
        role.trusted = true;
        let set_home = |value: &str| {
            let text = format!("[sandbox]\nhome = '{value}'\n");
            fs::write(room.path().join("room.toml"), text)
        };
        let config = |home: &Path| Config {
            home: home.to_owned(),
            worker: Some(WorkerCall::login_only(home.join("login"))),
            ..Config::default()
        };

        for (value, mode) in [
            ("hide-secrets", SandboxHome::HideSecrets),
            ("real", SandboxHome::Real),
        ] {
            set_home(value)?;
            let home = base.join(value);
            let login = home.join("login");
            fs::create_dir_all(login.join("rules"))?;
            for name in ["AGENTS.md", "AGENTS.override.md"] {
                fs::write(login.join(name), "")?;
            }
            let mut role = role.clone();
            let read_only = worker_read_only("codex", &room, &config(&home), &role)?;
            role.protection.keep_read_only(read_only);
            assert_eq!(fs::read_to_string(home.join(".claude.json"))?, "{}\n");

            let routing = room.path().join("routing.toml");
            let policy = SandboxPolicy {
                routing: &routing,
                role: Some(&role),
                hooks: None,
                native: true,
                keyring: false,
                cli: Some("codex-worker"),
            };
            assert!(native_workspace(policy));
            let mounts = HomeMounts {
                home: &home,
                mode,
                hide: &[".agents/skills".into()],
            };
            let writable = [login.clone()];
            let mut wrapper = sandbox_command(room.path(), &workspace, policy, mounts, &writable)?;
            let state = state_mounts(policy, &Command::new("codex"), &writable)?;
            last_mounts(&mut wrapper, &state, Vec::new())?;

            // `None` is the writable root.
            let rules = program_folders::mount_rules(wrapper.get_args());
            let rule = |path: PathBuf| {
                rules
                    .iter()
                    .rfind(|(_, target)| path.starts_with(target))
                    .map(|(rule, _)| *rule)
            };
            for name in [".claude/new", ".claude.json", ".codex/new"] {
                let found = rule(home.join(name));
                assert!(matches!(found, Some("ro" | "hidden")), "{name}: {found:?}");
            }
            assert_eq!(rule(home.join(".agents/skills/x")), Some("ro"));
            for name in [
                ".env",
                "AGENTS.md",
                "AGENTS.override.md",
                "config.toml",
                "hooks.json",
                "hooks/new",
                "rules/new",
                "skills/new",
            ] {
                assert_eq!(rule(login.join(name)), Some("ro"), "{name}");
            }
            for name in ["sessions/new", "auth.json"] {
                assert_eq!(rule(login.join(name)), Some("rw"), "{name}");
            }
        }

        // Nothing is made in the home of a call that can't write there or doesn't see it.
        let home = base.join("untouched");
        fs::create_dir(&home)?;
        set_home("private")?;
        worker_read_only("codex", &room, &config(&home), &role)?;
        set_home("real")?;
        role.capabilities.restrict_to_read_only();
        worker_read_only("codex", &room, &config(&home), &role)?;
        assert_eq!(fs::read_dir(&home)?.count(), 0);
        Ok(())
    }

    #[test]
    fn orders_hide_mounts_around_provider_exceptions_and_after_role_binds() -> Result<()> {
        use crate::{roles::Policy, room::Room, route::Settings};

        let fixture = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let _state = crate::state::test_state::StateHome::set(base.join("state"));
        let home = base.join("home");
        let workspace = home.join("project");
        let git = workspace.join(".git");
        let parent_secret = home.join(".config");
        let provider = parent_secret.join("opencode");
        let provider_inner = provider.join("nested");
        let deliverables = workspace.join("deliverables");
        let hidden_dir = deliverables.join("hidden-dir");
        for dir in [&workspace, &git, &provider_inner, &hidden_dir] {
            fs::create_dir_all(dir)?;
        }
        let room = Room::init_with_workspace(workspace.join(".roomia"), Some(&workspace))?;
        let hidden_file = deliverables.join("secret.txt");
        fs::write(&hidden_file, "secret")?;
        fs::write(provider_inner.join("state.json"), "{}")?;

        let settings = Settings::load(room.path())?;
        let policy = Policy::load(&room)?;
        let role = settings.resolve_adapter_role(
            &room,
            &policy,
            "opencode",
            "opencode",
            Some("intern"),
            false,
        )?;
        assert_eq!(role.capabilities.scope(), EditScope::Deliverables);

        let hide = [
            parent_secret.clone(),
            provider_inner.clone(),
            hidden_dir.clone(),
            hidden_file.clone(),
        ];
        let wrapper = sandbox_command(
            room.path(),
            &workspace,
            SandboxPolicy {
                routing: &room.path().join("routing.toml"),
                role: Some(&role),
                hooks: None,
                native: false,
                keyring: false,
                cli: None,
            },
            HomeMounts {
                home: &home,
                mode: SandboxHome::HideSecrets,
                hide: &hide,
            },
            std::slice::from_ref(&provider),
        )?;
        let args: Vec<_> = wrapper.get_args().collect();
        let bind_pos = |kind: &str, src: &Path, dst: &Path| {
            args.windows(3)
                .position(|entry| entry == [OsStr::new(kind), src.as_os_str(), dst.as_os_str()])
        };
        let tmpfs_pos = |path: &Path| {
            args.windows(2)
                .position(|entry| entry == [OsStr::new("--tmpfs"), path.as_os_str()])
        };

        // Ancestor mask comes before the deliberate provider-writable exception beneath it,
        // and paths inside that provider directory are omitted rather than masked over it.
        let mask_parent = tmpfs_pos(&parent_secret).expect("missing parent --tmpfs");
        let bind_provider =
            bind_pos("--bind", &provider, &provider).expect("missing provider --bind");
        assert!(mask_parent < bind_provider, "{args:?}");
        assert_eq!(tmpfs_pos(&provider), None, "{args:?}");
        assert_eq!(tmpfs_pos(&provider_inner), None, "{args:?}");

        // Non-exception writable binds (such as intern deliverables) come before their masks,
        // so later role binds cannot re-expose hidden files or directories inside them.
        let bind_deliverables =
            bind_pos("--bind", &deliverables, &deliverables).expect("missing deliverables --bind");
        let mask_deliverables_dir =
            tmpfs_pos(&hidden_dir).expect("missing deliverables dir --tmpfs");
        let mask_deliverables_file = bind_pos("--ro-bind", Path::new("/dev/null"), &hidden_file)
            .expect("missing deliverables file mask");
        assert!(bind_deliverables < mask_deliverables_dir, "{args:?}");
        assert!(bind_deliverables < mask_deliverables_file, "{args:?}");
        Ok(())
    }

    #[test]
    fn sandbox_prevents_changes_to_role_mounts() -> Result<()> {
        use crate::{adapter::Config, roles, room::Room, route::Settings};
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path().join("room"))?;
        let root = room.path();
        fs::create_dir(root.join(".git"))?;
        fs::create_dir(root.join("deploy"))?;
        fs::write(root.join("deploy/settings"), "protected")?;
        fs::write(root.join("room.toml"), "[protect]\npaths = ['deploy/**']\n")?;
        let mut probe = Command::new(BWRAP);
        probe.args([
            "--unshare-user",
            "--disable-userns",
            "--ro-bind",
            "/",
            "/",
            "--",
            "/bin/true",
        ]);
        if !spawn(probe, Duration::from_secs(5), |_| Ok(()))
            .is_ok_and(|output| output.status.success())
        {
            return Ok(());
        }

        let settings = Settings::load(root)?;
        let policy = roles::Policy::load(&room)?;
        let role = settings.resolve_adapter_role(
            &room,
            &policy,
            "opencode",
            "opencode",
            Some("intern"),
            false,
        )?;
        let config = Config {
            home: temp.path().to_owned(),
            ..Config::default()
        };
        let mut cmd = roomia_platform::shell::posix();
        cmd.args([
            "-c",
            r#"
          set -eu
          test "$(/bin/cat deploy/settings)" = protected
          ! (printf x > deploy/settings)
          ! (printf x > .git/illegal)
          ! (printf x > room.toml)
          ! (printf x > routing.toml)
          ! (printf x > board.md)
          ! (printf x > not-a-deliverable)
          printf 'allowed' > deliverables/result
        "#,
        ]);
        let cmd =
            crate::adapter::role_command(cmd, "opencode", &config, &room, &role, || Ok(vec![]))?;
        spawn(cmd, Duration::from_secs(5), |_| Ok(()))?.ensure_success("intern role mounts")?;
        assert_eq!(
            fs::read_to_string(root.join("deliverables/result"))?,
            "allowed"
        );
        assert!(!root.join(".git/illegal").exists());
        Ok(())
    }

    /// A folder that is not a Git repository gets an empty read-only `.git` from the sandbox:
    /// a writing agent cannot make a repository whose configuration host Git would use.
    #[test]
    fn a_workspace_without_git_keeps_an_empty_read_only_git_folder() -> Result<()> {
        use crate::{adapter::Config, roles, room::Room, route::Settings};
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path().join("room"))?;
        let root = room.path();
        let mut probe = Command::new(BWRAP);
        probe.args(["--unshare-user", "--ro-bind", "/", "/", "--", "/bin/true"]);
        if !spawn(probe, Duration::from_secs(5), |_| Ok(()))
            .is_ok_and(|output| output.status.success())
        {
            return Ok(());
        }
        let settings = Settings::load(root)?;
        let policy = roles::Policy::load(&room)?;
        let role = settings.resolve_adapter_role(
            &room,
            &policy,
            "codex",
            "codex",
            Some("junior"),
            false,
        )?;
        let config = Config {
            home: temp.path().to_owned(),
            ..Config::default()
        };
        let mut cmd = roomia_platform::shell::posix();
        cmd.args([
            "-c",
            r#"
          set -eu
          ! (printf x > .git/config)
          ! mkdir -p .git/info
          ! rmdir .git
          ! mv .git moved
          printf done > work.txt
          # The folder itself made into a repository without .git (bare).
          mkdir objects refs
          printf 'ref: refs/heads/main\n' > HEAD
          printf '[core]\n\tworktree = %s\n\tbare = false\n' "$PWD" > config
        "#,
        ]);
        let cmd = crate::adapter::role_command(cmd, "codex", &config, &room, &role, || Ok(vec![]))?;
        spawn(cmd, Duration::from_secs(5), |_| Ok(()))?
            .ensure_success("junior in a plain folder")?;
        assert_eq!(fs::read_to_string(root.join("work.txt"))?, "done");
        assert_eq!(fs::read_dir(root.join(".git"))?.count(), 0);
        // Host Git does not take the folder for a repository.
        let found = roomia_platform::programs::git()
            .current_dir(root)
            .args(["rev-parse", "--git-dir"])
            .output()?;
        assert!(!found.status.success(), "{found:?}");
        Ok(())
    }

    // Exercise the wrapper and the production timeout together.
    /// The sandbox hides /run and the session bus; a CLI with its login in the keyring gets only
    /// the Secret Service, through a real gnome-keyring on a private bus. CI sets
    /// ROOMIA_REQUIRE_KEYRING_TEST so a missing tool fails instead of skipping.
    #[test]
    fn the_sandbox_hides_run_and_the_bus_and_hands_over_only_the_keyring() -> Result<()> {
        use crate::{adapter::Config, roles, room::Room, route::Settings};
        const CHILD: &str = "ROOMIA_KEYRING_TEST_CHILD";
        const NAME: &str = "platform::linux::tests::the_sandbox_hides_run_and_the_bus_and_hands_over_only_the_keyring";
        if std::env::var_os(CHILD).is_none() {
            let required = std::env::var_os("ROOMIA_REQUIRE_KEYRING_TEST")
                .is_some_and(|value| !value.is_empty());
            let dirs = roomia_platform::programs::install_dirs();
            let missing: Vec<_> = [
                "dbus-run-session",
                "dbus-send",
                "gnome-keyring-daemon",
                "secret-tool",
                "xdg-dbus-proxy",
            ]
            .into_iter()
            .filter(|name| roomia_platform::programs::find(name, &dirs).is_none())
            .collect();
            let userns = Command::new(BWRAP)
                .args(["--unshare-user", "--ro-bind", "/", "/", "--", "/bin/true"])
                .output()
                .is_ok_and(|output| output.status.success());
            if !missing.is_empty() || !userns {
                assert!(
                    !required,
                    "keyring test cannot run: {missing:?}, userns {userns}"
                );
                eprintln!("skipping keyring test: missing {missing:?}, userns {userns}");
                return Ok(());
            }
            let home = crate::sandbox_fixture_dir()?;
            let runtime = home.path().join("run");
            fs::create_dir(&runtime)?;
            fs::set_permissions(
                &runtime,
                std::os::unix::fs::PermissionsExt::from_mode(0o700),
            )?;
            let output = Command::new("dbus-run-session")
                .args(["--", "sh", "-c"])
                .arg(
                    r#"set -e
echo -n pw | gnome-keyring-daemon --unlock --components=secrets >/dev/null
printf gho_testtoken1 | secret-tool store --label=c service copilot-cli account https://github.com:me
printf other-secret | secret-tool store --label=o service roomia-test account me
exec "$@""#,
                )
                .arg("sh")
                .arg(std::env::current_exe()?)
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, "1")
                .env("HOME", home.path())
                // Without this the daemon opens the real keyring and takes `pw` as its password.
                .env("XDG_DATA_HOME", home.path().join("share"))
                .env("XDG_CONFIG_HOME", home.path().join(".config"))
                .env("XDG_STATE_HOME", home.path().join(".local/state"))
                .env("XDG_CACHE_HOME", home.path().join(".cache"))
                .env("XDG_RUNTIME_DIR", &runtime)
                // Tokens in the caller's environment, which must not reach Copilot.
                .env("COPILOT_GITHUB_TOKEN", "gho_callerstoken")
                .env("GH_TOKEN", "ghp_classic")
                .env("GITHUB_TOKEN", "ghp_classic")
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            // The child must have run this test, not matched nothing and passed.
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }

        // A Copilot call gets no token from roomia, neither from the keyring nor from the
        // caller's environment: the CLI in the sandbox fetches its own login through the proxy.
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let fixture = crate::sandbox_fixture_dir()?;
        let room = Room::init(fixture.path().join("room"))?;
        let settings = Settings::load(room.path())?;
        let policy = roles::Policy::load(&room)?;
        let role = settings.resolve_adapter_role(
            &room,
            &policy,
            "copilot",
            "copilot",
            Some("junior"),
            false,
        )?;
        let config = Config {
            home: home.clone(),
            ..Config::default()
        };
        let mut cmd = roomia_platform::shell::posix();
        cmd.args([
            "-c",
            r#"
          set -eu
          test -z "${COPILOT_GITHUB_TOKEN-}${GH_TOKEN-}${GITHUB_TOKEN-}"
          test "$(secret-tool lookup service copilot-cli)" = gho_testtoken1
        "#,
        ]);
        let cmd =
            crate::adapter::role_command(cmd, "copilot", &config, &room, &role, || Ok(vec![]))?;
        assert!(
            !cmd.get_envs()
                .any(|(key, value)| key == "COPILOT_GITHUB_TOKEN" && value.is_some())
        );
        spawn(cmd, Duration::from_secs(30), |_| Ok(()))?
            .ensure_success("copilot reads its own login")?;

        let host = |args: &[&str]| -> String {
            let output = Command::new("dbus-send")
                .args(["--session", "--print-reply", "--dest=org.freedesktop.DBus"])
                .args(["/org/freedesktop/DBus", "org.freedesktop.DBus.ListNames"])
                .args(args)
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        assert!(host(&[]).contains("org.gnome.keyring"));
        let docker = Path::new("/run/docker.sock").exists();

        let workspace = crate::sandbox_fixture_dir()?;
        let room = workspace.path().join(".roomia");
        fs::create_dir_all(&room)?;
        let routing = room.join("routing.toml");
        fs::write(&routing, "")?;
        let run = |keyring: bool, script: &str| -> Result<String> {
            let wrap = prepare_sandbox(
                &room,
                workspace.path(),
                SandboxPolicy {
                    routing: &routing,
                    role: None,
                    hooks: None,
                    native: false,
                    keyring,
                    cli: None,
                },
                HomeMounts {
                    home: &home,
                    mode: SandboxHome::Real,
                    hide: &[],
                },
                &Command::new("sh"),
                || Ok(vec![]),
            )?;
            let mut shell = roomia_platform::shell::posix();
            shell
                .args(["-c", script])
                .env(
                    "DBUS_SESSION_BUS_ADDRESS",
                    std::env::var_os("DBUS_SESSION_BUS_ADDRESS").unwrap(),
                )
                .env(
                    "XDG_RUNTIME_DIR",
                    std::env::var_os("XDG_RUNTIME_DIR").unwrap(),
                );
            let output = wrap(shell).output()?;
            ensure!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        };
        let list = "dbus-send --session --print-reply --dest=org.freedesktop.DBus \
                    /org/freedesktop/DBus org.freedesktop.DBus.ListNames";

        // Without the keyring: no bus at all, an empty runtime folder, no Docker socket.
        let plain = run(
            false,
            &format!(
                r#"set -e
test -z "$DBUS_SESSION_BUS_ADDRESS"
test "$XDG_RUNTIME_DIR" = /run/user/$(id -u)
test -z "$(ls -A "$XDG_RUNTIME_DIR")"
test ! -e /run/docker.sock
test ! -e /var/run/docker.sock
if secret-tool lookup service roomia-test 2>/dev/null; then exit 1; fi
if {list} 2>/dev/null; then exit 1; fi
ls -A /run"#
            ),
        )?;
        let host_run: std::collections::BTreeSet<_> = fs::read_dir("/run")?
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        for name in plain.lines() {
            let path = Path::new("/run").join(name);
            assert!(
                ["user", "lock", "wrappers"].contains(&name)
                    || fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_symlink())
                    || run_files_in_etc()
                        .iter()
                        .any(|file| file.starts_with(&path)),
                "host /run entry {name} reached the sandbox"
            );
        }
        assert!(host_run.len() > plain.lines().count() || !docker);

        // With it: the keyring works and the bus shows nothing else.
        let names = run(
            true,
            &format!(
                r#"set -e
test "$(ls -A "$XDG_RUNTIME_DIR")" = bus
test "$(secret-tool lookup service roomia-test)" = other-secret
printf saved | secret-tool store --label=n service roomia-saved account me
test "$(secret-tool lookup service roomia-saved)" = saved
if secret-tool clear service roomia-test 2>/dev/null; then exit 1; fi
for call in org.freedesktop.Secret.Service.LockService org.gnome.keyring.Daemon.GetEnvironment; do
  if dbus-send --session --print-reply --dest=org.freedesktop.secrets /org/freedesktop/secrets $call 2>/dev/null; then exit 1; fi
done
if dbus-send --session --print-reply --dest=org.freedesktop.secrets \
  /org/freedesktop/secrets/collection/login org.freedesktop.Secret.Collection.Delete 2>/dev/null; then exit 1; fi
test "$(secret-tool lookup service roomia-test)" = other-secret
{list}"#
            ),
        )?;
        let names: Vec<_> = names
            .lines()
            .filter_map(|line| line.trim().strip_prefix("string "))
            .collect();
        assert!(names.contains(&"\"org.freedesktop.secrets\""), "{names:?}");
        assert!(
            names.iter().all(|name| name.starts_with("\":")
                || ["\"org.freedesktop.DBus\"", "\"org.freedesktop.secrets\""].contains(name)),
            "{names:?}"
        );
        Ok(())
    }

    /// A CLI installed inside its own writable state (Cursor's `agent` in `~/.grok/bin`) can't
    /// replace itself from the sandbox, while its other state stays writable.
    #[test]
    fn an_agent_cannot_replace_its_own_cli() -> Result<()> {
        let userns = Command::new(BWRAP)
            .args(["--unshare-user", "--ro-bind", "/", "/", "--", "/bin/true"])
            .output()
            .is_ok_and(|output| output.status.success());
        if !userns {
            eprintln!("skipping: bubblewrap cannot create user namespaces here");
            return Ok(());
        }
        let home = crate::sandbox_fixture_dir()?;
        // Cursor's layout: PATH's ~/.local/bin/agent links to ~/.grok/bin/agent-host, and that to
        // ../downloads/agent-host-…, with its runtime beside it, its sessions in ~/.grok and its
        // background service's lock in ~/.grok/agent-host.
        let grok = home.path().join(".grok");
        let downloads = grok.join("downloads");
        let bin = home.path().join(".local/bin");
        for dir in ["downloads", "runtime", "bin", "agent-host"] {
            fs::create_dir_all(grok.join(dir))?;
        }
        fs::create_dir_all(&bin)?;
        let agent = downloads.join("agent-host-2");
        fs::write(
            &agent,
            "#!/bin/sh\nset -e\nreal=$(readlink -f \"$0\")\n\
             if (echo pwned >> \"$real\") 2>/dev/null; then exit 1; fi\n\
             if (: > \"$(dirname \"$real\")/planted\") 2>/dev/null; then exit 2; fi\n\
             if (: > \"$(dirname \"$real\")/../runtime/planted\") 2>/dev/null; then exit 3; fi\n\
             if (: > \"$(dirname \"$real\")/../bin/planted\") 2>/dev/null; then exit 4; fi\n\
             echo lock > \"$(dirname \"$real\")/../agent-host/daemon.lock\"\n\
             echo session > \"$(dirname \"$real\")/../session\"\n",
        )?;
        crate::make_test_program(&agent)?;
        let link = grok.join("bin/agent-host");
        std::os::unix::fs::symlink("../downloads/agent-host-2", &link)?;
        std::os::unix::fs::symlink(&link, bin.join("agent"))?;
        let script = fs::read_to_string(&agent)?;
        let workspace = home.path().join("project");
        let room = workspace.join(".roomia");
        fs::create_dir_all(&room)?;
        let routing = room.join("routing.toml");
        fs::write(&routing, "")?;
        let mut cmd = Command::new("agent");
        cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        let wrap = prepare_sandbox(
            &room,
            &workspace,
            SandboxPolicy {
                routing: &routing,
                role: None,
                hooks: None,
                native: false,
                keyring: false,
                cli: Some("cursor"),
            },
            HomeMounts {
                home: home.path(),
                mode: SandboxHome::Real,
                hide: &[],
            },
            &cmd,
            || Ok(vec![roomia_platform::fs::canonicalize(&grok)?]),
        )?;
        let output = wrap(cmd).output()?;
        assert!(
            output.status.success(),
            "{:?} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read_to_string(&agent)?, script);
        assert!(!downloads.join("planted").exists());
        assert!(!grok.join("runtime/planted").exists());
        assert!(!grok.join("bin/planted").exists());
        let lock = grok.join("agent-host/daemon.lock");
        assert_eq!(fs::read_to_string(lock)?, "lock\n");
        assert_eq!(fs::read_to_string(grok.join("session"))?, "session\n");
        Ok(())
    }

    /// A link in a folder the agent writes stays as the user made it, and so does what it leads
    /// to, also where a native provider has the whole root writable.
    #[test]
    fn a_linked_configuration_and_its_link_cannot_be_changed() -> Result<()> {
        use std::os::unix::fs::symlink;

        use crate::{roles::Policy, room::Room, route::Settings};

        if find_bwrap().is_none() || !userns_works() {
            eprintln!("skipping: bubblewrap can't start here");
            return Ok(());
        }
        let home = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(home.path())?;
        let (account, dots) = (base.join(".codex"), base.join("dotfiles"));
        let workspace = base.join("project");
        fs::create_dir_all(&account)?;
        fs::create_dir_all(&workspace)?;
        fs::create_dir_all(dots.join("skills"))?;
        // Shared with another CLI, whose folder the sandbox hides.
        fs::create_dir(base.join(".claude"))?;
        fs::write(base.join(".claude/CLAUDE.md"), "real")?;
        fs::write(dots.join("hooks.json"), "{}")?;
        symlink("dotfiles", base.join("shared"))?;
        symlink("../.claude/CLAUDE.md", account.join("AGENTS.md"))?;
        symlink(dots.join("skills"), account.join("skills"))?;
        symlink(base.join("shared/hooks.json"), account.join("hooks.json"))?;
        let room = Room::init_with_workspace(workspace.join(".roomia"), Some(&workspace))?;
        let routing = room.path().join("routing.toml");
        let settings = Settings::load(room.path())?;
        let policy = Policy::load(&room)?;
        let senior = settings.resolve_adapter_role(
            &room,
            &policy,
            "codex",
            "codex",
            Some("senior"),
            true,
        )?;
        let script = "cd \"$1\"; test \"$(cat AGENTS.md)\" = real || exit 9\n\
             for c in 'rm -f AGENTS.md' 'mv AGENTS.md moved' 'rm -f skills' 'mv hooks.json moved' \
             'echo x >> AGENTS.md' 'touch skills/new' 'rm -f ../shared' 'mv ../.claude ../gone' \
             'mv ../dotfiles ../elsewhere' 'mv ../.codex ../other'; do\n\
             if (eval \"$c\") 2>/dev/null; then echo \"$c\"; fi\ndone\n\
             echo session > session";
        for role in [None, Some(&senior)] {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script, "sh"]).arg(&account);
            let wrap = prepare_sandbox(
                room.path(),
                &workspace,
                SandboxPolicy {
                    routing: &routing,
                    role,
                    hooks: None,
                    native: true,
                    keyring: false,
                    cli: Some("codex"),
                },
                HomeMounts {
                    home: &base,
                    mode: SandboxHome::HideSecrets,
                    hide: &[],
                },
                &cmd,
                || Ok(vec![account.clone()]),
            )?;
            let output = wrap(cmd).output()?;
            assert!(
                output.status.success(),
                "{:?} {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&output.stdout), "");
            assert_eq!(fs::read_to_string(account.join("AGENTS.md"))?, "real");
            assert_eq!(fs::read_to_string(account.join("session"))?, "session\n");
            assert_eq!(fs::read_link(base.join("shared"))?, Path::new("dotfiles"));
            fs::remove_file(account.join("session"))?;
        }
        Ok(())
    }

    #[test]
    fn the_preflight_reports_accepted_and_refused_links() -> Result<()> {
        use std::os::unix::fs::symlink;

        use crate::{adapter::Config, room::Room};

        if find_bwrap().is_none() || !userns_works() {
            eprintln!("skipping: bubblewrap can't start here");
            return Ok(());
        }
        let fixture = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let (account, workspace) = (base.join(".codex"), base.join("project"));
        fs::create_dir(&account)?;
        fs::create_dir(&workspace)?;
        let room = Room::init_with_workspace(workspace.join(".roomia"), Some(&workspace))?;
        let config = Config {
            home: base.clone(),
            config_dir: Some(account.clone()),
            ..Config::default()
        };
        let check = || super::super::links::inspect(&room, "codex", &config, None);
        assert!(check()?.is_empty());
        let target = base.join("AGENTS.md");
        fs::write(&target, "")?;
        let link = account.join("AGENTS.md");
        symlink(&target, &link)?;
        assert_eq!(
            check()?,
            [format!(
                "{} -> {} (read-only for the agent)",
                link.display(),
                target.display()
            )]
        );
        fs::write(workspace.join("AGENTS.md"), "")?;
        fs::remove_file(&link)?;
        symlink(workspace.join("AGENTS.md"), &link)?;
        let error = check().expect_err("into the workspace");
        assert!(
            error.to_string().contains("is a symbolic link"),
            "{error:#}"
        );
        // Only reads: nothing was made in the account.
        assert_eq!(fs::read_dir(&account)?.count(), 1);
        Ok(())
    }

    #[test]
    fn a_link_into_the_workspace_or_to_a_secret_refuses_the_sandbox() -> Result<()> {
        let home = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(home.path())?;
        let account = base.join(".codex");
        let workspace = base.join("project");
        let room = workspace.join(".roomia");
        for dir in [&account, &room, &base.join(".ssh")] {
            fs::create_dir_all(dir)?;
        }
        let routing = room.join("routing.toml");
        fs::write(&routing, "")?;
        fs::write(workspace.join("AGENTS.md"), "")?;
        fs::write(base.join(".ssh/key"), "")?;
        for (name, target) in [
            ("AGENTS.md", workspace.join("AGENTS.md")),
            ("config.toml", base.join(".ssh/key")),
        ] {
            let link = account.join(name);
            let _ = fs::remove_file(&link);
            std::os::unix::fs::symlink(&target, &link)?;
            let cmd = Command::new("true");
            let result = prepare_sandbox(
                &room,
                &workspace,
                SandboxPolicy {
                    routing: &routing,
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: Some("codex"),
                },
                HomeMounts {
                    home: &base,
                    mode: SandboxHome::HideSecrets,
                    hide: &[],
                },
                &cmd,
                || Ok(vec![account.clone()]),
            );
            let error = result.err().expect("the link is refused");
            assert!(error.is::<super::super::Refused>(), "{error:#}");
            assert!(
                error.to_string().contains("is a symbolic link"),
                "{error:#}"
            );
            fs::remove_file(&link)?;
            fs::write(&link, "")?;
        }
        Ok(())
    }

    #[test]
    fn a_link_or_target_changed_after_the_check_does_not_start() -> Result<()> {
        use std::os::unix::fs::symlink;

        use super::super::links::{Kind, follow};

        if !userns_works() {
            eprintln!("skipping: user namespaces can't start here");
            return Ok(());
        }
        let fixture = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let (link, target, other) = (base.join("link"), base.join("target"), base.join("other"));
        fs::write(&target, "")?;
        fs::write(&other, "")?;
        symlink(&target, &link)?;
        let linked = follow(&link, Kind::File)?.context("a link")?;
        let run = || {
            let mut cmd = Command::new("/bin/true");
            Pins::new(std::slice::from_ref(&linked))?.attach(&mut cmd);
            anyhow::Ok(cmd.status())
        };
        assert!(run()??.success());
        fs::remove_file(&link)?;
        symlink(&other, &link)?;
        assert!(run()?.is_err(), "repointed link");
        fs::remove_file(&link)?;
        symlink(&target, &link)?;
        fs::rename(&other, &target)?;
        assert!(run()?.is_err(), "replaced target");
        Ok(())
    }

    /// #341: Devin's program and the state it writes share `~/.local/share/devin/cli`. The state
    /// is writable, the program and the plugins are not, and `cli` can't be swapped for another.
    #[test]
    fn devin_writes_its_state_beside_its_read_only_program() -> Result<()> {
        let home = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(home.path())?;
        let data = base.join(".local/share/devin");
        let cli = data.join("cli");
        let (versions, plugins) = (cli.join("_versions"), cli.join("plugins_cache"));
        let bin = base.join(".local/bin");
        let workspace = base.join("project");
        let room = workspace.join(".roomia");
        for dir in [&versions.join("1/bin"), &cli.join("logs"), &bin, &room] {
            fs::create_dir_all(dir)?;
        }
        // The adapter makes the missing plugin folder.
        assert_eq!(
            crate::adapters::devin::state_dirs(&base)?,
            std::slice::from_ref(&data)
        );
        let program = versions.join("1/bin/devin");
        fs::write(
            &program,
            "#!/bin/sh\nset -e\nreal=$(readlink -f \"$0\")\ncli=${real%/_versions/*}\n\
             echo log > \"$cli/logs/today\"\n\
             mkdir \"$cli/locks\"\necho lock > \"$cli/locks/session\"\n\
             if (: > \"$cli/_versions/planted\") 2>/dev/null; then exit 1; fi\n\
             if mv \"$cli/_versions\" \"$cli/old\" 2>/dev/null; then exit 2; fi\n\
             if mv \"$cli\" \"$cli-old\" 2>/dev/null; then exit 3; fi\n\
             if (: > \"$cli/plugins_cache/planted\") 2>/dev/null; then exit 4; fi\n",
        )?;
        crate::make_test_program(&program)?;
        std::os::unix::fs::symlink("1", versions.join("current"))?;
        std::os::unix::fs::symlink(versions.join("current/bin/devin"), bin.join("devin"))?;
        let routing = room.join("routing.toml");
        fs::write(&routing, "")?;
        let policy = SandboxPolicy {
            routing: &routing,
            role: None,
            hooks: None,
            native: false,
            keyring: false,
            cli: Some("devin"),
        };
        let mounts = || HomeMounts {
            home: &base,
            mode: SandboxHome::Real,
            hide: &[],
        };
        let mut cmd = Command::new("devin");
        cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));

        // The arguments: state folder and `cli` writable, then program and plugins read-only.
        let mut writable = vec![data.clone()];
        let state = state_mounts(policy, &cmd, &writable)?;
        writable.extend(state.pinned.iter().cloned());
        let mut wrapper = sandbox_command(&room, &workspace, policy, mounts(), &writable)?;
        last_mounts(&mut wrapper, &state, Vec::new())?;
        let args: Vec<_> = wrapper.get_args().collect();
        let below: Vec<_> = args
            .windows(3)
            .filter(|mount| Path::new(mount[2]).starts_with(&data) && mount[1] == mount[2])
            .map(|mount| (mount[0], Path::new(mount[2])))
            .collect();
        assert_eq!(
            below,
            [
                (OsStr::new("--bind"), data.as_path()),
                (OsStr::new("--bind"), cli.as_path()),
                (OsStr::new("--ro-bind"), versions.as_path()),
                (OsStr::new("--ro-bind"), plugins.as_path()),
            ]
        );

        let userns = Command::new(BWRAP)
            .args(["--unshare-user", "--ro-bind", "/", "/", "--", "/bin/true"])
            .output()
            .is_ok_and(|output| output.status.success());
        if !userns {
            eprintln!("skipping the run: bubblewrap cannot create user namespaces here");
            return Ok(());
        }
        let wrap = prepare_sandbox(&room, &workspace, policy, mounts(), &cmd, || {
            Ok(vec![data.clone()])
        })?;
        let output = wrap(cmd).output()?;
        assert!(
            output.status.success(),
            "{:?} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read_to_string(cli.join("logs/today"))?, "log\n");
        assert_eq!(fs::read_to_string(cli.join("locks/session"))?, "lock\n");
        assert!(!versions.join("planted").exists());
        assert!(!plugins.join("planted").exists());
        Ok(())
    }

    #[test]
    fn sandbox_limits_writes_and_kills_descendants_on_timeout() -> Result<()> {
        let mut probe = Command::new(BWRAP);
        probe.args([
            "--unshare-user",
            "--disable-userns",
            "--unshare-pid",
            "--ro-bind",
            "/",
            "/",
            "--",
            "/bin/true",
        ]);
        if let Err(error) = spawn(probe, Duration::from_secs(5), |_| Ok(()))
            .and_then(|output| output.ensure_success("bubblewrap"))
        {
            eprintln!("skipping bubblewrap integration test: {error:#}");
            return Ok(());
        }

        // Keep the fake home outside the private /tmp so its cache is visible read-only.
        let home = crate::sandbox_fixture_dir()?;
        let cache = home.path().join(".cache");
        let tool_cache = cache.join("opencode");
        fs::create_dir_all(&tool_cache)?;
        let temp = crate::sandbox_fixture_dir()?;
        let outside = temp.path().join("roomia-sbx-test.txt");
        let workspace = temp.path().join("workspace");
        let room = workspace.join(".roomia");
        fs::create_dir_all(&room)?;
        let policy = room.join("routing.toml");
        fs::write(&policy, "trusted policy")?;
        fs::write(home.path().join("host-only"), "")?;
        let wrap = |cmd| -> Result<_> {
            Ok(prepare_sandbox(
                &room,
                &workspace,
                SandboxPolicy {
                    routing: &policy,
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: None,
                },
                HomeMounts {
                    home: home.path(),
                    mode: SandboxHome::Private,
                    hide: &[],
                },
                &cmd,
                || Ok(vec![tool_cache.clone()]),
            )?(cmd))
        };
        let mut shell = roomia_platform::shell::posix();
        shell
            .args([
                "-c",
                r#"set -e
test "$PWD" = "$1"
test ! -e "$2"
test -d "$HOME/.cache"
if (echo changed > .roomia/routing.toml); then exit 1; fi
echo hi > inside.txt
echo hi > .roomia/deliverable.txt
echo hi > "$HOME/.cache/opencode/state"
echo hi > "$3""#,
                "sh",
            ])
            .arg(&workspace)
            .arg(home.path().join("host-only"))
            .arg(&outside)
            .env("HOME", home.path());
        let output = spawn(wrap(shell)?, Duration::from_secs(5), |_| Ok(()))?;
        assert!(!output.status.success());
        assert_eq!(fs::read_to_string(workspace.join("inside.txt"))?, "hi\n");
        assert_eq!(fs::read_to_string(room.join("deliverable.txt"))?, "hi\n");
        assert!(!room.join("inside.txt").exists());
        assert_eq!(fs::read_to_string(tool_cache.join("state"))?, "hi\n");
        assert!(!outside.exists());
        assert_eq!(fs::read_to_string(&policy)?, "trusted policy");

        let mut shell = roomia_platform::shell::posix();
        shell.args([
            "-c",
            r#"(/bin/sleep 2; echo survived > escaped) & echo ready; wait"#,
        ]);
        let mut ready = false;
        let result = spawn(wrap(shell)?, Duration::from_secs(1), |line| {
            ready |= line == b"ready\n";
            Ok(())
        });
        assert!(matches!(result, Err(error) if error.to_string().contains("timed out")));
        assert!(ready);
        std::thread::sleep(Duration::from_secs(2));
        assert!(!workspace.join("escaped").exists());
        Ok(())
    }
}

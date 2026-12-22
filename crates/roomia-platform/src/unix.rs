//! The Unix implementation. Linux adds `/proc` and pidfd support (see `linux.rs`); other Unix
//! systems fall back to `ps` and report what they cannot do.

use std::{
    borrow::Cow,
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Write},
    os::{
        fd::FromRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::atomic::{AtomicI32, AtomicUsize, Ordering},
};

use crate::process::{ProcInfo, Stop};

// ---- process ----

#[cfg(target_os = "linux")]
pub(crate) fn birth(pid: u32) -> Option<u64> {
    crate::linux::birth(pid)
}

#[cfg(target_os = "macos")]
pub(crate) fn birth(pid: u32) -> Option<u64> {
    crate::macos::birth(pid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn birth(_pid: u32) -> Option<u64> {
    None
}

pub(crate) fn is_running(pid: u32, birth_time: Option<u64>) -> bool {
    if let Some(current) = birth(pid) {
        return birth_time.is_none_or(|birth| birth == current);
    }
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux::alive(pid)
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::alive(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Command::new("ps")
            .args(["-p", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn command_line(pid: u32) -> Option<Vec<OsString>> {
    crate::linux::command_line(pid)
}

#[cfg(target_os = "macos")]
pub(crate) fn command_line(pid: u32) -> Option<Vec<OsString>> {
    crate::macos::command_line(pid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn command_line(_pid: u32) -> Option<Vec<OsString>> {
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn environment(pid: u32) -> io::Result<Vec<OsString>> {
    crate::linux::environment(pid)
}

#[cfg(target_os = "macos")]
pub(crate) fn environment(pid: u32) -> io::Result<Vec<OsString>> {
    crate::macos::environment(pid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn environment(_pid: u32) -> io::Result<Vec<OsString>> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(target_os = "linux")]
pub(crate) fn terminal(pid: u32) -> io::Result<crate::process::Terminal> {
    crate::linux::terminal(pid)
}

#[cfg(target_os = "macos")]
pub(crate) fn terminal(pid: u32) -> io::Result<crate::process::Terminal> {
    crate::macos::terminal(pid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn terminal(_pid: u32) -> io::Result<crate::process::Terminal> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(target_os = "linux")]
pub(crate) fn list() -> Vec<ProcInfo> {
    crate::linux::list()
}

#[cfg(target_os = "macos")]
pub(crate) fn list() -> Vec<ProcInfo> {
    crate::macos::list()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn list() -> Vec<ProcInfo> {
    Vec::new()
}

impl Stop {
    #[cfg(not(target_os = "linux"))]
    fn number(self) -> i32 {
        match self {
            Self::Hangup => libc::SIGHUP,
            Self::Terminate => libc::SIGTERM,
            Self::Kill => libc::SIGKILL,
        }
    }
}

/// The one guard every group signal goes through. Refuses pid <= 1 and the caller's own or
/// parent's process group, and says why, so a stale or zero pid can never reach the leader.
pub(crate) fn checked_group(pid: i64) -> io::Result<libc::pid_t> {
    let refuse = |why: &str| {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to signal process group {pid}: {why}"),
        ))
    };
    if pid <= 1 {
        return refuse("a process group id must be greater than 1");
    }
    let Ok(group) = libc::pid_t::try_from(pid) else {
        return refuse("it does not fit a process id");
    };
    // SAFETY: plain system calls without pointers.
    let (own, parent) = unsafe { (libc::getpgrp(), libc::getpgid(libc::getppid())) };
    if group == own {
        return refuse("it is roomia's own process group");
    }
    if group == parent {
        return refuse("it is the parent process's group (the leader's terminal)");
    }
    Ok(group)
}

fn signal_group(pid: u32, signal: i32) -> io::Result<()> {
    let pid = checked_group(i64::from(pid))?;
    // SAFETY: plain system call.
    if unsafe { libc::killpg(pid, signal) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(crate) fn kill_group(pid: u32, stop: Stop) -> io::Result<()> {
    signal_group(pid, stop.number())
}

/// See [`crate::process::kill_descendants`].
pub(crate) fn kill_descendants(root: u32) -> io::Result<()> {
    let own = std::process::id();
    let is_child = |info: &ProcInfo| info.pid == root && info.parent == own;
    if root <= 1 || !list().iter().any(is_child) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("process {root} is not a child of this process"),
        ));
    }
    // Stop each level before listing the next. A stopped process starts nothing more and reaps
    // no child, so the ids found under it stay taken until the signals below (unless it ignores
    // SIGCHLD, which lets the kernel free them as soon as the child exits).
    signal_process(root, libc::SIGSTOP);
    let mut tree = vec![root];
    loop {
        let below = |info: &ProcInfo| tree.contains(&info.parent) && !tree.contains(&info.pid);
        let found: Vec<u32> = list()
            .into_iter()
            .filter(below)
            .map(|info| info.pid)
            .collect();
        if found.is_empty() {
            break;
        }
        for &pid in &found {
            signal_process(pid, libc::SIGSTOP);
        }
        tree.extend(found);
    }
    // The deepest first, while each one's parent is still there to hold its id.
    for &pid in tree[1..].iter().rev() {
        // A group is named after the process that made it, so this one, if it exists, is the
        // tree's own. It also holds children whose parent exited, which the tree does not show.
        let _ = signal_group(pid, libc::SIGKILL);
        signal_process(pid, libc::SIGKILL);
    }
    Ok(())
}

pub(crate) fn stop_process(pid: u32, stop: Stop) -> bool {
    signal_process(pid, stop.number())
}

pub(crate) fn pid_is_running(pid: u32) -> bool {
    // Signal 0 also succeeds for zombies. Check our children without consuming their status.
    signal_process(pid, 0) && !exited_child(pid)
}

fn signal_process(pid: u32, signal: i32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: kill takes plain integers. A positive PID targets a single process.
    pid > 0 && unsafe { libc::kill(pid, signal) == 0 }
}

fn exited_child(pid: u32) -> bool {
    let id = pid as libc::id_t;
    // SAFETY: an all-zero siginfo_t is valid plain data. waitid only writes into it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: info is a valid, writable siginfo_t for the whole call.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            id,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // With WNOHANG and no exited child, the call succeeds and leaves info zeroed.
    result == 0 && info.si_signo == libc::SIGCHLD
}

pub(crate) fn prepare_group(cmd: &mut Command) {
    cmd.process_group(0);
}

pub(crate) fn detach(cmd: &mut Command) {
    // setsid is async signal safe between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        })
    };
}

pub(crate) fn exec_replace(mut cmd: Command) -> io::Error {
    cmd.exec()
}

static SHUTDOWN: AtomicUsize = AtomicUsize::new(0);

extern "C" fn run_shutdown(_: libc::c_int) {
    let handler = SHUTDOWN.load(Ordering::Relaxed);
    if handler != 0 {
        // SAFETY: only `on_shutdown` stores here, and it stores a valid `fn()`.
        let handler = unsafe { std::mem::transmute::<usize, fn()>(handler) };
        handler();
    }
}

pub(crate) fn on_shutdown(handler: fn()) -> io::Result<()> {
    SHUTDOWN.store(handler as usize, Ordering::Relaxed);
    // The handler only runs caller-chosen async-signal-safe code. Children get the default
    // handlers on exec.
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: plain sigaction call with a zeroed, then filled, structure.
        let result = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = run_shutdown as extern "C" fn(libc::c_int) as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut())
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

static CHILD: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward(signal: libc::c_int) {
    let pid = CHILD.load(Ordering::Relaxed);
    if pid > 0 {
        // SAFETY: kill is async-signal-safe.
        unsafe {
            libc::kill(pid, signal);
        }
    }
}

extern "C" fn ignore(_: libc::c_int) {}

/// Catch (not ignore) the signals, so the CLI starts with their default actions: caught
/// signals are reset by exec, ignored ones would be inherited. A signal this process
/// inherited as ignored stays ignored, as the CLI had it before.
pub(crate) fn install_forwarding() -> io::Result<()> {
    for (signal, handler) in [
        (libc::SIGINT, ignore as extern "C" fn(libc::c_int)),
        (libc::SIGQUIT, ignore),
        (libc::SIGHUP, forward),
        (libc::SIGTERM, forward),
    ] {
        // SAFETY: plain sigaction calls with zeroed, then filled, structures.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut old) != 0
                || old.sa_sigaction == libc::SIG_IGN
            {
                continue;
            }
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handler as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
    Ok(())
}

pub(crate) fn forward_stop_to(child: u32) -> io::Result<()> {
    CHILD.store(i32::try_from(child).unwrap_or(0), Ordering::Relaxed);
    Ok(())
}

pub(crate) fn freeze(pid: u32) -> io::Result<()> {
    if pid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "process group must be positive",
        ));
    }
    signal_group(pid, libc::SIGSTOP)
}

pub(crate) fn thaw(pid: u32) -> io::Result<()> {
    if pid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "process group must be positive",
        ));
    }
    signal_group(pid, libc::SIGCONT)
}

pub(crate) fn exit_signal(status: &ExitStatus) -> Option<i32> {
    status.signal()
}

pub(crate) fn take_terminal(cmd: &mut Command) {
    // SAFETY: only async-signal-safe calls (setsid, ioctl) run between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

// ---- pty ----

pub(crate) fn open_pty(rows: u16, cols: u16) -> io::Result<crate::pty::Pty> {
    let size = nix::pty::Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = nix::pty::openpty(Some(&size), None).map_err(io::Error::from)?;
    Ok(crate::pty::Pty {
        master: File::from(pty.master),
        slave: File::from(pty.slave),
    })
}

// ---- crash ----

pub(crate) fn page_bytes() -> io::Result<u64> {
    // SAFETY: sysconf has no preconditions.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    Ok(u64::try_from(size).ok().filter(|s| *s > 0).unwrap_or(4096))
}

pub(crate) fn register_exit(callback: extern "C" fn()) -> io::Result<()> {
    // SAFETY: registers a plain extern "C" function with no arguments.
    if unsafe { libc::atexit(callback) } == 0 {
        Ok(())
    } else {
        Err(io::Error::other("could not register the exit hook"))
    }
}

pub(crate) fn redirect_stderr(copy: impl FnOnce(File, File) + Send + 'static) -> io::Result<()> {
    let mut fds = [0; 2];
    // SAFETY: plain libc calls on fds we own; failure paths return before any change sticks.
    let (read_end, saved) = unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        let saved = libc::dup(2);
        if saved < 0 || libc::dup2(fds[1], 2) < 0 {
            let error = io::Error::last_os_error();
            libc::close(fds[0]);
            libc::close(fds[1]);
            if saved >= 0 {
                libc::close(saved);
            }
            return Err(error);
        }
        libc::close(fds[1]);
        (fds[0], saved)
    };
    let spawned = std::thread::Builder::new()
        .name("stderr-log".into())
        .spawn(move || {
            // SAFETY: both fds were created above and are owned only by this thread now.
            let (input, terminal) =
                unsafe { (File::from_raw_fd(read_end), File::from_raw_fd(saved)) };
            copy(input, terminal);
        });
    if let Err(error) = spawned {
        // SAFETY: put the original stderr back.
        unsafe { libc::dup2(saved, 2) };
        return Err(error);
    }
    Ok(())
}

// ---- fs ----

pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

pub(crate) fn private_dir_permissions() -> Option<fs::Permissions> {
    Some(fs::Permissions::from_mode(0o700))
}

pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    // `mode` only applies on creation; an older file may have looser permissions.
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)
}

pub(crate) fn open_private_append(path: &Path, create: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .append(true)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    // `mode` only applies on creation; an older file may have looser permissions.
    if file.metadata()?.mode() & 0o177 != 0 {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

pub(crate) fn is_private(meta: &Metadata) -> bool {
    meta.mode() & 0o077 == 0
}

pub(crate) fn is_executable(_path: &Path, meta: &Metadata) -> bool {
    meta.is_file() && meta.permissions().mode() & 0o111 != 0
}

pub(crate) fn executable_name(stem: &str) -> Cow<'_, str> {
    Cow::Borrowed(stem)
}

pub(crate) fn set_executable(path: &Path) -> io::Result<()> {
    let mode = fs::metadata(path)?.permissions().mode();
    // Whoever can read it can run it.
    fs::set_permissions(
        path,
        fs::Permissions::from_mode(mode | ((mode & 0o444) >> 2)),
    )
}

pub(crate) fn open_nofollow(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

pub(crate) fn open_dir_nofollow(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
}

pub(crate) fn create_private(options: &mut OpenOptions) -> &mut OpenOptions {
    options.mode(0o600)
}

pub(crate) fn file_mode(meta: &Metadata) -> u32 {
    meta.mode()
}

pub(crate) fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

pub(crate) fn change_time(meta: &Metadata) -> (i64, i64) {
    (meta.ctime(), meta.ctime_nsec())
}

pub(crate) fn modified_time(meta: &Metadata) -> (i64, i64) {
    (meta.mtime(), meta.mtime_nsec())
}

pub(crate) fn os_str_to_bytes(text: &OsStr) -> Cow<'_, [u8]> {
    Cow::Borrowed(text.as_bytes())
}

pub(crate) fn file_key(meta: &Metadata) -> Option<(u64, u64)> {
    Some((meta.dev(), meta.ino()))
}

pub(crate) fn random_fill(bytes: &mut [u8]) -> io::Result<()> {
    use std::io::Read;
    File::open("/dev/urandom")?.read_exact(bytes)
}

pub(crate) fn handle_key(file: &File) -> io::Result<(u64, u64)> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

pub(crate) fn path_key(path: &Path, follow: bool) -> io::Result<(u64, u64)> {
    let meta = if follow {
        fs::metadata(path)?
    } else {
        fs::symlink_metadata(path)?
    };
    Ok((meta.dev(), meta.ino()))
}

pub(crate) fn link_count(meta: &Metadata) -> u64 {
    meta.nlink()
}

pub(crate) fn allocated_bytes(meta: &Metadata) -> u64 {
    meta.blocks() * 512
}

pub(crate) fn open_lock_target(dir: &Path) -> io::Result<File> {
    File::open(dir)
}

pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

pub(crate) fn set_dir_modified(dir: &Path, time: std::time::SystemTime) -> io::Result<()> {
    File::open(dir)?.set_modified(time)
}

pub(crate) fn replace(tmp: &Path, dest: &Path) -> io::Result<()> {
    fs::rename(tmp, dest)
}

pub(crate) fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    path.canonicalize()
}

/// Bytes a non-root user can still write on the volume holding `path`; `None` when unknown.
pub(crate) fn available_space(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `stat` is a valid out pointer; it is read only
    // after statvfs returns 0, which initializes it.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return None;
        }
        stat.assume_init()
    };
    (stat.f_bavail as u64).checked_mul(stat.f_frsize as u64)
}

pub(crate) fn path_from_bytes(bytes: &[u8]) -> Cow<'_, Path> {
    Cow::Borrowed(Path::new(OsStr::from_bytes(bytes)))
}

// ---- shell ----

pub(crate) fn interactive_shell() -> OsString {
    std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into())
}

pub(crate) fn posix_shell() -> io::Result<Command> {
    Ok(Command::new("/bin/sh"))
}

// ---- desktop ----

pub(crate) fn copy_text(text: &str) -> bool {
    use crate::desktop::pipe_to;

    pipe_to("wl-copy", &[], text.as_bytes())
        || pipe_to("xclip", &["-selection", "clipboard"], text.as_bytes())
}

pub(crate) fn open(target: &OsStr) -> io::Result<()> {
    open_with(
        if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        },
        target,
    )
}

pub(crate) fn open_with(program: &str, target: &OsStr) -> io::Result<()> {
    let status = Command::new(program)
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("{program} failed: {status}")))
    }
}

/// Bytes of memory the system can give new work without swapping (`MemAvailable` in
/// `/proc/meminfo`). `None` where the file is missing (macOS and other Unix systems) or has no
/// such line.
pub(crate) fn available_memory() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        parse_mem_available(&fs::read_to_string("/proc/meminfo").ok()?)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// The `MemAvailable:` line of a `/proc/meminfo` text, in bytes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_mem_available(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
    kib.checked_mul(1024)
}

#[cfg(test)]
mod tests {
    use std::{
        io::Read,
        os::unix::fs::symlink,
        process::Command,
        sync::atomic::{AtomicBool, Ordering},
        thread,
        time::{Duration, Instant},
    };

    use crate::{
        desktop, fs as pfs, lock,
        process::{self, Identity, Stop},
        shell,
    };

    use super::*;

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "timed out: {what}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    // ---- process ----

    #[test]
    fn mem_available_is_read_in_bytes() {
        let text = "MemTotal: 16777216 kB\nMemAvailable:    4096 kB\n";
        assert_eq!(parse_mem_available(text), Some(4096 * 1024));
        assert_eq!(parse_mem_available("MemTotal: 1 kB\n"), None);
        assert_eq!(parse_mem_available("MemAvailable: lots kB\n"), None);
    }

    #[test]
    fn birth_and_identity_follow_a_live_process() {
        let me = std::process::id();
        let birth = process::birth(me).expect("own start time");
        assert_eq!(process::birth(u32::MAX), None);
        let id = Identity::of(me);
        assert_eq!(id.birth, Some(birth));
        assert!(process::is_running(id));
        assert!(!process::is_running(Identity {
            pid: me,
            birth: Some(birth + 1)
        }));
    }

    #[test]
    fn is_running_sees_exits_and_unknown_pids() {
        assert!(!process::is_running(Identity {
            pid: 0,
            birth: None
        }));
        assert!(!process::is_running(Identity {
            pid: u32::MAX,
            birth: None
        }));
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let id = Identity::of(child.id());
        assert!(process::is_running(id));
        child.kill().unwrap();
        // A zombie counts as exited before it is reaped.
        wait_for("zombie", || !process::is_running(id));
        child.wait().unwrap();
        assert!(!process::is_running(id));
    }

    #[test]
    fn command_line_reads_the_arguments() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        // Until the exec, the child still shows the test binary's command line.
        let pid = child.id();
        wait_for("exec", || {
            process::command_line(pid).is_some_and(|args| args.first() == Some(&"sleep".into()))
        });
        let args = process::command_line(pid).expect("arguments");
        assert_eq!(args, [OsString::from("sleep"), OsString::from("30")]);
        assert_eq!(process::command_line(u32::MAX), None);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn list_has_this_process_and_its_parent() {
        let me = std::process::id();
        let all = process::list();
        let own = all.iter().find(|info| info.pid == me).expect("self");
        assert!(!own.exited);
        assert!(own.group.is_some());
        assert_eq!(own.parent, std::os::unix::process::parent_id());
    }

    #[test]
    fn spawn_group_leads_a_group_that_stop_ends() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & wait"]);
        let mut child = process::spawn_group(&mut cmd).unwrap();
        let pid = child.child().id();
        let group = process::list()
            .into_iter()
            .find(|info| info.pid == pid)
            .and_then(|info| info.group);
        assert_eq!(group, Some(pid));
        child.stop(Stop::Kill).unwrap();
        let status = child.child().wait().unwrap();
        assert_eq!(process::exit_signal(&status), Some(libc::SIGKILL));
        assert_eq!(process::exit_code(&status), 128 + libc::SIGKILL);
    }

    #[test]
    fn stop_group_checks_the_identity() {
        assert!(
            process::stop_group(
                Identity {
                    pid: 1,
                    birth: None
                },
                Stop::Kill
            )
            .is_err()
        );
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let mut child = process::spawn_group(&mut cmd).unwrap();
        let id = Identity::of(child.child().id());
        let stale = Identity {
            birth: id.birth.map(|birth| birth + 1),
            ..id
        };
        assert_eq!(
            process::stop_group(stale, Stop::Terminate)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        process::stop_group(id, Stop::Terminate).unwrap();
        let status = child.child().wait().unwrap();
        assert_eq!(process::exit_signal(&status), Some(libc::SIGTERM));
    }

    #[test]
    fn exit_code_prefers_the_code() {
        let status = Command::new("sh").args(["-c", "exit 7"]).status().unwrap();
        assert_eq!(process::exit_signal(&status), None);
        assert_eq!(process::exit_code(&status), 7);
    }

    #[test]
    fn detach_starts_a_new_session() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        process::detach(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        // SAFETY: plain system calls.
        let session = unsafe { libc::getsid(child.id() as i32) };
        assert_eq!(session, child.id() as i32);
        assert_ne!(session, unsafe { libc::getsid(0) });
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// One lock for every test that changes or may change process-wide signal state.
    static SIGNAL_STATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const GUARDED: [libc::c_int; 5] = [
        libc::SIGPIPE,
        libc::SIGHUP,
        libc::SIGINT,
        libc::SIGQUIT,
        libc::SIGTERM,
    ];

    /// Holds the signal lock and puts the saved dispositions back on drop.
    struct SignalGuard {
        saved: Vec<(libc::c_int, libc::sigaction)>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl SignalGuard {
        fn new() -> Self {
            let lock = SIGNAL_STATE.lock().unwrap_or_else(|e| e.into_inner());
            let saved = GUARDED
                .iter()
                .map(|&signal| {
                    // SAFETY: reading the current action into a zeroed structure.
                    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
                    unsafe { libc::sigaction(signal, std::ptr::null(), &mut old) };
                    (signal, old)
                })
                .collect();
            Self { saved, _lock: lock }
        }
    }

    impl Drop for SignalGuard {
        fn drop(&mut self) {
            for (signal, old) in &self.saved {
                // SAFETY: restores an action this process read earlier.
                unsafe { libc::sigaction(*signal, old, std::ptr::null_mut()) };
            }
        }
    }

    fn disposition(signal: libc::c_int) -> usize {
        // SAFETY: reading the current action into a zeroed structure.
        let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe { libc::sigaction(signal, std::ptr::null(), &mut old) };
        old.sa_sigaction
    }

    #[test]
    fn exec_replace_returns_only_on_failure() {
        // A failed exec has already reset SIGPIPE to its default in this process, which
        // would kill the whole test binary on the next write to a closed pipe. The guard
        // puts the saved state back.
        let guard = SignalGuard::new();
        let before = disposition(libc::SIGPIPE);
        let error = process::exec_replace(Command::new("/nonexistent/roomia-platform-test"));
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        drop(guard);
        assert_eq!(disposition(libc::SIGPIPE), before);
    }

    #[test]
    fn checked_group_refuses_unsafe_groups() {
        // SAFETY: plain system calls.
        let own = unsafe { libc::getpgrp() };
        let parent = unsafe { libc::getpgid(libc::getppid()) };
        for pid in [-5, 0, 1, i64::from(own), i64::from(parent), i64::MAX] {
            let error = checked_group(pid).unwrap_err();
            assert!(error.to_string().contains("refusing"), "{pid}: {error}");
        }
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let mut child = process::spawn_group(&mut cmd).unwrap();
        let id = child.child().id();
        assert_eq!(checked_group(i64::from(id)).unwrap(), id as libc::pid_t);
        child.child().kill().unwrap();
        child.child().wait().unwrap();
    }

    #[test]
    fn signal_helpers_never_target_pid_zero_or_own_group() {
        // SAFETY: plain system call.
        let own = unsafe { libc::getpgrp() } as u32;
        assert!(process::freeze(0).is_err());
        assert!(process::thaw(0).is_err());
        assert!(
            process::stop_group(
                Identity {
                    pid: 0,
                    birth: None
                },
                Stop::Kill
            )
            .is_err()
        );
        assert!(signal_group(u32::MAX, libc::SIGCONT).is_err());
        assert!(signal_group(0, libc::SIGCONT).is_err());
        assert!(kill_group(0, Stop::Kill).is_err());
        // The test process must not lead its own group's signals through these helpers
        // unless the caller names it; a child gets a group of its own.
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let mut child = process::spawn_group(&mut cmd).unwrap();
        assert_ne!(child.child().id(), own);
        child.stop(Stop::Kill).unwrap();
        child.child().wait().unwrap();
    }

    /// This test binary again, as one level of the process tree of the test below.
    fn tree_level(pids: &Path, depth: u32) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "unix::tests::kill_descendants_crosses_groups_and_spares_the_rest",
        ])
        .env("ROOMIA_PLATFORM_TREE_PIDS", pids)
        .env("ROOMIA_PLATFORM_TREE_DEPTH", depth.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        cmd
    }

    /// Starts a `sleep` in this process's group and, above depth 0, the next level in a session
    /// of its own, as roomwrap and the CLIs it runs do. Notes their pids and waits for them.
    fn run_tree_level(pids: &Path, depth: u32) {
        let mut sleep = Command::new("sleep");
        sleep.arg("30");
        let mut cmds = vec![sleep];
        if depth > 0 {
            let mut next = tree_level(pids, depth - 1);
            process::detach(&mut next);
            cmds.push(next);
        }
        let mut children = Vec::new();
        for cmd in &mut cmds {
            children.push(cmd.spawn().unwrap());
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(pids)
            .unwrap();
        for child in &children {
            // One write per line, so the reader never sees half a pid.
            file.write_all(format!("{}\n", child.id()).as_bytes())
                .unwrap();
        }
        for child in &mut children {
            child.wait().unwrap();
        }
    }

    #[test]
    fn kill_descendants_crosses_groups_and_spares_the_rest() {
        if let Some(pids) = std::env::var_os("ROOMIA_PLATFORM_TREE_PIDS") {
            let depth = std::env::var("ROOMIA_PLATFORM_TREE_DEPTH").unwrap();
            return run_tree_level(Path::new(&pids), depth.parse().unwrap());
        }
        let temp = tempfile::tempdir().unwrap();
        let pids = temp.path().join("pids");
        let mut bystander = Command::new("sleep").arg("30").spawn().unwrap();
        // In this process's own group, as roomia starts roomwrap on macOS.
        let mut root = tree_level(&pids, 2).spawn().unwrap();
        let mut tree: Vec<Identity> = Vec::new();
        wait_for("the tree", || {
            tree = fs::read_to_string(&pids)
                .unwrap_or_default()
                .lines()
                .map(|pid| Identity::of(pid.parse().unwrap()))
                .collect();
            tree.len() == 5
        });
        let running = |id: &Identity| process::is_running(*id);
        assert!(tree.iter().all(running));

        process::kill_descendants(root.id()).unwrap();
        wait_for("the end", || !tree.iter().any(running));
        // The root is left for the caller, and its sibling in the same group is untouched.
        assert!(root.try_wait().unwrap().is_none());
        assert!(bystander.try_wait().unwrap().is_none());
        root.kill().unwrap();
        root.wait().unwrap();
        bystander.kill().unwrap();
        bystander.wait().unwrap();
    }

    #[test]
    fn kill_descendants_refuses_what_is_not_a_child() {
        let parent = std::os::unix::process::parent_id();
        for pid in [0, 1, std::process::id(), parent, u32::MAX] {
            let error = process::kill_descendants(pid).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{pid}");
        }
        let mut child = Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        // Reaped: the pid is no longer ours to signal.
        assert!(process::kill_descendants(child.id()).is_err());
    }

    #[test]
    fn exec_replace_hands_the_process_to_the_command() {
        if std::env::var_os("ROOMIA_PLATFORM_EXEC_CHILD").is_some() {
            let mut echo = Command::new("echo");
            echo.arg("exec-worked");
            let error = process::exec_replace(echo);
            panic!("exec returned: {error}");
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "unix::tests::exec_replace_hands_the_process_to_the_command",
            ])
            .args(["--nocapture", "--test-threads=1"])
            .env("ROOMIA_PLATFORM_EXEC_CHILD", "1")
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("exec-worked"));
    }

    static STOPPED: AtomicBool = AtomicBool::new(false);

    fn note_stop() {
        STOPPED.store(true, Ordering::Relaxed);
    }

    /// One test, because both parts replace the process-wide SIGTERM handler.
    #[test]
    fn shutdown_and_forwarding_handlers() {
        let _guard = SignalGuard::new();
        process::on_shutdown(note_stop).unwrap();
        // SAFETY: the handler is installed; raise delivers to this thread before returning.
        unsafe { libc::raise(libc::SIGTERM) };
        assert!(STOPPED.load(Ordering::Relaxed));

        // The test runner may start with SIGHUP ignored. install_forwarding deliberately
        // preserves inherited ignored signals, so establish the CLI's normal default first.
        // SAFETY: setting this process's SIGHUP disposition to its default is valid.
        assert_ne!(
            unsafe { libc::signal(libc::SIGHUP, libc::SIG_DFL) },
            libc::SIG_ERR
        );
        process::install_forwarding().unwrap();
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        process::forward_stop_to(child.id()).unwrap();
        // SAFETY: as above; the forwarding handler sends SIGHUP on to the child.
        unsafe { libc::raise(libc::SIGHUP) };
        let status = child.wait().unwrap();
        assert_eq!(process::exit_signal(&status), Some(libc::SIGHUP));
        // SIGINT is ignored by the handler, so raising it leaves this process alive.
        unsafe { libc::raise(libc::SIGINT) };
        // The child is reaped; do not leave its pid for a later signal to hit.
        process::forward_stop_to(0).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn freeze_and_thaw_stop_and_resume_a_group() {
        assert!(process::freeze(0).is_err());
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let mut child = process::spawn_group(&mut cmd).unwrap();
        let pid = child.child().id();
        let state = |pid: u32| {
            fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| stat.rsplit_once(')')?.1.trim_start().chars().next())
        };
        process::freeze(pid).unwrap();
        wait_for("stopped", || state(pid) == Some('T'));
        process::thaw(pid).unwrap();
        wait_for("running", || state(pid) == Some('S'));
        child.stop(Stop::Kill).unwrap();
        child.child().wait().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_helpers_read_proc() {
        let me = std::process::id();
        assert!(!process::exited(me, process::birth(me)).unwrap());
        assert!(process::exited(me, Some(1)).unwrap());
        assert!(process::exited(u32::MAX, None).unwrap());
        assert!(process::ancestors(me).len() >= 2);
        assert!(process::tree_cpu_ms(me).is_some());
        assert_eq!(process::tree_cpu_ms(u32::MAX), None);
        assert!(process::exe_name(me).is_some());
        // The test harness may or may not set it; an unreadable environment is an error.
        assert!(process::environ_has(me, b"ROOMIA_PLATFORM_NEVER_SET=1").is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn signal_checked_signals_only_a_verified_process() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let mut child = cmd.spawn().unwrap();
        let pid = child.id();
        let refused = process::signal_checked(
            pid,
            || process::Check::Unverified("test".into()),
            Stop::Kill,
        );
        assert!(refused.is_err());
        assert!(child.try_wait().unwrap().is_none());
        assert!(!process::signal_checked(pid, || process::Check::Gone, Stop::Kill).unwrap());
        assert!(child.try_wait().unwrap().is_none());
        assert!(process::signal_checked(pid, || process::Check::Verified, Stop::Kill).unwrap());
        let status = child.wait().unwrap();
        assert_eq!(process::exit_signal(&status), Some(libc::SIGKILL));
        // The pid is reaped, so there is nothing left to signal.
        assert!(!process::signal_checked(pid, || process::Check::Verified, Stop::Kill).unwrap());
    }

    // ---- fs ----

    #[test]
    fn private_dirs_and_files_have_private_modes() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("a/b");
        pfs::create_private_dir(&dir).unwrap();
        pfs::create_private_dir(&dir).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);

        let file = temp.path().join("secret");
        fs::write(&file, "old").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!pfs::is_private(&fs::metadata(&file).unwrap()));
        pfs::write_private(&file, b"new").unwrap();
        let meta = fs::metadata(&file).unwrap();
        assert!(pfs::is_private(&meta));
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(fs::read(&file).unwrap(), b"new");

        let link = temp.path().join("link");
        symlink(&file, &link).unwrap();
        assert!(pfs::write_private(&link, b"x").is_err());
        assert_eq!(fs::read(&file).unwrap(), b"new");
    }

    #[test]
    fn open_private_append_creates_private_and_tightens_existing_files() {
        use nix::sys::stat::{Mode, umask};
        use std::sync::{Mutex, MutexGuard};

        static UMASK_LOCK: Mutex<()> = Mutex::new(());
        struct UmaskGuard {
            previous: Mode,
            _lock: MutexGuard<'static, ()>,
        }
        impl Drop for UmaskGuard {
            fn drop(&mut self) {
                umask(self.previous);
            }
        }
        let _guard = {
            let lock = UMASK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let previous = umask(Mode::empty());
            UmaskGuard {
                previous,
                _lock: lock,
            }
        };

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("private-dir");
        pfs::create_private_dir(&dir).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);

        let created = dir.join("fresh.log");
        let mut file = pfs::open_private_append(&created, true).unwrap();
        file.write_all(b"first\n").unwrap();
        assert_eq!(fs::metadata(&created).unwrap().mode() & 0o777, 0o600);

        let existing = dir.join("existing.log");
        fs::write(&existing, b"old\n").unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(fs::metadata(&existing).unwrap().mode() & 0o777, 0o644);
        let mut file = pfs::open_private_append(&existing, false).unwrap();
        file.write_all(b"new\n").unwrap();
        assert_eq!(fs::metadata(&existing).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::read(&existing).unwrap(), b"old\nnew\n");

        let link = dir.join("link.log");
        symlink(&existing, &link).unwrap();
        assert!(pfs::open_private_append(&link, false).is_err());
    }

    #[test]
    fn executables_are_regular_files_with_an_exec_bit() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("tool");
        fs::write(&file, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!pfs::is_executable(&file, &fs::metadata(&file).unwrap()));
        pfs::set_executable(&file).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o755);
        assert!(pfs::is_executable(&file, &fs::metadata(&file).unwrap()));
        assert!(!pfs::is_executable(
            temp.path(),
            &fs::metadata(temp.path()).unwrap()
        ));
        assert_eq!(pfs::executable_name("roomia"), "roomia");
    }

    #[test]
    fn open_nofollow_refuses_symlinks_and_opens_regular_files() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("f");
        fs::write(&file, "text").unwrap();
        let link = temp.path().join("l");
        symlink(&file, &link).unwrap();
        let mut text = String::new();
        pfs::open_nofollow(&file, OpenOptions::new().read(true))
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "text");
        assert!(pfs::open_nofollow(&link, OpenOptions::new().read(true)).is_err());
    }

    #[test]
    fn file_key_and_sizes_see_hard_links() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("a");
        fs::write(&file, vec![1u8; 5000]).unwrap();
        let other = temp.path().join("b");
        fs::hard_link(&file, &other).unwrap();
        let meta = fs::metadata(&file).unwrap();
        assert_eq!(
            pfs::file_key(&meta),
            pfs::file_key(&fs::metadata(&other).unwrap())
        );
        assert!(pfs::file_key(&meta).is_some());
        assert_eq!(pfs::link_count(&meta), 2);
        assert!(pfs::allocated_bytes(&meta) >= 5000);
        assert_eq!(pfs::allocated_bytes(&meta) % 512, 0);
    }

    #[test]
    fn lock_dir_excludes_other_holders_until_dropped() {
        use crate::fs::FileLock as _;
        let temp = tempfile::tempdir().unwrap();
        let held = pfs::lock_dir(temp.path()).unwrap();
        let contender = File::open(temp.path()).unwrap();
        assert!(matches!(
            contender.try_lock_file(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(held);
        contender.try_lock_file().unwrap();
    }

    #[test]
    fn lock_dir_releases_with_an_inherited_descriptor() {
        use crate::fs::FileLock as _;
        let temp = tempfile::tempdir().unwrap();
        let held = pfs::lock_dir(temp.path()).unwrap();
        let inherited = held.0.try_clone().unwrap();
        let contender = File::open(temp.path()).unwrap();
        drop(held);
        contender.try_lock_file().unwrap();
        drop(inherited);
    }

    #[test]
    fn replace_overwrites_the_destination() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("dest");
        let tmp = temp.path().join("tmp");
        fs::write(&dest, "old").unwrap();
        fs::write(&tmp, "new").unwrap();
        pfs::replace(&tmp, &dest).unwrap();
        assert_eq!(fs::read_to_string(&dest).unwrap(), "new");
        assert!(!tmp.exists());
    }

    #[test]
    fn available_space_reads_an_existing_folder_only() {
        let temp = tempfile::tempdir().unwrap();
        assert!(available_space(temp.path()).is_some());
        assert_eq!(available_space(&temp.path().join("missing")), None);
    }

    #[test]
    fn canonicalize_resolves_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = temp.path().join("link");
        symlink(&real, &link).unwrap();
        assert_eq!(
            pfs::canonicalize(&link).unwrap(),
            fs::canonicalize(&real).unwrap()
        );
        assert!(pfs::canonicalize(temp.path().join("missing")).is_err());
    }

    #[test]
    fn path_from_bytes_keeps_non_utf8_bytes() {
        let path = pfs::path_from_bytes(b"dir/caf\xe9.txt");
        assert_eq!(path.as_os_str().as_bytes(), b"dir/caf\xe9.txt");
        assert!(matches!(path, Cow::Borrowed(_)));
    }

    // ---- lock ----

    #[test]
    fn hold_excludes_a_second_holder_and_shows_as_held() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("run");
        assert!(!lock::is_held(&path));
        let held = lock::hold(&path).unwrap();
        assert!(lock::is_held(&path));
        assert_eq!(
            lock::hold(&path).err().map(|error| error.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
        drop(held);
        assert!(!lock::is_held(&path));
        drop(lock::hold(&path).unwrap());
    }

    #[test]
    fn hold_file_takes_the_std_and_the_ofd_lock() {
        use crate::fs::FileLock as _;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("worker");
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        let held = lock::hold_file(file).unwrap();
        assert!(lock::is_held(&path));
        let second = File::open(&path).unwrap();
        assert!(matches!(
            second.try_lock_file(),
            Err(fs::TryLockError::WouldBlock)
        ));
        let again = OpenOptions::new().append(true).open(&path).unwrap();
        assert_eq!(
            lock::hold_file(again).err().map(|error| error.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
        drop(held);
        assert!(!lock::is_held(&path));
    }

    #[test]
    fn is_held_sees_a_legacy_flock_on_an_empty_file() {
        use crate::fs::FileLock as _;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("legacy");
        let file = File::create(&path).unwrap();
        file.lock_file().unwrap();
        assert!(lock::is_held(&path));
        file.unlock_file().unwrap();
        assert!(!lock::is_held(&path));
    }

    // ---- shell ----

    #[test]
    fn script_runs_through_bin_sh() {
        let output = shell::script("printf '%s' \"$((1 + 2))\"")
            .unwrap()
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"3");
        assert_eq!(
            shell::script("exit 3").unwrap().status().unwrap().code(),
            Some(3)
        );
    }

    #[test]
    fn interactive_shell_follows_shell_or_defaults_to_sh() {
        let expected = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
        assert_eq!(shell::interactive(), expected);
    }

    // ---- desktop ----

    #[test]
    fn pipe_to_reports_the_helper_result() {
        // Writing to a helper that already exited needs SIGPIPE ignored, so keep other
        // tests from changing signal state meanwhile.
        let _guard = SignalGuard::new();
        assert!(desktop::pipe_to("cat", &[], b"text"));
        assert!(!desktop::pipe_to("false", &[], b"text"));
        assert!(!desktop::pipe_to(
            "/nonexistent/roomia-platform-test",
            &[],
            b"text"
        ));
    }

    #[test]
    fn copy_text_returns_without_a_clipboard_helper() {
        // Succeeds only with a working wl-copy or xclip; either way it must return a bool.
        let _ = desktop::copy_text("roomia platform test");
    }

    #[test]
    fn open_reports_the_handler_result() {
        assert!(open_with("true", OsStr::new("target")).is_ok());
        assert!(open_with("false", OsStr::new("target")).is_err());
        assert!(open_with("/nonexistent/roomia-platform-test", OsStr::new("target")).is_err());
    }
}

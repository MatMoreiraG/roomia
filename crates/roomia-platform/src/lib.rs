//! The platform layer: one neutral API over what differs between Unix, Linux and Windows.
//!
//! Every function here has the same signature on every platform. Where a platform cannot do
//! something, the function reports it (`io::ErrorKind::Unsupported`, `None` or `false`, as its
//! docs say) instead of failing to compile. Linux-only helpers (`/proc`, OFD locks, pidfd) live
//! in the private `linux` module and are exposed only under `cfg(target_os = "linux")`.
//!
//! Modules: [`dirs`], [`process`], [`crash`], [`fs`], [`lock`], [`shell`], [`programs`], [`pty`], [`host`], [`desktop`], [`memory`], [`realtime`], [`load`].
//!
//! The Windows side is a set of stubs that use only `std`; the real implementation comes later.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
use windows as imp;

#[cfg(windows)]
#[path = "windows_console.rs"]
pub mod console;

#[cfg(not(any(unix, windows)))]
compile_error!("roomia-platform supports Unix and Windows only");

/// Where roomia keeps its files: XDG on Unix, Known Folders-style variables on Windows.
pub mod dirs {
    use std::{
        ffi::OsString,
        path::{Path, PathBuf},
    };

    /// Reads one environment variable; the real environment or a fixture.
    pub type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

    /// The folders found for one environment.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Dirs {
        /// The home folder (`HOME`, `USERPROFILE` on Windows).
        pub home: Option<PathBuf>,
        /// The roomia config folder.
        pub config_root: Option<PathBuf>,
        /// The roomia state folder.
        pub state_root: Option<PathBuf>,
        /// The roomia cache folder.
        pub cache_root: Option<PathBuf>,
    }

    /// Resolve the folders from `env` with the rules of the current platform.
    pub fn resolve(env: Env<'_>) -> Dirs {
        if cfg!(windows) {
            resolve_windows(env)
        } else {
            resolve_unix(env)
        }
    }

    /// The Unix rules (always compiled, so tests can check them anywhere).
    ///
    /// Config: a non-empty `XDG_CONFIG_HOME`, else `$HOME/.config`. State and cache: an
    /// absolute `XDG_STATE_HOME`/`XDG_CACHE_HOME`, else `$HOME/.local/state` and `$HOME/.cache`.
    /// Each ends in `roomia`.
    pub fn resolve_unix(env: Env<'_>) -> Dirs {
        let home = env("HOME").map(PathBuf::from);
        let under_home = |sub: &str| home.as_ref().map(|home| home.join(sub));
        let config = env("XDG_CONFIG_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| under_home(".config"));
        let absolute = |name: &str| {
            env(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        let state = absolute("XDG_STATE_HOME").or_else(|| under_home(".local/state"));
        let cache = absolute("XDG_CACHE_HOME").or_else(|| under_home(".cache"));
        Dirs {
            config_root: config.map(|path| path.join("roomia")),
            state_root: state.map(|path| path.join("roomia")),
            cache_root: cache.map(|path| path.join("roomia")),
            home,
        }
    }

    /// The Windows rules (always compiled): config in `%APPDATA%\roomia`, state in
    /// `%LOCALAPPDATA%\roomia\state`, cache in `%LOCALAPPDATA%\roomia\cache`. A set `HOME`
    /// wins over `USERPROFILE`, as in Git for Windows, and an absolute `XDG_CONFIG_HOME`,
    /// `XDG_STATE_HOME` or `XDG_CACHE_HOME` wins over the Known Folders, as on Unix.
    pub fn resolve_windows(env: Env<'_>) -> Dirs {
        let var = |name: &str| env(name).filter(|dir| !dir.is_empty()).map(PathBuf::from);
        let xdg = |name: &str| {
            var(name)
                .filter(|path| path.is_absolute())
                .map(|path| path.join("roomia"))
        };
        let home = var("HOME").or_else(|| var("USERPROFILE"));
        let local = var("LOCALAPPDATA").map(|dir| dir.join("roomia"));
        Dirs {
            config_root: xdg("XDG_CONFIG_HOME")
                .or_else(|| var("APPDATA").map(|dir| dir.join("roomia"))),
            state_root: xdg("XDG_STATE_HOME")
                .or_else(|| local.as_ref().map(|dir| dir.join("state"))),
            cache_root: xdg("XDG_CACHE_HOME").or_else(|| local.map(|dir| dir.join("cache"))),
            home,
        }
    }

    fn current() -> Dirs {
        resolve(&|name| std::env::var_os(name))
    }

    /// The user's home folder.
    pub fn home() -> Option<PathBuf> {
        current().home
    }

    /// `$XDG_CONFIG_HOME/roomia` (Unix) or `%APPDATA%\roomia`.
    pub fn config_root() -> Option<PathBuf> {
        current().config_root
    }

    /// `$XDG_STATE_HOME/roomia` (Unix) or `%LOCALAPPDATA%\roomia\state`.
    pub fn state_root() -> Option<PathBuf> {
        current().state_root
    }

    /// `$XDG_CACHE_HOME/roomia` (Unix) or `%LOCALAPPDATA%\roomia\cache`.
    pub fn cache_root() -> Option<PathBuf> {
        current().cache_root
    }

    /// The temporary folder.
    pub fn temp_dir() -> PathBuf {
        std::env::temp_dir()
    }

    /// The null device: `/dev/null` or `NUL`.
    pub fn null_device() -> &'static Path {
        Path::new(if cfg!(windows) { "NUL" } else { "/dev/null" })
    }
}

/// Process identity, liveness, groups, stopping and detaching.
pub mod process {
    use std::{
        ffi::OsString,
        io,
        process::{Child, Command, ExitStatus},
    };

    use serde::{Deserialize, Serialize};

    use crate::imp;

    #[cfg(target_os = "linux")]
    pub use crate::linux::{
        ancestors, environ_has, exe_name, exited, process_gone, signal_checked, tree_cpu_ms,
    };
    #[cfg(windows)]
    pub use crate::windows::{end_tree, exited};

    /// A process id with its start time, so a reused pid is told apart.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Identity {
        pub pid: u32,
        /// Start time (`/proc` start ticks on Linux); `None` when the platform cannot say.
        pub birth: Option<u64>,
    }

    impl Identity {
        /// The identity of `pid` right now.
        pub fn of(pid: u32) -> Self {
            Self {
                pid,
                birth: birth(pid),
            }
        }
    }

    /// One entry of [`list`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ProcInfo {
        pub pid: u32,
        pub parent: u32,
        /// The process group, where the platform has one.
        pub group: Option<u32>,
        /// Exited but not yet reaped.
        pub exited: bool,
    }

    /// How hard to stop: hang up, ask to terminate, or kill.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Stop {
        Hangup,
        Terminate,
        Kill,
    }

    /// The answer of the check made by [`signal_checked`] before a signal is sent.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Check {
        Verified,
        Gone,
        Unverified(String),
    }

    /// The start time of `pid`; `None` for a missing or exited process, or where the platform
    /// cannot say.
    pub fn birth(pid: u32) -> Option<u64> {
        imp::birth(pid)
    }

    /// Whether the process is still the one `id` names: alive, and with the same start time
    /// when `id` has one.
    pub fn is_running(id: Identity) -> bool {
        imp::is_running(id.pid, id.birth)
    }

    /// The arguments of `pid`; `None` when they cannot be read.
    pub fn command_line(pid: u32) -> Option<Vec<OsString>> {
        imp::command_line(pid)
    }

    /// The working folder of `pid`; `None` when it cannot be read, and so always where there is
    /// no `/proc`.
    pub fn working_dir(pid: u32) -> Option<std::path::PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    /// Every process the platform lists (empty where it cannot list them).
    pub fn list() -> Vec<ProcInfo> {
        imp::list()
    }

    /// Where a process sits among sessions and terminals, as `/proc/<pid>/stat` reports it.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Terminal {
        pub parent: u32,
        pub group: i32,
        pub session: i32,
        /// The controlling terminal's device, 0 for none.
        pub tty: i32,
        /// The terminal's foreground process group, -1 for none.
        pub foreground: i32,
    }

    /// The session and terminal of `pid` (Linux and macOS; `Unsupported` elsewhere).
    pub fn terminal(pid: u32) -> io::Result<Terminal> {
        imp::terminal(pid)
    }

    /// The environment of `pid`, as `NAME=value` entries (Linux and macOS; `Unsupported`
    /// elsewhere). `PermissionDenied` for another user's process.
    pub fn environment(pid: u32) -> io::Result<Vec<OsString>> {
        imp::environment(pid)
    }

    /// A child that leads its own process group, so the whole tree can be stopped.
    pub struct GroupChild {
        child: Child,
        #[cfg(unix)]
        leader: Identity,
    }

    impl GroupChild {
        /// Record the leader immediately after spawning a child in a new session
        /// (for example with [`take_terminal`]), before any wait can release its pid.
        pub fn new(child: Child) -> Self {
            Self {
                #[cfg(unix)]
                leader: Identity {
                    pid: child.id(),
                    birth: imp::group_start(child.id()),
                },
                child,
            }
        }

        pub fn child(&mut self) -> &mut Child {
            &mut self.child
        }

        /// The original session leader, while its pid is still held by this child.
        pub fn leader(&self) -> io::Result<u32> {
            let pid = self.child.id();
            #[cfg(unix)]
            if pid != self.leader.pid || !imp::same_child(pid, self.leader.birth) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "child session changed",
                ));
            }
            Ok(pid)
        }

        /// Send `stop` to the child's whole group.
        pub fn stop(&self, stop: Stop) -> io::Result<()> {
            imp::kill_group(self.leader()?, stop)
        }
    }

    /// Spawn `cmd` as the leader of a new process group and, on Unix, a new session.
    pub fn spawn_group(cmd: &mut Command) -> io::Result<GroupChild> {
        imp::prepare_group(cmd);
        cmd.spawn().map(GroupChild::new)
    }

    /// Stop a remembered group only while its leader's start time still matches.
    pub fn stop_group(id: Identity, stop: Stop) -> io::Result<()> {
        if id.pid <= 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid process group",
            ));
        }
        if id.birth.is_none() || birth(id.pid) != id.birth {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "process identity changed",
            ));
        }
        imp::kill_group(id.pid, stop)
    }

    /// From now on, a catchable signal that would end this process first appends
    /// `runner PID got signal NN` to `file`. Signals that are ignored or handled stay as they
    /// are. Returns [`io::ErrorKind::Unsupported`] on Windows, which has no such signals.
    pub fn record_fatal_signals(file: &std::path::Path) -> io::Result<()> {
        imp::record_fatal_signals(file)
    }

    /// Send a stop signal to a single process on Unix. Returns false on Windows.
    pub fn stop_process(pid: u32, stop: Stop) -> bool {
        imp::stop_process(pid, stop)
    }

    /// Probe a PID on Unix, excluding exited children while preserving their exit status.
    /// Returns false on Windows.
    pub fn pid_is_running(pid: u32) -> bool {
        imp::pid_is_running(pid)
    }

    /// Start `cmd` detached from this session (a new session on Unix).
    pub fn detach(cmd: &mut Command) {
        imp::detach(cmd);
    }

    /// [`detach`] for an agent job runner, which gives way first when the machine is under load
    /// (issue 431). The child, and what it starts, run at low CPU priority (nice 10, below normal
    /// on Windows), at low IO priority on Linux and macOS, and on Linux with an `oom_score_adj`
    /// of at least 500. The caller's own priority does not change, and nothing here stops the
    /// child from starting. Never use it for a leader or the app.
    pub fn detach_background(cmd: &mut Command) {
        imp::detach_background(cmd);
    }

    /// Close every descriptor above stderr on exec, without changing the parent's descriptors.
    #[cfg(target_os = "linux")]
    pub fn close_extra_fds_on_exec(cmd: &mut Command) {
        crate::linux::close_extra_fds_on_exec(cmd);
    }

    /// Cap this process's virtual address space at `bytes` (`RLIMIT_AS`). Linux only.
    #[cfg(target_os = "linux")]
    pub fn limit_address_space(bytes: u64) -> io::Result<()> {
        crate::linux::limit_address_space(bytes)
    }

    /// Cap this process's open file descriptors (`RLIMIT_NOFILE`). Linux only.
    #[cfg(target_os = "linux")]
    pub fn limit_open_files(soft: u64) -> io::Result<()> {
        crate::linux::limit_open_files(soft)
    }

    /// Install a seccomp filter that refuses process creation: `execve`,
    /// `execveat`, `fork`, `vfork`, `clone3` and any `clone` that does not
    /// create a thread. Refused syscalls return an error instead of killing the
    /// process, and the filter cannot be removed. Linux only.
    #[cfg(target_os = "linux")]
    pub fn refuse_process_creation() -> io::Result<()> {
        crate::linux::refuse_process_creation()
    }

    /// Replace this process with `cmd`. Returns only on failure.
    pub fn exec_replace(cmd: Command) -> io::Error {
        imp::exec_replace(cmd)
    }

    /// Run `handler` when this process is asked to stop (SIGINT and SIGTERM on Unix). The
    /// handler runs in a signal handler: it may only do async-signal-safe work, such as
    /// storing an atomic flag.
    pub fn on_shutdown(handler: fn()) -> io::Result<()> {
        imp::on_shutdown(handler)
    }

    static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    fn store_stop() {
        STOP.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Make a stop request (SIGINT or SIGTERM on Unix) set the flag read by
    /// [`stop_requested`]. Fails where [`on_shutdown`] is unsupported.
    pub fn install_stop_flag() -> io::Result<()> {
        on_shutdown(store_stop)
    }

    /// Whether this process was asked to stop since [`install_stop_flag`]. It stays false
    /// where no stop signal can be installed.
    pub fn stop_requested() -> bool {
        STOP.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Set or clear the flag as if a stop signal had arrived.
    pub fn set_stop_requested(stop: bool) {
        STOP.store(stop, std::sync::atomic::Ordering::Relaxed);
    }

    /// Install the handlers that forward SIGHUP and SIGTERM to the child set by
    /// [`forward_stop_to`] and ignore SIGINT and SIGQUIT, so a CLI run in the foreground
    /// gets them from its own terminal. Call it before spawning the child.
    pub fn install_forwarding() -> io::Result<()> {
        imp::install_forwarding()
    }

    /// Forward the stop signals caught by [`install_forwarding`] to `child`.
    pub fn forward_stop_to(child: u32) -> io::Result<()> {
        imp::forward_stop_to(child)
    }

    /// Suspend the process group `pid`.
    pub fn freeze(pid: u32) -> io::Result<()> {
        imp::freeze(pid)
    }

    /// Resume the process group `pid`.
    pub fn thaw(pid: u32) -> io::Result<()> {
        imp::thaw(pid)
    }

    /// Refuse invalid ids, the caller's pid, its session and its parent's group.
    #[cfg(unix)]
    pub fn checked_group(pid: i64) -> io::Result<i32> {
        imp::checked_group(pid)
    }

    /// The signal that ended the process, if one did.
    pub fn exit_signal(status: &ExitStatus) -> Option<i32> {
        imp::exit_signal(status)
    }

    /// Make the spawned `cmd` lead a new session with its stdin (a pty slave) as the
    /// controlling terminal (`setsid` and `TIOCSCTTY` on Unix). Windows has no controlling
    /// terminals: a documented no-op there.
    pub fn take_terminal(cmd: &mut Command) {
        imp::take_terminal(cmd);
    }

    /// The exit code, or 128 + the signal that ended the process (shell convention).
    pub fn exit_code(status: &ExitStatus) -> i32 {
        status
            .code()
            .or_else(|| exit_signal(status).map(|signal| 128 + signal))
            .unwrap_or(1)
    }
}

/// Platform support for the app's crash reports.
pub mod crash {
    use std::{fs::File, io, path::Path};

    use crate::imp;

    /// Install the app signal handlers and an alternate stack for the calling thread.
    /// Returns [`io::ErrorKind::Unsupported`] outside Linux.
    pub fn install_signals(file: &Path, heartbeat: &Path) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            crate::linux::install_signals(file, heartbeat);
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (file, heartbeat);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "crash signal handlers are not supported on this platform",
            ))
        }
    }

    /// Page size for process memory accounting. Returns unsupported on Windows.
    pub fn page_bytes() -> io::Result<u64> {
        imp::page_bytes()
    }

    /// Linux load averages and scheduler counts, if available.
    pub fn load_average_text() -> Option<String> {
        read_proc("loadavg")
    }

    /// Linux memory accounting for the current process, in pages.
    pub fn process_memory_text() -> Option<String> {
        read_proc("self/statm")
    }

    /// Linux system memory counters, if available.
    pub fn system_memory_text() -> Option<String> {
        read_proc("meminfo")
    }

    /// The running system's boot identifier, if available: the same text in every process
    /// until the machine boots again. It has no whitespace and at least 16 hex digits, which
    /// readers may keep as a number. Linux `boot_id`, macOS `kern.bootsessionuuid`, on
    /// Windows the creation time of the System process (so a Fast Startup shutdown, which
    /// keeps the kernel session, is not a new boot). `None` on other systems.
    pub fn boot_id() -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            crate::macos::boot_id()
        }
        #[cfg(windows)]
        {
            imp::boot_id()
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            read_proc("sys/kernel/random/boot_id")
                .map(|text| text.trim().to_owned())
                .filter(|id| !id.is_empty())
        }
    }

    /// Time since the machine booted, counting the time it slept. No program can set it, so it
    /// shows when someone or something set the clock. `None` where the system has no such time,
    /// and on WSL, which does not count the time Windows sleeps.
    pub fn uptime() -> Option<std::time::Duration> {
        #[cfg(target_os = "linux")]
        {
            static WSL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if *WSL.get_or_init(|| {
                read_proc("sys/kernel/osrelease")
                    .is_some_and(|release| release.to_lowercase().contains("microsoft"))
            }) {
                return None;
            }
        }
        imp::uptime()
    }

    /// Linux system CPU counters, if available.
    pub fn cpu_times_text() -> Option<String> {
        read_proc("stat")
    }

    /// Linux CPU counters for the current process and its waited-for children.
    pub fn process_cpu_times_text() -> Option<String> {
        read_proc("self/stat")
    }

    /// Linux memory counters for the current process, including the RSS breakdown.
    pub fn process_status_text() -> Option<String> {
        read_proc("self/status")
    }

    /// Linux CPU accounting ticks per second, if available.
    pub fn cpu_clock_ticks_per_second() -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: sysconf has no preconditions.
            let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
            u64::try_from(ticks).ok().filter(|&ticks| ticks > 0)
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    /// glibc allocator counters in bytes.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    pub struct MallInfo2 {
        pub arena: usize,
        pub hblkhd: usize,
        pub uordblks: usize,
        pub fordblks: usize,
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    pub fn mallinfo2() -> MallInfo2 {
        // SAFETY: mallinfo2 takes no arguments and returns its counters by value.
        let info = unsafe { libc::mallinfo2() };
        MallInfo2 {
            arena: info.arena,
            hblkhd: info.hblkhd,
            uordblks: info.uordblks,
            fordblks: info.fordblks,
        }
    }

    #[cfg(all(unix, target_os = "linux"))]
    fn read_proc(name: &str) -> Option<String> {
        std::fs::read_to_string(Path::new("/proc").join(name)).ok()
    }

    #[cfg(not(all(unix, target_os = "linux")))]
    fn read_proc(_name: &str) -> Option<String> {
        None
    }

    /// Run `copy` on a background thread with the stderr pipe and the original stderr.
    /// Returns unsupported on Windows.
    pub fn redirect_stderr(copy: impl FnOnce(File, File) + Send + 'static) -> io::Result<()> {
        imp::redirect_stderr(copy)
    }

    /// Register a callback for process exit. Returns unsupported on Windows.
    pub fn register_exit(callback: extern "C" fn()) -> io::Result<()> {
        imp::register_exit(callback)
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
    mod boot_tests {
        #[test]
        fn a_boot_id_is_stable_and_readable_as_a_number() {
            let id = super::boot_id().expect("this system names its boot");
            assert!(
                !id.contains(|c: char| c.is_whitespace() || c == '\0'),
                "{id:?}"
            );
            assert!(
                id.chars().filter(char::is_ascii_hexdigit).count() >= 16,
                "{id:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert_eq!(super::boot_id(), Some(id));
        }

        #[test]
        fn the_uptime_runs_as_fast_as_time_does() {
            let started = std::time::Instant::now();
            let before = super::uptime();
            if cfg!(target_os = "linux") && before.is_none() {
                return; // WSL
            }
            let before = before.unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
            let passed = super::uptime().unwrap() - before;
            assert!(passed.as_millis() >= 150, "{passed:?}");
            // Windows counts in steps of 16 ms.
            let most = started.elapsed() + std::time::Duration::from_millis(100);
            assert!(passed <= most, "{passed:?}");
        }
    }
}

/// Permissions, attributes, safe opens, directory locks and atomic replace.
pub mod fs {
    use std::{
        borrow::Cow,
        ffi::OsStr,
        fs::{File, Metadata, OpenOptions, Permissions},
        io,
        path::{Path, PathBuf},
    };

    use crate::imp;

    /// Create `path` and its parents, private to the user (mode 0o700 on Unix).
    pub fn create_private_dir(path: &Path) -> io::Result<()> {
        imp::create_private_dir(path)
    }

    /// Permissions for a new private directory on Unix. Windows inherits the parent ACL.
    pub fn private_dir_permissions() -> Option<Permissions> {
        imp::private_dir_permissions()
    }

    /// Write `bytes` to `path`, private to the user (mode 0o600 on Unix, even over an older
    /// looser file), refusing a symlink at `path`.
    pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
        imp::write_private(path, bytes)
    }

    /// Open `path` for appending, private to the user (mode 0o600 on Unix, refusing a symlink
    /// and tightening an existing wider file). When `create` is true, creates the file with mode
    /// 0o600 at creation time. Windows keeps the folder's inherited ACL.
    pub fn open_private_append(path: &Path, create: bool) -> io::Result<File> {
        imp::open_private_append(path, create)
    }

    /// Whether group and others have no access (`mode & 0o077 == 0`).
    pub fn is_private(meta: &Metadata) -> bool {
        imp::is_private(meta)
    }

    /// Whether `path` (with its `meta`) is a regular file the user can run.
    pub fn is_executable(path: &Path, meta: &Metadata) -> bool {
        imp::is_executable(path, meta)
    }

    /// The file name of the program `stem`: `stem`, or `stem.exe` on Windows.
    pub fn executable_name(stem: &str) -> Cow<'_, str> {
        imp::executable_name(stem)
    }

    /// Make `path` executable for whoever can read it.
    pub fn set_executable(path: &Path) -> io::Result<()> {
        imp::set_executable(path)
    }

    /// Open `path` with `options`, refusing a symlink at `path` and never blocking on a pipe.
    pub fn open_nofollow(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
        imp::open_nofollow(path, options)
    }

    /// Open the directory `path` for reading (to lock it), refusing a symlink at `path` and
    /// anything that is not a directory.
    pub fn open_dir_nofollow(path: &Path) -> io::Result<File> {
        imp::open_dir_nofollow(path)
    }

    /// Make `options` create the file private to the user (mode 0o600 on Unix). Windows keeps
    /// the folder's inherited ACL: a documented no-op there.
    pub fn create_private(options: &mut OpenOptions) -> &mut OpenOptions {
        imp::create_private(options)
    }

    /// The Unix `st_mode` (file type and permission bits). Windows synthesizes it: the type
    /// bits (`0o100000` file, `0o040000` directory, `0o120000` symlink) and `0o444` or `0o666`
    /// from the read-only attribute (`0o555`/`0o777` for directories and symlinks).
    pub fn file_mode(meta: &Metadata) -> u32 {
        imp::file_mode(meta)
    }

    /// Set the permission bits of `path` to `mode`. On Windows only the owner write bit
    /// (`0o200`) has an equivalent: without it the file is made read-only.
    pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
        imp::set_mode(path, mode)
    }

    /// Seconds and nanoseconds of the last status change (`ctime`). Windows has no change
    /// time in `std`; it reports the last write time instead.
    pub fn change_time(meta: &Metadata) -> (i64, i64) {
        imp::change_time(meta)
    }

    /// Seconds and nanoseconds of the last content change (`mtime`, last write time on
    /// Windows), counted from the Unix epoch.
    pub fn modified_time(meta: &Metadata) -> (i64, i64) {
        imp::modified_time(meta)
    }

    /// Raw bytes as an OS string (git `-z` output): the bytes as they are on Unix, UTF-8
    /// (lossy) on Windows.
    pub fn os_str_from_bytes(bytes: &[u8]) -> Cow<'_, OsStr> {
        match path_from_bytes(bytes) {
            Cow::Borrowed(path) => Cow::Borrowed(path.as_os_str()),
            Cow::Owned(path) => Cow::Owned(path.into_os_string()),
        }
    }

    /// The bytes of an OS string, as git and other byte-oriented tools want them: the raw
    /// bytes on Unix, UTF-8 (lossy, from the wide string) on Windows.
    pub fn os_str_to_bytes(text: &OsStr) -> Cow<'_, [u8]> {
        imp::os_str_to_bytes(text)
    }

    /// A relative path as git writes it: its bytes, with `/` between the components on every
    /// platform, so it compares equal to the paths git prints.
    pub fn git_path_bytes(relative: &Path) -> Cow<'_, [u8]> {
        let bytes = os_str_to_bytes(relative.as_os_str());
        if cfg!(windows) && bytes.contains(&b'\\') {
            Cow::Owned(
                bytes
                    .iter()
                    .map(|byte| if *byte == b'\\' { b'/' } else { *byte })
                    .collect(),
            )
        } else {
            bytes
        }
    }

    /// Identifies a file across hard links.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct FileKey(u64, u64);

    impl FileKey {
        /// The device (`st_dev`).
        pub fn device(self) -> u64 {
            self.0
        }

        /// The inode (`st_ino`).
        pub fn inode(self) -> u64 {
            self.1
        }
    }

    /// The device and inode of a file; `None` where the platform has none.
    pub fn file_key(meta: &Metadata) -> Option<FileKey> {
        imp::file_key(meta).map(|(dev, ino)| FileKey(dev, ino))
    }

    /// The key of an open file or directory: device and inode on Unix, volume serial number
    /// and file index on Windows (where [`file_key`] has none).
    pub fn handle_key(file: &File) -> io::Result<FileKey> {
        imp::handle_key(file).map(|(dev, ino)| FileKey(dev, ino))
    }

    /// The key of `path`, following a final symlink only when `follow` is set.
    pub fn path_key(path: &Path, follow: bool) -> io::Result<FileKey> {
        imp::path_key(path, follow).map(|(dev, ino)| FileKey(dev, ino))
    }

    /// Open the file that stands for the directory `dir` when locking it, which must exist.
    /// Unix opens the directory itself. Windows cannot lock a directory, so it opens a named
    /// stream of the directory (`dir:roomia.lock`), which no listing shows, and falls back to
    /// a `.roomia.lock` file in `dir` where the file system has no named streams.
    pub fn open_dir_lock(dir: &Path) -> io::Result<File> {
        imp::open_lock_target(dir)
    }

    /// The number of hard links to a file.
    pub fn link_count(meta: &Metadata) -> u64 {
        imp::link_count(meta)
    }

    /// The executable `name` in `dir`, as a shell searching `PATH` would find it: the file
    /// itself on Unix; on Windows, a name without an extension also tries each `PATHEXT`
    /// extension (`claude` finds `claude.exe` or `claude.cmd`).
    pub fn program_in(dir: &Path, name: &OsStr) -> Option<PathBuf> {
        let executable =
            |path: &Path| std::fs::metadata(path).is_ok_and(|meta| is_executable(path, &meta));
        let path = dir.join(name);
        if executable(&path) {
            return Some(path);
        }
        if cfg!(windows) && Path::new(name).extension().is_none() {
            let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
            for extension in pathext.split(';').filter(|extension| !extension.is_empty()) {
                let mut file = name.to_owned();
                file.push(extension.to_ascii_lowercase());
                let path = dir.join(file);
                if executable(&path) {
                    return Some(path);
                }
            }
        }
        None
    }

    /// Bytes allocated on disk (`blocks * 512` on Unix, else the length).
    pub fn allocated_bytes(meta: &Metadata) -> u64 {
        imp::allocated_bytes(meta)
    }

    /// Advisory whole-file locks with the semantics of `flock`. Use these instead of std's
    /// `File::lock` family: on Windows std locks every byte of the file, which makes the lock
    /// mandatory and fails reads and writes through any other handle, while these lock one
    /// byte far past any data, so other handles can still read and write the file.
    pub trait FileLock {
        /// Wait for and take an exclusive lock.
        fn lock_file(&self) -> io::Result<()>;
        /// Wait for and take a shared lock.
        fn lock_file_shared(&self) -> io::Result<()>;
        /// Take an exclusive lock or return `WouldBlock`.
        fn try_lock_file(&self) -> Result<(), std::fs::TryLockError>;
        /// Take a shared lock or return `WouldBlock`.
        fn try_lock_file_shared(&self) -> Result<(), std::fs::TryLockError>;
        /// Release the lock this handle holds.
        fn unlock_file(&self) -> io::Result<()>;
    }

    #[cfg(unix)]
    impl FileLock for File {
        fn lock_file(&self) -> io::Result<()> {
            #[allow(clippy::disallowed_methods)]
            self.lock()
        }
        fn lock_file_shared(&self) -> io::Result<()> {
            #[allow(clippy::disallowed_methods)]
            self.lock_shared()
        }
        fn try_lock_file(&self) -> Result<(), std::fs::TryLockError> {
            #[allow(clippy::disallowed_methods)]
            self.try_lock()
        }
        fn try_lock_file_shared(&self) -> Result<(), std::fs::TryLockError> {
            #[allow(clippy::disallowed_methods)]
            self.try_lock_shared()
        }
        fn unlock_file(&self) -> io::Result<()> {
            #[allow(clippy::disallowed_methods)]
            self.unlock()
        }
    }

    #[cfg(windows)]
    impl FileLock for File {
        fn lock_file(&self) -> io::Result<()> {
            imp::lock_byte(self, true, true).map_err(|error| match error {
                std::fs::TryLockError::Error(error) => error,
                std::fs::TryLockError::WouldBlock => io::ErrorKind::WouldBlock.into(),
            })
        }
        fn lock_file_shared(&self) -> io::Result<()> {
            imp::lock_byte(self, false, true).map_err(|error| match error {
                std::fs::TryLockError::Error(error) => error,
                std::fs::TryLockError::WouldBlock => io::ErrorKind::WouldBlock.into(),
            })
        }
        fn try_lock_file(&self) -> Result<(), std::fs::TryLockError> {
            imp::lock_byte(self, true, false)
        }
        fn try_lock_file_shared(&self) -> Result<(), std::fs::TryLockError> {
            imp::lock_byte(self, false, false)
        }
        fn unlock_file(&self) -> io::Result<()> {
            imp::unlock_byte(self)
        }
    }

    /// An exclusive lock on a directory, released when dropped.
    pub struct DirLock(pub(crate) File);

    impl Drop for DirLock {
        fn drop(&mut self) {
            // A concurrently forked child may still hold a copy of the descriptor.
            let _ = self.0.unlock_file();
        }
    }

    /// Wait for and take an exclusive lock for `dir`, which must exist, through the file that
    /// [`open_dir_lock`] opens.
    pub fn lock_dir(dir: &Path) -> io::Result<DirLock> {
        let file = imp::open_lock_target(dir)?;
        file.lock_file()?;
        Ok(DirLock(file))
    }

    /// Flush the directory `dir` to disk, so a rename into it survives a crash. A no-op on
    /// Windows.
    pub fn sync_dir(dir: &Path) -> io::Result<()> {
        imp::sync_dir(dir)
    }

    /// Set the modification time of the directory `dir`, which Windows cannot open as a file.
    pub fn set_dir_modified(dir: &Path, time: std::time::SystemTime) -> io::Result<()> {
        imp::set_dir_modified(dir, time)
    }

    /// Rename siblings in the open directory, failing if the destination already exists.
    /// The filesystem checks for a collision as part of the move.
    pub fn rename_noreplace(parent: &File, source: &Path, target: &Path) -> io::Result<()> {
        if !source.is_absolute()
            || source.parent() != target.parent()
            || source.file_name().is_none()
            || target.file_name().is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected absolute sibling paths",
            ));
        }
        imp::rename_noreplace(parent, source, target)
    }

    /// Replace `dest` with `tmp`: a rename, retried where the platform reports a sharing
    /// violation.
    pub fn replace(tmp: &Path, dest: &Path) -> io::Result<()> {
        imp::replace(tmp, dest)
    }

    /// Bytes still available to this user on the volume holding the folder `path`; `None` when
    /// unknown.
    pub fn available_space(path: &Path) -> Option<u64> {
        imp::available_space(path)
    }

    /// The canonical path, without the `\\?\` prefix on Windows.
    pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
        imp::canonicalize(path.as_ref())
    }

    /// A path from raw bytes (git `-z` output): the bytes as they are on Unix, UTF-8 (lossy)
    /// on Windows.
    pub fn path_from_bytes(bytes: &[u8]) -> Cow<'_, Path> {
        imp::path_from_bytes(bytes)
    }

    /// `path` without a Windows verbatim prefix (`\\?\C:\x` becomes `C:\x`; UNC and other
    /// verbatim forms are left alone). Pure text work, so it is compiled everywhere.
    pub fn strip_verbatim(path: &Path) -> PathBuf {
        let Some(text) = path.to_str() else {
            return path.to_owned();
        };
        let Some(rest) = text.strip_prefix(r"\\?\") else {
            return path.to_owned();
        };
        let mut chars = rest.chars();
        match (chars.next(), chars.next(), chars.next()) {
            (Some(drive), Some(':'), None | Some('\\')) if drive.is_ascii_alphabetic() => {
                PathBuf::from(rest)
            }
            _ => path.to_owned(),
        }
    }
}

/// Liveness locks held by runners and workers.
pub mod lock {
    use std::{
        fs::{File, OpenOptions, TryLockError},
        io,
        path::Path,
    };

    use crate::fs::FileLock as _;

    /// A lock that marks its holder alive until dropped (or the process exits).
    pub struct HeldLock(File);

    impl Drop for HeldLock {
        fn drop(&mut self) {
            // A concurrent fork can retain the file description; clear the lock explicitly.
            #[cfg(target_os = "linux")]
            crate::linux::ofd_unlock(&self.0);
            let _ = self.0.unlock_file();
        }
    }

    fn would_block() -> io::Error {
        io::Error::new(io::ErrorKind::WouldBlock, "the lock is already held")
    }

    fn try_lock(file: &File) -> io::Result<()> {
        match file.try_lock_file() {
            Ok(()) => Ok(()),
            Err(TryLockError::WouldBlock) => Err(would_block()),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    /// Create `path` if needed and take the liveness lock on it: an OFD lock on Linux, a std
    /// file lock elsewhere. `ErrorKind::WouldBlock` when another holder has it.
    pub fn hold(path: &Path) -> io::Result<HeldLock> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)?;
        #[cfg(target_os = "linux")]
        if !crate::linux::ofd_try_lock(&file)? {
            return Err(would_block());
        }
        #[cfg(not(target_os = "linux"))]
        try_lock(&file)?;
        Ok(HeldLock(file))
    }

    /// Take the lock on an open file: a std file lock, plus on Linux an OFD lock that other
    /// processes can probe with [`is_held`]. Keeping both lets workers from older binaries,
    /// which hold only the std lock, exclude this one. `WouldBlock` when held.
    pub fn hold_file(file: File) -> io::Result<HeldLock> {
        try_lock(&file)?;
        let lock = HeldLock(file);
        #[cfg(target_os = "linux")]
        if !crate::linux::ofd_try_lock(&lock.0)? {
            return Err(would_block());
        }
        Ok(lock)
    }

    /// The PIDs of the processes that hold any lock on `file`, so a caller that finds the lock
    /// taken can name who holds it. Linux reads `/proc`; elsewhere the list is empty.
    #[cfg(target_os = "linux")]
    pub fn holders(file: &File) -> Vec<u32> {
        crate::linux::lock_holders(file).unwrap_or_default()
    }

    /// The PIDs of the processes that hold any lock on `file`: unknown on this platform.
    #[cfg(not(target_os = "linux"))]
    pub fn holders(_file: &File) -> Vec<u32> {
        Vec::new()
    }

    /// Whether the kernel's lock table lists a BSD `flock` on `file`, without taking a lock;
    /// `false` when the table cannot be read.
    #[cfg(target_os = "linux")]
    pub fn flock_listed(file: &File) -> io::Result<bool> {
        crate::linux::flock_listed(file)
    }

    /// Whether some other holder has the lock on `path`, without taking it. A missing or
    /// unreadable file is not held.
    pub fn is_held(path: &Path) -> bool {
        let Ok(file) = File::open(path) else {
            return false;
        };
        held(&file)
    }

    fn held(file: &File) -> bool {
        #[cfg(target_os = "linux")]
        {
            if crate::linux::ofd_lock_held(file).unwrap_or(false) {
                return true;
            }
            // Older holders took only a BSD flock: check the kernel's lock table.
            if crate::linux::flock_listed(file).unwrap_or(false) {
                return true;
            }
            // Empty files were used by older runners holding a BSD flock.
            if !file.metadata().is_ok_and(|meta| meta.len() == 0) {
                return false;
            }
        }
        match file.try_lock_file_shared() {
            Err(TryLockError::WouldBlock) => true,
            Ok(()) => {
                let _ = file.unlock_file();
                false
            }
            Err(TryLockError::Error(_)) => false,
        }
    }
}

/// The shell used to run scripts and for the user's interactive terminal.
pub mod shell {
    use std::{ffi::OsString, io, process::Command};

    use crate::imp;

    /// The user's interactive shell: `$SHELL` or `/bin/sh`; PowerShell or `%COMSPEC%` on
    /// Windows.
    pub fn interactive() -> OsString {
        imp::interactive_shell()
    }

    /// The POSIX shell as a command without arguments: `/bin/sh`, or on Windows the `sh.exe`
    /// of Git for Windows. Where none is found it is a path that doesn't exist, so running it
    /// reports the program as missing; never an `sh` from `PATH`.
    pub fn posix() -> Command {
        imp::posix_shell()
            .unwrap_or_else(|_| Command::new(crate::programs::nowhere().join("sh.exe")))
    }

    /// A command that runs `script` with a POSIX shell (`/bin/sh -c`; on Windows, the `sh.exe`
    /// of Git for Windows, or `NotFound`).
    pub fn script(script: &str) -> io::Result<Command> {
        let mut command = imp::posix_shell()?;
        command.arg("-c").arg(script);
        Ok(command)
    }
}

/// Agent CLIs, named by the user or found through `PATH`.
///
/// A CLI installed with npm on Windows is a `.cmd` file (`claude.cmd`). `Command::new("claude")`
/// only completes `.exe`, and `cmd.exe` cannot pass on an argument with a line break, as a prompt
/// has. So the full path is resolved here, and an npm shim is replaced by what it starts. Any
/// other batch file is started as it is: std quotes its arguments for `cmd.exe`, and refuses
/// the ones it cannot pass safely.
pub mod cli {
    use std::{
        ffi::{OsStr, OsString},
        path::{Path, PathBuf},
        process::Command,
    };

    /// A command for the CLI `program`, a bare name or a path. Unix runs it as given. The
    /// command may already have arguments (a shim's script): whoever copies the program into
    /// another command must copy those too.
    pub fn command(program: impl AsRef<OsStr>) -> Command {
        let program = program.as_ref();
        if cfg!(windows) {
            command_in(program, std::env::var_os("PATH").as_deref())
        } else {
            Command::new(program)
        }
    }

    /// What [`command`] does on Windows, with `paths` as `PATH`. A name that is not found stays
    /// as it is, so starting it reports the missing program.
    pub fn command_in(program: &OsStr, paths: Option<&OsStr>) -> Command {
        // A relative entry would be looked up in whatever folder roomia runs in.
        let dirs: Vec<PathBuf> = paths
            .map(|paths| {
                std::env::split_paths(paths)
                    .filter(|dir| dir.is_absolute())
                    .collect()
            })
            .unwrap_or_default();
        let bare = !program
            .as_encoded_bytes()
            .iter()
            .any(|byte| matches!(byte, b'/' | b'\\'));
        let path = if bare {
            match dirs
                .iter()
                .find_map(|dir| crate::fs::program_in(dir, program))
            {
                Some(path) => path,
                None => return Command::new(program),
            }
        } else {
            PathBuf::from(program)
        };
        let batch = path.extension().is_some_and(|extension| {
            extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
        });
        if batch && let Some((target, args)) = npm_shim(&path, &dirs) {
            let mut command = Command::new(target);
            command.args(args);
            return command;
        }
        Command::new(path)
    }

    /// The program and first arguments an npm (`cmd-shim`) batch file starts: `node` with the
    /// package's script, or the package's own `.exe`. `None` for any other file.
    fn npm_shim(shim: &Path, dirs: &[PathBuf]) -> Option<(PathBuf, Vec<OsString>)> {
        let text = std::fs::read_to_string(shim).ok()?;
        let dir = shim.parent()?;
        let line = text
            .lines()
            .find_map(|line| line.trim_end().strip_suffix("%*"))?;
        // `endLocal & ... || title %COMSPEC% & "%_prog%" "script" %*`
        let mut words = words(line.rsplit(" & ").next()?).into_iter();
        let first = words.next()?;
        let first = first.trim_start_matches('@');
        let local = beside(dir, first);
        let node = (first == "%_prog%" && text.contains("_prog=node\""))
            || first.eq_ignore_ascii_case("node")
            || local.as_ref().is_some_and(|path| {
                path.file_name()
                    .is_some_and(|name| name.eq_ignore_ascii_case("node.exe"))
            });
        let mut script = false;
        let mut args = Vec::new();
        for word in words {
            if word.contains('%') {
                let path = beside(dir, &word).filter(|path| path.is_file())?;
                script = true;
                args.push(path.into_os_string());
            } else {
                args.push(word.into());
            }
        }
        let program = if node {
            if !script {
                return None;
            }
            std::iter::once(dir)
                .chain(dirs.iter().map(PathBuf::as_path))
                .map(|dir| dir.join("node.exe"))
                .find(|path| path.is_file())?
        } else {
            local.filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
            })?
        };
        Some((program, args))
    }

    /// `%dp0%\a\b` (or `%~dp0\a\b`) as a path under the shim's folder `dir`.
    fn beside(dir: &Path, word: &str) -> Option<PathBuf> {
        let rest = word
            .strip_prefix("%dp0%")
            .or_else(|| word.strip_prefix("%~dp0"))?;
        if rest.contains('%') {
            return None;
        }
        let mut path = dir.to_owned();
        path.extend(rest.split(['\\', '/']).filter(|part| !part.is_empty()));
        Some(path)
    }

    /// The words of a batch line, split at blanks outside double quotes.
    fn words(line: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut word = String::new();
        let mut quoted = false;
        for c in line.chars() {
            if c == '"' {
                quoted = !quoted;
            } else if c.is_whitespace() && !quoted {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            } else {
                word.push(c);
            }
        }
        if !word.is_empty() {
            words.push(word);
        }
        words
    }

    #[cfg(test)]
    mod tests {
        use std::fs;

        use super::*;

        const NODE_SHIM: &str = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n\
            :start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  \
            SET \"_prog=%dp0%\\node.exe\"\r\n) ELSE (\r\n  SET \"_prog=node\"\r\n  \
            SET PATHEXT=%PATHEXT:;.JS;=;%\r\n)\r\n\r\nendLocal & goto #_undefined_# 2>NUL || \
            title %COMSPEC% & \"%_prog%\"  \"%dp0%\\node_modules\\pkg\\cli.js\" %*\r\n";

        fn file(path: &Path, text: &str) {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn parts(command: &Command) -> (PathBuf, Vec<OsString>) {
            (
                command.get_program().into(),
                command.get_args().map(OsStr::to_owned).collect(),
            )
        }

        #[test]
        fn an_npm_shim_becomes_node_and_its_script() {
            let dir = tempfile::tempdir().unwrap();
            let shim = dir.path().join("claude.cmd");
            let script = dir.path().join("node_modules").join("pkg").join("cli.js");
            file(&shim, NODE_SHIM);
            file(&script, "");
            // Without node the shim itself is started.
            let found = command_in(shim.as_os_str(), None);
            assert_eq!(parts(&found), (shim.clone(), Vec::new()));
            // Node comes from PATH when none is beside the shim.
            let other = dir.path().join("nodejs");
            file(&other.join("node.exe"), "");
            let paths = std::env::join_paths([&other]).unwrap();
            let found = command_in(shim.as_os_str(), Some(&paths));
            assert_eq!(
                parts(&found),
                (other.join("node.exe"), vec![script.clone().into()])
            );
            file(&dir.path().join("node.exe"), "");
            let found = command_in(shim.as_os_str(), Some(&paths));
            assert_eq!(
                parts(&found),
                (dir.path().join("node.exe"), vec![script.into()])
            );
        }

        #[test]
        fn an_npm_shim_of_a_native_program_becomes_that_program() {
            let dir = tempfile::tempdir().unwrap();
            let shim = dir.path().join("claude.cmd");
            let exe = dir.path().join("node_modules").join("claude.exe");
            file(
                &shim,
                "@ECHO off\r\n\"%dp0%\\node_modules\\claude.exe\"   %*\r\n",
            );
            file(&exe, "");
            let found = command_in(shim.as_os_str(), None);
            assert_eq!(parts(&found), (exe, Vec::new()));
        }

        #[test]
        fn another_batch_file_is_started_as_it_is() {
            let dir = tempfile::tempdir().unwrap();
            let shim = dir.path().join("claude.cmd");
            file(&shim, "@echo off\r\nsomething %*\r\n");
            let found = command_in(shim.as_os_str(), None);
            assert_eq!(parts(&found), (shim, Vec::new()));
        }

        #[test]
        fn a_bare_name_is_resolved_through_path() {
            let dir = tempfile::tempdir().unwrap();
            let name = if cfg!(windows) {
                "roomia-test-cli.cmd"
            } else {
                "roomia-test-cli"
            };
            let program = dir.path().join(name);
            file(&program, "");
            crate::fs::set_executable(&program).unwrap();
            let paths = std::env::join_paths([dir.path()]).unwrap();
            let found = command_in("roomia-test-cli".as_ref(), Some(&paths));
            assert_eq!(parts(&found), (program, Vec::new()));
            let missing = command_in("roomia-no-such-cli".as_ref(), Some(&paths));
            assert_eq!(missing.get_program(), "roomia-no-such-cli");
        }
    }
}

/// Programs roomia runs itself, outside any sandbox. They come from fixed install folders, never
/// from `PATH`, so a folder an agent can write (a venv, a project's `bin`, a provider's state) can
/// never hold the one that runs.
pub mod programs {
    use std::{
        ffi::OsString,
        path::{Path, PathBuf},
        process::Command,
    };

    /// The file name of `name` on this system: `git.exe` on Windows, never a `.cmd` or `.bat`.
    pub fn file_name(name: &str) -> String {
        if cfg!(windows) && !name.to_ascii_lowercase().ends_with(".exe") {
            format!("{name}.exe")
        } else {
            name.to_owned()
        }
    }

    /// Where the system and the usual package managers install programs, in the order searched.
    /// On Windows, the places Git for Windows installs to (for everyone, for one user, Scoop).
    pub fn install_dirs() -> Vec<PathBuf> {
        let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
        let mut dirs: Vec<PathBuf> = if cfg!(windows) {
            // Windows' own default folders too, for a roomia started with an emptied environment.
            let program_files = [
                var("ProgramW6432"),
                var("ProgramFiles"),
                Some(r"C:\Program Files".into()),
                var("ProgramFiles(x86)"),
                Some(r"C:\Program Files (x86)".into()),
            ];
            program_files
                .into_iter()
                .flatten()
                .map(|dir| dir.join(r"Git\cmd"))
                .chain(
                    [
                        ("LOCALAPPDATA", r"Programs\Git\cmd"),
                        ("SCOOP", r"apps\git\current\cmd"),
                        ("USERPROFILE", r"scoop\apps\git\current\cmd"),
                        ("ProgramData", r"scoop\apps\git\current\cmd"),
                        ("ChocolateyToolsLocation", r"git\cmd"),
                    ]
                    .into_iter()
                    .filter_map(|(base, dir)| Some(var(base)?.join(dir))),
                )
                .collect()
        } else {
            // macOS's own /usr/bin/git only works with the command line tools, so the package
            // managers' come first there.
            let first: &[&str] = if cfg!(target_os = "macos") {
                &["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"]
            } else {
                &[]
            };
            let mut dirs: Vec<PathBuf> = first
                .iter()
                .chain(&[
                    "/usr/bin",
                    "/bin",
                    "/usr/local/bin",
                    "/run/current-system/sw/bin",
                    "/nix/var/nix/profiles/default/bin",
                    "/home/linuxbrew/.linuxbrew/bin",
                ])
                .map(PathBuf::from)
                .collect();
            // One plain name: a USER with a `/` or `..` would point anywhere.
            if let Some(user) = var("USER").filter(|user| {
                matches!(
                    user.components().collect::<Vec<_>>()[..],
                    [std::path::Component::Normal(_)]
                )
            }) {
                dirs.push(Path::new("/etc/profiles/per-user").join(user).join("bin"));
            }
            if let Some(home) = var("HOME") {
                dirs.push(home.join(".nix-profile/bin"));
                dirs.push(home.join(".local/state/nix/profile/bin"));
            }
            dirs
        };
        // A relative folder would be looked up from wherever roomia runs.
        dirs.retain(|dir| dir.is_absolute());
        dirs
    }

    /// The first `name` in `dirs`, as its real path (links and junctions followed).
    pub fn find(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
        let file = file_name(name);
        dirs.iter()
            .map(|dir| dir.join(&file))
            .filter(|path| path.is_file())
            .find_map(|path| crate::fs::canonicalize(&path).ok())
    }

    /// Where roomia looks for a system helper: [`install_dirs`], plus Snap's and the user's
    /// `~/.local/bin` on Unix, and on Windows the system folder and where winget, the GitHub
    /// CLI's installer, Scoop and Chocolatey put programs.
    pub fn helper_dirs() -> Vec<PathBuf> {
        let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
        let mut dirs = Vec::new();
        if cfg!(windows) {
            // The system's and the official installers' folders come first: any user may create
            // folders under ProgramData or at the drive's root, where Scoop and Chocolatey live.
            let system = var("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
            dirs.extend(
                [
                    Some(system.join("System32")),
                    var("ProgramW6432").map(|dir| dir.join("GitHub CLI")),
                    var("ProgramFiles").map(|dir| dir.join("GitHub CLI")),
                    var("LOCALAPPDATA").map(|dir| dir.join(r"Microsoft\WinGet\Links")),
                ]
                .into_iter()
                .flatten(),
            );
            dirs.extend(install_dirs());
            dirs.extend(
                [
                    var("SCOOP").map(|dir| dir.join("shims")),
                    var("USERPROFILE").map(|dir| dir.join(r"scoop\shims")),
                    var("ProgramData").map(|dir| dir.join(r"scoop\shims")),
                    var("ProgramData").map(|dir| dir.join(r"chocolatey\bin")),
                ]
                .into_iter()
                .flatten(),
            );
        } else {
            dirs.extend(install_dirs());
            dirs.push("/snap/bin".into());
            dirs.extend(var("HOME").map(|home| home.join(".local/bin")));
        }
        dirs.retain(|dir| dir.is_absolute());
        dirs
    }

    /// A command for a system helper roomia runs outside the sandbox (`ps`, `stty`, `gh`,
    /// `curl`, a clipboard tool), found in [`helper_dirs`], never in `PATH`: a
    /// folder an agent can write could hold another program of that name. The helper's own
    /// `PATH` is those folders too, for the programs it starts (`gh` runs Git, `xdg-open` a
    /// desktop's opener). The path is used as found, not resolved: a multi-call program such as
    /// busybox picks its tool by that name. When there is none, the command names a path that
    /// doesn't exist, so it fails to start.
    pub fn command(name: &str) -> Command {
        let dirs = helper_dirs();
        let file = file_name(name);
        let program = dirs
            .iter()
            .map(|dir| dir.join(&file))
            .find(|path| path.is_file())
            .unwrap_or_else(|| nowhere().join(&file));
        let mut cmd = Command::new(program);
        if let Ok(path) = std::env::join_paths(&dirs) {
            cmd.env("PATH", path);
        }
        cmd
    }

    /// A folder that holds no program and only an administrator could create: on Windows it is
    /// under the system folder, since any user may create a folder at the drive's root.
    pub fn nowhere() -> PathBuf {
        if cfg!(windows) {
            std::env::var_os("SystemRoot")
                .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
                .join("roomia-found-no-program")
        } else {
            PathBuf::from("/roomia-found-no-program")
        }
    }

    /// [`command`] for a bare name; a path as it is.
    pub fn named(program: &str) -> Command {
        if Path::new(program).components().count() > 1 {
            Command::new(program)
        } else {
            command(program)
        }
    }

    /// The Git roomia runs: the absolute path in `ROOMIA_GIT` when set, else the first in
    /// [`install_dirs`].
    pub fn git_path() -> Option<PathBuf> {
        git_from(std::env::var_os("ROOMIA_GIT"), &install_dirs())
    }

    fn git_from(chosen: Option<OsString>, dirs: &[PathBuf]) -> Option<PathBuf> {
        match chosen.map(PathBuf::from) {
            Some(path) if path.is_absolute() => crate::fs::canonicalize(&path)
                .ok()
                .filter(|path| path.is_file()),
            Some(_) => None,
            None => find("git", dirs),
        }
    }

    /// A command for [`git_path`], or for a path that doesn't exist (so it fails clearly) when
    /// there is none, set up for running Git outside the sandbox on a checkout an agent may
    /// have written:
    /// - the programs Git starts itself (`ssh`, `gpg`, `git-lfs`) come from Git's own folder and
    ///   the install folders only, never from `PATH` or `GIT_EXEC_PATH`;
    /// - hooks and the file-system monitor, both programs a checkout can name, are turned off.
    ///   The hooks folder is an absolute path no user can create (Git would read a relative one,
    ///   such as Windows' `NUL`, inside the checkout);
    /// - a bare repository is never found by looking around the current folder;
    /// - Git never goes into a submodule, whose own configuration the agent could write.
    ///
    /// Diff drivers run only for a patch, and every `git diff` that prints one passes
    /// `--no-ext-diff --no-textconv`.
    pub fn git() -> Command {
        let git = git_path().unwrap_or_else(|| nowhere().join(file_name("git")));
        let mut cmd = Command::new(&git);
        if let Ok(path) = std::env::join_paths(git_search_path(&git, &install_dirs())) {
            cmd.env("PATH", path);
        }
        cmd.env_remove("GIT_EXEC_PATH");
        let hooks = format!("core.hooksPath={}", no_hooks().display());
        // A folder that is itself a repository without `.git` (bare) is used only when named
        // with `--git-dir` or `GIT_DIR`: an agent cannot turn the folder it writes into one.
        // Nor does Git go into a submodule, whose `.git` the agent can replace: status and
        // diff still list a submodule moved to another commit, never edits inside it.
        cmd.args([
            "-c",
            &hooks,
            "-c",
            "core.fsmonitor=false",
            "-c",
            "safe.bareRepository=explicit",
            "-c",
            "diff.ignoreSubmodules=dirty",
            "-c",
            "submodule.recurse=false",
        ]);
        cmd
    }

    /// The `(major, minor)` version of the Git [`git`] runs; `None` when there is none.
    pub fn git_version() -> Option<(u32, u32)> {
        let output = git().arg("--version").output().ok()?;
        let text = String::from_utf8(output.stdout).ok()?;
        let mut parts = text.trim().strip_prefix("git version ")?.split('.');
        Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
    }

    /// `/dev/null` on Unix; on Windows a folder under the system folder that doesn't exist and
    /// only an administrator could create.
    fn no_hooks() -> PathBuf {
        if cfg!(windows) {
            std::env::var_os("SystemRoot")
                .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
                .join("roomia-no-git-hooks")
        } else {
            PathBuf::from("/dev/null")
        }
    }

    /// Git's folder, then the install folders; on Windows also the system folder, which Git's own
    /// programs need.
    fn git_search_path(git: &Path, dirs: &[PathBuf]) -> Vec<PathBuf> {
        let system = cfg!(windows)
            .then(|| std::env::var_os("SystemRoot"))
            .flatten()
            .map(|root| PathBuf::from(root).join("System32"));
        git.parent()
            .map(Path::to_path_buf)
            .into_iter()
            .chain(dirs.iter().cloned())
            .chain(system)
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn program(dir: &Path, name: &str) -> PathBuf {
            std::fs::create_dir_all(dir).unwrap();
            let path = dir.join(file_name(name));
            std::fs::write(&path, "").unwrap();
            path
        }

        #[test]
        fn helpers_come_from_the_install_folders_never_from_path() {
            let found = crate::programs::command(if cfg!(windows) { "cmd" } else { "sh" });
            assert!(Path::new(found.get_program()).is_absolute());
            // A program the install folders don't hold names a path that doesn't exist, so it
            // fails to start rather than being looked up in PATH.
            let missing = crate::programs::command("roomia-helper-only-on-path");
            assert!(Path::new(missing.get_program()).is_absolute());
            assert!(!Path::new(missing.get_program()).exists());
        }

        #[test]
        fn git_comes_from_the_install_folders_or_roomia_git_never_from_path() {
            let temp = tempfile::tempdir().unwrap();
            let root = crate::fs::canonicalize(temp.path()).unwrap();
            let (first, second) = (root.join("first"), root.join("second"));
            let planted = program(&root.join("venv/bin"), "git");
            let installed = program(&second, "git");
            let dirs = [first.clone(), second.clone()];
            // A missing or empty folder is skipped; PATH plays no part.
            assert_eq!(git_from(None, &dirs), Some(installed.clone()));
            assert_eq!(git_from(None, &[]), None);
            // ROOMIA_GIT wins when it is an absolute path to a file, else nothing runs.
            assert_eq!(git_from(Some(planted.clone().into()), &dirs), Some(planted));
            assert_eq!(git_from(Some("git".into()), &dirs), None);
            assert_eq!(git_from(Some(root.join("none").into()), &dirs), None);
            // Git's own programs: its folder, then the install folders (and the system
            // folder on Windows); never PATH.
            let mut expected = vec![second.clone(), first, second];
            if cfg!(windows)
                && let Some(root) = std::env::var_os("SystemRoot")
            {
                expected.push(PathBuf::from(root).join("System32"));
            }
            assert_eq!(git_search_path(&installed, &dirs), expected);
            // The command itself: no GIT_EXEC_PATH, hooks and the monitor off.
            let cmd = git();
            assert!(
                cmd.get_envs()
                    .any(|(key, value)| key == "GIT_EXEC_PATH" && value.is_none())
            );
            let args: Vec<_> = cmd.get_args().map(|arg| arg.to_string_lossy()).collect();
            // An absolute hooks folder: a relative one would be read inside the checkout.
            assert!(args.iter().any(|arg| {
                arg.strip_prefix("core.hooksPath=")
                    .is_some_and(|dir| Path::new(dir).is_absolute())
            }));
            for setting in [
                "core.fsmonitor=false",
                "safe.bareRepository=explicit",
                "diff.ignoreSubmodules=dirty",
                "submodule.recurse=false",
            ] {
                assert!(args.contains(&setting.into()), "{setting}");
            }
        }

        #[cfg(unix)]
        #[test]
        fn a_linked_program_is_found_where_it_really_is() {
            let temp = tempfile::tempdir().unwrap();
            let root = crate::fs::canonicalize(temp.path()).unwrap();
            let real = program(&root.join("cellar/git/bin"), "git");
            std::fs::create_dir(root.join("bin")).unwrap();
            std::os::unix::fs::symlink(&real, root.join("bin/git")).unwrap();
            // A dangling link is no program.
            std::os::unix::fs::symlink(root.join("gone"), root.join("bin/roomwrap")).unwrap();
            let dirs = [root.join("bin")];
            assert_eq!(find("git", &dirs), Some(real));
            assert_eq!(find("roomwrap", &dirs), None);
        }
    }
}

/// Random bytes from the operating system.
pub mod random {
    use std::io;

    /// Fill `bytes` from the system's random source: `/dev/urandom` on Unix,
    /// `BCryptGenRandom` on Windows.
    pub fn fill(bytes: &mut [u8]) -> io::Result<()> {
        crate::imp::random_fill(bytes)
    }
}

/// Memory the system can give new work.
pub mod memory {
    /// Make glibc hold less freed memory: at most 2 arenas, and blocks of 128 KiB or more in
    /// their own mappings, returned when freed. Call it before the first thread starts. A
    /// limit the user set with `MALLOC_ARENA_MAX` or `MALLOC_MMAP_THRESHOLD_` is left alone.
    /// `mallopt` changes only this process, so children don't inherit the limits. A no-op
    /// without glibc on Linux.
    pub fn limit_allocator() {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        for (variable, parameter, value) in [
            ("MALLOC_ARENA_MAX", libc::M_ARENA_MAX, 2),
            ("MALLOC_MMAP_THRESHOLD_", libc::M_MMAP_THRESHOLD, 131_072),
        ] {
            if std::env::var_os(variable).is_none() {
                // SAFETY: mallopt takes two integers and changes only the allocator's
                // settings, under the allocator's own lock.
                unsafe { libc::mallopt(parameter, value) };
            }
        }
    }

    /// Bytes of memory available without swapping (`MemAvailable`). `None` on Windows and on
    /// Unix systems without `/proc/meminfo`, and when it cannot be read.
    pub fn available() -> Option<u64> {
        #[cfg(unix)]
        {
            crate::unix::available_memory()
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
}

/// The CPU time a realtime thread may use without blocking (`RLIMIT_RTTIME`, issue 430).
///
/// With a soft limit of 0 the kernel sends SIGKILL to a process as soon as one of its threads
/// runs with realtime scheduling. PipeWire sets such a limit when rtkit is missing, and child
/// processes inherit it. Linux only: elsewhere the functions report `ErrorKind::Unsupported`.
pub mod realtime {
    use std::io;

    /// A soft limit below this many microseconds is too small to run with. rtkit's own limit
    /// (200 ms) and the kernel's default (none) are well above it.
    pub const MIN_SOFT_US: u64 = 10_000;

    /// The value of a limit that is not set.
    pub const UNLIMITED: u64 = u64::MAX;

    /// The soft and hard limits, in microseconds.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Limit {
        pub soft: u64,
        pub hard: u64,
    }

    /// The limit this process inherited and the one it has after [`protect`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Protection {
        pub inherited: Limit,
        pub current: Limit,
    }

    impl Protection {
        pub fn raised(self) -> bool {
            self.current.soft != self.inherited.soft
        }

        /// Still too small: the hard limit did not allow more.
        pub fn too_low(self) -> bool {
            self.current.soft < MIN_SOFT_US
        }
    }

    /// The soft limit to set in place of `limit.soft`: the hard limit, when the soft one is
    /// too small and the hard one is not. `None` when there is nothing to do or no way.
    pub fn raised_soft(limit: Limit) -> Option<u64> {
        (limit.soft < MIN_SOFT_US && limit.hard >= MIN_SOFT_US).then_some(limit.hard)
    }

    /// This process's limit now.
    pub fn limit() -> io::Result<Limit> {
        #[cfg(target_os = "linux")]
        {
            crate::linux::realtime_limit()
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "RLIMIT_RTTIME is a Linux limit",
            ))
        }
    }

    /// Raise a soft limit that is too small, when the hard limit allows. What this process
    /// starts afterwards inherits the result. A failed raise leaves the limit as it was.
    pub fn protect() -> io::Result<Protection> {
        let inherited = limit()?;
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut current = inherited;
        #[cfg(target_os = "linux")]
        if let Some(soft) = raised_soft(inherited) {
            let raised = Limit { soft, ..inherited };
            if crate::linux::set_realtime_limit(raised).is_ok() {
                current = raised;
            }
        }
        Ok(Protection { inherited, current })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_a_small_soft_limit_under_a_large_enough_hard_one_is_raised() {
            for (soft, hard, raised) in [
                (0, UNLIMITED, Some(UNLIMITED)),
                (1, 200_000, Some(200_000)),
                (0, 0, None),
                (500, MIN_SOFT_US - 1, None),
                (MIN_SOFT_US, UNLIMITED, None),
                (200_000, 200_000, None),
                (UNLIMITED, UNLIMITED, None),
            ] {
                assert_eq!(raised_soft(Limit { soft, hard }), raised, "{soft} {hard}");
            }
        }

        /// The limit counts only for realtime threads, and no test has one, so lowering it
        /// for a moment is harmless.
        #[cfg(target_os = "linux")]
        #[test]
        fn a_zero_soft_limit_is_raised_to_the_hard_limit() {
            let before = limit().unwrap();
            crate::linux::set_realtime_limit(Limit { soft: 0, ..before }).unwrap();
            let found = protect();
            let after = limit();
            crate::linux::set_realtime_limit(before).unwrap();
            let found = found.unwrap();
            assert_eq!(found.inherited.soft, 0);
            assert_eq!(after.unwrap(), found.current);
            assert_eq!(found.too_low(), before.hard < MIN_SOFT_US);
            assert_eq!(found.raised(), before.hard >= MIN_SOFT_US);
        }
    }
}

/// The load of this process and of the system, for the app's meters.
pub mod load {
    use std::time::Duration;

    /// One reading. A field is `None` when it cannot be read.
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub struct Load {
        /// User and kernel CPU time this process has used since it started.
        pub cpu_time: Option<Duration>,
        /// Resident memory (the working set on Windows) of this process, in bytes.
        pub rss_bytes: Option<u64>,
        /// Physical memory the system can give new work, in bytes.
        pub available_bytes: Option<u64>,
        /// The 1-minute load average. Windows has none.
        pub load_average: Option<f32>,
    }

    /// Read the load on macOS and Windows. Every field is `None` elsewhere: Linux callers
    /// read `/proc` themselves.
    pub fn read() -> Load {
        #[cfg(target_os = "macos")]
        {
            crate::macos::load()
        }
        #[cfg(windows)]
        {
            crate::windows::load()
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            Load::default()
        }
    }

    #[cfg(all(test, any(target_os = "macos", windows)))]
    mod tests {
        #[test]
        fn reads_the_cpu_time_and_memory_of_this_process() {
            let load = super::read();
            assert!(load.cpu_time.is_some());
            assert!(load.rss_bytes.is_some_and(|bytes| bytes > 0));
            assert!(load.available_bytes.is_some_and(|bytes| bytes > 0));
            assert_eq!(load.load_average.is_some(), cfg!(target_os = "macos"));
        }
    }
}

/// Pseudo-terminals, for driving a full-screen CLI.
pub mod pty {
    use std::{fs::File, io};

    use crate::imp;

    /// Both ends of a pseudo-terminal.
    pub struct Pty {
        /// The side roomia reads and writes.
        pub master: File,
        /// The side given to the child as its terminal.
        pub slave: File,
    }

    /// Open a pseudo-terminal of `rows` by `cols`. Linux only for now: other Unix systems and
    /// Windows (which would need ConPTY) report `ErrorKind::Unsupported`.
    pub fn open(rows: u16, cols: u16) -> io::Result<Pty> {
        imp::open_pty(rows, cols)
    }
}

/// The computer itself.
pub mod host {
    /// Its network name; `None` when the system does not say.
    pub fn name() -> Option<String> {
        crate::imp::host_name().filter(|name| !name.is_empty())
    }
}

/// Thin, optional desktop integrations.
pub mod desktop {
    use std::{
        ffi::OsStr,
        io::{self, Write},
        process::{Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    use crate::imp;

    /// Copy `text` to the clipboard with the first helper that works; `false` when none does.
    pub fn copy_text(text: &str) -> bool {
        imp::copy_text(text)
    }

    /// Open a file, folder or URL with the desktop's default handler.
    pub fn open(target: &OsStr) -> io::Result<()> {
        imp::open(target)
    }

    /// `text` as UTF-16LE after a byte order mark, which is how `clip.exe` takes any
    /// character whatever the code page.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn utf16_with_bom(text: &str) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        bytes
    }

    /// Run `program`, write `input` to its stdin and report whether it exited successfully
    /// within 2 s.
    pub(crate) fn pipe_to(program: &str, args: &[&str], input: &[u8]) -> bool {
        let mut command = crate::programs::named(program);
        command.args(args);
        pipe_command(command, input)
    }

    /// [`pipe_to`] for a command that is already set up.
    pub(crate) fn pipe_command(mut command: Command, input: &[u8]) -> bool {
        let Ok(mut child) = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        let written = child
            .stdin
            .take()
            .is_some_and(|mut stdin| stdin.write_all(input).is_ok());
        let started = Instant::now();
        while written && started.elapsed() < Duration::from_secs(2) {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        false
    }
}

/// Find `name` in the `paths` of a PATH-like list. Pure, so it is tested on every platform.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn find_in_paths(name: &str, paths: &std::ffi::OsStr) -> Option<std::path::PathBuf> {
    std::env::split_paths(paths)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsString, path::Path};

    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(*value))
        }
    }

    #[test]
    fn clipboard_text_for_windows_is_utf16_after_a_byte_order_mark() {
        assert_eq!(desktop::utf16_with_bom(""), [0xFF, 0xFE]);
        assert_eq!(
            desktop::utf16_with_bom("a\u{e9}\u{1F600}"),
            [0xFF, 0xFE, 0x61, 0, 0xE9, 0, 0x3D, 0xD8, 0x00, 0xDE]
        );
    }

    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    #[test]
    fn exclusive_rename_preserves_existing_targets() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let parent = fs::open_dir_nofollow(&root).unwrap();
        let source = root.join("room");
        let target = root.join("new room");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("marker"), b"original").unwrap();

        std::fs::create_dir(&target).unwrap();
        assert!(fs::rename_noreplace(&parent, &source, &target).is_err());
        assert!(target.is_dir());
        assert!(std::fs::read_dir(&target).unwrap().next().is_none());
        std::fs::remove_dir(&target).unwrap();

        std::fs::write(&target, b"occupied").unwrap();
        assert!(fs::rename_noreplace(&parent, &source, &target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"occupied");
        std::fs::remove_file(&target).unwrap();

        fs::rename_noreplace(&parent, &source, &target).unwrap();
        assert!(!source.exists());
        assert_eq!(std::fs::read(target.join("marker")).unwrap(), b"original");
    }

    // Windows paths need a drive, so "/c" there is not the absolute path the rule asks for.
    #[cfg(unix)]
    #[test]
    fn xdg_variables_win_over_home() {
        let dirs = dirs::resolve_unix(&env(&[
            ("HOME", "/home/u"),
            ("XDG_CONFIG_HOME", "/c"),
            ("XDG_STATE_HOME", "/s"),
            ("XDG_CACHE_HOME", "/k"),
        ]));
        assert_eq!(dirs.home.as_deref(), Some(Path::new("/home/u")));
        assert_eq!(dirs.config_root.as_deref(), Some(Path::new("/c/roomia")));
        assert_eq!(dirs.state_root.as_deref(), Some(Path::new("/s/roomia")));
        assert_eq!(dirs.cache_root.as_deref(), Some(Path::new("/k/roomia")));
    }

    #[test]
    fn home_is_the_fallback_and_nothing_resolves_without_it() {
        let under_home = [
            Some("/home/u"),
            Some("/home/u/.config/roomia"),
            Some("/home/u/.local/state/roomia"),
            Some("/home/u/.cache/roomia"),
        ];
        type Case<'a> = (&'a [(&'a str, &'a str)], [Option<&'a str>; 4]);
        let cases: [Case; 3] = [
            (&[("HOME", "/home/u")], under_home),
            // An empty config home and relative state and cache homes are ignored.
            (
                &[
                    ("HOME", "/home/u"),
                    ("XDG_CONFIG_HOME", ""),
                    ("XDG_STATE_HOME", "relative"),
                    ("XDG_CACHE_HOME", "relative"),
                ],
                under_home,
            ),
            (&[], [None; 4]),
        ];
        for (vars, expected) in cases {
            let dirs = dirs::resolve_unix(&env(vars));
            let resolved = [
                dirs.home.as_deref(),
                dirs.config_root.as_deref(),
                dirs.state_root.as_deref(),
                dirs.cache_root.as_deref(),
            ];
            assert_eq!(resolved, expected.map(|p| p.map(Path::new)), "{vars:?}");
        }
    }

    #[test]
    fn windows_rules_use_appdata_and_localappdata() {
        let dirs = dirs::resolve_windows(&env(&[
            ("USERPROFILE", "C:/Users/u"),
            ("APPDATA", "C:/Users/u/AppData/Roaming"),
            ("LOCALAPPDATA", "C:/Users/u/AppData/Local"),
        ]));
        assert_eq!(dirs.home.as_deref(), Some(Path::new("C:/Users/u")));
        assert_eq!(
            dirs.config_root.as_deref(),
            Some(Path::new("C:/Users/u/AppData/Roaming/roomia"))
        );
        assert_eq!(
            dirs.state_root.as_deref(),
            Some(Path::new("C:/Users/u/AppData/Local/roomia/state"))
        );
        assert_eq!(
            dirs.cache_root.as_deref(),
            Some(Path::new("C:/Users/u/AppData/Local/roomia/cache"))
        );
    }

    #[test]
    fn windows_rules_take_home_and_absolute_xdg_folders_first() {
        let dirs = dirs::resolve_windows(&env(&[
            ("HOME", "C:/h"),
            ("USERPROFILE", "C:/Users/u"),
            ("APPDATA", "C:/Users/u/AppData/Roaming"),
            ("LOCALAPPDATA", "C:/Users/u/AppData/Local"),
            (
                "XDG_CONFIG_HOME",
                if cfg!(windows) {
                    "C:/h/config"
                } else {
                    "/h/config"
                },
            ),
            ("XDG_STATE_HOME", "relative/state"),
        ]));
        assert_eq!(dirs.home.as_deref(), Some(Path::new("C:/h")));
        let config = if cfg!(windows) {
            "C:/h/config/roomia"
        } else {
            "/h/config/roomia"
        };
        assert_eq!(dirs.config_root.as_deref(), Some(Path::new(config)));
        assert_eq!(
            dirs.state_root.as_deref(),
            Some(Path::new("C:/Users/u/AppData/Local/roomia/state"))
        );
    }

    #[test]
    fn the_real_environment_matches_the_pure_rules() {
        let expected = dirs::resolve(&|name| std::env::var_os(name));
        assert_eq!(dirs::home(), expected.home);
        assert_eq!(dirs::config_root(), expected.config_root);
        assert_eq!(dirs::state_root(), expected.state_root);
        assert_eq!(dirs::cache_root(), expected.cache_root);
    }

    #[test]
    fn temp_dir_and_null_device() {
        assert!(dirs::temp_dir().is_dir());
        let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
        assert_eq!(dirs::null_device(), Path::new(null));
        assert!(std::fs::File::open(dirs::null_device()).is_ok());
    }

    #[test]
    fn strips_only_plain_drive_verbatim_prefixes() {
        assert_eq!(
            fs::strip_verbatim(Path::new(r"\\?\C:\work\x")),
            Path::new(r"C:\work\x")
        );
        assert_eq!(fs::strip_verbatim(Path::new(r"\\?\C:")), Path::new("C:"));
        assert_eq!(
            fs::strip_verbatim(Path::new(r"\\?\UNC\host\share")),
            Path::new(r"\\?\UNC\host\share")
        );
        assert_eq!(fs::strip_verbatim(Path::new("/a/b")), Path::new("/a/b"));
    }

    #[test]
    fn finds_a_file_in_a_path_list() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        std::fs::write(second.path().join("tool"), "").unwrap();
        let paths = std::env::join_paths([first.path(), second.path()]).unwrap();
        assert_eq!(
            find_in_paths("tool", &paths),
            Some(second.path().join("tool"))
        );
        assert_eq!(find_in_paths("missing", &paths), None);
    }
}

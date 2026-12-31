//! Linux-only primitives: `/proc`, open file description (OFD) locks and pidfd.
//!
//! Copied from `roomia-core` (`jobs.rs`, `leaders.rs`, `state.rs`, `worker.rs`); the report in
//! `deliverables/t1-platform-crate-report.md` lists the origin of each function.

use std::{
    collections::BTreeSet,
    ffi::{CString, OsString},
    fs::{self, File},
    io::{self, ErrorKind},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{ffi::OsStringExt, process::CommandExt},
    },
    path::Path,
    process::Command,
    sync::OnceLock,
};

use nix::{
    fcntl::{FcntlArg, fcntl},
    sys::stat::{major, minor},
};

use crate::{
    process::{Check, ProcInfo, Stop},
    realtime::Limit,
};

/// Set this process's soft `RLIMIT_AS` to `bytes` or the inherited hard limit,
/// whichever is smaller, raising an inherited lower soft limit. The hard limit
/// stays, so this process and its children can raise the soft limit back
/// without privileges; `refuse_process_creation` does not block `setrlimit` or
/// `prlimit64`. This bounds runaway use, not code that lifts the limit.
pub fn limit_address_space(bytes: u64) -> io::Result<()> {
    // SAFETY: getrlimit and setrlimit only inspect and change this process's
    // own resource limits.
    unsafe {
        let mut current = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_AS, &mut current) != 0 {
            return Err(io::Error::last_os_error());
        }
        let soft = if current.rlim_max == libc::RLIM_INFINITY {
            bytes
        } else {
            bytes.min(current.rlim_max)
        };
        let new = libc::rlimit {
            rlim_cur: soft,
            rlim_max: current.rlim_max,
        };
        if libc::setrlimit(libc::RLIMIT_AS, &new) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Set this process's soft `RLIMIT_NOFILE` to `soft` or the inherited hard
/// limit, whichever is smaller, raising an inherited lower soft limit. The hard
/// limit stays, so this process and its children can raise the soft limit back
/// without privileges; `refuse_process_creation` does not block `setrlimit` or
/// `prlimit64`. Already-open descriptors stay open, even above the limit.
pub fn limit_open_files(soft: u64) -> io::Result<()> {
    // SAFETY: getrlimit and setrlimit only inspect and change this process's
    // own resource limits.
    unsafe {
        let mut current = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut current) != 0 {
            return Err(io::Error::last_os_error());
        }
        let new = libc::rlimit {
            rlim_cur: soft.min(current.rlim_max),
            rlim_max: current.rlim_max,
        };
        if libc::setrlimit(libc::RLIMIT_NOFILE, &new) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// This process's `RLIMIT_RTTIME`, in microseconds.
pub fn realtime_limit() -> io::Result<Limit> {
    let mut current = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit only writes this process's limit into `current`, a valid
    // `rlimit` that outlives the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_RTTIME, &mut current) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Limit {
        soft: current.rlim_cur,
        hard: current.rlim_max,
    })
}

/// Set this process's `RLIMIT_RTTIME`. Without privileges the hard limit can only
/// go down, and the soft limit cannot pass it.
pub fn set_realtime_limit(limit: Limit) -> io::Result<()> {
    let new = libc::rlimit {
        rlim_cur: limit.soft,
        rlim_max: limit.hard,
    };
    // SAFETY: setrlimit only reads `new`, a valid `rlimit` that outlives the call,
    // and changes only this process's own limit.
    if unsafe { libc::setrlimit(libc::RLIMIT_RTTIME, &new) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// seccomp BPF encoding (`linux/filter.h`, `linux/seccomp.h`).
const BPF_LD_W_ABS: u16 = 0x20;
const BPF_ALU_AND_K: u16 = 0x54;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_RET_K: u16 = 0x06;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7FFF_0000;
/// `__X32_SYSCALL_BIT`: the x32 ABI on x86_64 sets this bit in syscall numbers,
/// which the audit architecture cannot distinguish from x86_64, so the filter
/// refuses any number carrying it. No other architecture uses bit 30.
const X32_SYSCALL_BIT: u32 = 0x4000_0000;
/// `clone` flags that make the new task a thread: the kernel requires all three.
const THREAD_CLONE_FLAGS: u32 =
    libc::CLONE_VM as u32 | libc::CLONE_SIGHAND as u32 | libc::CLONE_THREAD as u32;
/// Byte offset of `args[0]`'s low word in `struct seccomp_data`: `nr` and
/// `arch` take 8 bytes, `instruction_pointer` 8 more, then the 64-bit args.
#[cfg(target_endian = "little")]
const ARGS0_LOW: u32 = 16;
#[cfg(target_endian = "big")]
const ARGS0_LOW: u32 = 20;

#[repr(C)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

const fn filter(code: u16, jt: u8, jf: u8, k: u32) -> SockFilter {
    SockFilter { code, jt, jf, k }
}

/// The `AUDIT_ARCH_*` of this build, for the filter's architecture check.
fn audit_arch() -> Option<u32> {
    #[cfg(target_arch = "x86_64")]
    {
        Some(0xC000_003E)
    }
    #[cfg(target_arch = "x86")]
    {
        Some(0x4000_0003)
    }
    #[cfg(target_arch = "aarch64")]
    {
        Some(0xC000_00B7)
    }
    #[cfg(target_arch = "arm")]
    {
        Some(0x4000_0028)
    }
    #[cfg(target_arch = "riscv64")]
    {
        Some(0xC000_00F3)
    }
    #[cfg(target_arch = "loongarch64")]
    {
        Some(0xC000_0102)
    }
    // s390x passes the clone flags in a different argument slot; until that
    // is handled the filter is not installed there.
    #[cfg(not(any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "riscv64",
        target_arch = "loongarch64"
    )))]
    {
        None
    }
}

/// Install a seccomp filter that refuses process creation: `execve`,
/// `execveat`, `fork`, `vfork`, `clone3` and any `clone` without all thread
/// flags (`CLONE_VM | CLONE_SIGHAND | CLONE_THREAD`). `fork` and `vfork` are
/// listed only where those syscalls exist; `clone3` returns `ENOSYS` so libc
/// falls back to `clone`. Refused syscalls return an error instead of killing
/// the process, and threads keep working. The filter cannot be removed; install
/// it only where process creation must stay refused for the process lifetime.
pub fn refuse_process_creation() -> io::Result<()> {
    let Some(arch) = audit_arch() else {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "seccomp filter is not implemented for this architecture",
        ));
    };
    // Syscall numbers refused with EPERM. `fork` and `vfork` do not exist on
    // aarch64, riscv64 or loongarch64, which only have `clone`.
    #[cfg(any(target_arch = "x86_64", target_arch = "x86", target_arch = "arm"))]
    let refused = [
        libc::SYS_execve as u32,
        libc::SYS_execveat as u32,
        libc::SYS_fork as u32,
        libc::SYS_vfork as u32,
    ];
    #[cfg(not(any(target_arch = "x86_64", target_arch = "x86", target_arch = "arm")))]
    let refused = [libc::SYS_execve as u32, libc::SYS_execveat as u32];

    // The program is a Vec so the jump offsets stay right on every
    // architecture. `jt`/`jf` count the instructions after the next one.
    let mut program: Vec<SockFilter> = Vec::new();
    // 0-1: the audit architecture must match this build's.
    program.push(filter(BPF_LD_W_ABS, 0, 0, 4));
    let arch_check = program.len();
    program.push(filter(BPF_JMP_JEQ_K, 0, 0, arch));
    // 2-5: the syscall number must not carry the x32 ABI bit. The AND
    // overwrites the accumulator, so nr is loaded again for the checks below.
    program.push(filter(BPF_LD_W_ABS, 0, 0, 0));
    program.push(filter(BPF_ALU_AND_K, 0, 0, X32_SYSCALL_BIT));
    let x32_check = program.len();
    program.push(filter(BPF_JMP_JEQ_K, 0, 0, 0));
    program.push(filter(BPF_LD_W_ABS, 0, 0, 0));
    // Refused syscalls.
    let mut refuse_at = Vec::with_capacity(refused.len());
    for &nr in &refused {
        refuse_at.push(program.len());
        program.push(filter(BPF_JMP_JEQ_K, 0, 0, nr));
    }
    // clone3 is answered with ENOSYS so libc falls back to clone.
    let clone3_at = program.len();
    program.push(filter(BPF_JMP_JEQ_K, 0, 0, libc::SYS_clone3 as u32));
    // clone is checked on args[0]: all thread flags or EPERM.
    let clone_at = program.len();
    program.push(filter(BPF_JMP_JEQ_K, 0, 0, libc::SYS_clone as u32));
    program.push(filter(BPF_LD_W_ABS, 0, 0, ARGS0_LOW));
    program.push(filter(BPF_ALU_AND_K, 0, 0, THREAD_CLONE_FLAGS));
    let flags_at = program.len();
    program.push(filter(BPF_JMP_JEQ_K, 0, 0, THREAD_CLONE_FLAGS));
    let eperm_at = program.len();
    program.push(filter(
        BPF_RET_K,
        0,
        0,
        SECCOMP_RET_ERRNO | libc::EPERM as u32,
    ));
    let enosys_at = program.len();
    program.push(filter(
        BPF_RET_K,
        0,
        0,
        SECCOMP_RET_ERRNO | libc::ENOSYS as u32,
    ));
    let allow_at = program.len();
    program.push(filter(BPF_RET_K, 0, 0, SECCOMP_RET_ALLOW));

    program[arch_check].jf = (eperm_at - arch_check - 1) as u8;
    program[x32_check].jf = (eperm_at - x32_check - 1) as u8;
    for &at in &refuse_at {
        program[at].jt = (eperm_at - at - 1) as u8;
    }
    program[clone3_at].jt = (enosys_at - clone3_at - 1) as u8;
    program[clone_at].jf = (allow_at - clone_at - 1) as u8;
    program[flags_at].jt = (allow_at - flags_at - 1) as u8;
    program[flags_at].jf = (eperm_at - flags_at - 1) as u8;

    // SAFETY: prctl with documented arguments; the kernel copies the filter,
    // so `program` only has to outlive the call.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        let fprog = SockFprog {
            len: program.len() as u16,
            filter: program.as_ptr(),
        };
        if libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER as libc::c_ulong,
            &fprog as *const SockFprog,
            0,
            0,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(crate) fn close_extra_fds_on_exec(cmd: &mut Command) {
    // SAFETY: the hook only makes a syscall on the forked child's descriptor table. CLOEXEC
    // keeps Command's exec-error pipe usable until exec, when every extra descriptor closes.
    unsafe {
        cmd.pre_exec(|| {
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) == 0
            {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        });
    }
}

/// The Linux half of [`crate::process::detach_background`]: raise `oom_score_adj` to 500,
/// never lowering it, and take the lowest best-effort IO priority, unless the class is already
/// idle. Failures are ignored. Async-signal-safe.
pub(crate) fn lower_oom_and_io_priority() {
    const OOM_FIRST: u32 = 500;
    const WHO_PROCESS: libc::c_long = 1;
    const CLASS_SHIFT: libc::c_long = 13;
    const CLASS_BEST_EFFORT: libc::c_long = 2;
    const CLASS_IDLE: libc::c_long = 3;
    let path = c"/proc/self/oom_score_adj";
    let mut text = [0u8; 16];
    // SAFETY: the path is NUL-terminated and every buffer outlives the call that uses it.
    unsafe {
        let fd = libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        if fd >= 0 {
            let read = libc::read(fd, text.as_mut_ptr().cast(), text.len());
            libc::close(fd);
            // A negative value starts with `-`, so it reads as 0: below the target.
            let value = text
                .iter()
                .take(usize::try_from(read).unwrap_or(0))
                .take_while(|byte| byte.is_ascii_digit())
                .fold(0, |sum, byte| sum * 10 + u32::from(byte - b'0'));
            if read > 0 && value < OOM_FIRST {
                write_proc(path, b"500");
            }
        }
        if libc::syscall(libc::SYS_ioprio_get, WHO_PROCESS, 0 as libc::c_long) >> CLASS_SHIFT
            != CLASS_IDLE
        {
            libc::syscall(
                libc::SYS_ioprio_set,
                WHO_PROCESS,
                0 as libc::c_long,
                (CLASS_BEST_EFFORT << CLASS_SHIFT) | 7,
            );
        }
    }
}

/// A new session gets an autogroup of its own at nice 0, and the scheduler then shares the CPU
/// between autogroups, whatever the nice values inside them. So give the autogroup of a low
/// priority process its nice value too. Call it only after `setsid`, or it changes the
/// parent's group. Failures are ignored. Async-signal-safe.
pub(crate) fn carry_nice_to_autogroup() {
    // SAFETY: plain system call on the calling process.
    let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
    if let Ok(nice @ 1..=19) = u8::try_from(nice) {
        let text = [b'0' + nice / 10, b'0' + nice % 10];
        // The kernel reads a leading zero as octal, so one digit is written alone.
        write_proc(c"/proc/self/autogroup", &text[usize::from(nice < 10)..]);
    }
}

/// Write `value` to a `/proc` file, ignoring failures. Async-signal-safe.
fn write_proc(path: &std::ffi::CStr, value: &[u8]) {
    // SAFETY: the path is NUL-terminated and `value` outlives the write.
    unsafe {
        let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if fd >= 0 {
            libc::write(fd, value.as_ptr().cast(), value.len());
            libc::close(fd);
        }
    }
}

/// The fields of `/proc/PID/stat` this crate uses.
pub(crate) struct Stat {
    pub(crate) state: String,
    pub(crate) parent: u32,
    pub(crate) group: u32,
    pub(crate) utime: u64,
    pub(crate) stime: u64,
    pub(crate) start: u64,
}

impl Stat {
    pub(crate) fn exited(&self) -> bool {
        matches!(self.state.as_str(), "Z" | "X")
    }
}

/// Parse one `/proc/PID/stat` line, reading fields after the last `)` since the command name
/// may contain spaces and parentheses.
pub(crate) fn parse_stat(line: &str) -> Option<Stat> {
    let mut fields = line.rsplit_once(')')?.1.split_whitespace();
    let state = fields.next()?.to_owned();
    let parent = fields.next()?.parse().ok()?;
    let group = fields.next()?.parse().ok()?;
    // Skip session, tty, tpgid, flags, minflt, cminflt, majflt, cmajflt.
    let mut rest = fields.skip(8);
    let utime = rest.next()?.parse().ok()?;
    let stime = rest.next()?.parse().ok()?;
    // Skip cutime, cstime, priority, nice, threads, itrealvalue.
    let start = rest.nth(6)?.parse().ok()?;
    Some(Stat {
        state,
        parent,
        group,
        utime,
        stime,
        start,
    })
}

pub(crate) fn stat(pid: u32) -> Option<Stat> {
    parse_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// The start time of `pid` in clock ticks since boot; `None` for a missing or exited process.
pub(crate) fn birth(pid: u32) -> Option<u64> {
    let stat = stat(pid)?;
    (!stat.exited()).then_some(stat.start)
}

/// Whether `pid` is a live (not zombie) process, from `/proc` and `kill(pid, 0)`.
pub(crate) fn alive(pid: u32) -> bool {
    if stat(pid).is_some_and(|stat| stat.exited()) {
        return false;
    }
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists.
    let result = unsafe { libc::kill(raw, 0) };
    result == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

pub(crate) fn command_line(pid: u32) -> Option<Vec<OsString>> {
    let args = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let args = args.strip_suffix(b"\0").unwrap_or(&args);
    Some(
        args.split(|byte| *byte == 0)
            .map(|arg| OsString::from_vec(arg.to_vec()))
            .collect(),
    )
}

/// The environment of `pid`; `PermissionDenied` for another user's process.
pub(crate) fn environment(pid: u32) -> io::Result<Vec<OsString>> {
    let env = fs::read(format!("/proc/{pid}/environ"))?;
    Ok(env
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| OsString::from_vec(entry.to_vec()))
        .collect())
}

/// The parent, process group, session, controlling terminal and its foreground group.
pub(crate) fn terminal(pid: u32) -> io::Result<crate::process::Terminal> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let invalid = || io::Error::new(ErrorKind::InvalidData, "invalid process status");
    let (_, fields) = stat.rsplit_once(')').ok_or_else(invalid)?;
    let mut fields = fields.split_whitespace().skip(1);
    let mut next = || -> io::Result<i64> {
        fields
            .next()
            .and_then(|field| field.parse().ok())
            .ok_or_else(invalid)
    };
    let parent = u32::try_from(next()?).map_err(|_| invalid())?;
    let mut field = || -> io::Result<i32> { i32::try_from(next()?).map_err(|_| invalid()) };
    Ok(crate::process::Terminal {
        parent,
        group: field()?,
        session: field()?,
        tty: field()?,
        foreground: field()?,
    })
}

fn all_pids() -> impl Iterator<Item = u32> {
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            name.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| name.parse().ok())?
        })
}

pub(crate) fn list() -> Vec<ProcInfo> {
    all_pids()
        .filter_map(|pid| {
            let stat = stat(pid)?;
            Some(ProcInfo {
                pid,
                parent: stat.parent,
                group: Some(stat.group),
                exited: stat.exited(),
            })
        })
        .collect()
}

/// Whether the process exited, is a zombie, or (given `birth`) is a different process now.
pub fn exited(pid: u32, birth: Option<u64>) -> io::Result<bool> {
    let line = match fs::read(format!("/proc/{pid}/stat")) {
        Ok(line) => line,
        Err(error)
            if error.kind() == ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            return Ok(true);
        }
        Err(error) => return Err(error),
    };
    let line = String::from_utf8_lossy(&line);
    match parse_stat(&line) {
        Some(stat) if stat.exited() => Ok(true),
        Some(stat) => Ok(birth.is_some_and(|birth| birth != stat.start)),
        None => Err(io::Error::other(format!(
            "could not check whether process {pid} exited"
        ))),
    }
}

/// Whether `error`, from reading a process's `/proc` entry, means the process is gone
/// (`NotFound` or `ESRCH`).
pub fn process_gone(error: &io::Error) -> bool {
    error.kind() == ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

/// Whether `pid`'s environment holds `entry` (`NAME=value`); `None` while it is empty, as it is
/// for a moment while a new process starts.
pub fn environ_has(pid: u32, entry: &[u8]) -> io::Result<Option<bool>> {
    let environ = fs::read(format!("/proc/{pid}/environ"))?;
    Ok((!environ.is_empty()).then(|| environ.split(|byte| *byte == 0).any(|item| item == entry)))
}

/// Processor time used by `pid` and its live descendants, in milliseconds.
pub fn tree_cpu_ms(pid: u32) -> Option<u64> {
    let all: Vec<(u32, Stat)> = all_pids()
        .filter_map(|pid| Some((pid, stat(pid)?)))
        .collect();
    all.iter().find(|(p, stat)| *p == pid && !stat.exited())?;
    let mut tree = BTreeSet::from([pid]);
    loop {
        let before = tree.len();
        for (child, stat) in &all {
            if tree.contains(&stat.parent) {
                tree.insert(*child);
            }
        }
        if tree.len() == before {
            break;
        }
    }
    let ticks: u64 = all
        .iter()
        .filter(|(p, _)| tree.contains(p))
        .map(|(_, stat)| stat.utime + stat.stime)
        .sum();
    // SAFETY: sysconf has no preconditions.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let hz = u64::try_from(hz).ok().filter(|hz| *hz > 0).unwrap_or(100);
    Some(ticks * 1000 / hz)
}

/// `pid` and its ancestors.
pub fn ancestors(pid: u32) -> Vec<u32> {
    let mut found = vec![pid];
    let mut current = pid;
    while current > 1 && found.len() < 64 {
        let Some(stat) = stat(current) else {
            break;
        };
        if stat.parent == current || stat.parent == 0 {
            break;
        }
        found.push(stat.parent);
        current = stat.parent;
    }
    found
}

/// The executable file name of `pid` (`/proc/PID/exe`, else `/proc/PID/comm`).
pub fn exe_name(pid: u32) -> Option<String> {
    let exe = fs::read_link(format!("/proc/{pid}/exe")).ok();
    exe.as_ref()
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .or_else(|| fs::read_to_string(format!("/proc/{pid}/comm")).ok())
}

impl Stop {
    pub(crate) fn number(self) -> i32 {
        match self {
            Self::Hangup => libc::SIGHUP,
            Self::Terminate => libc::SIGTERM,
            Self::Kill => libc::SIGKILL,
        }
    }
}

/// Signal `pid` only if `check` accepts it; `Ok(false)` when the process is gone. The process
/// file descriptor is opened first and the check made after, so a process that takes the id
/// later cannot get the signal.
pub fn signal_checked(pid: u32, check: impl FnOnce() -> Check, stop: Stop) -> io::Result<bool> {
    let Ok(raw_pid) = i32::try_from(pid) else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("invalid process id {pid}"),
        ));
    };
    // SAFETY: plain system call; the result is checked before use.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw_pid, 0) };
    if fd < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(false);
        }
        return Err(io::Error::other(format!(
            "could not open process {pid} to signal it safely: {error}"
        )));
    }
    // SAFETY: `fd` is a new descriptor this function owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    match check() {
        Check::Verified => {}
        Check::Gone => return Ok(false),
        Check::Unverified(why) => {
            return Err(io::Error::other(format!(
                "process {pid} is not verified ({why}); not signalled"
            )));
        }
    }
    // SAFETY: plain system call on a descriptor this function owns.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            stop.number(),
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(false);
        }
        return Err(io::Error::other(format!(
            "could not send signal {} to process {pid}: {error}",
            stop.number()
        )));
    }
    Ok(true)
}

fn exclusive_lock_request() -> libc::flock {
    libc::flock {
        l_type: libc::F_WRLCK as _,
        l_whence: libc::SEEK_SET as _,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    }
}

/// Take an OFD write lock without waiting; `Ok(false)` when another description holds it.
pub(crate) fn ofd_try_lock(file: &File) -> io::Result<bool> {
    match fcntl(file, FcntlArg::F_OFD_SETLK(&exclusive_lock_request())) {
        Ok(_) => Ok(true),
        Err(nix::errno::Errno::EACCES | nix::errno::Errno::EAGAIN) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Clear an OFD lock, even when a forked child retains the file description.
pub(crate) fn ofd_unlock(file: &File) {
    let mut request = exclusive_lock_request();
    request.l_type = libc::F_UNLCK as _;
    let _ = fcntl(file, FcntlArg::F_OFD_SETLK(&request));
}

pub(crate) fn ofd_lock_held(file: &File) -> io::Result<bool> {
    let mut request = exclusive_lock_request();
    fcntl(file, FcntlArg::F_OFD_GETLK(&mut request))?;
    Ok(i32::from(request.l_type) != libc::F_UNLCK)
}

/// `MAJOR:MINOR:INODE` of `file` as the kernel's lock table writes it. The device is the
/// filesystem's (superblock's), which on btrfs differs from `st_dev` for a subvolume;
/// `/proc/self/mountinfo` names it for the file's mount, with `st_dev` as fallback. btrfs
/// numbers inodes per subvolume, so the key also matches a file with the same number in
/// another subvolume (a snapshot): the table cannot tell them apart.
fn lock_table_key(file: &File) -> io::Result<String> {
    use std::os::unix::fs::MetadataExt;

    let metadata = file.metadata()?;
    let (device_major, device_minor) = mount_device(file).unwrap_or_else(|| {
        let dev = metadata.dev();
        (major(dev), minor(dev))
    });
    Ok(format!(
        "{device_major:02x}:{device_minor:02x}:{}",
        metadata.ino()
    ))
}

/// The superblock device of the mount `file` was opened on.
fn mount_device(file: &File) -> Option<(u64, u64)> {
    let fdinfo = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd())).ok()?;
    // A mount point need not be UTF-8.
    let mountinfo = fs::read("/proc/self/mountinfo").ok()?;
    device_of_mount(&fdinfo, &String::from_utf8_lossy(&mountinfo))
}

/// The device `mountinfo` gives the mount that `fdinfo` names.
fn device_of_mount(fdinfo: &str, mountinfo: &str) -> Option<(u64, u64)> {
    let id = fdinfo
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))?
        .trim();
    let mount = mountinfo
        .lines()
        .find(|line| line.split_ascii_whitespace().next() == Some(id))?;
    let (major, minor) = mount.split_ascii_whitespace().nth(2)?.split_once(':')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// Whether the kernel's lock table lists a BSD `flock` on `file`, without taking a lock.
pub(crate) fn flock_listed(file: &File) -> io::Result<bool> {
    let key = lock_table_key(file)?;
    let locks = match fs::read_to_string("/proc/locks") {
        Ok(locks) => locks,
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    Ok(locks.lines().any(|line| {
        let mut fields = line.split_ascii_whitespace().skip(1);
        fields.next() == Some("FLOCK") && fields.nth(3) == Some(key.as_str())
    }))
}

/// Processes holding a lock (BSD `flock`, OFD or POSIX) on `file`. Each process's
/// `/proc/PID/fdinfo` lists open-file locks, naming OFD holders that `/proc/locks` shows only
/// as PID -1; without readable fdinfo, `/proc/locks`'s PID column is used. Excludes waiters
/// (`->`) and processes whose `/proc` entries this user cannot read.
pub(crate) fn lock_holders(file: &File) -> io::Result<Vec<u32>> {
    use std::os::unix::fs::MetadataExt;

    let metadata = file.metadata()?;
    let identity = (metadata.dev(), metadata.ino());
    let waits = |line: &str| line.split_ascii_whitespace().any(|field| field == "->");
    let mut holders = BTreeSet::new();
    for entry in fs::read_dir("/proc")?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(descriptors) = fs::read_dir(entry.path().join("fdinfo")) else {
            continue;
        };
        for descriptor in descriptors.flatten() {
            let Ok(info) = fs::read_to_string(descriptor.path()) else {
                continue;
            };
            // Which file is locked is asked of the descriptor, not read from the line: on
            // btrfs the line's device is not the one `stat` reports.
            if info
                .lines()
                .any(|line| line.starts_with("lock:") && !waits(line))
                && fs::metadata(entry.path().join("fd").join(descriptor.file_name()))
                    .is_ok_and(|open| (open.dev(), open.ino()) == identity)
            {
                holders.insert(pid);
                break;
            }
        }
    }
    if holders.is_empty()
        && let Ok(locks) = fs::read_to_string("/proc/locks")
    {
        // `1: FLOCK  ADVISORY  WRITE 1234 08:02:5678 0 EOF`
        let key = lock_table_key(file)?;
        holders.extend(
            locks
                .lines()
                .filter(|line| !waits(line))
                .filter(|line| line.split_ascii_whitespace().any(|field| field == key))
                .filter_map(|line| line.split_ascii_whitespace().nth(4)?.parse::<u32>().ok()),
        );
    }
    Ok(holders.into_iter().collect())
}

/// Signal-handler data, built before install.
static SIGNAL_DATA: OnceLock<SignalData> = OnceLock::new();

struct SignalData {
    /// NUL-terminated crash file path.
    path: CString,
    /// NUL-terminated heartbeat file path.
    heartbeat: CString,
}

/// Signals that mean the app is broken: report, then die the default way.
const FATAL_SIGNALS: [libc::c_int; 5] = [
    libc::SIGSEGV,
    libc::SIGBUS,
    libc::SIGABRT,
    libc::SIGILL,
    libc::SIGFPE,
];
/// Signals that ask the app to stop: report, then die the default way so the exit status is
/// what the sender expects.
const STOP_SIGNALS: [libc::c_int; 4] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT];

pub(crate) fn install_signals(file: &Path, heartbeat: &Path) {
    let (Ok(path), Ok(beat)) = (
        CString::new(file.as_os_str().as_encoded_bytes()),
        CString::new(heartbeat.as_os_str().as_encoded_bytes()),
    ) else {
        return;
    };
    if SIGNAL_DATA
        .set(SignalData {
            path,
            heartbeat: beat,
        })
        .is_err()
    {
        return;
    }
    // An alternate stack lets the handler run after a stack overflow (main thread only).
    let stack = Box::leak(vec![0u8; 64 * 1024].into_boxed_slice());
    // SAFETY: sigaltstack and sigaction with a zeroed struct that is then filled in.
    unsafe {
        let ss = libc::stack_t {
            ss_sp: stack.as_mut_ptr().cast(),
            ss_flags: 0,
            ss_size: stack.len(),
        };
        libc::sigaltstack(&ss, std::ptr::null_mut());
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_signal
            as extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void)
            as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_RESETHAND | libc::SA_ONSTACK;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in FATAL_SIGNALS.iter().chain(&STOP_SIGNALS) {
            libc::sigaction(*signal, &action, std::ptr::null_mut());
        }
    }
}

/// What the signal handler knows, copied out of `siginfo_t`.
#[derive(Debug, Clone, Copy)]
struct SignalFacts {
    signal: libc::c_int,
    code: libc::c_int,
    /// Sender (pid, uid) when a process sent the signal (si_code <= 0).
    sender: Option<(libc::pid_t, libc::uid_t)>,
    /// Fault address for SIGSEGV, SIGBUS, SIGILL and SIGFPE raised by the CPU (si_code > 0).
    addr: Option<usize>,
    own_pid: libc::pid_t,
    unix_s: i64,
}

fn signal_name(signal: libc::c_int) -> &'static [u8] {
    match signal {
        libc::SIGSEGV => b"SIGSEGV",
        libc::SIGBUS => b"SIGBUS",
        libc::SIGABRT => b"SIGABRT",
        libc::SIGILL => b"SIGILL",
        libc::SIGFPE => b"SIGFPE",
        libc::SIGTERM => b"SIGTERM",
        libc::SIGHUP => b"SIGHUP",
        libc::SIGINT => b"SIGINT",
        libc::SIGQUIT => b"SIGQUIT",
        _ => b"signal",
    }
}

fn code_name(signal: libc::c_int, code: libc::c_int) -> &'static [u8] {
    match (signal, code) {
        (_, libc::SI_USER) => b"SI_USER, sent with kill()",
        (_, libc::SI_QUEUE) => b"SI_QUEUE, sent with sigqueue()",
        (_, libc::SI_TKILL) => b"SI_TKILL, sent with tgkill() (raise or abort)",
        (_, libc::SI_KERNEL) => b"SI_KERNEL, sent by the kernel",
        (libc::SIGSEGV, 1) => b"SEGV_MAPERR, address not mapped",
        (libc::SIGSEGV, 2) => b"SEGV_ACCERR, no permission for the address",
        (libc::SIGBUS, 1) => b"BUS_ADRALN, misaligned address",
        (libc::SIGBUS, 2) => b"BUS_ADRERR, no such physical address",
        (libc::SIGBUS, 3) => b"BUS_OBJERR, hardware error on a mapped object",
        (libc::SIGFPE, 1) => b"FPE_INTDIV, integer divide by zero",
        (libc::SIGILL, 1) => b"ILL_ILLOPC, illegal opcode",
        _ => b"",
    }
}

/// Writes `n` in decimal into `buf` and returns the digits. No allocation.
fn format_dec(n: i64, buf: &mut [u8; 24]) -> &[u8] {
    let mut i = buf.len();
    let mut v = n.unsigned_abs();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if n < 0 {
        i -= 1;
        buf[i] = b'-';
    }
    &buf[i..]
}

/// Writes `n` as `0x…` hex into `buf` and returns it. No allocation.
fn format_hex(n: u64, buf: &mut [u8; 24]) -> &[u8] {
    let mut i = buf.len();
    let mut v = n;
    loop {
        i -= 1;
        buf[i] = b"0123456789abcdef"[(v & 0xf) as usize];
        v >>= 4;
        if v == 0 {
            break;
        }
    }
    i -= 2;
    buf[i] = b'0';
    buf[i + 1] = b'x';
    &buf[i..]
}

/// The signal report's head. Async-signal-safe: no allocation, only `put` calls. `comm` is the
/// sender's process name, empty when unknown.
fn write_signal_report(put: &mut dyn FnMut(&[u8]), facts: &SignalFacts, comm: &[u8]) {
    let mut buf = [0u8; 24];
    let stop = STOP_SIGNALS.contains(&facts.signal);
    put(if stop {
        b"# roomia-app crash report: stopped by a signal\n\n- Signal: "
    } else {
        b"# roomia-app crash report: fatal signal\n\n- Signal: "
    });
    put(signal_name(facts.signal));
    put(b" (");
    put(format_dec(i64::from(facts.signal), &mut buf));
    put(b")\n- si_code: ");
    put(format_dec(i64::from(facts.code), &mut buf));
    let meaning = code_name(facts.signal, facts.code);
    if !meaning.is_empty() {
        put(b" (");
        put(meaning);
        put(b")");
    }
    put(b"\n- Sender: ");
    match facts.sender {
        Some((pid, uid)) => {
            put(b"pid ");
            put(format_dec(i64::from(pid), &mut buf));
            if pid == facts.own_pid {
                put(b" (this process)");
            } else if !comm.is_empty() {
                put(b" (");
                put(comm);
                put(b")");
            }
            put(b", uid ");
            put(format_dec(i64::from(uid), &mut buf));
        }
        None => put(b"none, raised by the kernel"),
    }
    if let Some(addr) = facts.addr {
        put(b"\n- Fault address: ");
        put(format_hex(addr as u64, &mut buf));
    }
    put(b"\n- Unix time: ");
    put(format_dec(facts.unix_s, &mut buf));
    put(b"\n");
}

/// Reads `/proc/<pid>/comm` into `out` using only open and read; returns the name without the
/// newline, or an empty slice.
fn read_comm(pid: libc::pid_t, out: &mut [u8; 64]) -> &[u8] {
    let mut path = [0u8; 48];
    let mut digits = [0u8; 24];
    let mut len = 0;
    for part in [
        b"/proc/".as_slice(),
        format_dec(i64::from(pid), &mut digits),
        b"/comm\0",
    ] {
        path[len..len + part.len()].copy_from_slice(part);
        len += part.len();
    }
    // SAFETY: `path` is NUL-terminated; `out` outlives the read.
    let n = unsafe {
        let fd = libc::open(path.as_ptr().cast(), libc::O_RDONLY);
        if fd < 0 {
            return &[];
        }
        let n = libc::read(fd, out.as_mut_ptr().cast(), out.len());
        libc::close(fd);
        n
    };
    let n = usize::try_from(n).unwrap_or(0);
    let end = out[..n].iter().position(|b| *b == b'\n').unwrap_or(n);
    &out[..end]
}

/// Async-signal-safe: only open, read, write, close, clock_gettime, sigaction and raise, plus
/// reads of data built before install.
extern "C" fn on_signal(signal: libc::c_int, info: *mut libc::siginfo_t, _ctx: *mut libc::c_void) {
    if let Some(data) = SIGNAL_DATA.get() {
        // SAFETY: the kernel passes a valid siginfo_t with SA_SIGINFO; the union field read
        // matches si_code (a sender for codes <= 0, a fault address for CPU faults).
        let (code, sender, addr) = unsafe {
            if info.is_null() {
                (0, None, None)
            } else {
                let code = (*info).si_code;
                let fault = FATAL_SIGNALS.contains(&signal) && signal != libc::SIGABRT;
                let sender = (code <= 0).then(|| ((*info).si_pid(), (*info).si_uid()));
                let addr = (code > 0 && code != libc::SI_KERNEL && fault)
                    .then(|| (*info).si_addr() as usize);
                (code, sender, addr)
            }
        };
        let mut now: libc::timespec = unsafe { std::mem::zeroed() };
        // SAFETY: clock_gettime is async-signal-safe and writes into `now`.
        unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut now) };
        let facts = SignalFacts {
            signal,
            code,
            sender,
            addr,
            // SAFETY: getpid is async-signal-safe.
            own_pid: unsafe { libc::getpid() },
            unix_s: now.tv_sec,
        };
        let mut comm_buf = [0u8; 64];
        let comm = match sender {
            Some((pid, _)) if pid > 0 && pid != facts.own_pid => read_comm(pid, &mut comm_buf),
            _ => &[],
        };
        // SAFETY: paths are NUL-terminated; each buffer outlives its write call.
        unsafe {
            let fd = libc::open(
                data.path.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                0o644,
            );
            if fd >= 0 {
                let mut put = |bytes: &[u8]| {
                    libc::write(fd, bytes.as_ptr().cast(), bytes.len());
                };
                write_signal_report(&mut put, &facts, comm);
                put(b"- Heartbeat file: ");
                put(data.heartbeat.as_bytes());
                put(b"\n\n## Last heartbeat\n\n```json\n");
                let beat = libc::open(data.heartbeat.as_ptr(), libc::O_RDONLY);
                if beat >= 0 {
                    let mut chunk = [0u8; 1024];
                    for _ in 0..32 {
                        let n = libc::read(beat, chunk.as_mut_ptr().cast(), chunk.len());
                        if n <= 0 {
                            break;
                        }
                        put(&chunk[..n as usize]);
                    }
                    libc::close(beat);
                }
                put(b"\n```\n");
                libc::close(fd);
            }
        }
    }
    // SAFETY: sigaction and raise are async-signal-safe. SA_RESETHAND already restored the
    // default action; resetting it again makes that explicit for stop signals. The raise ends
    // the process with the usual exit status.
    unsafe {
        if STOP_SIGNALS.contains(&signal) {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
        libc::raise(signal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_format_without_allocation() {
        let mut buf = [0u8; 24];
        assert_eq!(format_dec(0, &mut buf), b"0");
        assert_eq!(format_dec(-6, &mut buf), b"-6");
        assert_eq!(format_dec(i64::MIN, &mut buf), b"-9223372036854775808");
        assert_eq!(format_hex(0, &mut buf), b"0x0");
        assert_eq!(format_hex(u64::MAX, &mut buf), b"0xffffffffffffffff");
    }

    #[test]
    fn the_signal_report_names_sender_and_code() {
        let mut out = Vec::new();
        let facts = SignalFacts {
            signal: libc::SIGTERM,
            code: libc::SI_USER,
            sender: Some((1234, 1000)),
            addr: None,
            own_pid: 99,
            unix_s: 1_700_000_000,
        };
        write_signal_report(&mut |b| out.extend_from_slice(b), &facts, b"Hyprland");
        let text = String::from_utf8(out).unwrap();
        for want in [
            "# roomia-app crash report: stopped by a signal",
            "- Signal: SIGTERM (15)",
            "- si_code: 0 (SI_USER, sent with kill())",
            "- Sender: pid 1234 (Hyprland), uid 1000",
            "- Unix time: 1700000000",
        ] {
            assert!(text.contains(want), "missing {want:?} in\n{text}");
        }
        let mut out = Vec::new();
        let facts = SignalFacts {
            signal: libc::SIGSEGV,
            code: 1,
            sender: None,
            addr: Some(0x10),
            ..facts
        };
        write_signal_report(&mut |b| out.extend_from_slice(b), &facts, b"");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("crash report: fatal signal"));
        assert!(text.contains("- si_code: 1 (SEGV_MAPERR, address not mapped)"));
        assert!(text.contains("- Sender: none, raised by the kernel"));
        assert!(text.contains("- Fault address: 0x10"));
    }

    #[test]
    fn read_comm_reads_this_process_name() {
        let mut buf = [0u8; 64];
        // SAFETY: getpid has no preconditions.
        let pid = unsafe { libc::getpid() };
        assert!(!read_comm(pid, &mut buf).is_empty());
        assert!(read_comm(-1, &mut buf).is_empty());
    }

    #[test]
    fn names_the_process_holding_a_flock_or_an_ofd_lock() -> io::Result<()> {
        use crate::fs::FileLock as _;
        let dir = std::env::temp_dir().join(format!("roomia-holders-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let path = dir.join("held.lock");
        let holder = File::create(&path)?;
        let probe = File::open(&path)?;
        assert!(lock_holders(&probe)?.is_empty());
        assert!(!flock_listed(&probe)?);
        holder.lock_file()?;
        // A child another test is starting may hold a copy of the handle and be named too.
        assert!(lock_holders(&probe)?.contains(&std::process::id()));
        // On btrfs this holds only with the superblock's device.
        assert!(flock_listed(&probe)?);
        holder.unlock_file()?;
        let ofd = fs::OpenOptions::new().write(true).open(&path)?;
        assert!(ofd_try_lock(&ofd)?);
        // A child another test is starting may hold a copy of the handle and be named too.
        assert!(lock_holders(&probe)?.contains(&std::process::id()));
        ofd_unlock(&ofd);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn takes_the_lock_table_device_from_the_mount() {
        // A btrfs subvolume: `stat` would report another device than 0:29 (`00:1d`).
        let mountinfo = "22 1 0:21 / /proc rw shared:5 - proc proc rw\n\
                         36 1 0:29 /@home /home rw shared:1 - btrfs /dev/sda2 rw,subvol=/@home\n\
                         361 1 8:2 / /boot rw - ext4 /dev/sda1 rw\n";
        let fdinfo = "pos:\t0\nflags:\t0100000\nmnt_id:\t36\nino:\t257\n";
        assert_eq!(device_of_mount(fdinfo, mountinfo), Some((0, 29)));
        assert_eq!(device_of_mount("mnt_id:\t361\n", mountinfo), Some((8, 2)));
        assert_eq!(device_of_mount("mnt_id:\t7\n", mountinfo), None);
        assert_eq!(device_of_mount("pos:\t0\n", mountinfo), None);
    }

    #[test]
    fn parses_a_stat_line_with_parentheses_in_the_name() {
        let line = "42 (a) b (c)) S 7 8 9 0 -1 4194560 100 0 0 0 11 22 0 0 20 0 1 0 12345 1000 50";
        let stat = parse_stat(line).unwrap();
        assert_eq!(
            (stat.parent, stat.group, stat.utime, stat.stime, stat.start),
            (7, 8, 11, 22, 12345)
        );
        assert!(!stat.exited());
        assert!(
            parse_stat("1 (x) Z 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5")
                .unwrap()
                .exited()
        );
    }
}

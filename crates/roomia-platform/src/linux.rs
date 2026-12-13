//! Linux-only primitives: `/proc`, open file description (OFD) locks and pidfd.
//!
//! Copied from `roomia-core` (`jobs.rs`, `leaders.rs`, `state.rs`, `worker.rs`); the report in
//! `deliverables/t1-platform-crate-report.md` lists the origin of each function.

use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs::{self, File},
    io::{self, ErrorKind},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStringExt,
    },
};

use nix::{
    fcntl::{FcntlArg, fcntl},
    sys::stat::{major, minor},
};

use crate::process::{Check, ProcInfo, Stop};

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

/// Parse one `/proc/PID/stat` line. The command name may hold spaces and parentheses, so the
/// fields are read after the last `)`.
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

/// Whether the kernel's lock table lists a BSD `flock` on `file`, without taking a lock.
pub(crate) fn flock_listed(file: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let metadata = file.metadata()?;
    let dev = metadata.dev();
    let key = format!("{:02x}:{:02x}:{}", major(dev), minor(dev), metadata.ino());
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

/// The processes that hold a lock (BSD `flock`, OFD or POSIX) on `file`. Each process's
/// `/proc/PID/fdinfo` lists the locks of its open files, which names OFD holders that
/// `/proc/locks` shows only as PID -1. When no fdinfo entry is readable, the PID column of
/// `/proc/locks` is used. Waiters (`->`) are not holders. Processes whose `/proc` entries this
/// user cannot read are left out.
pub(crate) fn lock_holders(file: &File) -> io::Result<Vec<u32>> {
    use std::os::unix::fs::MetadataExt;

    let metadata = file.metadata()?;
    let dev = metadata.dev();
    let key = format!("{:02x}:{:02x}:{}", major(dev), minor(dev), metadata.ino());
    let held_on = |line: &str| {
        let mut fields = line.split_ascii_whitespace();
        !fields.clone().any(|field| field == "->") && fields.any(|field| field == key)
    };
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
            if info
                .lines()
                .any(|line| line.starts_with("lock:") && held_on(line))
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
        holders.extend(
            locks
                .lines()
                .filter(|line| held_on(line))
                .filter_map(|line| line.split_ascii_whitespace().nth(4)?.parse::<u32>().ok()),
        );
    }
    Ok(holders.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_process_holding_a_flock_or_an_ofd_lock() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("roomia-holders-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let path = dir.join("held.lock");
        let holder = File::create(&path)?;
        let probe = File::open(&path)?;
        assert!(lock_holders(&probe)?.is_empty());
        holder.lock()?;
        assert_eq!(lock_holders(&probe)?, vec![std::process::id()]);
        holder.unlock()?;
        let ofd = fs::OpenOptions::new().write(true).open(&path)?;
        assert!(ofd_try_lock(&ofd)?);
        assert_eq!(lock_holders(&probe)?, vec![std::process::id()]);
        ofd_unlock(&ofd);
        fs::remove_dir_all(dir)?;
        Ok(())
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

//! Ending everything a session started, so closing a pane or the app leaves no orphans.
//!
//! The program on a PTY is the leader of its own session (see [`crate::Program`]), so its
//! process id is also the session id. [`tree`] finds every process still in that session plus
//! every descendant of the leader, which also catches a child that started a session of its
//! own. [`end`] sends them `SIGHUP`, the signal a terminal sends when it closes, waits a grace
//! period, and sends `SIGKILL` to what is left. No GUI types.

use std::{
    collections::BTreeSet,
    thread,
    time::{Duration, Instant},
};

/// How often [`end`] checks whether the processes are gone.
const POLL: Duration = Duration::from_millis(20);

/// One process from `/proc/PID/stat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub parent: u32,
    pub session: u32,
    /// Exited but not yet reaped by its parent.
    pub zombie: bool,
}

/// Parse one `/proc/PID/stat` line. The command name may hold spaces and parentheses, so the
/// fields are read after the last `)`.
pub fn parse_stat(line: &str) -> Option<Process> {
    let pid = line.split_once(' ')?.0.parse().ok()?;
    let rest = &line[line.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace();
    let state = fields.next()?;
    let parent = fields.next()?.parse().ok()?;
    let _group = fields.next()?;
    let session = fields.next()?.parse().ok()?;
    Some(Process {
        pid,
        parent,
        session,
        zombie: state == "Z" || state == "X",
    })
}

/// Every process on the system, as far as `/proc` shows them.
#[cfg(target_os = "linux")]
pub fn processes() -> Vec<Process> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .bytes()
                .all(|b| b.is_ascii_digit())
        })
        .filter_map(|entry| std::fs::read_to_string(entry.path().join("stat")).ok())
        .filter_map(|line| parse_stat(&line))
        .collect()
}

/// Without `/proc`, only the leader itself is known.
#[cfg(not(target_os = "linux"))]
pub fn processes() -> Vec<Process> {
    Vec::new()
}

/// The processes that belong to `leaders`' sessions, from a process list: each leader, every
/// process whose session is a leader's, and every descendant of those. Never this process.
pub fn members(all: &[Process], leaders: &[u32]) -> BTreeSet<u32> {
    let mut found: BTreeSet<u32> = leaders.iter().copied().collect();
    found.extend(
        all.iter()
            .filter(|process| leaders.contains(&process.session))
            .map(|process| process.pid),
    );
    loop {
        let before = found.len();
        let children: Vec<u32> = all
            .iter()
            .filter(|process| found.contains(&process.parent))
            .map(|process| process.pid)
            .collect();
        found.extend(children);
        if found.len() == before {
            break;
        }
    }
    found.remove(&std::process::id());
    found.remove(&0);
    found.remove(&1);
    found
}

/// Whether a `/proc/PID/cmdline` (NUL separated) is a Roomia background job runner, which is
/// started in a session of its own so a job survives its leader.
pub fn is_job_runner(cmdline: &[u8]) -> bool {
    let mut args = cmdline.split(|b| *b == 0).filter(|arg| !arg.is_empty());
    let program = args.next().unwrap_or_default();
    program.rsplit(|b| *b == b'/').next() == Some(b"roomia") && args.any(|arg| arg == b"job-run")
}

/// `members` without the job runners (and what they started): a pane closing must not end a
/// job the leader delegated, since jobs outlive their leader on purpose.
fn without_job_runners(
    all: &[Process],
    mut found: BTreeSet<u32>,
    leaders: &[u32],
) -> BTreeSet<u32> {
    let runners: Vec<u32> = found
        .iter()
        .copied()
        .filter(|pid| !leaders.contains(pid))
        .filter(|pid| {
            std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| is_job_runner(&line))
        })
        .collect();
    let mut kept: BTreeSet<u32> = runners.iter().copied().collect();
    loop {
        let before = kept.len();
        let children: Vec<u32> = all
            .iter()
            .filter(|process| kept.contains(&process.parent))
            .map(|process| process.pid)
            .collect();
        kept.extend(children);
        if kept.len() == before {
            break;
        }
    }
    found.retain(|pid| !kept.contains(pid));
    found
}

/// The live processes of the sessions led by `leaders`, except detached job runners.
pub fn tree(leaders: &[u32]) -> BTreeSet<u32> {
    let all = processes();
    let mut found = without_job_runners(&all, members(&all, leaders), leaders);
    found.retain(|pid| alive_in(&all, *pid));
    found
}

fn alive_in(all: &[Process], pid: u32) -> bool {
    if cfg!(target_os = "linux") {
        all.iter()
            .any(|process| process.pid == pid && !process.zombie)
    } else {
        // `kill(pid, 0)` succeeds on a zombie too: an exited child of this app (the leader) that
        // its `Session` has not waited for yet would read as running until the timeout.
        signal(pid, 0) && !exited_child(pid)
    }
}

/// Whether `pid` is a child of this process that has exited and waits to be reaped. Leaves it
/// unreaped (`WNOWAIT`), so the `Session` holding it still gets its exit status.
fn exited_child(pid: u32) -> bool {
    let id: libc::id_t = pid;
    // SAFETY: an all-zero `siginfo_t` is valid plain data; `waitid` only writes into it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a valid, writable `siginfo_t` for the whole call.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            id,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // With `WNOHANG` and no exited child, the call succeeds and leaves `info` zeroed.
    result == 0 && info.si_signo == libc::SIGCHLD
}

fn signal(pid: u32, signal: i32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: `kill` takes plain integers and has no memory effects.
    unsafe { libc::kill(pid, signal) == 0 }
}

/// End the sessions led by `leaders`: `SIGHUP` to every member, up to `grace` for them to exit,
/// then `SIGKILL` to whatever is left (the session is listed again first, so a process started
/// during the grace period is caught too). Returns the processes still alive after that, which
/// should be none. Blocks for at most `grace` plus a short wait after `SIGKILL`.
pub fn end(leaders: &[u32], grace: Duration) -> BTreeSet<u32> {
    let mut targets = tree(leaders);
    for pid in &targets {
        signal(*pid, libc::SIGHUP);
    }
    let gone = |targets: &BTreeSet<u32>, deadline: Instant| loop {
        let all = processes();
        let left: BTreeSet<u32> = targets
            .iter()
            .copied()
            .filter(|pid| alive_in(&all, *pid))
            .collect();
        if left.is_empty() || Instant::now() >= deadline {
            return left;
        }
        thread::sleep(POLL);
    };
    let left = gone(&targets, Instant::now() + grace);
    targets = left;
    targets.extend(tree(leaders));
    if targets.is_empty() {
        return targets;
    }
    for pid in &targets {
        signal(*pid, libc::SIGKILL);
    }
    gone(&targets, Instant::now() + Duration::from_secs(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: u32, parent: u32, session: u32) -> Process {
        Process {
            pid,
            parent,
            session,
            zombie: false,
        }
    }

    #[test]
    fn reads_stat_lines_with_odd_command_names() {
        let line = "4242 (a (b) c) S 4000 4242 4242 34816 4242 4194560 0 0";
        assert_eq!(
            parse_stat(line),
            Some(Process {
                pid: 4242,
                parent: 4000,
                session: 4242,
                zombie: false
            })
        );
        assert!(parse_stat("7 (x) Z 1 7 7 0").unwrap().zombie);
        assert_eq!(parse_stat("garbage"), None);
    }

    #[test]
    fn recognizes_job_runners() {
        assert!(is_job_runner(
            b"/home/u/.local/bin/roomia\0--room\0/p/.roomia\0job-run\0abc12\0"
        ));
        assert!(is_job_runner(b"roomia\0--room\0r\0job-run\0x\0"));
        assert!(!is_job_runner(b"/usr/bin/roomia\0lead\0"));
        assert!(!is_job_runner(b"/usr/bin/cat\0job-run\0"));
        assert!(!is_job_runner(b""));
    }

    #[test]
    fn members_follow_the_session_and_the_descendants() {
        let all = [
            process(100, 50, 100),  // the leader
            process(101, 100, 100), // its child
            process(102, 101, 102), // a grandchild in its own session
            process(103, 102, 102), // and its child
            process(104, 1, 100),   // reparented, still in the session
            process(200, 50, 200),  // another session
            process(201, 200, 200),
        ];
        let found: Vec<u32> = members(&all, &[100]).into_iter().collect();
        assert_eq!(found, [100, 101, 102, 103, 104]);
        assert!(members(&all, &[]).is_empty());
    }
}

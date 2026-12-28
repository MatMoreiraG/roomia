//! `mcp.log` in the room: when each leader MCP server started and why it ended (issue 245).
//! A `start` line with no `exit` line after it means the process was killed by a signal it
//! cannot catch, such as the kernel's OOM killer (SIGKILL); `journalctl -k` then names the killer.
//! Logging never fails the server: an unwritable room just leaves no line.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    sync::{Mutex, PoisonError},
};

use chrono::{SecondsFormat, Utc};
use roomia_core::platform::os::process::{Identity, is_running};

pub(super) const FILE: &str = "mcp.log";
/// Past this size the log moves to `mcp.log.old`, which keeps one previous log.
const MAX_BYTES: u64 = 256 * 1024;
/// The end of the log that [`killed`] reads; the status line asks often.
const TAIL_BYTES: u64 = 64 * 1024;

/// Append one line, stamped with the time and this process id.
pub(super) fn line(room: &Path, text: &str) {
    let path = room.join(FILE);
    if fs::metadata(&path).is_ok_and(|meta| meta.len() > MAX_BYTES) {
        let _ = fs::rename(&path, room.join(format!("{FILE}.old")));
    }
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    let _ = writeln!(
        file,
        "{} pid {} {}",
        Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        std::process::id(),
        text.replace('\n', " | ")
    );
}

/// The start line: the parent (the client that spawned the server) and the server's own
/// `oom_score_adj`, the two facts a later drop needs.
pub(super) fn started(room: &Path) {
    let boot = roomia_platform::crash::boot_id()
        .map(|id| format!(" boot {id}"))
        .unwrap_or_default();
    line(room, &format!("start{}{boot}", process_facts()));
}

/// ` parent PID oom_score_adj N`; the score file exists on Linux only.
#[cfg(unix)]
fn process_facts() -> String {
    let mut text = format!(" parent {}", std::os::unix::process::parent_id());
    if let Ok(adj) = fs::read_to_string("/proc/self/oom_score_adj") {
        text.push_str(&format!(" oom_score_adj {}", adj.trim()));
    }
    text
}

#[cfg(not(unix))]
fn process_facts() -> String {
    String::new()
}

/// The exit line for the end of the read loop.
pub(super) fn ended(room: &Path, read: &anyhow::Result<()>) {
    match read {
        Ok(()) => line(room, "exit: stdin closed (the client ended the connection)"),
        Err(error) => line(room, &format!("exit: reading stdin failed: {error:#}")),
    }
}

/// Whether the newest leader server was killed by a signal (see [`killed_in`]). A missing,
/// empty or unreadable log is `false`.
pub(crate) fn killed(room: &Path) -> bool {
    let Ok(mut file) = fs::File::open(room.join(FILE)) else {
        return false;
    };
    let Ok(len) = file.metadata().map(|meta| meta.len()) else {
        return false;
    };
    let start = len.saturating_sub(TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut bytes = Vec::new();
    if file.take(TAIL_BYTES).read_to_end(&mut bytes).is_err() {
        return false;
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    // A tail that starts inside a line begins with the rest of that line: skip it.
    let text = if start > 0 {
        text.split_once('\n').map_or("", |(_, rest)| rest)
    } else {
        text.as_str()
    };
    let boot = roomia_platform::crash::boot_id();
    killed_in(text, boot.as_deref(), |pid| {
        is_running(Identity { pid, birth: None })
    })
}

/// True when the newest `start` line has no `exit` after it from its pid, and no pid with a
/// `start` and no later `exit` is alive. A process started in another boot than `boot` is not
/// alive, whatever now has its pid. Lines that do not parse are skipped.
fn killed_in(text: &str, boot: Option<&str>, alive: impl Fn(u32) -> bool) -> bool {
    // Each pid with a `start`: whether no `exit` has come after its latest `start`.
    let mut open: HashMap<u32, bool> = HashMap::new();
    // Pids whose latest `start` is from another boot.
    let mut earlier_boot = HashSet::new();
    let mut newest = None;
    for text_line in text.lines() {
        let words: Vec<&str> = text_line.split_whitespace().collect();
        let &[_, "pid", pid, kind, ..] = words.as_slice() else {
            continue;
        };
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        match kind {
            "start" => {
                open.insert(pid, true);
                newest = Some(pid);
                // Lines of earlier versions name no boot.
                let started = words.windows(2).find(|pair| pair[0] == "boot");
                if started
                    .zip(boot)
                    .is_some_and(|(pair, boot)| pair[1] != boot)
                {
                    earlier_boot.insert(pid);
                } else {
                    earlier_boot.remove(&pid);
                }
            }
            "exit:" => {
                if let Some(state) = open.get_mut(&pid) {
                    *state = false;
                }
            }
            _ => {}
        }
    }
    let Some(newest) = newest else {
        return false;
    };
    open.get(&newest) == Some(&true)
        && open
            .iter()
            .all(|(&pid, &open)| !open || earlier_boot.contains(&pid) || !alive(pid))
}

/// The room whose log the panic hook writes to; set once per process by [`log_panics`].
static PANIC_ROOM: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

/// Log every panic in this process to `room`'s log, then run the previous hook. A panic in a
/// request is answered with an error and the server goes on, but the line stays as evidence.
pub(super) fn log_panics(room: &Path) {
    let mut slot = PANIC_ROOM.lock().unwrap_or_else(PoisonError::into_inner);
    let first = slot.is_none();
    *slot = Some(room.to_owned());
    if !first {
        return;
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let room = PANIC_ROOM
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(room) = room {
            line(&room, &format!("panic: {info}"));
        }
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_start_and_exit_reasons_and_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path();
        started(room);
        ended(room, &Ok(()));
        ended(room, &Err(anyhow::anyhow!("Input/output error")));
        let text = fs::read_to_string(room.join(FILE)).unwrap();
        let lines: Vec<_> = text.lines().collect();
        let pid = format!(" pid {} ", std::process::id());
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines.iter().all(|line| line.contains(&pid)), "{text}");
        assert!(lines[0].contains(" start"), "{text}");
        assert!(lines[1].ends_with("exit: stdin closed (the client ended the connection)"));
        assert!(lines[2].ends_with("exit: reading stdin failed: Input/output error"));

        fs::write(room.join(FILE), vec![b'x'; MAX_BYTES as usize + 1]).unwrap();
        line(room, "two\nlines");
        let text = fs::read_to_string(room.join(FILE)).unwrap();
        assert!(text.ends_with("two | lines\n") && text.lines().count() == 1);
        assert!(room.join(format!("{FILE}.old")).exists());
    }

    #[test]
    fn an_unwritable_room_is_ignored() {
        line(Path::new("/nonexistent/roomia-room"), "start");
    }

    #[test]
    fn a_killed_server_is_seen_once_its_process_is_gone() {
        let log = "2026-12-19T14:07:53Z pid 10 start parent 9 oom_score_adj 200\n";
        assert!(killed_in(log, None, |_| false));
        assert!(!killed_in(log, None, |pid| pid == 10));
    }

    #[test]
    fn a_server_from_another_boot_is_dead_even_if_its_pid_is_in_use() {
        let log = "2026-12-19T14:07:53Z pid 10 start parent 9 oom_score_adj 200 boot aaaa\n";
        assert!(killed_in(log, Some("bbbb"), |_| true));
        assert!(!killed_in(log, Some("aaaa"), |_| true));
        // An older server from another boot does not count as live beside a newer killed one.
        let two = concat!(
            "2026-12-19T14:07:53Z pid 10 start parent 9 boot aaaa\n",
            "2026-12-19T15:07:53Z pid 20 start parent 9 boot bbbb\n",
        );
        assert!(killed_in(two, Some("bbbb"), |pid| pid == 10));
    }

    #[test]
    fn a_clean_exit_is_not_a_kill() {
        let log = concat!(
            "2026-12-19T14:07:53Z pid 10 start parent 9 oom_score_adj 200\n",
            "2026-12-19T14:07:55Z pid 10 exit: stdin closed (the client ended the connection)\n",
        );
        assert!(!killed_in(log, None, |_| false));
    }

    #[test]
    fn an_older_kill_with_a_newer_server_is_not_a_kill() {
        let log = concat!(
            "2026-12-19T14:07:53Z pid 10 start parent 9 oom_score_adj 200\n",
            "2026-12-19T14:08:53Z pid 20 start parent 9 oom_score_adj 200\n",
        );
        assert!(
            !killed_in(log, None, |pid| pid == 20),
            "a live newer server"
        );
        let exited = concat!(
            "2026-12-19T14:07:53Z pid 10 start parent 9 oom_score_adj 200\n",
            "2026-12-19T14:08:53Z pid 20 start parent 9 oom_score_adj 200\n",
            "2026-12-19T14:09:53Z pid 20 exit: stdin closed (the client ended the connection)\n",
        );
        assert!(!killed_in(exited, None, |_| false), "a newer clean exit");
    }

    #[test]
    fn a_live_server_is_not_a_kill() {
        let log = "2026-12-19T14:07:53Z pid 20 start parent 9 oom_score_adj 200\n";
        assert!(!killed_in(log, None, |pid| pid == 20));
    }

    #[test]
    fn an_empty_log_is_not_a_kill() {
        assert!(!killed_in("", None, |_| false));
        assert!(!killed(Path::new("/nonexistent/roomia-room")));
    }

    #[test]
    fn unparsable_lines_are_skipped() {
        let log = "garbage\n2026-12-19T14:07:53Z pid x start\npanic: pid 1 panicked\n\
                   2026-12-19T14:07:53Z pid 10 start parent 9 oom_score_adj 200\n";
        assert!(killed_in(log, None, |_| false));
    }
}

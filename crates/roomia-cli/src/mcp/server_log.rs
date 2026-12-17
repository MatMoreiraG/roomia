//! `mcp.log` in the room: when each leader MCP server started and why it ended (issue 245).
//! A `start` line with no `exit` line after it means the process was killed by a signal it
//! cannot catch, such as the kernel's OOM killer (SIGKILL); `journalctl -k` then names the killer.
//! Logging never fails the server: an unwritable room just leaves no line.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    sync::{Mutex, PoisonError},
};

use chrono::{SecondsFormat, Utc};

pub(super) const FILE: &str = "mcp.log";
/// Past this size the log moves to `mcp.log.old`, which keeps one previous log.
const MAX_BYTES: u64 = 256 * 1024;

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
    line(room, &format!("start{}", process_facts()));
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
}

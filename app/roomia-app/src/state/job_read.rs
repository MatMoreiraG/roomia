//! The Jobs tab's reads and its one command. Like `read`, each is a plain blocking function the
//! views run on background threads. Reads go through core's read-only job history: no lock, no
//! writes, no child processes. Cancelling runs the `roomia` binary and never edits job files.

use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use chrono::Utc;
use roomia_core::{adapter::capture, registry::RoomPaths, room::Room, view};

use super::jobs::{JobDetail, JobRow, Stage};

mod chat_tail;
#[allow(unused_imports)]
pub use chat_tail::{ChatTail, ReadOutcome, retain_items};

fn open(path: &Path) -> Result<Room, String> {
    super::read::open_room(path, &RoomPaths::read())
}

/// Every job of the room, newest first.
pub fn history(path: &Path) -> Result<Vec<JobRow>, String> {
    let room = open(path)?;
    let jobs = view::job_history(&room, Utc::now()).map_err(|error| format!("{error:#}"))?;
    Ok(jobs
        .iter()
        .map(|job| JobRow {
            stage: stage(&room, job),
            ..JobRow::from_view(job)
        })
        .collect())
}

fn stage(room: &Room, job: &view::JobView) -> Option<Stage> {
    let record = view::job_file(room, &job.id, "json").ok()?;
    Stage::of(job.status, &std::fs::read(record).ok()?)
}

/// One job's record, its final reply when there is one, and its raw log's path. At most
/// `reply_bytes` of the reply are read (`jobs.reply_preview_kib`); a longer one says where the rest
/// is.
pub fn detail(path: &Path, id: &str, reply_bytes: u64) -> Result<JobDetail, String> {
    let room = open(path)?;
    let job = view::job_view(&room, id, Utc::now()).map_err(|error| format!("{error:#}"))?;
    let file = |extension| view::job_file(&room, id, extension).map_err(|error| error.to_string());
    let (reply, reply_cut) = match read_capped(&file("md")?, reply_bytes) {
        Some((text, cut)) => (Some(text), cut),
        None => (None, false),
    };
    let log = Some(file("log")?).filter(|log| log.is_file());
    Ok(JobDetail {
        job,
        reply,
        reply_cut,
        log,
    })
}

/// Up to `limit` bytes of a text file and whether there was more; `None` when it cannot be read.
fn read_capped(path: &Path, limit: u64) -> Option<(String, bool)> {
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    let cut = bytes.len() as u64 > limit;
    bytes.truncate(limit as usize);
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if cut && text.ends_with('\u{fffd}') {
        // The limit split a character.
        text.pop();
    }
    Some((text, cut))
}

/// The two job commands the app runs: `roomia job cancel` and `roomia job dismiss`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobCommand {
    /// Stop a running, waiting or queued job.
    Cancel,
    /// Free the chair a finished job still shows in. The result stays unread for the leader.
    Dismiss,
}

impl JobCommand {
    fn verb(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::Dismiss => "dismiss",
        }
    }
}

fn job_command(binary: &Path, room: &Path, command: JobCommand, id: &str) -> Command {
    let mut child = Command::new(binary);
    child
        .arg("--room")
        .arg(room)
        .args(["job", command.verb(), id]);
    child
}

/// `roomia --room ROOM job cancel ID`. Blocks until the child exits or `timeout`
/// (`jobs.cancel_timeout_s`) runs out.
pub fn cancel(
    binary: Result<PathBuf, String>,
    room: &Path,
    id: &str,
    timeout: Duration,
) -> Result<(), String> {
    run(binary, room, JobCommand::Cancel, id, timeout)
}

/// `roomia --room ROOM job cancel|dismiss ID`. Blocks until the child exits or `timeout` runs
/// out.
pub fn run(
    binary: Result<PathBuf, String>,
    room: &Path,
    command: JobCommand,
    id: &str,
    timeout: Duration,
) -> Result<(), String> {
    let binary = binary.map_err(|error| format!("No roomia binary\n{error}"))?;
    let binary = std::path::absolute(binary).map_err(|error| error.to_string())?;
    let output = capture(job_command(&binary, room, command, id), timeout)
        .map_err(|error| format!("{error:#}"))?;
    output
        .ensure_success("roomia")
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, fs};

    use super::*;

    #[test]
    fn cancel_passes_room_and_id_as_separate_arguments() {
        let binary = Path::new("/opt/roomia app/roomia");
        let room = Path::new("/work/room $(foo)");
        let command = job_command(binary, room, JobCommand::Cancel, "ab12c");
        assert_eq!(command.get_program(), binary.as_os_str());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["--room", room.to_str().unwrap(), "job", "cancel", "ab12c"].map(OsStr::new),
        );
    }

    #[test]
    fn dismiss_passes_room_and_id_as_separate_arguments() {
        let binary = Path::new("/opt/roomia app/roomia");
        let room = Path::new("/work/room; rm -rf x");
        let command = job_command(binary, room, JobCommand::Dismiss, "ab12c");
        assert_eq!(command.get_program(), binary.as_os_str());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["--room", room.to_str().unwrap(), "job", "dismiss", "ab12c"].map(OsStr::new),
        );
    }

    #[test]
    fn reads_history_and_a_detail_with_its_reply_and_log() {
        let dir = tempfile::tempdir().unwrap();
        // The room is read by its real path (`/private/var` on macOS).
        let project = roomia_platform::fs::canonicalize(dir.path())
            .unwrap()
            .join("project");
        let room = project.join(".roomia");
        let jobs = room.join("jobs");
        fs::create_dir_all(&jobs).unwrap();
        fs::write(room.join("sessions.json"), "{}").unwrap();
        fs::write(
            room.join("room.toml"),
            format!("workspace = {project:?}\n[room]\nchairs = 1\n"),
        )
        .unwrap();
        for (id, started) in [
            ("old", "2026-12-01T10:00:00Z"),
            ("new", "2026-12-02T10:00:00Z"),
        ] {
            fs::write(
                jobs.join(format!("{id}.json")),
                format!(
                    r#"{{"id":"{id}","status":"done","agent":"codex","model":null,
                       "effort":null,"task":"Title {id}\nbody","started":"{started}",
                       "finished":"{started}","pid":0,"session":null,"error":null}}"#
                ),
            )
            .unwrap();
        }
        assert_eq!(history(&room).unwrap()[0].stage, None);
        let new_record = jobs.join("new.json");
        let merged = fs::read_to_string(&new_record).unwrap().replacen(
            '{',
            r#"{"merge":{"state":"accepted"},"#,
            1,
        );
        fs::write(new_record, merged).unwrap();
        assert_eq!(history(&room).unwrap()[0].stage, Some(Stage::Landed));
        fs::write(jobs.join("old.md"), "Reply text").unwrap();
        fs::write(jobs.join("old.log"), "{}").unwrap();

        let rows = history(&room).unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row.title.as_str())
                .collect::<Vec<_>>(),
            ["Title new", "Title old"]
        );
        let old = detail(&room, "old", 256 * 1024).unwrap();
        assert_eq!(old.job.full_task, "Title old\nbody");
        assert_eq!(old.reply.as_deref(), Some("Reply text"));
        assert!(!old.reply_cut);
        assert_eq!(old.log, Some(jobs.join("old.log")));
        let new = detail(&room, "new", 256 * 1024).unwrap();
        assert_eq!((new.reply, new.log), (None, None));
        assert!(detail(&room, "../old", 256 * 1024).is_err());
        assert!(history(&dir.path().join("gone")).is_err());
    }

    #[test]
    fn long_replies_are_cut_on_a_character_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reply.md");
        fs::write(&path, "abé").unwrap();
        assert_eq!(read_capped(&path, 3), Some(("ab".into(), true)));
        assert_eq!(read_capped(&path, 4), Some(("abé".into(), false)));
        assert_eq!(read_capped(&dir.path().join("none"), 4), None);
    }
}

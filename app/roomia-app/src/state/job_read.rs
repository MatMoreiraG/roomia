//! The Jobs tab's reads and its one command. Like `read`, each is a plain blocking function the
//! views run on background threads. Reads go through core's read-only job history: no lock, no
//! writes, no child processes. Cancelling runs the `roomia` binary and never edits job files.

use std::{
    collections::HashMap,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use chrono::Utc;
use roomia_core::{
    adapter::capture,
    room::Room,
    view::{self, JobView},
};

use super::{
    jobs::{History, JobDetail, JobRow},
    plans::{JobFacts, PlanSummary},
};

fn open(path: &Path) -> Result<Room, String> {
    if !path.exists() {
        return Err(format!(
            "The room folder {} no longer exists.",
            path.display()
        ));
    }
    Room::open(path).map_err(|error| format!("{error:#}"))
}

/// Every job of the room, newest first.
pub fn history(path: &Path) -> Result<Vec<JobRow>, String> {
    let room = open(path)?;
    let jobs = view::job_history(&room, Utc::now()).map_err(|error| format!("{error:#}"))?;
    Ok(jobs.iter().map(JobRow::from_view).collect())
}

/// The Jobs tab's read: every job, newest first, and the saved plans with their tasks' states
/// taken from the same jobs. A plans folder that cannot be read leaves the list ungrouped.
pub fn history_with_plans(path: &Path) -> Result<History, String> {
    let room = open(path)?;
    let jobs = view::job_history(&room, Utc::now()).map_err(|error| format!("{error:#}"))?;
    let by_id: HashMap<&str, &JobView> = jobs.iter().map(|job| (job.id.as_str(), job)).collect();
    let job = |id: &str| by_id.get(id).copied().map(JobFacts::of);
    let plans = view::saved_plans(&room)
        .unwrap_or_default()
        .iter()
        .map(|plan| PlanSummary::build(plan, job))
        .collect();
    Ok(History {
        rows: jobs.iter().map(JobRow::from_view).collect(),
        plans,
    })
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

fn cancel_command(binary: &Path, room: &Path, id: &str) -> Command {
    let mut command = Command::new(binary);
    command.arg("--room").arg(room).args(["job", "cancel", id]);
    command
}

/// `roomia --room ROOM job cancel ID`. Blocks until the child exits or `timeout`
/// (`jobs.cancel_timeout_s`) runs out.
pub fn cancel(
    binary: Result<PathBuf, String>,
    room: &Path,
    id: &str,
    timeout: Duration,
) -> Result<(), String> {
    let binary = binary.map_err(|error| format!("No roomia binary\n{error}"))?;
    let binary = std::path::absolute(binary).map_err(|error| error.to_string())?;
    let output = capture(cancel_command(&binary, room, id), timeout)
        .map_err(|error| format!("{error:#}"))?;
    output
        .ensure_success("roomia")
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, fs};

    use super::*;
    use crate::state::{jobs::group, plans::tests as plan_tests};

    #[test]
    fn cancel_passes_room_and_id_as_separate_arguments() {
        let binary = Path::new("/opt/roomia app/roomia");
        let room = Path::new("/work/room $(foo)");
        let command = cancel_command(binary, room, "ab12c");
        assert_eq!(command.get_program(), binary.as_os_str());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["--room", room.to_str().unwrap(), "job", "cancel", "ab12c"].map(OsStr::new),
        );
    }

    #[test]
    fn reads_history_and_a_detail_with_its_reply_and_log() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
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

        let read = history_with_plans(&room).unwrap();
        assert!(read.plans.is_empty());
        let mut plan = plan_tests::plan("p1", vec![plan_tests::task(1, Some("old"))]);
        plan.tasks.push(plan_tests::task(2, None));
        plan.save(&room).unwrap();
        let read = history_with_plans(&room).unwrap();
        assert_eq!(read.rows.len(), 2);
        assert_eq!(read.plans.len(), 1);
        assert_eq!(read.plans[0].progress(), "1/2");
        assert_eq!(group(&read.rows, &read.plans).len(), 4);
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

use roomia_platform::fs::FileLock as _;
use std::{
    fs::{self, File, TryLockError},
    io,
    path::Path,
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    leaders::new_run_id,
    room::{Room, atomic_write},
    state::UnlockOnDrop,
};

const REQUEST: &str = "leader-switch.json";
const READY: &str = "leader-switch-ready.json";
const CHANNEL: &str = "claude-channel";

pub const HANDOFF_INSTRUCTION: &str = "Before the handoff: read every \
    finished job result you have not read and dismiss each finished job (job_dismiss). \
    Then write the handoff to .roomia/deliverables/handoff-leader.md following the template in leader.md 'Handoff without private memory', \
    and call handoff_done. Do not start new jobs.";

pub fn handoff_instruction(to: &str) -> String {
    format!("Leader switch requested: {to} will take over. {HANDOFF_INSTRUCTION}")
}

/// Hold a shared lock for the lifetime of the app leader's initialized channel.
pub fn hold_channel(status_record: &Path) -> io::Result<File> {
    let file = File::options()
        .create(true)
        .read(true)
        .append(true)
        .open(status_record.with_file_name(CHANNEL))?;
    file.lock_file_shared()?;
    Ok(file)
}

pub fn channel_active(status_record: &Path) -> bool {
    File::open(status_record.with_file_name(CHANNEL))
        .is_ok_and(|file| matches!(file.try_lock_file(), Err(TryLockError::WouldBlock)))
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Request {
    pub id: String,
    pub to: String,
    pub requested_at: DateTime<Utc>,
}

#[derive(Deserialize, Serialize)]
struct Ready {
    id: String,
    ready_at: DateTime<Utc>,
}

/// Ask the leader to prepare a handoff for the given account.
pub fn request(room: &Room, to: &str) -> Result<String> {
    let _lock = lock(room)?;
    let request = Request {
        id: new_run_id(),
        to: to.to_owned(),
        requested_at: Utc::now(),
    };
    remove_if_present(&room.path().join(READY))?;
    atomic_write(&room.path().join(REQUEST), &serde_json::to_vec(&request)?)?;
    Ok(request.id)
}

pub fn pending(room: &Room) -> Option<Request> {
    let data = fs::read(room.path().join(REQUEST)).ok()?;
    serde_json::from_slice(&data).ok()
}

pub fn mark_ready(room: &Room) -> Result<()> {
    let _lock = lock(room)?;
    let request = pending(room).context("No pending leader switch request")?;
    let ready = Ready {
        id: request.id,
        ready_at: Utc::now(),
    };
    atomic_write(&room.path().join(READY), &serde_json::to_vec(&ready)?)
}

pub fn ready(room: &Room, id: &str) -> bool {
    fs::read(room.path().join(READY))
        .ok()
        .and_then(|data| serde_json::from_slice::<Ready>(&data).ok())
        .is_some_and(|ready| ready.id == id)
}

pub fn cancel(room: &Room) -> Result<()> {
    cancel_matching(room, None)
}

/// Clear this request if it is still current, leaving any replacement intact.
pub fn cancel_if_current(room: &Room, id: &str) -> Result<()> {
    cancel_matching(room, Some(id))
}

fn cancel_matching(room: &Room, id: Option<&str>) -> Result<()> {
    let _lock = lock(room)?;
    if id.is_some_and(|id| pending(room).is_none_or(|request| request.id != id)) {
        return Ok(());
    }
    remove_if_present(&room.path().join(READY))?;
    remove_if_present(&room.path().join(REQUEST))
}

fn lock(room: &Room) -> Result<UnlockOnDrop> {
    let directory = roomia_platform::fs::open_dir_lock(room.path())?;
    directory.lock_file()?;
    Ok(UnlockOnDrop(directory))
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_replaces_the_previous_request_and_clears_readiness() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        let first = request(&room, "account-one")?;
        mark_ready(&room)?;
        let second = request(&room, "account-two")?;
        assert_ne!(first, second);
        let pending = pending(&room).context("missing replacement request")?;
        assert_eq!(pending.id, second);
        assert_eq!(pending.to, "account-two");
        assert!(!room.path().join(READY).exists());
        assert!(!ready(&room, &first));
        assert!(!ready(&room, &second));
        Ok(())
    }

    #[test]
    fn pending_reads_the_request_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        assert!(pending(&room).is_none());
        fs::write(
            room.path().join(REQUEST),
            br#"{"id":"run","to":"account","requested_at":"2026-01-01T00:00:00Z"}"#,
        )?;
        let request = pending(&room).context("missing request")?;
        assert_eq!(request.id, "run");
        assert_eq!(request.to, "account");
        assert_eq!(
            request.requested_at.to_rfc3339(),
            "2026-01-01T00:00:00+00:00"
        );
        Ok(())
    }

    #[test]
    fn mark_ready_requires_a_request_and_records_its_id() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        let error = mark_ready(&room).unwrap_err();
        assert_eq!(error.to_string(), "No pending leader switch request");
        assert!(!room.path().join(READY).exists());
        let id = request(&room, "account")?;
        mark_ready(&room)?;
        let marker: Ready = serde_json::from_slice(&fs::read(room.path().join(READY))?)?;
        assert_eq!(marker.id, id);
        assert!(ready(&room, &id));
        Ok(())
    }

    #[test]
    fn ready_ignores_a_marker_for_a_different_id() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        let id = request(&room, "account")?;
        fs::write(
            room.path().join(READY),
            br#"{"id":"other","ready_at":"2026-01-01T00:00:00Z"}"#,
        )?;
        assert!(!ready(&room, &id));
        Ok(())
    }

    #[test]
    fn cancel_removes_both_files_and_can_be_repeated() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        let id = request(&room, "account")?;
        mark_ready(&room)?;
        cancel(&room)?;
        assert!(pending(&room).is_none());
        assert!(!ready(&room, &id));
        assert!(!room.path().join(REQUEST).exists());
        assert!(!room.path().join(READY).exists());
        cancel(&room)
    }

    #[test]
    fn cancel_if_current_keeps_a_replacement_request() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        let first = request(&room, "account-one")?;
        let second = request(&room, "account-two")?;
        mark_ready(&room)?;
        cancel_if_current(&room, &first)?;
        assert!(ready(&room, &second));
        assert_eq!(pending(&room).context("missing request")?.id, second);
        cancel_if_current(&room, &second)?;
        assert!(!ready(&room, &second));
        assert!(pending(&room).is_none());
        Ok(())
    }
}

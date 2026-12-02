//! Rooms with live or recent jobs, so the status line of one room can show the jobs of the others
//! without scanning the disk. Each room has one small file under
//! `$XDG_STATE_HOME/roomia/rooms/` (default `~/.local/state/roomia/rooms/`). The file holds the
//! room path, the time of its last job event and the processes of its running and queued jobs.
//! Job saves write it, and only when it changes. The status line reads it on every refresh.

use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    jobs::{JobSummary, Status, same_process},
    state,
};

/// Larger files are not entries written here.
const MAX_ENTRY_BYTES: u64 = 64 * 1024;

#[derive(Serialize, Deserialize, Default, PartialEq, Debug)]
struct Entry {
    room: PathBuf,
    updated: Option<DateTime<Utc>>,
    #[serde(default)]
    jobs: BTreeMap<String, Process>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Process {
    pub(crate) pid: u32,
    pub(crate) birth: Option<u64>,
}

impl Process {
    fn alive(self) -> bool {
        self.pid != 0 && same_process(self.pid, self.birth)
    }
}

/// One job event: its id, its process while it is running or queued, and its finish time.
pub(crate) struct Event<'a> {
    pub(crate) id: &'a str,
    pub(crate) process: Option<Process>,
    pub(crate) finished: Option<DateTime<Utc>>,
}

impl<'a> Event<'a> {
    pub(crate) fn new(
        id: &'a str,
        status: Status,
        pid: u32,
        birth: Option<u64>,
        finished: Option<DateTime<Utc>>,
    ) -> Self {
        let process = (matches!(status, Status::Running | Status::Queued) && pid != 0)
            .then_some(Process { pid, birth });
        Self {
            id,
            process,
            finished,
        }
    }

    fn changes(&self, entry: &Entry) -> bool {
        match self.process {
            Some(process) => entry.jobs.get(self.id) != Some(&process),
            None => {
                entry.jobs.contains_key(self.id)
                    || self
                        .finished
                        .is_some_and(|finished| entry.updated.is_none_or(|seen| seen < finished))
            }
        }
    }
}

fn directory() -> Result<PathBuf> {
    Ok(state::base_path()?.join("rooms"))
}

fn entry_path(dir: &Path, room: &Path) -> PathBuf {
    dir.join(format!("{}.json", &state::path_digest(room)[..32]))
}

fn read_entry(path: &Path) -> Option<Entry> {
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_ENTRY_BYTES).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Records job events of `room`. Reads the entry and writes it only when something changed.
pub(crate) fn record(room: &Path, events: &[Event], now: DateTime<Utc>) -> Result<()> {
    let dir = directory()?;
    let path = entry_path(&dir, room);
    let changed = |entry: &Entry| entry.room != room || events.iter().any(|e| e.changes(entry));
    if read_entry(&path).is_some_and(|entry| !changed(&entry)) {
        return Ok(());
    }
    state::edit_json(&path, |entry: &mut Entry| {
        if !changed(entry) {
            return Ok(());
        }
        entry.room = room.to_owned();
        let mut updated = entry.updated.unwrap_or(now).max(now);
        for event in events {
            match event.process {
                Some(process) => {
                    entry.jobs.insert(event.id.to_owned(), process);
                }
                None => {
                    entry.jobs.remove(event.id);
                }
            }
            if let Some(finished) = event.finished {
                updated = updated.max(finished);
            }
        }
        entry.jobs.retain(|_, process| process.alive());
        entry.updated = Some(updated);
        Ok(())
    })
}

/// Registers the running and queued jobs a reader of `room` found alive, for jobs started before
/// the registry existed. Writes nothing when the entry already lists them.
pub fn register_pending(room: &Path, jobs: &[JobSummary], now: DateTime<Utc>) {
    let events = jobs
        .iter()
        .filter(|job| matches!(job.status, Status::Running | Status::Queued))
        .filter_map(|job| {
            let pid = job.pid?;
            Some(Event::new(&job.id, job.status, pid, job.birth, None))
        })
        .filter(|event| event.process.is_some())
        .collect::<Vec<_>>();
    if !events.is_empty() {
        let _ = record(room, &events, now);
    }
}

/// Rooms other than `own` that still exist and have a live job or a job event within `recent` of
/// that room (rooms differ, as one in leader mode keeps finished jobs longer).
/// Entries of removed rooms, dead processes and old events are ignored.
pub fn other_rooms(
    own: &Path,
    now: DateTime<Utc>,
    recent: impl Fn(&Path) -> TimeDelta,
) -> Vec<PathBuf> {
    let Ok(dir) = directory() else {
        return Vec::new();
    };
    other_rooms_in(&dir, own, now, recent)
}

fn other_rooms_in(
    dir: &Path,
    own: &Path,
    now: DateTime<Utc>,
    recent: impl Fn(&Path) -> TimeDelta,
) -> Vec<PathBuf> {
    let own = own.canonicalize().unwrap_or_else(|_| own.to_owned());
    let mut rooms = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|file| file.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|file| read_entry(&file.path()))
        .filter(|entry| {
            entry.room.is_absolute()
                && entry.room != own
                && (entry
                    .updated
                    .is_some_and(|updated| now - updated <= recent(&entry.room))
                    || entry.jobs.values().any(|process| process.alive()))
                && entry.room.join("jobs").is_dir()
        })
        .map(|entry| entry.room)
        .collect::<Vec<_>>();
    rooms.sort();
    rooms.dedup();
    rooms
}

#[cfg(test)]
mod tests {
    use std::process;

    use super::*;
    use crate::jobs::process_birth;

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp_secs(1_800_000_000).unwrap()
    }

    fn room(dir: &Path, name: &str) -> Result<PathBuf> {
        let room = dir.join(name).join(".roomia");
        fs::create_dir_all(room.join("jobs"))?;
        Ok(room.canonicalize()?)
    }

    fn me() -> Process {
        Process {
            pid: process::id(),
            birth: process_birth(process::id()),
        }
    }

    #[test]
    fn writes_on_start_and_finish_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let chat = room(dir.path(), "chat")?;
        let path = entry_path(&directory()?, &chat);
        let start = Event::new("abcde", Status::Running, me().pid, me().birth, None);
        record(&chat, &[start], now())?;
        let entry = read_entry(&path).unwrap();
        assert_eq!(entry.room, chat);
        assert_eq!(entry.jobs["abcde"], me());
        let written = fs::metadata(&path)?.modified()?;
        std::thread::sleep(std::time::Duration::from_millis(20));
        let again = Event::new("abcde", Status::Running, me().pid, me().birth, None);
        record(&chat, &[again], now() + TimeDelta::seconds(5))?;
        assert_eq!(fs::metadata(&path)?.modified()?, written);
        let finished = now() + TimeDelta::seconds(9);
        let end = Event::new("abcde", Status::Done, me().pid, me().birth, Some(finished));
        record(&chat, &[end], finished)?;
        let entry = read_entry(&path).unwrap();
        assert!(entry.jobs.is_empty());
        assert_eq!(entry.updated, Some(finished));
        // A later save of the finished job (its result read, say) leaves the entry alone.
        let seen = Event::new("abcde", Status::Done, 0, None, Some(finished));
        assert!(!seen.changes(&entry));
        Ok(())
    }

    #[test]
    fn lists_live_and_recent_rooms_but_not_stale_gone_or_own_ones() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let registry = dir.path().join("rooms");
        fs::create_dir(&registry)?;
        let own = room(dir.path(), "own")?;
        let live = room(dir.path(), "live")?;
        let recent = room(dir.path(), "recent")?;
        let stale = room(dir.path(), "stale")?;
        let dead = room(dir.path(), "dead")?;
        let gone = room(dir.path(), "gone")?;
        let old = now() - TimeDelta::hours(5);
        let dead_process = Process {
            pid: u32::MAX - 1,
            birth: None,
        };
        for (room, updated, jobs) in [
            (&own, now(), vec![me()]),
            (&live, old, vec![me()]),
            (&recent, now() - TimeDelta::minutes(3), vec![]),
            (&stale, old, vec![]),
            (&dead, old, vec![dead_process]),
            (&gone, now(), vec![me()]),
        ] {
            let entry = Entry {
                room: room.clone(),
                updated: Some(updated),
                jobs: jobs
                    .into_iter()
                    .enumerate()
                    .map(|(n, process)| (format!("job{n}"), process))
                    .collect(),
            };
            fs::write(entry_path(&registry, room), serde_json::to_vec(&entry)?)?;
        }
        fs::remove_dir_all(gone.parent().unwrap())?;
        fs::write(registry.join("broken.json"), "{")?;
        let found = other_rooms_in(&registry, &own, now(), |_| TimeDelta::minutes(15));
        assert_eq!(found, vec![live.clone(), recent.clone()]);
        // The window can differ per room, as a room in leader mode keeps jobs longer.
        let found = other_rooms_in(&registry, &own, now(), |room| {
            TimeDelta::hours(if room == stale { 6 } else { 0 })
        });
        assert_eq!(found, vec![live, stale]);
        Ok(())
    }

    #[test]
    fn registers_pending_jobs_found_by_a_reader() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let chat = room(dir.path(), "chat")?;
        let other = room(dir.path(), "other")?;
        let job = |id: &str, status: &str, pid: u32| -> Result<JobSummary> {
            Ok(serde_json::from_value(serde_json::json!({
                "id": id, "agent": "codex", "status": status, "started": now(),
                "pid": pid, "birth": process_birth(pid),
            }))?)
        };
        register_pending(&chat, &[job("done1", "done", process::id())?], now());
        assert!(!entry_path(&directory()?, &chat).exists());
        register_pending(&chat, &[job("run01", "running", process::id())?], now());
        let found = other_rooms(&other, now() + TimeDelta::days(1), |_| {
            TimeDelta::minutes(15)
        });
        assert_eq!(found, vec![chat]);
        Ok(())
    }
}

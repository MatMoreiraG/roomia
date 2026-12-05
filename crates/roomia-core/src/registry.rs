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
    jobs::{JobSummary, Jobs, Status, runner_alive},
    state,
};

/// Larger files are not entries written here.
const MAX_ENTRY_BYTES: u64 = 64 * 1024;

#[derive(Serialize, Deserialize, Default, PartialEq, Debug)]
pub(crate) struct Entry {
    pub(crate) room: PathBuf,
    pub(crate) updated: Option<DateTime<Utc>>,
    #[serde(default)]
    pub(crate) jobs: BTreeMap<String, Process>,
    /// Agent of each job that is running (seated), for the user-wide chair caps.
    #[serde(default)]
    pub(crate) seated: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Process {
    pub(crate) pid: u32,
    pub(crate) birth: Option<u64>,
}

impl Process {
    /// Alive as a runner of job `id` in `room`, which also covers a pid this process cannot see.
    pub(crate) fn alive(self, room: &Path, id: &str) -> bool {
        self.pid != 0 && runner_alive(&room.join("jobs"), id, self.pid, self.birth)
    }
}

/// One job event: its id, its process while it is running or queued, and its finish time.
pub(crate) struct Event<'a> {
    pub(crate) id: &'a str,
    pub(crate) process: Option<Process>,
    /// The agent of a job that is running, not merely queued.
    pub(crate) seated: Option<&'a str>,
    pub(crate) finished: Option<DateTime<Utc>>,
}

impl<'a> Event<'a> {
    pub(crate) fn new(
        id: &'a str,
        agent: &'a str,
        status: Status,
        pid: u32,
        birth: Option<u64>,
        finished: Option<DateTime<Utc>>,
    ) -> Self {
        let process = ((status.seated() || status == Status::Queued) && pid != 0)
            .then_some(Process { pid, birth });
        Self {
            id,
            seated: process.and(Some(agent)).filter(|_| status.seated()),
            process,
            finished,
        }
    }

    fn changes(&self, entry: &Entry) -> bool {
        match self.process {
            Some(process) => {
                entry.jobs.get(self.id) != Some(&process)
                    || entry.seated.get(self.id).map(String::as_str) != self.seated
            }
            None => {
                entry.jobs.contains_key(self.id)
                    || entry.seated.contains_key(self.id)
                    || self
                        .finished
                        .is_some_and(|finished| entry.updated.is_none_or(|seen| seen < finished))
            }
        }
    }
}

pub(crate) fn directory() -> Result<PathBuf> {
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

pub(crate) fn entries(dir: &Path) -> impl Iterator<Item = Entry> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| read_entry(&path))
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
                    match event.seated {
                        Some(agent) => entry.seated.insert(event.id.to_owned(), agent.to_owned()),
                        None => entry.seated.remove(event.id),
                    };
                }
                None => {
                    entry.jobs.remove(event.id);
                    entry.seated.remove(event.id);
                }
            }
            if let Some(finished) = event.finished {
                updated = updated.max(finished);
            }
        }
        entry.jobs.retain(|id, process| process.alive(room, id));
        let jobs = &entry.jobs;
        entry.seated.retain(|id, _| jobs.contains_key(id));
        entry.updated = Some(updated);
        Ok(())
    })
}

/// Registers the running and queued jobs a reader of `room` found alive, for jobs started before
/// the registry existed. Writes nothing when the entry already lists them.
pub fn register_pending(room: &Path, jobs: &[JobSummary], now: DateTime<Utc>) {
    Jobs::register_pending(room, jobs, now);
}

/// Jobs of `agent` running in rooms other than `own`, whose process is still alive.
pub(crate) fn seated_elsewhere(own: &Path, agent: &str) -> usize {
    directory().map_or(0, |dir| seated_in(&dir, own, agent))
}

fn seated_in(dir: &Path, own: &Path, agent: &str) -> usize {
    let own = own.canonicalize().unwrap_or_else(|_| own.to_owned());
    entries(dir)
        .filter(|entry| entry.room != own)
        .map(|entry| {
            entry
                .seated
                .iter()
                .filter(|(id, seated)| {
                    seated.as_str() == agent
                        && entry
                            .jobs
                            .get(*id)
                            .is_some_and(|process| process.alive(&entry.room, id))
                        && Jobs::owns_chair(&entry.room, id, agent)
                })
                .count()
        })
        .sum()
}

/// Holds the user-wide chair lock, so two rooms cannot both take the last seat of a capped agent.
/// Take it after the room's own lock, never before.
pub(crate) fn lock_chairs() -> Result<fs::File> {
    let dir = directory()?;
    fs::create_dir_all(&dir)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(".chairs.lock"))?;
    file.lock()?;
    Ok(file)
}

/// Maximum running jobs per agent over all rooms, from `[chairs]` in the user-wide config text.
/// Zero, negative and non-integer values are ignored.
pub fn parse_caps(text: &str) -> BTreeMap<String, usize> {
    let Ok(mut root) = toml::from_str::<toml::Table>(text) else {
        return BTreeMap::new();
    };
    let Some(toml::Value::Table(table)) = root.remove("chairs") else {
        return BTreeMap::new();
    };
    table
        .into_iter()
        .filter_map(|(agent, cap)| {
            let cap = usize::try_from(cap.as_integer()?).ok()?;
            (cap > 0).then_some((agent, cap))
        })
        .collect()
}

/// The caps in `~/.config/roomia/config.toml`; none when the file or section is missing.
pub fn user_caps(home: Option<&Path>) -> BTreeMap<String, usize> {
    home.and_then(|home| fs::read_to_string(home.join(".config/roomia/config.toml")).ok())
        .map(|text| parse_caps(&text))
        .unwrap_or_default()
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
    let mut rooms = entries(dir)
        .filter(|entry| {
            entry.room.is_absolute()
                && entry.room != own
                && (entry
                    .updated
                    .is_some_and(|updated| now - updated <= recent(&entry.room))
                    || entry
                        .jobs
                        .iter()
                        .any(|(id, process)| process.alive(&entry.room, id)))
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

    fn job_record(id: &str, agent: &str, status: &str, process: Process) -> serde_json::Value {
        serde_json::json!({
            "id": id, "agent": agent, "status": status, "started": now(),
            "task": "", "pid": process.pid, "birth": process.birth,
        })
    }

    #[test]
    fn writes_on_start_and_finish_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let chat = room(dir.path(), "chat")?;
        let path = entry_path(&directory()?, &chat);
        let start = Event::new(
            "abcde",
            "codex",
            Status::Running,
            me().pid,
            me().birth,
            None,
        );
        record(&chat, &[start], now())?;
        let entry = read_entry(&path).unwrap();
        assert_eq!(entry.room, chat);
        assert_eq!(entry.jobs["abcde"], me());
        let written = fs::metadata(&path)?.modified()?;
        std::thread::sleep(std::time::Duration::from_millis(20));
        let again = Event::new(
            "abcde",
            "codex",
            Status::Running,
            me().pid,
            me().birth,
            None,
        );
        record(&chat, &[again], now() + TimeDelta::seconds(5))?;
        assert_eq!(fs::metadata(&path)?.modified()?, written);
        let finished = now() + TimeDelta::seconds(9);
        let end = Event::new(
            "abcde",
            "codex",
            Status::Done,
            me().pid,
            me().birth,
            Some(finished),
        );
        record(&chat, &[end], finished)?;
        let entry = read_entry(&path).unwrap();
        assert!(entry.jobs.is_empty());
        assert_eq!(entry.updated, Some(finished));
        // A later save of the finished job (its result read, say) leaves the entry alone.
        let seen = Event::new("abcde", "codex", Status::Done, 0, None, Some(finished));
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
                seated: BTreeMap::new(),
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
        let job = |id: &str, status: &str| -> Result<JobSummary> {
            let record = job_record(id, "codex", status, me());
            fs::write(
                chat.join("jobs").join(format!("{id}.json")),
                record.to_string(),
            )?;
            Ok(serde_json::from_value(record)?)
        };
        register_pending(&chat, &[job("done1", "done")?], now());
        assert!(!entry_path(&directory()?, &chat).exists());
        register_pending(&chat, &[job("run01", "running")?], now());
        let found = other_rooms(&other, now() + TimeDelta::days(1), |_| {
            TimeDelta::minutes(15)
        });
        assert_eq!(found, vec![chat]);
        Ok(())
    }

    #[test]
    fn counts_seated_jobs_of_other_rooms_and_ignores_dead_pids_and_queued_jobs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let registry = dir.path().join("rooms");
        fs::create_dir(&registry)?;
        let own = room(dir.path(), "own")?;
        let other = room(dir.path(), "other")?;
        let dead = Process {
            pid: u32::MAX - 1,
            birth: None,
        };
        let entry = |room: &PathBuf, jobs: Vec<(&str, Process, Option<&str>)>| Entry {
            room: room.clone(),
            updated: Some(now()),
            jobs: jobs.iter().map(|(id, p, _)| (id.to_string(), *p)).collect(),
            seated: jobs
                .iter()
                .filter_map(|(id, _, agent)| Some((id.to_string(), (*agent)?.to_string())))
                .collect(),
        };
        fs::write(
            entry_path(&registry, &own),
            serde_json::to_vec(&entry(&own, vec![("mine", me(), Some("codex"))]))?,
        )?;
        fs::write(
            entry_path(&registry, &other),
            serde_json::to_vec(&entry(
                &other,
                vec![
                    ("live", me(), Some("codex")),
                    ("gone", dead, Some("codex")),
                    ("wait", me(), None),
                    ("local", me(), Some("local")),
                    ("finished", me(), Some("codex")),
                ],
            ))?,
        )?;
        for (room, id, agent, status, process) in [
            (&own, "mine", "codex", "running", me()),
            (&other, "live", "codex", "running", me()),
            (&other, "gone", "codex", "running", dead),
            (&other, "wait", "codex", "queued", me()),
            (&other, "local", "local", "running", me()),
            (&other, "finished", "codex", "done", me()),
        ] {
            fs::write(
                room.join("jobs").join(format!("{id}.json")),
                job_record(id, agent, status, process).to_string(),
            )?;
        }
        assert_eq!(seated_in(&registry, &own, "codex"), 1);
        assert_eq!(seated_in(&registry, &own, "local"), 1);
        assert_eq!(seated_in(&registry, &own, "claude"), 0);
        assert_eq!(seated_in(&registry, &other, "codex"), 1);
        Ok(())
    }

    #[test]
    fn a_queued_job_becoming_seated_is_a_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let chat = room(dir.path(), "chat")?;
        let queued = Event::new("abcde", "codex", Status::Queued, me().pid, me().birth, None);
        record(&chat, &[queued], now())?;
        let path = entry_path(&directory()?, &chat);
        assert!(read_entry(&path).unwrap().seated.is_empty());
        let seated = Event::new(
            "abcde",
            "codex",
            Status::Running,
            me().pid,
            me().birth,
            None,
        );
        record(&chat, &[seated], now())?;
        assert_eq!(read_entry(&path).unwrap().seated["abcde"], "codex");
        Ok(())
    }

    #[test]
    fn index_keeps_old_and_missing_rooms_and_counts_live_chairs() -> Result<()> {
        use crate::{
            room::Room,
            view::{RoomEntry, RoomsIndex},
        };

        let root = tempfile::tempdir()?;
        let registry = root.path().join("rooms");
        assert!(
            RoomsIndex::read_in(&registry, &root.path().join("leaders"))?
                .rooms
                .is_empty()
        );
        assert!(!registry.exists());
        fs::create_dir(&registry)?;
        let missing = root.path().join("removed");
        let room = room(root.path(), "active")?;
        Room::init_with_workspace(&room, room.parent())?;
        let old = now() - TimeDelta::days(60);
        let dead = Process {
            pid: u32::MAX - 1,
            birth: None,
        };
        let mut stored = Entry {
            room: room.clone(),
            updated: Some(old),
            ..Entry::default()
        };
        for (id, status, process, seated) in [
            ("active", "running", me(), true),
            ("queued", "queued", me(), false),
            ("dead", "running", dead, true),
            ("moved", "queued", me(), true),
        ] {
            stored.jobs.insert(id.into(), process);
            if seated {
                stored.seated.insert(id.into(), "codex".into());
            }
            fs::write(
                room.join("jobs").join(format!("{id}.json")),
                job_record(id, "codex", status, process).to_string(),
            )?;
        }
        let gone = Entry {
            room: missing.clone(),
            updated: Some(now()),
            ..Entry::default()
        };
        fs::write(entry_path(&registry, &missing), serde_json::to_vec(&gone)?)?;
        fs::write(entry_path(&registry, &room), serde_json::to_vec(&stored)?)?;
        fs::write(registry.join("broken.json"), "{")?;
        assert_eq!(
            RoomsIndex::read_in(&registry, &root.path().join("leaders"))?.rooms,
            [
                RoomEntry {
                    room,
                    exists: true,
                    project: Some("active".into()),
                    last_event: Some(old),
                    live_jobs: 3,
                    chairs_busy: 1,
                    leaders: Vec::new(),
                },
                RoomEntry {
                    room: missing,
                    exists: false,
                    project: None,
                    last_event: Some(now()),
                    live_jobs: 0,
                    chairs_busy: 0,
                    leaders: Vec::new(),
                },
            ]
        );
        assert_eq!(fs::read_dir(registry)?.count(), 3);
        Ok(())
    }

    #[test]
    fn reads_chair_caps_from_the_user_config() {
        let caps = parse_caps(
            "[statusline]\nkeep_prompts = 2\n[chairs]\ncodex = 3\nlocal = 1\nagy = 0\nclaude = \"x\"\nopencode = -1\n",
        );
        assert_eq!(
            caps,
            BTreeMap::from([("codex".to_owned(), 3), ("local".to_owned(), 1)])
        );
        assert!(parse_caps("[statusline]\nicons = \"text\"").is_empty());
        assert!(parse_caps("not toml [").is_empty());
        assert!(user_caps(None).is_empty());
        let dir = tempfile::tempdir().unwrap();
        assert!(user_caps(Some(dir.path())).is_empty());
        fs::create_dir_all(dir.path().join(".config/roomia")).unwrap();
        fs::write(
            dir.path().join(".config/roomia/config.toml"),
            "[chairs]\ncodex = 2\n",
        )
        .unwrap();
        assert_eq!(user_caps(Some(dir.path())).get("codex"), Some(&2));
    }
}

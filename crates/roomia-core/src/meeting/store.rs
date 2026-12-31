//! The meeting files: atomic writes under one lock, and loading that keeps what it can read of a
//! damaged file.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use roomia_i18n::t;
use roomia_platform::fs::FileLock as _;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use super::{Meeting, Setup, Status};
use crate::{
    jobs::Jobs,
    room::{Room, atomic_write, warn_corrupt},
    state::{UnlockOnDrop, digest},
};

pub(super) const DIR: &str = "meetings";

/// The meetings of a room, oldest first.
#[derive(Debug, Default)]
pub struct Listing {
    pub meetings: Vec<Meeting>,
    /// Files no meeting could be read from. They are never written over.
    pub unreadable: Vec<PathBuf>,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

pub(super) fn lock(room: &Path) -> Result<UnlockOnDrop> {
    let dir = room.join(DIR);
    fs::create_dir_all(&dir)?;
    let lock = roomia_platform::fs::open_dir_lock(&dir)?;
    lock.lock_file()?;
    Ok(UnlockOnDrop(lock))
}

impl Meeting {
    /// The file of the meeting with this id, after checking the id.
    pub fn path(room: &Path, id: &str) -> Result<PathBuf> {
        ensure!(valid_id(id), "invalid meeting id {id:?}");
        Ok(room.join(DIR).join(format!("{id}.json")))
    }

    /// Save a new draft in the room.
    pub fn create(room: &Path, title: &str, topic: &str, now: DateTime<Utc>) -> Result<Self> {
        let _lock = lock(room)?;
        let stamp = now.format("%Y%m%d-%H%M%S");
        let mut serial = 0u32;
        let (id, path) = loop {
            let id = format!("{stamp}-{serial}");
            let path = Self::path(room, &id)?;
            if !path.try_exists()? {
                break (id, path);
            }
            serial += 1;
        };
        let meeting = Self::draft(id, title, topic, now);
        atomic_write(&path, &serde_json::to_vec_pretty(&meeting)?)?;
        Ok(meeting)
    }

    pub fn load(room: &Path, id: &str) -> Result<Self> {
        Ok(read(room, id)?.0)
    }

    /// Apply `change` to the saved meeting and save it, one writer at a time. Nothing is written
    /// when `change` fails.
    pub fn update<R>(
        room: &Path,
        id: &str,
        now: DateTime<Utc>,
        change: impl FnOnce(&mut Self) -> Result<R>,
    ) -> Result<(Self, R)> {
        let meeting_lock = lock(room)?;
        let (mut meeting, original) = read(room, id)?;
        let previous = meeting.status;
        let result = change(&mut meeting)?;
        if previous != Status::Running && meeting.status == Status::Running {
            meeting.assign_slot(room, previous)?;
        }
        meeting.updated = now;
        let path = Self::path(room, id)?;
        if !meeting.damage.is_empty() {
            let copy = format!("{id}.damaged-{}.json", &digest(&original)[..12]);
            atomic_write(&path.with_file_name(copy), &original)?;
        }
        atomic_write(&path, &serde_json::to_vec_pretty(&meeting)?)?;
        // Guest edit submission locks jobs before meetings. Release this lock before
        // touching jobs, and only close conversations after the conclusion is durable.
        drop(meeting_lock);
        if previous == Status::Running
            && meeting.status != Status::Running
            && let Err(error) = meeting.release_guests(room)
        {
            eprintln!(
                "roomia: {}: {error:#}",
                t(
                    "meeting.guest_release_failed",
                    "Could not end all guest conversations for meeting {id}"
                )
                .replace("{id}", id)
            );
        }
        Ok((meeting, result))
    }

    fn release_guests(&self, room: &Path) -> Result<()> {
        let ids: BTreeSet<_> = self.guest_jobs().map(|(_, id)| id).collect();
        if ids.is_empty() || !room.join("jobs").try_exists()? {
            return Ok(());
        }
        let jobs = Jobs::new(&Room::open(room)?);
        let mut failures = Vec::new();
        for id in ids {
            if let Err(error) = jobs.end_guest_conversation(id) {
                failures.push(format!("{id}: {error:#}"));
            }
        }
        ensure!(failures.is_empty(), "{}", failures.join(", "));
        Ok(())
    }

    /// Every meeting of the room. A room without meetings lists none.
    pub fn list(room: &Path) -> Result<Listing> {
        let mut listing = Listing::default();
        let entries = match fs::read_dir(room.join(DIR)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(listing),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let name = entry?.file_name();
            let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
                continue;
            };
            // Copies of damaged files have a dot in the stem.
            if !valid_id(id) {
                continue;
            }
            match Self::load(room, id) {
                Ok(meeting) => listing.meetings.push(meeting),
                Err(error) => {
                    let path = Self::path(room, id)?;
                    warn_corrupt(&path, None, &format!("{error:#}"));
                    listing.unreadable.push(path);
                }
            }
        }
        listing
            .meetings
            .sort_by(|a, b| (a.created, &a.id).cmp(&(b.created, &b.id)));
        listing.unreadable.sort();
        Ok(listing)
    }
}

/// The meeting and the bytes it was read from.
fn read(room: &Path, id: &str) -> Result<(Meeting, Vec<u8>)> {
    let path = Meeting::path(room, id)?;
    let bytes = fs::read(&path).with_context(|| format!("no meeting {id} in this room"))?;
    let meeting = parse(id, &bytes).with_context(|| format!("reading {}", path.display()))?;
    Ok((meeting, bytes))
}

/// Read each field on its own, so one bad value does not lose the rest. A bad approval is never
/// read as approved: its whole turn or plan is left out.
fn parse(id: &str, bytes: &[u8]) -> Result<Meeting> {
    let mut object: Map<String, Value> = serde_json::from_slice(bytes)?;
    let mut damage = Vec::new();
    let epoch = DateTime::<Utc>::UNIX_EPOCH;
    let created = field(&mut object, "created", &mut damage).unwrap_or(epoch);
    let mut meeting = Meeting::draft(id.to_owned(), "", "", created);
    meeting.updated = field(&mut object, "updated", &mut damage).unwrap_or(created);
    meeting.title = field(&mut object, "title", &mut damage).unwrap_or_default();
    meeting.topic = field(&mut object, "topic", &mut damage).unwrap_or_default();
    meeting.leader = field(&mut object, "leader", &mut damage).unwrap_or_default();
    meeting.setup = setup(&mut object, &mut damage);
    meeting.round = field(&mut object, "round", &mut damage).unwrap_or_default();
    meeting.replies = field(&mut object, "replies", &mut damage).unwrap_or_default();
    meeting.incomplete = field(&mut object, "incomplete", &mut damage).unwrap_or_default();
    meeting.running_since = field(&mut object, "running_since", &mut damage).unwrap_or_default();
    meeting.ran_seconds = field(&mut object, "ran_seconds", &mut damage).unwrap_or_default();
    meeting.slot = field(&mut object, "slot", &mut damage).unwrap_or_default();
    meeting.events = items(&mut object, "events", &mut damage);
    meeting.event_sequence = field(&mut object, "event_sequence", &mut damage).unwrap_or_default();
    meeting.recover_events(&mut damage);
    meeting.turns = items(&mut object, "turns", &mut damage);
    meeting.edits = items(&mut object, "edits", &mut damage);
    meeting.minutes = field(&mut object, "minutes", &mut damage).unwrap_or_default();
    meeting.plan = field(&mut object, "plan", &mut damage).unwrap_or_default();
    let version = field(&mut object, "plan_version", &mut damage).unwrap_or_default();
    meeting.plan_version = meeting
        .plan
        .as_ref()
        .map_or(version, |plan| plan.version.max(version));
    meeting.status = match field(&mut object, "status", &mut damage) {
        Some(status) => status,
        None => {
            if !damage.iter().any(|note| note.starts_with("status:")) {
                damage.push("status: missing".to_owned());
            }
            // Neither choice runs anything without the person asking again.
            if meeting.round == 0 && meeting.turns.is_empty() {
                Status::Draft
            } else {
                meeting.incomplete = true;
                meeting.running_since = None;
                Status::Concluded
            }
        }
    };
    // A missing field is compatible with older records. An unreadable
    // budget must never turn a running meeting into an unlimited one.
    if meeting.status == Status::Running
        && damage
            .iter()
            .any(|note| {
                ["limits:", "setup:", "replies:"]
                    .iter()
                    .any(|budget| note.starts_with(budget))
            })
    {
        meeting.status = Status::Concluded;
        meeting.incomplete = true;
        meeting.running_since = None;
    }
    meeting.damage = damage;
    Ok(meeting)
}

/// `None` for a missing field, and for an unreadable one, which is noted.
pub(super) fn field<T: DeserializeOwned>(
    object: &mut Map<String, Value>,
    name: &str,
    damage: &mut Vec<String>,
) -> Option<T> {
    match serde_json::from_value(object.remove(name)?) {
        Ok(value) => Some(value),
        Err(error) => {
            damage.push(format!("{name}: {error}"));
            None
        }
    }
}

/// The readable items of a list.
fn items<T: DeserializeOwned>(
    object: &mut Map<String, Value>,
    name: &str,
    damage: &mut Vec<String>,
) -> Vec<T> {
    let values: Vec<Value> = field(object, name, damage).unwrap_or_default();
    values
        .into_iter()
        .enumerate()
        .filter_map(|(index, value)| {
            serde_json::from_value(value)
                .map_err(|error| damage.push(format!("{name}[{index}]: {error}")))
                .ok()
        })
        .collect()
}

fn setup(object: &mut Map<String, Value>, damage: &mut Vec<String>) -> Setup {
    let mut object: Map<String, Value> = field(object, "setup", damage).unwrap_or_default();
    Setup {
        leader_chooses: field(&mut object, "leader_chooses", damage).unwrap_or_default(),
        include_person: field(&mut object, "include_person", damage).unwrap_or_default(),
        guests: items(&mut object, "guests", damage),
        limits: field(&mut object, "limits", damage).unwrap_or_default(),
    }
}

#[test]
fn unreadable_limits_stop_a_running_meeting() -> Result<()> {
    let mut saved =
        serde_json::json!({"status":"running", "round":1, "running_since":Utc::now(), "setup":{}});
    assert_eq!(
        parse("m", &serde_json::to_vec(&saved)?)?.status,
        Status::Running
    );
    saved["setup"]["limits"] = serde_json::json!({"minutes":"bad"});
    let meeting = parse("m", &serde_json::to_vec(&saved)?)?;
    assert_eq!(meeting.status, Status::Concluded);
    assert!(meeting.incomplete && meeting.running_since.is_none());
    assert!(
        meeting
            .damage
            .iter()
            .any(|note| note.starts_with("limits:"))
    );
    Ok(())
}

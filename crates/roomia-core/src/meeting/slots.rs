//! Named Planning rooms. Only running meetings occupy slots.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};

use super::{Meeting, Status, store};
use crate::{
    room::{atomic_write, warn_corrupt},
    state::digest,
};

// A dotted stem keeps this file out of Meeting::list.
const FILE: &str = "rooms.config.json";
const DEFAULTS: [&str; 4] = ["Atlas", "Cedar", "Orbit", "Horizon"];

#[derive(Clone, Debug)]
pub struct Slot {
    pub name: String,
    pub active: Option<Meeting>,
}

#[derive(Clone, Debug, Default)]
pub struct Rooms {
    pub slots: Vec<Slot>,
    /// Running meetings beyond capacity, e.g. from an older installation.
    pub overflow: Vec<Meeting>,
    pub drafts: Vec<Meeting>,
    /// Concluded and archived meetings, most recently updated first.
    pub recent: Vec<Meeting>,
    pub unreadable: Vec<PathBuf>,
    pub damage: Vec<String>,
}

fn valid(names: &[String], name: &str) -> bool {
    !name.is_empty() && name.trim() == name && !names.iter().any(|other| other == name)
}

fn config(room: &Path, damage: &mut Vec<String>) -> Result<Vec<String>> {
    let path = room.join(store::DIR).join(FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DEFAULTS.map(String::from).into());
        }
        Err(error) => return Err(error.into()),
    };
    let mut object: Map<String, Value> =
        serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))?;
    let values: Vec<Value> = store::field(&mut object, "slots", damage).unwrap_or_default();
    let mut names = Vec::new();
    for (index, value) in values.into_iter().enumerate() {
        match value {
            Value::String(name) if valid(&names, &name) => names.push(name),
            _ => damage.push(format!("slots[{index}]: invalid or duplicate name")),
        }
    }
    if names.is_empty() {
        damage.push("slots: missing or empty".into());
        names = DEFAULTS.map(String::from).into();
    }
    Ok(names)
}

impl Rooms {
    pub fn load(room: &Path) -> Result<Self> {
        let _lock = store::lock(room)?;
        Self::resolve(room)
    }

    fn resolve(room: &Path) -> Result<Self> {
        let listing = Meeting::list(room)?;
        let mut rooms = Self {
            unreadable: listing.unreadable,
            ..Self::default()
        };
        let names = match config(room, &mut rooms.damage) {
            Ok(names) => names,
            Err(error) => {
                let path = room.join(store::DIR).join(FILE);
                warn_corrupt(&path, None, &format!("{error:#}"));
                rooms.unreadable.push(path);
                // Keep records visible without advertising any unverified free slots.
                Vec::new()
            }
        };
        rooms.slots = names
            .into_iter()
            .map(|name| Slot { name, active: None })
            .collect();
        let mut pending = Vec::new();
        for meeting in listing.meetings {
            match meeting.status {
                Status::Draft | Status::Proposed => rooms.drafts.push(meeting),
                Status::Concluded | Status::Archived => rooms.recent.push(meeting),
                Status::Running => {
                    if let Some(slot) = rooms
                        .slots
                        .iter_mut()
                        .find(|slot| slot.active.is_none() && meeting.slot() == Some(&slot.name))
                    {
                        slot.active = Some(meeting);
                    } else {
                        pending.push(meeting);
                    }
                }
            }
        }
        // Reserve explicit assignments before seating legacy records.
        let mut pending = pending.into_iter();
        for slot in rooms.slots.iter_mut().filter(|slot| slot.active.is_none()) {
            slot.active = pending.next();
        }
        rooms.overflow.extend(pending);
        rooms
            .recent
            .sort_by(|a, b| (b.updated, &b.id).cmp(&(a.updated, &a.id)));
        Ok(rooms)
    }

    /// Replace the ordered names without removing an occupied room.
    pub fn configure(room: &Path, names: &[String]) -> Result<()> {
        ensure!(!names.is_empty(), "at least one meeting room is required");
        for (index, name) in names.iter().enumerate() {
            ensure!(
                valid(&names[..index], name),
                "invalid or duplicate meeting room {name:?}"
            );
        }
        let _lock = store::lock(room)?;
        let current = Self::resolve(room)?;
        ensure!(
            current.unreadable.is_empty(),
            "cannot determine occupied meeting rooms"
        );
        for slot in current.slots {
            ensure!(
                slot.active.is_none() || names.contains(&slot.name),
                "meeting room {:?} is occupied",
                slot.name
            );
        }
        let path = room.join(store::DIR).join(FILE);
        if !current.damage.is_empty() {
            let original = fs::read(&path)?;
            let copy = format!("rooms.config.damaged-{}.json", &digest(&original)[..12]);
            atomic_write(&path.with_file_name(copy), &original)?;
        }
        atomic_write(
            &path,
            &serde_json::to_vec_pretty(&serde_json::json!({"slots":names}))?,
        )?;
        Ok(())
    }
}

/// A committed Start or Resume and the snapshot read after it.
pub struct RunningUpdate {
    saved: Meeting,
    reload: Result<Rooms>,
}

impl RunningUpdate {
    /// Use the latest visible snapshot on failure, including any other operations that
    /// finished while this one was in flight.
    pub fn into_rooms(self, previous: &Rooms) -> Rooms {
        let Self { saved, reload } = self;
        let id = saved.id();
        let mut rooms = match reload {
            Ok(rooms) => {
                if rooms.slots.iter().any(|slot| {
                    slot.active
                        .as_ref()
                        .is_some_and(|meeting| meeting.id() == id)
                }) || rooms
                    .overflow
                    .iter()
                    .chain(&rooms.recent)
                    .any(|meeting| meeting.id() == id)
                {
                    return rooms;
                }
                // A partial listing can omit an unreadable file. Keep its damage report.
                rooms
            }
            Err(_) => previous.clone(),
        };

        // Replace every stale copy, including the archive entry on resume.
        rooms.drafts.retain(|meeting| meeting.id() != id);
        rooms.recent.retain(|meeting| meeting.id() != id);
        rooms.overflow.retain(|meeting| meeting.id() != id);
        for slot in &mut rooms.slots {
            if slot
                .active
                .as_ref()
                .is_some_and(|meeting| meeting.id() == id)
            {
                slot.active = None;
            }
        }
        if let Some(slot) = rooms
            .slots
            .iter_mut()
            .find(|slot| slot.active.is_none() && saved.slot() == Some(&slot.name))
        {
            slot.active = Some(saved);
        } else {
            rooms.overflow.push(saved);
        }
        rooms
    }
}

impl Meeting {
    /// Start or resume a saved meeting. A retry of a running ID only refreshes the snapshot.
    pub fn update_running(
        room: &Path,
        id: &str,
        now: DateTime<Utc>,
        change: impl FnOnce(&mut Meeting) -> Result<()>,
    ) -> Result<RunningUpdate> {
        let result = Self::update(room, id, now, |meeting| {
            ensure!(
                meeting.status() != Status::Running,
                "meeting is already running"
            );
            change(meeting)?;
            ensure!(meeting.status() == Status::Running, "meeting did not start");
            Ok(())
        });
        let saved = match result {
            Ok((saved, ())) => saved,
            Err(error) => match Self::load(room, id) {
                Ok(meeting) if meeting.status() == Status::Running => meeting,
                _ => return Err(error),
            },
        };
        Ok(RunningUpdate {
            saved,
            reload: Rooms::load(room),
        })
    }

    /// Preferred room before start, assigned room while running, last room afterwards.
    pub fn slot(&self) -> Option<&str> {
        self.slot.as_deref()
    }

    pub fn select_slot(&mut self, name: &str) -> Result<()> {
        self.before_start("select a meeting room")?;
        ensure!(valid(&[], name), "invalid meeting room name");
        self.slot = Some(name.to_owned());
        Ok(())
    }

    /// Called under the update lock on entry to Running.
    pub(super) fn assign_slot(&mut self, room: &Path, previous: Status) -> Result<()> {
        let rooms = Rooms::resolve(room)?;
        ensure!(
            rooms.unreadable.is_empty(),
            "cannot determine occupied meeting rooms"
        );
        let mut free = rooms.slots.iter().filter(|slot| slot.active.is_none());
        let preferred = free.clone().find(|slot| self.slot() == Some(&slot.name));
        let slot = if previous == Status::Concluded || self.slot.is_none() {
            preferred.or_else(|| free.next())
        } else {
            preferred
        }
        .context("meeting room unavailable")?;
        self.slot = Some(slot.name.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::{Actor, Guest, Limits, Seat};
    use chrono::{TimeDelta, Utc};

    fn start(meeting: &mut Meeting) -> Result<()> {
        let seat = |account: &str| Seat {
            account: account.into(),
            model: None,
            effort: None,
        };
        meeting.set_leader(seat("claude"))?;
        meeting.propose(vec![Guest {
            seat: 1,
            runs_on: seat("codex"),
            role: "Reviewer".into(),
            instructions: String::new(),
            can_edit: false,
        }])?;
        meeting.start(Actor::Person, Utc::now())
    }

    #[test]
    fn start_claims_a_room_and_resume_can_move() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let now = Utc::now();
        assert_eq!(Rooms::load(room)?.slots.len(), 4);
        Rooms::configure(room, &["One".into(), "Two".into()])?;
        let a = Meeting::create(room, "A", "Topic", now)?;
        let b = Meeting::create(room, "B", "Topic", now)?;
        for meeting in [&a, &b] {
            Meeting::update(room, meeting.id(), now, |m| m.select_slot("Two"))?;
        }
        assert_eq!(Rooms::load(room)?.drafts.len(), 2);
        Meeting::update(room, a.id(), now, start)?;
        assert!(Meeting::update(room, b.id(), now, start).is_err());
        assert_eq!(Meeting::load(room, b.id())?.status(), Status::Draft);
        assert!(Rooms::configure(room, &["One".into()]).is_err());
        Meeting::update(room, a.id(), now, |m| m.conclude(true, now))?;
        Meeting::update(room, b.id(), now, start)?;
        Meeting::update(room, a.id(), now, |m| {
            m.resume(Actor::Person, Limits::default(), now)
        })?;
        let rooms = Rooms::load(room)?;
        assert_eq!(rooms.slots[0].active.as_ref().unwrap().id(), a.id());
        assert_eq!(rooms.slots[1].active.as_ref().unwrap().id(), b.id());
        assert!(rooms.recent.is_empty());
        Meeting::update(room, b.id(), now, |m| m.conclude(false, now))?;
        Meeting::update(room, a.id(), now + TimeDelta::seconds(1), |m| {
            m.conclude(false, now)?;
            m.archive()
        })?;
        let rooms = Rooms::load(room)?;
        assert!(rooms.slots.iter().all(|slot| slot.active.is_none()));
        assert_eq!(rooms.recent[0].id(), a.id());
        assert_eq!(rooms.recent[1].id(), b.id());
        Ok(())
    }

    #[test]
    fn failed_start_reload_keeps_one_running_id_across_retries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let now = Utc::now();
        let draft = Meeting::create(room, "A", "Topic", now)?;
        let previous = Rooms::load(room)?;
        let mut update = Meeting::update_running(room, draft.id(), now, start)?;
        let saved = update.saved.clone();
        update.reload = Err(anyhow::anyhow!("reload failed"));
        let recovered = update.into_rooms(&previous);
        let recovered = RunningUpdate {
            saved: saved.clone(),
            reload: Err(anyhow::anyhow!("reload failed")),
        }
        .into_rooms(&recovered);
        assert_eq!(recovered.slots[0].active.as_ref(), Some(&saved));
        assert!(recovered.drafts.is_empty());
        assert!(recovered.overflow.is_empty());

        let retry = Meeting::update_running(room, draft.id(), now + TimeDelta::seconds(1), |_| {
            panic!("a running meeting must not be started again")
        })?
        .into_rooms(&recovered);
        assert_eq!(retry.slots[0].active.as_ref(), Some(&saved));
        assert_eq!(Meeting::list(room)?.meetings, [saved]);
        Ok(())
    }

    #[test]
    fn failed_resume_reload_preserves_the_occupant_and_moves_the_record_once() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let now = Utc::now();
        let first = Meeting::create(room, "A", "Topic", now)?;
        Meeting::update(room, first.id(), now, start)?;
        Meeting::update(room, first.id(), now, |m| m.conclude(true, now))?;
        let second = Meeting::create(room, "B", "Topic", now)?;
        let (occupant, ()) = Meeting::update(room, second.id(), now, start)?;
        let previous = Rooms::load(room)?;
        let mut update = Meeting::update_running(room, first.id(), now, |m| {
            m.resume(Actor::Person, Limits::default(), now)
        })?;
        let saved = update.saved.clone();
        update.reload = Err(anyhow::anyhow!("reload failed"));
        let recovered = update.into_rooms(&previous);
        assert!(recovered.recent.is_empty());
        assert_eq!(recovered.slots[0].active.as_ref(), Some(&occupant));
        assert_eq!(recovered.slots[1].active.as_ref(), Some(&saved));
        let retry = Meeting::update_running(room, first.id(), now, |m| {
            m.resume(Actor::Person, Limits::default(), now)
        })?
        .into_rooms(&recovered);
        assert_eq!(retry.slots[1].active.as_ref(), Some(&saved));
        assert_eq!(Meeting::list(room)?.meetings, [saved, occupant]);
        Ok(())
    }

    #[test]
    fn partial_reload_keeps_the_saved_meeting_and_the_damage_report() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let now = Utc::now();
        let draft = Meeting::create(room, "A", "Topic", now)?;
        let (saved, ()) = Meeting::update(room, draft.id(), now, start)?;
        let mut partial = Rooms::load(room)?;
        partial.slots[0].active = None;
        partial.unreadable.push(Meeting::path(room, draft.id())?);
        let recovered = RunningUpdate {
            saved: saved.clone(),
            reload: Ok(partial),
        }
        .into_rooms(&Rooms::default());
        assert_eq!(recovered.slots[0].active.as_ref(), Some(&saved));
        assert_eq!(recovered.unreadable.len(), 1);
        Ok(())
    }

    #[test]
    fn damaged_names_are_saved_before_repair() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let names = ["One".into()];
        assert!(Rooms::configure(room, &["One".into(), "One".into()]).is_err());
        Rooms::configure(room, &names)?;
        let path = room.join(store::DIR).join(FILE);
        let original = br#"{"slots":["One",null,"One"]}"#;
        fs::write(&path, original)?;
        let rooms = Rooms::load(room)?;
        assert_eq!(rooms.slots.len(), 1);
        assert_eq!(rooms.damage.len(), 2);
        Rooms::configure(room, &names)?;
        let copy = format!("rooms.config.damaged-{}.json", &digest(original)[..12]);
        assert_eq!(fs::read(path.with_file_name(copy))?, original);
        assert!(Meeting::list(room)?.unreadable.is_empty());
        fs::write(&path, b"{")?;
        let draft = Meeting::create(room, "A", "Topic", Utc::now())?;
        let rooms = Rooms::load(room)?;
        assert_eq!(rooms.unreadable, std::slice::from_ref(&path));
        assert_eq!(rooms.drafts, [draft]);
        assert!(rooms.slots.is_empty());
        assert!(Rooms::configure(room, &names).is_err());
        assert_eq!(fs::read(path)?, b"{");
        Ok(())
    }
}

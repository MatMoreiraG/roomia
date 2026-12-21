//! The user-wide agent pin (#178): a room reserves one agent account for itself, so no other
//! room calls it. The pin is written on the agent's `routing.toml` entry in the owner room and,
//! because `routing.toml` is per room, recorded in this user-wide registry every room reads. The
//! registry is `pins.json` beside the room registry the chair caps read, and is rewritten under a
//! lock like the chair lock in `registry::lock_chairs`.
//!
//! A pin holds until the person removes it, whether or not the owner room is open. A pin whose
//! owner room is no longer in the room registry does not hold, and the status line says so. The
//! agent is never hidden: another room sees `reserved for room X` (and where to change it), and a
//! call to it is refused with the same words. The owner room sees a mark that the agent is pinned.

use roomia_platform::fs::FileLock as _;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    room::{Room, RoomId},
    route::Settings,
    state,
};

/// One reserved agent: the room that pinned it and when.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Pin {
    /// The owner room's folder, as it was when the pin was made.
    pub room: PathBuf,
    /// The owner room's identity, so a rename does not defeat the staleness check.
    #[serde(default)]
    pub room_id: Option<RoomId>,
    pub pinned_at: DateTime<Utc>,
}

/// How a room other than the owner sees a pinned agent: the words to show, and whether the pin
/// still holds.
#[derive(Clone, Debug, PartialEq)]
pub struct Reservation {
    /// The owner room's current folder.
    pub room: PathBuf,
    /// The words the status line and a call refusal show.
    pub reason: String,
    /// The owner room is gone from the room registry: the pin does not hold.
    pub stale: bool,
}

impl Reservation {
    /// Whether the reservation still blocks calls from other rooms.
    pub fn holds(&self) -> bool {
        !self.stale
    }
}

/// The user-wide pins compared against one room. Read once, so a status reader does not re-read
/// the file for each agent.
pub struct Registry {
    pins: BTreeMap<String, Pin>,
    dir: PathBuf,
}

impl Registry {
    /// Reads the pins. A missing or unreadable file reads as no pins; a pin names a folder, not a
    /// secret, so a broken registry never blocks a call.
    pub fn read() -> Self {
        Self {
            pins: read_file(&file()),
            dir: registry_dir(),
        }
    }

    /// Every recorded pin, so a reader can list them (the owner marks, the JSON pairs).
    pub fn pins(&self) -> &BTreeMap<String, Pin> {
        &self.pins
    }

    /// Whether this room owns `agent`'s pin (the owner mark).
    pub fn pinned_for(&self, room: &Room, agent: &str) -> bool {
        let id = room.id().ok().flatten();
        self.pinned(room.path(), id.as_ref(), agent)
    }

    /// The reservation another room holds on `agent`, if any. A stale pin is returned (so the
    /// status line can say it does not hold); use [`Self::refusal_for`] where calls are refused.
    pub fn reserved_for(&self, room: &Room, agent: &str) -> Option<Reservation> {
        let id = room.id().ok().flatten();
        self.reserved(room.path(), id.as_ref(), agent)
    }

    /// The reservation on `agent` while it still holds, for refusing a call.
    pub fn refusal_for(&self, room: &Room, agent: &str) -> Option<Reservation> {
        self.reserved_for(room, agent).filter(Reservation::holds)
    }

    fn pinned(&self, room: &Path, id: Option<&RoomId>, agent: &str) -> bool {
        self.pins.get(agent).is_some_and(|pin| {
            let owner = pin.owner_room(&self.dir);
            pin.owns(room, id, &owner)
        })
    }

    fn reserved(&self, room: &Path, id: Option<&RoomId>, agent: &str) -> Option<Reservation> {
        let pin = self.pins.get(agent)?;
        let owner = pin.owner_room(&self.dir);
        (!pin.owns(room, id, &owner)).then(|| pin.reservation(agent, &self.dir, owner))
    }
}

impl Pin {
    fn owns(&self, room: &Path, id: Option<&RoomId>, owner: &Path) -> bool {
        same_room(owner, room) || matches!((&self.room_id, id), (Some(a), Some(b)) if a == b)
    }

    /// The owner room's current folder: the identity binding wins, so a rename keeps the pin.
    fn owner_room(&self, registry: &Path) -> PathBuf {
        if let Some(id) = &self.room_id
            && let Ok(Some(room)) = crate::registry::room_path_for_id(registry, id)
        {
            return room;
        }
        self.room.clone()
    }

    fn reservation(&self, agent: &str, registry: &Path, owner: PathBuf) -> Reservation {
        let name = room_name(&owner);
        let stale = !crate::registry::room_registered(registry, &owner, self.room_id.as_ref());
        let reason = if stale {
            format!(
                "reserved for room {name}, but that room is no longer in the room registry, so \
                 the reservation does not hold; remove it with `roomia pin {agent} --remove` in \
                 {name}"
            )
        } else {
            format!(
                "reserved for room {name}; the owner changes it with `roomia pin {agent} \
                 --remove` in that room"
            )
        };
        Reservation {
            room: owner,
            reason,
            stale,
        }
    }
}

/// Whether a call to `agent` from `room` must be refused because another room reserved it.
pub fn reserved_elsewhere(room: &Room, agent: &str) -> Option<Reservation> {
    Registry::read().refusal_for(room, agent)
}

/// The reservations of every pinned agent as `room` shows them, even a stale one, so a reader
/// can list `reserved for room X` for each. Sorted by agent.
pub fn reservations(room: &Room) -> Vec<(String, Reservation)> {
    let registry = Registry::read();
    registry
        .pins()
        .keys()
        .filter_map(|agent| Some((agent.to_owned(), registry.reserved_for(room, agent)?)))
        .collect()
}

/// The agents this room has pinned, sorted.
pub fn pinned_agents(room: &Room) -> Vec<String> {
    let registry = Registry::read();
    let mut agents: Vec<_> = registry
        .pins()
        .keys()
        .filter(|agent| registry.pinned_for(room, agent.as_str()))
        .cloned()
        .collect();
    agents.sort();
    agents
}

/// Reserves `agent` for `room`: writes the marker on the agent's `routing.toml` entry and records
/// the pin. Refused when another room already holds the pin.
pub fn set_pin(room: &Room, agent: &str) -> Result<Pin> {
    ensure!(
        crate::route::valid_agent_name(agent),
        "invalid agent name {agent:?}"
    );
    // Register the room first: it must be in the room registry to own a pin, and this also
    // enrolls it so the pin follows a later rename.
    crate::registry::register_room(room.path(), Utc::now())?;
    let dir = registry_dir();
    let room_path = canonical(room.path());
    let room_id = room.id()?;
    let mut pins = LockedPins::open(&file())?;
    if let Some(existing) = pins.pins.get(agent) {
        let owner = existing.owner_room(&dir);
        if !existing.owns(&room_path, room_id.as_ref(), &owner) {
            bail!(
                "{agent} is {}",
                existing.reservation(agent, &dir, owner).reason
            );
        }
    }
    set_routing_pinned(room.path(), agent, true)?;
    let pin = Pin {
        room: room_path,
        room_id,
        pinned_at: Utc::now(),
    };
    pins.pins.insert(agent.to_owned(), pin.clone());
    pins.save()?;
    Ok(pin)
}

/// Removes the pin `room` holds on `agent`, clearing the `routing.toml` marker too. Refused when
/// the pin belongs to another room (the owner must remove it there).
pub fn clear_pin(room: &Room, agent: &str) -> Result<Pin> {
    ensure!(
        crate::route::valid_agent_name(agent),
        "invalid agent name {agent:?}"
    );
    let dir = registry_dir();
    let room_path = canonical(room.path());
    let room_id = room.id()?;
    let mut pins = LockedPins::open(&file())?;
    match pins.pins.get(agent).cloned() {
        Some(pin) => {
            let owner = pin.owner_room(&dir);
            ensure!(
                pin.owns(&room_path, room_id.as_ref(), &owner),
                "{agent} is {}",
                pin.reservation(agent, &dir, owner).reason
            );
        }
        None => bail!("{agent} is not reserved for any room"),
    }
    let removed = pins.pins.remove(agent).expect("pin exists");
    set_routing_pinned(room.path(), agent, false)?;
    pins.save()?;
    Ok(removed)
}

/// The pins file beside the room registry the chair caps read:
/// `$XDG_STATE_HOME/roomia/pins.json` (default `~/.local/state/roomia/pins.json`).
pub fn file() -> PathBuf {
    state::base_path()
        .unwrap_or_else(|_| PathBuf::from("roomia"))
        .join("pins.json")
}

fn registry_dir() -> PathBuf {
    crate::registry::directory().unwrap_or_else(|_| PathBuf::from("rooms"))
}

fn read_file(path: &Path) -> BTreeMap<String, Pin> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// The pins file, held locked while it is edited so two pins do not interleave.
struct LockedPins {
    _lock: fs::File,
    path: PathBuf,
    pins: BTreeMap<String, Pin>,
}

impl LockedPins {
    fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        // Lock a sibling file: `save` renames a new pins.json over the old one, so a lock on
        // pins.json itself would sit on an inode that a later opener no longer sees.
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let lock_path = PathBuf::from(lock_path);
        let lock = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("opening {}", lock_path.display()))?;
        lock.lock_file()?;
        let pins = read_file(path);
        Ok(Self {
            _lock: lock,
            path: path.to_owned(),
            pins,
        })
    }

    fn save(&self) -> Result<()> {
        let text = serde_json::to_vec_pretty(&self.pins)?;
        crate::room::atomic_write(&self.path, &text)
    }
}

/// Sets or clears `pinned` on the agent's `routing.toml` entry, keeping the rest of the file.
fn set_routing_pinned(room: &Path, agent: &str, pinned: bool) -> Result<()> {
    let path = room.join("routing.toml");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let mut document: toml_edit::DocumentMut = text.parse()?;
    let keys = vec![agent.to_owned(), "pinned".to_owned()];
    if pinned {
        crate::profile::leader::set_item(&mut document, &keys, toml_edit::value(true))?;
    } else {
        crate::profile::leader::remove_item(&mut document, &keys);
    }
    let updated = document.to_string();
    Settings::parse_at(&updated, room).context("the new routing.toml would not be valid")?;
    crate::room::atomic_write(&path, updated.as_bytes())
}

fn canonical(path: &Path) -> PathBuf {
    roomia_platform::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

fn same_room(a: &Path, b: &Path) -> bool {
    canonical(a) == canonical(b)
}

/// The room's name for a message: its folder, or the project folder around a bare `.roomia`/`room`.
fn room_name(room: &Path) -> String {
    let folder = match room.file_name().and_then(|name| name.to_str()) {
        Some(".roomia" | "room") => room.parent().unwrap_or(room),
        _ => room,
    };
    folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| room.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Result<(tempfile::TempDir, Room, Room)> {
        // `roomia-core`'s own tests already get an isolated state directory per test thread (the
        // test-only `state::root`): both the pins file and the room registry land there, so the
        // fixture only has to place the two rooms.
        let root = tempfile::tempdir()?;
        let owner = Room::init(root.path().join("owner"))?;
        let other = Room::init(root.path().join("other"))?;
        Ok((root, owner, other))
    }

    #[test]
    fn pin_is_recorded_and_read_by_the_owner_and_other_rooms() -> Result<()> {
        let (_root, owner, other) = fixture()?;
        set_pin(&owner, "codex")?;
        let text = fs::read_to_string(owner.path().join("routing.toml"))?;
        assert!(text.contains("[codex]"), "{text}");
        assert!(text.contains("pinned = true"), "{text}");
        let settings = Settings::load(owner.path())?;
        assert!(settings.pinned("codex"));

        let registry = Registry::read();
        assert!(registry.pinned_for(&owner, "codex"));
        assert!(registry.reserved_for(&owner, "codex").is_none());

        let reservation = registry
            .reserved_for(&other, "codex")
            .context("the other room sees the reservation")?;
        assert!(!reservation.stale);
        assert!(
            reservation.reason.contains("reserved for room owner"),
            "{}",
            reservation.reason
        );
        assert!(reservation.reason.contains("roomia pin codex --remove"));
        // A call from the other room is refused with the same words.
        let refusal = reserved_elsewhere(&other, "codex").context("refused")?;
        assert_eq!(refusal.reason, reservation.reason);
        // The owner room is not refused.
        assert!(reserved_elsewhere(&owner, "codex").is_none());
        Ok(())
    }

    #[test]
    fn removing_clears_the_pin_marker_and_the_registry() -> Result<()> {
        let (_root, owner, other) = fixture()?;
        set_pin(&owner, "codex")?;
        clear_pin(&owner, "codex")?;
        let text = fs::read_to_string(owner.path().join("routing.toml"))?;
        assert!(!text.contains("pinned"), "{text}");
        let registry = Registry::read();
        assert!(!registry.pinned_for(&owner, "codex"));
        assert!(registry.reserved_for(&other, "codex").is_none());
        assert!(reserved_elsewhere(&other, "codex").is_none());
        assert!(reserved_elsewhere(&owner, "codex").is_none());
        Ok(())
    }

    #[test]
    fn another_room_cannot_remove_or_take_a_held_pin() -> Result<()> {
        let (_root, owner, other) = fixture()?;
        set_pin(&owner, "codex")?;
        assert!(set_pin(&other, "codex").is_err());
        assert!(clear_pin(&other, "codex").is_err());
        assert!(Registry::read().pinned_for(&owner, "codex"));
        Ok(())
    }

    #[test]
    fn a_pin_whose_owner_room_is_gone_does_not_hold() -> Result<()> {
        let (_root, owner, other) = fixture()?;
        set_pin(&owner, "codex")?;
        // The owner room leaves the room registry and its folder goes away.
        crate::registry::forget_room(&owner)?;
        fs::remove_dir_all(owner.path())?;

        let reservation = Registry::read()
            .reserved_for(&other, "codex")
            .context("the stale pin is still listed")?;
        assert!(reservation.stale);
        assert!(!reservation.holds());
        assert!(
            reservation
                .reason
                .contains("no longer in the room registry")
        );
        // A stale pin never refuses a call.
        assert!(reserved_elsewhere(&other, "codex").is_none());
        Ok(())
    }
}

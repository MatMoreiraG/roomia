//! Rooms with live or recent jobs, so the status line of one room can show the jobs of the others
//! without scanning the disk. Each room has one small file under
//! `$XDG_STATE_HOME/roomia/rooms/` (default `~/.local/state/roomia/rooms/`). The file holds the
//! room path, the time of its last job event and the processes of its running and queued jobs.
//! Job saves write it, and only when it changes. The status line reads it on every refresh.

use roomia_platform::fs::FileLock as _;
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    jobs::{JobSummary, Jobs, Status, birth_here, runner_alive},
    room::Room,
    room_identity::{Binding, DirectoryId, RoomId},
    room_locator::{self, Candidates, RoomLocation},
    state,
};

/// Larger files are not entries written here.
const MAX_ENTRY_BYTES: u64 = 64 * 1024;

#[derive(Serialize, Deserialize, Default, PartialEq, Debug)]
pub(crate) struct Entry {
    pub(crate) room: PathBuf,
    pub(crate) updated: Option<DateTime<Utc>>,
    #[serde(default)]
    pub(crate) temporary: bool,
    #[serde(default)]
    pub(crate) jobs: BTreeMap<String, Process>,
    /// Agent of each job that is running (seated), for the user-wide chair caps.
    #[serde(default)]
    pub(crate) seated: BTreeMap<String, String>,
    /// Tokens this room's jobs spent in the five hours before the last write.
    #[serde(default)]
    pub(crate) spend_5h: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Process {
    pub(crate) pid: u32,
    pub(crate) birth: Option<u64>,
    /// The boot `birth` counts from; entries of older versions do not say it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) boot: Option<u64>,
}

impl Process {
    /// Alive as a runner of job `id` in `room`, which also covers a pid this process cannot see.
    pub(crate) fn alive(self, room: &Path, id: &str) -> bool {
        let birth = birth_here(self.birth, self.boot);
        self.pid != 0 && runner_alive(&room.join("jobs"), id, self.pid, birth)
    }
}

impl Entry {
    pub(crate) fn is_temporary(&self, dir: &Path) -> bool {
        is_temporary(dir, &self.room) || (self.temporary && !self.room.is_dir())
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
        let process =
            ((status.seated() || status == Status::Queued) && pid != 0).then_some(Process {
                pid,
                birth,
                boot: None,
            });
        Self {
            id,
            seated: process.and(Some(agent)).filter(|_| status.seated()),
            process,
            finished,
        }
    }

    /// Names the boot the process's start time counts from.
    pub(crate) fn in_boot(mut self, boot: Option<u64>) -> Self {
        if let Some(process) = &mut self.process {
            process.boot = boot;
        }
        self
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

/// Directory containing the room records and their identity bindings.
pub fn directory() -> Result<PathBuf> {
    Ok(state::base_path()?.join("rooms"))
}

pub(crate) fn identity_directory() -> Result<PathBuf> {
    Ok(directory()?.join("by-id"))
}

/// The bindings used by readers of saved room paths. Resolution delegates to the locator,
/// which verifies both directory identities and honors the rename journal.
#[derive(Default)]
pub struct RoomPaths {
    identities: Option<PathBuf>,
    by_path: BTreeMap<PathBuf, RoomId>,
    by_key: BTreeMap<String, RoomId>,
    by_entry: BTreeMap<String, RoomId>,
}

impl RoomPaths {
    pub fn read() -> Self {
        directory().map_or_else(|_| Self::default(), |dir| Self::read_in(&dir))
    }

    pub(crate) fn read_in(dir: &Path) -> Self {
        let identities = dir.join("by-id");
        let mut paths = Self::default();
        for file in fs::read_dir(&identities).into_iter().flatten().flatten() {
            let name = file.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .and_then(RoomId::parse)
            else {
                continue;
            };
            if let Ok(Some(binding)) = Binding::read(&identities, &id) {
                paths.by_path.insert(binding.room, id.clone());
                if let Ok(key) = binding_key(dir, &binding.room_key, &id) {
                    paths.by_entry.insert(key[..32].to_owned(), id.clone());
                }
                paths.by_key.insert(binding.room_key, id);
            }
        }
        paths.identities = Some(identities);
        paths
    }

    /// Resolve a saved room identity without relying on a previous spelling of its path.
    pub fn locate(&self, id: &RoomId) -> Result<RoomLocation> {
        let identities = self
            .identities
            .as_ref()
            .context("room registry is unavailable")?;
        room_locator::locate_in(identities, id, Candidates::default())
    }

    /// Locates a persisted path by its recorded spelling or the original path's frozen key.
    /// The key still identifies that room after a managed rename updates its recorded spelling.
    pub fn saved(&self, path: &Path) -> Result<Option<RoomLocation>> {
        self.by_path
            .get(path)
            .or_else(|| self.by_key.get(&state::path_digest(path)))
            .map(|id| self.locate(id))
            .transpose()
    }

    /// Locates the room at a current path. A marker is only accepted at the verified directory.
    pub fn current(&self, path: &Path) -> Option<RoomLocation> {
        let path = roomia_platform::fs::canonicalize(path).ok()?;
        let id = crate::room_identity::read_marker(&path).ok()??;
        let location = self.locate(&id).ok()?;
        (location.room == path).then_some(location)
    }

    pub(crate) fn entry(&self, path: &Path, key: &str) -> Result<Option<RoomLocation>> {
        if let Some(id) = self.by_entry.get(key) {
            return self.locate(id).map(Some);
        }
        Ok(self.current(path))
    }
}

#[cfg(test)]
fn entry_path(dir: &Path, room: &Path) -> PathBuf {
    keyed_entry(dir, &state::path_digest(room))
}

fn keyed_entry(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{}.json", &key[..32]))
}

pub(crate) fn key_owner_path(dir: &Path, key: &str) -> PathBuf {
    dir.join("key-owners").join(key)
}

pub(crate) fn key_owner(dir: &Path, key: &str) -> Result<Option<String>> {
    let path = key_owner_path(dir, key);
    match fs::read_to_string(&path) {
        Ok(id) => Ok(Some(id)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

pub(crate) fn binding_key(dir: &Path, key: &str, id: &RoomId) -> Result<String> {
    ensure!(
        key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid room storage key"
    );
    let owner = key_owner(dir, key)?;
    if owner.is_none_or(|owner| owner == id.to_string()) {
        return Ok(key.to_owned());
    }
    // The old spelling has been reused. Give the new room a separate key that also survives moves.
    let separate = state::digest(format!("roomia room {id}").as_bytes());
    ensure!(
        key_owner(dir, &separate)?.is_none_or(|owner| owner == id.to_string()),
        "room storage key belongs to another room"
    );
    Ok(separate)
}

/// The key of an unenrolled directory at a spelling another room owns. `dir` is the registry.
pub(crate) fn unbound_room_key(
    dir: &Path,
    legacy: &str,
    directory: &DirectoryId,
) -> Result<String> {
    let base = dir.parent().context("registry has no state directory")?;
    let checkouts = std::cell::OnceCell::new();
    directory.saved_digest(
        |directory| {
            Ok(state::digest(&serde_json::to_vec(&(
                "unbound room",
                legacy,
                directory,
            ))?))
        },
        |key| {
            for path in [
                keyed_entry(dir, key),
                base.join("sandbox-ack").join(format!("{key}.json")),
                base.join("approved").join(format!("{key}.jsonl")),
            ] {
                if path.try_exists()? {
                    return Ok(true);
                }
            }
            // Job checkouts are named `<room key>-<job id>`.
            let checkouts = checkouts.get_or_init(|| {
                fs::read_dir(base.join("worktrees"))
                    .into_iter()
                    .flatten()
                    .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                    .collect::<Vec<_>>()
            });
            let prefix = format!("{key}-");
            Ok(checkouts.iter().any(|name| name.starts_with(&prefix)))
        },
    )
}

fn key_for_path(dir: &Path, room: &Path) -> Result<String> {
    if dir.join("key-owners").try_exists()? {
        return storage_key(dir, &Room::open(room)?);
    }
    Ok(state::path_digest(room))
}

pub(crate) fn storage_key(dir: &Path, room: &Room) -> Result<String> {
    let legacy = state::path_digest(room.path());
    if !dir.join("key-owners").try_exists()? {
        return Ok(legacy);
    }
    let Some(id) = room.id()? else {
        if key_owner(dir, &legacy)?.is_some() {
            // Legacy enrollment looks up the key this spelling used before the rename.
            // An unbound replacement uses its own directory identity for these stores.
            let directory = DirectoryId::of_path(room.path())?;
            return unbound_room_key(dir, &legacy, &directory);
        }
        return Ok(legacy);
    };
    let binding = Binding::read(&dir.join("by-id"), &id)?.context("room binding is missing")?;
    ensure!(
        binding.room == room.path() && DirectoryId::of_path(room.path())? == binding.room_directory,
        "room binding path changed"
    );
    let key = binding_key(dir, &binding.room_key, &id)?;
    if key != legacy || key_owner(dir, &key)?.is_some() {
        return Ok(key);
    }
    Ok(legacy)
}

/// Whether the activity entry recorded for `binding` may follow the room to `room`. The entry
/// must belong to the same room (or already record the new one) and list no job whose runner is
/// still alive at the new path; an absent entry is nothing to take over and is allowed.
pub(crate) fn activity_entry_movable(dir: &Path, binding: &Binding, room: &Path) -> Result<bool> {
    let key = binding_key(dir, &binding.room_key, &binding.id)?;
    let path = keyed_entry(dir, &key);
    let Some(entry) = read_entry(&path) else {
        return Ok(true);
    };
    if entry.room != binding.room && entry.room != room {
        return Ok(false);
    }
    Ok(!entry
        .jobs
        .iter()
        .any(|(id, process)| process.alive(room, id)))
}

/// Reserves the storage key `key` for `id` in `key-owners`, so later records keep this room's
/// activity and path-keyed stores under the key it had before a move instead of following the
/// path's new digest. Idempotent; refuses a key owned by another room.
fn reserve_key(dir: &Path, key: &str, id: &RoomId) -> Result<()> {
    let path = key_owner_path(dir, key);
    match key_owner(dir, key)? {
        Some(owner) if owner == id.to_string() => return Ok(()),
        Some(_) => anyhow::bail!("room storage key belongs to another room"),
        None => {}
    }
    fs::create_dir_all(path.parent().context("room storage key has no parent")?)?;
    crate::room::atomic_write(&path, id.to_string().as_bytes())
}

/// Moves the activity entry of `binding` to `room`: freezes the room's storage key in
/// `key-owners` (so later records keep the entry under the key the room had before the move
/// instead of following the path's new digest) and records `room` in the entry. Called before
/// the identity binding is rewritten, and written to be retried.
pub(crate) fn move_activity_entry(dir: &Path, binding: &Binding, room: &Path) -> Result<()> {
    let key = binding_key(dir, &binding.room_key, &binding.id)?;
    reserve_key(dir, &key, &binding.id)?;
    let path = keyed_entry(dir, &key);
    let Some(entry) = read_entry(&path) else {
        return Ok(());
    };
    ensure!(
        entry.room == binding.room || entry.room == room,
        "room registry entry {} belongs to {}",
        path.display(),
        entry.room.display()
    );
    state::edit_json(&path, |entry: &mut Entry| {
        entry.room = room.to_owned();
        Ok(())
    })
}

pub(crate) fn update_lock_path(dir: &Path) -> PathBuf {
    dir.join(".registry-update.lock")
}

fn lock_updates(dir: &Path) -> Result<state::UnlockOnDrop> {
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(update_lock_path(dir))?;
    file.lock_file()?;
    // Unlock explicitly: a child forked by another thread keeps a copy of the descriptor
    // until it execs, and a close alone would leave the lock held until then.
    Ok(state::UnlockOnDrop(file))
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn check_target(dir: &Path, key: &str, target: &Path) -> Result<()> {
    let path = keyed_entry(dir, &state::path_digest(target));
    if path == keyed_entry(dir, key) {
        return Ok(());
    }
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("inspecting {}", path.display())),
        Ok(_) => anyhow::bail!(
            "rename target already has a room registry entry at {}",
            path.display()
        ),
    }
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn prepare_rename(
    dir: &Path,
    key: &str,
    source: &Path,
    target: &Path,
    moved: bool,
) -> Result<Option<(PathBuf, Vec<u8>)>> {
    let path = keyed_entry(dir, key);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !moved {
                return Ok(None);
            }
            let entry = Entry {
                room: target.to_owned(),
                temporary: is_temporary(dir, target),
                ..Entry::default()
            };
            return Ok(Some((path, serde_json::to_vec(&entry)?)));
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_ENTRY_BYTES,
        "invalid room registry entry {}",
        path.display()
    );
    let bytes = fs::read(&path)?;
    let entry: Entry = serde_json::from_slice(&bytes)
        .with_context(|| format!("reading room registry entry {}", path.display()))?;
    ensure!(
        entry.room == source || (moved && entry.room == target),
        "room registry entry {} belongs to {}",
        path.display(),
        entry.room.display()
    );
    if !moved {
        for (id, process) in entry.jobs {
            let pid = process.pid;
            ensure!(
                !process.alive(source, &id),
                "rename job {id} is still live: deferred while its runner {} works",
                crate::jobs::process_name(pid)
            );
        }
    }
    if entry.room == target {
        return Ok(None);
    }
    let mut entry: serde_json::Value = serde_json::from_slice(&bytes)?;
    entry["room"] = serde_json::to_value(target)?;
    Ok(Some((path, serde_json::to_vec(&entry)?)))
}

const TEMPORARY_MARKER: &str = ".temporary";

pub(crate) fn is_temporary(dir: &Path, room: &Path) -> bool {
    let worktrees = dir.with_file_name("worktrees");
    let worktrees = roomia_platform::fs::canonicalize(&worktrees).unwrap_or(worktrees);
    room.starts_with(worktrees) || room.join(TEMPORARY_MARKER).is_file()
}

/// Mark a room as temporary so room listings hide it by default.
pub fn mark_temporary(room: &crate::room::Room) -> Result<()> {
    let dir = directory()?;
    fs::create_dir_all(&dir)?;
    let _lock = lock_updates(&dir)?;
    let path = keyed_entry(&dir, &storage_key(&dir, room)?);
    let room = room.path();
    let marker = room.join(TEMPORARY_MARKER);
    match fs::File::create_new(&marker) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && marker.is_file() => {}
        Err(error) => {
            return Err(error).with_context(|| format!("mark {} temporary", room.display()));
        }
    }
    if read_entry(&path).is_some_and(|entry| entry.room == room && !entry.temporary) {
        state::edit_json(&path, |entry: &mut Entry| {
            if entry.room == room {
                entry.temporary = true;
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn read_entry(path: &Path) -> Option<Entry> {
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_ENTRY_BYTES).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(crate) fn entries(dir: &Path) -> impl Iterator<Item = Entry> {
    entry_files(dir).filter_map(|path| read_entry(&path))
}

pub(crate) fn keyed_entries(dir: &Path) -> impl Iterator<Item = (String, Entry)> {
    entry_files(dir).filter_map(|path| {
        Some((
            path.file_stem()?.to_string_lossy().into_owned(),
            read_entry(&path)?,
        ))
    })
}

fn entry_files(dir: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
}

/// Every registered room folder that had a job event at or after `since`, temporary ones too
/// (their jobs spend the same accounts).
pub fn rooms_active_since(since: DateTime<Utc>) -> Vec<PathBuf> {
    let Ok(dir) = directory() else {
        return Vec::new();
    };
    let Ok(files) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut rooms: Vec<_> = files
        .filter_map(|file| file.ok())
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| read_entry(&path))
        .filter(|entry| entry.room.is_absolute() && entry.room.is_dir())
        .filter(|entry| !entry.jobs.is_empty() || entry.updated.is_some_and(|at| at >= since))
        .map(|entry| entry.room)
        .collect();
    rooms.sort();
    rooms.dedup();
    rooms
}

/// Registry entries whose recorded room folder is gone, sorted by recorded path.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    /// Entries no discovery could place; removed when confirmed.
    pub missing: Vec<PathBuf>,
    /// Kept: the enrolled room was found at a new folder (recorded, current).
    pub moved: Vec<(PathBuf, PathBuf)>,
    /// Kept: a rename journal fences the room until it is recovered.
    pub pending: Vec<PathBuf>,
}

/// List missing rooms and, when confirmed, remove only their registry entries. Each entry of an
/// enrolled room goes through the same discovery as the rooms index first, so a moved room or
/// one fenced by an interrupted rename keeps its entry.
pub fn prune_missing(confirm: bool) -> Result<Pruned> {
    prune_missing_in(&directory()?, confirm)
}

fn prune_missing_in(dir: &Path, confirm: bool) -> Result<Pruned> {
    let folder = match roomia_platform::fs::open_dir_lock(dir) {
        Ok(folder) => folder,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Pruned::default()),
        Err(error) => return Err(error).with_context(|| format!("open {}", dir.display())),
    };
    let _guard = if confirm {
        folder.lock_file()?;
        Some(state::UnlockOnDrop(folder))
    } else {
        None
    };
    let paths = RoomPaths::read_in(dir);
    let mut pruned = Pruned::default();
    for file in fs::read_dir(dir)? {
        let file = file?;
        let path = file.path();
        if path.extension().is_none_or(|ext| ext != "json") || !file.file_type()?.is_file() {
            continue;
        }
        let Some(entry) = read_entry(&path) else {
            continue;
        };
        if !entry.room.is_absolute() {
            continue;
        }
        // Keep entries for inaccessible paths, symlinks and paths occupied by other files.
        if !fs::symlink_metadata(&entry.room)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            continue;
        }
        if let Some(id) = path
            .file_stem()
            .and_then(|key| key.to_str())
            .and_then(|key| paths.by_entry.get(key))
        {
            match paths.locate(id) {
                Ok(location) => {
                    pruned.moved.push((entry.room, location.room));
                    continue;
                }
                #[cfg(any(
                    windows,
                    target_os = "macos",
                    all(target_os = "linux", target_env = "gnu")
                ))]
                Err(_) if room_locator::check_pending(id).is_err() => {
                    pruned.pending.push(entry.room);
                    continue;
                }
                // Not found near its recorded folder: a deleted room, or a move to another
                // parent that discovery cannot see. Only the activity entry goes; the identity
                // binding stays.
                Err(_) => {}
            }
        }
        if confirm {
            fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        }
        pruned.missing.push(entry.room);
    }
    pruned.missing.sort();
    pruned.moved.sort();
    pruned.pending.sort();
    Ok(pruned)
}

/// Adds a canonical room path to the user-wide registry, keeping an unchanged entry as-is.
pub fn register_room(room: &Path, now: DateTime<Utc>) -> Result<()> {
    record(room, &[], now)
}

/// Removes the room's entry from the user-wide registry, so the rooms index stops listing it.
/// The room folder, its identity binding and every store stay; the next job event, `roomia
/// init` or the app's Open room registers it again. Refused while the entry lists a live job.
/// Returns whether there was an entry to remove.
pub fn forget_room(room: &Room) -> Result<bool> {
    let dir = directory()?;
    if !dir.is_dir() {
        return Ok(false);
    }
    let dir = roomia_platform::fs::canonicalize(&dir)?;
    state::external(&dir, room)?;
    let _lock = lock_updates(&dir)?;
    let path = keyed_entry(&dir, &key_for_path(&dir, room.path())?);
    let Some(entry) = read_entry(&path) else {
        return Ok(false);
    };
    ensure!(
        entry.room == room.path(),
        "room registry entry {} belongs to {}",
        path.display(),
        entry.room.display()
    );
    for (id, process) in &entry.jobs {
        ensure!(
            !process.alive(room.path(), id),
            "job {id} of this room still runs"
        );
    }
    fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
    Ok(true)
}

/// Records job events of `room`. Reads the entry and writes it only when something changed.
pub(crate) fn record(room: &Path, events: &[Event], now: DateTime<Utc>) -> Result<()> {
    let dir = directory()?;
    if key_owner(&dir, &state::path_digest(room))?.is_none() || Room::open(room)?.id()?.is_some() {
        crate::room_identity::enroll_if_possible(room)?;
    }
    fs::create_dir_all(&dir)?;
    let _lock = lock_updates(&dir)?;
    let path = keyed_entry(&dir, &key_for_path(&dir, room)?);
    let changed = |entry: &Entry, temporary| {
        entry.room != room
            || entry.temporary != temporary
            || events.iter().any(|e| e.changes(entry))
    };
    if read_entry(&path).is_some_and(|entry| !changed(&entry, entry.is_temporary(&dir))) {
        return Ok(());
    }
    state::edit_json(&path, |entry: &mut Entry| {
        let temporary = if entry.room == room {
            entry.is_temporary(&dir)
        } else {
            is_temporary(&dir, room)
        };
        if !changed(entry, temporary) {
            return Ok(());
        }
        entry.room = room.to_owned();
        entry.temporary = temporary;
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
        entry.spend_5h = spend_5h(room, now);
        entry.updated = Some(updated);
        Ok(())
    })
}

/// Tokens `room`'s jobs spent in the five hours before `now`, from the cost log the `cost`
/// tool reads. Input already includes the cached part. 0 when the room or its log cannot be read.
fn spend_5h(room: &Path, now: DateTime<Utc>) -> u64 {
    let Ok(costs) = Room::open(room).and_then(|room| room.cost_history()) else {
        return 0;
    };
    let since = now - TimeDelta::hours(5);
    costs
        .iter()
        .filter(|entry| entry.job.is_some() && entry.time >= since)
        .map(|entry| entry.usage())
        .map(|usage| usage.input_tokens.saturating_add(usage.output_tokens))
        .fold(0, u64::saturating_add)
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
    let own = roomia_platform::fs::canonicalize(own).unwrap_or_else(|_| own.to_owned());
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

/// The room folder recorded for `id` in the identity bindings, if one is recorded. Used by the
/// agent pins (#178) to follow an owner room across a rename.
pub fn room_path_for_id(dir: &Path, id: &RoomId) -> Result<Option<PathBuf>> {
    Ok(Binding::read(&dir.join("by-id"), id)?.map(|binding| binding.room))
}

/// Whether a room is still in the room registry: an activity entry records it at `room` (or at
/// the path its identity binding now names) and that folder exists. A pin whose owner is not
/// registered does not hold (#178).
pub fn room_registered(dir: &Path, room: &Path, id: Option<&RoomId>) -> bool {
    if room.is_dir() && registered_at(dir, room) {
        return true;
    }
    id.and_then(|id| room_path_for_id(dir, id).ok().flatten())
        .is_some_and(|recorded| recorded.is_dir() && registered_at(dir, &recorded))
}

fn registered_at(dir: &Path, room: &Path) -> bool {
    entries(dir).any(|entry| entry.room.as_path() == room && entry.room.is_dir())
}

/// Holds the user-wide chair lock, so two rooms cannot both take the last seat of a capped agent.
/// Take it after the room's own lock, never before.
pub(crate) fn lock_chairs() -> Result<fs::File> {
    let dir = directory()?;
    fs::create_dir_all(&dir)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(dir.join(".chairs.lock"))?;
    file.lock_file()?;
    Ok(file)
}

/// The caps in `settings.json` in the roomia config folder. Callers pass
/// [`crate::quota::config_root`], which follows `XDG_CONFIG_HOME`. A `settings.json` that fails
/// validation still gives its valid chair caps, with a warning, so a typo never lifts a cap.
pub fn user_caps(config: Option<&Path>) -> BTreeMap<String, usize> {
    let Some(dir) = config else {
        return BTreeMap::new();
    };
    let path = dir.join(crate::settings::FILE_NAME);
    match crate::settings::SettingsFile::load(&path) {
        Ok(file) => file.settings().chairs.clone(),
        Err(error) => {
            let Ok(text) = fs::read_to_string(&path) else {
                return BTreeMap::new();
            };
            eprintln!(
                "roomia: {} is not valid ({error:#}); using only its chairs caps",
                path.display()
            );
            chairs_from_json(&text)
        }
    }
}

/// The positive integer caps of the `chairs` object of a settings.json text.
fn chairs_from_json(text: &str) -> BTreeMap<String, usize> {
    let Ok(serde_json::Value::Object(mut root)) = serde_json::from_str(text) else {
        return BTreeMap::new();
    };
    let Some(serde_json::Value::Object(chairs)) = root.remove("chairs") else {
        return BTreeMap::new();
    };
    chairs
        .into_iter()
        .filter_map(|(agent, cap)| {
            let cap = usize::try_from(cap.as_u64()?).ok()?;
            (cap > 0).then_some((agent, cap))
        })
        .collect()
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
    let own = roomia_platform::fs::canonicalize(own).unwrap_or_else(|_| own.to_owned());
    let mut rooms = entries(dir)
        .filter(|entry| {
            entry.room.is_absolute()
                && entry.room != own
                && !is_temporary(dir, &entry.room)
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

    #[test]
    #[cfg(target_os = "linux")]
    fn an_unbound_room_key_survives_a_new_anonymous_device_number() -> Result<()> {
        let base = tempfile::tempdir()?;
        let dir = base.path().join("rooms");
        let on = |device: u64| -> Result<DirectoryId> {
            Ok(serde_json::from_value(
                serde_json::json!({ "device": device, "inode": 7 }),
            )?)
        };
        let legacy = state::path_digest(Path::new("/project/.roomia"));
        let key = |device| unbound_room_key(&dir, &legacy, &on(device)?);
        assert_eq!(key(49)?, key(50)?);

        // A key saved with the device number in it, by an earlier version.
        let saved = state::digest(&serde_json::to_vec(&("unbound room", &legacy, on(49)?))?);
        fs::create_dir_all(base.path().join("approved"))?;
        fs::write(base.path().join(format!("approved/{saved}.jsonl")), "")?;
        assert_eq!(key(49)?, saved);
        assert_eq!(key(50)?, saved);
        Ok(())
    }

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp_secs(1_800_000_000).unwrap()
    }

    fn room(dir: &Path, name: &str) -> Result<PathBuf> {
        let room = dir.join(name).join(".roomia");
        fs::create_dir_all(room.join("jobs"))?;
        Ok(roomia_platform::fs::canonicalize(&room)?)
    }

    fn me() -> Process {
        Process {
            pid: process::id(),
            birth: process_birth(process::id()),
            boot: None,
        }
    }

    fn job_record(id: &str, agent: &str, status: &str, process: Process) -> serde_json::Value {
        serde_json::json!({
            "id": id, "agent": agent, "status": status, "started": now(),
            "task": "", "pid": process.pid, "birth": process.birth,
        })
    }

    #[test]
    fn register_room_writes_the_registry_entry_format() -> Result<()> {
        let root = tempfile::tempdir()?;
        let room = room(root.path(), "new")?;
        register_room(&room, now())?;

        let path = entry_path(&directory()?, &room);
        let entry: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(
            entry,
            serde_json::json!({
                "room": room,
                "updated": now(),
                "temporary": false,
                "jobs": {},
                "seated": {},
                "spend_5h": 0,
            })
        );
        register_room(&room, now() + TimeDelta::seconds(1))?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(path)?)?,
            entry
        );
        Ok(())
    }

    #[test]
    fn enrollment_keeps_one_legacy_activity_entry_and_its_live_seat() -> Result<()> {
        use crate::room::Room;

        let root = tempfile::tempdir()?;
        let room = room(root.path(), "legacy")?;
        fs::write(room.join("sessions.json"), "{}\n")?;
        fs::write(
            room.join("jobs/job.json"),
            job_record("job", "codex", "running", me()).to_string(),
        )?;
        let dir = directory()?;
        fs::create_dir_all(&dir)?;
        let path = entry_path(&dir, &room);
        let legacy = serde_json::to_vec(&serde_json::json!({
            "room": room,
            "updated": now(),
            "jobs": { "job": me() },
            "seated": { "job": "codex" },
        }))?;
        fs::write(&path, &legacy)?;

        let opened = Room::open(&room)?;
        assert!(opened.id()?.is_none());
        register_room(&room, now() + TimeDelta::seconds(1))?;
        let id = opened.id()?.unwrap();
        assert!(dir.join("by-id").join(format!("{id}.json")).is_file());
        assert_eq!(fs::read(path)?, legacy);
        assert_eq!(entries(&dir).count(), 1);
        assert_eq!(rooms_active_since(now()), std::slice::from_ref(&room));
        assert_eq!(seated_in(&dir, root.path(), "codex"), 1);

        let copy = root.path().join("copy");
        fs::create_dir(&copy)?;
        fs::copy(room.join("sessions.json"), copy.join("sessions.json"))?;
        fs::copy(room.join("room-id"), copy.join("room-id"))?;
        assert!(register_room(&copy, now()).is_err());
        assert!(!entry_path(&dir, &copy).exists());
        Ok(())
    }

    #[test]
    fn adopts_a_room_moved_outside_roomia() -> Result<()> {
        use crate::{room::Room, room_identity::Binding};

        let root = tempfile::tempdir()?;
        let project = root.path().join("project");
        fs::create_dir(&project)?;
        let room = Room::init(project.join(".roomia"))?;
        register_room(room.path(), now())?;
        let dir = directory()?;
        let old_path = entry_path(&dir, room.path());
        assert_eq!(read_entry(&old_path).unwrap().room, room.path());

        let moved_project = root.path().join("moved");
        fs::rename(&project, &moved_project)?;
        let moved = roomia_platform::fs::canonicalize(moved_project.join(".roomia"))?;
        register_room(&moved, now() + TimeDelta::seconds(1))?;

        assert_eq!(read_entry(&old_path).unwrap().room, moved);
        assert!(!entry_path(&dir, &moved).exists());
        assert_eq!(entries(&dir).count(), 1);
        let id = Room::open(&moved)?.id()?.unwrap();
        let binding = Binding::read(&dir.join("by-id"), &id)?.unwrap();
        assert_eq!(binding.room, moved);
        assert_eq!(binding.workspace, moved);
        assert_eq!(
            key_owner(&dir, &state::path_digest(room.path()))?,
            Some(id.to_string())
        );
        Ok(())
    }

    #[test]
    fn refuses_to_adopt_a_copied_room() -> Result<()> {
        use crate::room::Room;

        let root = tempfile::tempdir()?;
        let project = root.path().join("project");
        fs::create_dir(&project)?;
        let room = Room::init(project.join(".roomia"))?;
        register_room(room.path(), now())?;
        let dir = directory()?;
        let recorded = entry_path(&dir, room.path());

        // The same marker in another folder, with the recorded folder still present.
        let copy = root.path().join("copy/.roomia");
        fs::create_dir_all(copy.join("jobs"))?;
        fs::write(copy.join("sessions.json"), "{}\n")?;
        fs::copy(room.path().join("room-id"), copy.join("room-id"))?;
        let copy = roomia_platform::fs::canonicalize(&copy)?;
        assert!(register_room(&copy, now()).is_err());
        assert_eq!(read_entry(&recorded).unwrap().room, room.path());
        assert!(!entry_path(&dir, &copy).exists());
        Ok(())
    }

    #[test]
    fn refuses_to_adopt_a_room_whose_entry_lists_a_live_job() -> Result<()> {
        use crate::room::Room;

        let root = tempfile::tempdir()?;
        let project = root.path().join("project");
        fs::create_dir(&project)?;
        let room = Room::init(project.join(".roomia"))?;
        register_room(room.path(), now())?;
        let dir = directory()?;
        let recorded = entry_path(&dir, room.path());
        state::edit_json(&recorded, |entry: &mut Entry| {
            entry.jobs.insert("job".into(), me());
            entry.seated.insert("job".into(), "codex".into());
            Ok(())
        })?;

        let moved_project = root.path().join("moved");
        fs::rename(&project, &moved_project)?;
        let moved = roomia_platform::fs::canonicalize(moved_project.join(".roomia"))?;
        assert!(register_room(&moved, now() + TimeDelta::seconds(1)).is_err());
        assert_eq!(read_entry(&recorded).unwrap().room, room.path());
        assert!(!entry_path(&dir, &moved).exists());
        Ok(())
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
    fn spend_5h_loads_as_zero_and_sums_recent_job_costs() -> Result<()> {
        // An entry written before the field existed still loads.
        let old: Entry = serde_json::from_str(r#"{"room": "/elsewhere"}"#)?;
        assert_eq!(old.spend_5h, 0);

        let dir = tempfile::tempdir()?;
        let opened = Room::init(dir.path().join("chat"))?;
        let chat = roomia_platform::fs::canonicalize(opened.path())?;
        let cost = |job: Option<&str>, tokens: u64, time: DateTime<Utc>| crate::room::CostEntry {
            time,
            agent: "codex".into(),
            account: None,
            role: None,
            model: None,
            effort: None,
            note: None,
            input_tokens: tokens,
            cached_tokens: tokens / 2,
            output_tokens: 0,
            seconds: 0.0,
            session: "session".into(),
            job: job.map(Into::into),
            metrics: Default::default(),
            session_totals: None,
        };
        opened.log_cost(cost(Some("job"), 100, now() - TimeDelta::hours(1)))?;
        opened.log_cost(cost(Some("job"), 50, now()))?;
        opened.log_cost(cost(Some("job"), 999, now() - TimeDelta::hours(6)))?;
        opened.log_cost(cost(None, 777, now()))?;
        let finished = Event::new("abcde", "codex", Status::Done, 0, None, Some(now()));
        record(&chat, &[finished], now())?;
        assert_eq!(
            read_entry(&entry_path(&directory()?, &chat))
                .unwrap()
                .spend_5h,
            150
        );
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
            boot: None,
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
                temporary: false,
                jobs: jobs
                    .into_iter()
                    .enumerate()
                    .map(|(n, process)| (format!("job{n}"), process))
                    .collect(),
                seated: BTreeMap::new(),
                spend_5h: 0,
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
            boot: None,
        };
        let entry = |room: &PathBuf, jobs: Vec<(&str, Process, Option<&str>)>| Entry {
            room: room.clone(),
            updated: Some(now()),
            temporary: false,
            jobs: jobs.iter().map(|(id, p, _)| (id.to_string(), *p)).collect(),
            seated: jobs
                .iter()
                .filter_map(|(id, _, agent)| Some((id.to_string(), (*agent)?.to_string())))
                .collect(),
            spend_5h: 0,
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
    fn temporary_rooms_are_hidden_even_when_recent_or_missing() -> Result<()> {
        use crate::{room::Room, view::RoomsIndex};

        let root = tempfile::tempdir()?;
        let regular = Room::init(root.path().join("regular"))?;
        let temporary = Room::init(root.path().join("temporary"))?;
        let checkout = room(&directory()?.with_file_name("worktrees"), "job/checkout")?;
        Room::init(&checkout)?;
        for path in [regular.path(), temporary.path(), &checkout] {
            fs::create_dir_all(path.join("jobs"))?;
            record(path, &[], now())?;
        }
        mark_temporary(&temporary)?;
        let index = RoomsIndex::read()?;
        assert_eq!(index.rooms.len(), 1);
        assert_eq!(index.rooms[0].room, regular.path());
        assert_eq!(
            other_rooms(root.path(), now(), |_| TimeDelta::hours(1)),
            [regular.path()]
        );
        fs::remove_dir_all(temporary.path())?;
        assert_eq!(RoomsIndex::read()?.rooms.len(), 1);
        let all = RoomsIndex::read_with_temporary(true)?;
        assert_eq!(all.rooms.len(), 3);
        assert_eq!(all.rooms.iter().filter(|entry| entry.temporary).count(), 2);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn pruning_previews_and_removes_only_registry_entries_for_missing_paths() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("rooms");
        assert_eq!(prune_missing_in(&dir, true)?, Pruned::default());
        assert!(!dir.exists());
        fs::create_dir(&dir)?;
        let present = room(root.path(), "present")?;
        let missing = root.path().join("missing");
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&missing, &link)?;
        for room in [&present, &missing, &link] {
            let entry = Entry {
                room: room.clone(),
                ..Entry::default()
            };
            fs::write(entry_path(&dir, room), serde_json::to_vec(&entry)?)?;
        }
        let malformed = dir.join("broken.json");
        fs::write(&malformed, b"{")?;
        let missing_entry = entry_path(&dir, &missing);
        let original = fs::read(&missing_entry)?;
        assert_eq!(
            prune_missing_in(&dir, false)?.missing,
            std::slice::from_ref(&missing)
        );
        assert_eq!(fs::read(&missing_entry)?, original);
        assert_eq!(prune_missing_in(&dir, true)?.missing, [missing]);
        assert!(!missing_entry.exists());
        assert!(entry_path(&dir, &present).is_file() && present.is_dir());
        assert!(entry_path(&dir, &link).is_file() && link.is_symlink());
        assert!(malformed.is_file());
        Ok(())
    }

    #[test]
    fn index_keeps_old_and_missing_rooms_and_counts_live_chairs() -> Result<()> {
        use crate::{
            room::Room,
            view::{RoomEntry, RoomsIndex},
        };

        let root = crate::canonical_tempdir()?;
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
            boot: None,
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
                    temporary: false,
                    project: Some("active".into()),
                    last_event: Some(old),
                    live_jobs: 3,
                    chairs_busy: 1,
                    agents: vec!["codex".into()],
                    spend_5h: 0,
                    leaders: Vec::new(),
                },
                RoomEntry {
                    room: missing,
                    exists: false,
                    temporary: false,
                    project: None,
                    last_event: Some(now()),
                    live_jobs: 0,
                    chairs_busy: 0,
                    agents: Vec::new(),
                    spend_5h: 0,
                    leaders: Vec::new(),
                },
            ]
        );
        assert_eq!(fs::read_dir(registry)?.count(), 3);
        Ok(())
    }

    #[test]
    fn reads_chair_caps_from_settings_json() {
        assert!(user_caps(None).is_empty());
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path();
        assert!(user_caps(Some(config)).is_empty());
        fs::write(
            config.join("settings.json"),
            r#"{"chairs": {"codex": 4, "local": 1}}"#,
        )
        .unwrap();
        assert_eq!(
            user_caps(Some(config)),
            BTreeMap::from([("codex".to_owned(), 4), ("local".to_owned(), 1)])
        );
    }

    /// W3: one bad key elsewhere in settings.json does not drop its chair caps.
    #[test]
    fn chair_caps_survive_a_bad_key_in_settings_json() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("settings.json"),
            r#"{"chairs": {"codex": 2, "local": 0}, "poll": {"room_mss": 5}, "nope": true}"#,
        )
        .unwrap();
        assert_eq!(
            user_caps(Some(dir.path())),
            BTreeMap::from([("codex".to_owned(), 2)])
        );
        assert_eq!(chairs_from_json("not json"), BTreeMap::new());
    }

    /// W2: the caller passes the roomia config folder, which follows XDG_CONFIG_HOME, instead
    /// of `HOME/.config/roomia`.
    #[test]
    fn jobs_read_chair_caps_from_the_config_root() {
        let source = include_str!("jobs.rs");
        assert!(
            source.contains("registry::user_caps(crate::quota::config_root().as_deref())"),
            "jobs.rs must read caps through quota::config_root"
        );
        assert!(!source.contains("registry::user_caps(env::var_os(\"HOME\")"));
    }

    /// W2 in posture.rs and statusline.rs: the user's HOME maps to quota::config_root (XDG),
    /// any other home to HOME/.config/roomia.
    #[test]
    fn config_dir_for_follows_xdg_only_for_the_real_home() {
        let fake = Path::new("/no/such/home");
        assert_eq!(
            crate::settings::config_dir_for(fake),
            fake.join(".config/roomia")
        );
        if let Some(home) = std::env::var_os("HOME") {
            assert_eq!(
                Some(crate::settings::config_dir_for(Path::new(&home))),
                crate::quota::config_root()
            );
        }
    }
}

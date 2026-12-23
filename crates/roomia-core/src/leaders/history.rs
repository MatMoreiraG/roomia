//! The latest leader session per room and account, kept after the process exits.
//!
//! Sessions are kept under `last/<room key>/`, one file per account. When a room moves, a managed
//! rename moves them with [`stage_history_move`], [`commit_history_move`] and, on failure,
//! [`rollback_history_move`]; after an external move, readers find them through the room
//! registry and [`repair_history_located`] moves them once no leader runs.

use roomia_platform::fs::FileLock as _;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::registry::RoomPaths;

use super::{Found, Record, TakeOver, canonical, private_dir, read_json, room_key, running_in};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct LastSession {
    pub room: PathBuf,
    pub account: String,
    pub program: String,
    pub workspace: PathBuf,
    pub session: Option<String>,
    pub last_used: DateTime<Utc>,
    transcript: Option<PathBuf>,
    session_store: Option<PathBuf>,
    started: DateTime<Utc>,
    run: String,
    /// The room's identity marker, when known.
    #[serde(default)]
    pub room_id: Option<String>,
}

impl LastSession {
    pub fn resume_choice(&self) -> TakeOver {
        super::resume_for(&self.program, self.session.as_deref())
    }

    /// The leader run that saved this session.
    pub fn run(&self) -> &str {
        &self.run
    }

    /// Where the program keeps this session, when roomia knows it.
    pub fn session_store(&self) -> Option<&Path> {
        self.session_store.as_deref()
    }

    /// Recheck the session before launching from a view that may have been drawn earlier. The
    /// starting folder must be inside the room's verified workspace
    /// ([`super::resolve_leader_cwd`]) when the room can be opened.
    pub fn check_resume(&self, dir: &Path) -> Result<()> {
        let paths = RoomPaths::read();
        ensure!(
            !self.is_running(&super::running_located(dir, &paths)),
            "A leader is already running. Use the take-over choices when it runs elsewhere."
        );
        let room = match paths.current(&self.room) {
            Some(location) => crate::room::Room::open_located(&location).ok(),
            None => crate::room::Room::open(&self.room).ok(),
        };
        match room {
            Some(room) => {
                super::resolve_leader_cwd(&room, Some(&self.workspace), Some(&paths))
                    .with_context(|| {
                        format!(
                            "The session's starting folder is missing or inaccessible: {}",
                            self.workspace.display()
                        )
                    })?;
            }
            // A room that cannot be opened is refused again when the leader starts.
            None => ensure!(
                self.workspace.is_dir(),
                "The session's starting folder is missing or inaccessible: {}",
                self.workspace.display()
            ),
        }
        let TakeOver::ById(id) = self.resume_choice() else {
            return Ok(());
        };
        let present = match self.program.as_str() {
            "claude" => crate::adapters::claude::leader_session_exists(
                self.transcript.as_deref(),
                self.session_store.as_deref(),
                &id,
            ),
            "copilot" => {
                crate::adapters::copilot::leader_session_exists(self.session_store.as_deref(), &id)
            }
            "agy" => {
                crate::adapters::agy::leader_session_exists(self.session_store.as_deref(), &id)
            }
            _ => Ok(true),
        }
        .context("Could not check whether the saved session exists")?;
        ensure!(
            present,
            "The saved {} session no longer exists locally.",
            self.program
        );
        Ok(())
    }

    fn is_running(&self, running: &BTreeMap<PathBuf, Vec<Found>>) -> bool {
        running.contains_key(&self.room)
            || running.values().flatten().any(|found| {
                let other = &found.record;
                self.program == other.program
                    && self.account == other.account
                    && match (&self.session, &other.session) {
                        (Some(id), Some(other_id)) => id == other_id,
                        _ => self.workspace == other.workspace,
                    }
            })
    }
}

fn room_history(dir: &Path, room: &Path) -> PathBuf {
    dir.join("last").join(room_key(room))
}

fn history_at(dir: &Path, key: &str) -> PathBuf {
    dir.join("last").join(key)
}

/// The saved session of each account for this room, most recently used first. Reads only.
pub fn sessions_for(dir: &Path, room: &Path) -> Vec<LastSession> {
    let room = canonical(room);
    let mut sessions: Vec<LastSession> = read_sessions(&room_history(dir, &room))
        .filter(|saved| saved.room == room)
        .collect();
    sessions.sort_by(|a, b| (b.last_used, &b.run).cmp(&(a.last_used, &a.run)));
    sessions
}

/// The history keys a room may have saved sessions under: its current path, and the original and
/// recorded paths the registry has for it.
fn located_keys(room: &Path, room_id: Option<&str>, paths: &RoomPaths) -> BTreeSet<String> {
    let mut keys = BTreeSet::from([room_key(room)]);
    let mut add = |location: crate::room_locator::RoomLocation| {
        keys.insert(location.room_key[..32].to_owned());
        keys.insert(room_key(&location.recorded_room));
    };
    if let Some(location) = paths.current(room) {
        add(location);
    }
    if let Some(location) = room_id
        .and_then(crate::room_identity::RoomId::parse)
        .and_then(|id| paths.locate(&id).ok())
        .filter(|location| location.room == room)
    {
        add(location);
    }
    keys
}

/// The saved session of each account for the room now at `room`, including those saved before
/// it moved, with their paths as they are now. Most recently used first; one per account and run.
pub fn sessions_for_located(
    dir: &Path,
    room: &Path,
    room_id: Option<&str>,
    paths: &RoomPaths,
) -> Vec<LastSession> {
    let room = canonical(room);
    let mut latest: BTreeMap<(String, String), LastSession> = BTreeMap::new();
    for saved in located_keys(&room, room_id, paths)
        .into_iter()
        .flat_map(|key| read_sessions(&history_at(dir, &key)))
        .filter_map(|saved| located(saved, paths))
        .filter(|saved| {
            let other_room =
                matches!((room_id, saved.room_id.as_deref()), (Some(a), Some(b)) if a != b);
            !other_room
                && (saved.room == room
                    || (room_id.is_some() && saved.room_id.as_deref() == room_id))
        })
    {
        let key = (saved.account.clone(), saved.run.clone());
        let kept = latest
            .get(&key)
            .is_some_and(|kept| kept.last_used >= saved.last_used);
        if !kept {
            latest.insert(
                key,
                LastSession {
                    room: room.clone(),
                    ..saved
                },
            );
        }
    }
    let mut sessions: Vec<LastSession> = latest.into_values().collect();
    sessions.sort_by(|a, b| (b.last_used, &b.run).cmp(&(a.last_used, &a.run)));
    sessions
}

/// Rooms with saved leader sessions, including rooms that have never had a job.
pub fn saved_rooms(dir: &Path) -> BTreeSet<PathBuf> {
    saved_in(dir).map(|saved| saved.room).collect()
}

/// Saved leader rooms mapped to their verified current paths.
pub fn saved_rooms_located(dir: &Path, paths: &RoomPaths) -> BTreeSet<PathBuf> {
    saved_in(dir)
        .filter_map(|saved| located(saved, paths).map(|saved| saved.room))
        .collect()
}

fn saved_in(dir: &Path) -> impl Iterator<Item = LastSession> + use<> {
    fs::read_dir(dir.join("last"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .flat_map(|entry| read_sessions(&entry.path()))
}

fn session_files(directory: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
}

fn read_sessions(directory: &Path) -> impl Iterator<Item = LastSession> + use<> {
    session_files(directory).filter_map(|path| read_json(&path))
}

/// The most recent room session, when it can be resumed and there is no running leader.
pub fn last_session(dir: &Path, room: &Path) -> Option<LastSession> {
    let saved = sessions_for(dir, room).into_iter().next()?;
    (!matches!(saved.resume_choice(), TakeOver::No(_)) && !saved.is_running(&running_in(dir)))
        .then_some(saved)
}

/// Read saved sessions at the current and historical keys. Return the most recent session
/// with verified room and workspace paths for resuming it from the app.
pub fn last_session_located(dir: &Path, room: &Path, paths: &RoomPaths) -> Option<LastSession> {
    let room_id = paths
        .current(&canonical(room))
        .map(|location| location.id.to_string());
    let saved = sessions_for_located(dir, room, room_id.as_deref(), paths)
        .into_iter()
        .next()?;
    (!matches!(saved.resume_choice(), TakeOver::No(_))
        && !saved.is_running(&super::running_located(dir, paths)))
    .then_some(saved)
}

fn located(mut saved: LastSession, paths: &RoomPaths) -> Option<LastSession> {
    if let Some(location) = paths.saved(&saved.room).ok()? {
        saved.workspace = location.remap_path(&saved.workspace);
        saved.transcript = saved.transcript.map(|path| location.remap_path(&path));
        saved.session_store = saved.session_store.map(|path| location.remap_path(&path));
        saved.room = location.room;
    }
    Some(saved)
}

/// Where a record's session is saved: the history of the room as the registry locates it now,
/// and the history under the recorded path when the room has moved since.
struct Target {
    history: PathBuf,
    room: PathBuf,
    previous: Option<PathBuf>,
}

fn target(dir: &Path, room: &Path) -> Target {
    let recorded = canonical(room);
    if let Ok(Some(location)) = RoomPaths::read().saved(room)
        && location.room != recorded
    {
        return Target {
            history: room_history(dir, &location.room),
            previous: Some(room_history(dir, &recorded)),
            room: location.room,
        };
    }
    Target {
        history: room_history(dir, &recorded),
        room: recorded,
        previous: None,
    }
}

fn account_file(account: &str) -> String {
    crate::state::path_digest(Path::new(account))
}

/// Lock `account_name`'s lock file in `history` (created). The lock has its own file so an atomic
/// rename of the saved session does not change which file other writers lock.
fn lock_in(history: &Path, account_name: &str) -> Result<File> {
    private_dir(history)?;
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(history.join(format!("{account_name}.lock")))?;
    lock.lock_file()?;
    Ok(lock)
}

/// Serialize changes for this account. After the room moved, the session is written under the
/// room's current key; a session still under the old key is read from there.
fn with_saved<T>(
    dir: &Path,
    record: &Record,
    update: impl FnOnce(&Path, Option<LastSession>, &Path) -> Result<T>,
) -> Result<T> {
    let target = target(dir, &record.room);
    let account = account_file(&record.account);
    let _lock = lock_in(&target.history, &account)?;
    let path = target.history.join(format!("{account}.json"));
    let previous = read_json::<LastSession>(&path).or_else(|| {
        let mut saved: LastSession =
            read_json(&target.previous.as_ref()?.join(format!("{account}.json")))?;
        saved.room.clone_from(&target.room);
        Some(saved)
    });
    update(&path, previous, &target.room)
}

fn save(path: &Path, saved: &LastSession) -> Result<()> {
    crate::room::atomic_write(path, &serde_json::to_vec_pretty(saved)?)
}

fn snapshot(
    record: &Record,
    session_store: Option<PathBuf>,
    last_used: DateTime<Utc>,
) -> LastSession {
    LastSession {
        room: canonical(&record.room),
        account: record.account.clone(),
        program: record.program.clone(),
        workspace: record.workspace.clone(),
        session: record.session.clone(),
        last_used,
        transcript: record.transcript.clone(),
        session_store,
        started: record.started,
        run: record.run.clone(),
        room_id: record.room_id.clone(),
    }
}

/// Save the session (or the program's picker entry) as soon as the leader starts.
pub fn remember_start(dir: &Path, record: &Record, session_store: Option<PathBuf>) -> Result<()> {
    with_saved(dir, record, |path, previous, room| {
        let mut saved = snapshot(record, session_store, record.started);
        saved.room = room.to_owned();
        if let Some(previous) = previous {
            if (previous.started, &previous.run) >= (record.started, &record.run) {
                return Ok(());
            }
            if previous.program == saved.program
                && previous.workspace == saved.workspace
                && previous.session == saved.session
                && previous.session_store == saved.session_store
            {
                saved.transcript = previous.transcript;
            }
        }
        save(path, &saved)
    })
}

/// The exit time is a better last-used time when this is still the account's latest run.
pub fn remember_exit(dir: &Path, record: &Record) -> Result<()> {
    with_saved(dir, record, |path, previous, _| {
        if let Some(mut saved) = previous.filter(|saved| saved.run == record.run) {
            saved.last_used = saved.last_used.max(Utc::now());
            if saved.session.is_none() && record.session.is_some() {
                saved.session = record.session.clone();
            }
            if saved.room_id.is_none() {
                saved.room_id = record.room_id.clone();
            }
            save(path, &saved)?;
        }
        Ok(())
    })
}

pub(super) fn report(
    dir: &Path,
    found: Found,
    session: &str,
    transcript: Option<&Path>,
) -> Result<bool> {
    with_saved(dir, &found.record, |path, previous, room| {
        let Some(mut record) = read_json::<Record>(&found.path) else {
            return Ok(false);
        };
        let same_session = record.session.as_deref() == Some(session);
        let transcript = transcript
            .map(|path| record.workspace.join(path))
            .or_else(|| {
                previous
                    .as_ref()
                    .filter(|saved| {
                        saved.run == record.run && saved.session.as_deref() == Some(session)
                    })
                    .and_then(|saved| saved.transcript.clone())
            })
            .or_else(|| record.transcript.clone().filter(|_| same_session));
        let changed = !same_session || record.transcript != transcript;
        record.session = Some(session.to_owned());
        record.transcript = transcript;
        let update = match &previous {
            Some(saved) if saved.run == record.run => {
                saved.session != record.session || saved.transcript != record.transcript
            }
            Some(saved) => (saved.started, &saved.run) < (record.started, &record.run),
            None => true,
        };
        if update {
            let store = previous
                .filter(|saved| saved.run == record.run)
                .and_then(|saved| saved.session_store);
            let mut saved = snapshot(&record, store, Utc::now());
            saved.room = room.to_owned();
            save(path, &saved)?;
        }
        if changed {
            crate::room::atomic_write(&found.path, &serde_json::to_vec_pretty(&record)?)?;
        }
        Ok(changed || update)
    })
}

/// What a managed rename needs to put the saved sessions back: the raw files under the old key
/// and the files that were under the new key before the move.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryMoveJournal {
    pub old_key: String,
    pub new_key: String,
    pub old_files: Vec<(String, Vec<u8>)>,
    pub new_prior_files: Vec<(String, Vec<u8>)>,
}

/// The saved-session files in `history`, as raw bytes, each read under its account lock.
fn snapshot_files(history: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut files = Vec::new();
    for path in session_files(history) {
        let (Some(name), Some(stem)) = (
            path.file_name().and_then(|name| name.to_str()),
            path.file_stem().and_then(|stem| stem.to_str()),
        ) else {
            continue;
        };
        let _lock = lock_in(history, stem)?;
        let bytes =
            fs::read(&path).with_context(|| format!("could not read {}", path.display()))?;
        files.push((name.to_owned(), bytes));
    }
    files.sort();
    Ok(files)
}

/// `path` moved from under `old` to under `new`, unless it is a program's own store in a dot
/// folder of the home folder (which a workspace at or above the home folder would contain).
fn move_path(path: &Path, roots: &[(&Path, &Path)], home: Option<&Path>) -> PathBuf {
    for (old, new) in roots {
        let Ok(relative) = path.strip_prefix(old) else {
            continue;
        };
        if let Some(home) = home
            && home.starts_with(old)
            && path
                .strip_prefix(home)
                .ok()
                .and_then(|rest| rest.components().next())
                .is_some_and(|first| first.as_os_str().to_string_lossy().starts_with('.'))
        {
            return path.to_owned();
        }
        return new.join(relative);
    }
    path.to_owned()
}

/// Before a managed rename: snapshot the saved sessions of the room at `old_room` and build them
/// as they will be at `new_room`. Run, session, start and last-used times, account and program
/// are kept; the room, its id, the workspace (to `new_verified_workspace`) and any transcript or
/// store under the old workspace or room move with it. Stores in the home folder's dot folders
/// are left alone. Nothing is written.
pub fn stage_history_move(
    dir: &Path,
    old_room: &Path,
    new_room: &Path,
    room_id: Option<&str>,
    old_workspace: Option<&Path>,
    new_verified_workspace: Option<&Path>,
) -> Result<(HistoryMoveJournal, Vec<(String, LastSession)>)> {
    let old_room = canonical(old_room);
    let old_key = room_key(&old_room);
    let new_key = room_key(new_room);
    let old_files = snapshot_files(&history_at(dir, &old_key))?;
    let new_prior_files = snapshot_files(&history_at(dir, &new_key))?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut roots: Vec<(&Path, &Path)> = Vec::new();
    let old_workspace = old_workspace.map(canonical);
    if let (Some(old), Some(new)) = (old_workspace.as_deref(), new_verified_workspace) {
        roots.push((old, new));
    }
    roots.push((old_room.as_path(), new_room));
    // The nested folder first, so a room inside its workspace keeps its own place.
    roots.sort_by_key(|(old, _)| std::cmp::Reverse(old.components().count()));
    let mut staged = Vec::new();
    for (name, bytes) in &old_files {
        let Ok(mut saved) = serde_json::from_slice::<LastSession>(bytes) else {
            continue;
        };
        if saved.room != old_room {
            continue;
        }
        saved.room = new_room.to_owned();
        if room_id.is_some() {
            saved.room_id = room_id.map(str::to_owned);
        }
        saved.workspace = move_path(&saved.workspace, &roots, None);
        saved.transcript = saved
            .transcript
            .map(|path| move_path(&path, &roots, home.as_deref()));
        saved.session_store = saved
            .session_store
            .map(|path| move_path(&path, &roots, home.as_deref()));
        staged.push((name.clone(), saved));
    }
    Ok((
        HistoryMoveJournal {
            old_key,
            new_key,
            old_files,
            new_prior_files,
        },
        staged,
    ))
}

/// After the room moved: write the staged sessions under the new key (a newer run already there
/// wins) and remove the old files.
pub fn commit_history_move(
    dir: &Path,
    journal: &HistoryMoveJournal,
    staged: &[(String, LastSession)],
) -> Result<()> {
    let history = history_at(dir, &journal.new_key);
    private_dir(&history)?;
    for (name, saved) in staged {
        let stem = name.strip_suffix(".json").unwrap_or(name);
        let _lock = lock_in(&history, stem)?;
        let path = history.join(name);
        let newer = read_json::<LastSession>(&path)
            .is_some_and(|there| (there.started, &there.run) > (saved.started, &saved.run));
        if !newer {
            save(&path, saved)?;
        }
    }
    if journal.old_key != journal.new_key {
        let old = history_at(dir, &journal.old_key);
        for (name, _) in &journal.old_files {
            let stem = name.strip_suffix(".json").unwrap_or(name);
            let _lock = lock_in(&old, stem)?;
            match fs::remove_file(old.join(name)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

/// Put the saved sessions back as the journal found them: the new key's files as they were
/// before the move, then the old key's files byte for byte.
pub fn rollback_history_move(dir: &Path, journal: &HistoryMoveJournal) -> Result<()> {
    let restore = |key: &str, files: &[(String, Vec<u8>)]| -> Result<()> {
        let history = history_at(dir, key);
        private_dir(&history)?;
        let keep: BTreeSet<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
        for path in session_files(&history) {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if !keep.contains(name) {
                fs::remove_file(&path)
                    .with_context(|| format!("could not remove {}", path.display()))?;
            }
        }
        for (name, bytes) in files {
            let stem = name.strip_suffix(".json").unwrap_or(name);
            let _lock = lock_in(&history, stem)?;
            crate::room::atomic_write(&history.join(name), bytes)?;
        }
        Ok(())
    };
    if journal.old_key != journal.new_key {
        restore(&journal.new_key, &journal.new_prior_files)?;
    }
    restore(&journal.old_key, &journal.old_files)
}

/// After an external move, once no leader of the room runs: move the saved sessions found under
/// the room's original and recorded keys to its current key. Returns how many were moved.
pub fn repair_history_located(
    dir: &Path,
    room: &crate::room::Room,
    paths: &RoomPaths,
) -> Result<usize> {
    let current = canonical(room.path());
    let Some(location) = paths.current(&current) else {
        return Ok(0);
    };
    let room_id = location.id.to_string();
    if !super::blocking_for(dir, &current, Some(&room_id), paths).is_empty() {
        return Ok(0);
    }
    let new_key = room_key(&current);
    let history = history_at(dir, &new_key);
    let mut moved = 0;
    for key in [
        location.room_key[..32].to_owned(),
        room_key(&location.recorded_room),
    ] {
        if key == new_key {
            continue;
        }
        let old = history_at(dir, &key);
        for path in session_files(&old).collect::<Vec<_>>() {
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let Some(mut saved) =
                read_json::<LastSession>(&path).and_then(|saved| located(saved, paths))
            else {
                continue;
            };
            if saved.room != current || saved.room_id.as_ref().is_some_and(|id| *id != room_id) {
                continue;
            }
            if saved.room_id.is_none() {
                saved.room_id = Some(room_id.clone());
            }
            let _old_lock = lock_in(&old, stem)?;
            let _lock = lock_in(&history, stem)?;
            let target = history.join(format!("{stem}.json"));
            let newer = read_json::<LastSession>(&target)
                .is_some_and(|there| (there.started, &there.run) > (saved.started, &saved.run));
            if !newer {
                save(&target, &saved)?;
            }
            fs::remove_file(&path)
                .with_context(|| format!("could not remove {}", path.display()))?;
            moved += 1;
        }
    }
    Ok(moved)
}

/// Delete the room's saved leader sessions: every session under its current, original and
/// recorded keys that belongs to it. Refused while a leader of the room runs. Returns how many
/// were removed; another room's session under a shared key is kept.
pub fn forget_history_located(
    dir: &Path,
    room: &crate::room::Room,
    paths: &RoomPaths,
) -> Result<usize> {
    let path = room.path();
    let room_id = room.id()?.map(|id| id.to_string());
    let room_id = room_id.as_deref();
    let blocking = super::blocking_for(dir, path, room_id, paths);
    ensure!(
        blocking.is_empty(),
        "a leader of this room still runs (PID {})",
        blocking
            .iter()
            .map(|leader| leader.pid.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let mut removed = 0;
    for key in located_keys(path, room_id, paths) {
        let history = history_at(dir, &key);
        let history = match roomia_platform::fs::canonicalize(&history) {
            Ok(history) => history,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        crate::state::external(&history, room)?;
        ensure!(
            history == history_at(&roomia_platform::fs::canonicalize(dir)?, &key),
            "leader history directory crosses a symbolic link"
        );
        for entry in fs::read_dir(&history)? {
            let file = entry?.path();
            let Some(stem) = file.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if !file.extension().is_some_and(|ext| ext == "json") {
                continue;
            }
            let _lock = lock_in(&history, stem)?;
            let ours = read_json::<LastSession>(&file).is_some_and(|saved| {
                let other_room =
                    matches!((room_id, saved.room_id.as_deref()), (Some(a), Some(b)) if a != b);
                !other_room
                    && (saved.room == path
                        || (room_id.is_some() && saved.room_id.as_deref() == room_id)
                        || located(saved, paths).is_some_and(|saved| saved.room == path))
            });
            if !ours {
                continue;
            }
            fs::remove_file(&file)
                .with_context(|| format!("could not remove {}", file.display()))?;
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(room: &Path, workspace: &Path, account: &str, program: &str, run: &str) -> Record {
        Record {
            room: room.to_owned(),
            account: account.into(),
            program: program.into(),
            pid: 0,
            birth: None,
            wrapper: 0,
            run: run.into(),
            session: None,
            transcript: None,
            workspace: workspace.to_owned(),
            started: Utc::now(),
            resumed: None,
            fork: false,
            picked: false,
            room_id: Some("room-1".into()),
        }
    }

    #[test]
    fn history_run_and_session_ids_survive_managed_and_external_moves() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = roomia_platform::fs::canonicalize(dir.path())?;
        let records = root.join("leaders");
        let old_project = root.join("old-project");
        let old_room = old_project.join(".roomia");
        fs::create_dir_all(&old_room)?;
        let old_room = roomia_platform::fs::canonicalize(&old_room)?;
        let old_project = roomia_platform::fs::canonicalize(&old_project)?;
        let home_store =
            PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/home/u".into()))
                .join(".claude/projects/x");

        let mut claude = record(&old_room, &old_project, "claude", "claude", "claude-run");
        claude.session = Some("claude-session".into());
        claude.transcript = Some(old_project.join("t.jsonl"));
        remember_start(&records, &claude, Some(home_store.clone()))?;
        let mut agy = record(&old_room, &old_project, "agy", "agy", "agy-run");
        agy.session = Some("agy-session".into());
        let agy_store = old_project.join(".agy");
        remember_start(&records, &agy, Some(agy_store))?;
        let before = snapshot_files(&room_history(&records, &old_room))?;
        assert_eq!(before.len(), 2);

        // Managed move.
        let new_project = root.join("new-project");
        let new_room = new_project.join(".roomia");
        let (journal, staged) = stage_history_move(
            &records,
            &old_room,
            &new_room,
            Some("room-1"),
            Some(&old_project),
            Some(&new_project),
        )?;
        fs::rename(&old_project, &new_project)?;
        commit_history_move(&records, &journal, &staged)?;
        let moved = sessions_for(&records, &new_room);
        assert!(sessions_for(&records, &old_room).is_empty());
        let runs: BTreeSet<_> = moved
            .iter()
            .map(|saved| (saved.run.clone(), saved.session.clone()))
            .collect();
        assert_eq!(
            runs,
            BTreeSet::from([
                ("agy-run".to_owned(), Some("agy-session".to_owned())),
                ("claude-run".to_owned(), Some("claude-session".to_owned())),
            ])
        );
        let new_project = roomia_platform::fs::canonicalize(&new_project)?;
        for saved in &moved {
            assert_eq!(saved.workspace, new_project);
            assert_eq!(saved.room_id.as_deref(), Some("room-1"));
        }
        let claude_saved = moved
            .iter()
            .find(|saved| saved.program == "claude")
            .unwrap();
        assert_eq!(claude_saved.session_store(), Some(home_store.as_path()));
        assert_eq!(
            claude_saved.transcript.as_deref(),
            Some(new_project.join("t.jsonl").as_path())
        );
        let agy_saved = moved.iter().find(|saved| saved.program == "agy").unwrap();
        assert_eq!(
            agy_saved.session_store(),
            Some(new_project.join(".agy").as_path())
        );
        assert_eq!(
            last_session(&records, &new_room).map(|saved| saved.run),
            Some(moved[0].run.clone())
        );

        // Rollback restores the old history byte for byte.
        fs::rename(&new_project, &old_project)?;
        rollback_history_move(&records, &journal)?;
        assert_eq!(snapshot_files(&room_history(&records, &old_room))?, before);
        assert!(sessions_for(&records, &new_room).is_empty());

        // An external move without a registry binding: the sessions stay under the old key and
        // a reader with the room id still finds them by their exact ids.
        let paths = RoomPaths::default();
        let found = sessions_for_located(&records, &old_room, Some("room-1"), &paths);
        assert_eq!(found.len(), 2);
        assert_eq!(
            last_session_located(&records, &old_room, &paths).map(|saved| saved.run),
            Some(found[0].run.clone())
        );
        Ok(())
    }

    #[test]
    fn a_session_saved_for_another_room_id_at_the_same_path_is_not_returned() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path().join("project").join(".roomia");
        fs::create_dir_all(&room)?;
        let room = canonical(&room);
        let mut saved = record(&room, room.parent().unwrap(), "claude", "claude", "run-1");
        saved.room_id = Some("room-a".into());
        remember_start(dir.path(), &saved, None)?;
        let paths = RoomPaths::default();

        assert!(sessions_for_located(dir.path(), &room, Some("room-b"), &paths).is_empty());
        assert_eq!(
            sessions_for_located(dir.path(), &room, Some("room-a"), &paths).len(),
            1
        );
        assert_eq!(
            sessions_for_located(dir.path(), &room, None, &paths).len(),
            1
        );
        Ok(())
    }

    #[test]
    fn a_session_saved_for_another_room_id_at_the_same_path_is_not_forgotten() -> Result<()> {
        use crate::room::Room;

        let dir = tempfile::tempdir()?;
        let room_path = dir.path().join("project").join(".roomia");
        fs::create_dir_all(&room_path)?;
        fs::write(room_path.join("sessions.json"), "{}\n")?;
        let room = Room::open(&room_path)?;
        let room_path = room.path().to_owned();
        let records = dir.path().join("leaders");
        let paths = RoomPaths::default();
        let room_a = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let room_b = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        let marker = room_path.join(crate::room_identity::MARKER);

        let mut saved = record(
            &room_path,
            room_path.parent().unwrap(),
            "claude",
            "claude",
            "run-1",
        );
        saved.room_id = Some(room_a.into());
        remember_start(&records, &saved, None)?;

        fs::write(&marker, format!("1 {room_b}\n"))?;
        assert_eq!(forget_history_located(&records, &room, &paths)?, 0);
        assert_eq!(sessions_for(&records, &room_path).len(), 1);

        fs::write(&marker, format!("1 {room_a}\n"))?;
        assert_eq!(forget_history_located(&records, &room, &paths)?, 1);
        assert!(sessions_for(&records, &room_path).is_empty());
        Ok(())
    }

    #[test]
    fn adopting_a_room_moved_outside_roomia_moves_its_saved_sessions() -> Result<()> {
        use crate::room::Room;

        let dir = tempfile::tempdir()?;
        let project = dir.path().join("project");
        fs::create_dir(&project)?;
        let room = Room::init(project.join(".roomia"))?;
        let old_room = room.path().to_owned();
        let id = room.enroll()?;
        let records = crate::leaders::directory()?;
        let workspace = old_room.parent().unwrap().to_owned();
        let mut saved = record(&old_room, &workspace, "claude", "claude", "run-1");
        saved.room_id = Some(id.to_string());
        saved.session = Some("session-1".into());
        remember_start(&records, &saved, None)?;
        assert_eq!(sessions_for(&records, &old_room).len(), 1);

        let moved_project = dir.path().join("moved");
        fs::rename(&project, &moved_project)?;
        let moved = roomia_platform::fs::canonicalize(moved_project.join(".roomia"))?;
        assert_eq!(Room::open(&moved)?.enroll()?, id);

        let found = sessions_for(&records, &moved);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].run, "run-1");
        assert_eq!(found[0].session.as_deref(), Some("session-1"));
        assert!(sessions_for(&records, &old_room).is_empty());
        Ok(())
    }
}

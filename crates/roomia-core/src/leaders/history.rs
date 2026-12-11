//! The latest leader session per room and account, kept after the process exits.

use std::{
    collections::BTreeSet,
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
}

impl LastSession {
    pub fn resume_choice(&self) -> TakeOver {
        super::resume_for(&self.program, self.session.as_deref())
    }

    /// Recheck the session before launching from a view that may have been drawn earlier.
    pub fn check_resume(&self, dir: &Path) -> Result<()> {
        ensure!(
            !self.is_running(&super::running_located(dir, &RoomPaths::read())),
            "A leader is already running. Use the take-over choices when it runs elsewhere."
        );
        ensure!(
            self.workspace.is_dir(),
            "The session's starting folder is missing or inaccessible: {}",
            self.workspace.display()
        );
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

    fn is_running(&self, running: &std::collections::BTreeMap<PathBuf, Vec<Found>>) -> bool {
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

/// The saved session of each account for this room, most recently used first. Reads only.
pub fn sessions_for(dir: &Path, room: &Path) -> Vec<LastSession> {
    let room = canonical(room);
    let mut sessions: Vec<LastSession> = read_sessions(&room_history(dir, &room))
        .filter(|saved| saved.room == room)
        .collect();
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

fn read_sessions(directory: &Path) -> impl Iterator<Item = LastSession> + use<> {
    fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| read_json(&path))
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
    let room = canonical(room);
    let mut keys = BTreeSet::from([room_key(&room)]);
    if let Some(location) = paths.current(&room) {
        keys.insert(location.room_key[..32].to_owned());
        keys.insert(room_key(&location.recorded_room));
    }
    let saved = keys
        .into_iter()
        .flat_map(|key| read_sessions(&dir.join("last").join(key)))
        .filter_map(|saved| located(saved, paths))
        .filter(|saved| saved.room == room)
        .max_by(|a, b| (a.last_used, &a.run).cmp(&(b.last_used, &b.run)))?;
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

/// Serialize changes for this account. The lock has its own file so an atomic rename of the
/// saved session does not change which file other writers lock.
fn with_saved<T>(
    dir: &Path,
    record: &Record,
    update: impl FnOnce(&Path, Option<LastSession>) -> Result<T>,
) -> Result<T> {
    let history = room_history(dir, &record.room);
    private_dir(&history)?;
    let account = crate::state::path_digest(Path::new(&record.account));
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(history.join(format!("{account}.lock")))?;
    lock.lock()?;
    let path = history.join(format!("{account}.json"));
    update(&path, read_json(&path))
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
    }
}

/// Save the session (or the program's picker entry) as soon as the leader starts.
pub fn remember_start(dir: &Path, record: &Record, session_store: Option<PathBuf>) -> Result<()> {
    with_saved(dir, record, |path, previous| {
        let mut saved = snapshot(record, session_store, record.started);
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
    with_saved(dir, record, |path, previous| {
        if let Some(mut saved) = previous.filter(|saved| saved.run == record.run) {
            saved.last_used = saved.last_used.max(Utc::now());
            if saved.session.is_none() && record.session.is_some() {
                saved.session = record.session.clone();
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
    with_saved(dir, &found.record, |path, previous| {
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
            save(path, &snapshot(&record, store, Utc::now()))?;
        }
        if changed {
            crate::room::atomic_write(&found.path, &serde_json::to_vec_pretty(&record)?)?;
        }
        Ok(changed || update)
    })
}

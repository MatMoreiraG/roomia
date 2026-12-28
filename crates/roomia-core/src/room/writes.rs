//! Provenance for room bookkeeping that can run concurrently with a read-only call.
use roomia_platform::fs::FileLock as _;
use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata},
    io,
    path::{Path, PathBuf},
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use roomia_platform::fs::{change_time, file_mode};

use crate::state::{self, UnlockOnDrop};

/// The inode (`st_ino`); 0 where the platform has none.
fn inode(meta: &Metadata) -> u64 {
    roomia_platform::fs::file_key(meta).map_or(0, |key| key.inode())
}

const APPEND_LOGS: &[&str] = &[
    "minutes.md",
    "costs.log",
    "events.jsonl",
    "vault-metrics.jsonl",
];
const REPLACED_FILES: &[&str] = &[
    "board.md",
    "leader-inbox.json",
    "card-reads.json",
    "vault-index.json",
    "sessions.json",
    "sessions.json.bak",
];
/// Room configuration roomia itself rewrites for the person (Settings, `profile set`, quota
/// limits). A rewrite through [`crate::room::atomic_write`] leaves a verified receipt the
/// audit accepts; any other change to these files stays blamed.
pub(crate) const CONFIG_FILES: &[&str] =
    &["room.toml", "routing.toml", "approvals", "approvals.json"];

fn standard_room(room: &Path) -> bool {
    room.file_name().is_some_and(|name| name == ".roomia")
}

pub(crate) fn files(room: &Path) -> impl Iterator<Item = &'static str> {
    let replaced = if standard_room(room) {
        REPLACED_FILES
    } else {
        &[]
    };
    APPEND_LOGS.iter().chain(replaced).copied()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    inode: u64,
    mode: u32,
    ctime: (i64, i64),
    digest: String,
}

impl Stamp {
    fn new(meta: &Metadata, digest: String) -> Self {
        Self {
            inode: inode(meta),
            mode: file_mode(meta),
            ctime: change_time(meta),
            digest,
        }
    }

    fn read(path: &Path, append: &[u8]) -> Result<(Option<Self>, String)> {
        let mut hash = Sha256::new();
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => Some(meta),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if let Some(meta) = &meta {
            if meta.is_file() {
                io::copy(&mut File::open(path)?, &mut hash)?;
            } else if meta.is_symlink() {
                hash.update(fs::read_link(path)?.as_os_str().as_encoded_bytes());
            }
        }
        let stamp = meta.map(|meta| Self::new(&meta, format!("{:x}", hash.clone().finalize())));
        hash.update(append);
        Ok((stamp, format!("{:x}", hash.finalize())))
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Entry {
    stamp: Option<Stamp>,
    unexplained: u64,
}

impl Entry {
    fn observe(&mut self, stamp: Option<Stamp>) -> Result<()> {
        if self.stamp != stamp {
            self.unexplained = self
                .unexplained
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("room write audit counter overflow"))?;
            self.stamp = stamp;
        }
        Ok(())
    }
}

type Journal = BTreeMap<String, Entry>;

fn lock(room: &Path) -> Result<(PathBuf, UnlockOnDrop)> {
    let directory = state::directory(&format!("room-writes/{}", state::path_digest(room)))?;
    let lock = roomia_platform::fs::open_dir_lock(&directory)?;
    lock.lock_file()?;
    Ok((directory.join("writes.json"), UnlockOnDrop(lock)))
}

fn writer_state(path: &Path) -> Result<(PathBuf, UnlockOnDrop, Journal)> {
    let room = roomia_platform::fs::canonicalize(path.parent().unwrap())?;
    let (journal_path, lock) = lock(&room)?;
    let journal = state::read_json(&journal_path)?;
    Ok((journal_path, lock, journal))
}

fn save(path: &Path, journal: &Journal) -> Result<()> {
    super::atomic_write(path, &serde_json::to_vec(journal)?)
}

pub(crate) struct Snapshot(BTreeMap<&'static str, (Option<Stamp>, u64)>);

fn state_inside_workspace(workspace: &Path) -> Result<bool> {
    let base = state::base_path()?;
    if base.starts_with(workspace) {
        return Ok(true);
    }
    let mut ancestor = base.as_path();
    while !ancestor.exists() {
        let Some(parent) = ancestor.parent() else {
            return Ok(false);
        };
        ancestor = parent;
    }
    Ok(
        roomia_platform::fs::canonicalize(ancestor).is_ok_and(|canonical| {
            let suffix = base.strip_prefix(ancestor).unwrap_or(Path::new(""));
            canonical.join(suffix).starts_with(workspace)
        }),
    )
}

impl Snapshot {
    pub(crate) fn capture(room: &Path, workspace: &Path) -> Result<Self> {
        Self::capture_names(room, workspace, files(room), true)?
            .ok_or_else(|| anyhow::anyhow!("room write audit state is inside the workspace"))
    }

    /// Captures the room's configuration files so a rewrite roomia makes itself is exempt from
    /// blame. Returns `None` when the audit state sits inside the workspace (where an agent could
    /// write it), so it never exempts a change that could be forged and never fails a call that
    /// did not audit room writes before.
    pub(crate) fn capture_config(room: &Path, workspace: &Path) -> Result<Option<Self>> {
        if state_inside_workspace(workspace)? {
            return Ok(None);
        }
        Self::capture_names(room, workspace, CONFIG_FILES.iter().copied(), false)
    }

    fn capture_names(
        room: &Path,
        workspace: &Path,
        names: impl IntoIterator<Item = &'static str>,
        require_external: bool,
    ) -> Result<Option<Self>> {
        let (journal_path, _lock) = lock(room)?;
        if journal_path.starts_with(workspace) {
            anyhow::ensure!(
                !require_external,
                "room write audit state is inside the workspace"
            );
            return Ok(None);
        }
        let mut journal: Journal = state::read_json(&journal_path)?;
        let mut snapshot = BTreeMap::new();
        for name in names {
            let entry = journal.entry(name.into()).or_default();
            entry.observe(Stamp::read(&room.join(name), &[])?.0)?;
            snapshot.insert(name, (entry.stamp.clone(), entry.unexplained));
        }
        save(&journal_path, &journal)?;
        Ok(Some(Self(snapshot)))
    }

    pub(crate) fn changed(&self, after: &Self, name: &str) -> bool {
        self.0.get(name) != after.0.get(name)
    }

    pub(crate) fn explained(&self, after: &Self, name: &str) -> bool {
        self.0
            .get(name)
            .zip(after.0.get(name))
            .is_some_and(|((before, old), (after, new))| before != after && old == new)
    }
}

pub(crate) fn append<T>(path: &Path, bytes: &[u8], write: impl FnOnce() -> Result<T>) -> Result<T> {
    if !eligible(path) {
        return write();
    }
    record(path, bytes, None, write)
}

pub(super) fn replace<T>(
    path: &Path,
    bytes: &[u8],
    file: &File,
    write: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if !journals(path) {
        return write();
    }
    record(path, bytes, Some(file.metadata()?), write)
}

/// Whether an atomic replace of `path` leaves a receipt: the bookkeeping files of a
/// standard room, and the room's configuration files in any room. A file with the same
/// name outside a room (no `room.toml` or `routing.toml` beside it) leaves no audit state.
fn journals(path: &Path) -> bool {
    let Some((room, name)) = path
        .parent()
        .zip(path.file_name().and_then(|name| name.to_str()))
    else {
        return false;
    };
    if CONFIG_FILES.contains(&name) {
        return room.join("routing.toml").is_file() || room.join("room.toml").is_file();
    }
    standard_room(room) && eligible(path)
}

fn eligible(path: &Path) -> bool {
    path.parent()
        .zip(path.file_name().and_then(|name| name.to_str()))
        .is_some_and(|(room, name)| files(room).any(|file| file == name))
}

fn record<T>(
    path: &Path,
    bytes: &[u8],
    replacement: Option<Metadata>,
    write: impl FnOnce() -> Result<T>,
) -> Result<T> {
    // Room bookkeeping still works when audit state is unavailable. An audit can
    // only exempt the write if it sees a verified receipt.
    let Ok((journal_path, _lock, mut journal)) = writer_state(path) else {
        return write();
    };
    let Some(entry) = journal.get_mut(path.file_name().unwrap().to_str().unwrap()) else {
        return write();
    };
    let Ok((before, appended)) = Stamp::read(path, if replacement.is_some() { &[] } else { bytes })
    else {
        return write();
    };
    if entry.observe(before.clone()).is_err() {
        return write();
    }
    let result = write()?;
    let Ok((after, _)) = Stamp::read(path, &[]) else {
        return Ok(result);
    };
    let verified = after.as_ref().is_some_and(|after| {
        if let Some(meta) = replacement {
            after.inode == inode(&meta)
                && after.mode == file_mode(&meta)
                && after.digest == state::digest(bytes)
        } else {
            // A Roomia append adds these exact bytes to the old content, keeping the inode and mode.
            after.mode & 0o170000 == 0o100000
                && before
                    .is_none_or(|before| before.inode == after.inode && before.mode == after.mode)
                && after.digest == appended
        }
    });
    if verified {
        entry.stamp = after;
    } else if entry.observe(after).is_err() {
        return Ok(result);
    }
    // A failed receipt must not make the caller retry a write that already succeeded.
    let _ = save(&journal_path, &journal);
    Ok(result)
}

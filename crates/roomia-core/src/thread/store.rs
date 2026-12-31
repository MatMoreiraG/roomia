//! The thread files. A thread is one JSON file, replaced atomically by one writer at a time, so a
//! reader or a restart after a crash sees it either before or after an append.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use roomia_platform::fs::FileLock as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{NewTurn, Thread, ThreadId, Turn, TurnId};
use crate::{room::atomic_write, state::UnlockOnDrop};

const DIR: &str = "threads";
const FILE: &str = "thread.json";

/// What [`Thread::append`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Appended {
    /// The turn was saved.
    New(Turn),
    /// The operation had already saved this turn, returned as it is now. Nothing was written.
    Duplicate(Turn),
}

impl Appended {
    pub fn turn(&self) -> &Turn {
        match self {
            Self::New(turn) | Self::Duplicate(turn) => turn,
        }
    }
}

/// The file, with each turn left unparsed so that one bad turn does not lose the rest.
#[derive(Serialize, Deserialize)]
struct Saved {
    id: ThreadId,
    #[serde(default)]
    created: DateTime<Utc>,
    turns: Vec<Value>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl Thread {
    /// The folder of the thread with this id.
    fn dir(room: &Path, id: &ThreadId) -> PathBuf {
        room.join(DIR).join(id.as_str())
    }

    /// The saved thread, or `None` when nothing was appended to it. Unreadable turns are left
    /// out and counted by [`Thread::unreadable`]; an unreadable file is an error.
    pub fn load(room: &Path, id: &ThreadId) -> Result<Option<Self>> {
        let path = Self::dir(room, id).join(FILE);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        };
        let thread = parse(id, &bytes).with_context(|| format!("reading {}", path.display()))?;
        Ok(Some(thread))
    }

    /// How many saved turns could not be read. They stay in the file.
    pub fn unreadable(&self) -> usize {
        self.unreadable.len()
    }

    /// Save `new` at the end of the thread, creating the thread on its first turn.
    ///
    /// An operation already in the thread saves nothing: its turn is returned, so a sender may
    /// retry after a crash. Reusing an operation for another author or text is an error.
    pub fn append(
        room: &Path,
        id: &ThreadId,
        new: NewTurn,
        now: DateTime<Utc>,
    ) -> Result<Appended> {
        let dir = Self::dir(room, id);
        fs::create_dir_all(&dir)?;
        let _lock = lock(&dir)?;

        let mut thread = Self::load(room, id)?.unwrap_or_else(|| Self {
            id: id.clone(),
            created: now,
            turns: Vec::new(),
            extra: Map::new(),
            unreadable: Vec::new(),
        });
        if let Some(turn) = thread
            .turns
            .iter()
            .find(|turn| turn.operation == new.operation)
        {
            ensure!(
                turn.author == new.author && turn.text == new.text,
                "operation {} of thread {id} already saved another turn",
                new.operation
            );
            // The first attempt may have stopped before its rename was flushed.
            sync(&dir)?;
            return Ok(Appended::Duplicate(turn.clone()));
        }
        // An unreadable turn may be this very operation: saving it again could send it twice.
        for (_, value) in &thread.unreadable {
            match value.get("operation").and_then(Value::as_str) {
                Some(operation) if operation != new.operation.as_str() => {}
                _ => bail!(
                    "thread {id} has an unreadable turn that may be operation {}",
                    new.operation
                ),
            }
        }

        let count = (thread.turns.len() + thread.unreadable.len()) as u64;
        let last = thread
            .turns
            .iter()
            .map(|turn| turn.id.0)
            .chain(
                thread
                    .unreadable
                    .iter()
                    .filter_map(|(_, value)| value.get("id")?.as_u64()),
            )
            .fold(count, u64::max);
        let turn = Turn {
            id: TurnId(last.checked_add(1).context("thread turn ids ran out")?),
            operation: new.operation,
            author: new.author,
            text: new.text,
            state: new.state,
            strict: new.strict,
            created: now,
            job: new.job,
            error: None,
            extra: Map::new(),
        };
        thread.turns.push(turn.clone());
        save(&dir, thread)?;
        Ok(Appended::New(turn))
    }

    /// Change the saved thread under its lock. `change` says whether there is anything to save.
    /// Returns whether it was saved: never for a thread nothing was appended to.
    pub(super) fn update(
        room: &Path,
        id: &ThreadId,
        change: impl FnOnce(&mut Self) -> Result<bool>,
    ) -> Result<bool> {
        let dir = Self::dir(room, id);
        if !dir.join(FILE).try_exists()? {
            return Ok(false);
        }
        let _lock = lock(&dir)?;
        let Some(mut thread) = Self::load(room, id)? else {
            return Ok(false);
        };
        let changed = change(&mut thread)?;
        if changed {
            save(&dir, thread)?;
        }
        Ok(changed)
    }
}

/// One writer at a time, until the returned lock is dropped.
fn lock(dir: &Path) -> Result<UnlockOnDrop> {
    let lock = roomia_platform::fs::open_dir_lock(dir)?;
    lock.lock_file()?;
    Ok(UnlockOnDrop(lock))
}

fn parse(id: &ThreadId, bytes: &[u8]) -> Result<Thread> {
    let saved: Saved = serde_json::from_slice(bytes)?;
    ensure!(saved.id == *id, "the file holds thread {}", saved.id);
    let mut turns = Vec::new();
    let mut unreadable = Vec::new();
    for (place, value) in saved.turns.into_iter().enumerate() {
        match Turn::deserialize(&value) {
            Ok(turn) => turns.push(turn),
            Err(_) => unreadable.push((place, value)),
        }
    }
    Ok(Thread {
        id: saved.id,
        created: saved.created,
        turns,
        extra: saved.extra,
        unreadable,
    })
}

fn save(dir: &Path, thread: Thread) -> Result<()> {
    let mut turns = thread
        .turns
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()?;
    // In file order, so each unreadable turn returns to its place.
    for (place, value) in thread.unreadable {
        turns.insert(place.min(turns.len()), value);
    }
    let saved = Saved {
        id: thread.id,
        created: thread.created,
        turns,
        extra: thread.extra,
    };
    atomic_write(&dir.join(FILE), &serde_json::to_vec_pretty(&saved)?)?;
    sync(dir)
}

/// Make the rename, and any folders just made, survive a crash too.
fn sync(dir: &Path) -> Result<()> {
    for folder in dir.ancestors().take(3) {
        roomia_platform::fs::sync_dir(folder)?;
    }
    Ok(())
}

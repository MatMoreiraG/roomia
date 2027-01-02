use super::*;
use crate::room_identity::{Binding, read_marker};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum EntryState {
    Queued,
    Resolving,
    Testing,
    Landing,
}

impl EntryState {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Resolving => "resolving",
            Self::Testing => "testing",
            Self::Landing => "landing",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum EntryRoom {
    Id(RoomId),
    Legacy(PathBuf),
}

impl EntryRoom {
    pub(super) fn for_room(room: &Room) -> Result<Self> {
        let Some(id) = room.id()? else {
            return Ok(Self::Legacy(room.path().to_owned()));
        };
        room_locator::locate(
            &id,
            room_locator::Candidates {
                room: Some(room.path()),
                workspace: Some(&room.workspace()),
            },
        )?;
        Ok(Self::Id(id))
    }

    pub(super) fn path(&self, entry: &Path) -> Result<PathBuf> {
        let id = match (self.legacy_owner(entry)?, self) {
            (Some(owner), _) => owner,
            (None, Self::Id(id)) => id.clone(),
            (None, Self::Legacy(path)) => {
                ensure!(path.is_absolute(), "invalid legacy merge queue room path");
                return Ok(path.clone());
            }
        };
        Ok(room_locator::locate(&id, room_locator::Candidates::default())?.room)
    }

    /// The registered room of an entry that names its room by path, if there is one.
    fn legacy_owner(&self, entry: &Path) -> Result<Option<RoomId>> {
        if matches!(self, Self::Id(_)) {
            return Ok(None);
        }
        // Older entries carry the original room digest in the filename. Prefer its reserved
        // owner even if the path now belongs to another room.
        entry
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.split('-').nth(1))
            .filter(|key| key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .map(|key| registry::key_owner(&registry::directory()?, key))
            .transpose()?
            .flatten()
            .map(|owner| RoomId::parse(&owner).context("invalid merge queue room owner"))
            .transpose()
    }

    /// Whether the room is known to be gone: nothing is registered under its identity, or the
    /// place it was last seen at no longer holds it and [`EntryRoom::path`] finds it nowhere
    /// else. False while that is not certain, as after an I/O error or during a rename.
    pub(super) fn is_gone(&self, entry: &Path) -> bool {
        if let Ok(location) = self.path(entry) {
            return no_room_at(&location);
        }
        let id = match (self.legacy_owner(entry), self) {
            (Ok(Some(owner)), _) => owner,
            (Ok(None), Self::Id(id)) => id.clone(),
            (Ok(None), Self::Legacy(path)) => return no_room_at(path),
            (Err(_), _) => return false,
        };
        #[cfg(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        ))]
        if room_locator::check_pending(&id).is_err() {
            return false;
        }
        let Ok(directory) = registry::identity_directory() else {
            return false;
        };
        match Binding::read(&directory, &id) {
            Ok(Some(binding)) => match read_marker(&binding.room) {
                Ok(Some(found)) => found != id,
                Ok(None) => no_room_at(&binding.room),
                Err(_) => false,
            },
            Ok(None) => true,
            Err(_) => false,
        }
    }
}

/// Whether the folder `location` is certainly no room. An error that does not say so is no answer.
pub(super) fn no_room_at(location: &Path) -> bool {
    fs::symlink_metadata(location.join("sessions.json")).is_err_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        )
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Entry {
    pub(super) room: EntryRoom,
    pub(super) id: String,
    pub(super) pid: u32,
    pub(super) birth: Option<u64>,
    /// The boot `birth` counts from; entries of older versions do not say it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) boot: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) approved_at: Option<chrono::DateTime<chrono::Utc>>,
    pub(super) state: EntryState,
    #[serde(default)]
    pub(super) candidate: Option<Candidate>,
    /// The room branch head the candidate was built on.
    #[serde(default)]
    pub(super) tested_parent: Option<String>,
    /// Retain the verification status if the process dies after moving the branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) unverified: Option<String>,
    /// The sealed job head; recovery checks whether it reached the room branch.
    pub(super) head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source: Option<MergeSource>,
    /// The paths that triggered this entry's one resolution call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) resolution: Option<Vec<String>>,
    /// How often another process took this entry over after its holder died.
    #[serde(default)]
    pub(super) recovered: u32,
    /// The job was in a batch that did not land and was left by itself, so no batch takes it again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) alone: bool,
    /// The part of a failed batch the job is in (#350 slice 6b): it shares a test run only with
    /// jobs that have the same one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) part: Option<String>,
    /// The failed batch the job was taken out of, because the failure pointed to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) blamed: Option<Blamed>,
    /// A failed batch must be followed by a verified gate before this job can move the branch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) must_test: bool,
    /// The tests that failed in the batch, which its next gate runs first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) probe: Option<test_runner::Probe>,
}

/// Why a job was taken out of a failed batch.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Blamed {
    /// The other jobs of the batch.
    pub(super) batch: Vec<String>,
    /// Their queue entries, by file name. This job waits behind them, see [`Queue::line`].
    pub(super) after: Vec<String>,
    /// What pointed at the job.
    pub(super) why: String,
}

impl Blamed {
    /// For the leader and the job's agent, once the job failed its own tests too.
    pub(super) fn note(&self) -> String {
        let batch: Vec<&str> = self.batch.iter().map(String::as_str).collect();
        format!(
            "Before that, the job failed in a merge batch with {}, where the test output pointed \
             to this job: {}",
            job_list(&batch),
            self.why
        )
    }
}

impl Entry {
    /// Writes the entry's state before the step it names.
    pub(super) fn mark(
        &mut self,
        path: &Path,
        state: EntryState,
        candidate: Option<&Candidate>,
        parent: Option<&str>,
    ) -> Result<()> {
        self.state = state;
        self.candidate = candidate.cloned();
        self.tested_parent = parent.map(str::to_owned);
        write_entry(path, self)
    }

    /// The branch the job lands on, as a full ref name. Entries of older versions do not say it;
    /// for them it is what the room checkout is on.
    pub(super) fn target(&self) -> &str {
        self.source
            .as_ref()
            .map_or("HEAD", |source| source.target.as_str())
    }

    pub(super) fn holder_alive(&self, room: &Path) -> bool {
        // An owner that gave up the entry may still hold the job's runner lock.
        if self.pid == 0 {
            return false;
        }
        let birth = jobs::birth_here(self.birth, self.boot);
        valid_id(&self.id) && jobs::runner_alive(&room.join("jobs"), &self.id, self.pid, birth)
    }
}

pub(super) fn read_entry(path: &Path) -> Result<Option<Entry>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).with_context(|| {
            format!("invalid merge queue entry {}", path.display())
        })?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn write_entry(path: &Path, entry: &Entry) -> Result<()> {
    atomic_write(path, &serde_json::to_vec_pretty(entry)?)
}

pub(super) struct Queue {
    pub(super) dir: PathBuf,
}

pub(super) struct Turn {
    pub(super) lock: UnlockOnDrop,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let _ = self.lock.0.set_len(0);
    }
}

impl Queue {
    /// Whether an entry of job `id` of this room is queued, its holder alive or dead.
    pub(super) fn has_entry(&self, room: &Room, id: &str) -> Result<bool> {
        let room_key = registry::storage_key(&registry::directory()?, room)?;
        let suffix = format!("-{room_key}-{id}.json");
        Ok(self
            .entries()?
            .iter()
            .any(|path| file_name(path).ends_with(&suffix)))
    }

    /// The queue of the room's workspace, next to the workspace lock (same state directory
    /// and key as `Workspace::lock`).
    pub(super) fn open(room: &Room) -> Result<Self> {
        let queue = Self::locate(room)?;
        fs::create_dir_all(&queue.dir)?;
        Ok(queue)
    }

    /// Locate the queue before a job is ready to take an entry, without creating it.
    pub(super) fn locate(room: &Room) -> Result<Self> {
        let directory = state::directory("workspaces")?;
        state::external(&directory, room)?;
        Self::at(room, &directory)
    }

    pub(super) fn at(room: &Room, directory: &Path) -> Result<Self> {
        let project = roomia_platform::fs::canonicalize(room.workspace())
            .context("could not resolve workspace")?;
        let key = workspace::storage_key(room, &project)?;
        Ok(Self::with_key(directory, &key))
    }

    fn with_key(directory: &Path, key: &str) -> Self {
        Self {
            dir: directory.join(format!("{key}.queue")),
        }
    }

    pub(super) fn verify_room(&self, room: &Room) -> Result<()> {
        let directory = self.dir.parent().context("merge queue has no parent")?;
        ensure!(
            Self::at(room, directory)?.dir == self.dir,
            "the workspace merge queue changed"
        );
        Ok(())
    }

    fn lock(&self) -> Result<UnlockOnDrop> {
        let file = open_lock(&self.dir.join("queue.lock"))?;
        file.lock_file()?;
        Ok(UnlockOnDrop(file))
    }

    /// The turn to work on the head entry, if no other process holds it.
    pub(super) fn try_turn(&self) -> Result<Option<Turn>> {
        // Serialize publication with the rename probe so a busy turn identifies its owner.
        let _lock = self.lock()?;
        let Some(lock) = self.try_lock_turn()? else {
            return Ok(None);
        };
        let turn = Turn { lock };
        turn.lock.0.set_len(0)?;
        write!(&turn.lock.0, "{}", process::id())?;
        Ok(Some(turn))
    }

    pub(super) fn try_lock_turn(&self) -> Result<Option<UnlockOnDrop>> {
        let file = open_lock(&self.dir.join("turn.lock"))?;
        match file.try_lock_file() {
            Ok(()) => Ok(Some(UnlockOnDrop(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    pub(super) fn append(&self, room: &Room, entry: &Entry) -> Result<PathBuf> {
        fs::create_dir_all(&self.dir)?;
        let _lock = self.lock()?;
        self.verify_room(room)?;
        let room_key = registry::storage_key(&registry::directory()?, room)?;
        let counter = self.dir.join("seq");
        let last: u64 = match fs::read_to_string(&counter) {
            Ok(text) => text
                .trim()
                .parse()
                .with_context(|| format!("invalid merge queue counter {}", counter.display()))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        let seq = last
            .checked_add(1)
            .context("merge queue counter overflow")?;
        atomic_write(&counter, seq.to_string().as_bytes())?;
        let path = self
            .dir
            .join(format!("{seq:020}-{room_key}-{}.json", entry.id));
        write_entry(&path, entry)?;
        Ok(path)
    }

    /// Entry files in the order they are worked on: first in, first out, except that a job taken
    /// out of a failed batch ([`Entry::blamed`]) comes right behind the last job of that batch
    /// that is still queued.
    pub(super) fn line(&self) -> Result<Vec<PathBuf>> {
        let entries = self.entries()?;
        let names: BTreeSet<String> = entries.iter().map(|path| file_name(path)).collect();
        let mut line: Vec<(String, bool, PathBuf)> = entries
            .into_iter()
            .map(|path| {
                let name = file_name(&path);
                let entry = read_entry(&path).ok().flatten();
                match Self::deferred_to(&name, entry.as_ref(), &names) {
                    Some(last) => (last, true, path),
                    None => (name, false, path),
                }
            })
            .collect();
        line.sort();
        Ok(line.into_iter().map(|(_, _, path)| path).collect())
    }

    /// The entry that the one called `name` waits behind in [`Queue::line`], if any.
    fn deferred_to(name: &str, entry: Option<&Entry>, names: &BTreeSet<String>) -> Option<String> {
        entry?
            .blamed
            .as_ref()?
            .after
            .iter()
            .filter(|other| other.as_str() > name && names.contains(other.as_str()))
            .max()
            .cloned()
    }

    /// The first entry of [`Queue::line`], with what it holds if it can be read. It reads entry
    /// files only up to the first that waits behind no other, so a waiting process can poll it.
    pub(super) fn first(&self) -> Result<Option<(PathBuf, Option<Entry>)>> {
        let entries = self.entries()?;
        let names: BTreeSet<String> = entries.iter().map(|path| file_name(path)).collect();
        // The earliest of the entries seen so far that wait behind a later one.
        let mut deferred: Option<(String, PathBuf, Option<Entry>)> = None;
        for path in entries {
            let name = file_name(&path);
            // No entry from here on can come before it: none sorts ahead of its own name.
            if deferred.as_ref().is_some_and(|(last, ..)| *last < name) {
                break;
            }
            let entry = read_entry(&path).ok().flatten();
            let Some(last) = Self::deferred_to(&name, entry.as_ref(), &names) else {
                return Ok(Some((path, entry)));
            };
            if deferred
                .as_ref()
                .is_none_or(|(best, other, _)| (&last, &path) < (best, other))
            {
                deferred = Some((last, path, entry));
            }
        }
        Ok(deferred.map(|(_, path, entry)| (path, entry)))
    }

    /// Entry files by sequence number. [`Queue::line`] is the order they are worked on.
    pub(super) fn entries(&self) -> Result<Vec<PathBuf>> {
        let mut entries = Vec::new();
        let directory = match fs::read_dir(&self.dir) {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(entries),
            Err(error) => return Err(error.into()),
        };
        for item in directory {
            let item = item?;
            let name = item.file_name();
            if name.to_str().is_some_and(|name| {
                name.ends_with(".json") && name.starts_with(|c: char| c.is_ascii_digit())
            }) {
                entries.push(item.path());
            }
        }
        entries.sort();
        Ok(entries)
    }

    pub(super) fn remove(&self, path: &Path) -> Result<()> {
        let _lock = self.lock()?;
        match fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Removes the entry of a waiting job that was cancelled. False while the entry says that a
    /// batch is landing the job: it stays until the batch has landed or put it back. Like
    /// [`Queue::rewrite`] under the queue lock, so the batch cannot pass that point meanwhile.
    pub(super) fn withdraw(&self, path: &Path) -> Result<bool> {
        let _lock = self.lock()?;
        if let Ok(Some(entry)) = read_entry(path)
            && entry.state == EntryState::Landing
        {
            return Ok(false);
        }
        match fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(true),
        }
    }

    /// Saves what `change` makes of another process's entry, unless the entry is gone or cannot
    /// be read, or `change` returns false. Returns whether it was saved. The queue lock keeps an
    /// entry its own process removes meanwhile from coming back.
    pub(super) fn rewrite(
        &self,
        path: &Path,
        change: impl FnOnce(&mut Entry) -> bool,
    ) -> Result<bool> {
        let _lock = self.lock()?;
        let Ok(Some(mut entry)) = read_entry(path) else {
            return Ok(false);
        };
        if !change(&mut entry) {
            return Ok(false);
        }
        let seen = fs::metadata(path).and_then(|meta| meta.modified());
        write_entry(path, &entry)?;
        // Only its owner's writes say that the owner was alive.
        if let Ok(seen) = seen {
            touch(path, seen);
        }
        Ok(true)
    }
}

/// Fences appending and acquiring the turn for the duration of a managed move. The same
/// directory and lock inodes will be used when the workspace is opened at its new path.
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn guard_rename(base: &Path, key: &str) -> Result<(UnlockOnDrop, UnlockOnDrop)> {
    let directory = base.join("workspaces");
    fs::create_dir_all(&directory)?;
    let queue = Queue::with_key(&roomia_platform::fs::canonicalize(&directory)?, key);
    fs::create_dir_all(&queue.dir)?;
    ensure!(
        roomia_platform::fs::canonicalize(&queue.dir)? == queue.dir,
        "invalid merge queue directory {}",
        queue.dir.display()
    );
    let gate = open_lock(&queue.dir.join("queue.lock"))?;
    gate.try_lock_file()
        .context("the merge queue is updating its FIFO")?;
    let gate = UnlockOnDrop(gate);
    if let Some(turn) = queue.try_lock_turn()? {
        return Ok((turn, gate));
    }
    let pid = fs::read_to_string(queue.dir.join("turn.lock"))?
        .parse::<u32>()
        .ok()
        .or_else(|| {
            // Older turn holders only recorded ownership on the active entry.
            queue.entries().ok()?.iter().find_map(|path| {
                let entry = read_entry(path).ok()??;
                (entry.pid != 0 && entry.state != EntryState::Queued).then_some(entry.pid)
            })
        });
    if let Some(pid) = pid {
        bail!("rename deferred while merge queue process PID {pid} holds the landing turn");
    }
    bail!(
        "rename deferred while the merge queue landing turn is held at {}",
        queue.dir.display()
    );
}

/// Upgrade path records while the FIFO is frozen, keeping their filenames and all other fields.
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn prepare_rename<'a>(
    base: &Path,
    workspace_key: &str,
    locations: impl Iterator<Item = &'a room_locator::RoomLocation>,
) -> Result<Vec<room_locator::journal::FileEdit>> {
    use room_locator::journal::FileEdit;

    let locations: std::collections::BTreeMap<_, _> = locations
        .map(|location| (location.recorded_room.as_path(), location))
        .collect();
    let directory = roomia_platform::fs::canonicalize(base.join("workspaces"))?;
    let queue = Queue::with_key(&directory, workspace_key);
    let batch = batch::path(&queue);
    ensure!(
        !batch.try_exists()?,
        "rename deferred: the merge batch in {} was interrupted, and the next merge in this \
         workspace has to recover it first",
        batch.display()
    );
    let mut edits = Vec::new();
    for path in queue.entries()? {
        let before = FileEdit::read(&path)?;
        let mut record: Value = serde_json::from_slice(&before)
            .with_context(|| format!("reading merge queue entry {}", path.display()))?;
        if let EntryRoom::Legacy(room) = serde_json::from_value(record["room"].clone())?
            && let Some(location) = locations.get(room.as_path())
        {
            record["room"] = serde_json::to_value(&location.id)?;
            edits.push(FileEdit::new(
                location,
                &path,
                &before,
                serde_json::to_vec_pretty(&record)?,
            )?);
        }
    }
    Ok(edits)
}

/// Removes the entry however processing ends (a crash leaves it for recovery).
pub(super) struct EntryGuard<'a> {
    pub(super) queue: &'a Queue,
    pub(super) path: PathBuf,
    pub(super) keep: bool,
}

impl Drop for EntryGuard<'_> {
    fn drop(&mut self) {
        if !self.keep {
            let _ = self.queue.remove(&self.path);
        }
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests;

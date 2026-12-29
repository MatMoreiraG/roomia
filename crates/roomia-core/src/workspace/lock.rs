use super::*;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    Shared,
    Exclusive,
}

pub(crate) fn acquire(file: &File, access: Access) -> Result<()> {
    if !jobs::cancellable() {
        match access {
            Access::Exclusive => file.lock_file()?,
            Access::Shared => file.lock_file_shared()?,
        }
        return Ok(());
    }
    loop {
        jobs::check_cancelled()?;
        match try_acquire(file, access) {
            Ok(()) => return jobs::check_cancelled(),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(20)),
            Err(error) => return Err(error.into()),
        }
    }
}

pub(super) fn try_acquire(file: &File, access: Access) -> Result<(), TryLockError> {
    match access {
        Access::Exclusive => file.try_lock_file(),
        Access::Shared => file.try_lock_file_shared(),
    }
}

pub(super) fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

// The gate serializes lock acquisition and holder publication. Each record is
// locked while its owner is alive, so a killed runner leaves no live holder.
struct Holder {
    gate: File,
    path: PathBuf,
    lease: UnlockOnDrop,
}

impl Holder {
    fn active_in(directory: &Path, reap: bool) -> Result<String> {
        let mut labels = BTreeSet::new();
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound && !reap => {
                return Ok("the workspace lock".into());
            }
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let path = entry?.path();
            let file = match File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound && !reap => continue,
                Err(error) => return Err(error.into()),
            };
            match file.try_lock_file_shared() {
                Ok(()) if reap => {
                    file.unlock_file()?;
                    fs::remove_file(&path)?;
                }
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => match fs::read_to_string(&path) {
                    Ok(label) => {
                        labels.insert(label);
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound && !reap => {}
                    Err(error) => return Err(error.into()),
                },
                Err(error) => return Err(error.into()),
            }
        }
        Ok(if labels.is_empty() {
            "the workspace lock".into()
        } else {
            labels.into_iter().collect::<Vec<_>>().join(", ")
        })
    }
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn describe_workspace_holders(directory: &Path) -> Result<String> {
    Holder::active_in(directory, false)
}

struct WorkspaceLock {
    lock: Option<UnlockOnDrop>,
    holder: Option<Holder>,
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        if let Some(holder) = self.holder.take()
            && holder.gate.lock_file().is_ok()
        {
            let _gate = UnlockOnDrop(holder.gate);
            drop(self.lock.take());
            drop(holder.lease);
            let _ = fs::remove_file(holder.path);
        }
    }
}

pub(crate) struct Workspace {
    pub(super) root: PathBuf,
    state: PathBuf,
    pub(super) access: Access,
    _lock: WorkspaceLock,
}

impl Workspace {
    pub(crate) fn lock(room: &Room, access: Access) -> Result<Self> {
        Self::lock_with(room, access, None)
    }

    pub(crate) fn lock_for_job(
        room: &Room,
        access: Access,
        jobs: &jobs::Jobs,
        id: &str,
    ) -> Result<Self> {
        Self::lock_with(room, access, Some((jobs, id)))
    }

    fn lock_with(room: &Room, access: Access, job: Option<(&jobs::Jobs, &str)>) -> Result<Self> {
        let location = WorkspaceState::resolve(room)?;
        let file = open_lock(&location.path.with_extension("lock"))?;
        let verify = || location.verify_room(room);
        let lock = if let Some((jobs, id)) = job {
            Self::acquire_for_job(file, &location.path, room, access, jobs, id, verify)?
        } else {
            acquire(&file, access)?;
            let lock = UnlockOnDrop(file);
            verify()?;
            WorkspaceLock {
                lock: Some(lock),
                holder: None,
            }
        };
        state::edit_json(
            &location.path.with_extension("writer-generation"),
            |generation: &mut u64| {
                *generation = generation
                    .checked_add(1)
                    .context("workspace writer counter overflow")?;
                Ok(())
            },
        )?;
        Ok(Self {
            root: location.root,
            state: location.path,
            access,
            _lock: lock,
        })
    }

    fn acquire_for_job(
        file: File,
        state: &Path,
        room: &Room,
        access: Access,
        jobs: &jobs::Jobs,
        id: &str,
        verify: impl Fn() -> Result<()>,
    ) -> Result<WorkspaceLock> {
        let label = jobs
            .workspace_label(id, room)
            .context("workspace job has no chair")?;
        let directory = state.with_extension("holders");
        fs::create_dir_all(&directory)?;
        let mut previous = None;
        loop {
            if jobs::cancellable() {
                jobs::check_cancelled()?;
            }
            let gate = open_lock(&state.with_extension("holders.lock"))?;
            acquire(&gate, Access::Exclusive)?;
            let gate = UnlockOnDrop(gate);
            match try_acquire(&file, access) {
                Ok(()) => {
                    let lock = UnlockOnDrop(file);
                    verify()?;
                    let key = registry::storage_key(&registry::directory()?, room)?;
                    let path = directory.join(format!("{key}-{id}"));
                    Holder::active_in(&directory, true)?;
                    let lease = open_lock(&path)?;
                    lease.lock_file()?;
                    let mut lease = UnlockOnDrop(lease);
                    lease.0.set_len(0)?;
                    lease.0.write_all(label.as_bytes())?;
                    let holder_gate = gate.0.try_clone()?;
                    if let Err(error) = jobs.start_workspace_run(id) {
                        drop(lease);
                        let _ = fs::remove_file(&path);
                        return Err(error);
                    }
                    let holder = Holder {
                        gate: holder_gate,
                        path,
                        lease,
                    };
                    return Ok(WorkspaceLock {
                        lock: Some(lock),
                        holder: Some(holder),
                    });
                }
                Err(TryLockError::WouldBlock) => {
                    verify()?;
                    let holder = Holder::active_in(&directory, true)?;
                    if previous.as_ref() != Some(&holder) {
                        jobs.wait_for_workspace(id, &holder)?;
                        previous = Some(holder);
                    }
                }
                Err(error) => return Err(error.into()),
            }
            drop(gate);
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub(crate) fn start(&self, room: &Room, id: &str) -> Result<Call<'_>> {
        let (key, before) = if self.access == Access::Shared {
            let room_key = registry::storage_key(&registry::directory()?, room)?;
            self.update(true, |ledger, snapshot| {
                let snapshot =
                    snapshot.context("could not capture workspace before shared call")?;
                ledger.observe(&snapshot, &self.root);
                let serial = ledger.next;
                ledger.next = serial
                    .checked_add(1)
                    .context("workspace call counter overflow")?;
                let key = format!("{room_key}:{id}:{serial}");
                if let Some(label) = jobs::Jobs::new(room).workspace_label(id, room) {
                    ledger.labels.insert(key.clone(), label);
                }
                let overlapped = !ledger.calls.is_empty();
                for call in &mut ledger.calls {
                    call.overlapped = true;
                }
                ledger.calls.push(Participant {
                    key: key.clone(),
                    id: id.into(),
                    pid: process::id(),
                    birth: jobs::process_birth(process::id()),
                    boot: jobs::current_boot(),
                    finished: false,
                    overlapped,
                    own: Paths::new(),
                    own_commits: Paths::new(),
                    ambiguous: BTreeMap::new(),
                });
                Ok((key, Some(snapshot)))
            })?
        } else {
            (String::new(), self.capture().ok())
        };
        Ok(Call {
            workspace: self,
            key,
            before,
        })
    }

    pub(super) fn capture(&self) -> io::Result<WorkspaceDiff> {
        let directory = self.state.parent().expect("workspace state directory");
        WorkspaceDiff::capture(&self.root, directory.strip_prefix(&self.root).ok())
    }

    pub(super) fn update<T>(
        &self,
        cancellable: bool,
        apply: impl FnOnce(&mut Ledger, io::Result<WorkspaceDiff>) -> Result<T>,
    ) -> Result<T> {
        let file = open_lock(&self.state.with_extension("tracking.lock"))?;
        if cancellable {
            acquire(&file, Access::Exclusive)?;
        } else {
            file.lock_file()?;
        }
        let _guard = UnlockOnDrop(file);
        let path = self.state.with_extension("json");
        let mut ledger: Ledger = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                warn_corrupt(&path, None, "invalid workspace tracking record");
                Ledger::default()
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ledger::default(),
            Err(error) => return Err(error.into()),
        };
        ledger.reap();
        let result = apply(&mut ledger, self.capture())?;
        if ledger.calls.is_empty() {
            ledger.snapshot = None;
            ledger.pending.clear();
            ledger.labels.clear();
        }
        atomic_write(&path, &serde_json::to_vec(&ledger)?)?;
        Ok(result)
    }
}

/// The workspace namespace shared by the lease, merge queue, and integration checkout.
pub(crate) fn storage_key(room: &Room, canonical: &Path) -> Result<String> {
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    {
        workspace_binding(room, canonical).map(|(key, _)| key)
    }
    #[cfg(not(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    )))]
    {
        let _ = room;
        Ok(state::path_digest(canonical))
    }
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
fn workspace_binding(
    room: &Room,
    canonical: &Path,
) -> Result<(String, crate::room_identity::DirectoryId)> {
    room.verify_directory()?;
    let directory_id = room.verify_workspace(canonical)?;
    let key = crate::room_locator::workspace_key(&state::base_path()?, canonical, &directory_id)?;
    Ok((key, directory_id))
}

pub(super) struct WorkspaceState {
    pub(super) root: PathBuf,
    pub(super) path: PathBuf,
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    directory_id: crate::room_identity::DirectoryId,
}

impl WorkspaceState {
    pub(super) fn resolve(room: &Room) -> Result<Self> {
        let root = roomia_platform::fs::canonicalize(room.workspace())
            .context("could not resolve workspace")?;
        let directory = state::directory("workspaces")?;
        ensure!(
            !directory.starts_with(room.path()),
            "workspace locks must be outside the room"
        );
        #[cfg(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        ))]
        {
            let (key, directory_id) = workspace_binding(room, &root)?;
            Ok(Self {
                root,
                path: directory.join(key),
                directory_id,
            })
        }
        #[cfg(not(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        )))]
        Ok(Self {
            path: directory.join(state::path_digest(&root)),
            root,
        })
    }

    fn verify_room(&self, _room: &Room) -> Result<()> {
        #[cfg(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        ))]
        {
            _room.verify_directory()?;
            ensure!(
                self.is_current()?,
                "workspace changed at {}",
                self.root.display()
            );
        }
        Ok(())
    }

    pub(super) fn is_current(&self) -> Result<bool> {
        #[cfg(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        ))]
        {
            let Some((root, id)) = crate::room_locator::directory_at(&self.root, false)? else {
                return Ok(false);
            };
            if id != self.directory_id {
                return Ok(false);
            }
            let key = crate::room_locator::workspace_key(&state::base_path()?, &root, &id)?;
            Ok(self
                .path
                .file_name()
                .is_some_and(|name| name == key.as_str()))
        }
        #[cfg(not(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        )))]
        Ok(true)
    }
}

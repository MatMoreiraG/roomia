use super::*;

pub(super) struct Store {
    pub(super) identities: PathBuf,
    pub(super) root: PathBuf,
    pub(super) journals: PathBuf,
}

impl Store {
    pub(super) fn new(identities: PathBuf) -> Result<Self> {
        let root = identities
            .parent()
            .and_then(Path::parent)
            .context("invalid identity directory")?
            .to_owned();
        let journals = root.join("renames");
        Ok(Self {
            identities,
            root,
            journals,
        })
    }

    pub(super) fn lock(&self) -> Result<UnlockOnDrop> {
        create_directory(&self.journals)?;
        try_lock(&self.journals.join("transaction.lock"))
    }

    pub(super) fn markers(&self, before: &Binding) -> [PathBuf; 2] {
        [
            self.journals.join("by-room").join(before.id.to_string()),
            self.journals
                .join("by-workspace")
                .join(&before.workspace_key),
        ]
    }

    pub(super) fn journal(&self, operation: &str) -> PathBuf {
        self.journals.join(format!("{operation}.json"))
    }

    pub(super) fn operation_markers(
        &self,
        journal: &Journal,
        location: &RoomLocation,
    ) -> Vec<PathBuf> {
        let mut markers = Vec::from(self.markers(&journal.before));
        if let Some(shared) = &journal.shared {
            markers.extend(shared.peers.iter().map(|peer| {
                self.journals
                    .join("by-room")
                    .join(peer.before.id.to_string())
            }));
            markers.extend([
                self.journals
                    .join("by-workspace")
                    .join(&shared.workspace_key),
                workspace_marker(&self.root, &location.recorded_workspace),
                workspace_marker(&self.root, &location.workspace),
            ]);
            // Keep the primary room marker first and deduplicate the stable key.
            let mut seen = std::collections::BTreeSet::new();
            markers.retain(|marker| seen.insert(marker.clone()));
        }
        if journal.transfer_trust.is_some() {
            markers.extend([
                trust::rename_marker(&self.root, &location.recorded_workspace),
                trust::rename_marker(&self.root, &location.workspace),
            ]);
        }
        markers
    }

    pub(super) fn binding(&self, id: &RoomId) -> PathBuf {
        self.identities.join(format!("{id}.json"))
    }

    pub(super) fn registry(&self) -> &Path {
        self.identities
            .parent()
            .expect("identity directory has a parent")
    }

    pub(super) fn registry_locks(&self) -> Result<(UnlockOnDrop, UnlockOnDrop, UnlockOnDrop)> {
        let dir = self.registry();
        let updates = open_lock_file(&registry::update_lock_path(dir))?;
        updates
            .try_lock_file()
            .context("rename registry updates are busy")?;
        let updates = UnlockOnDrop(updates);
        let prune = roomia_platform::fs::open_dir_lock(dir)?;
        prune.try_lock_file().context("rename registry is busy")?;
        let prune = UnlockOnDrop(prune);
        let identities = roomia_platform::fs::open_dir_lock(&self.identities)?;
        identities
            .try_lock_file()
            .context("room identity registry is busy")?;
        Ok((updates, prune, UnlockOnDrop(identities)))
    }

    pub(super) fn room_key(&self, location: &RoomLocation) -> Result<String> {
        let key = registry::binding_key(self.registry(), &location.room_key, &location.id)?;
        ensure!(
            key == location.room_key,
            "room {} storage key has another owner",
            location.id
        );
        Ok(key)
    }

    pub(super) fn reserve_room_key(&self, location: &RoomLocation) -> Result<()> {
        let path = registry::key_owner_path(self.registry(), &self.room_key(location)?);
        let id = location.id.to_string();
        create_directory(path.parent().context("room key has no parent")?)?;
        match read_marker_value(&path)? {
            Some(owner) => {
                ensure!(owner == id, "room storage key has a different owner");
                sync_parent(&path)?;
            }
            None => write_synced(&path, id.as_bytes())?,
        }
        Ok(())
    }

    pub(super) fn workspace_lease(&self, key: &str) -> Result<UnlockOnDrop> {
        let directory = self.root.join("workspaces");
        create_directory(&directory)?;
        let path = directory.join(format!("{key}.lock"));
        let file = open_lock_file(&path)?;
        match file.try_lock_file() {
            Ok(()) => Ok(UnlockOnDrop(file)),
            Err(TryLockError::WouldBlock) => {
                // A job writer leaves a label with its chair. A shared-checkout writer that left
                // none (an older binary, or a command outside a job) is named by its process.
                let holder = describe_workspace_holders(&path.with_extension("holders"))
                    .unwrap_or_else(|_| "the workspace lock".into());
                bail!(
                    "rename lock is busy at {} (held by {holder}{})",
                    path.display(),
                    holder_processes(&file)
                )
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn workspace_leases(
        &self,
        journal: &Journal,
        location: &RoomLocation,
    ) -> Result<Vec<UnlockOnDrop>> {
        if journal.shared.is_some() {
            return Ok(vec![self.workspace_lease(&location.workspace_key)?]);
        }
        // Older journals predate the shared workspace binding.
        let mut keys = vec![
            location.workspace_key.clone(),
            crate::state::path_digest(&location.recorded_workspace),
            crate::state::path_digest(&location.workspace),
        ];
        keys.sort_unstable();
        keys.dedup();
        keys.iter().map(|key| self.workspace_lease(key)).collect()
    }

    pub(super) fn prepare_markers(&self, journal: &Journal, location: &RoomLocation) -> Result<()> {
        for marker in self.operation_markers(journal, location) {
            let directory = marker.parent().context("operation marker has no parent")?;
            create_directory(directory)?;
            match read_marker_value(&marker)? {
                Some(id) => {
                    ensure!(id == journal.operation, "rename {id} is already pending");
                    sync_parent(&marker)?;
                }
                None => write_synced(&marker, journal.operation.as_bytes())?,
            }
        }
        Ok(())
    }

    pub(super) fn verify_markers(&self, journal: &Journal, location: &RoomLocation) -> Result<()> {
        for marker in self.operation_markers(journal, location) {
            ensure!(
                read_marker_value(&marker)?.as_deref() == Some(journal.operation.as_str()),
                "rename marker is missing or changed at {}",
                marker.display()
            );
        }
        Ok(())
    }

    pub(super) fn clear_markers(&self, journal: &Journal, location: &RoomLocation) -> Result<()> {
        let markers = self.operation_markers(journal, location);
        for marker in &markers {
            ensure!(
                read_marker_value(marker)?.is_none_or(|id| id == journal.operation),
                "rename marker belongs to another operation at {}",
                marker.display()
            );
        }
        // Release the room entry last so ordinary opens are fenced throughout cleanup.
        for marker in markers.iter().rev() {
            if read_marker_value(marker)?.is_some() {
                fs::remove_file(marker)?;
                sync_parent(marker)?;
            }
        }
        Ok(())
    }

    pub(super) fn affected(
        &self,
        primary: &Binding,
        target: &Path,
        shared: bool,
    ) -> Result<Vec<Binding>> {
        let mut peers = Vec::new();
        for entry in fs::read_dir(&self.identities)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .and_then(RoomId::parse)
            else {
                continue;
            };
            if id == primary.id {
                continue;
            }
            let other =
                Binding::read(&self.identities, &id)?.context("room binding disappeared")?;
            if shared
                && other.workspace_directory == primary.workspace_directory
                && (other.workspace == primary.workspace || other.workspace == target)
            {
                peers.push(other);
                continue;
            }
            ensure!(
                !other.workspace.starts_with(&primary.workspace)
                    && !other.room.starts_with(&primary.workspace)
                    && !other.workspace.starts_with(target)
                    && !other.room.starts_with(target),
                "workspace move also affects room {}",
                other.id
            );
        }
        peers.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        Ok(peers)
    }

    pub(super) fn check_scope(&self, location: &RoomLocation, shared: bool) -> Result<()> {
        self.check_keys(&self.room_key(location)?, &location.workspace_key, shared)?;
        for (room, workspace) in [
            (&location.recorded_room, &location.recorded_workspace),
            (&location.room, &location.workspace),
        ] {
            let room = state::path_digest(room);
            let workspace = state::path_digest(workspace);
            if room != location.room_key || workspace != location.workspace_key {
                self.check_keys(&room, &workspace, shared)?;
            }
        }
        Ok(())
    }

    fn check_keys(&self, room: &str, workspace: &str, shared: bool) -> Result<()> {
        let short = &room[..32];
        // Saved leader sessions under `leaders/last` stay readable through the frozen key, and
        // `roomia rooms rename` moves them with `leaders::commit_history_move` after the commit.
        // Old journals do not publish a stable workspace key at the destination.
        if !shared {
            for path in [
                self.root
                    .join("workspaces")
                    .join(format!("{workspace}.queue")),
                self.root
                    .join("worktrees")
                    .join(format!("{workspace}.integration")),
            ] {
                ensure!(
                    !occupied(&path)?,
                    "rename requires repair of {}",
                    path.display()
                );
            }
        }
        let prefix = format!("{short}-");
        let entries = match fs::read_dir(self.root.join("leaders")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            ensure!(
                !entry
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(prefix.as_bytes()),
                "rename requires repair of {}",
                entry.path().display()
            );
        }
        Ok(())
    }
}

pub(in crate::room_locator) fn check_pending(identities: &Path, id: &RoomId) -> Result<()> {
    let store = Store::new(identities.to_owned())?;
    let marker = store.journals.join("by-room").join(id.to_string());
    let mut operation = read_marker_value(&marker)?;
    if operation.is_none()
        && directory_has_entries(&store.journals.join("by-workspace"))?
        && let Some(binding) = Binding::read(identities, id)?
    {
        operation = read_marker_value(&store.markers(&binding)[1])?;
    }
    if let Some(operation) = operation {
        read_journal(&store, &operation).with_context(|| {
            format!("room {id} is fenced by rename {operation}; inspect its journal")
        })?;
        bail!(
            "room {id} is fenced by rename {operation}; run `roomia rooms recover-rename {operation}`"
        );
    }
    Ok(())
}

fn workspace_marker(base: &Path, workspace: &Path) -> PathBuf {
    base.join("renames/by-workspace-path")
        .join(state::path_digest(workspace))
}

pub(in crate::room_locator) fn check_workspace_pending(
    base: &Path,
    workspace: &Path,
) -> Result<()> {
    check_workspace_marker(base, &workspace_marker(base, workspace))
}

pub(in crate::room_locator) fn check_workspace_key_pending(base: &Path, key: &str) -> Result<()> {
    check_workspace_marker(base, &base.join("renames/by-workspace").join(key))
}

fn check_workspace_marker(base: &Path, marker: &Path) -> Result<()> {
    if let Some(operation) = read_marker_value(marker)? {
        let store = Store::new(base.join("rooms/by-id"))?;
        read_journal(&store, &operation).with_context(|| {
            format!("workspace is fenced by rename {operation}; inspect its journal")
        })?;
        bail!(
            "workspace is fenced by rename {operation}; run `roomia rooms recover-rename {operation}`"
        );
    }
    Ok(())
}

use super::*;

impl WorkspaceRepair {
    pub(super) fn prepare(store: &Store, source: &Path, target: &Path) -> Result<Self> {
        let slots: WorkspaceSlots = state::read_json(&workspace_slots_path(&store.root))?;
        let target = slots.get(target).cloned();
        ensure!(
            target.as_ref().is_none_or(|slot| slot.active.is_none()),
            "rename target has a workspace binding"
        );
        Ok(Self {
            source: slots.get(source).cloned(),
            target,
        })
    }

    pub(super) fn apply(
        &self,
        store: &Store,
        journal: &Journal,
        location: &RoomLocation,
        publish: bool,
    ) -> Result<()> {
        let path = workspace_slots_path(&store.root);
        let mut slots: WorkspaceSlots = state::read_json(&path)?;
        let source = slots.get(&location.recorded_workspace);
        let target = slots.get(&location.workspace);
        let desired_source = WorkspaceSlot {
            retired: true,
            active: None,
        };
        let desired_target = WorkspaceSlot {
            retired: self.target.as_ref().is_some_and(|slot| slot.retired),
            active: Some(WorkspaceOwner {
                directory: journal.before.workspace_directory.clone(),
                key: location.workspace_key.clone(),
            }),
        };
        if publish && source == Some(&desired_source) && target == Some(&desired_target) {
            return sync_parent(&path);
        }
        ensure!(
            source == self.source.as_ref() && target == self.target.as_ref(),
            "workspace binding changed after rename intent"
        );
        if publish {
            slots.insert(location.recorded_workspace.clone(), desired_source);
            slots.insert(location.workspace.clone(), desired_target);
            write_synced(&path, &serde_json::to_vec(&slots)?)?;
        }
        Ok(())
    }
}

pub(super) struct Member<'a> {
    pub(super) before: &'a Binding,
    pub(super) location: RoomLocation,
    pub(super) repairs: &'a worktree_rename::Repair,
}

impl Member<'_> {
    pub(super) fn desired(&self) -> Binding {
        Binding {
            room: self.location.room.clone(),
            workspace: self.location.workspace.clone(),
            workspace_key: self.location.workspace_key.clone(),
            room_key: self.location.room_key.clone(),
            ..self.before.clone()
        }
    }

    pub(super) fn binding_value(&self, store: &Store) -> Result<serde_json::Value> {
        let path = store.binding(&self.before.id);
        serde_json::from_reader(File::open(&path)?)
            .with_context(|| format!("reading room binding {}", path.display()))
    }
}

/// A rename preimage and replacement for a file written only after the workspace has moved.
#[derive(Deserialize, PartialEq, Serialize)]
pub(crate) struct FileEdit {
    pub(super) path: PathBuf,
    before: String,
    after: Vec<u8>,
}

impl FileEdit {
    pub(crate) fn read(path: &Path) -> Result<Vec<u8>> {
        let parent = path.parent().context("repair file has no parent")?;
        ensure!(
            roomia_platform::fs::canonicalize(parent)? == parent
                && fs::symlink_metadata(path)?.is_file(),
            "rename repair requires a regular file at {}",
            path.display()
        );
        Ok(fs::read(path)?)
    }

    pub(crate) fn new(
        location: &RoomLocation,
        path: &Path,
        before: &[u8],
        after: Vec<u8>,
    ) -> Result<Self> {
        let parent = path.parent().context("repair file has no parent")?;
        #[cfg(unix)]
        access(parent, AccessFlags::W_OK | AccessFlags::X_OK)
            .with_context(|| format!("rename repair needs write access to {}", parent.display()))?;
        #[cfg(windows)]
        tempfile::NamedTempFile::new_in(parent)
            .with_context(|| format!("rename repair needs write access to {}", parent.display()))?;
        Ok(Self {
            path: location.remap_path(path),
            before: state::digest(before),
            after,
        })
    }

    /// Returns whether the edit is still pending. The old spelling is used only before the move.
    pub(super) fn pending(&self, location: &RoomLocation, before_move: bool) -> Result<bool> {
        let path = if before_move {
            self.path.strip_prefix(&location.workspace).map_or_else(
                |_| self.path.clone(),
                |relative| location.recorded_workspace.join(relative),
            )
        } else {
            self.path.clone()
        };
        let bytes = Self::read(&path).with_context(|| format!("reading {}", path.display()))?;
        if !before_move && bytes == self.after {
            return Ok(false);
        }
        ensure!(
            state::digest(&bytes) == self.before,
            "rename repair preimage changed at {}",
            path.display()
        );
        Ok(true)
    }

    pub(super) fn install(&self) -> Result<()> {
        let parent = self.path.parent().context("repair file has no parent")?;
        let permissions = fs::symlink_metadata(&self.path)?.permissions();
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        staged.write_all(&self.after)?;
        staged.as_file().set_permissions(permissions)?;
        staged.as_file().sync_all()?;
        staged.persist(&self.path)?;
        sync_parent(&self.path)
    }
}

#[derive(Debug)]
pub struct RenameOutcome {
    pub workspace: PathBuf,
    pub repaired_worktrees: usize,
}

impl Journal {
    pub(super) fn outcome(&self, workspace: PathBuf) -> RenameOutcome {
        RenameOutcome {
            workspace,
            repaired_worktrees: self
                .worktrees
                .as_ref()
                .map_or(0, worktree_rename::Repair::count)
                + self
                    .shared
                    .iter()
                    .flat_map(|shared| &shared.peers)
                    .map(|peer| peer.worktrees.count())
                    .sum::<usize>(),
        }
    }

    pub(super) fn location(&self) -> Result<RoomLocation> {
        self.member_location(
            &self.before,
            self.shared.as_ref().map(|shared| shared.room_key.as_str()),
        )
    }

    fn member_location(&self, before: &Binding, room_key: Option<&str>) -> Result<RoomLocation> {
        let parent = before
            .workspace
            .parent()
            .context("workspace has no parent")?;
        let workspace_key = self
            .shared
            .as_ref()
            .map_or(&before.workspace_key, |shared| &shared.workspace_key);
        let room_key = room_key.unwrap_or(&before.room_key);
        ensure!(
            before.workspace.is_absolute()
                && before.workspace == self.before.workspace
                && before.workspace_directory == self.before.workspace_directory
                && before.room.is_absolute()
                && !before
                    .room
                    .components()
                    .any(|part| part == Component::ParentDir)
                && before.room.components().collect::<PathBuf>() == before.room
                && self.target.components().collect::<PathBuf>() == self.target
                && self.target.parent() == Some(parent)
                && self.target != before.workspace
                && self.target.file_name().is_some()
                && workspace_key.len() == 64
                && workspace_key.bytes().all(|byte| byte.is_ascii_hexdigit())
                && before.workspace_key.len() == 64
                && before
                    .workspace_key
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit())
                && room_key.len() == 64
                && room_key.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid journal paths or storage keys"
        );
        Ok(RoomLocation {
            id: before.id.clone(),
            recorded_room: before.room.clone(),
            recorded_workspace: before.workspace.clone(),
            room: match before.room.strip_prefix(&before.workspace) {
                Ok(relative) => self.target.join(relative),
                Err(_) if self.shared.is_some() => before.room.clone(),
                Err(_) => bail!("managed rename requires the room to be inside the workspace"),
            },
            workspace: self.target.clone(),
            room_key: room_key.to_owned(),
            workspace_key: workspace_key.clone(),
        })
    }

    pub(super) fn members<'a>(
        &'a self,
        empty: &'a worktree_rename::Repair,
    ) -> Result<Vec<Member<'a>>> {
        let mut members = vec![Member {
            before: &self.before,
            location: self.location()?,
            repairs: self.worktrees.as_ref().unwrap_or(empty),
        }];
        for peer in self.shared.iter().flat_map(|shared| &shared.peers) {
            members.push(Member {
                before: &peer.before,
                location: self.member_location(&peer.before, Some(&peer.room_key))?,
                repairs: &peer.worktrees,
            });
        }
        members.sort_unstable_by(|a, b| a.before.id.cmp(&b.before.id));
        ensure!(
            members
                .windows(2)
                .all(|pair| pair[0].before.id != pair[1].before.id),
            "duplicate room in rename journal"
        );
        Ok(members)
    }
}

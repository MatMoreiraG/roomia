//! The managed move for a cold, single-room workspace.

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use nix::{
    fcntl::{OFlag, RenameFlags, open, renameat2},
    sys::stat::Mode,
    unistd::{AccessFlags, access},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{RoomLocation, directory_at, path_config::prepare_edit, read_marker};
use crate::{
    jobs, registry,
    room::{self, Room},
    room_identity::{Binding, DirectoryId, RoomId},
    route, state, trust,
    workspace::{git_command, rename as worktree_rename},
};

const VERSION: u32 = 3;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Prepared,
    Ready,
    Moved,
    Committed,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Checkpoint {
    Intent,
    Marked,
    RoomKeyReserved,
    TrustRevoked,
    Renamed,
    Moved,
    WorktreeFileRepaired(usize),
    WorktreesVerified,
    TrustTransferred,
    RegistryPublished,
    Published,
    Committed,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u32,
    operation: String,
    phase: Phase,
    before: Binding,
    target: PathBuf,
    parent: DirectoryId,
    #[serde(default)]
    transfer_trust: Option<bool>,
    #[serde(default)]
    worktrees: Option<worktree_rename::Repair>,
}

/// A rename preimage and replacement for a file written only after the workspace has moved.
#[derive(Deserialize, Serialize)]
pub(crate) struct FileEdit {
    path: PathBuf,
    before: String,
    after: Vec<u8>,
}

impl FileEdit {
    pub(crate) fn read(path: &Path) -> Result<Vec<u8>> {
        let parent = path.parent().context("repair file has no parent")?;
        ensure!(
            parent.canonicalize()? == parent && fs::symlink_metadata(path)?.is_file(),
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
        access(parent, AccessFlags::W_OK | AccessFlags::X_OK)
            .with_context(|| format!("rename repair needs write access to {}", parent.display()))?;
        Ok(Self {
            path: location.remap_path(path),
            before: state::digest(before),
            after,
        })
    }

    /// Returns whether the edit is still pending. The old spelling is used only before the move.
    fn pending(&self, location: &RoomLocation, before_move: bool) -> Result<bool> {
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

    fn install(&self) -> Result<()> {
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
    fn outcome(&self, workspace: PathBuf) -> RenameOutcome {
        RenameOutcome {
            workspace,
            repaired_worktrees: self
                .worktrees
                .as_ref()
                .map_or(0, worktree_rename::Repair::count),
        }
    }

    fn location(&self) -> Result<RoomLocation> {
        let before = &self.before;
        let relative = before
            .room
            .strip_prefix(&before.workspace)
            .context("managed rename requires the room to be inside the workspace")?;
        let parent = before
            .workspace
            .parent()
            .context("workspace has no parent")?;
        ensure!(
            before.workspace.is_absolute()
                && before.room.components().collect::<PathBuf>() == before.room
                && self.target.components().collect::<PathBuf>() == self.target
                && self.target.parent() == Some(parent)
                && self.target != before.workspace
                && self.target.file_name().is_some()
                && before.workspace_key.len() == 64
                && before
                    .workspace_key
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit())
                && before.room_key.len() == 64
                && before.room_key.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid journal paths or storage keys"
        );
        Ok(RoomLocation {
            id: before.id.clone(),
            recorded_room: before.room.clone(),
            recorded_workspace: before.workspace.clone(),
            room: self.target.join(relative),
            workspace: self.target.clone(),
            room_key: before.room_key.clone(),
            workspace_key: before.workspace_key.clone(),
        })
    }
}

struct Store {
    identities: PathBuf,
    root: PathBuf,
    journals: PathBuf,
}

impl Store {
    fn new(identities: PathBuf) -> Result<Self> {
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

    fn lock(&self) -> Result<File> {
        create_directory(&self.journals)?;
        try_lock(&self.journals.join("transaction.lock"))
    }

    fn markers(&self, before: &Binding) -> [PathBuf; 2] {
        [
            self.journals.join("by-room").join(before.id.to_string()),
            self.journals
                .join("by-workspace")
                .join(&before.workspace_key),
        ]
    }

    fn journal(&self, operation: &str) -> PathBuf {
        self.journals.join(format!("{operation}.json"))
    }

    fn operation_markers(&self, journal: &Journal, location: &RoomLocation) -> Vec<PathBuf> {
        let mut markers = Vec::from(self.markers(&journal.before));
        if journal.transfer_trust.is_some() {
            markers.extend([
                trust::rename_marker(&self.root, &location.recorded_workspace),
                trust::rename_marker(&self.root, &location.workspace),
            ]);
        }
        markers
    }

    fn binding(&self, id: &RoomId) -> PathBuf {
        self.identities.join(format!("{id}.json"))
    }

    fn registry(&self) -> &Path {
        self.identities
            .parent()
            .expect("identity directory has a parent")
    }

    fn registry_locks(&self) -> Result<(File, File)> {
        let dir = self.registry();
        let updates = try_lock(&registry::update_lock_path(dir))?;
        let prune = open_directory(dir)?;
        lock_briefly(&prune).context("rename registry is busy")?;
        Ok((updates, prune))
    }

    fn room_key(&self, location: &RoomLocation) -> Result<String> {
        registry::binding_key(self.registry(), &location.room_key, &location.id)
    }

    fn reserve_room_key(&self, location: &RoomLocation) -> Result<()> {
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

    fn workspace_lease(&self, key: &str) -> Result<File> {
        let directory = self.root.join("workspaces");
        create_directory(&directory)?;
        try_lock(&directory.join(format!("{key}.lock")))
    }

    fn workspace_leases(&self, location: &RoomLocation) -> Result<Vec<File>> {
        let mut keys = vec![
            location.workspace_key.clone(),
            crate::state::path_digest(&location.recorded_workspace),
            crate::state::path_digest(&location.workspace),
        ];
        keys.sort_unstable();
        keys.dedup();
        keys.iter().map(|key| self.workspace_lease(key)).collect()
    }

    fn prepare_markers(&self, journal: &Journal, location: &RoomLocation) -> Result<()> {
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

    fn verify_markers(&self, journal: &Journal, location: &RoomLocation) -> Result<()> {
        for marker in self.operation_markers(journal, location) {
            ensure!(
                read_marker_value(&marker)?.as_deref() == Some(journal.operation.as_str()),
                "rename marker is missing or changed at {}",
                marker.display()
            );
        }
        Ok(())
    }

    fn clear_markers(&self, journal: &Journal, location: &RoomLocation) -> Result<()> {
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

    fn check_scope(&self, location: &RoomLocation) -> Result<()> {
        for entry in fs::read_dir(&self.identities)? {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "json")
                || path == self.binding(&location.id)
            {
                continue;
            }
            let other: Binding = serde_json::from_reader(File::open(&path)?)
                .with_context(|| format!("reading {}", path.display()))?;
            ensure!(
                other.workspace_key != location.workspace_key
                    && !other.workspace.starts_with(&location.recorded_workspace)
                    && !other.room.starts_with(&location.recorded_workspace)
                    && !other.workspace.starts_with(&location.workspace)
                    && !other.room.starts_with(&location.workspace),
                "workspace move also affects room {}",
                other.id
            );
        }
        self.check_keys(&location.room_key, &location.workspace_key)?;
        for (room, workspace) in [
            (&location.recorded_room, &location.recorded_workspace),
            (&location.room, &location.workspace),
        ] {
            let room = format!("{:x}", Sha256::digest(room.as_os_str().as_encoded_bytes()));
            let workspace = format!(
                "{:x}",
                Sha256::digest(workspace.as_os_str().as_encoded_bytes())
            );
            if room != location.room_key || workspace != location.workspace_key {
                self.check_keys(&room, &workspace)?;
            }
        }
        Ok(())
    }

    fn check_keys(&self, room: &str, workspace: &str) -> Result<()> {
        let short = &room[..32];
        for path in [
            self.root.join("leaders/last").join(short),
            self.root
                .join("workspaces")
                .join(format!("{workspace}.json")),
            self.root
                .join("workspaces")
                .join(format!("{workspace}.queue")),
            self.root
                .join("workspaces")
                .join(format!("{workspace}.holders")),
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

pub(super) fn check_pending(identities: &Path, id: &RoomId) -> Result<()> {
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

#[doc(hidden)]
pub fn rename(room: &Room, name: &str) -> Result<RenameOutcome> {
    let id = room.id()?.context("room must be enrolled before rename")?;
    start(
        &Store::new(registry::identity_directory()?)?,
        &id,
        room.path(),
        name,
        |_| {},
    )
}

fn start(
    store: &Store,
    id: &RoomId,
    room: &Path,
    name: &str,
    mut checkpoint: impl FnMut(Checkpoint),
) -> Result<RenameOutcome> {
    let mut parts = Path::new(name).components();
    ensure!(
        matches!(parts.next(), Some(Component::Normal(part)) if part == name)
            && parts.next().is_none(),
        "rename requires a single directory name"
    );
    let _transaction = store.lock()?;
    let before = Binding::read(&store.identities, id)?.context("room binding is missing")?;
    ensure!(
        before.room == room,
        "rename requires the recorded room path"
    );
    let parent_path = before
        .workspace
        .parent()
        .context("workspace has no parent")?;
    let target = parent_path.join(name);
    let parent = open_directory(parent_path)?;
    let parent_id = DirectoryId::of(&parent.metadata()?)?;
    let mut journal = Journal {
        version: VERSION,
        operation: String::new(),
        phase: Phase::Prepared,
        before,
        target,
        parent: parent_id,
        transfer_trust: Some(false),
        worktrees: None,
    };
    let location = journal.location()?;
    let _leases = store.workspace_leases(&location).or_else(|error| {
        // Report the runner if it is the reason the lease is busy.
        if location.recorded_room.join("jobs").is_dir() {
            jobs::check_rename(&location.recorded_room)?;
        }
        Err(error)
    })?;
    let _room = guard_room(&journal, &location.recorded_room)?;
    let _jobs = guard_jobs(&location.recorded_room)?;
    let _registry = store.registry_locks()?;
    ensure!(
        matches_workspace(&location.recorded_workspace, &journal)?,
        "workspace source identity changed"
    );
    ensure!(
        !occupied(&location.workspace)?,
        "rename target {} already exists",
        location.workspace.display()
    );
    ensure!(
        !store
            .root
            .canonicalize()?
            .starts_with(&location.recorded_workspace),
        "workspace contains its rename state directory"
    );
    let _trust = trust::lock_updates(&store.root)?;
    journal.transfer_trust = Some(source_trust(store, &location)?);
    for marker in store.operation_markers(&journal, &location) {
        if let Some(operation) = read_marker_value(&marker)? {
            bail!("rename {operation} is pending; run `roomia rooms recover-rename {operation}`");
        }
    }
    check_supported(store, &location, true)?;
    let mut repairs =
        worktree_rename::Repair::prepare(&store.root, &store.room_key(&location)?, &location)?;
    repairs.append_files(jobs::prepare_rename(&location)?);
    journal.worktrees = Some(repairs);
    // Check these directories while still at the source. Each file is synced when installed.
    for marker in store.operation_markers(&journal, &location) {
        create_directory(marker.parent().context("operation marker has no parent")?)?;
    }
    let mut nonce = [0_u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    journal.operation = format!("{:032x}", u128::from_ne_bytes(nonce));
    let probe = store
        .identities
        .join(format!(".rename-{}.tmp", journal.operation));
    File::create_new(&probe)?.sync_all()?;
    fs::remove_file(&probe)?;
    sync_parent(&probe)?;
    let path = store.journal(&journal.operation);
    ensure!(!occupied(&path)?, "rename operation ID is already in use");
    write_synced(&path, &serde_json::to_vec(&journal)?)?;
    checkpoint(Checkpoint::Intent);
    replay(store, &mut journal, &parent, &location, checkpoint)
}

#[doc(hidden)]
pub fn recover_rename(operation: &str) -> Result<RenameOutcome> {
    recover(&Store::new(registry::identity_directory()?)?, operation)
}

fn recover(store: &Store, operation: &str) -> Result<RenameOutcome> {
    let _transaction = store.lock()?;
    let mut journal = read_journal(store, operation)?;
    let location = journal.location()?;
    if journal.phase == Phase::Committed {
        let _trust = trust::lock_updates(&store.root)?;
        store.clear_markers(&journal, &location)?;
        return Ok(journal.outcome(location.workspace));
    }
    let _leases = store.workspace_leases(&location)?;
    let parent_path = location
        .recorded_workspace
        .parent()
        .context("workspace has no parent")?;
    let parent = open_directory(parent_path)?;
    ensure!(
        DirectoryId::of(&parent.metadata()?)? == journal.parent,
        "rename parent identity changed"
    );
    let room = if matches_workspace(&location.workspace, &journal)? {
        &location.room
    } else {
        &location.recorded_room
    };
    let _room = guard_room(&journal, room)?;
    let _jobs = guard_jobs(room)?;
    let _registry = store.registry_locks()?;
    let _trust = trust::lock_updates(&store.root)?;
    replay(store, &mut journal, &parent, &location, |_| {})
}

fn read_journal(store: &Store, operation: &str) -> Result<Journal> {
    ensure!(
        operation.len() == 32 && operation.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid rename operation ID"
    );
    let path = store.journal(operation);
    let journal: Journal = serde_json::from_reader(
        File::open(&path).with_context(|| format!("missing rename journal {}", path.display()))?,
    )
    .with_context(|| format!("invalid rename journal {}", path.display()))?;
    ensure!(
        journal.operation == operation
            && match journal.version {
                1 => true,
                2 => journal.worktrees.is_some(),
                VERSION => journal
                    .worktrees
                    .as_ref()
                    .is_some_and(worktree_rename::Repair::has_ordered_steps),
                _ => false,
            },
        "unsupported or mismatched rename journal {operation}"
    );
    journal.location()?;
    Ok(journal)
}

fn replay(
    store: &Store,
    journal: &mut Journal,
    parent: &File,
    location: &RoomLocation,
    mut checkpoint: impl FnMut(Checkpoint),
) -> Result<RenameOutcome> {
    replay_steps(store, journal, parent, location, &mut checkpoint)
        .with_context(|| format!(
            "rename {} is pending; run `roomia rooms recover-rename {}` after resolving the reported error",
            journal.operation, journal.operation
        ))?;
    Ok(journal.outcome(location.workspace.clone()))
}

fn replay_steps(
    store: &Store,
    journal: &mut Journal,
    parent: &File,
    location: &RoomLocation,
    checkpoint: &mut impl FnMut(Checkpoint),
) -> Result<()> {
    let journal_path = store.journal(&journal.operation);
    let binding_path = store.binding(&location.id);
    let expected = serde_json::to_value(&journal.before)?;
    let mut desired = expected.clone();
    desired["room"] = serde_json::to_value(&location.room)?;
    desired["workspace"] = serde_json::to_value(&location.workspace)?;
    let actual: serde_json::Value = serde_json::from_reader(File::open(&binding_path)?)?;
    ensure!(
        actual == expected || (journal.phase == Phase::Moved && actual == desired),
        "room binding changed after rename intent"
    );

    if journal.phase == Phase::Prepared {
        ensure!(
            matches_workspace(&location.recorded_workspace, journal)?,
            "workspace source identity changed"
        );
        if journal.transfer_trust.is_some() {
            journal.transfer_trust = Some(source_trust(store, location)?);
        }
        store.prepare_markers(journal, location)?;
        journal.phase = Phase::Ready;
        write_synced(&journal_path, &serde_json::to_vec(journal)?)?;
        checkpoint(Checkpoint::Marked);
    }
    store.verify_markers(journal, location)?;
    let repairs = worktree_rename::Repair::default();
    let repairs = journal.worktrees.as_ref().unwrap_or(&repairs);
    let room_key = store.room_key(location)?;
    repairs.verify_inventory(&store.root, &room_key)?;
    repairs.verify_checks()?;
    if journal.phase == Phase::Ready {
        if !matches_workspace(&location.workspace, journal)? {
            ensure!(
                matches_workspace(&location.recorded_workspace, journal)?,
                "workspace source identity changed"
            );
            check_supported(store, location, true)?;
            repairs.verify_pins(&location.recorded_workspace, &room_key)?;
            for edit in repairs.edits() {
                edit.pending(location, true)?;
            }
            store.reserve_room_key(location)?;
            checkpoint(Checkpoint::RoomKeyReserved);
            let source_trusted = source_trust(store, location)?;
            ensure!(
                !source_trusted || journal.transfer_trust == Some(true),
                "workspace trust changed after rename intent"
            );
            if journal.transfer_trust == Some(true) {
                trust::update_locked(&store.root, &location.recorded_workspace, false)?;
            }
            checkpoint(Checkpoint::TrustRevoked);
            let old = location
                .recorded_workspace
                .file_name()
                .context("workspace source has no name")?;
            let new = location
                .workspace
                .file_name()
                .context("workspace target has no name")?;
            renameat2(parent, old, parent, new, RenameFlags::RENAME_NOREPLACE)
                .context("atomic workspace rename failed")?;
            checkpoint(Checkpoint::Renamed);
        }
        // Sync even on replay, when the previous process may have died right after the syscall.
        parent.sync_all()?;
        ensure!(
            matches_workspace(&location.workspace, journal)?,
            "workspace target identity changed"
        );
        journal.phase = Phase::Moved;
        write_synced(&journal_path, &serde_json::to_vec(journal)?)?;
        checkpoint(Checkpoint::Moved);
    }

    ensure!(
        matches_workspace(&location.workspace, journal)?,
        "workspace target identity changed"
    );
    verify_room(&location.room, &journal.before)?;
    check_supported(store, location, false)?;
    repairs.verify_pins(&location.workspace, &room_key)?;
    // Check the entire batch before writing. Each file may already have been installed by
    // a previous attempt, including when the process died halfway through a single checkout.
    for edit in repairs.edits() {
        edit.pending(location, false)?;
    }
    for (index, edit) in repairs.edits().enumerate() {
        if edit.pending(location, false)? {
            edit.install()
                .with_context(|| format!("repairing {}", edit.path.display()))?;
            checkpoint(Checkpoint::WorktreeFileRepaired(index));
        } else {
            sync_parent(&edit.path)?;
        }
    }
    check_git(&location.workspace, &location.room)?;
    repairs.verify_checks()?;
    repairs.verify_repaired(&store.root, &room_key, &location.workspace)?;
    checkpoint(Checkpoint::WorktreesVerified);
    store.reserve_room_key(location)?;
    if journal.transfer_trust == Some(true) {
        trust::update_locked(&store.root, &location.workspace, true)?;
    }
    checkpoint(Checkpoint::TrustTransferred);
    if let Some((path, bytes)) = registry::prepare_rename(
        store.registry(),
        &room_key,
        &location.recorded_room,
        &location.room,
        true,
    )? {
        write_synced(&path, &bytes)?;
    } else {
        File::open(store.registry())?.sync_all()?;
    }
    checkpoint(Checkpoint::RegistryPublished);
    let actual: serde_json::Value = serde_json::from_reader(File::open(&binding_path)?)?;
    ensure!(
        actual == expected || actual == desired,
        "room binding changed before publication"
    );
    if actual == expected {
        write_synced(&binding_path, &serde_json::to_vec(&desired)?)?;
    } else {
        sync_parent(&binding_path)?;
    }
    checkpoint(Checkpoint::Published);
    journal.phase = Phase::Committed;
    write_synced(&journal_path, &serde_json::to_vec(journal)?)?;
    checkpoint(Checkpoint::Committed);
    store.clear_markers(journal, location)
}

fn source_trust(store: &Store, location: &RoomLocation) -> Result<bool> {
    let entries = trust::entries_in(&store.root)?;
    ensure!(
        !entries.contains(&location.workspace),
        "rename target already has a workspace trust entry"
    );
    Ok(entries.contains(&location.recorded_workspace))
}

fn check_supported(store: &Store, location: &RoomLocation, before_move: bool) -> Result<()> {
    store.check_scope(location)?;
    let room_key = store.room_key(location)?;
    let approvals = store
        .root
        .join("approved")
        .join(format!("{room_key}.jsonl"));
    if occupied(&approvals)? {
        ensure!(
            fs::symlink_metadata(&approvals)?.is_file(),
            "invalid backlog approval store {}",
            approvals.display()
        );
    }
    if before_move {
        registry::check_target(store.registry(), &room_key, &location.room)?;
        registry::prepare_rename(
            store.registry(),
            &room_key,
            &location.recorded_room,
            &location.room,
            false,
        )?;
        let target_key = state::path_digest(&location.room);
        if target_key != room_key {
            let count =
                worktree_rename::record_ids(&store.root.join("worktrees"), &target_key)?.len();
            ensure!(
                count == 0,
                "rename target already has {count} retained worktree records"
            );
        }
    }
    let (project, room_dir) = if before_move {
        (&location.recorded_workspace, &location.recorded_room)
    } else {
        (&location.workspace, &location.room)
    };
    jobs::check_rename(room_dir)?;
    ensure!(
        prepare_edit(room_dir, "room.toml", |text| room::rebase_workspace_config(
            text,
            location,
            before_move
        ))?
        .is_none()
            && prepare_edit(room_dir, "routing.toml", |text| route::rebase_config_dirs(
                text,
                location,
                before_move
            ))?
            .is_none(),
        "rename requires journaled config edits"
    );
    if before_move {
        check_git(project, room_dir)?;
    }
    Ok(())
}

fn check_git(project: &Path, room: &Path) -> Result<()> {
    let git = project.join(".git");
    if occupied(&git)? {
        ensure!(
            git_command(room)
                .args(["check-ignore", "-q", "--", "room-id"])
                .status()?
                .success(),
            "Git must exclude room-id"
        );
    }
    for ancestor in project.ancestors().skip(1) {
        if occupied(&ancestor.join(".git"))? {
            let output = git_command(ancestor)
                .args(["rev-parse", "--show-toplevel"])
                .env("LC_ALL", "C")
                .output()?;
            ensure!(
                !output.status.success(),
                "rename requires repair of an enclosing Git repository"
            );
            ensure!(
                output.stderr.starts_with(b"fatal: not a git repository"),
                "could not verify enclosing Git repositories"
            );
        }
    }
    Ok(())
}

fn guard_jobs(room: &Path) -> Result<File> {
    let path = room.join("jobs");
    create_directory(&path)?;
    let jobs = open_directory(&path)?;
    lock_briefly(&jobs).context("rename jobs directory is busy")?;
    Ok(jobs)
}

fn matches_workspace(path: &Path, journal: &Journal) -> Result<bool> {
    Ok(directory_at(path, false)?.is_some_and(|(_, id)| id == journal.before.workspace_directory))
}

fn guard_room(journal: &Journal, path: &Path) -> Result<File> {
    let room = open_directory(path)?;
    ensure!(
        DirectoryId::of(&room.metadata()?)? == journal.before.room_directory,
        "rename room identity changed"
    );
    lock_briefly(&room).context("rename room is busy")?;
    verify_room(path, &journal.before)?;
    Ok(room)
}

fn verify_room(path: &Path, binding: &Binding) -> Result<()> {
    ensure!(
        directory_at(path, false)?.is_some_and(|(_, id)| id == binding.room_directory)
            && read_marker(path)?.as_ref() == Some(&binding.id)
            && Room::is_initialized(path),
        "rename room identity changed"
    );
    Ok(())
}

fn occupied(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("inspecting {}", path.display())),
    }
}

fn directory_has_entries(path: &Path) -> Result<bool> {
    match fs::read_dir(path) {
        Ok(mut entries) => Ok(entries.next().transpose()?.is_some()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("reading directory {}", path.display())),
    }
}

fn read_marker_value(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(operation) => Ok(Some(operation)),
        Err(error) if error.kind() == io::ErrorKind::NotFound && !occupied(path)? => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("reading rename marker {}", path.display()))
        }
    }
}

fn open_directory(path: &Path) -> Result<File> {
    Ok(open(
        path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .with_context(|| format!("opening directory {}", path.display()))?
    .into())
}

fn create_directory(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => sync_parent(path),
        Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(path)?.is_dir() =>
        {
            sync_parent(path)
        }
        Err(error) => Err(error).with_context(|| format!("creating {}", path.display())),
    }
}

fn sync_parent(path: &Path) -> Result<()> {
    let parent = path.parent().context("path has no parent to sync")?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

/// Take the lock, waiting a short time before calling it busy. A process forked by another thread
/// holds a copy of every open descriptor until it execs, so a lock that was just released can look
/// taken for a few milliseconds.
fn lock_briefly(file: &File) -> Result<(), TryLockError> {
    const GRACE: Duration = Duration::from_millis(500);
    let deadline = Instant::now() + GRACE;
    loop {
        match file.try_lock() {
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

fn try_lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    lock_briefly(&file).with_context(|| format!("rename lock is busy at {}", path.display()))?;
    Ok(file)
}

fn write_synced(path: &Path, data: &[u8]) -> Result<()> {
    room::atomic_write(path, data)?;
    sync_parent(path)
}

#[cfg(test)]
mod tests {
    use std::{
        env,
        os::unix::fs::symlink,
        process::{Child, Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    use super::*;
    use crate::{
        merge_queue::PendingMerge,
        room_locator::{Candidates, locate_in},
        state::test_state::StateHome,
        workspace::{LeftoverState, Worktree, job_checkout, list_leftovers, recovery_for},
    };

    const CHILD: &str = "room_locator::journal::tests::rename_child";
    const RETAINED: usize = 200;
    const JOBS: [&str; 3] = ["00001", "00002", "00003"];

    fn git(path: &Path, args: &[&str]) -> Result<String> {
        let output = git_command(path).args(args).output()?;
        ensure!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn child(root: &Path, action: &str) -> Result<Child> {
        Ok(Command::new(env::current_exe()?)
            .args(["--ignored", "--exact", CHILD, "--nocapture"])
            .env("HOME", root.join("home"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("ROOM_RENAME_FIXTURE", root)
            .env("ROOM_RENAME_ACTION", action)
            .stdout(Stdio::null())
            .spawn()?)
    }

    #[test]
    #[ignore = "entry point for isolated rename subprocesses"]
    fn rename_child() -> Result<()> {
        let Some(root) = env::var_os("ROOM_RENAME_FIXTURE").map(PathBuf::from) else {
            return Ok(());
        };
        let action = env::var("ROOM_RENAME_ACTION")?;
        let old = root.join("old");
        let _state = StateHome::set(root.join("state"));
        let identities = root.join("state/roomia/rooms/by-id");
        if action.starts_with("init") {
            init_fixture(&root, &action)?;
            return Ok(());
        }
        let room = Room::open(old.join(".roomia"))?;
        let id = room.id()?.context("fixture has no ID")?;
        let store = Store::new(identities)?;
        start(&store, &id, room.path(), "new", |checkpoint| {
            if format!("{checkpoint:?}") == action {
                fs::write(root.join("ready"), "").unwrap();
                loop {
                    thread::park();
                }
            }
        })?;
        bail!("rename finished without reaching {action}")
    }

    fn init_fixture(root: &Path, action: &str) -> Result<()> {
        let old = root.join("old");
        if action == "init-shared" {
            Room::init_with_workspace(root.join("side-room"), Some(&old))?.enroll()?;
            return Ok(());
        }
        let linked = matches!(action, "init-linked" | "init-retained-linked");
        let source = if linked {
            root.join("main")
        } else {
            old.clone()
        };
        fs::create_dir(&source)?;
        fs::write(source.join("project.txt"), "preserved\n")?;
        if action != "init" {
            git(&source, &["init", "-b", "main"])?;
            git(&source, &["add", "project.txt"])?;
            git(
                &source,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "-m",
                    "base",
                ],
            )?;
        }
        if linked {
            git(&source, &["worktree", "add", "-b", "linked", "../old"])?;
        }
        let room = Room::init_with_workspace(old.join(".roomia"), Some(&old))?;
        room.enroll()?;
        let count = match action {
            "init-many" => RETAINED,
            "init-linked" => 2,
            _ => 0,
        };
        for index in 0..count {
            let job = Worktree::create(&room, &format!("job{index:03}"))?;
            if index == 0 {
                fs::write(job.path.join("project.txt"), "dirty\n")?;
                fs::write(job.path.join("untracked"), "untracked\n")?;
                git(
                    &job.path,
                    &[
                        "config",
                        "--local",
                        "--add",
                        "include.path",
                        "../extra-config",
                    ],
                )?;
            }
        }
        if count > 0 {
            let room_key = registry::storage_key(&registry::directory()?, &room)?;
            git(
                &old,
                &[
                    "update-ref",
                    &format!("refs/roomia/worktrees/{room_key}-pin"),
                    "HEAD",
                ],
            )?;
        }
        if matches!(action, "init-retained" | "init-retained-linked") {
            init_retained(&room)?;
        }
        Ok(())
    }

    fn init_retained(room: &Room) -> Result<()> {
        let directory = room.path().join("jobs");
        fs::create_dir_all(&directory)?;
        for (index, id) in JOBS.into_iter().enumerate() {
            let checkout = Worktree::create(room, id)?;
            let mut record = serde_json::json!({
                "id": id,
                "status": "blocked",
                "agent": "codex",
                "task": "retained checkout",
                "started": "2026-12-11T00:00:00Z",
                "finished": "2026-12-11T00:01:00Z",
                "pid": 0,
                "paths": ["untracked"],
            });
            if index == 1 {
                fs::write(checkout.path.join("project.txt"), "dirty\n")?;
                fs::write(checkout.path.join("untracked"), "untracked\n")?;
            }
            if index == 2 {
                fs::write(checkout.path.join("saved.txt"), "saved work\n")?;
                let saved = checkout.save_stop(room, id)?;
                assert!(saved.commit.is_some() && saved.patch.is_some());
                record["status"] = "stopped_at_limit".into();
                record["work"] = serde_json::to_value(saved)?;
            }
            fs::write(
                directory.join(format!("{id}.json")),
                serde_json::to_vec(&record)?,
            )?;
        }
        Ok(())
    }

    fn fixture(root: &Path) -> Result<(Store, RoomId)> {
        ensure!(
            child(root, "init")?.wait()?.success(),
            "fixture initialization failed"
        );
        let id = read_marker(&root.join("old/.roomia"))?.context("fixture has no room ID")?;
        let store = Store::new(root.join("state/roomia/rooms/by-id"))?;
        Ok((store, id))
    }

    fn kill_at(root: &Path, checkpoint: Checkpoint) -> Result<()> {
        use std::os::unix::process::ExitStatusExt;

        let mut process = child(root, &format!("{checkpoint:?}"))?;
        let deadline = Instant::now() + Duration::from_secs(60);
        while !root.join("ready").try_exists()? {
            if let Some(status) = process.try_wait()? {
                bail!("rename subprocess exited before {checkpoint:?}: {status}");
            }
            if Instant::now() >= deadline {
                process.kill()?;
                process.wait()?;
                bail!("rename subprocess did not reach {checkpoint:?}");
            }
            thread::sleep(Duration::from_millis(5));
        }
        process.kill()?;
        assert_eq!(process.wait()?.signal(), Some(nix::libc::SIGKILL));
        Ok(())
    }

    fn operation(store: &Store) -> Result<String> {
        let paths: Vec<_> = fs::read_dir(&store.journals)?
            .collect::<io::Result<Vec<_>>>()?
            .into_iter()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        ensure!(paths.len() == 1, "expected one rename journal");
        Ok(paths[0]
            .file_stem()
            .context("missing operation ID")?
            .to_string_lossy()
            .into_owned())
    }

    #[test]
    fn recovers_a_partial_batch_of_two_hundred_retained_worktrees() -> Result<()> {
        let root = tempfile::tempdir()?;
        assert!(child(root.path(), "init-many")?.wait()?.success());
        let _state = StateHome::set(root.path().join("state"));
        let store = Store::new(registry::identity_directory()?)?;
        let old = root.path().join("old");
        let new = root.path().join("new");
        let room = Room::open(old.join(".roomia"))?;
        let key = registry::storage_key(store.registry(), &room)?;
        let path = |id: &str| store.root.join("worktrees").join(format!("{key}-{id}"));
        let first = path("job000");
        let last_record = path("job199").join("worktree.json");
        let last_before = fs::read(&last_record)?;
        let saved = room.path().join("saved/job000.patch");
        fs::create_dir_all(saved.parent().unwrap())?;
        fs::write(&saved, "kept patch")?;
        let job_record = room.path().join("jobs/job000.json");
        fs::create_dir_all(job_record.parent().unwrap())?;
        fs::write(
            &job_record,
            serde_json::to_vec(&serde_json::json!({
                "id": "job000",
                "status": "stopped_at_limit",
                "pid": 0,
                "work": {"patch": saved, "worktree": first.join("checkout")},
            }))?,
        )?;
        kill_at(root.path(), Checkpoint::WorktreeFileRepaired(0))?;

        assert!(new.is_dir());
        assert_eq!(
            fs::read_to_string(first.join("git/objects/info/alternates"))?,
            format!("{}/.git/objects\n", new.display())
        );
        assert_eq!(fs::read(&last_record)?, last_before);
        let operation = operation(&store)?;
        fs::write(&last_record, "changed after intent")?;
        let error = recover(&store, &operation).unwrap_err();
        assert!(format!("{error:#}").contains("rename repair preimage changed"));
        assert_eq!(fs::read_to_string(&last_record)?, "changed after intent");
        fs::write(&last_record, last_before)?;

        fs::create_dir(&old)?;
        let outcome = recover_rename(&operation)?;
        assert_eq!(outcome.workspace, new);
        assert_eq!(outcome.repaired_worktrees, RETAINED);
        assert_eq!(recover_rename(&operation)?.repaired_worktrees, RETAINED);
        let room = Room::open(new.join(".roomia"))?;
        for index in 0..RETAINED {
            let id = format!("job{index:03}");
            let worktree = Worktree::load(&room, &id)?;
            assert_eq!(worktree.path, path(&id).join("checkout"));
        }
        let checkout = first.join("checkout");
        assert_eq!(
            git(
                &checkout,
                &["config", "--local", "--get-all", "include.path"]
            )?,
            format!("{}/.git/config\n../extra-config", new.display())
        );
        assert_eq!(fs::read_to_string(checkout.join("project.txt"))?, "dirty\n");
        assert_eq!(
            fs::read_to_string(checkout.join("untracked"))?,
            "untracked\n"
        );
        assert!(git(&checkout, &["status", "--porcelain"])?.contains("?? untracked"));
        assert!(recovery_for(&room, "job000")?.contains(&format!("git -C {} ", new.display())));
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(new.join(".roomia/jobs/job000.json"))?)?;
        assert_eq!(
            record["work"]["patch"],
            serde_json::to_value(new.join(".roomia/saved/job000.patch"))?
        );
        assert_eq!(
            fs::read_to_string(new.join(".roomia/saved/job000.patch"))?,
            "kept patch"
        );
        assert!(old.read_dir()?.next().is_none());
        Ok(())
    }

    #[test]
    fn renames_a_linked_project_and_keeps_retry_cleanup_and_pin_only_records() -> Result<()> {
        let root = tempfile::tempdir()?;
        assert!(child(root.path(), "init-linked")?.wait()?.success());
        let _state = StateHome::set(root.path().join("state"));
        let old = root.path().join("old");
        let main = root.path().join("main");
        let room = Room::open(old.join(".roomia"))?;
        let outcome = rename(&room, "new with spaces")?;
        assert_eq!(outcome.repaired_worktrees, 2);
        assert!(
            git(&main, &["worktree", "list", "--porcelain"])?
                .lines()
                .any(|line| line == format!("worktree {}", outcome.workspace.display()))
        );
        let moved = Room::open(outcome.workspace.join(".roomia"))?;
        let leftovers = list_leftovers(&moved)?;
        assert_eq!(leftovers.len(), 3);
        let find = |id: &str| leftovers.iter().find(|entry| entry.id == id).unwrap();
        assert_eq!(find("pin").state, LeftoverState::PinOnly);
        assert_eq!(find("job000").state, LeftoverState::Unsaved);
        assert!(find("job001").clean(&moved)?);
        PendingMerge::load(&moved, "job000")?;
        assert!(!old.exists());
        Ok(())
    }

    #[test]
    fn clean_dirty_and_saved_worktrees_survive_retry_salvage_and_cleanup() -> Result<()> {
        for action in ["init-retained", "init-retained-linked"] {
            let root = tempfile::tempdir()?;
            assert!(child(root.path(), action)?.wait()?.success());
            let _state = StateHome::set(root.path().join("state"));
            let old = root.path().join("old");
            let room = Room::open(old.join(".roomia"))?;
            let before = JOBS
                .map(|id| Worktree::load(&room, id))
                .into_iter()
                .collect::<Result<Vec<_>>>()?;
            let move_result = rename(&room, "renamed project")?;
            assert_eq!(move_result.repaired_worktrees, JOBS.len());
            let new = move_result.workspace;
            let moved = Room::open(new.join(".roomia"))?;
            let jobs = jobs::Jobs::new(&moved);
            for (index, (id, old_checkout)) in JOBS.into_iter().zip(before).enumerate() {
                let tree = Worktree::load(&moved, id)?;
                tree.verify_admin()?;
                assert_eq!(tree.path, old_checkout.path);
                assert_eq!(tree.merge_source(), old_checkout.merge_source());
                assert_eq!(job_checkout(&moved, id), Some(tree.path.clone()));
                let job_dir = tree.path.parent().context("missing job state")?;
                let key = job_dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .context("missing job key")?;
                assert_eq!(
                    git(&tree.path, &["symbolic-ref", "HEAD"])?,
                    format!("refs/heads/roomia/{key}/work")
                );
                assert!(recovery_for(&moved, id)?.contains("renamed project"));
                let record_path = moved.path().join("jobs").join(format!("{id}.json"));
                let mut record: serde_json::Value =
                    serde_json::from_slice(&fs::read(&record_path)?)?;
                let status = git(&tree.path, &["status", "--porcelain"])?;
                let original_head = git(&tree.path, &["rev-parse", "HEAD"])?;
                if index == 1 {
                    assert_eq!(status, "M project.txt\n?? untracked");
                    assert_eq!(
                        fs::read_to_string(tree.path.join("untracked"))?,
                        "untracked\n"
                    );
                } else {
                    assert!(status.is_empty());
                }
                if index == 2 {
                    let patch = moved.path().join("saved").join(format!("{id}.patch"));
                    assert_eq!(record["work"]["patch"], serde_json::to_value(&patch)?);
                    assert!(fs::read_to_string(patch)?.contains("+saved work"));
                    assert_eq!(
                        jobs.saved_start(&moved, &format!("id {id}"))?.commit,
                        original_head
                    );
                }

                // Retry and salvage accept different terminal job statuses. Exercise both
                // entry points on the same checkout without running a merge queue.
                let original_status = record["status"].clone();
                record["status"] = "blocked".into();
                fs::write(&record_path, serde_json::to_vec(&record)?)?;
                let (retried, retry) = jobs.begin_merge_retry(&moved, id)?;
                assert_eq!(retried, id);
                assert_eq!(retry.worktree.path, tree.path);
                if index == 1 {
                    assert_ne!(retry.head, original_head);
                    assert_eq!(git(&tree.path, &["show", "HEAD:project.txt"])?, "dirty");
                    assert_eq!(git(&tree.path, &["show", "HEAD:untracked"])?, "untracked");
                } else {
                    assert_eq!(retry.head, original_head);
                }
                record["status"] = if index == 2 {
                    original_status
                } else {
                    "failed".into()
                };
                fs::write(&record_path, serde_json::to_vec(&record)?)?;
                let (salvaged, salvage) = jobs.begin_salvage(&moved, &format!("id {id}"))?;
                assert_eq!(salvaged, id);
                assert_eq!(salvage.head, retry.head);
                assert_eq!(salvage.worktree.path, tree.path);
                assert!(moved.path().join("jobs").join(format!("{id}.md")).is_file());
                if index == 0 {
                    assert!(salvage.worktree.cleanup().is_none());
                    assert!(job_checkout(&moved, id).is_none());
                }
            }
            assert!(!old.exists());
        }
        Ok(())
    }

    #[test]
    fn replays_every_checkout_repair_write() -> Result<()> {
        for (action, writes) in [("init-retained", 10), ("init-retained-linked", 5)] {
            let checkpoints = [Checkpoint::Moved, Checkpoint::WorktreesVerified]
                .into_iter()
                .chain((0..writes).map(Checkpoint::WorktreeFileRepaired));
            for checkpoint in checkpoints {
                let root = tempfile::tempdir()?;
                assert!(child(root.path(), action)?.wait()?.success());
                let _state = StateHome::set(root.path().join("state"));
                let store = Store::new(registry::identity_directory()?)?;
                kill_at(root.path(), checkpoint)?;
                let operation = operation(&store)?;
                let new = root.path().join("new");
                assert!(Room::open(new.join(".roomia")).is_err());
                let journal = read_journal(&store, &operation)?;
                assert_eq!(journal.phase, Phase::Moved);
                let repairs = journal.worktrees.context("missing repairs")?;
                assert_eq!(repairs.edits().count(), writes);
                let outcome = recover_rename(&operation)?;
                assert_eq!(outcome.repaired_worktrees, JOBS.len());
                assert_eq!(recover_rename(&operation)?.workspace, new);
                let moved = Room::open(new.join(".roomia"))?;
                for id in JOBS {
                    Worktree::load(&moved, id)?.verify_admin()?;
                }
                assert!(
                    jobs::Jobs::new(&moved)
                        .saved_start(&moved, &format!("id {}", JOBS[2]))
                        .is_ok()
                );
            }
        }
        Ok(())
    }

    #[test]
    fn refuses_a_live_or_unverified_checkout_before_intent() -> Result<()> {
        let root = tempfile::tempdir()?;
        assert!(child(root.path(), "init-retained")?.wait()?.success());
        let _state = StateHome::set(root.path().join("state"));
        let store = Store::new(registry::identity_directory()?)?;
        let old = root.path().join("old");
        let room = Room::open(old.join(".roomia"))?;
        let id = JOBS[0];
        let tree = Worktree::load(&room, id)?;
        let record = tree.record_path();
        let original = fs::read(&record)?;
        for field in [
            "id",
            "path",
            "git_dir",
            "common_git_dir",
            "branch",
            "base_ref",
            "base",
            "target",
        ] {
            let mut changed: serde_json::Value = serde_json::from_slice(&original)?;
            changed[field] = "refs/heads/fake".into();
            fs::write(&record, serde_json::to_vec(&changed)?)?;
            let error = rename(&room, "new").unwrap_err();
            assert!(
                format!("{error:#}").contains(&format!("job {id}")),
                "{field}: {error:#}"
            );
            assert!(operation(&store).is_err());
        }
        fs::write(&record, original)?;

        let runner_path = room.path().join("jobs").join(format!("{id}.run"));
        let runner = File::create(&runner_path)?;
        runner.lock()?;
        let error = rename(&room, "new").unwrap_err();
        assert!(format!("{error:#}").contains(&format!("{id}.run is still live")));
        drop(runner);
        assert!(operation(&store).is_err());
        assert!(old.is_dir());
        Ok(())
    }

    #[test]
    fn replay_refuses_changed_admin_pointers_before_writing_any_checkout() -> Result<()> {
        let root = tempfile::tempdir()?;
        assert!(child(root.path(), "init-retained")?.wait()?.success());
        let _state = StateHome::set(root.path().join("state"));
        let store = Store::new(registry::identity_directory()?)?;
        let room = Room::open(root.path().join("old/.roomia"))?;
        let tree = Worktree::load(&room, JOBS[0])?;
        let record = tree.record_path();
        let record_before = fs::read(&record)?;
        let admin = PathBuf::from(git(&tree.path, &["rev-parse", "--absolute-git-dir"])?);
        kill_at(root.path(), Checkpoint::Moved)?;
        let operation = operation(&store)?;
        for path in [
            tree.path.join(".git"),
            admin.join("gitdir"),
            admin.join("commondir"),
        ] {
            let before = fs::read(&path)?;
            fs::write(&path, "changed after intent")?;
            let error = recover_rename(&operation).unwrap_err();
            assert!(format!("{error:#}").contains(&format!("job {}", JOBS[0])));
            assert_eq!(fs::read(&record)?, record_before);
            fs::write(path, before)?;
        }
        assert_eq!(recover_rename(&operation)?.repaired_worktrees, JOBS.len());
        Ok(())
    }

    #[test]
    fn sigkill_at_each_checkpoint_replays_the_same_rename() -> Result<()> {
        for checkpoint in [
            Checkpoint::Intent,
            Checkpoint::Marked,
            Checkpoint::RoomKeyReserved,
            Checkpoint::TrustRevoked,
            Checkpoint::Renamed,
            Checkpoint::TrustTransferred,
            Checkpoint::RegistryPublished,
            Checkpoint::Published,
            Checkpoint::Committed,
        ] {
            let root = tempfile::tempdir()?;
            let (store, id) = fixture(root.path())?;
            let original = locate_in(&store.identities, &id, Candidates::default())?;
            let old = root.path().join("old");
            let new = root.path().join("new");
            let other = root.path().join("other");
            let trust_path = store.root.join("trusted.json");
            fs::write(&trust_path, serde_json::to_vec(&[&old, &other])?)?;
            let entry_path = store
                .registry()
                .join(format!("{}.json", &original.room_key[..32]));
            let mut entry = serde_json::json!({
                "room": original.room,
                "updated": "2026-12-11T00:00:00Z",
                "temporary": true,
                "jobs": {"job": {"pid": u32::MAX - 1, "birth": 42}},
                "seated": {"job": "codex"},
            });
            fs::write(&entry_path, serde_json::to_vec(&entry)?)?;
            let approved = store.root.join("approved");
            fs::create_dir(&approved)?;
            let approvals = approved.join(format!("{}.jsonl", original.room_key));
            let task = b"{\"file\":\"todo.md\",\"sha256\":\"hash\"}\n";
            fs::write(&approvals, task)?;

            kill_at(root.path(), checkpoint)?;
            let operation = operation(&store)?;
            let journal = read_journal(&store, &operation)?;
            if checkpoint == Checkpoint::Renamed {
                assert_eq!(journal.phase, Phase::Ready);
            }
            let moved = new.exists();
            if moved {
                assert!(!old.exists());
                fs::create_dir(&old)?;
                fs::write(old.join("replacement"), "untouched")?;
                assert!(!trust::entries_in(&store.root)?.contains(&old));
            }
            if checkpoint != Checkpoint::Intent {
                let error = check_pending(&store.identities, &id).unwrap_err();
                assert!(error.to_string().contains(&operation));
            }
            assert_eq!(recover(&store, &operation)?.workspace, new);
            assert_eq!(recover(&store, &operation)?.workspace, new);
            assert_eq!(read_journal(&store, &operation)?.phase, Phase::Committed);
            check_pending(&store.identities, &id)?;
            let found = locate_in(&store.identities, &id, Candidates::default())?;
            assert!(!found.moved());
            assert_eq!(found.room, new.join(".roomia"));
            assert_eq!(found.workspace, new);
            assert_eq!(found.room_key, original.room_key);
            assert_eq!(found.workspace_key, original.workspace_key);
            entry["room"] = serde_json::to_value(&found.room)?;
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&fs::read(entry_path)?)?,
                entry
            );
            assert_eq!(trust::entries_in(&store.root)?, [new.clone(), other].into());
            assert_eq!(fs::read(&approvals)?, task);
            assert_eq!(
                fs::read_to_string(registry::key_owner_path(
                    store.registry(),
                    &original.room_key
                ))?,
                id.to_string()
            );
            assert_eq!(fs::read_to_string(new.join("project.txt"))?, "preserved\n");
            if moved {
                assert_eq!(fs::read_to_string(old.join("replacement"))?, "untouched");
            }
        }
        Ok(())
    }

    #[test]
    fn late_collision_never_overwrites_an_occupied_entry() -> Result<()> {
        for dangling in [false, true] {
            let root = tempfile::tempdir()?;
            let (store, id) = fixture(root.path())?;
            let old = root.path().join("old");
            let new = root.path().join("new");
            let result = start(&store, &id, &old.join(".roomia"), "new", |checkpoint| {
                if checkpoint == Checkpoint::Marked {
                    if dangling {
                        symlink("absent", &new).unwrap();
                    } else {
                        fs::create_dir(&new).unwrap();
                    }
                }
            });
            let error = result.unwrap_err();
            assert!(format!("{error:#}").contains("atomic workspace rename failed"));
            let operation = operation(&store)?;
            assert!(recover(&store, &operation).is_err());
            assert!(old.join("project.txt").is_file());
            if dangling {
                assert_eq!(fs::read_link(&new)?, Path::new("absent"));
                fs::remove_file(&new)?;
            } else {
                assert!(fs::read_dir(&new)?.next().is_none());
                fs::remove_dir(&new)?;
            }
            assert_eq!(recover(&store, &operation)?.workspace, new);
        }
        Ok(())
    }

    #[test]
    fn missing_or_corrupt_intent_keeps_the_room_fenced() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (store, id) = fixture(root.path())?;
        kill_at(root.path(), Checkpoint::Renamed)?;
        let operation = operation(&store)?;
        let path = store.journal(&operation);
        let bytes = fs::read(&path)?;
        fs::remove_file(&path)?;
        let error = check_pending(&store.identities, &id).unwrap_err();
        assert!(format!("{error:#}").contains("missing rename journal"));
        fs::write(&path, "{}")?;
        let error = check_pending(&store.identities, &id).unwrap_err();
        assert!(format!("{error:#}").contains("invalid rename journal"));
        assert!(recover(&store, &operation).is_err());
        fs::write(&path, bytes)?;
        let journal = read_journal(&store, &operation)?;
        let room_marker = &store.markers(&journal.before)[0];
        fs::remove_file(room_marker)?;
        assert!(check_pending(&store.identities, &id).is_err());
        let error = recover(&store, &operation).unwrap_err();
        assert!(format!("{error:#}").contains("rename marker is missing"));
        fs::write(room_marker, &operation)?;
        assert_eq!(
            recover(&store, &operation)?.workspace,
            root.path().join("new")
        );
        Ok(())
    }

    #[test]
    fn registry_and_approvals_follow_the_room_after_the_original_name_is_reused() -> Result<()> {
        let root = tempfile::tempdir()?;
        let old = root.path().join("old");
        fs::create_dir(&old)?;
        let room = Room::init_with_workspace(old.join(".roomia"), Some(&old))?;
        let store = Store::new(registry::identity_directory()?)?;
        let id = room.enroll()?;
        let now = chrono::Utc::now();
        registry::register_room(room.path(), now)?;
        let original_key = registry::storage_key(store.registry(), &room)?;
        trust::set(&old, true)?;

        let new = start(&store, &id, room.path(), "new", |_| {})?.workspace;
        let moved = Room::open(new.join(".roomia"))?;
        registry::register_room(moved.path(), now)?;
        assert_eq!(
            registry::storage_key(store.registry(), &moved)?,
            original_key
        );
        assert!(trust::is_trusted(&moved)?);

        let replacement = old.join(".roomia");
        fs::create_dir_all(&replacement)?;
        fs::write(replacement.join("sessions.json"), "{}\n")?;
        let replacement = Room::open(replacement).context("opening legacy replacement room")?;
        let replacement_key = registry::storage_key(store.registry(), &replacement)?;
        assert_ne!(replacement_key, original_key);
        assert!(!trust::is_trusted(&replacement)?);
        registry::register_room(replacement.path(), now)?;
        let paths: Vec<_> = registry::entries(store.registry())
            .map(|entry| entry.room)
            .collect();
        assert!(paths.contains(&moved.path().to_owned()));
        assert!(paths.contains(&replacement.path().to_owned()));
        assert_eq!(paths.iter().filter(|path| *path == moved.path()).count(), 1);
        Ok(())
    }

    #[test]
    fn defers_busy_shared_and_config_repair_cases_before_intent() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (store, id) = fixture(root.path())?;
        let old = root.path().join("old");
        let room = old.join(".roomia");
        let binding = Binding::read(&store.identities, &id)?.context("missing binding")?;
        let lease = store.workspace_lease(&binding.workspace_key)?;
        let error = start(&store, &id, &room, "new", |_| {}).unwrap_err();
        assert!(format!("{error:#}").contains("rename lock is busy"));
        drop(lease);
        let guard = open_directory(&room)?;
        guard.try_lock()?;
        let error = start(&store, &id, &room, "new", |_| {}).unwrap_err();
        assert!(format!("{error:#}").contains("rename room is busy"));
        drop(guard);

        let entry = store
            .registry()
            .join(format!("{}.json", &binding.room_key[..32]));
        let pid = std::process::id();
        fs::write(
            &entry,
            serde_json::to_vec(&serde_json::json!({
                "room": room,
                "jobs": {"job": {"pid": pid, "birth": jobs::process_birth(pid)}},
            }))?,
        )?;
        let error = start(&store, &id, &room, "new", |_| {}).unwrap_err();
        assert!(format!("{error:#}").contains("rename job job is still live"));
        fs::remove_file(entry)?;

        let runner_path = room.join("jobs/job.run");
        let runner = File::create(&runner_path)?;
        runner.lock()?;
        let error = start(&store, &id, &room, "new", |_| {}).unwrap_err();
        assert!(format!("{error:#}").contains("is still live"));
        drop(runner);
        fs::remove_file(runner_path)?;

        let handoff = room.join("jobs/handoff.json");
        fs::write(&handoff, r#"{"status":"handoff","pid":0}"#)?;
        let error = start(&store, &id, &room, "new", |_| {}).unwrap_err();
        assert!(format!("{error:#}").contains("rename job handoff is still live"));
        fs::remove_file(handoff)?;

        let leaders = store.root.join("leaders");
        fs::create_dir(&leaders)?;
        let leader = leaders.join(format!("{}-run.json", &binding.room_key[..32]));
        fs::write(&leader, "{}")?;
        let error = start(&store, &id, &room, "new", |_| {}).unwrap_err();
        assert!(
            format!("{error:#}")
                .contains(&format!("rename requires repair of {}", leader.display()))
        );
        fs::remove_file(leader)?;

        let worktree = store
            .root
            .join("worktrees")
            .join(format!("{}-job", binding.room_key));
        fs::create_dir_all(&worktree)?;
        let error = start(&store, &id, &room, "new", |_| {}).unwrap_err();
        assert!(
            format!("{error:#}").contains("retained worktrees require the project's Git directory")
        );
        fs::remove_dir(&worktree)?;
        fs::write(
            room.join("room.toml"),
            format!("workspace = {}\n", serde_json::to_string(&old)?),
        )?;
        let error = start(&store, &id, &room, "new", |_| {}).unwrap_err();
        assert!(format!("{error:#}").contains("rename requires journaled config edits"));
        fs::write(room.join("room.toml"), "workspace = '.'\n")?;
        ensure!(
            child(root.path(), "init-shared")?.wait()?.success(),
            "shared room initialization failed"
        );
        let error = start(&store, &id, &room, "new", |_| {}).unwrap_err();
        assert!(format!("{error:#}").contains("workspace move also affects room"));
        assert!(old.exists());
        assert!(operation(&store).is_err());
        Ok(())
    }
}

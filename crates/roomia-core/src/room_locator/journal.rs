//! Journaled moves of a workspace and its enrolled rooms.

use roomia_platform::fs::FileLock as _;
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Write},
    path::{Component, Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use super::{
    RoomLocation, WorkspaceOwner, WorkspaceSlot, WorkspaceSlots, directory_at,
    path_config::prepare_edit, read_marker, workspace_key_unfenced, workspace_slots_path,
};
use crate::{
    jobs, merge_queue, registry,
    room::{self, Room},
    room_identity::{Binding, DirectoryId, RoomId},
    route,
    state::{self, UnlockOnDrop},
    trust,
    workspace::{self, describe_workspace_holders, git_command, rename as worktree_rename},
};
use anyhow::{Context, Result, bail, ensure};
#[cfg(unix)]
use nix::unistd::{AccessFlags, access};
use serde::{Deserialize, Serialize};

const VERSION: u32 = 4;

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
    WorkspaceBound,
    PeerKeyReserved(usize),
    TrustRevoked,
    Renamed,
    Moved,
    WorktreeFileRepaired(usize),
    WorktreesVerified,
    TrustTransferred,
    RegistryPublished,
    PeerRegistryPublished(usize),
    Published,
    PeerPublished(usize),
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
    #[serde(default)]
    shared: Option<SharedRepair>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    participant: Option<serde_json::Value>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SharedRepair {
    workspace_key: String,
    room_key: String,
    // Reserve all room keys, publish these workspace slots, and revoke source trust
    // before the move. After the move, apply room repairs and publish their bindings
    // in UUID order while the journal still fences the entire workspace.
    workspace: WorkspaceRepair,
    peers: Vec<PeerRepair>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PeerRepair {
    before: Binding,
    room_key: String,
    worktrees: worktree_rename::Repair,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceRepair {
    source: Option<WorkspaceSlot>,
    target: Option<WorkspaceSlot>,
}

impl WorkspaceRepair {
    fn prepare(store: &Store, source: &Path, target: &Path) -> Result<Self> {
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

    fn apply(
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

struct Member<'a> {
    before: &'a Binding,
    location: RoomLocation,
    repairs: &'a worktree_rename::Repair,
}

impl Member<'_> {
    fn desired(&self) -> Binding {
        Binding {
            room: self.location.room.clone(),
            workspace: self.location.workspace.clone(),
            workspace_key: self.location.workspace_key.clone(),
            room_key: self.location.room_key.clone(),
            ..self.before.clone()
        }
    }

    fn binding_value(&self, store: &Store) -> Result<serde_json::Value> {
        let path = store.binding(&self.before.id);
        serde_json::from_reader(File::open(&path)?)
            .with_context(|| format!("reading room binding {}", path.display()))
    }
}

/// A rename preimage and replacement for a file written only after the workspace has moved.
#[derive(Deserialize, PartialEq, Serialize)]
pub(crate) struct FileEdit {
    path: PathBuf,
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
                .map_or(0, worktree_rename::Repair::count)
                + self
                    .shared
                    .iter()
                    .flat_map(|shared| &shared.peers)
                    .map(|peer| peer.worktrees.count())
                    .sum::<usize>(),
        }
    }

    fn location(&self) -> Result<RoomLocation> {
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

    fn members<'a>(&'a self, empty: &'a worktree_rename::Repair) -> Result<Vec<Member<'a>>> {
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

    fn lock(&self) -> Result<UnlockOnDrop> {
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

    fn binding(&self, id: &RoomId) -> PathBuf {
        self.identities.join(format!("{id}.json"))
    }

    fn registry(&self) -> &Path {
        self.identities
            .parent()
            .expect("identity directory has a parent")
    }

    fn registry_locks(&self) -> Result<(UnlockOnDrop, UnlockOnDrop, UnlockOnDrop)> {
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

    fn room_key(&self, location: &RoomLocation) -> Result<String> {
        let key = registry::binding_key(self.registry(), &location.room_key, &location.id)?;
        ensure!(
            key == location.room_key,
            "room {} storage key has another owner",
            location.id
        );
        Ok(key)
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

    fn workspace_lease(&self, key: &str) -> Result<UnlockOnDrop> {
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

    fn workspace_leases(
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

    fn affected(&self, primary: &Binding, target: &Path, shared: bool) -> Result<Vec<Binding>> {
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

    fn check_scope(&self, location: &RoomLocation, shared: bool) -> Result<()> {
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

fn workspace_marker(base: &Path, workspace: &Path) -> PathBuf {
    base.join("renames/by-workspace-path")
        .join(state::path_digest(workspace))
}

pub(super) fn check_workspace_pending(base: &Path, workspace: &Path) -> Result<()> {
    check_workspace_marker(base, &workspace_marker(base, workspace))
}

pub(super) fn check_workspace_key_pending(base: &Path, key: &str) -> Result<()> {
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

/// Additional CLI-owned state that follows the workspace rename under its transaction gate.
/// Each mutation must accept a replay using the same snapshot.
#[doc(hidden)]
pub trait RenameParticipant {
    fn prepare(&self, locations: &[&RoomLocation]) -> Result<Option<serde_json::Value>>;
    fn clear(&self, snapshot: &serde_json::Value) -> Result<()>;
    fn restore(&self, snapshot: &serde_json::Value) -> Result<()>;
    fn finish(&self, snapshot: &serde_json::Value) -> Result<()>;
}

#[doc(hidden)]
pub fn rename(room: &Room, name: &str) -> Result<RenameOutcome> {
    rename_with(room, name, None)
}

#[doc(hidden)]
pub fn rename_with(
    room: &Room,
    name: &str,
    participant: Option<&dyn RenameParticipant>,
) -> Result<RenameOutcome> {
    // The rename holds locks on folders inside the project, and NTFS refuses to rename a folder
    // with open handles inside. Refuse before any marker or trust change, so no room is left fenced.
    if cfg!(windows) {
        bail!("renaming a room is not available on Windows yet; nothing was changed");
    }
    room.verify_directory()?;
    let id = room.id()?.context("room must be enrolled before rename")?;
    start(
        &Store::new(registry::identity_directory()?)?,
        &id,
        room.path(),
        name,
        |_| {},
        participant,
    )
}

fn start(
    store: &Store,
    id: &RoomId,
    room: &Path,
    name: &str,
    mut checkpoint: impl FnMut(Checkpoint),
    participant: Option<&dyn RenameParticipant>,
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
    let parent_id = DirectoryId::of_file(&parent)?;
    check_workspace_pending(&store.root, &before.workspace)?;
    check_workspace_pending(&store.root, &target)?;
    let workspace_key =
        workspace_key_unfenced(&store.root, &before.workspace, &before.workspace_directory)?;
    let workspace = WorkspaceRepair::prepare(store, &before.workspace, &target)?;
    let room_key = registry::binding_key(store.registry(), &before.room_key, &before.id)?;
    let peers = store
        .affected(&before, &target, true)?
        .into_iter()
        .map(|before| {
            let room_key = registry::binding_key(store.registry(), &before.room_key, &before.id)?;
            Ok(PeerRepair {
                before,
                room_key,
                worktrees: worktree_rename::Repair::default(),
            })
        })
        .collect::<Result<_>>()?;
    let mut journal = Journal {
        version: VERSION,
        operation: String::new(),
        phase: Phase::Prepared,
        before,
        target,
        parent: parent_id,
        transfer_trust: Some(false),
        worktrees: None,
        participant: None,
        shared: Some(SharedRepair {
            workspace_key,
            room_key,
            workspace,
            peers,
        }),
    };
    let location = journal.location()?;
    let empty = worktree_rename::Repair::default();
    let members = journal.members(&empty)?;
    ensure!(
        !roomia_platform::fs::canonicalize(&store.root)?.starts_with(&location.recorded_workspace),
        "workspace contains its rename state directory"
    );
    let _queue = merge_queue::guard_rename(&store.root, &location.workspace_key)?;
    let _leases = hold_leases(store, &journal, &location, &members, true)?;
    let _rooms = guard_members(&members, true)?;
    let _registry = store.registry_locks()?;
    verify_members(store, &journal, &members, false)?;
    ensure!(
        matches_workspace(&location.recorded_workspace, &journal)?,
        "workspace source identity changed"
    );
    ensure!(
        !occupied(&location.workspace)?,
        "rename target {} already exists",
        location.workspace.display()
    );
    let _trust = trust::try_lock_updates(&store.root)?;
    let mut repairs = std::collections::BTreeMap::new();
    for member in &members {
        check_supported(store, &member.location, true, true)?;
        let key = store.room_key(&member.location)?;
        let mut repair = worktree_rename::Repair::prepare(&store.root, &key, &member.location)?;
        repair.append_files(jobs::prepare_rename(&member.location)?);
        if let Some(edit) = workspace_config_edit(&member.location, true)? {
            repair.append_files(vec![FileEdit::new(
                &member.location,
                &member.location.recorded_room.join("room.toml"),
                edit.before.as_bytes(),
                edit.after.into_bytes(),
            )?]);
        }
        repairs.insert(member.before.id.clone(), repair);
    }
    let mut merge_edits = merge_queue::prepare_rename(
        &store.root,
        &location.workspace_key,
        members.iter().map(|member| &member.location),
    )?;
    merge_edits.extend(workspace::prepare_integration_rename(
        &store.root,
        &location,
    )?);
    repairs
        .get_mut(&journal.before.id)
        .expect("prepared primary room")
        .append_files(merge_edits);
    if let Some(participant) = participant {
        let locations: Vec<_> = members.iter().map(|member| &member.location).collect();
        journal.participant = participant.prepare(&locations)?;
    }
    journal.worktrees = repairs.remove(&journal.before.id);
    for peer in &mut journal.shared.as_mut().expect("shared rename").peers {
        peer.worktrees = repairs.remove(&peer.before.id).expect("prepared peer");
    }
    journal.transfer_trust = Some(source_trust(store, &location)?);
    for marker in store.operation_markers(&journal, &location) {
        if let Some(operation) = read_marker_value(&marker)? {
            bail!("rename {operation} is pending; run `roomia rooms recover-rename {operation}`");
        }
    }
    // Check these directories while still at the source. Each file is synced when installed.
    for marker in store.operation_markers(&journal, &location) {
        create_directory(marker.parent().context("operation marker has no parent")?)?;
    }
    let mut nonce = [0_u8; 16];
    roomia_platform::random::fill(&mut nonce)?;
    journal.operation = format!("{:032x}", u128::from_ne_bytes(nonce));
    let probe = store
        .identities
        .join(format!(".rename-{}.tmp", journal.operation));
    File::create_new(&probe)?.sync_all()?;
    fs::remove_file(&probe)?;
    sync_parent(&probe)?;
    let path = store.journal(&journal.operation);
    ensure!(!occupied(&path)?, "rename operation ID is already in use");
    write_journal(&path, &journal)?;
    checkpoint(Checkpoint::Intent);
    replay(
        store,
        &mut journal,
        &parent,
        &location,
        checkpoint,
        participant,
    )
}

#[doc(hidden)]
pub fn recover_rename(operation: &str) -> Result<RenameOutcome> {
    recover_rename_with(operation, None)
}

#[doc(hidden)]
pub fn recover_rename_with(
    operation: &str,
    participant: Option<&dyn RenameParticipant>,
) -> Result<RenameOutcome> {
    recover(
        &Store::new(registry::identity_directory()?)?,
        operation,
        participant,
    )
}

fn recover(
    store: &Store,
    operation: &str,
    participant: Option<&dyn RenameParticipant>,
) -> Result<RenameOutcome> {
    let _transaction = store.lock()?;
    let mut journal = read_journal(store, operation)?;
    let location = journal.location()?;
    ensure!(
        journal.participant.is_none() || participant.is_some(),
        "rename {operation} requires `roomia rooms recover-rename {operation}`"
    );
    if journal.phase == Phase::Committed {
        let _trust = trust::try_lock_updates(&store.root)?;
        if journal.participant.is_some() {
            ensure!(
                matches_workspace(&location.workspace, &journal)?,
                "workspace target identity changed"
            );
        }
        finish(store, &mut journal, &location, participant)?;
        return Ok(journal.outcome(location.workspace));
    }
    let parent_path = location
        .recorded_workspace
        .parent()
        .context("workspace has no parent")?;
    let parent = open_directory(parent_path)?;
    ensure!(
        DirectoryId::of_file(&parent)? == journal.parent,
        "rename parent identity changed"
    );
    let before_move = !matches_workspace(&location.workspace, &journal)?;
    let empty = worktree_rename::Repair::default();
    let members = journal.members(&empty)?;
    let _queue = journal
        .shared
        .as_ref()
        .map(|_| merge_queue::guard_rename(&store.root, &location.workspace_key))
        .transpose()?;
    let _leases = hold_leases(store, &journal, &location, &members, before_move)?;
    let _rooms = guard_members(&members, before_move)?;
    let _registry = store.registry_locks()?;
    let _trust = trust::try_lock_updates(&store.root)?;
    replay(store, &mut journal, &parent, &location, |_| {}, participant)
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
                1 => journal.shared.is_none(),
                2 => journal.shared.is_none() && journal.worktrees.is_some(),
                3 =>
                    journal.shared.is_none()
                        && journal
                            .worktrees
                            .as_ref()
                            .is_some_and(worktree_rename::Repair::has_ordered_steps),
                VERSION =>
                    journal.transfer_trust.is_some()
                        && journal
                            .worktrees
                            .as_ref()
                            .is_some_and(worktree_rename::Repair::has_ordered_steps)
                        && journal.shared.as_ref().is_some_and(|shared| shared
                            .peers
                            .iter()
                            .all(|peer| peer.worktrees.has_ordered_steps())),
                _ => false,
            },
        "unsupported or mismatched rename journal {operation}"
    );
    journal.members(&worktree_rename::Repair::default())?;
    Ok(journal)
}

fn replay(
    store: &Store,
    journal: &mut Journal,
    parent: &File,
    location: &RoomLocation,
    mut checkpoint: impl FnMut(Checkpoint),
    participant: Option<&dyn RenameParticipant>,
) -> Result<RenameOutcome> {
    let mut cleared = false;
    let mut clear = |snapshot: &serde_json::Value| {
        let participant = participant.context("rename participant is missing")?;
        // The snapshot must also cover a failure partway through clear.
        cleared = true;
        participant.clear(snapshot)
    };
    let result = replay_steps(
        store,
        journal,
        parent,
        location,
        &mut checkpoint,
        &mut clear,
    );
    let result = match result {
        Err(error)
            if cleared
                && matches_workspace(&location.recorded_workspace, journal).unwrap_or(false)
                && !matches_workspace(&location.workspace, journal).unwrap_or(true) =>
        {
            let (participant, snapshot) = participant.zip(journal.participant.as_ref()).unwrap();
            match participant.restore(snapshot) {
                Ok(()) => Err(error),
                Err(restore) => {
                    Err(error.context(format!("restoring rename snapshot failed: {restore:#}")))
                }
            }
        }
        result => result,
    };
    result.and_then(|()| finish(store, journal, location, participant))
        .with_context(|| format!(
            "rename {} is pending; run `roomia rooms recover-rename {}` after resolving the reported error",
            journal.operation, journal.operation
        ))?;
    Ok(journal.outcome(location.workspace.clone()))
}

fn finish(
    store: &Store,
    journal: &mut Journal,
    location: &RoomLocation,
    participant: Option<&dyn RenameParticipant>,
) -> Result<()> {
    if let Some((participant, snapshot)) = participant.zip(journal.participant.as_ref()) {
        participant.finish(snapshot).with_context(|| format!(
            "rename {} committed with provider state pending; run `roomia rooms recover-rename {}`",
            journal.operation, journal.operation
        ))?;
        journal.participant = None;
        write_journal(&store.journal(&journal.operation), journal)?;
    }
    store.clear_markers(journal, location)
}

fn replay_steps(
    store: &Store,
    journal: &mut Journal,
    parent: &File,
    location: &RoomLocation,
    checkpoint: &mut impl FnMut(Checkpoint),
    clear: &mut impl FnMut(&serde_json::Value) -> Result<()>,
) -> Result<()> {
    let journal_path = store.journal(&journal.operation);
    if journal.phase == Phase::Prepared {
        let empty = worktree_rename::Repair::default();
        verify_members(store, journal, &journal.members(&empty)?, false)?;
        ensure!(
            matches_workspace(&location.recorded_workspace, journal)?,
            "workspace source identity changed"
        );
        if let Some(shared) = &journal.shared {
            shared.workspace.apply(store, journal, location, false)?;
            ensure!(
                journal.transfer_trust == Some(source_trust(store, location)?),
                "workspace trust changed after rename intent"
            );
        } else if journal.transfer_trust.is_some() {
            journal.transfer_trust = Some(source_trust(store, location)?);
        }
        store.prepare_markers(journal, location)?;
        journal.phase = Phase::Ready;
        write_journal(&journal_path, journal)?;
        checkpoint(Checkpoint::Marked);
    }
    store.verify_markers(journal, location)?;

    let empty = worktree_rename::Repair::default();
    if journal.phase == Phase::Ready {
        let members = journal.members(&empty)?;
        verify_members(store, journal, &members, false)?;
        if !matches_workspace(&location.workspace, journal)? {
            ensure!(
                matches_workspace(&location.recorded_workspace, journal)?,
                "workspace source identity changed"
            );
            for member in &members {
                check_supported(store, &member.location, true, journal.shared.is_some())?;
                verify_repairs(store, member, true)?;
            }
            if journal.shared.is_some()
                && let Some(edit) = workspace::prepare_integration_rename(&store.root, location)?
            {
                ensure!(
                    journal
                        .worktrees
                        .iter()
                        .flat_map(|repair| repair.edits())
                        .any(|planned| planned == &edit),
                    "the integration checkout changed after rename intent"
                );
            }
            for (index, member) in members.iter().enumerate() {
                store.reserve_room_key(&member.location)?;
                if member.before.id != journal.before.id {
                    checkpoint(Checkpoint::PeerKeyReserved(index));
                }
            }
            checkpoint(Checkpoint::RoomKeyReserved);
            if let Some(shared) = &journal.shared {
                shared.workspace.apply(store, journal, location, true)?;
                checkpoint(Checkpoint::WorkspaceBound);
            }
            if let Some(transfer) = journal.transfer_trust {
                trust::repair_rename(
                    &store.root,
                    &location.recorded_workspace,
                    &location.workspace,
                    transfer,
                    true,
                )?;
            }
            checkpoint(Checkpoint::TrustRevoked);
            if let Some(snapshot) = &journal.participant {
                clear(snapshot)?;
            }
            roomia_platform::fs::rename_noreplace(
                parent,
                &location.recorded_workspace,
                &location.workspace,
            )
            .context("atomic workspace rename failed")?;
            checkpoint(Checkpoint::Renamed);
        }
        // Sync even on replay, when the previous process may have died right after the syscall.
        #[cfg(unix)]
        parent.sync_all()?;
        ensure!(
            matches_workspace(&location.workspace, journal)?,
            "workspace target identity changed"
        );
        journal.phase = Phase::Moved;
        write_journal(&journal_path, journal)?;
        checkpoint(Checkpoint::Moved);
    }

    ensure!(
        matches_workspace(&location.workspace, journal)?,
        "workspace target identity changed"
    );
    let members = journal.members(&empty)?;
    verify_members(store, journal, &members, true)?;
    for member in &members {
        verify_room(&member.location.room, member.before)?;
        check_supported(store, &member.location, false, journal.shared.is_some())?;
        verify_repairs(store, member, false)?;
    }
    if let Some(shared) = &journal.shared {
        shared.workspace.apply(store, journal, location, true)?;
    }
    // Check the entire batch first. Each edit can already be installed after an interruption.
    for (index, (location, edit)) in members
        .iter()
        .flat_map(|member| {
            member
                .repairs
                .edits()
                .map(move |edit| (&member.location, edit))
        })
        .enumerate()
    {
        if edit.pending(location, false)? {
            edit.install()
                .with_context(|| format!("repairing {}", edit.path.display()))?;
            checkpoint(Checkpoint::WorktreeFileRepaired(index));
        } else {
            sync_parent(&edit.path)?;
        }
    }
    for member in &members {
        check_git(&location.workspace, &member.location.room)?;
        ensure!(
            workspace_config_edit(&member.location, false)?.is_none(),
            "workspace config still needs repair at {}",
            member.location.room.display()
        );
        member.repairs.verify_checks()?;
        member.repairs.verify_repaired(
            &store.root,
            &store.room_key(&member.location)?,
            &location.workspace,
        )?;
        store.reserve_room_key(&member.location)?;
    }
    if journal.shared.is_some() {
        workspace::verify_integration_rename(&store.root, location)?;
    }
    checkpoint(Checkpoint::WorktreesVerified);
    if let Some(transfer) = journal.transfer_trust {
        trust::repair_rename(
            &store.root,
            &location.recorded_workspace,
            &location.workspace,
            transfer,
            false,
        )?;
    }
    checkpoint(Checkpoint::TrustTransferred);
    for (index, member) in members.iter().enumerate() {
        if let Some((path, bytes)) = registry::prepare_rename(
            store.registry(),
            &store.room_key(&member.location)?,
            &member.location.recorded_room,
            &member.location.room,
            true,
        )? {
            write_synced(&path, &bytes)?;
        } else {
            roomia_platform::fs::sync_dir(store.registry())?;
        }
        if member.before.id != journal.before.id {
            checkpoint(Checkpoint::PeerRegistryPublished(index));
        }
    }
    checkpoint(Checkpoint::RegistryPublished);
    for (index, member) in members.iter().enumerate() {
        let binding = member.binding_value(store)?;
        let path = store.binding(&member.before.id);
        let desired = serde_json::to_value(member.desired())?;
        if binding != desired {
            ensure!(
                binding == serde_json::to_value(member.before)?,
                "room binding changed before publication"
            );
            write_synced(&path, &serde_json::to_vec(&desired)?)?;
        } else {
            sync_parent(&path)?;
        }
        if member.before.id != journal.before.id {
            checkpoint(Checkpoint::PeerPublished(index));
        }
    }
    checkpoint(Checkpoint::Published);
    journal.phase = Phase::Committed;
    write_journal(&journal_path, journal)?;
    checkpoint(Checkpoint::Committed);
    Ok(())
}

fn verify_members(
    store: &Store,
    journal: &Journal,
    members: &[Member<'_>],
    published: bool,
) -> Result<()> {
    let peers = store.affected(&journal.before, &journal.target, journal.shared.is_some())?;
    ensure!(
        peers.iter().map(|peer| &peer.id).eq(members
            .iter()
            .map(|member| &member.before.id)
            .filter(|id| **id != journal.before.id)),
        "workspace room membership changed after rename intent"
    );
    for member in members {
        let actual = member.binding_value(store)?;
        ensure!(
            actual == serde_json::to_value(member.before)?
                || (published && actual == serde_json::to_value(member.desired())?),
            "room {} binding changed after rename intent",
            member.before.id
        );
    }
    Ok(())
}

fn verify_repairs(store: &Store, member: &Member<'_>, before_move: bool) -> Result<()> {
    let key = store.room_key(&member.location)?;
    let workspace = if before_move {
        &member.location.recorded_workspace
    } else {
        &member.location.workspace
    };
    member.repairs.verify_inventory(&store.root, &key)?;
    member.repairs.verify_checks()?;
    member.repairs.verify_pins(workspace, &key)?;
    for edit in member.repairs.edits() {
        edit.pending(&member.location, before_move)?;
    }
    Ok(())
}

fn source_trust(store: &Store, location: &RoomLocation) -> Result<bool> {
    let entries = trust::entries_in(&store.root)?;
    ensure!(
        !entries.contains(&location.workspace),
        "rename target already has a workspace trust entry"
    );
    Ok(entries.contains(&location.recorded_workspace))
}

fn workspace_config_edit(
    location: &RoomLocation,
    before_move: bool,
) -> Result<Option<super::ConfigEdit>> {
    let room = if before_move {
        &location.recorded_room
    } else {
        &location.room
    };
    prepare_edit(room, "room.toml", |text| {
        room::rebase_workspace_config(text, location, before_move)
    })
}

fn check_supported(
    store: &Store,
    location: &RoomLocation,
    before_move: bool,
    shared: bool,
) -> Result<()> {
    store.check_scope(location, shared)?;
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
        registry::prepare_rename(
            store.registry(),
            &room_key,
            &location.recorded_room,
            &location.room,
            false,
        )?;
        if location.room != location.recorded_room {
            registry::check_target(store.registry(), &room_key, &location.room)?;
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
    }
    let (project, room_dir) = if before_move {
        (&location.recorded_workspace, &location.recorded_room)
    } else {
        (&location.workspace, &location.room)
    };
    jobs::check_rename(room_dir)?;
    ensure!(
        (shared || workspace_config_edit(location, before_move)?.is_none())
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
    // An empty .git folder, such as the sandbox's placeholder, is not a repository.
    if room.ancestors().any(|ancestor| {
        let git = ancestor.join(".git");
        git.exists() && !fs::read_dir(&git).is_ok_and(|mut entries| entries.next().is_none())
    }) {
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

fn member_path<'a>(member: &'a Member<'_>, before_move: bool) -> &'a Path {
    if before_move {
        &member.location.recorded_room
    } else {
        &member.location.room
    }
}

fn hold_leases(
    store: &Store,
    journal: &Journal,
    location: &RoomLocation,
    members: &[Member<'_>],
    before_move: bool,
) -> Result<Vec<UnlockOnDrop>> {
    store.workspace_leases(journal, location).or_else(|error| {
        for member in members {
            let path = member_path(member, before_move);
            if path.join("jobs").is_dir() {
                jobs::check_rename(path)
                    .with_context(|| format!("checking rename room {}", member.before.id))?;
            }
        }
        Err(error)
    })
}

fn guard_members(
    members: &[Member<'_>],
    before_move: bool,
) -> Result<Vec<(UnlockOnDrop, UnlockOnDrop)>> {
    members
        .iter()
        .map(|member| {
            let path = member_path(member, before_move);
            let room = guard_room(member.before, path).or_else(|error| {
                if path.join("jobs").is_dir() {
                    jobs::check_rename(path)
                        .with_context(|| format!("checking rename room {}", member.before.id))?;
                }
                Err(error)
            })?;
            let jobs = guard_jobs(path)?;
            Ok((room, jobs))
        })
        .collect()
}

fn guard_jobs(room: &Path) -> Result<UnlockOnDrop> {
    let path = room.join("jobs");
    create_directory(&path)?;
    let jobs = roomia_platform::fs::open_dir_lock(&path)?;
    jobs.try_lock_file().with_context(|| {
        format!(
            "rename jobs directory is busy at {}{}",
            path.display(),
            holder_processes(&jobs)
        )
    })?;
    Ok(UnlockOnDrop(jobs))
}

/// `; PID 12 (roomia)`: the processes holding a lock that defers the rename, so the user knows
/// which one to wait for or stop. Empty when none can be seen.
fn holder_processes(file: &File) -> String {
    jobs::lock_holder_names(file)
        .map(|names| format!("; process {names}"))
        .unwrap_or_default()
}

fn matches_workspace(path: &Path, journal: &Journal) -> Result<bool> {
    Ok(directory_at(path, false)?.is_some_and(|(_, id)| id == journal.before.workspace_directory))
}

fn guard_room(binding: &Binding, path: &Path) -> Result<UnlockOnDrop> {
    let directory = open_directory(path)?;
    ensure!(
        DirectoryId::of_file(&directory)? == binding.room_directory,
        "rename room identity changed"
    );
    let lock = roomia_platform::fs::open_dir_lock(path)?;
    lock.try_lock_file().with_context(|| {
        format!(
            "rename room is busy at {}{}",
            path.display(),
            holder_processes(&lock)
        )
    })?;
    let lock = UnlockOnDrop(lock);
    verify_room(path, binding)?;
    Ok(lock)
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
    roomia_platform::fs::open_dir_nofollow(path)
        .with_context(|| format!("opening directory {}", path.display()))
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
    roomia_platform::fs::sync_dir(parent)?;
    Ok(())
}

/// Take the lock, waiting a short time before calling it busy. A process forked by another thread
/// holds a copy of every open descriptor until it execs, so a lock that was just released can look
/// taken for a few milliseconds.
fn lock_briefly(file: &File) -> Result<(), TryLockError> {
    const GRACE: Duration = Duration::from_millis(500);
    let deadline = Instant::now() + GRACE;
    loop {
        match file.try_lock_file() {
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

fn try_lock(path: &Path) -> Result<UnlockOnDrop> {
    let file = open_lock_file(path)?;
    lock_briefly(&file).with_context(|| format!("rename lock is busy at {}", path.display()))?;
    Ok(UnlockOnDrop(file))
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn write_journal(path: &Path, journal: &Journal) -> Result<()> {
    // Provider snapshots can contain private project settings and MCP environment values.
    let parent = path.parent().context("rename journal has no parent")?;
    let staged = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(staged.as_file(), journal)?;
    staged.as_file().sync_all()?;
    staged.persist(path)?;
    sync_parent(path)
}

fn write_synced(path: &Path, data: &[u8]) -> Result<()> {
    room::atomic_write(path, data)?;
    sync_parent(path)
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::{
        env,
        os::unix::fs::{MetadataExt, symlink},
        process::{Child, Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    use super::*;
    use crate::{
        merge_queue::{PendingMerge, QueuedState},
        room_locator::{Candidates, locate_in},
        state::test_state::StateHome,
        worker,
        workspace::{
            Access, LeftoverState, Workspace, Worktree, job_checkout, list_leftovers, recovery_for,
        },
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
        if action == "shared-state" {
            return verify_shared_state(&root);
        }
        if let Some(stage) = action.strip_prefix("shared-replay-") {
            return verify_shared_replay(&root, stage.parse()?);
        }
        let room = Room::open(old.join(".roomia"))?;
        if action == "land" {
            let id = JOBS[0];
            let pending = PendingMerge::load(&room, id)?;
            let outcome = merge_queue::process(&room, &jobs::Jobs::new(&room), id, pending);
            ensure!(outcome.state.landed(), "merge did not land: {outcome:?}");
            return Ok(());
        }
        let id = room.id()?.context("fixture has no ID")?;
        let store = Store::new(identities)?;
        start(
            &store,
            &id,
            room.path(),
            "new",
            |checkpoint| {
                if format!("{checkpoint:?}") == action {
                    fs::write(root.join("ready"), "").unwrap();
                    loop {
                        thread::park();
                    }
                }
            },
            None,
        )?;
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

    fn shared_fixture(root: &Path) -> Result<(Store, RoomId, RoomId)> {
        let (store, id) = fixture(root)?;
        ensure!(
            child(root, "init-shared")?.wait()?.success(),
            "shared room initialization failed"
        );
        let peer = read_marker(&root.join("side-room"))?.context("missing peer ID")?;
        Ok((store, id, peer))
    }

    fn file_identity(path: &Path) -> Result<(u64, u64)> {
        let metadata = fs::metadata(path)?;
        Ok((metadata.dev(), metadata.ino()))
    }

    #[test]
    fn shared_rename_keeps_the_lease_holders_ledger_approvals_and_trust() -> Result<()> {
        let root = crate::canonical_tempdir()?;
        ensure!(
            child(root.path(), "shared-state")?.wait()?.success(),
            "shared state fixture failed"
        );
        Ok(())
    }

    fn verify_shared_state(root: &Path) -> Result<()> {
        let (store, id, peer_id) = shared_fixture(root)?;
        let old = root.join("old");
        let room = Room::open(old.join(".roomia"))?;
        let peer = Room::open(root.join("side-room"))?;
        let binding = Binding::read(&store.identities, &id)?.context("missing binding")?;
        let state = store.root.join("workspaces").join(&binding.workspace_key);
        let lock = state.with_extension("lock");
        let tracking = state.with_extension("tracking.lock");
        let ledger = state.with_extension("json");
        let holders = state.with_extension("holders");
        let gate = state.with_extension("holders.lock");
        fs::create_dir_all(&holders)?;
        File::create(&gate)?;
        let holder = holders.join(format!("{}-job", binding.room_key));
        fs::write(&holder, "chair 1 in the shared checkout")?;
        let held = File::open(&holder)?;
        held.try_lock_file()?;

        let first = Workspace::lock(&room, Access::Shared)?;
        let second = Workspace::lock(&peer, Access::Shared)?;
        // Leave this participant on disk to exercise preservation independently of the lease.
        let _call = first.start(&room, "job")?;
        let while_held = File::open(&lock)?;
        assert!(matches!(
            while_held.try_lock_file(),
            Err(TryLockError::WouldBlock)
        ));
        let error = start(&store, &id, room.path(), "new", |_| {}, None).unwrap_err();
        assert!(format!("{error:#}").contains("chair 1 in the shared checkout"));
        drop(second);
        assert!(matches!(
            while_held.try_lock_file(),
            Err(TryLockError::WouldBlock)
        ));
        assert_eq!(
            fs::read_to_string(&holder)?,
            "chair 1 in the shared checkout"
        );
        drop(first);

        let writer = Workspace::lock(&peer, Access::Exclusive)?;
        let error = start(&store, &id, room.path(), "new", |_| {}, None).unwrap_err();
        assert!(format!("{error:#}").contains("chair 1 in the shared checkout"));
        assert!(matches!(
            while_held.try_lock_file_shared(),
            Err(TryLockError::WouldBlock)
        ));
        drop(writer);
        assert!(operation(&store).is_err());

        let task = worker::add(&room, "approved task", None, None, false)?;
        let approvals = store
            .root
            .join("approved")
            .join(format!("{}.jsonl", binding.room_key));
        let approval_bytes = fs::read(&approvals)?;
        let task_bytes = fs::read(&task)?;
        let ledger_bytes = fs::read(&ledger)?;
        let participant: serde_json::Value = serde_json::from_slice(&ledger_bytes)?;
        let key = format!("{}:job:0", binding.room_key);
        assert_eq!(participant["calls"][0]["key"].as_str(), Some(key.as_str()));
        let files = [&lock, &gate, &holder, &tracking, &ledger, &approvals];
        let before = files
            .iter()
            .map(|path| file_identity(path))
            .collect::<Result<Vec<_>>>()?;
        trust::set(&old, true)?;

        let new = start(&store, &id, room.path(), "new", |_| {}, None)?.workspace;
        let moved = Room::open(new.join(".roomia"))?;
        let moved_peer = Room::open(peer.path())?;
        let locations =
            [id, peer_id].map(|id| locate_in(&store.identities, &id, Candidates::default()));
        for location in locations {
            let location = location?;
            assert_eq!(location.workspace, new);
            assert_eq!(location.workspace_key, binding.workspace_key);
        }
        assert_eq!(
            before,
            files
                .iter()
                .map(|path| file_identity(path))
                .collect::<Result<Vec<_>>>()?
        );
        assert_eq!(fs::read(&ledger)?, ledger_bytes);
        assert_eq!(fs::read(&approvals)?, approval_bytes);
        assert!(matches!(
            File::open(&holder)?.try_lock_file_shared(),
            Err(TryLockError::WouldBlock)
        ));
        assert!(trust::is_trusted(&moved)? && trust::is_trusted(&moved_peer)?);
        let name = task.file_name().context("missing task name")?;
        assert_eq!(
            worker::list(&moved)?,
            vec![(moved.path().join("backlog").join(name), true)]
        );

        for room in [&moved, &moved_peer] {
            let reader = Workspace::lock(room, Access::Shared)?;
            assert!(matches!(
                while_held.try_lock_file(),
                Err(TryLockError::WouldBlock)
            ));
            drop(reader);
        }
        let alias = root.join("workspace-link");
        symlink(&new, &alias)?;
        let late = Room::init_with_workspace(root.join("late"), Some(&new))?;
        let late_id = late.enroll()?;
        let late_binding =
            Binding::read(&store.identities, &late_id)?.context("missing late binding")?;
        assert_eq!(late_binding.workspace_key, binding.workspace_key);
        fs::write(
            late.path().join("room.toml"),
            format!("workspace = {}\n", serde_json::to_string(&alias)?),
        )?;
        let late = Room::open(late.path())?;
        let late = Workspace::lock(&late, Access::Exclusive)?;
        assert!(matches!(
            while_held.try_lock_file_shared(),
            Err(TryLockError::WouldBlock)
        ));
        drop(late);
        assert!(
            !state
                .with_file_name(state::path_digest(&new))
                .with_extension("lock")
                .exists()
        );
        let workspace = Workspace::lock(&moved, Access::Shared)?;
        let call = workspace.start(&moved, "later")?;
        let observed: serde_json::Value = serde_json::from_slice(&fs::read(&ledger)?)?;
        let next = format!("{}:later:1", binding.room_key);
        assert_eq!(observed["calls"][0]["key"].as_str(), Some(key.as_str()));
        assert_eq!(observed["calls"][1]["key"].as_str(), Some(next.as_str()));
        call.finish()?;
        drop(workspace);

        fs::create_dir(&old)?;
        let replacement = Room::init_with_workspace(old.join(".roomia"), Some(&old))?;
        assert_ne!(replacement.enroll()?, moved.id()?.unwrap());
        assert!(trust::is_trusted(&peer).is_err());
        assert!(!trust::is_trusted(&replacement)?);
        let backlog = replacement.path().join("backlog");
        fs::create_dir(&backlog)?;
        let copied_task = backlog.join(name);
        fs::write(&copied_task, task_bytes)?;
        assert_eq!(worker::list(&replacement)?, vec![(copied_task, false)]);
        let replacement_lease = Workspace::lock(&replacement, Access::Exclusive)?;
        while_held.try_lock_file()?;
        while_held.unlock_file()?;
        drop(replacement_lease);
        Ok(())
    }

    #[test]
    fn shared_workspace_repairs_replay_after_each_new_write() -> Result<()> {
        for stage in 0..5 {
            let root = crate::canonical_tempdir()?;
            let action = format!("shared-replay-{stage}");
            ensure!(
                child(root.path(), &action)?.wait()?.success(),
                "shared replay fixture failed at stage {stage}"
            );
        }
        Ok(())
    }

    fn verify_shared_replay(root: &Path, stage: usize) -> Result<()> {
        let (store, id, peer_id) = shared_fixture(root)?;
        let old = root.join("old");
        let new = root.join("new");
        let side = root.join("side-room");
        let peer_index = if id < peer_id { 1 } else { 0 };
        // The detached peer is the only room that needs a config edit.
        let checkpoint = [
            Checkpoint::PeerKeyReserved(peer_index),
            Checkpoint::WorkspaceBound,
            Checkpoint::WorktreeFileRepaired(0),
            Checkpoint::PeerRegistryPublished(peer_index),
            Checkpoint::PeerPublished(peer_index),
        ][stage];
        trust::set(&old, true)?;
        kill_at(root, checkpoint)?;
        let operation = operation(&store)?;
        assert!(Room::open(&side).is_err());
        assert!(check_workspace_pending(&store.root, &old).is_err());
        assert!(check_workspace_pending(&store.root, &new).is_err());
        if checkpoint == Checkpoint::WorkspaceBound {
            let path = workspace_slots_path(&store.root);
            let expected = fs::read(&path)?;
            let mut slots: WorkspaceSlots = serde_json::from_slice(&expected)?;
            slots.get_mut(&old).context("missing retired slot")?.retired = false;
            let conflicting = serde_json::to_vec(&slots)?;
            fs::write(&path, &conflicting)?;
            let error = recover(&store, &operation, None).unwrap_err();
            assert!(format!("{error:#}").contains("workspace binding changed after rename intent"));
            assert_eq!(fs::read(&path)?, conflicting);
            fs::write(&path, expected)?;
        }
        if checkpoint == Checkpoint::PeerPublished(peer_index) {
            let path = store.root.join("trusted.json");
            let expected = fs::read(&path)?;
            let conflicting = serde_json::to_vec(&[&old, &new])?;
            fs::write(&path, &conflicting)?;
            let error = recover(&store, &operation, None).unwrap_err();
            assert!(format!("{error:#}").contains("workspace trust changed after rename intent"));
            assert_eq!(fs::read(&path)?, conflicting);
            fs::write(&path, expected)?;
        }
        let expected = recover(&store, &operation, None)?.workspace;
        assert_eq!(expected, new);
        assert_eq!(recover(&store, &operation, None)?.workspace, new);
        for id in [&id, &peer_id] {
            assert_eq!(
                locate_in(&store.identities, id, Candidates::default())?.workspace,
                new
            );
        }
        let room = Room::open(&side)?;
        assert_eq!(room.workspace(), new);
        assert!(trust::is_trusted(&room)?);
        Ok(())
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
        let root = crate::canonical_tempdir()?;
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
        let error = recover(&store, &operation, None).unwrap_err();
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
        let root = crate::canonical_tempdir()?;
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

    /// These tests predate the `leader` review default; they land jobs without a review.
    fn skip_review(room: &Room) -> Result<()> {
        let path = room.path().join("room.toml");
        let mut table: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
        if let Some(merge) = table
            .entry("merge")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
        {
            merge
                .entry("review")
                .or_insert_with(|| toml::Value::String("none".into()));
        }
        fs::write(path, toml::to_string(&table)?)?;
        Ok(())
    }

    fn pending_merge(room: &Room, id: &str) -> Result<PendingMerge> {
        skip_review(room)?;
        let worktree = Worktree::create(room, id)?;
        let file = format!("{id}.txt");
        fs::write(worktree.path.join(&file), format!("{id}\n"))?;
        let head = worktree.seal(id, &[file])?;
        Ok(PendingMerge::new(worktree, head))
    }

    fn write_fifo_entry(
        room: &Room,
        seq: u64,
        id: &str,
        owner: serde_json::Value,
        state: &str,
        pending: &PendingMerge,
    ) -> Result<(PathBuf, serde_json::Value)> {
        let queue = merge_queue::snapshot_dir(room)?;
        fs::create_dir_all(&queue)?;
        fs::write(queue.join("seq"), seq.to_string())?;
        let key = registry::storage_key(&registry::directory()?, room)?;
        let path = queue.join(format!("{seq:020}-{key}-{id}.json"));
        let parent = git(&room.workspace(), &["rev-parse", "HEAD"])?;
        let record = serde_json::json!({
            "room": owner,
            "id": id,
            "state": state,
            "pid": 0,
            "head": pending.head,
            "source": pending.worktree.merge_source(),
            "candidate": pending.worktree.candidate(&parent)?,
            "tested_parent": parent,
        });
        fs::write(&path, serde_json::to_vec(&record)?)?;
        Ok((path, record))
    }

    #[test]
    fn keeps_fifo_sequence_and_candidates_across_a_managed_rename() -> Result<()> {
        let root = crate::canonical_tempdir()?;
        assert!(child(root.path(), "init-git")?.wait()?.success());
        let _state = StateHome::set(root.path().join("state"));
        let room = Room::open(root.path().join("old/.roomia"))?;
        let owner = serde_json::to_value(room.id()?.context("missing room ID")?)?;
        let first = pending_merge(&room, JOBS[0])?;
        let second = pending_merge(&room, JOBS[1])?;
        let (first_path, first_record) =
            write_fifo_entry(&room, 41, JOBS[0], owner.clone(), "testing", &first)?;
        let (second_path, second_record) =
            write_fifo_entry(&room, 42, JOBS[1], owner, "queued", &second)?;
        let queue = merge_queue::snapshot_dir(&room)?;

        let new = rename(&room, "new")?.workspace;
        let moved = Room::open(new.join(".roomia"))?;
        assert_eq!(merge_queue::snapshot_dir(&moved)?, queue);
        assert_eq!(fs::read_to_string(queue.join("seq"))?, "42");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&first_path)?)?,
            first_record
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&second_path)?)?,
            second_record
        );
        assert_eq!(
            merge_queue::snapshot(&moved)?
                .entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            JOBS[..2]
        );

        let third = pending_merge(&moved, JOBS[2])?;
        let outcome = merge_queue::process(&moved, &jobs::Jobs::new(&moved), JOBS[2], third);
        assert!(outcome.state.landed(), "{outcome:?}");
        assert_eq!(git(&new, &["rev-parse", "HEAD~2"])?, first.head);
        assert_eq!(git(&new, &["rev-parse", "HEAD~1^2"])?, second.head);
        assert_eq!(fs::read_to_string(queue.join("seq"))?, "43");
        assert!(merge_queue::snapshot(&moved)?.entries.is_empty());
        Ok(())
    }

    #[test]
    fn resolves_legacy_fifo_room_paths_by_id_after_the_old_path_is_reused() -> Result<()> {
        let root = crate::canonical_tempdir()?;
        assert!(child(root.path(), "init-git")?.wait()?.success());
        let _state = StateHome::set(root.path().join("state"));
        let old = root.path().join("old");
        let room = Room::open(old.join(".roomia"))?;
        let id = room.id()?.context("missing room ID")?;
        let pending = pending_merge(&room, JOBS[0])?;
        let (path, legacy) = write_fifo_entry(
            &room,
            7,
            JOBS[0],
            serde_json::to_value(room.path())?,
            "queued",
            &pending,
        )?;

        let new = rename(&room, "new")?.workspace;
        let moved = Room::open(new.join(".roomia"))?;
        let mut expected = legacy.clone();
        expected["room"] = serde_json::to_value(&id)?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&path)?)?,
            expected
        );

        fs::create_dir(&old)?;
        let replacement = Room::init_with_workspace(old.join(".roomia"), Some(&old))?;
        assert_ne!(replacement.id()?.as_ref(), Some(&id));
        // Exercise the reader with the old on-disk format as well as the journal upgrade.
        fs::write(&path, serde_json::to_vec(&legacy)?)?;
        assert!(merge_queue::snapshot(&replacement)?.entries.is_empty());
        let view = merge_queue::snapshot(&moved)?;
        assert_eq!(view.entries.len(), 1);
        assert_eq!(view.entries[0].room, moved.path());
        assert_eq!(view.entries[0].head, pending.head);
        let next = pending_merge(&moved, JOBS[1])?;
        let outcome = merge_queue::process(&moved, &jobs::Jobs::new(&moved), JOBS[1], next);
        assert!(outcome.state.landed(), "{outcome:?}");
        assert_eq!(git(&new, &["rev-parse", "HEAD^1"])?, pending.head);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn repairs_integration_git_dependencies_during_rename_recovery() -> Result<()> {
        let root = crate::canonical_tempdir()?;
        assert!(child(root.path(), "init-git")?.wait()?.success());
        let _state = StateHome::set(root.path().join("state"));
        let store = Store::new(registry::identity_directory()?)?;
        let old = root.path().join("old");
        let new = root.path().join("new");
        let room = Room::open(old.join(".roomia"))?;
        let head = git(&old, &["rev-parse", "HEAD"])?;
        let checkout = workspace::integration_checkout(&room)?;
        checkout.checkout(&head)?;
        let path = checkout.path().to_owned();
        let git_dir = path
            .parent()
            .context("missing integration root")?
            .join("git");
        let alternates = git_dir.join("objects/info/alternates");
        let original = fs::read(&alternates)?;
        drop(checkout);

        kill_at(root.path(), Checkpoint::Moved)?;
        assert_eq!(fs::read(&alternates)?, original);
        assert_eq!(recover(&store, &operation(&store)?, None)?.workspace, new);
        assert_eq!(
            fs::read_to_string(&alternates)?,
            format!("{}\n", new.join(".git/objects").display())
        );
        assert_eq!(
            git(&git_dir, &["--git-dir=.", "show", "HEAD:project.txt"])?,
            "preserved"
        );

        let moved = Room::open(new.join(".roomia"))?;
        let checkout = workspace::integration_checkout(&moved)?;
        assert_eq!(checkout.path(), path);
        checkout.checkout(&head)?;
        Ok(())
    }

    #[test]
    fn an_active_landing_defers_rename_and_names_the_queue_process() -> Result<()> {
        let root = crate::canonical_tempdir()?;
        assert!(child(root.path(), "init-git")?.wait()?.success());
        let _state = StateHome::set(root.path().join("state"));
        let store = Store::new(registry::identity_directory()?)?;
        let old = root.path().join("old");
        let room = Room::open(old.join(".roomia"))?;
        let id = room.id()?.context("missing room ID")?;
        let key = Binding::read(&store.identities, &id)?
            .context("missing room binding")?
            .workspace_key;
        let pending = pending_merge(&room, JOBS[0])?;
        let lease = store.workspace_lease(&key)?;
        let mut landing = child(root.path(), "land")?;
        let pid = landing.id();
        let result = (|| -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if let Some(status) = landing.try_wait()? {
                    bail!("merge process exited before landing: {status}");
                }
                let view = merge_queue::snapshot(&room)?;
                if view
                    .entries
                    .iter()
                    .any(|entry| entry.state == QueuedState::Landing)
                {
                    break;
                }
                ensure!(
                    Instant::now() < deadline,
                    "merge process never reached landing"
                );
                thread::sleep(Duration::from_millis(5));
            }
            let queue = merge_queue::snapshot_dir(&room)?;
            let room_key = registry::storage_key(store.registry(), &room)?;
            let path = queue.join(format!("{:020}-{room_key}-{}.json", 1, JOBS[0]));
            let entry: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
            ensure!(
                entry["room"] == serde_json::to_value(&id)?,
                "merge entry has the wrong room UUID"
            );
            let error = rename(&room, "new").unwrap_err();
            ensure!(
                format!("{error:#}").contains(&format!("merge queue process PID {pid}")),
                "{error:#}"
            );
            ensure!(
                old.is_dir() && !root.path().join("new").exists(),
                "rename moved the workspace"
            );
            ensure!(
                operation(&store).is_err(),
                "rename recorded an intent during the landing"
            );
            Ok(())
        })();
        drop(lease);
        if result.is_err() {
            let _ = landing.kill();
        }
        let status = landing.wait()?;
        result?;
        assert!(status.success());
        assert_eq!(git(&old, &["rev-parse", "HEAD"])?, pending.head);
        assert_eq!(rename(&room, "new")?.workspace, root.path().join("new"));
        Ok(())
    }

    #[test]
    fn clean_dirty_and_saved_worktrees_survive_retry_salvage_and_cleanup() -> Result<()> {
        for action in ["init-retained", "init-retained-linked"] {
            let root = crate::canonical_tempdir()?;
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
                let root = crate::canonical_tempdir()?;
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
        let root = crate::canonical_tempdir()?;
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
        runner.lock_file()?;
        let error = rename(&room, "new").unwrap_err();
        assert!(format!("{error:#}").contains(&format!("{id}.run is still live")));
        drop(runner);
        assert!(operation(&store).is_err());
        assert!(old.is_dir());
        Ok(())
    }

    #[test]
    fn replay_refuses_changed_admin_pointers_before_writing_any_checkout() -> Result<()> {
        let root = crate::canonical_tempdir()?;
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
            let root = crate::canonical_tempdir()?;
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
            assert_eq!(recover(&store, &operation, None)?.workspace, new);
            assert_eq!(recover(&store, &operation, None)?.workspace, new);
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
            let root = crate::canonical_tempdir()?;
            let (store, id) = fixture(root.path())?;
            let old = root.path().join("old");
            let new = root.path().join("new");
            let result = start(
                &store,
                &id,
                &old.join(".roomia"),
                "new",
                |checkpoint| {
                    if checkpoint == Checkpoint::Marked {
                        if dangling {
                            symlink("absent", &new).unwrap();
                        } else {
                            fs::create_dir(&new).unwrap();
                        }
                    }
                },
                None,
            );
            let error = result.unwrap_err();
            assert!(format!("{error:#}").contains("atomic workspace rename failed"));
            let operation = operation(&store)?;
            assert!(recover(&store, &operation, None).is_err());
            assert!(old.join("project.txt").is_file());
            if dangling {
                assert_eq!(fs::read_link(&new)?, Path::new("absent"));
                fs::remove_file(&new)?;
            } else {
                assert!(fs::read_dir(&new)?.next().is_none());
                fs::remove_dir(&new)?;
            }
            assert_eq!(recover(&store, &operation, None)?.workspace, new);
        }
        Ok(())
    }

    #[test]
    fn missing_or_corrupt_intent_keeps_the_room_fenced() -> Result<()> {
        let root = crate::canonical_tempdir()?;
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
        assert!(recover(&store, &operation, None).is_err());
        fs::write(&path, bytes)?;
        let journal = read_journal(&store, &operation)?;
        let room_marker = &store.markers(&journal.before)[0];
        fs::remove_file(room_marker)?;
        assert!(check_pending(&store.identities, &id).is_err());
        let error = recover(&store, &operation, None).unwrap_err();
        assert!(format!("{error:#}").contains("rename marker is missing"));
        fs::write(room_marker, &operation)?;
        assert_eq!(
            recover(&store, &operation, None)?.workspace,
            root.path().join("new")
        );
        Ok(())
    }

    #[test]
    fn registry_and_approvals_follow_the_room_after_the_original_name_is_reused() -> Result<()> {
        let root = crate::canonical_tempdir()?;
        let _state = StateHome::set(root.path().join("state"));
        let old = root.path().join("old");
        fs::create_dir(&old)?;
        let room = Room::init_with_workspace(old.join(".roomia"), Some(&old))?;
        let store = Store::new(registry::identity_directory()?)?;
        let id = room.enroll()?;
        let now = chrono::Utc::now();
        registry::register_room(room.path(), now)?;
        let original_key = registry::storage_key(store.registry(), &room)?;
        trust::set(&old, true)?;

        let new = start(&store, &id, room.path(), "new", |_| {}, None)?.workspace;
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
    fn defers_busy_rooms_and_routing_repairs_before_intent() -> Result<()> {
        let root = crate::canonical_tempdir()?;
        let (store, id) = fixture(root.path())?;
        let old = root.path().join("old");
        let room = old.join(".roomia");
        let binding = Binding::read(&store.identities, &id)?.context("missing binding")?;
        let pid = std::process::id();
        // A shared-checkout writer without a holder label: the rename names its process.
        let lease = store.workspace_lease(&binding.workspace_key)?;
        let error = start(&store, &id, &room, "new", |_| {}, None).unwrap_err();
        assert!(format!("{error:#}").contains("rename lock is busy"));
        // Only Linux can list a lock's holders.
        if cfg!(target_os = "linux") {
            assert!(
                format!("{error:#}").contains(&format!("process PID {pid} (")),
                "{error:#}"
            );
        }
        drop(lease);
        let guard = open_directory(&room)?;
        guard.try_lock_file()?;
        let error = start(&store, &id, &room, "new", |_| {}, None).unwrap_err();
        assert!(format!("{error:#}").contains("rename room is busy"));
        if cfg!(target_os = "linux") {
            assert!(
                format!("{error:#}").contains(&format!("PID {pid}")),
                "{error:#}"
            );
        }
        // Unlock before closing: a child that a parallel test forked may still share the file.
        guard.unlock_file()?;
        drop(guard);

        let entry = store
            .registry()
            .join(format!("{}.json", &binding.room_key[..32]));
        fs::write(
            &entry,
            serde_json::to_vec(&serde_json::json!({
                "room": room,
                "jobs": {"job": {"pid": pid, "birth": jobs::process_birth(pid)}},
            }))?,
        )?;
        let error = start(&store, &id, &room, "new", |_| {}, None).unwrap_err();
        assert!(format!("{error:#}").contains("rename job job is still live"));
        assert!(
            format!("{error:#}").contains(&format!("runner PID {pid}")),
            "{error:#}"
        );
        fs::remove_file(entry)?;

        // A legacy runner: an empty lock file under a BSD flock.
        let runner_path = room.join("jobs/job.run");
        let runner = File::create(&runner_path)?;
        runner.lock_file()?;
        let error = start(&store, &id, &room, "new", |_| {}, None).unwrap_err();
        assert!(format!("{error:#}").contains("is still live"));
        assert!(
            format!("{error:#}").contains("deferred while legacy runner "),
            "{error:#}"
        );
        if cfg!(target_os = "linux") {
            assert!(
                format!("{error:#}").contains(&format!("legacy runner PID {pid} (")),
                "{error:#}"
            );
        }
        runner.unlock_file()?;
        drop(runner);
        fs::remove_file(runner_path)?;

        let handoff = room.join("jobs/handoff.json");
        fs::write(&handoff, r#"{"status":"handoff","pid":0}"#)?;
        let error = start(&store, &id, &room, "new", |_| {}, None).unwrap_err();
        assert!(format!("{error:#}").contains("rename job handoff is still live"));
        fs::remove_file(handoff)?;

        let leaders = store.root.join("leaders");
        fs::create_dir(&leaders)?;
        let leader = leaders.join(format!("{}-run.json", &binding.room_key[..32]));
        fs::write(&leader, "{}")?;
        let error = start(&store, &id, &room, "new", |_| {}, None).unwrap_err();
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
        let error = start(&store, &id, &room, "new", |_| {}, None).unwrap_err();
        assert!(
            format!("{error:#}").contains("retained worktrees require the project's Git directory")
        );
        fs::remove_dir(&worktree)?;
        fs::write(
            room.join("routing.toml"),
            format!(
                "[build]\nadapter = 'opencode'\nconfig_dir = {}\n",
                serde_json::to_string(&old)?
            ),
        )?;
        let error = start(&store, &id, &room, "new", |_| {}, None).unwrap_err();
        assert!(format!("{error:#}").contains("rename requires journaled config edits"));
        fs::remove_file(room.join("routing.toml"))?;
        ensure!(
            child(root.path(), "init-shared")?.wait()?.success(),
            "shared room initialization failed"
        );
        let peer = root.path().join("side-room");
        let guard = open_directory(&peer)?;
        guard.try_lock_file()?;
        let error = start(&store, &id, &room, "new", |_| {}, None).unwrap_err();
        assert!(
            format!("{error:#}").contains(&format!("rename room is busy at {}", peer.display()))
        );
        drop(guard);
        fs::create_dir_all(peer.join("jobs"))?;
        let runner_path = peer.join("jobs/side-job.run");
        let runner = File::create(&runner_path)?;
        runner.lock_file()?;
        let error = start(&store, &id, &room, "new", |_| {}, None).unwrap_err();
        assert!(format!("{error:#}").contains("side-job.run"));
        assert!(old.exists());
        assert!(operation(&store).is_err());
        Ok(())
    }
}

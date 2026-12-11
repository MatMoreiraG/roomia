//! The managed move for a cold, single-room workspace.

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read},
    path::{Component, Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use nix::{
    fcntl::{OFlag, RenameFlags, open, renameat2},
    sys::stat::Mode,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{RoomLocation, directory_at, path_config::prepare_edit, read_marker};
use crate::{
    registry,
    room::{self, Room},
    room_identity::{Binding, DirectoryId, RoomId},
    route, trust,
};

const VERSION: u32 = 1;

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
}

impl Journal {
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
        for (directory, prefix) in [
            ("leaders", format!("{short}-")),
            ("worktrees", format!("{room}-")),
        ] {
            let entries = match fs::read_dir(self.root.join(directory)) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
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
pub fn rename(room: &Room, name: &str) -> Result<PathBuf> {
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
) -> Result<PathBuf> {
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
    };
    let location = journal.location()?;
    let _leases = store.workspace_leases(&location)?;
    let _room = guard_room(&journal, &location.recorded_room)?;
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
pub fn recover_rename(operation: &str) -> Result<PathBuf> {
    recover(&Store::new(registry::identity_directory()?)?, operation)
}

fn recover(store: &Store, operation: &str) -> Result<PathBuf> {
    let _transaction = store.lock()?;
    let mut journal = read_journal(store, operation)?;
    let location = journal.location()?;
    if journal.phase == Phase::Committed {
        let _trust = trust::lock_updates(&store.root)?;
        store.clear_markers(&journal, &location)?;
        return Ok(location.workspace);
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
        journal.version == VERSION && journal.operation == operation,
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
) -> Result<PathBuf> {
    replay_steps(store, journal, parent, location, &mut checkpoint)
        .with_context(|| format!(
            "rename {} is pending; run `roomia rooms recover-rename {}` after resolving the reported error",
            journal.operation, journal.operation
        ))?;
    Ok(location.workspace.clone())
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
    if journal.phase == Phase::Ready {
        if !matches_workspace(&location.workspace, journal)? {
            ensure!(
                matches_workspace(&location.recorded_workspace, journal)?,
                "workspace source identity changed"
            );
            check_supported(store, location, true)?;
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
    }

    ensure!(
        matches_workspace(&location.workspace, journal)?,
        "workspace target identity changed"
    );
    verify_room(&location.room, &journal.before)?;
    check_supported(store, location, false)?;
    store.reserve_room_key(location)?;
    if journal.transfer_trust == Some(true) {
        trust::update_locked(&store.root, &location.workspace, true)?;
    }
    checkpoint(Checkpoint::TrustTransferred);
    if let Some((path, bytes)) = registry::prepare_rename(
        store.registry(),
        &store.room_key(location)?,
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
    }
    let (project, room_dir) = if before_move {
        (&location.recorded_workspace, &location.recorded_room)
    } else {
        (&location.workspace, &location.room)
    };
    for name in ["jobs", "saved"] {
        let path = room_dir.join(name);
        ensure!(
            !directory_has_entries(&path)?,
            "rename requires repair of {}",
            path.display()
        );
    }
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
    check_git(project, room_dir)
}

fn check_git(project: &Path, room: &Path) -> Result<()> {
    let git = project.join(".git");
    if occupied(&git)? {
        ensure!(
            fs::symlink_metadata(&git)?.is_dir(),
            "rename requires repair of linked Git metadata"
        );
        ensure!(
            !occupied(&git.join("worktrees"))?,
            "rename requires repair of linked Git worktrees"
        );
        let pins = Command::new("git")
            .args(["for-each-ref", "--count=1", "refs/roomia/worktrees"])
            .current_dir(project)
            .output()?;
        ensure!(
            pins.status.success(),
            "could not verify Roomia worktree refs"
        );
        ensure!(
            pins.stdout.is_empty(),
            "rename requires repair of Roomia worktree refs"
        );
        ensure!(
            Command::new("git")
                .args(["check-ignore", "-q", "--", "room-id"])
                .current_dir(room)
                .status()?
                .success(),
            "Git must exclude room-id"
        );
    }
    for ancestor in project.ancestors().skip(1) {
        if occupied(&ancestor.join(".git"))? {
            let output = Command::new("git")
                .args(["rev-parse", "--show-toplevel"])
                .env("LC_ALL", "C")
                .current_dir(ancestor)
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
        process::{Child, Stdio},
        thread,
        time::{Duration, Instant},
    };

    use super::*;
    use crate::room_locator::{Candidates, locate_in};

    const CHILD: &str = "room_locator::journal::tests::rename_child";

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
        let identities = root.join("state/roomia/rooms/by-id");
        if matches!(action.as_str(), "init" | "init-shared") {
            let room_path = if action == "init" {
                fs::create_dir(&old)?;
                fs::write(old.join("project.txt"), "preserved\n")?;
                old.join(".roomia")
            } else {
                root.join("side-room")
            };
            let id = Room::init_with_workspace(room_path, Some(&old))?.enroll()?;
            let filename = format!("{id}.json");
            fs::create_dir_all(&identities)?;
            fs::copy(
                registry::identity_directory()?.join(&filename),
                identities.join(filename),
            )?;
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
        let deadline = Instant::now() + Duration::from_secs(15);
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
            assert_eq!(recover(&store, &operation)?, new);
            assert_eq!(recover(&store, &operation)?, new);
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
            assert_eq!(recover(&store, &operation)?, new);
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
        assert_eq!(recover(&store, &operation)?, root.path().join("new"));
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

        let new = start(&store, &id, room.path(), "new", |_| {})?;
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
        let worktree = store
            .root
            .join("worktrees")
            .join(format!("{}-job", binding.room_key));
        fs::create_dir_all(&worktree)?;
        let error = start(&store, &id, &room, "new", |_| {}).unwrap_err();
        assert!(
            format!("{error:#}")
                .contains(&format!("rename requires repair of {}", worktree.display()))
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

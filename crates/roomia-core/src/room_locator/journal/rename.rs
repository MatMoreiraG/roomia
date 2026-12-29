use super::*;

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

pub(super) fn start(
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

pub(super) fn recover(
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

pub(super) fn read_journal(store: &Store, operation: &str) -> Result<Journal> {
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

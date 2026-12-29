use super::*;

pub(super) fn replay(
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

pub(super) fn finish(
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

pub(super) fn verify_members(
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

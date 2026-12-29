use super::*;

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
        format!("{error:#}").contains(&format!("rename requires repair of {}", leader.display()))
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
    assert!(format!("{error:#}").contains(&format!("rename room is busy at {}", peer.display())));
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

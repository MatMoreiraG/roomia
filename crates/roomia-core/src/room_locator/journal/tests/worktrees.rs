use super::*;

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
            let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&record_path)?)?;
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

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

mod replay;
mod worktrees;

use super::*;

pub(super) fn source_trust(store: &Store, location: &RoomLocation) -> Result<bool> {
    let entries = trust::entries_in(&store.root)?;
    ensure!(
        !entries.contains(&location.workspace),
        "rename target already has a workspace trust entry"
    );
    Ok(entries.contains(&location.recorded_workspace))
}

pub(super) fn workspace_config_edit(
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

pub(super) fn check_supported(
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

pub(super) fn check_git(project: &Path, room: &Path) -> Result<()> {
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

pub(super) fn hold_leases(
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

pub(super) fn guard_members(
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
pub(super) fn holder_processes(file: &File) -> String {
    jobs::lock_holder_names(file)
        .map(|names| format!("; process {names}"))
        .unwrap_or_default()
}

pub(super) fn matches_workspace(path: &Path, journal: &Journal) -> Result<bool> {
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

pub(super) fn verify_room(path: &Path, binding: &Binding) -> Result<()> {
    ensure!(
        directory_at(path, false)?.is_some_and(|(_, id)| id == binding.room_directory)
            && read_marker(path)?.as_ref() == Some(&binding.id)
            && Room::is_initialized(path),
        "rename room identity changed"
    );
    Ok(())
}

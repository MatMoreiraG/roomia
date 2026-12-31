use super::*;

/// `git diff --numstat` of a sealed job head against the starting commit of the job's checkout,
/// read-only. Run it off the UI thread: it starts Git.
pub fn job_changes(
    room: &Room,
    id: &str,
    head: &str,
) -> Result<Vec<crate::workspace::ChangedFile>> {
    crate::workspace::sealed_numstat(room, id, head)
}

/// Reports the workspace queue and the parked merges recorded in this room.
pub fn status(room: &Room) -> Result<Value> {
    Ok(serde_json::to_value(snapshot(room)?)?)
}

pub fn snapshot(room: &Room) -> Result<MergeQueueView> {
    snapshot_with_records(room, None)
}

pub(crate) fn snapshot_with_records(
    room: &Room,
    records: Option<MergeRecords>,
) -> Result<MergeQueueView> {
    let records = match records {
        Some(records) => records,
        None => Jobs::new(room).merge_records(Utc::now())?,
    };
    let queue = Queue {
        dir: snapshot_dir(room)?,
    };
    let job_records = records.jobs;
    let mut outside = records.outside;
    let mut length = 0;
    let mut testing = None;
    let mut entries = Vec::new();
    let batch = batch::running_members(&queue);
    for path in queue.line()? {
        if let Some(entry) = read_entry(&path)? {
            if !valid_id(&entry.id) {
                length += 1;
                continue;
            }
            let Ok(room_path) = entry.room.path(&path) else {
                length += 1;
                continue;
            };
            // The batch's owner works on every member, whatever became of a member's process.
            let batched = matches!(entry.state, EntryState::Testing | EntryState::Landing)
                && batch.contains(&file_name(&path));
            let alive = batched || entry.holder_alive(&room_path);
            let here = room_path == room.path();
            if here {
                if outside.iter().any(|known| known.id == entry.id) {
                    continue;
                }
                if entry.state == EntryState::Queued
                    && let Some(landing) = landed_outside::detect(
                        room,
                        &entry.id,
                        &entry.head,
                        entry.source.as_ref(),
                        Some(&serde_json::json!({"state": "queued"})),
                    )
                {
                    outside.push(OutsideMerge {
                        id: entry.id,
                        head: Some(entry.head),
                        outside: landing,
                        recorded: false,
                    });
                    continue;
                }
            }
            length += 1;
            // Several entries can be under test together; the first one's process runs the tests.
            if entry.state == EntryState::Testing && alive && testing.is_none() {
                testing = Some(QueueHead {
                    id: entry.id.clone(),
                    room: room_path.clone(),
                });
            }
            entries.push(QueuedMerge {
                id: entry.id,
                room: room_path,
                // A dead holder's entry waits for recovery by the next merge.
                state: match entry.state {
                    EntryState::Testing if alive => QueuedState::Testing,
                    EntryState::Landing if alive => QueuedState::Landing,
                    _ => QueuedState::Queued,
                },
                head: entry.head,
                batch: batched,
            });
        }
    }
    let (acknowledged_outside, landed_outside): (Vec<_>, Vec<_>) = outside
        .iter()
        .cloned()
        .partition(|known| known.outside.acknowledged.is_some());
    let landed_outside_count = outside.len();
    Ok(MergeQueueView {
        length,
        testing,
        parked: records
            .parked
            .into_iter()
            .filter(|parked| !outside.iter().any(|known| known.id == parked.id))
            .collect(),
        landed_outside,
        acknowledged_outside,
        landed_outside_count,
        job_records,
        landed_outside_share: landed_outside::share_percent(landed_outside_count, job_records),
        entries,
        branch: checkout_branch(&room.workspace()),
    })
}

/// Records externally landed entries whose queue runner has exited, without running tests.
pub(crate) fn reconcile_dead_outside(room: &Room, pending: &[OutsideMerge]) -> Result<()> {
    if !pending.iter().any(|entry| !entry.recorded) {
        return Ok(());
    }
    let queue = Queue {
        dir: snapshot_dir(room)?,
    };
    if !queue.dir.is_dir() {
        return Ok(());
    }
    let Some(_turn) = queue.try_turn()? else {
        return Ok(());
    };
    queue.verify_room(room)?;
    let jobs = Jobs::new(room);
    for path in queue.entries()? {
        let Some(entry) = read_entry(&path)? else {
            continue;
        };
        if !valid_id(&entry.id)
            || entry.state != EntryState::Queued
            || !pending
                .iter()
                .any(|found| !found.recorded && found.id == entry.id)
            || entry.room.path(&path).ok().as_deref() != Some(room.path())
            || entry.holder_alive(room.path())
        {
            continue;
        }
        let previous = previous_outcome(&jobs, &entry.id, entry.state.as_str());
        if let Some(landing) = landed_outside::detect(
            room,
            &entry.id,
            &entry.head,
            entry.source.as_ref(),
            Some(&previous),
        ) {
            let mut outcome = landing.outcome(&entry.head);
            outcome.source = entry.source;
            outcome.recovered = true;
            jobs.record_merge(&entry.id, outcome.to_value())?;
            queue.remove(&path)?;
        }
    }
    Ok(())
}

/// The branch checked out in `workspace`, from `.git/HEAD` (or the `HEAD` of the Git directory
/// a `.git` file points to), without running Git.
fn checkout_branch(workspace: &Path) -> Option<String> {
    let dot_git = workspace.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let text = fs::read_to_string(&dot_git).ok()?;
        let target = Path::new(text.strip_prefix("gitdir:")?.trim());
        workspace.join(target)
    };
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

pub(crate) fn snapshot_dir(room: &Room) -> Result<PathBuf> {
    let directory = state::base_path()?.join("workspaces");
    Ok(Queue::at(room, &directory)?.dir)
}

#[cfg(test)]
#[cfg(unix)]
mod tests;

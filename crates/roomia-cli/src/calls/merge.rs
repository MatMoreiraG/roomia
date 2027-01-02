use super::*;

pub fn worktrees(room: &Room, clean: bool) -> Result<()> {
    if clean {
        // #232: build output of jobs that can no longer return, left by earlier versions.
        for release in workspace::build_cache::sweep(room)? {
            for (folder, bytes) in &release.deleted {
                let size = workspace::human_bytes(*bytes);
                println!(
                    "deleted build output  {}  {} ({size})",
                    release.id,
                    folder.display()
                );
            }
            if let Some(error) = &release.error {
                println!("could not delete build output  {}  {error}", release.id);
            }
        }
    }
    let leftovers = workspace::list_leftovers(room)?;
    if !RoomPolicy::load(room.path())?.worktrees() {
        println!("Worktrees are off for this room ([workspace] worktrees = false).");
    }
    if let Ok(estimate) = workspace::checkout_estimate(room) {
        println!("{}", estimate.summary());
    }
    if leftovers.is_empty() {
        println!("No leftover worktrees.");
    }
    for leftover in leftovers {
        let state = match &leftover.state {
            LeftoverState::Merged => "merged",
            LeftoverState::Unsaved => "unsaved",
            LeftoverState::Unmerged => "unmerged",
            LeftoverState::Unreadable(_) => "unreadable",
            LeftoverState::PinOnly => "pin only",
        };
        let orphan = if leftover.job_record {
            ""
        } else {
            ", orphaned"
        };
        let path = leftover.path.display();
        let id = &leftover.id;
        println!("{state}{orphan}  {id}  {path}");
        if let LeftoverState::Unreadable(reason) = &leftover.state {
            println!("  {reason}");
        }
        if clean && leftover.clean(room)? {
            println!("  removed {path}");
        }
    }
    Ok(())
}

pub fn remove_worktree(room: &Room, id: &str, yes: bool) -> Result<()> {
    let plan = workspace::Removal::plan(room, id)?;
    println!("Removing job {id} deletes:");
    let gone = "(already gone)".to_owned();
    let shown = |path: &Option<PathBuf>| {
        path.as_ref()
            .map_or_else(|| gone.clone(), |path| path.display().to_string())
    };
    println!("  checkout      {}", shown(&plan.checkout));
    println!("  private repo  {}", shown(&plan.private_git));
    println!(
        "  ref           {}",
        plan.base_ref.as_ref().unwrap_or(&gone)
    );
    let at_least = if plan.partial { "at least " } else { "" };
    let size = workspace::human_bytes(plan.bytes);
    println!("  size          {at_least}{size}");
    match &plan.unlanded {
        Ok(commits) if commits.is_empty() => {}
        Ok(commits) => {
            println!(
                "This checkout holds commits that never landed ({}); they will be lost:",
                commits.len()
            );
            for commit in commits {
                println!("  {commit}");
            }
        }
        Err(reason) => println!("Could not check for commits that never landed: {reason}"),
    }
    match plan.uncommitted {
        Some(0) => {}
        Some(count) => println!("Uncommitted files in the checkout, also lost: {count}"),
        None if plan.checkout.is_some() => {
            println!("Could not check the checkout for uncommitted files.")
        }
        None => {}
    }
    if !yes {
        print!("Delete? [y/N] ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        ensure!(
            matches!(line.trim(), "y" | "Y" | "yes"),
            "cancelled; nothing was deleted (--yes skips the question)"
        );
    }
    plan.remove(room)?;
    println!("Removed job {id}.");
    Ok(())
}

pub fn retry_merge(room: &Room, id: &str) -> Result<Value> {
    let jobs = Jobs::new(room);
    let (id, pending) = jobs.begin_merge_retry(room, id)?;
    let outcome = merge_queue::land(room, &jobs, &id, pending);
    crate::plan::advance(room, &id);
    Ok(json!({"id": id, "merge": outcome?}))
}

/// Move the plan on for the job `result` names, if it names one.
fn advance_plan(room: &Room, result: &Value) {
    if let Some(id) = result["id"].as_str() {
        crate::plan::advance(room, id);
    }
}

/// `roomia merge revert`: take back a landed job's own changes, or those of `--only`, through the
/// merge queue.
pub fn revert_job(
    room: &Room,
    by: jobs::Reviewer,
    id: &str,
    only: Option<&[usize]>,
) -> Result<Value> {
    let result = merge_queue::revert_job(room, by, id, only)?;
    advance_plan(room, &result);
    Ok(result)
}

/// `merge_close` / `roomia merge close`: close a parked or blocked job as accepted, with a reason.
pub fn close_merge(room: &Room, id: &str, reason: &str) -> Result<Value> {
    Jobs::new(room)
        .close_merge(room, id, reason, false)?
        .context("the job was not closed")
}

/// `roomia job dismiss` on a parked or blocked job whose branch adds nothing: closes it as
/// accepted with the reason "no changes" first. Any other job, an unfinished one included (#412),
/// is left as it is.
pub fn close_unchanged(room: &Room, jobs: &Jobs, id: &str) -> Result<bool> {
    Ok(jobs.close_merge(room, id, "no changes", true)?.is_some())
}

/// `merge_ack` / `roomia merge ack`: acknowledge a landing outside the merge queue.
/// With `fixed` (`--job`), the leader fixed that job by hand: it is closed as accepted.
pub fn acknowledge_outside(
    room: &Room,
    id: &str,
    note: &str,
    fixed: Option<&str>,
) -> Result<Value> {
    ensure!(!note.trim().is_empty(), "the acknowledgement needs a note");
    let jobs = Jobs::new(room);
    let id = jobs.resolve_job_id(id)?;
    let fixed = fixed
        .map(|fixed| {
            jobs.resolve_job_id(fixed)
                .with_context(|| format!("job {fixed} is unknown"))
        })
        .transpose()?;
    jobs.acknowledge_hand_fix(&id, note, fixed.as_deref())
}

pub fn approve_review(
    room: &Room,
    by: jobs::Reviewer,
    id: &str,
    receipt: &str,
    reason: &str,
    drop: &[usize],
) -> Result<Value> {
    let result = merge_queue::approve_review_by(room, by, id, receipt, reason, drop)?;
    advance_plan(room, &result);
    Ok(result)
}

/// The send-back note with the line notes of `--line FILE:LINE NOTE`, given as pairs in `lines`.
/// Each file must be one the diff in review changes.
pub fn send_back_note(room: &Room, id: &str, note: &str, lines: &[String]) -> Result<String> {
    if lines.is_empty() {
        return Ok(note.into());
    }
    let notes = lines
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[line, note]| LineNote::parse(line, note))
        .collect::<Result<Vec<_>>>()?;
    let shown = Jobs::new(room).show_diff(room, id)?;
    ensure!(
        shown["waiting"] == true,
        "job {id} is not waiting for review"
    );
    let units = Jobs::new(room).review_units(
        room,
        &format!("id {}", shown["id"].as_str().unwrap_or_default()),
        shown["commit"].as_str().unwrap_or_default(),
    )?;
    for note in &notes {
        ensure!(
            units
                .iter()
                .any(|unit| unit.spans.iter().any(|span| span.path == note.path)),
            "the diff of job {id} does not change {}",
            note.path
        );
    }
    Ok(hunks::send_back_note(note, &notes))
}

pub fn send_back_review(room: &Room, id: &str, note: &str) -> Result<Value> {
    let result = roomia_core::adapter::send_back_for_review(room, id, note)?;
    advance_plan(room, &result);
    Ok(result)
}

/// `job_salvage` / `roomia merge salvage` (comms C12): land what a job that died mid-work left
/// in its kept checkout, through the same merge queue as a finished job. To let the
/// agent finish instead, call it again with `continue` set to the job ID.
pub fn salvage(room: &Room, id: &str) -> Result<Value> {
    let jobs = Jobs::new(room);
    let (id, pending) = jobs.begin_salvage(room, id)?;
    let outcome = merge_queue::land(room, &jobs, &id, pending);
    crate::plan::advance(room, &id);
    Ok(json!({"id": id, "salvaged": true, "merge": outcome?}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_an_unknown_job_by_hand_is_refused_before_anything_changes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(temp.path())?;
        let error = acknowledge_outside(&room, "abcde", "fixed", Some("abcde")).unwrap_err();
        assert!(!format!("{error:#}").is_empty());
        let error = acknowledge_outside(&room, "abcde", "  ", Some("abcde")).unwrap_err();
        assert!(error.to_string().contains("needs a note"));
        assert!(!room.path().join("jobs").exists() || Jobs::new(&room).overview()?.is_empty());
        Ok(())
    }
}

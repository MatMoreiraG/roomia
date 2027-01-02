use super::*;
use crate::merge_queue::test_support::git;
use crate::merge_queue::test_support::*;

#[test]
fn a_single_landing_survives_a_git_error_after_the_branch_moved() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = count_runs(&fx)?;
    let jobs = Jobs::new(&fx.room);
    let id = parked_job(&fx, &jobs, true)?;
    let (id, mut pending) = jobs.begin_merge_retry(&fx.room, &id)?;
    // Make the tested merge commit distinct from the sealed job head.
    let parent = commit(&fx.project, "other", "room work\n")?;
    let queue = fx.queue()?;
    let mut entry = fx.dead_entry(&id, EntryState::Queued, &pending.head, 0);
    entry.pid = process::id();
    entry.birth = jobs::process_birth(entry.pid);
    entry.source = Some(pending.worktree.merge_source());
    let path = queue.append(&fx.room, &entry)?;
    let turn = queue.try_turn()?.context("the turn is taken")?;
    let log = MergeLog::new(&fx.room, &id);
    let cancel = Cancel {
        room: fx.room.path(),
        id: &id,
        own: true,
    };
    let step = Step {
        room: &fx.room,
        pending: &mut pending,
        log: &log,
        cancel: &cancel,
        turn: &turn,
        path: &path,
        entry,
        partners: Vec::new(),
        resolve: &adapter::resolve_merge_conflict,
    };
    let result = run_entry_with(step, |step, candidate, parent, deliverables| {
        land_candidate(step, candidate, parent, deliverables)?;
        // Another commit can follow before the queue checks what Git did.
        commit(&fx.project, "later", "later work\n")?;
        Err(LandError::Failed(anyhow::anyhow!("late Git failure")))
    });
    let outcome = finish(&jobs, &log, &pending, &cancel, result, false);
    queue.remove(&path)?;
    drop(turn);
    jobs.finish_merge(&id, outcome.state.landed(), outcome.reason)?;

    let job = jobs.status(Some(&format!("id {id}")))?;
    let landed = git(&fx.project, &["rev-parse", "main^"])?;
    assert_ne!(landed, pending.head);
    assert_eq!(job["status"], "done", "{job}");
    assert_eq!(job["merge"]["state"], "accepted", "{job}");
    assert_eq!(job["merge"]["from"], parent);
    assert_eq!(job["merge"]["to"], landed);
    assert_eq!(job["merge"]["tested"], landed);
    assert_eq!(job["merge"]["tests"][0]["state"], "passed");
    assert!(snapshot(&fx.room)?.landed_outside.is_empty());
    assert_eq!(fs::read_to_string(runs)?, "run\n");
    assert!(fx.log(&id)?.contains("late Git failure"));
    Ok(())
}

#[test]
fn a_gate_is_held_only_for_low_memory_beside_another_gate() {
    // (free memory, other gates running, held)
    for (free, running, held) in [
        // Low memory and another gate running: hold, with no time limit.
        (Some(FLOOR - 1), 1, true),
        (Some(0), 3, true),
        // Never the only running gate.
        (Some(0), 0, false),
        // Enough memory, exactly the floor, or unknown memory never holds.
        (Some(FLOOR), 2, false),
        (Some(FLOOR * 4), 2, false),
        (None, 2, false),
    ] {
        assert_eq!(hold_gate(free, FLOOR, running), held, "{free:?} {running}");
    }
}

fn run_of(killed: bool, timed_out: bool, low_memory: bool) -> TestOutcome {
    let state = if timed_out {
        TestState::TimedOut
    } else {
        TestState::Failed
    };
    TestOutcome {
        state,
        counts: None,
        excerpt: String::new(),
        reason: None,
        commands: vec![test_runner::TestCommandOutcome {
            folder: PathBuf::new(),
            command: "cargo test".into(),
            state,
            status: None,
            timed_out,
            killed,
            low_memory,
            ceiling_hit: None,
            retried: false,
            first_failure: None,
            excerpt: String::new(),
            counts: None,
            skip_reason: None,
        }],
        covered: Vec::new(),
    }
}

#[test]
fn a_gate_reports_its_ceiling_even_when_the_host_has_memory() {
    let mut run = run_of(true, false, false);
    run.commands[0].ceiling_hit =
        Some("gate stopped after exceeding the 512 MiB memory ceiling".into());
    let reason = out_of_memory_reason(&run, "abc12").unwrap();
    assert!(reason.contains("512 MiB memory ceiling"));
    assert!(reason.contains("roomia merge retry abc12"));
}

#[test]
fn a_kill_or_timeout_under_low_memory_blocks_as_out_of_memory() {
    // (killed, timed out, low memory, blocks as out of memory)
    for (killed, timed_out, low_memory, blocks) in [
        (true, false, true, true),
        (false, true, true, true),
        // Enough memory keeps the failure's own wording.
        (true, false, false, false),
        (false, true, false, false),
        // Low memory alone, without a kill or timeout, is not an out-of-memory block.
        (false, false, true, false),
    ] {
        let reason = out_of_memory_reason(&run_of(killed, timed_out, low_memory), "abc12");
        if !blocks {
            assert_eq!(reason, None, "{killed} {timed_out} {low_memory}");
            continue;
        }
        let reason = reason.expect("out of memory");
        assert!(
            reason.starts_with(
                "out of memory while the gate ran; retry with roomia merge retry abc12"
            ),
            "{reason}"
        );
        assert!(!reason.contains("signal"), "{reason}");
    }
}

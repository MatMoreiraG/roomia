use super::*;
use crate::merge_queue::test_support::git;
use crate::merge_queue::test_support::*;

#[test]
fn unfinished_work_is_parked_only_when_there_is_work_to_review() -> Result<()> {
    let fx = Fixture::new()?;
    let jobs = Jobs::new(&fx.room);
    let empty = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let worktree = Worktree::create(&fx.room, id)?;
            let head = worktree.seal(id, &[])?;
            let pending = PendingMerge::new(worktree, head);
            jobs.save_reply(id, "Blocked: missing input")?;
            jobs.enter_merge(id)?;
            let outcome = park_unfinished(&fx.room, &jobs, id, &pending, "missing input");
            assert_eq!(outcome.state, MergeState::Blocked);
            assert!(outcome.recovery.is_none());
            assert!(!pending.worktree.path.exists());
            jobs.finish_merge(id, outcome.state.landed(), outcome.reason)?;
            Ok(id.to_owned())
        },
        |_| json!({"text": "Blocked: missing input"}),
    )?;
    let job = jobs.status(Some(&format!("id {empty}")))?;
    assert_eq!(job["status"], "blocked", "{job}");
    assert_eq!(job["merge"]["reason"], "unfinished: missing input");
    let changed = parked_job(&fx, &jobs, true)?;
    let view = snapshot(&fx.room)?;
    assert!(view.entries.is_empty());
    assert_eq!(view.parked.len(), 1);
    assert_eq!(view.parked[0].id, changed);
    assert!(Worktree::load(&fx.room, &changed).is_ok());
    Ok(())
}

/// #412: a job with no changes (no sealed paths, no deliverables) but with untracked files
/// (e.g. build artifacts) that declares unfinished ends as Blocked, not Parked.
/// The checkout is kept when untracked files exist.
#[test]
fn unfinished_with_untracked_files_but_no_changes_ends_blocked() -> Result<()> {
    let fx = Fixture::new()?;
    let jobs = Jobs::new(&fx.room);
    let id = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let worktree = Worktree::create(&fx.room, id)?;
            // Create an untracked file (simulating a build artifact)
            fs::write(worktree.path.join("build_artifact.o"), "binary")?;
            let head = worktree.seal(id, &[])?;
            let pending = PendingMerge::new(worktree, head);
            jobs.save_reply(id, "Left: waiting for input")?;
            jobs.enter_merge(id)?;
            let outcome = park_unfinished(&fx.room, &jobs, id, &pending, "waiting for input");
            assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
            assert!(
                outcome
                    .reason
                    .as_deref()
                    .unwrap()
                    .contains("unfinished: waiting for input")
            );
            jobs.finish_merge(id, outcome.state.landed(), outcome.reason)?;
            Ok(id.to_owned())
        },
        |_| json!({"text": "Left: waiting for input"}),
    )?;
    let job = jobs.status(Some(&format!("id {id}")))?;
    assert_eq!(job["status"], "blocked", "{job}");
    assert_eq!(job["merge"]["state"], "blocked", "{job}");
    assert!(
        job["merge"]["reason"]
            .as_str()
            .unwrap()
            .contains("unfinished: waiting for input")
    );
    // The checkout is kept because it has untracked files (build artifacts)
    assert!(Worktree::load(&fx.room, &id).is_ok());
    Ok(())
}

/// #412: a job with no changes at all must not stay in the merge queue.
#[test]
fn job_with_no_changes_does_not_enter_queue() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nsandbox_tests = false\n[tests]\nquick = ['false']\ncommand = 'false'\n")?;
    let jobs = Jobs::new(&fx.room);
    jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let worktree = Worktree::create(&fx.room, id)?;
            // No changes at all
            let head = worktree.seal(id, &[])?;
            let pending = PendingMerge::new(worktree, head);
            jobs.save_reply(id, "nothing to do")?;
            jobs.enter_merge(id)?;
            let outcome = fx.process(id, pending);
            assert!(outcome.state.landed(), "{outcome:?}");
            assert!(outcome.tests.is_empty());
            assert!(!fx.log(id)?.contains("queued as"));
            assert!(fx.queue()?.entries()?.is_empty());
            jobs.finish_merge(id, outcome.state.landed(), outcome.reason)?;
            Ok(id.to_owned())
        },
        |_| json!({"text": "nothing to do"}),
    )?;
    assert!(fx.queue()?.entries()?.is_empty());
    Ok(())
}

/// #412: a job that changed nothing and says its work was not completed is never done, also on
/// the paths that skip `park_unfinished` (a retry, a salvage) and behind an entry that a dead
/// process left in the queue.
#[test]
fn an_unchanged_job_that_was_not_completed_is_never_done() -> Result<()> {
    for left_behind in [false, true] {
        let fx = Fixture::new()?;
        fx.config("[merge]\nsandbox_tests = false\n[tests]\ncommand = 'true'\n")?;
        // No `run_sync`: the lock of a live runner would make the left entry read as alive.
        let records = fx.room.path().join("jobs");
        fs::create_dir_all(&records)?;
        fs::write(
            records.join("c.md"),
            "Done: nothing\nLeft: the task was not completed",
        )?;
        let worktree = Worktree::create(&fx.room, "c")?;
        let head = worktree.seal("c", &[])?;
        if left_behind {
            let entry = fx.dead_entry("c", EntryState::Queued, &head, 0);
            fx.queue()?.append(&fx.room, &entry)?;
        }

        let outcome = fx.process("c", PendingMerge::new(worktree, head));

        assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
        assert_eq!(
            outcome.reason.as_deref(),
            Some("unfinished: the task was not completed")
        );
        assert!(fx.queue()?.entries()?.is_empty());
    }
    Ok(())
}

#[test]
fn cancel_while_waiting_removes_the_entry() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nsandbox_tests = false\n[tests]\ncommand = 'sleep 1'\n")?;
    let a = fx.pending("a", "a", "a\n")?;
    let b = fx.pending("b", "b", "b\n")?;
    let (a_head, b_head) = (a.head.clone(), b.head.clone());
    let queue = fx.queue()?;

    let child = fork_merge(&fx, "a", a)?;
    wait_until("the first entry testing", || {
        entry_of(&queue, "a").is_some_and(|entry| entry.state == EntryState::Testing)
    })?;
    // Another thread has another state root, so give it the paths it needs.
    let (dir, jobs_dir) = (queue.dir.clone(), fx.room.path().join("jobs"));
    let canceller = thread::spawn(move || -> Result<()> {
        let queued = || {
            fs::read_dir(&dir).is_ok_and(|items| {
                items
                    .flatten()
                    .any(|item| item.file_name().to_string_lossy().ends_with("-b.json"))
            })
        };
        wait_until("the second entry", queued)?;
        // What `Jobs::cancel` leaves on a merging job.
        fs::create_dir_all(&jobs_dir)?;
        fs::write(
            jobs_dir.join("b.json"),
            r#"{"id": "b", "status": "failed", "error": "cancelled"}"#,
        )?;
        Ok(())
    });
    let second = fx.process("b", b);
    canceller.join().expect("canceller thread")?;

    assert_eq!(second.state, MergeState::Cancelled, "{second:?}");
    assert!(second.recovery.is_some());
    assert!(entry_of(&queue, "b").is_none());
    assert_eq!(exit_code(child)?, 0);
    assert!(fx.landed(&a_head)?);
    assert!(!fx.landed(&b_head)?);
    assert!(Worktree::load(&fx.room, "b").is_ok());
    assert!(queue.entries()?.is_empty());
    Ok(())
}

#[test]
fn cancelling_a_merging_job_stops_the_test_and_keeps_its_worktree() -> Result<()> {
    let fx = Fixture::new()?;
    let started = fx.dir.join("test-started");
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\ntest_timeout = '5s'\n[tests]\n\
             command = 'touch {}; sleep 30'\n",
        started.display()
    ))?;
    let queue = fx.queue()?;
    let jobs = Jobs::new(&fx.room);
    let id = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let pending = fx.pending(id, "job-file", "job changes\n")?;
            jobs.enter_merge(id)?;
            thread::scope(|scope| -> Result<()> {
                let cancel = scope.spawn(|| -> Result<()> {
                    wait_until("the test to start", || started.is_file())?;
                    assert_eq!(entry_of(&queue, id).unwrap().state, EntryState::Testing);
                    assert_eq!(jobs.status(Some(&format!("id {id}")))?["status"], "merging");
                    let cancelled = jobs.cancel(&format!("id {id}"))?;
                    assert_eq!(cancelled["status"], "failed");
                    assert_eq!(cancelled["error"], "cancelled");
                    Ok(())
                });
                let outcome = fx.process(id, pending);
                cancel.join().expect("canceller thread")?;
                assert_eq!(outcome.state, MergeState::Cancelled);
                assert_eq!(outcome.tests[0].state, "failed");
                assert!(!outcome.tests[0].retried);
                assert!(outcome.excerpt.contains("merge cancelled"));
                jobs.finish_merge(id, outcome.state.landed(), outcome.reason)
            })?;
            Ok(id.to_owned())
        },
        |_| json!({"text": "reply"}),
    )?;

    let job = jobs.status(Some(&format!("id {id}")))?;
    assert_eq!(job["status"], "failed");
    assert_eq!(job["error"], "cancelled");
    assert_eq!(job["merge"]["state"], "cancelled");
    assert!(job["merge"]["recovery"].is_string());
    assert_eq!(fx.head()?, fx.base);
    assert!(queue.entries()?.is_empty());
    assert_eq!(
        fs::read_to_string(Worktree::load(&fx.room, &id)?.path.join("job-file"))?,
        "job changes\n"
    );
    Ok(())
}

#[test]
fn retry_requeues_a_blocked_or_parked_job_and_updates_its_saved_reply() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config(
        "[merge]\nsandbox_tests = false\nretry_failed_test = false\n[tests]\ncommand = 'false'\n",
    )?;
    let jobs = Jobs::new(&fx.room);
    let (id, pending) = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let pending = fx.pending(id, "seed", "job edit\n")?;
            jobs.save_reply(id, "agent reply")?;
            jobs.save_merge_result(id, json!({"agent": "codex", "warning": "model warning"}))?;
            jobs.enter_merge(id)?;
            let outcome = fx.process(id, pending);
            assert_eq!(outcome.state, MergeState::TestsFailed);
            jobs.finish_merge(id, false, outcome.reason)?;
            assert_eq!(jobs.status(Some(&format!("id {id}")))?["status"], "blocked");
            // An older record of a blocked job can still name its chair; the retry gives it to
            // the queue while it merges (#318).
            let record = fx.room.path().join("jobs").join(format!("{id}.json"));
            let mut job: Value = serde_json::from_slice(&fs::read(&record)?)?;
            job["chair"] = json!(1);
            fs::write(&record, serde_json::to_vec(&job)?)?;
            fx.config("")?;
            fs::write(fx.project.join("seed"), "unsaved leader edit\n")?;
            // Start the retry before the original call saves its final result.
            jobs.begin_merge_retry(&fx.room, id)
        },
        |_| json!({"text": "stale runner reply"}),
    )?;
    let selector = format!("id {id}");
    let retried = jobs.status(Some(&selector))?;
    assert_eq!(retried["status"], "merging");
    assert!(retried["chair"].is_null(), "{retried}");
    assert!(jobs.begin_merge_retry(&fx.room, &id).is_err());
    let parked = fx.process(&id, pending);
    assert_eq!(parked.state, MergeState::Parked);
    jobs.finish_merge(&id, parked.state.landed(), parked.reason.clone())?;
    assert_eq!(
        fs::read_to_string(fx.project.join("seed"))?,
        "unsaved leader edit\n"
    );

    let queue = fx.queue()?;
    let mut entry = fx.dead_entry("other", EntryState::Testing, &fx.base, 0);
    let other_room = Room::init_with_workspace(fx.dir.join("other-room"), Some(&fx.project))?;
    entry.room = EntryRoom::Legacy(other_room.path().to_owned());
    entry.pid = process::id();
    entry.birth = jobs::process_birth(entry.pid);
    let testing = queue.append(&other_room, &entry)?;
    entry.id = "waiting".into();
    entry.state = EntryState::Queued;
    let waiting = queue.append(&other_room, &entry)?;
    assert_eq!(
        status(&fx.room)?,
        json!({
            "length": 2, "testing": {"id": "other", "room": other_room.path()},
            "parked": [{"id": id, "reason": parked.reason}],
            "landed_outside_count": 0, "job_records": 1, "landed_outside_share": 0.0,
        })
    );
    queue.remove(&testing)?;
    queue.remove(&waiting)?;

    fs::write(fx.project.join("seed"), "seed\n")?;
    let (retry_id, pending) = jobs.begin_merge_retry(&fx.room, &id)?;
    let accepted = fx.process(&retry_id, pending);
    assert_eq!(accepted.state, MergeState::AcceptedUnverified);
    jobs.finish_merge(&retry_id, accepted.state.landed(), accepted.reason)?;
    assert_eq!(jobs.status(Some(&selector))?["status"], "done");
    assert_eq!(
        status(&fx.room)?,
        json!({
            "length": 0, "testing": null, "parked": [],
            "landed_outside_count": 0, "job_records": 1, "landed_outside_share": 0.0,
        })
    );
    let result = jobs.result(&selector)?;
    assert_eq!(result["merge"]["state"], "accepted_unverified");
    assert_eq!(result["text"], "agent reply");
    assert_eq!(result["warning"], "model warning");
    assert!(result.get("worktree_merge_blocked").is_none());
    assert_eq!(fs::read_to_string(fx.project.join("seed"))?, "job edit\n");
    assert!(jobs.begin_merge_retry(&fx.room, &id).is_err());
    Ok(())
}

#[test]
fn a_failed_quick_check_resumes_the_agent_without_queuing_the_broken_job() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config(
        r#"
[merge]
sandbox_tests = false
batch = true
[check]
enabled = true
[tests]
quick = ['cat a; grep -qx fixed a']
command = 'echo normal'
"#,
    )?;
    let queue = Queue::locate(&fx.room)?;
    let (id, settled) = merge_with_fixes(&fx, "broken\n", None, &|room, id, prompt| {
        assert!(prompt.contains("broken"), "{prompt}");
        assert!(prompt.contains("fix round 1 of 2"), "{prompt}");
        assert!(!queue.dir.exists());
        assert!(!fx.log(id)?.contains("queued as"));
        commit(&Worktree::load(room, id)?.path, "a", "fixed\n")?;
        fix_turn()
    })?;
    assert_eq!(
        settled.outcome.state,
        MergeState::Accepted,
        "{:?}",
        settled.outcome
    );
    let check = settled.check.unwrap();
    assert_eq!((check.runs, check.resumes), (2, 1));
    assert_eq!(fs::read_to_string(queue.dir.join("seq"))?, "1");
    assert_eq!(fx.log(&id)?.matches("$ echo normal").count(), 1);
    Ok(())
}

#[test]
fn a_failed_test_run_resumes_the_agent_outside_the_queue_and_lands_the_fix() -> Result<()> {
    let fx = Fixture::new()?;
    let seen = fix_config(&fx, "enabled = true")?;
    let prompts = std::cell::RefCell::new(Vec::new());
    let (id, settled) = merge_with_fixes(&fx, "broken\n", None, &|room, id, prompt| {
        prompts.borrow_mut().push(prompt.to_owned());
        // The agent has a chair, and the queue goes on without the job.
        let record = fx.room.path().join("jobs").join(format!("{id}.json"));
        let job: Value = serde_json::from_slice(&fs::read(record)?)?;
        assert_eq!(job["status"], "running");
        assert!(!job["chair"].is_null(), "{job}");
        assert!(job["merge"].is_null(), "{job}");
        assert!(entry_of(&fx.queue()?, id).is_none());
        let other = fx.process("other", fx.pending("other", "other", "other\n")?);
        assert_eq!(other.state, MergeState::Accepted, "{other:?}");
        commit(&Worktree::load(room, id)?.path, "a", "fixed\n")?;
        fix_turn()
    })?;

    let outcome = &settled.outcome;
    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    // Both jobs landed, and the last test run saw the commit the branch is at now.
    assert_eq!(fs::read_to_string(fx.project.join("a"))?, "fixed\n");
    assert_eq!(fs::read_to_string(fx.project.join("other"))?, "other\n");
    let head = fx.head()?;
    assert_eq!(outcome.tested.as_deref(), Some(head.as_str()));
    assert_eq!(
        fs::read_to_string(&seen)?.lines().last(),
        Some(head.as_str())
    );
    let prompts = prompts.into_inner();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("broken"), "{}", prompts[0]);
    assert!(prompts[0].contains("fix round 1 of 2"), "{}", prompts[0]);
    let check = settled.check.expect("the check ran");
    assert_eq!(check.state, GateState::Passed);
    assert_eq!((check.runs, check.resumes), (2, 1));
    assert_eq!((check.tokens, check.fix_tokens), (116, 101));
    assert_eq!(settled.turn.expect("a fix round").usage.input_tokens, 100);
    let job = Jobs::new(&fx.room).status(Some(&format!("id {id}")))?;
    assert_eq!(job["status"], "done");
    Ok(())
}

#[test]
fn fix_rounds_stop_without_progress_and_at_the_limit() -> Result<()> {
    let fx = Fixture::new()?;
    let seen = fix_config(&fx, "enabled = true")?;
    let rounds = std::cell::Cell::new(0);
    let idle = |_: &Room, _: &str, _: &str| {
        rounds.set(rounds.get() + 1);
        fix_turn()
    };
    let (id, settled) = merge_with_fixes(&fx, "broken\n", None, &idle)?;
    assert_eq!(settled.outcome.state, MergeState::TestsFailed);
    let reason = settled.outcome.reason.unwrap_or_default();
    assert!(reason.contains("no progress"), "{reason}");
    assert!(reason.contains("broken"), "{reason}");
    assert!(reason.contains("roomia merge retry"), "{reason}");
    assert_eq!(rounds.get(), 1);
    let jobs = Jobs::new(&fx.room);
    let selector = format!("id {id}");
    assert_eq!(jobs.status(Some(&selector))?["status"], "blocked");

    // One gate with its required retry of the failed command.
    assert_eq!(fs::read_to_string(&seen)?.lines().count(), 2);
    assert!(fx.log(&id)?.contains("reusing the failed gate"));

    // A retry counts on: the failures the agent already saw do not resume it again.
    let (id, pending) = jobs.begin_merge_retry(&fx.room, &id)?;
    let settled = settle(&fx, &id, pending, None, &idle)?;
    let reason = settled.outcome.reason.unwrap_or_default();
    assert!(reason.contains("no progress"), "{reason}");
    assert_eq!(rounds.get(), 1);
    jobs.finish_merge(&id, false, Some(reason))?;

    assert_eq!(fs::read_to_string(&seen)?.lines().count(), 4);

    // Other failures after each round: `max_resumes` stops them.
    rounds.set(0);
    let (_, settled) = merge_with_fixes(&fx, "broken 0\n", None, &|room, id, _| {
        rounds.set(rounds.get() + 1);
        let content = format!("broken {}\n", rounds.get());
        commit(&Worktree::load(room, id)?.path, "a", &content)?;
        fix_turn()
    })?;
    assert_eq!(settled.outcome.state, MergeState::TestsFailed);
    let reason = settled.outcome.reason.unwrap_or_default();
    assert!(reason.contains("max_resumes = 2"), "{reason}");
    assert!(reason.contains("broken 2"), "{reason}");
    assert_eq!(rounds.get(), 2);
    assert_eq!(fx.head()?, fx.base);
    assert!(fx.queue()?.entries()?.is_empty());
    Ok(())
}

#[test]
fn an_empty_fix_commit_reuses_the_failure_but_a_changed_room_tree_runs_again() -> Result<()> {
    for moved in [false, true] {
        let fx = Fixture::new()?;
        let seen = fix_config(&fx, "enabled = true")?;
        let (id, settled) = merge_with_fixes(&fx, "broken\n", None, &|room, id, _| {
            git(
                &Worktree::load(room, id)?.path,
                &["commit", "--allow-empty", "-m", "unchanged"],
            )?;
            if moved {
                commit(&fx.project, "other", "room change\n")?;
            }
            fix_turn()
        })?;
        assert_eq!(settled.outcome.state, MergeState::TestsFailed);
        assert_eq!(
            fs::read_to_string(seen)?.lines().count(),
            if moved { 4 } else { 2 }
        );
        assert_eq!(fx.log(&id)?.contains("reusing the failed gate"), !moved);
    }
    Ok(())
}

#[test]
fn changing_the_test_command_after_a_failure_runs_the_new_gate() -> Result<()> {
    let fx = Fixture::new()?;
    fix_config(&fx, "enabled = true")?;
    let (_, settled) = merge_with_fixes(&fx, "broken\n", None, &|_, _, _| {
        fx.config(
            "[merge]\nsandbox_tests = false\n[check]\nenabled = true\n[tests]\ncommand = 'true'",
        )?;
        fix_turn()
    })?;
    assert_eq!(settled.outcome.state, MergeState::Accepted);
    Ok(())
}

fn no_fix(_: &Room, _: &str, _: &str) -> Result<adapter::Turn> {
    bail!("the agent must not be resumed")
}

/// #390: a job that only wrote under `deliverables/` is resumed once, also when it then removes
/// that file, and never again.
#[test]
fn a_job_that_only_wrote_deliverables_is_sent_back_once() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nsandbox_tests = false\n")?;
    let jobs = Jobs::new(&fx.room);
    let prompts = std::cell::RefCell::new(Vec::new());
    let idle = |room: &Room, id: &str, prompt: &str| {
        prompts.borrow_mut().push(prompt.to_owned());
        fs::remove_file(
            Worktree::load(room, id)?
                .path
                .join("deliverables/README.md"),
        )?;
        fix_turn()
    };
    let (id, outcome) = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let record = jobs.path(id, "json")?;
            let mut job: serde_json::Value = serde_json::from_slice(&fs::read(&record)?)?;
            job["access"] = json!({"edit": ["README.md"]});
            fs::write(&record, serde_json::to_vec(&job)?)?;
            let worktree = Worktree::create(&fx.room, id)?;
            fs::create_dir_all(worktree.path.join("deliverables"))?;
            fs::write(worktree.path.join("deliverables/README.md"), "readme\n")?;
            let head = worktree.seal(id, &[])?;
            jobs.save_reply(id, "reply")?;
            jobs.save_merge_result(id, json!({}))?;
            jobs.enter_merge(id)?;
            let pending = PendingMerge::new(worktree, head);
            let outcome = settle(&fx, id, pending, None, &idle)?.outcome;
            jobs.finish_merge(id, false, outcome.reason.clone())?;
            Ok((id.to_owned(), outcome))
        },
        |_| json!({"text": "reply"}),
    )?;

    assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
    let copy = fx.room.path().join("deliverables/README.md");
    let reason = outcome.reason.unwrap_or_default();
    assert!(reason.contains(&copy.display().to_string()), "{reason}");
    assert_eq!(prompts.borrow().len(), 1);
    assert!(prompts.borrow()[0].contains("declared README.md"));
    let selector = format!("id {id}");
    assert_eq!(jobs.status(Some(&selector))?["status"], "blocked");

    let (id, pending) = jobs.begin_merge_retry(&fx.room, &id)?;
    fs::create_dir_all(pending.worktree.path.join("deliverables"))?;
    fs::write(
        pending.worktree.path.join("deliverables/README.md"),
        "readme\n",
    )?;
    let outcome = settle(&fx, &id, pending, None, &no_fix)?.outcome;
    assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
    Ok(())
}

/// #355: a landed job read `done` before its `check` was saved.
#[test]
fn the_check_result_is_saved_with_the_merge_outcome() -> Result<()> {
    let fx = Fixture::new()?;
    fix_config(&fx, "enabled = true")?;
    let jobs = Jobs::new(&fx.room);
    for (content, status, check) in [
        ("broken\n", "merging", "blocked"),
        ("fixed\n", "done", "passed"),
    ] {
        jobs.run_sync(
            "codex",
            &Config::default(),
            "edit",
            |id| {
                let pending = fx.pending(id, "a", content)?;
                jobs.save_reply(id, "reply")?;
                jobs.save_merge_result(id, json!({}))?;
                jobs.enter_merge(id)?;
                // The queue alone: what it saved is what a reader sees, or a crash leaves,
                // before `process_and_fix` goes on.
                let outcome = fx.process(id, pending);
                let record = fx.room.path().join("jobs").join(format!("{id}.json"));
                let job: Value = serde_json::from_slice(&fs::read(record)?)?;
                assert_eq!(job["status"], status, "{outcome:?}");
                assert_eq!(job["result"]["check"]["state"], check, "{job}");
                jobs.finish_merge(id, outcome.state.landed(), outcome.reason)?;
                Ok(())
            },
            |_| json!({"text": "reply"}),
        )?;
    }
    Ok(())
}

#[test]
fn a_failure_blocks_at_once_when_no_session_can_resume_or_check_is_off() -> Result<()> {
    let fx = Fixture::new()?;
    fix_config(&fx, "enabled = true")?;
    let (_, settled) = merge_with_fixes(&fx, "broken\n", Some("no session"), &no_fix)?;
    assert_eq!(settled.outcome.state, MergeState::TestsFailed);
    let reason = settled.outcome.reason.unwrap_or_default();
    assert!(reason.contains("no session"), "{reason}");
    assert!(reason.contains("broken"), "{reason}");
    assert_eq!(settled.check.expect("the check ran").resumes, 0);

    fix_config(&fx, "enabled = false")?;
    let (_, settled) = merge_with_fixes(&fx, "broken\n", None, &no_fix)?;
    assert_eq!(settled.outcome.state, MergeState::TestsFailed);
    assert!(settled.check.is_none());
    assert_eq!(fx.head()?, fx.base);
    Ok(())
}

/// #339: the quota runs out after the round got its chair and no other account may take it.
#[test]
fn a_repair_no_account_can_take_blocks_the_job_and_does_not_count() -> Result<()> {
    let fx = Fixture::new()?;
    fix_config(&fx, "enabled = true\nmax_resumes = 1")?;
    let (id, settled) = merge_with_fixes(&fx, "broken\n", None, &|_, _, _| {
        Err(adapter::NoAccount("codex has no quota".into()).into())
    })?;
    assert_eq!(settled.outcome.state, MergeState::TestsFailed);
    let reason = settled.outcome.reason.unwrap_or_default();
    assert!(reason.contains("codex has no quota"), "{reason}");
    assert!(reason.contains("roomia merge retry"), "{reason}");
    let jobs = Jobs::new(&fx.room);
    let job = jobs.status(Some(&format!("id {id}")))?;
    assert_eq!(job["status"], "blocked", "{job}");
    assert_eq!(fx.head()?, fx.base);

    // With quota again, a retry gets the one round the room allows for the same failure.
    let (id, pending) = jobs.begin_merge_retry(&fx.room, &id)?;
    let settled = settle(&fx, &id, pending, None, &|room, id, _| {
        commit(&Worktree::load(room, id)?.path, "a", "fixed\n")?;
        fix_turn()
    })?;
    let outcome = settled.outcome;
    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    jobs.finish_merge(&id, true, None)?;
    Ok(())
}

#[test]
fn closing_a_parked_job_records_the_reason_and_needs_one() -> Result<()> {
    let fx = Fixture::new()?;
    let jobs = Jobs::new(&fx.room);
    let id = parked_job(&fx, &jobs, true)?;
    let selector = format!("id {id}");
    assert_eq!(jobs.status(Some(&selector))?["status"], "blocked");
    assert!(jobs.close_merge(&fx.room, &id, "  ", false).is_err());
    assert_eq!(jobs.status(Some(&selector))?["status"], "blocked");
    let before = fx.head()?;
    let closed = jobs.close_merge(&fx.room, &id, "leader landed it elsewhere", false)?;
    assert_eq!(closed.unwrap()["closed"], true);
    let view = jobs.status(Some(&selector))?;
    assert_eq!(view["status"], "done");
    assert_eq!(view["merge"]["state"], "accepted");
    assert_eq!(view["merge"]["reason"], "leader landed it elsewhere");
    assert_eq!(fx.head()?, before);
    // A closed job has no parked merge left to close or retry.
    assert!(jobs.close_merge(&fx.room, &id, "again", false).is_err());
    assert!(jobs.begin_merge_retry(&fx.room, &id).is_err());
    Ok(())
}

/// A finished job that landed `content` in `file`.
fn landed_job(fx: &Fixture, jobs: &Jobs, file: &str, content: &str) -> Result<String> {
    jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let pending = fx.pending(id, file, content)?;
            jobs.save_reply(id, "Done: x")?;
            jobs.save_merge_result(id, json!({"agent": "codex"}))?;
            jobs.enter_merge(id)?;
            let outcome = fx.process(id, pending);
            assert!(outcome.state.landed(), "{outcome:?}");
            jobs.finish_merge(id, true, None)?;
            Ok(id.to_owned())
        },
        |_| json!({"text": "reply"}),
    )
}

#[test]
fn a_revert_takes_back_only_that_jobs_changes() -> Result<()> {
    let fx = Fixture::new()?;
    let jobs = Jobs::new(&fx.room);
    let id = landed_job(&fx, &jobs, "feature", "job work\n")?;
    commit(&fx.project, "later", "later work\n")?;
    fs::write(fx.project.join("seed"), "uncommitted\n")?;
    let before = fx.head()?;

    let reverted = revert_job(&fx.room, jobs::Reviewer::User, &id, None)?;

    assert_eq!(reverted["reverts"], id.as_str(), "{reverted}");
    assert!(!fx.project.join("feature").exists(), "{reverted}");
    assert_eq!(
        fs::read_to_string(fx.project.join("later"))?,
        "later work\n"
    );
    assert_eq!(
        fs::read_to_string(fx.project.join("seed"))?,
        "uncommitted\n"
    );
    // A new commit on top: nothing is rewritten.
    assert_ne!(fx.head()?, before);
    git(
        &fx.project,
        &["merge-base", "--is-ancestor", &before, "HEAD"],
    )?;

    let again = revert_job(&fx.room, jobs::Reviewer::Leader, &id, None).unwrap_err();
    assert!(
        format!("{again:#}").contains("nothing to revert"),
        "{again:#}"
    );
    Ok(())
}

#[test]
fn a_revert_that_later_work_overlaps_is_refused_and_changes_nothing() -> Result<()> {
    let fx = Fixture::new()?;
    let jobs = Jobs::new(&fx.room);
    let id = landed_job(&fx, &jobs, "feature", "job work\n")?;
    commit(&fx.project, "feature", "later edit\n")?;
    let before = fx.head()?;

    let error = revert_job(&fx.room, jobs::Reviewer::User, &id, None).unwrap_err();

    let error = format!("{error:#}");
    assert!(error.contains("cannot revert job"), "{error}");
    assert!(error.contains("feature"), "{error}");
    assert_eq!(fx.head()?, before);
    assert_eq!(
        fs::read_to_string(fx.project.join("feature"))?,
        "later edit\n"
    );
    Ok(())
}

/// Thirty numbered lines, with those of `changed` replaced.
fn thirty_lines(changed: &[(usize, &str)]) -> String {
    (1..=30)
        .map(|number| {
            let text = changed.iter().find(|(at, _)| *at == number);
            text.map_or_else(
                || format!("line {number}\n"),
                |(_, text)| format!("{text}\n"),
            )
        })
        .collect()
}

/// A finished job that landed three changes: the new file `extra` (1), and line 2 (2) and
/// line 25 (3) of `lines`.
fn landed_in_parts(fx: &Fixture, jobs: &Jobs) -> Result<String> {
    commit(&fx.project, "lines", &thirty_lines(&[]))?;
    let id = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit in parts",
        |id| {
            let worktree = Worktree::create(&fx.room, id)?;
            commit(&worktree.path, "extra", "extra\n")?;
            let edited = thirty_lines(&[(2, "two"), (25, "twenty five")]);
            commit(&worktree.path, "lines", &edited)?;
            let head = worktree.seal(id, &[])?;
            jobs.save_reply(id, "Done: x")?;
            jobs.save_merge_result(id, json!({"agent": "codex"}))?;
            jobs.enter_merge(id)?;
            let outcome = fx.process(id, PendingMerge::new(worktree, head));
            assert!(outcome.state.landed(), "{outcome:?}");
            jobs.finish_merge(id, true, None)?;
            Ok(id.to_owned())
        },
        |_| json!({"text": "reply"}),
    )?;
    let units = jobs.landed_units(&fx.room, &id)?;
    assert_eq!(units.len(), 3, "{units:?}");
    assert_eq!(units[0].label(), "extra (whole: new file)");
    Ok(id)
}

/// The record of the job `reverted` names, as [`revert_job`] returned it.
fn revert_record(fx: &Fixture, reverted: &Value) -> Result<Vec<u8>> {
    let id = reverted["id"].as_str().context("no revert job")?;
    Ok(fs::read(
        fx.room.path().join("jobs").join(format!("{id}.json")),
    )?)
}

#[test]
fn parts_of_a_landed_job_are_reverted_one_after_another() -> Result<()> {
    let fx = Fixture::new()?;
    let jobs = Jobs::new(&fx.room);
    let id = landed_in_parts(&fx, &jobs)?;
    let units = jobs.landed_units(&fx.room, &id)?;
    let user = jobs::Reviewer::User;

    // One hunk goes back; the other one and the new file stay.
    let first = revert_job(&fx.room, user, &id, Some(&[2]))?;
    assert_eq!(
        fs::read_to_string(fx.project.join("lines"))?,
        thirty_lines(&[(25, "twenty five")]),
        "{first}"
    );
    assert!(fx.project.join("extra").exists());
    let record = revert_record(&fx, &first)?;
    let task = serde_json::from_slice::<Value>(&record)?["task"].to_string();
    assert!(
        task.contains(&format!("only change(s) 2 of job {id}")) && task.contains("lines @@"),
        "{task}"
    );
    // The job does not read as reverted, and its changes keep their numbers.
    assert_eq!(jobs::standing_revert(&record, jobs::Status::Done), None);
    assert_eq!(jobs.landed_units(&fx.room, &id)?, units);

    // The new file goes back whole.
    let second = revert_job(&fx.room, user, &id, Some(&[1]))?;
    assert!(!fx.project.join("extra").exists(), "{second}");
    assert_eq!(
        fs::read_to_string(fx.project.join("lines"))?,
        thirty_lines(&[(25, "twenty five")])
    );

    // Without a choice, what is left goes back.
    let rest = revert_job(&fx.room, user, &id, None)?;
    assert_eq!(
        fs::read_to_string(fx.project.join("lines"))?,
        thirty_lines(&[]),
        "{rest}"
    );
    Ok(())
}

#[test]
fn a_partial_revert_keeps_later_work_and_refuses_what_overlaps() -> Result<()> {
    let fx = Fixture::new()?;
    let jobs = Jobs::new(&fx.room);
    let id = landed_in_parts(&fx, &jobs)?;
    let later = [(2, "later two"), (14, "later"), (25, "twenty five")];
    commit(&fx.project, "lines", &thirty_lines(&later))?;
    let before = fx.head()?;
    let records = || -> Result<usize> {
        let mut count = 0;
        for entry in fs::read_dir(fx.room.path().join("jobs"))? {
            count += usize::from(entry?.path().extension().is_some_and(|ext| ext == "json"));
        }
        Ok(count)
    };
    let made = records()?;

    let error = revert_job(&fx.room, jobs::Reviewer::User, &id, Some(&[2])).unwrap_err();
    let error = format!("{error:#}");
    assert!(error.contains("CONFLICT in lines"), "{error}");
    assert_eq!(fx.head()?, before);
    assert_eq!(records()?, made);

    let reverted = revert_job(&fx.room, jobs::Reviewer::User, &id, Some(&[3]))?;
    assert_eq!(
        fs::read_to_string(fx.project.join("lines"))?,
        thirty_lines(&later[..2]),
        "{reverted}"
    );
    Ok(())
}

#[test]
fn a_partial_revert_needs_known_changes_and_all_of_them_are_a_full_one() -> Result<()> {
    let fx = Fixture::new()?;
    let jobs = Jobs::new(&fx.room);
    let id = landed_in_parts(&fx, &jobs)?;
    let before = fx.head()?;
    let refused: [(&[usize], &str); 3] = [
        (&[4], "there is no change 4"),
        (&[0, 1], "there is no change 0"),
        (&[], "name at least one"),
    ];
    for (only, why) in refused {
        let error = revert_job(&fx.room, jobs::Reviewer::User, &id, Some(only)).unwrap_err();
        assert!(format!("{error:#}").contains(why), "{error:#}");
    }
    assert_eq!(fx.head()?, before);

    let all = revert_job(&fx.room, jobs::Reviewer::User, &id, Some(&[1, 2, 3]))?;
    assert!(!fx.project.join("extra").exists(), "{all}");
    assert_eq!(
        fs::read_to_string(fx.project.join("lines"))?,
        thirty_lines(&[])
    );
    let record = revert_record(&fx, &all)?;
    assert_eq!(jobs::standing_revert(&record, jobs::Status::Done), Some(id));
    Ok(())
}

#[test]
fn only_the_user_chooses_what_to_revert_and_uncommitted_work_stays() -> Result<()> {
    let fx = Fixture::new()?;
    let jobs = Jobs::new(&fx.room);
    let id = landed_in_parts(&fx, &jobs)?;
    let before = fx.head()?;

    let error = revert_job(&fx.room, jobs::Reviewer::Leader, &id, Some(&[2])).unwrap_err();
    assert!(format!("{error:#}").contains("only the user"), "{error:#}");
    assert_eq!(fx.head()?, before);

    // Uncommitted work in the file the revert would change: nothing lands over it.
    let edited = thirty_lines(&[(2, "two"), (14, "not committed"), (25, "twenty five")]);
    fs::write(fx.project.join("lines"), &edited)?;
    let result = revert_job(&fx.room, jobs::Reviewer::User, &id, Some(&[2]));
    assert_eq!(
        fs::read_to_string(fx.project.join("lines"))?,
        edited,
        "{result:?}"
    );
    assert_eq!(fx.head()?, before);
    Ok(())
}

#[test]
fn a_job_that_never_landed_cannot_be_reverted() -> Result<()> {
    let fx = Fixture::new()?;
    let jobs = Jobs::new(&fx.room);
    let id = parked_job(&fx, &jobs, true)?;
    let error = revert_job(&fx.room, jobs::Reviewer::User, &id, None).unwrap_err();
    assert!(
        format!("{error:#}").contains("only a landed job"),
        "{error:#}"
    );
    Ok(())
}

/// A job that waits for review after changing `seed`.
fn reviewed_job(fx: &Fixture, jobs: &Jobs) -> Result<String> {
    jobs.run_sync(
        "codex",
        &Config::default(),
        "edit seed",
        |id| {
            let pending = fx.pending(id, "seed", "job change\n")?;
            jobs.enter_merge(id)?;
            assert_eq!(fx.process(id, pending).state, MergeState::WaitingForReview);
            Ok(id.to_owned())
        },
        |_| json!({"text": "agent reply"}),
    )
}

#[test]
fn an_unanswered_review_waits_unless_the_room_says_otherwise() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nreview = 'leader'\n")?;
    let jobs = Jobs::new(&fx.room);
    let id = reviewed_job(&fx, &jobs)?;
    let later = chrono::Utc::now() + chrono::Duration::days(30);
    assert!(jobs.answer_unanswered(&fx.room, later, None)?.is_empty());
    assert!(jobs.waiting_for_review(&id));
    assert_eq!(fx.head()?, fx.base);
    Ok(())
}

#[test]
fn an_unanswered_review_is_parked_after_the_delay() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nreview = 'leader'\nunanswered_review = 'park'\nunanswered_after = '1h'\n")?;
    let jobs = Jobs::new(&fx.room);
    let id = reviewed_job(&fx, &jobs)?;
    let now = chrono::Utc::now();
    assert!(jobs.answer_unanswered(&fx.room, now, None)?.is_empty());
    assert!(jobs.waiting_for_review(&id));

    let later = now + chrono::Duration::hours(2);
    let done = jobs.answer_unanswered(&fx.room, later, None)?;

    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(done[0]["action"], "parked", "{done:?}");
    let view = jobs.status(Some(&format!("id {id}")))?;
    assert_eq!(view["status"], "blocked", "{view}");
    assert_eq!(view["merge"]["state"], "parked", "{view}");
    assert_eq!(fx.head()?, fx.base);
    assert!(jobs.answer_unanswered(&fx.room, later, None)?.is_empty());
    Ok(())
}

/// A codex job that writes `file` and used `tokens`, in a room with `[merge] auto_review` and
/// `merge_config`, whose automatic reviewer is a fake agent ending its reply with `verdict`.
/// Returns the merge outcome, the job and how often the reviewer ran.
fn auto_reviewed(
    merge_config: &str,
    file: &str,
    tokens: u64,
    verdict: &str,
) -> Result<(Fixture, MergeOutcome, String, usize)> {
    let fx = Fixture::new()?;
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\nauto_review = true\n{merge_config}\n\
             [tests]\ncommand = 'true'\n"
    ))?;
    let calls = std::cell::Cell::new(0);
    let jobs = Jobs::new(&fx.room);
    let (id, outcome) = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit a file",
        |id| {
            let pending = fx.pending(id, file, "job = 1\n")?;
            fx.room.log_cost(serde_json::from_value(json!({
                "time": chrono::Utc::now(), "agent": "codex", "model": null, "effort": null,
                "input_tokens": tokens, "cached_tokens": 0, "output_tokens": 0,
                "seconds": 1.0, "session": "author", "job": id,
            }))?)?;
            jobs.enter_merge(id)?;
            jobs.auto_review_with(id, &pending, None, &|room, instance, mut config, prompt| {
                assert_eq!(instance.name(), "claude");
                assert_eq!(config.model.as_deref(), Some("haiku"));
                assert!(config.read_only);
                config.home = fx.dir.clone();
                adapter::call(
                    instance.adapter().name(),
                    room,
                    &config,
                    prompt,
                    |_, _, role, _, prompt| {
                        calls.set(calls.get() + 1);
                        assert_eq!(role.name, "intern");
                        assert!(!role.capabilities.unrestricted_shell());
                        assert!(prompt.contains("+job = 1"), "{prompt}");
                        let token = prompt
                            .split_whitespace()
                            .find(|word| word.starts_with("VERDICT-"))
                            .context("no verdict token")?;
                        adapter::turn(
                            Some("reviewer-session"),
                            Some(&format!("Read it.\n{token} {verdict}")),
                            adapter::Usage::default(),
                        )
                    },
                )
            })?;
            Ok((id.to_owned(), fx.process(id, pending)))
        },
        |_| json!({"text": "agent reply"}),
    )?;
    let calls = calls.get();
    Ok((fx, outcome, id, calls))
}

fn review_of(fx: &Fixture, id: &str, status: jobs::Status) -> Result<jobs::ReviewState> {
    let record = fs::read(fx.room.path().join("jobs").join(format!("{id}.json")))?;
    jobs::review_state(&record, status).context("a record")
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_cleared_risky_job_lands_marked_as_not_reviewed_by_a_person() -> Result<()> {
    let claude = "auto_review_agent = 'claude'";
    let (fx, outcome, id, calls) = auto_reviewed(claude, "config.toml", 100_000, "CLEAR")?;
    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert_eq!(calls, 1);
    assert_ne!(fx.head()?, fx.base);
    let tags = review_of(&fx, &id, jobs::Status::Done)?.tags;
    assert!(tags.not_reviewed && tags.auto_cleared, "{tags:?}");
    assert!(!tags.leader && !tags.user);
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn an_escalation_waits_for_review_with_its_reason() -> Result<()> {
    let claude = "auto_review_agent = 'claude'\nunanswered_review = 'land'";
    let (fx, outcome, id, calls) =
        auto_reviewed(claude, "config.toml", 100_000, "ESCALATE drops a check")?;
    assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
    assert_eq!(calls, 1);
    assert_eq!(fx.head()?, fx.base);
    let jobs = Jobs::new(&fx.room);
    let why = jobs.review_reason_of(&id).context("a reason")?;
    assert!(why.contains("drops a check"), "{why}");
    let review = review_of(&fx, &id, jobs::Status::Review)?;
    assert!(review.auto.is_some_and(|auto| !auto.cleared));
    // Silence does not land what the reviewer flagged.
    let done = jobs.answer_unanswered(&fx.room, chrono::Utc::now(), None)?;
    assert!(done.is_empty(), "{done:?}");
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_clear_verdict_lifts_no_hold_of_the_review_rule() -> Result<()> {
    let config = "auto_review_agent = 'claude'\nreview = 'always'";
    let (fx, outcome, id, calls) = auto_reviewed(config, "config.toml", 100_000, "CLEAR")?;
    assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
    assert_eq!(calls, 1);
    let why = Jobs::new(&fx.room)
        .review_reason_of(&id)
        .context("a reason")?;
    assert!(
        why.contains("always") && why.contains("cleared it"),
        "{why}"
    );
    Ok(())
}

#[test]
fn the_automatic_reviewer_is_not_called_when_it_may_not_clear() -> Result<()> {
    for (agent, file, tokens, reason) in [
        ("claude", "sandbox.toml", 100_000, "never clears"),
        ("claude", "config.toml", 1_000, "over 5%"),
        ("codex", "config.toml", 100_000, "author's provider"),
    ] {
        let config = format!("auto_review_agent = '{agent}'");
        let (fx, outcome, id, calls) = auto_reviewed(&config, file, tokens, "CLEAR")?;
        assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
        assert_eq!(calls, 0, "{file}");
        let why = Jobs::new(&fx.room)
            .review_reason_of(&id)
            .context("a reason")?;
        assert!(why.contains(reason), "{why}");
    }
    // A change that is not risky lands without a call.
    let (fx, outcome, _, calls) = auto_reviewed(
        "auto_review_agent = 'claude'",
        "notes.txt",
        100_000,
        "CLEAR",
    )?;
    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert_eq!(calls, 0);
    assert_ne!(fx.head()?, fx.base);
    Ok(())
}

/// "Review all with AI" (#255) on `ids` with `claude`, a fake agent ending its reply with
/// `verdict`.
fn review_all(fx: &Fixture, ids: &[String], verdict: &str) -> Result<jobs::BulkDone> {
    Jobs::new(&fx.room).bulk_review_with(
        &fx.room,
        "claude",
        ids,
        &|room, instance, mut config, prompt| {
            assert!(config.read_only);
            config.home = fx.dir.clone();
            adapter::call(
                instance.adapter().name(),
                room,
                &config,
                prompt,
                |_, _, role, _, prompt| {
                    assert_eq!(role.name, "intern");
                    assert!(
                        prompt.contains("The user asked for this review."),
                        "{prompt}"
                    );
                    let token = prompt
                        .split_whitespace()
                        .find(|word| word.starts_with("VERDICT-"))
                        .context("no verdict token")?;
                    adapter::turn(
                        Some("reviewer-session"),
                        Some(&format!("Read it.\n{token} {verdict}")),
                        adapter::Usage::default(),
                    )
                },
            )
        },
    )
}

/// A landed codex job that wrote `file`, with no party's review.
fn unreviewed_job(fx: &Fixture, jobs: &Jobs, file: &str) -> Result<String> {
    jobs.run_sync(
        "codex",
        &Config::default(),
        "edit a file",
        |id| {
            let pending = fx.pending(id, file, "job = 1\n")?;
            jobs.enter_merge(id)?;
            assert_eq!(fx.process(id, pending).state, MergeState::Accepted);
            Ok(id.to_owned())
        },
        |_| json!({"text": "agent reply"}),
    )
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_review_of_all_reads_what_a_model_may_and_marks_no_party() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nsandbox_tests = false\n[tests]\ncommand = 'true'\n")?;
    let jobs = Jobs::new(&fx.room);
    let plain = unreviewed_job(&fx, &jobs, "notes.txt")?;
    let sensitive = unreviewed_job(&fx, &jobs, "sandbox.toml")?;

    let plan = jobs.bulk_review_plan(&fx.room, "claude")?;
    assert_eq!(plan.jobs, std::slice::from_ref(&plain));
    assert_eq!(plan.skipped, 1);
    assert!(plan.tokens > 0);
    // The provider that wrote them reads none.
    let own = jobs.bulk_review_plan(&fx.room, "codex")?;
    assert_eq!((own.jobs.len(), own.skipped), (0, 2));

    let done = review_all(&fx, &plan.jobs, "CLEAR")?;
    assert_eq!(done.reviewed, std::slice::from_ref(&plain), "{done:?}");
    assert!(done.failed.is_empty(), "{done:?}");
    let review = review_of(&fx, &plain, jobs::Status::Done)?;
    assert!(review.tags.auto_cleared, "{:?}", review.tags);
    assert!(!review.tags.leader && !review.tags.user);
    assert!(review.auto.is_some_and(|auto| auto.cleared));
    assert!(jobs.bulk_review_plan(&fx.room, "claude")?.jobs.is_empty());

    // A model's verdict is no party's review, so both are still overdue in an hour.
    let hour = chrono::Duration::hours(1);
    let now = chrono::Utc::now();
    assert!(jobs.ask_leader_overdue(&fx.room, hour, now).is_err());
    let mut sent = jobs.ask_leader_overdue(&fx.room, hour, now + hour)?;
    sent.sort();
    let mut expected = [plain.clone(), sensitive];
    expected.sort();
    assert_eq!(sent, expected);
    let review = review_of(&fx, &plain, jobs::Status::Done)?;
    assert!(review.asked_leader && !review.overdue(hour, now + hour));
    // Each job is sent once.
    assert!(jobs.ask_leader_overdue(&fx.room, hour, now + hour).is_err());
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_review_of_all_leaves_a_waiting_job_in_review_on_its_chair() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nreview = 'leader'\n")?;
    let jobs = Jobs::new(&fx.room);
    let id = reviewed_job(&fx, &jobs)?;
    let chair = || -> Result<Value> {
        let record = fs::read(fx.room.path().join("jobs").join(format!("{id}.json")))?;
        Ok(serde_json::from_slice::<Value>(&record)?["chair"].clone())
    };
    let before = chair()?;

    let done = review_all(&fx, std::slice::from_ref(&id), "ESCALATE drops a check")?;
    assert_eq!(done.reviewed, std::slice::from_ref(&id), "{done:?}");
    assert_eq!(chair()?, before);
    let review = review_of(&fx, &id, jobs::Status::Review)?;
    assert!(
        review
            .auto
            .is_some_and(|auto| !auto.cleared && auto.reason == "drops a check")
    );

    let later = chrono::Utc::now() + chrono::Duration::hours(2);
    let sent = jobs.ask_leader_overdue(&fx.room, chrono::Duration::hours(1), later)?;
    assert_eq!(sent, std::slice::from_ref(&id));
    assert!(review_of(&fx, &id, jobs::Status::Review)?.asked_leader);
    Ok(())
}

#[cfg(unix)]
#[test]
fn an_unanswered_review_that_lands_reads_not_reviewed() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nreview = 'leader'\nunanswered_review = 'land'\n")?;
    let jobs = Jobs::new(&fx.room);
    let id = reviewed_job(&fx, &jobs)?;

    // A stand-in runner that exits at once: the test does its work below.
    let done = jobs.answer_unanswered(
        &fx.room,
        chrono::Utc::now(),
        Some(Path::new("/usr/bin/true")),
    )?;
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(done[0]["action"], "landing", "{done:?}");
    run_handed_off_approval(&fx.room, &id)?;

    assert_eq!(fs::read_to_string(fx.project.join("seed"))?, "job change\n");
    let record = fs::read(fx.room.path().join("jobs").join(format!("{id}.json")))?;
    let review = jobs::review_state(&record, jobs::Status::Done).context("a record")?;
    assert!(review.tags.not_reviewed, "{:?}", review.tags);
    assert!(!review.tags.leader && !review.tags.user);
    Ok(())
}

/// The job `guest` of a meeting guest: it changed `seed` and waits for the user, in a room that
/// reviews no other job.
fn waiting_guest(fx: &Fixture, jobs: &Jobs) -> Result<PendingMerge> {
    let pending = fx.pending("guest", "seed", "guest change\n")?;
    let record = jobs.path("guest", "json")?;
    fs::create_dir_all(record.parent().context("no jobs folder")?)?;
    fs::write(
        &record,
        serde_json::to_vec(&json!({
            "id": "guest", "status": "merging", "agent": "codex", "task": "Edit seed",
            "started": Utc::now(), "pid": process::id(),
            "birth": jobs::process_birth(process::id()),
            "meeting_guest": true,
        }))?,
    )?;
    let outcome = fx.process("guest", pending);
    assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
    PendingMerge::load(&fx.room, "guest")
}

fn guest_receipt(fx: &Fixture, jobs: &Jobs) -> Result<String> {
    let review = jobs.review_diff(&fx.room, "guest")?;
    Ok(review["receipt"].as_str().context("receipt")?.to_owned())
}

/// The user approves the guest's work for a runner that exits at once: the test does its work.
fn hand_off_guest(fx: &Fixture, jobs: &Jobs) -> Result<()> {
    let receipt = guest_receipt(fx, jobs)?;
    jobs.hand_off_approval_by(
        &fx.room,
        jobs::Reviewer::User,
        "guest",
        &receipt,
        "fine",
        &[],
        Some(Path::new("/usr/bin/true")),
    )?;
    Ok(())
}

#[test]
fn only_the_user_lands_a_meeting_guests_work() -> Result<()> {
    let fx = Fixture::new()?;
    let jobs = Jobs::new(&fx.room);
    waiting_guest(&fx, &jobs)?;
    let receipt = guest_receipt(&fx, &jobs)?;

    let error = approve_review(&fx.room, "guest", &receipt, "fine").unwrap_err();
    assert!(error.to_string().contains("only the user"), "{error:#}");
    let handed_off = jobs.hand_off_approval(&fx.room, "guest", &receipt, "fine");
    assert!(handed_off.is_err());
    assert!(jobs.waiting_for_review("guest"));
    assert_eq!(fx.head()?, fx.base);

    let user = jobs::Reviewer::User;
    approve_review_by(&fx.room, user, "guest", &receipt, "fine", &[])?;
    assert_eq!(
        fs::read_to_string(fx.project.join("seed"))?,
        "guest change\n"
    );
    Ok(())
}

#[test]
fn a_guests_commit_made_after_the_users_approval_waits_again() -> Result<()> {
    let fx = Fixture::new()?;
    let jobs = Jobs::new(&fx.room);
    let approved = waiting_guest(&fx, &jobs)?;
    hand_off_guest(&fx, &jobs)?;
    commit(&approved.worktree.path, "seed", "not approved\n")?;

    run_handed_off_approval(&fx.room, "guest")?;
    assert!(jobs.waiting_for_review("guest"));
    assert_eq!(fx.head()?, fx.base);
    let changed = PendingMerge::load(&fx.room, "guest")?.head;
    assert_ne!(changed, approved.head);
    assert_eq!(jobs.review_diff(&fx.room, "guest")?["commit"], changed);

    hand_off_guest(&fx, &jobs)?;
    run_handed_off_approval(&fx.room, "guest")?;
    assert_eq!(
        fs::read_to_string(fx.project.join("seed"))?,
        "not approved\n"
    );
    Ok(())
}

#[test]
fn silence_does_not_land_a_meeting_guests_work() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nunanswered_review = 'land'\n")?;
    let jobs = Jobs::new(&fx.room);
    waiting_guest(&fx, &jobs)?;
    jobs.answer_unanswered(
        &fx.room,
        chrono::Utc::now(),
        Some(Path::new("/usr/bin/true")),
    )?;
    run_handed_off_approval(&fx.room, "guest")?;
    assert!(jobs.waiting_for_review("guest"));
    assert_eq!(fx.head()?, fx.base);
    Ok(())
}

/// The queue process died after the user's approval, and another one takes its entry over.
#[test]
fn a_recovered_entry_of_a_guest_lands_only_the_commit_the_user_approved() -> Result<()> {
    for case in ["approved", "changed", "leader"] {
        let fx = Fixture::new()?;
        let jobs = Jobs::new(&fx.room);
        let approved = waiting_guest(&fx, &jobs)?;
        hand_off_guest(&fx, &jobs)?;
        let mut entry = fx.dead_entry("guest", EntryState::Queued, &approved.head, 0);
        entry.approved_at = jobs.review_approved_at("guest");
        let record = jobs.path("guest", "json")?;
        let mut job: Value = serde_json::from_slice(&fs::read(&record)?)?;
        job["pid"] = entry.pid.into();
        job["birth"] = json!(entry.birth);
        match case {
            "changed" => {
                commit(&approved.worktree.path, "seed", "not approved\n")?;
            }
            // As a roomia that let the leader approve a guest recorded it.
            "leader" => job["marks"] = json!({"leader": job["marks"]["user"]}),
            _ => {}
        }
        fs::write(&record, serde_json::to_vec(&job)?)?;

        let queue = fx.queue()?;
        let turn = queue.try_turn()?.context("the turn is taken")?;
        let path = queue.append(&fx.room, &entry)?;
        recover(&queue, &turn, &path, entry, fx.room.path())?;

        let landed = case == "approved";
        assert_eq!(fx.landed(&approved.head)?, landed, "{case}");
        assert_eq!(jobs.waiting_for_review("guest"), !landed, "{case}");
        assert_eq!(fx.head()? == fx.base, !landed, "{case}");
    }
    Ok(())
}

fn waiting_repair(fx: &Fixture, jobs: &Jobs, id: &str) -> Result<(PendingMerge, CheckRun)> {
    let pending = fx.pending(id, "a", "fixed\n")?;
    fs::create_dir_all(fx.room.path().join("jobs"))?;
    let pid = process::id();
    fs::write(
        jobs.path(id, "json")?,
        serde_json::to_vec(&json!({
            "id": id, "status": "merging", "agent": "codex", "task": "Fix a",
            "started": Utc::now(), "pid": pid, "birth": jobs::process_birth(pid),
            "leader_call": [pid, jobs::process_birth(pid)],
            "result": {"input_tokens": 10, "output_tokens": 5},
        }))?,
    )?;
    let run = CheckRun::Failed {
        digest: "the batch gate failed".into(),
    };
    assert!(jobs.save_batch_repair(
        id,
        None,
        jobs::Repair::new(&pending.head, run.clone(), "at a:1:1".into())
    )?);
    Ok((pending, run))
}

#[test]
fn an_unsuccessful_batch_repair_only_sends_the_unchanged_job_to_its_own_gate() -> Result<()> {
    for case in [
        "quota",
        "timeout",
        "chair",
        "dirty",
        "committed",
        "violation",
        "cancelled",
        "no tests",
    ] {
        let fx = Fixture::new()?;
        let seen = fix_config(&fx, "enabled = true\n[room]\nchairs = 1")?;
        let jobs = Jobs::new(&fx.room);
        let id = "repair";
        let (pending, _) = waiting_repair(&fx, &jobs, id)?;
        let head = pending.head.clone();
        match case {
            "chair" => {
                // The foreground call cannot take a chair held for the leader.
                fs::write(
                    jobs.path("held", "json")?,
                    serde_json::to_vec(&json!({
                        "id": "held", "status": "blocked", "agent": "codex", "task": "edit",
                        "started": Utc::now(), "pid": process::id(), "chair": 1, "session": "held"
                    }))?,
                )?;
            }
            "cancelled" => {
                jobs.cancel(id)?;
            }
            "no tests" => fx.config("[check]\nenabled = true")?,
            _ => {}
        }
        let result = settle(&fx, id, pending, None, &|room, id, _| {
            assert!(!seen.exists());
            match case {
                "chair" | "cancelled" => panic!("no repair should start"),
                "quota" => return Err(crate::quota::LimitReached("quota spent".into()).into()),
                "dirty" => fs::write(Worktree::load(room, id)?.path.join("a"), "partial")?,
                "committed" => {
                    commit(&Worktree::load(room, id)?.path, "a", "partial")?;
                }
                "violation" => {
                    jobs.record_call(id, None, None, None, Some("outside scope".into()))?;
                    bail!("outside scope")
                }
                _ => {}
            }
            Err(adapter::CallTimeout::Idle(SEC).into())
        });
        if matches!(case, "cancelled" | "violation") {
            assert!(result.is_err(), "{case}");
        } else {
            let outcome = result?.outcome;
            if matches!(case, "quota" | "timeout" | "chair") {
                assert_eq!(outcome.state, MergeState::Accepted, "{case}: {outcome:?}");
                assert_eq!(fs::read_to_string(&seen)?, format!("{head}\n"));
                assert_eq!(fx.head()?, head);
                assert!(jobs.batch_repair(id).is_none());
                continue;
            }
            assert_eq!(outcome.state, MergeState::Parked, "{case}: {outcome:?}");
        }
        assert!(!seen.exists(), "{case}");
        assert_eq!(fx.head()?, fx.base);
        assert!(Worktree::load(&fx.room, id).is_ok());
    }
    Ok(())
}

#[test]
fn a_batch_repair_recovers_before_dispatch_during_a_round_and_after_the_reply() -> Result<()> {
    for state in ["waiting", "running", "answered", "queued"] {
        let fx = Fixture::new()?;
        let seen = fix_config(&fx, "enabled = true")?;
        let jobs = Jobs::new(&fx.room);
        let id = "repair";
        let (pending, run) = waiting_repair(&fx, &jobs, id)?;
        let path = jobs.path(id, "json")?;
        let set_dead = |status: &str| -> Result<()> {
            let mut job: Value = serde_json::from_slice(&fs::read(&path)?)?;
            job["status"] = status.into();
            job["pid"] = (u32::MAX - 1).into();
            job["birth"] = 1.into();
            fs::write(&path, serde_json::to_vec(&job)?)?;
            Ok(())
        };
        let mut status = "merging";
        if state != "waiting" {
            let policy = RoomPolicy::load(fx.room.path())?;
            let (next, rounds) = jobs.after_queue_test(id, &policy.check, None, run)?;
            assert!(matches!(next, Next::Resume(_)));
            jobs.begin_fix(id, rounds)?;
            status = "running";
            if state != "running" {
                jobs.save_fix_result(
                    id,
                    pending.head.clone(),
                    json!({"text": "No fix is needed."}),
                )?;
                if state == "queued" {
                    jobs.enter_merge(id)?;
                    status = "merging";
                }
            }
        }
        set_dead(status)?;
        assert!(!seen.exists());
        if state == "running" {
            let lock = jobs
                .try_batch_repair_lock(id)?
                .context("could not take the repair lock")?;
            assert!(jobs.begin_merge_retry(&fx.room, id).is_err());
            // Unlocks: a process another test is forking can still hold the descriptor.
            drop(crate::state::UnlockOnDrop(lock));
        }
        if state == "queued" {
            let queue = fx.queue()?;
            let turn = queue.try_turn()?.context("the turn is taken")?;
            let mut entry = fx.dead_entry(id, EntryState::Queued, &pending.head, 0);
            entry.alone = true;
            entry.must_test = true;
            let path = queue.append(&fx.room, &entry)?;
            recover(&queue, &turn, &path, entry, fx.room.path())?;
            assert_eq!(
                jobs.finished_landing(id)
                    .context("missing recovered landing")?
                    .state,
                MergeState::Accepted
            );
            assert_eq!(fs::read_to_string(&seen)?.lines().count(), 1);
            assert!(jobs.batch_repair(id).is_none());
            continue;
        }
        let (_, pending) = jobs.begin_merge_retry(&fx.room, id)?;
        let calls = std::cell::Cell::new(0);
        let settled = settle(&fx, id, pending, None, &|_, _, prompt| {
            assert!(!seen.exists());
            assert!(prompt.contains("fix round 1"), "{prompt}");
            calls.set(calls.get() + 1);
            fix_turn()
        })?;
        assert_eq!(settled.outcome.state, MergeState::Accepted, "{state}");
        assert_eq!(
            calls.get(),
            usize::from(matches!(state, "waiting" | "running")),
            "{state}"
        );
        assert_eq!(fs::read_to_string(&seen)?.lines().count(), 1, "{state}");
        assert!(jobs.batch_repair(id).is_none(), "{state}");
    }
    Ok(())
}

use super::*;
use crate::merge_queue::test_support::git;
use crate::merge_queue::test_support::*;

#[test]
fn a_job_that_adds_nothing_closes_as_no_changes_and_one_that_adds_work_does_not() -> Result<()> {
    let fx = Fixture::new()?;
    let jobs = Jobs::new(&fx.room);
    let empty = parked_job(&fx, &jobs, false)?;
    let work = parked_job(&fx, &jobs, true)?;
    assert!(adds_nothing(&fx.room, &empty)?);
    assert!(!adds_nothing(&fx.room, &work)?);

    assert!(
        jobs.close_merge(&fx.room, &work, "no changes", true)?
            .is_none()
    );
    assert_eq!(
        jobs.status(Some(&format!("id {work}")))?["status"],
        "blocked"
    );

    assert!(
        jobs.close_merge(&fx.room, &empty, "no changes", true)?
            .is_some()
    );
    let view = jobs.status(Some(&format!("id {empty}")))?;
    assert_eq!(view["status"], "done");
    assert_eq!(view["merge"]["state"], "accepted");
    assert_eq!(view["merge"]["reason"], "no changes");
    // A done job is left alone by the dismissal path.
    assert!(
        jobs.close_merge(&fx.room, &empty, "no changes", true)?
            .is_none()
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn the_merge_gate_records_a_time_for_each_test_command() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[tests]\ncommand = \"true\"\n[merge]\nsandbox_tests = false\n")?;
    let jobs = Jobs::new(&fx.room);
    let id = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let pending = fx.pending(id, "feature", "one\n")?;
            jobs.save_reply(id, "reply")?;
            jobs.save_merge_result(id, json!({"agent": "codex"}))?;
            jobs.enter_merge(id)?;
            let outcome = fx.process(id, pending);
            assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
            jobs.finish_merge(id, true, None)?;
            Ok(id.to_owned())
        },
        |_| json!({"text": "reply"}),
    )?;
    let view = jobs.status(Some(&format!("id {id}")))?;
    let runs = &view["stages"]["test_commands"];
    assert_eq!(runs.as_array().map(Vec::len), Some(1), "{view}");
    assert_eq!(runs[0]["command"], "true");
    assert!(runs[0]["started"].is_string());
    assert!(runs[0]["finished"].is_string());
    Ok(())
}

/// Issue 123: a parked job stays parked while the branch lacks its work, and once someone
/// merges it by hand it reads as landed outside the queue (read-only first, then recorded
/// with the minutes by the next refresh), never as parked.
#[test]
fn a_parked_job_whose_commit_is_on_the_branch_landed_outside_the_queue() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nsandbox_tests = false\nland_when_dirty = \"never\"\n")?;
    let jobs = Jobs::new(&fx.room);
    let (id, head) = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let pending = fx.pending(id, "feature", "one\ntwo\n")?;
            let head = pending.head.clone();
            jobs.save_reply(id, "reply")?;
            jobs.save_merge_result(id, json!({"agent": "codex"}))?;
            jobs.enter_merge(id)?;
            fs::write(fx.project.join("seed"), "dirty\n")?;
            let outcome = fx.process(id, pending);
            assert_eq!(outcome.state, MergeState::Parked, "{outcome:?}");
            jobs.finish_merge(id, false, outcome.reason)?;
            Ok((id.to_owned(), head))
        },
        |_| json!({"text": "reply"}),
    )?;
    fs::write(fx.project.join("seed"), "seed\n")?;
    let selector = format!("id {id}");

    // Not on the branch, even after the branch moved: still parked.
    commit(&fx.project, "unrelated", "x\n")?;
    let view = snapshot(&fx.room)?;
    assert_eq!(view.parked.len(), 1, "{view:?}");
    assert!(view.landed_outside.is_empty(), "{view:?}");
    assert_eq!(jobs.status(Some(&selector))?["status"], "blocked");

    // Merging the job on another branch does not satisfy the queue's target.
    git(&fx.project, &["switch", "-qc", "other"])?;
    git(
        &fx.project,
        &["merge", "--no-ff", "-qm", "merge on another branch", &head],
    )?;
    assert_eq!(snapshot(&fx.room)?.parked.len(), 1);
    git(&fx.project, &["switch", "-q", "main"])?;

    // The leader merges the kept job head by hand.
    git(
        &fx.project,
        &["merge", "--no-ff", "-q", "-m", "merge by hand", &head],
    )?;
    let merged = fx.head()?;
    let view = snapshot(&fx.room)?;
    assert!(view.parked.is_empty(), "{view:?}");
    let [found] = view.landed_outside.as_slice() else {
        panic!("{view:?}");
    };
    assert_eq!(found.id, id);
    assert_eq!(view.landed_outside_count, 1);
    assert_eq!(view.job_records, 1);
    assert_eq!(view.landed_outside_share, Some(100.0));
    assert_eq!(found.outside.commit, merged);
    assert_eq!(found.outside.how, Some(Holds::Commits));
    assert!(found.outside.gate_skipped);
    assert_eq!(found.outside.author, "Test");
    assert!(
        found.outside.by.starts_with("Test (no Roomia mark"),
        "{found:?}"
    );
    assert!(
        found
            .outside
            .was
            .as_deref()
            .unwrap()
            .starts_with("landed by hand after: parked: ")
    );
    assert_eq!(
        found.outside.kind,
        Some(landed_outside::OutsideKind::HandLanding)
    );
    assert_eq!(
        found.outside.files,
        [crate::workspace::ChangedFile {
            path: "feature".into(),
            added: Some(2),
            removed: Some(0),
        }]
    );
    // A read-only view does not write the record.
    assert!(!found.recorded);
    let record: Value = serde_json::from_slice(&fs::read(
        fx.room.path().join("jobs").join(format!("{id}.json")),
    )?)?;
    assert_eq!(record["status"], "blocked");

    // Persist through the app refresh entry point, even after recovery removes the checkout.
    assert_eq!(Worktree::load(&fx.room, &id)?.cleanup(), None);
    crate::view::reconcile_outside_landings(&fx.room, &view)?;
    assert_eq!(jobs.status(Some(&selector))?["status"], "done");
    assert_eq!(jobs.status(Some(&selector))?["status"], "done");
    let result = jobs.result(&selector)?;
    assert_eq!(result["merge"]["state"], "landed_outside");
    assert_eq!(result["merge"]["outside"]["commit"], merged.as_str());
    assert!(result.get("worktree_merge_blocked").is_none());
    let minutes = fs::read_to_string(fx.room.path().join("minutes.md"))?;
    let line = format!("Job {id} landed outside the merge queue: commit {merged} by Test");
    assert_eq!(minutes.matches(&line).count(), 1, "{minutes}");
    assert!(minutes.contains("The gate was skipped"), "{minutes}");
    let view = snapshot(&fx.room)?;
    assert!(view.parked.is_empty());
    assert!(view.landed_outside[0].recorded);
    assert!(jobs.begin_merge_retry(&fx.room, &id).is_err());
    Ok(())
}

/// Acknowledging a landing outside the queue takes it out of the queue view; the view
/// keeps it in `acknowledged_outside`, which `roomia status --all` lists.
#[test]
fn acknowledging_a_landing_outside_hides_it_and_keeps_it_for_all() -> Result<()> {
    let fx = Fixture::new()?;
    let id = hand_merged_job(&fx)?;
    let view = snapshot(&fx.room)?;
    assert_eq!(view.landed_outside.len(), 1, "{view:?}");
    assert!(view.landed_outside[0].outside.acknowledged.is_none());

    let jobs = Jobs::new(&fx.room);
    assert!(jobs.acknowledge_outside("nosuch", "x").is_err());
    let result = jobs.acknowledge_outside(&id, " seen, hand merge ")?;
    assert_eq!(result["acknowledged"]["note"], "seen, hand merge");

    let view = snapshot(&fx.room)?;
    assert!(view.landed_outside.is_empty(), "{view:?}");
    assert!(view.parked.is_empty(), "{view:?}");
    let [kept] = view.acknowledged_outside.as_slice() else {
        panic!("{view:?}");
    };
    assert_eq!(kept.id, id);
    let ack = kept.outside.acknowledged.as_ref().expect("acknowledged");
    assert_eq!(ack.note, "seen, hand merge");
    assert!(!ack.at.is_empty());
    // The record still says it landed outside; acknowledging again keeps the first note.
    let again = jobs.acknowledge_outside(&id, "later")?;
    assert_eq!(again["acknowledged"]["note"], "seen, hand merge");
    Ok(())
}

/// A job the queue accepted in the ordinary way.
fn accepted_job(fx: &Fixture) -> Result<String> {
    let jobs = Jobs::new(&fx.room);
    jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let pending = fx.pending(id, "other", "other\n")?;
            jobs.save_reply(id, "reply")?;
            jobs.save_merge_result(id, json!({"agent": "codex"}))?;
            jobs.enter_merge(id)?;
            let outcome = fx.process(id, pending);
            jobs.finish_merge(id, outcome.state.landed(), outcome.reason)?;
            Ok(id.to_owned())
        },
        |_| json!({"text": "reply"}),
    )
}

fn reply_of(fx: &Fixture, id: &str) -> Result<String> {
    Ok(fs::read_to_string(
        fx.room.path().join("jobs").join(format!("{id}.md")),
    )?)
}

/// Makes the finished job a background one, whose result the unread list tracks, and marks
/// it seen: closing it by hand must bring it back once.
fn as_background_seen(fx: &Fixture, id: &str) -> Result<()> {
    let path = fx.room.path().join("jobs").join(format!("{id}.json"));
    let mut record: Value = serde_json::from_slice(&fs::read(&path)?)?;
    record["background"] = true.into();
    record["seen_at"] = "2026-12-10T11:44:15Z".into();
    fs::write(&path, serde_json::to_vec(&record)?)?;
    Ok(())
}

fn unread(fx: &Fixture, id: &str) -> bool {
    crate::jobs::statusline_jobs(fx.room.path())
        .iter()
        .any(|job| job.id == id && job.unread_finish())
}

/// The leader fixed a blocked job by hand and landed it: `merge ack --job` puts the diff in
/// its note, closes it as accepted, frees its chair and lists it once as unread.
#[test]
fn a_job_fixed_by_hand_is_closed_as_accepted_with_its_diff() -> Result<()> {
    let fx = Fixture::new()?;
    let id = hand_merged_job(&fx)?;
    let jobs = Jobs::new(&fx.room);
    as_background_seen(&fx, &id)?;
    assert!(!unread(&fx, &id));
    let result = jobs.acknowledge_hand_fix(&id, "fixed the conflict", Some(&id))?;
    assert_eq!(result["closed"], id.as_str());
    assert_eq!(result["acknowledged"]["note"], "fixed the conflict");

    let reply = reply_of(&fx, &id)?;
    assert!(reply.starts_with("reply\n\n## Fixed by hand"), "{reply}");
    assert!(reply.contains("fixed by hand by the leader: fixed the conflict"));
    assert!(reply.contains("feature"), "{reply}");
    assert!(reply.contains("+two"), "{reply}");
    assert!(!reply.contains("unavailable"), "{reply}");

    let status = jobs.status(Some(&id))?;
    assert_eq!(status["status"], "done");
    assert_eq!(status["merge"]["state"], "accepted");
    assert!(
        status["merge"]["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("fixed by hand by the leader"))
    );
    assert!(status["chair"].is_null(), "{status}");
    assert!(unread(&fx, &id));
    // The leader reads and dismisses it like any other finished job.
    jobs.dismiss(&id)?;
    assert!(!unread(&fx, &id));
    Ok(())
}

/// Without a readable diff the note says so, and still names the files it changed.
#[test]
fn a_hand_fix_without_a_diff_says_so() -> Result<()> {
    let fx = Fixture::new()?;
    let id = hand_merged_job(&fx)?;
    let jobs = Jobs::new(&fx.room);
    jobs.acknowledge_fixed(&id, "fixed it", Some(&id), |_| None)?;
    let reply = reply_of(&fx, &id)?;
    assert!(
        reply.contains("The hand-made diff is unavailable"),
        "{reply}"
    );
    assert!(!reply.contains("```diff"), "{reply}");
    Ok(())
}

#[test]
fn a_long_hand_diff_is_cut_with_a_marker() {
    let text: String = (0..250).map(|n| format!("line {n}\n")).collect();
    let capped = crate::landed_outside::cap_lines(&text, 200);
    assert_eq!(capped.lines().count(), 201);
    assert!(capped.ends_with("[diff truncated: 50 more lines not shown]"));
    assert_eq!(crate::landed_outside::cap_lines("a\nb", 200), "a\nb");
}

#[test]
fn an_unknown_dismissed_or_accepted_job_is_refused_and_nothing_changes() -> Result<()> {
    let fx = Fixture::new()?;
    let id = hand_merged_job(&fx)?;
    let jobs = Jobs::new(&fx.room);
    let before = reply_of(&fx, &id)?;
    let error = jobs
        .acknowledge_fixed(&id, "x", Some("zzzzz"), |_| Some("d".into()))
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("zzzzz is unknown"),
        "{error:#}"
    );
    assert_eq!(reply_of(&fx, &id)?, before);
    assert!(!jobs.status(Some(&id))?["merge"]["outside"]["acknowledged"].is_object());
    assert_eq!(jobs.status(Some(&id))?["merge"]["state"], "landed_outside");
    assert!(
        jobs.acknowledge_hand_fix("nosuch", "x", Some("nosuch"))
            .is_err()
    );

    // A dismissed job is not closed.
    jobs.dismiss(&id)?;
    let error = jobs.acknowledge_hand_fix(&id, "x", Some(&id)).unwrap_err();
    assert!(format!("{error:#}").contains("dismissed"), "{error:#}");
    assert_eq!(reply_of(&fx, &id)?, before);
    assert_eq!(jobs.status(Some(&id))?["merge"]["state"], "landed_outside");

    // A job the queue accepted is already accepted.
    let other = accepted_job(&fx)?;
    let error = jobs
        .acknowledge_hand_fix(&id, "x", Some(&other))
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("already accepted"),
        "{error:#}"
    );
    let state = jobs.status(Some(&other))?["merge"]["state"].clone();
    assert!(state.as_str().is_some_and(|s| s.starts_with("accepted")));
    Ok(())
}

#[test]
fn closing_a_job_by_hand_twice_changes_nothing() -> Result<()> {
    let fx = Fixture::new()?;
    let id = hand_merged_job(&fx)?;
    let jobs = Jobs::new(&fx.room);
    let first = jobs.acknowledge_hand_fix(&id, "first", Some(&id))?;
    let reply = reply_of(&fx, &id)?;
    let status = jobs.status(Some(&id))?;
    let again = jobs.acknowledge_hand_fix(&id, "second", Some(&id))?;
    assert_eq!(again["already"], true);
    assert_eq!(again["acknowledged"], first["acknowledged"]);
    assert_eq!(reply_of(&fx, &id)?, reply);
    assert_eq!(reply.matches("## Fixed by hand").count(), 1);
    assert_eq!(jobs.status(Some(&id))?, status);
    // Even after the leader dismissed the result.
    jobs.dismiss(&id)?;
    assert_eq!(
        jobs.acknowledge_hand_fix(&id, "third", Some(&id))?["already"],
        true
    );
    assert_eq!(reply_of(&fx, &id)?, reply);
    Ok(())
}

/// A landing carrying the leader's own mark counts as acknowledged at once.
#[test]
fn a_leader_landing_is_acknowledged_at_once() {
    let mut landing = OutsideLanding {
        leader: Some("claude2".into()),
        at: Some("2026-12-10T11:44:15-03:00".into()),
        ..OutsideLanding::default()
    };
    landing.settle();
    assert!(landing.acknowledged.is_some());
    let mut hand = OutsideLanding {
        by: "Test (no Roomia mark)".into(),
        ..OutsideLanding::default()
    };
    hand.settle();
    assert!(hand.acknowledged.is_none());
}

/// Issue 123: a queued job whose same changes reached the branch as a chair commit is
/// recorded by the queue as landed outside, naming that commit, not landed a second time.
#[test]
fn an_unchanged_branch_head_reuses_the_detection_result() -> Result<()> {
    let fx = Fixture::new()?;
    let pending = fx.pending("cached", "feature", "changes\n")?;
    let (dir, source) = workspace::sealed_git(&fx.room, "cached")?;
    let detect = |dir: &Path, current: &str| {
        landed_outside::detect_at(
            dir,
            &fx.room,
            "cached",
            &pending.head,
            &source.base,
            current,
            None,
        )
    };
    assert!(detect(&dir, &fx.base)?.is_none());
    // A cache miss would have to run Git, which cannot start in this directory.
    let missing = fx.dir.join("missing");
    assert!(detect(&missing, &fx.base)?.is_none());
    pending.worktree.candidate(&fx.base)?;
    commit(&fx.project, "unrelated", "leader edit\n")?;
    git(&fx.project, &["cherry-pick", &pending.head])?;
    let current = fx.head()?;
    assert_ne!(current, fx.base);
    assert!(detect(&missing, &current).is_err());
    let landing = detect(&dir, &current)?.expect("cherry-pick landed");
    assert_eq!(landing.how, Some(Holds::Changes));
    assert_eq!(landing.commit, current);
    assert!(detect(&missing, &current)?.is_some());
    Ok(())
}

#[test]
fn a_manually_landed_tested_commit_keeps_its_gate_result() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config(
        "[merge]\nsandbox_tests = false\nland_when_dirty = \"never\"\n[tests]\ncommand = 'true'\n",
    )?;
    let jobs = Jobs::new(&fx.room);
    let id = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let pending = fx.pending(id, "feature", "one\n")?;
            jobs.enter_merge(id)?;
            fs::write(fx.project.join("seed"), "dirty\n")?;
            let parked = fx.process(id, pending);
            assert_eq!(parked.state, MergeState::Parked);
            jobs.finish_merge(id, false, parked.reason)?;
            fs::write(fx.project.join("seed"), "seed\n")?;
            git(
                &fx.project,
                &["merge", "--ff-only", parked.tested.as_deref().unwrap()],
            )?;
            Ok(id.to_owned())
        },
        |_| json!({"text": "reply"}),
    )?;
    let queue = snapshot(&fx.room)?;
    assert_eq!(queue.landed_outside[0].id, id);
    assert!(!queue.landed_outside[0].outside.gate_skipped);
    Ok(())
}

#[test]
fn the_queue_records_a_job_whose_changes_a_chair_commit_landed() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nsandbox_tests = false\n")?;
    let pending = fx.pending("q1abc", "feature", "same\n")?;
    let head = pending.head.clone();
    fs::write(fx.project.join("feature"), "same\n")?;
    git(&fx.project, &["add", "feature"])?;
    git(&fx.project, &["commit", "-qm", "Roomia chair job q1abc"])?;
    let chair = fx.head()?;
    commit(&fx.project, "later", "later\n")?;
    let after = fx.head()?;

    let held = landed_outside::detect(&fx.room, "q1abc", &head, None, None).expect("landed");
    assert_eq!(held.commit, chair);
    assert_eq!(held.how, Some(Holds::Changes));
    assert_eq!(held.by, "Roomia chair job q1abc (this job)");

    let outcome = fx.process("q1abc", pending);
    assert_eq!(outcome.state, MergeState::LandedOutside, "{outcome:?}");
    assert!(outcome.state.landed());
    let outside = outcome.outside.expect("landing");
    assert_eq!(outside.commit, chair);
    assert!(outside.gate_skipped);
    assert_eq!(fx.head()?, after, "nothing landed a second time");
    assert!(!fx.landed(&head)?);
    Ok(())
}

#[test]
fn refresh_records_a_landed_queue_entry_after_its_runner_exits() -> Result<()> {
    let fx = Fixture::new()?;
    let id = "q1abc";
    let pending = fx.pending(id, "feature", "recovered\n")?;
    let queue = fx.queue()?;
    let entry = fx.dead_entry(id, EntryState::Queued, &pending.head, 0);
    queue.append(&fx.room, &entry)?;
    let path = fx.room.path().join("jobs");
    fs::create_dir_all(&path)?;
    fs::write(
        path.join(format!("{id}.json")),
        serde_json::to_vec(&json!({
            "id": id, "status": "merging", "agent": "codex", "task": "Recover feature",
            "started": Utc::now(), "pid": entry.pid, "birth": entry.birth,
        }))?,
    )?;
    pending.worktree.candidate(&fx.base)?;
    git(&fx.project, &["merge", "--ff-only", &pending.head])?;

    let view = snapshot(&fx.room)?;
    assert_eq!(view.length, 0);
    assert!(!view.landed_outside[0].recorded);
    crate::view::reconcile_outside_landings(&fx.room, &view)?;
    assert!(queue.entries()?.is_empty());
    let view = snapshot(&fx.room)?;
    assert!(view.landed_outside[0].recorded);
    assert_eq!(view.landed_outside[0].outside.commit, pending.head);
    assert!(view.parked.is_empty());
    assert!(fs::read_to_string(fx.room.path().join("minutes.md"))?.contains(id));
    Ok(())
}

#[test]
fn a_leader_commit_during_the_test_retests_and_too_many_park() -> Result<()> {
    let fx = Fixture::new()?;
    let count = fx.dir.join("count");
    let config = |limit: u32| {
        format!(
            "[merge]\nsandbox_tests = false\nmax_retests = 1\n[tests]\n\
                 command = 'n=$(cat {count} 2>/dev/null || echo 0); n=$((n+1)); \
                 echo $n > {count}; if [ $n -le $LIMIT ]; then git -C {project} \
                 -c user.name=Leader -c user.email=leader@localhost -c commit.gpgSign=false \
                 commit -q --allow-empty -m leader$n; fi'\n\
                 env = {{ LIMIT = \"{limit}\", GIT_CONFIG_GLOBAL = \"/dev/null\", \
                 GIT_CONFIG_NOSYSTEM = \"1\" }}\n",
            count = count.display(),
            project = fx.project.display(),
        )
    };
    let a = fx.pending("a", "a", "a\n")?;
    let c = fx.pending("c", "c", "c\n")?;
    let (a_head, c_head) = (a.head.clone(), c.head.clone());

    // One leader commit during the first run: rebuilt on it, retested, landed.
    fx.config(&config(1))?;
    let first = fx.process("a", a);
    assert_eq!(first.state, MergeState::Accepted, "{first:?}");
    assert_eq!(first.retests, 1);
    assert_eq!(fs::read_to_string(&count)?.trim(), "2");
    assert!(fx.landed(&a_head)?);
    assert_eq!(
        git(&fx.project, &["log", "-1", "--format=%s", "HEAD^1"])?,
        "leader1"
    );

    // The leader commits during every run: past max_retests the entry is parked.
    fs::remove_file(&count)?;
    fx.config(&config(10))?;
    let second = fx.process("c", c);
    assert_eq!(second.state, MergeState::Parked, "{second:?}");
    assert_eq!(second.retests, 1);
    assert!(second.reason.as_deref().unwrap().contains("max_retests"));
    assert_eq!(fs::read_to_string(&count)?.trim(), "2");
    assert!(!fx.landed(&c_head)?);
    assert!(Worktree::load(&fx.room, "c").is_ok());
    assert!(fx.queue()?.entries()?.is_empty());
    Ok(())
}

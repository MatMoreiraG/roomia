use super::*;
use crate::merge_queue::test_support::git;
use crate::merge_queue::test_support::*;

#[test]
fn pre_queue_quick_checks_use_their_own_admission_while_the_merge_gate_is_full() -> Result<()> {
    let fx = Fixture::new()?;
    let room = fx.room.path();
    let pid = process::id();
    fx.config(&format!(
        r#"
[merge]
sandbox_tests = false
max_parallel_gates = 1
[tests]
quick = ['''test -f "$QUICK_LEDGER/{pid}.slot" &&
    test -f "$QUICK_LEDGER/{pid}" &&
    test -f "$MERGE_LEDGER/$HOLDER_SLOT" &&
    test ! -e "$MERGE_LEDGER/{pid}.slot" &&
    test ! -e "$MERGE_LEDGER/{pid}.waiting" &&
    test ! -e "$MERGE_LEDGER/{pid}.queued" &&
    test ! -e "$MERGE_LEDGER/{pid}" && echo quick-finished''']
[tests.env]
QUICK_LEDGER = {quick:?}
MERGE_LEDGER = {merge:?}
"#,
        quick = room.join("quick-admission"),
        merge = room.join("admission"),
    ))?;
    let mut policy = RoomPolicy::load(room)?;
    let gate = policy.admission.gate(room).unwrap();
    assert_eq!(gate.max_parallel, 1);
    let id = "quick";
    let pending = fx.pending(id, "change", "job\n")?;
    let log = MergeLog::new(&fx.room, id);
    let cancel = Cancel {
        room,
        id,
        own: true,
    };
    fs::create_dir_all(&gate.dir)?;

    // The holder exits on its own to bound the wait if the regression returns.
    let mut holder = Command::new("sleep").arg("15").spawn()?;
    let holder_slot = format!("{}.slot", holder.id());
    let result = (|| -> Result<_> {
        fs::write(gate.dir.join(&holder_slot), "0 0\n")?;
        policy
            .tests
            .env
            .insert("HOLDER_SLOT".into(), holder_slot.clone());
        quick_before_queue(&fx.room, &pending, &log, &cancel, &policy)
    })();
    let still_holding = holder.try_wait()?.is_none();
    if still_holding {
        holder.kill()?;
    }
    holder.wait()?;

    let outcome = result?;
    assert!(still_holding, "the quick check waited for the merge gate");
    assert!(outcome.is_none(), "{outcome:?}");
    assert!(fx.log(id)?.lines().any(|line| line == "quick-finished"));
    let entries = fs::read_dir(&gate.dir)?.collect::<io::Result<Vec<_>>>()?;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path(), gate.dir.join(holder_slot));
    Ok(())
}

#[test]
#[cfg(unix)]
fn cargo_workspaces_run_from_their_own_folders_in_both_gates() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let fx = Fixture::new()?;
    let bin = fx.dir.join("bin");
    fs::create_dir(&bin)?;
    let cargo = bin.join("cargo");
    let runs = fx.dir.join("runs");
    fs::write(
        &cargo,
        "#!/bin/sh\nprintf '%s %s\\n' \"${PWD##*/}\" \"$*\" >> \"$RUNS\"\n",
    )?;
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))?;
    fx.config(&format!(
            "[merge]\nsandbox_tests = false\n[tests]\ncommand = 'cargo clippy --all-targets -- -D warnings && cargo test --workspace'\n\
             [tests.env]\nPATH = {:?}\nRUNS = {:?}\n",
            bin, runs,
        ))?;
    fs::create_dir(fx.project.join("app"))?;
    commit(&fx.project, "app/Cargo.toml", "[workspace]\n")?;
    let pending = fx.pending("app", "app/source.rs", "pub fn a() {}\n")?;
    let policy = RoomPolicy::load(fx.room.path())?;
    let changed = pending.worktree.sealed_paths(&pending.head)?;
    let checked =
        crate::check::run_outcome(&fx.room, &policy, &pending.worktree.path, &changed, || {
            false
        });
    assert!(checked.is_passed(), "{checked:?}");
    assert_eq!(checked.commands.len(), 2);
    let app_checks = "app clippy --manifest-path Cargo.toml --workspace --all-targets -- -D warnings\n\
                          app test --manifest-path Cargo.toml --workspace\n";
    assert!(fs::read_to_string(&runs)?.contains(app_checks));
    fs::remove_file(&runs)?;

    let outcome = fx.process("app", pending);
    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert_eq!(outcome.tests.len(), 2);
    assert!(fs::read_to_string(&runs)?.contains(app_checks));
    fs::remove_file(&runs)?;

    // Even a malformed workspace manifest must be sent to Cargo for verification.
    let pending = fx.pending("queue-app", "app/Cargo.toml", "[workspace\n")?;
    let outcome = fx.process("queue-app", pending);
    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert_eq!(outcome.tests.len(), 2);
    assert!(fs::read_to_string(&runs)?.contains(app_checks));

    fs::remove_file(&runs)?;
    let pending = fx.pending("root", "source.rs", "pub fn c() {}\n")?;
    let outcome = fx.process("root", pending);
    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert_eq!(outcome.tests.len(), 1);
    assert!(!fs::read_to_string(&runs)?.contains("app "));
    Ok(())
}

#[test]
fn no_test_command_lands_unverified() -> Result<()> {
    let fx = Fixture::new()?;
    let a = fx.pending("a", "a", "a\n")?;
    let head = a.head.clone();
    let outcome = fx.process("a", a);
    assert_eq!(outcome.state, MergeState::AcceptedUnverified, "{outcome:?}");
    assert!(
        outcome
            .reason
            .as_deref()
            .unwrap()
            .contains("no test command")
    );
    assert!(outcome.tests.is_empty());
    assert!(!outcome.sandboxed);
    assert_eq!(fx.head()?, head);
    assert!(outcome.log.as_ref().unwrap().is_file());
    let value = outcome.to_value();
    assert_eq!(value["state"], "accepted_unverified");
    assert_eq!(value["sandboxed"], false);
    assert!(Worktree::load(&fx.room, "a").is_err());
    Ok(())
}

#[test]
fn unavailable_test_sandbox_parks_the_merge_and_skips_the_command() -> Result<()> {
    let fx = Fixture::new()?;
    let checkout = workspace::integration_checkout(&fx.room)?;
    let marker = checkout.path().join("ran");
    fx.config(&format!(
        "[merge]\nsandbox_tests = true\n[sandbox]\nhide = [{}]\n\
             [tests]\ncommand = 'touch ran'\n",
        serde_json::to_string(checkout.path())?,
    ))?;
    drop(checkout);
    let pending = fx.pending("a", "a", "a\n")?;
    let before = fx.head()?;

    let outcome = fx.process("a", pending);

    assert_eq!(outcome.state, MergeState::Parked, "{outcome:?}");
    assert_eq!(outcome.to_value()["sandboxed"], false);
    assert!(outcome.tests.is_empty());
    assert!(!marker.exists());
    assert_eq!(fx.head()?, before);
    let reason = outcome.reason.as_deref().unwrap();
    assert!(reason.contains("Test sandbox unavailable"), "{reason}");
    assert!(reason.contains("nothing landed"), "{reason}");
    assert!(fx.log("a")?.contains(reason));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
#[cfg(unix)]
fn sandboxed_merge_tests_use_the_candidate_and_isolate_writes_and_network() -> Result<()> {
    let fx = Fixture::new()?;
    let checkout = workspace::integration_checkout(&fx.room)?;
    let build_file = checkout.path().join("checks/build-output");
    // The merge sandbox masks /tmp and the fixture cache. /var/tmp is visible read-only.
    let var_tmp = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/tmp"));
    let host_dir = tempfile::tempdir_in(var_tmp)?;
    let outside = host_dir.path().join("outside");
    fs::write(&outside, "host file")?;
    fx.config(&format!(
        r#"
[tests]
always = [".", "checks"]
command = 'test -f seed && test -d checks'
env = {{ OUTSIDE = {}, HOST_NET = {} }}

[tests.folders]
checks = '''
set -eu
test -f candidate
test -r "$OUTSIDE"
net=$(readlink /proc/self/ns/net)
test "$net" != "$HOST_NET"
if (echo changed > "$OUTSIDE") 2>/dev/null; then exit 1; fi
echo built > build-output
'''
"#,
        serde_json::to_string(&outside)?,
        serde_json::to_string(&fs::read_link("/proc/self/ns/net")?)?,
    ))?;
    drop(checkout);
    let worktree = Worktree::create(&fx.room, "a")?;
    fs::create_dir(worktree.path.join("checks"))?;
    commit(&worktree.path, "checks/candidate", "job change\n")?;
    let head = worktree.seal("a", &[])?;

    let outcome = fx.process("a", PendingMerge::new(worktree, head));

    if outcome.state == MergeState::Parked {
        let reason = outcome.reason.as_deref().unwrap();
        assert!(reason.contains("Test sandbox unavailable"), "{reason}");
        assert!(!outcome.sandboxed);
        assert!(outcome.tests.is_empty());
        assert!(!build_file.exists());
        eprintln!("skipping bubblewrap execution: {reason}");
    } else {
        assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
        assert_eq!(outcome.to_value()["sandboxed"], true);
        assert_eq!(outcome.tests.len(), 2);
        assert!(outcome.tests.iter().all(|test| test.state == "passed"));
        assert_eq!(fs::read_to_string(build_file)?, "built\n");
    }
    assert_eq!(fs::read_to_string(outside)?, "host file");
    Ok(())
}

#[test]
fn failing_tests_keep_the_worktree_and_cap_the_excerpt() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config(
        "[merge]\nsandbox_tests = false\nexcerpt_lines = 5\nretry_failed_test = false\n[tests]\n\
             command = 'i=0; while [ $i -lt 50 ]; do echo line$i; i=$((i+1)); done; exit 1'\n",
    )?;
    let a = fx.pending("a", "a", "a\n")?;
    let outcome = fx.process("a", a);
    assert_eq!(outcome.state, MergeState::TestsFailed, "{outcome:?}");
    assert_eq!(
        outcome.excerpt.lines().collect::<Vec<_>>(),
        ["line45", "line46", "line47", "line48", "line49"]
    );
    assert!(outcome.excerpt_truncated);
    assert_eq!(outcome.tests[0].state, "failed");
    assert_eq!(outcome.tests[0].exit, Some(1));
    assert_eq!(fx.head()?, fx.base);
    assert!(outcome.recovery.is_some());
    assert!(Worktree::load(&fx.room, "a").is_ok());
    let log = fx.log("a")?;
    assert!(log.contains("line0\n") && log.contains("line49\n"), "{log}");
    Ok(())
}

#[test]
fn a_final_failure_skips_later_commands_in_summary_and_log_and_never_lands() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = fx.dir.join("runs");
    fs::create_dir(fx.project.join("app"))?;
    let before = commit(&fx.project, "app/lib.rs", "pub fn a() {}\n")?;
    fx.config(&format!(
        r#"
[merge]
sandbox_tests = false
retry_failed_test = true
[check]
enabled = true
[tests]
always = ["app", "."]
command = 'echo root >> "$RUNS"'
[tests.folders]
app = 'echo app >> "$RUNS"; echo "---- app::breaks stdout ----"; echo boom; exit 1'
[tests.env]
RUNS = {}
"#,
        serde_json::to_string(&runs)?,
    ))?;

    let pending = fx.pending("fail-skip", "app/lib.rs", "pub fn a() { 1; }\n")?;
    let outcome = fx.process("fail-skip", pending);

    assert_eq!(outcome.state, MergeState::TestsFailed, "{outcome:?}");
    assert!(!outcome.state.landed());
    assert_eq!(fx.head()?, before);
    assert_eq!(
        fs::read_to_string(&runs)?.lines().collect::<Vec<_>>(),
        ["app", "app"]
    );
    assert_eq!(outcome.tests.len(), 2);
    assert_eq!(outcome.tests[0].folder, PathBuf::from("app"));
    assert_eq!(outcome.tests[0].state, "failed");
    assert!(outcome.tests[0].retried);
    assert_eq!(outcome.tests[0].reason, None);
    assert_eq!(outcome.tests[1].folder, PathBuf::new());
    assert_eq!(outcome.tests[1].command, "echo root >> \"$RUNS\"");
    assert_eq!(outcome.tests[1].state, "skipped");
    assert_eq!(outcome.tests[1].exit, None);
    assert!(!outcome.tests[1].retried);
    let reason = outcome.tests[1].reason.as_deref().expect("skip reason");
    assert!(reason.contains("in app failed"), "{reason}");

    let log = fx.log("fail-skip")?;
    assert!(
        log.contains(&format!(
            "$ echo root >> \"$RUNS\" (in .): skipped ({reason})"
        )),
        "{log}"
    );
    let CheckRun::Failed { digest } = outcome.check.expect("check run") else {
        panic!("expected CheckRun::Failed");
    };
    assert!(
        digest.contains("`echo root >> \"$RUNS\"` was not run"),
        "{digest}"
    );
    Ok(())
}

#[test]
fn a_command_passing_on_retry_runs_remaining_commands_and_lands() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = fx.dir.join("runs");
    let marker = fx.dir.join("retried");
    fs::create_dir(fx.project.join("app"))?;
    commit(&fx.project, "app/lib.rs", "pub fn a() {}\n")?;
    fx.config(&format!(
        r#"
[merge]
sandbox_tests = false
retry_failed_test = true
[tests]
always = ["app", "."]
command = 'echo root >> "$RUNS"'
[tests.folders]
app = 'if [ -f "$MARKER" ]; then echo app-ok >> "$RUNS"; exit 0; else touch "$MARKER"; echo app-fail >> "$RUNS"; exit 1; fi'
[tests.env]
RUNS = {}
MARKER = {}
"#,
        serde_json::to_string(&runs)?,
        serde_json::to_string(&marker)?,
    ))?;

    let pending = fx.pending("retry-pass", "app/lib.rs", "pub fn a() { 2; }\n")?;
    let head = pending.head.clone();
    let outcome = fx.process("retry-pass", pending);

    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert!(outcome.passed_on_retry);
    assert_eq!(fx.head()?, head);
    assert_eq!(
        fs::read_to_string(&runs)?.lines().collect::<Vec<_>>(),
        ["app-fail", "app-ok", "root"]
    );
    assert_eq!(outcome.tests.len(), 2);
    assert_eq!(outcome.tests[0].folder, PathBuf::from("app"));
    assert_eq!(outcome.tests[0].state, "passed_on_retry");
    assert!(outcome.tests[0].retried);
    assert_eq!(outcome.tests[1].folder, PathBuf::new());
    assert_eq!(outcome.tests[1].state, "passed");
    assert!(!outcome.tests[1].retried);
    assert_eq!(outcome.tests[1].reason, None);
    Ok(())
}

#[test]
fn excerpt_keeps_the_last_lines_and_at_most_2000_characters() {
    let text = (0..100)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (short, truncated) = excerpt(&text, 40);
    assert!(truncated);
    assert_eq!(short.lines().count(), 40);
    assert_eq!(short.lines().last(), Some("line 99"));
    assert_eq!(short.lines().next(), Some("line 60"));

    let wide = format!("{}\nend", "é".repeat(3000));
    let (capped, truncated) = excerpt(&wide, 40);
    assert!(truncated);
    assert_eq!(capped.chars().count(), EXCERPT_CHARS);
    assert!(capped.ends_with("\nend"));

    assert_eq!(excerpt("a\nb\n", 40), ("a\nb".to_owned(), false));
    assert_eq!(excerpt("a\nb", 0), (String::new(), true));
}

#[test]
fn a_reply_without_work_fails_only_when_it_is_empty() -> Result<()> {
    // (job, reply, state, reason)
    for (id, reply, state, reason) in [
        (
            "empty",
            "",
            MergeState::Blocked,
            "the agent returned an empty reply and changed nothing",
        ),
        // A review: the room branch already holds the job's work.
        (
            "review",
            "Review: looks good!",
            MergeState::Accepted,
            "the room branch already holds the job's work",
        ),
    ] {
        let fx = Fixture::new()?;
        fx.config("[merge]\nsandbox_tests = false\n")?;
        // Ensure jobs directory exists (normally created when job is registered).
        fs::create_dir_all(fx.room.path().join("jobs"))?;
        let worktree = Worktree::create(&fx.room, id)?;
        // No commits made in the worktree.
        let head = worktree.seal(id, &[])?;
        let pending = PendingMerge::new(worktree, head);
        fs::write(fx.room.path().join(format!("jobs/{id}.md")), reply)?;
        let outcome = fx.process(id, pending);
        assert_eq!(outcome.state, state, "{outcome:?}");
        assert_eq!(outcome.reason.as_deref(), Some(reason));
        // Room branch should not have moved (still at base).
        assert_eq!(fx.head()?, fx.base);
    }
    Ok(())
}

/// A job that commits nothing and writes `report` into the ignored `deliverables/` of its
/// checkout, in a room at `.roomia` that already holds `existing` under that name.
fn accept_report_only(existing: Option<&str>) -> Result<(Fixture, Value, MergeOutcome)> {
    let mut fx = Fixture::new()?;
    commit(&fx.project, ".gitignore", "/deliverables/\n")?;
    fx.room = Room::init_with_workspace(fx.project.join(".roomia"), Some(&fx.project))?;
    fx.config("[merge]\nsandbox_tests = false\n")?;
    let kept = fx.room.path().join("deliverables");
    if let Some(existing) = existing {
        fs::create_dir_all(&kept)?;
        fs::write(kept.join("audit.md"), existing)?;
    }
    let jobs = Jobs::new(&fx.room);
    let (id, outcome) = jobs.run_sync(
        "codex",
        &Config::default(),
        "audit",
        |id| {
            let worktree = Worktree::create(&fx.room, id)?;
            fs::create_dir_all(worktree.path.join("deliverables"))?;
            fs::write(worktree.path.join("deliverables/audit.md"), "report\n")?;
            let head = worktree.seal(id, &[])?;
            let checkout = worktree.path.clone();
            jobs.save_reply(id, "agent reply")?;
            jobs.enter_merge(id)?;
            let outcome = fx.process(id, PendingMerge::new(worktree, head));
            assert!(!checkout.exists(), "{outcome:?}");
            jobs.finish_merge(id, outcome.state.landed(), outcome.reason.clone())?;
            Ok((id.to_owned(), outcome))
        },
        |_| json!({"text": "agent reply"}),
    )?;
    let record = fx.room.path().join("jobs").join(format!("{id}.json"));
    let job = serde_json::from_slice(&fs::read(record)?)?;
    Ok((fx, job, outcome))
}

#[test]
fn a_report_only_in_the_worktree_is_kept_after_acceptance() -> Result<()> {
    let (fx, job, outcome) = accept_report_only(None)?;
    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    let copy = fx.room.path().join("deliverables/audit.md");
    assert_eq!(fs::read_to_string(&copy)?, "report\n");
    let note = format!("deliverables/audit.md as {}", copy.display());
    assert!(outcome.reason.unwrap().contains(&note));
    assert!(job["changes"].as_str().unwrap().contains(&note), "{job}");
    Ok(())
}

#[test]
fn an_untracked_deliverable_without_a_reply_is_kept_when_up_to_date() -> Result<()> {
    let mut fx = Fixture::new()?;
    fx.room = Room::init_with_workspace(fx.project.join(".roomia"), Some(&fx.project))?;
    let worktree = Worktree::create(&fx.room, "report")?;
    let checkout = worktree.path.clone();
    let file = "deliverables/review.md";
    fs::create_dir(checkout.join("deliverables"))?;
    fs::write(checkout.join(file), "review\n")?;
    assert_eq!(
        git(&checkout, &["ls-files", "--others", "--exclude-standard"])?,
        file
    );
    let head = worktree.seal("report", &[])?;
    assert_eq!(head, fx.base);

    let outcome = fx.process("report", PendingMerge::new(worktree, head));
    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert_eq!(outcome.from, outcome.to);
    assert_eq!(fx.head()?, fx.base);
    assert!(outcome.tests.is_empty());
    let copy = fx.room.path().join(file);
    assert_eq!(fs::read_to_string(&copy)?, "review\n");
    assert_eq!(
        outcome.reason,
        Some(format!(
            "the room branch already holds the job's work; kept files the room branch does not hold: {file} as {}",
            copy.display()
        ))
    );
    assert!(!checkout.exists(), "{outcome:?}");
    Ok(())
}

#[test]
fn a_declared_file_written_only_under_deliverables_does_not_land() -> Result<()> {
    let fx = Fixture::new()?;
    let worktree = Worktree::create(&fx.room, "a")?;
    let record = Jobs::new(&fx.room).path("a", "json")?;
    fs::create_dir_all(record.parent().context("no jobs folder")?)?;
    fs::write(
        &record,
        serde_json::to_vec(&json!({
            "id": "a", "status": "merging", "agent": "codex", "task": "Write the README",
            "started": Utc::now(), "pid": process::id(),
            "birth": jobs::process_birth(process::id()),
            "access": {"edit": ["README.md"]},
        }))?,
    )?;
    let checkout = worktree.path.clone();
    fs::create_dir_all(checkout.join("deliverables"))?;
    fs::write(checkout.join("deliverables/README.md"), "readme\n")?;
    let head = worktree.seal("a", &[])?;

    let outcome = fx.process("a", PendingMerge::new(worktree, head));

    assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
    let copy = fx.room.path().join("deliverables/README.md");
    assert_eq!(fs::read_to_string(&copy)?, "readme\n");
    let reason = outcome.reason.context("no reason")?;
    assert!(reason.contains("declared README.md"), "{reason}");
    assert!(reason.contains(&copy.display().to_string()), "{reason}");
    assert!(checkout.exists());
    assert_eq!(fx.head()?, fx.base);
    Ok(())
}

#[test]
fn an_identical_kept_report_is_not_duplicated() -> Result<()> {
    let (fx, job, outcome) = accept_report_only(Some("report\n"))?;
    assert_eq!(
        outcome.reason.as_deref(),
        Some("the room branch already holds the job's work")
    );
    assert_eq!(job["changes"], Value::Null);
    assert_eq!(
        fs::read_dir(fx.room.path().join("deliverables"))?.count(),
        1
    );
    Ok(())
}

#[test]
fn a_different_report_in_the_room_is_not_overwritten() -> Result<()> {
    let (fx, job, _) = accept_report_only(Some("older\n"))?;
    let kept = fx.room.path().join("deliverables");
    assert_eq!(fs::read_to_string(kept.join("audit.md"))?, "older\n");
    let id = job["id"].as_str().unwrap();
    let copy = kept.join(format!("audit-{id}.md"));
    assert_eq!(fs::read_to_string(copy)?, "report\n");
    Ok(())
}

/// A job whose commit the room branch already holds, merged by hand before the queue ran
/// it, still keeps the files it left in `deliverables/` before its checkout goes.
#[test]
fn a_deliverable_is_kept_when_the_job_landed_outside_the_queue() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nsandbox_tests = false\n")?;
    let jobs = Jobs::new(&fx.room);
    let (id, outcome, checkout) = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let pending = fx.pending(id, "feature", "one\ntwo\n")?;
            let checkout = pending.worktree.path.clone();
            fs::create_dir_all(checkout.join("deliverables"))?;
            fs::write(checkout.join("deliverables/audit.md"), "report\n")?;
            // The job's commits live in its private Git directory until the queue imports
            // them, so the leader fetches the head before merging it by hand.
            git(
                &fx.project,
                &["fetch", "-q", &checkout.to_string_lossy(), &pending.head],
            )?;
            git(
                &fx.project,
                &[
                    "merge",
                    "--no-ff",
                    "-q",
                    "-m",
                    "merge by hand",
                    &pending.head,
                ],
            )?;
            jobs.save_reply(id, "reply")?;
            jobs.enter_merge(id)?;
            let outcome = fx.process(id, pending);
            jobs.finish_merge(id, outcome.state.landed(), outcome.reason.clone())?;
            Ok((id.to_owned(), outcome, checkout))
        },
        |_| json!({"text": "reply"}),
    )?;
    assert_eq!(outcome.state, MergeState::LandedOutside, "{outcome:?}");
    let copy = fx.room.path().join("deliverables/audit.md");
    assert_eq!(fs::read_to_string(&copy)?, "report\n");
    assert!(
        outcome
            .reason
            .unwrap()
            .contains(&copy.display().to_string()),
        "{id}"
    );
    assert!(checkout.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn merge_logs_are_private_and_tighten_existing_files() -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let _umask = crate::jobs::test_umask_zero();
    let temp = tempfile::tempdir()?;
    let room = Room::init(temp.path().join("room"))?;
    let jobs_dir = room.path().join("jobs");
    assert!(!jobs_dir.exists());

    MergeLog::new(&room, "m0001").raw("fresh merge log\n");
    assert_eq!(fs::metadata(&jobs_dir)?.mode() & 0o777, 0o700);
    let fresh = jobs_dir.join("m0001.merge.log");
    assert_eq!(fs::metadata(&fresh)?.mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(&fresh)?, "fresh merge log\n");

    let existing = jobs_dir.join("m0002.merge.log");
    fs::write(&existing, "before\n")?;
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o644))?;
    assert_eq!(fs::metadata(&existing)?.mode() & 0o777, 0o644);
    MergeLog::new(&room, "m0002").raw("after\n");
    assert_eq!(fs::metadata(&existing)?.mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(&existing)?, "before\nafter\n");
    Ok(())
}

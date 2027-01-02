use super::*;
use crate::merge_queue::test_support::git;
use crate::merge_queue::test_support::*;

#[test]
fn a_normal_command_already_run_as_quick_verifies_the_candidate_once() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = fx.dir.join("runs");
    fx.config(&format!(
        r#"
[merge]
sandbox_tests = false
[tests]
quick = ['echo ran >> "$RUNS"']
command = 'echo ran >> "$RUNS"'
[tests.env]
RUNS = {runs:?}
"#
    ))?;
    let pending = fx.pending("quick", "feature", "job\n")?;
    commit(&fx.project, "room-side", "new candidate\n")?;
    let outcome = fx.process("quick", pending);
    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert_eq!(outcome.tests.len(), 1);
    assert_eq!(fs::read_to_string(runs)?, "ran\nran\n");
    Ok(())
}

#[test]
fn quick_checks_run_in_order_on_the_job_and_candidate_before_normal_tests() -> Result<()> {
    let fx = Fixture::new()?;
    let runs = fx.dir.join("runs");
    fx.config(&format!(
        r#"
[merge]
sandbox_tests = false
[tests]
quick = [
    'if test -f room-side; then echo candidate-root; else echo job-root; fi >> "$RUNS"',
    {{ folder = "app", command = 'cat feature >> "$RUNS"' }},
]
command = 'echo normal >> "$RUNS"'
[tests.env]
RUNS = {runs:?}
"#
    ))?;
    fs::create_dir(fx.project.join("app"))?;
    commit(&fx.project, "app/seed", "app\n")?;
    let pending = fx.pending("quick", "app/feature", "app-check\n")?;
    commit(&fx.project, "room-side", "added after the job started\n")?;

    let outcome = fx.process("quick", pending);
    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert_eq!(outcome.tests.len(), 3);
    assert_eq!(outcome.tests[1].folder, Path::new("app"));
    assert_eq!(
        fs::read_to_string(runs)?,
        "job-root\napp-check\ncandidate-root\napp-check\nnormal\n"
    );
    let log = fx.log("quick")?;
    assert!(
        log.find("before queuing").unwrap() < log.find("queued as").unwrap(),
        "{log}"
    );
    Ok(())
}

#[test]
fn a_candidate_quick_failure_skips_the_rest_of_the_gate() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config(
        r#"
[merge]
sandbox_tests = false
retry_failed_test = false
[tests]
quick = [
    'if test -f room-side; then echo candidate-broke; exit 1; fi',
    'echo later-quick',
]
command = 'echo normal'
"#,
    )?;
    let pending = fx.pending("quick", "feature", "job\n")?;
    let before = commit(&fx.project, "room-side", "room\n")?;

    let outcome = fx.process("quick", pending);
    assert_eq!(outcome.state, MergeState::TestsFailed, "{outcome:?}");
    assert!(outcome.tested.is_some());
    assert!(outcome.excerpt.contains("candidate-broke"));
    assert_eq!(
        outcome
            .tests
            .iter()
            .map(|test| test.state.as_str())
            .collect::<Vec<_>>(),
        ["failed", "skipped", "skipped"]
    );
    assert!(
        outcome.tests[2]
            .reason
            .as_deref()
            .unwrap()
            .contains("earlier command")
    );
    assert_eq!(fx.head()?, before);
    Ok(())
}

#[test]
fn unavailable_job_checks_are_logged_and_decided_on_the_candidate() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config(
        r#"
[merge]
sandbox_tests = false
[tests]
quick_timeout = "250ms"
quick = [
    'test -f room-side || sleep 5',
    'test -f room-side || roomia-missing-quick-check-fixture',
    'echo last-quick',
]
command = 'echo normal'
"#,
    )?;
    let pending = fx.pending("quick", "feature", "job\n")?;
    commit(
        &fx.project,
        "room-side",
        "the candidate can run every check\n",
    )?;

    let outcome = fx.process("quick", pending);
    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert_eq!(outcome.tests.len(), 4);
    let log = fx.log("quick")?;
    let (pre_queue, _) = log.split_once("queued as").unwrap();
    assert!(
        pre_queue.contains("timed out after 0.25 s on the job checkout"),
        "{log}"
    );
    assert!(
        pre_queue.contains("program not found on the job checkout"),
        "{log}"
    );
    assert!(
        pre_queue.contains("$ echo last-quick (in .): passed"),
        "{log}"
    );
    Ok(())
}

#[test]
fn a_candidate_quick_timeout_uses_the_quick_limit() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config(
        r#"
[merge]
sandbox_tests = false
[tests]
quick_timeout = "250ms"
quick = ['test ! -f room-side || sleep 5']
command = 'echo normal'
"#,
    )?;
    let pending = fx.pending("quick", "feature", "job\n")?;
    commit(&fx.project, "room-side", "the candidate times out\n")?;

    let outcome = fx.process("quick", pending);
    assert_eq!(outcome.state, MergeState::TestsFailed, "{outcome:?}");
    assert_eq!(outcome.tests[0].state, "timed_out");
    assert_eq!(outcome.tests[1].state, "skipped");
    assert!(
        outcome.excerpt.contains("timed out after 0.250 s"),
        "{outcome:?}"
    );
    Ok(())
}

#[test]
fn a_missing_program_fails_the_candidate_gate() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config(
        r#"
[merge]
sandbox_tests = false
retry_failed_test = false
[tests]
quick = ['roomia-missing-quick-check-fixture']
command = 'echo normal'
"#,
    )?;
    let outcome = fx.process("quick", fx.pending("quick", "feature", "job\n")?);
    assert_eq!(outcome.state, MergeState::TestsFailed, "{outcome:?}");
    assert!(outcome.tested.is_some());
    assert_eq!(outcome.tests[0].exit, Some(127));
    assert_eq!(outcome.tests[1].state, "skipped");
    let log = fx.log("quick")?;
    let (pre_queue, _) = log.split_once("queued as").unwrap();
    assert!(
        pre_queue.contains("program not found on the job checkout"),
        "{log}"
    );
    Ok(())
}

#[test]
fn a_quick_pass_alone_leaves_the_candidate_unverified() -> Result<()> {
    let fx = Fixture::new()?;
    for (id, command) in [("quick", ""), ("docs", "command = 'exit 1'")] {
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\nskip_docs_tests = true\n[tests]\nquick = ['true']\n{command}"
        ))?;
        let outcome = fx.process(id, fx.pending(id, &format!("{id}.md"), "new docs\n")?);
        assert_eq!(outcome.state, MergeState::AcceptedUnverified, "{outcome:?}");
        assert_eq!(fx.log(id)?.matches("$ true (in .): passed").count(), 2);
    }
    Ok(())
}

#[test]
fn quick_checks_respect_workspace_trust_and_the_test_sandbox() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nsandbox_tests = false\n[tests]\nquick = ['false']\ncommand = 'false'")?;
    trust::set(&fx.project, false)?;
    let outcome = fx.process(
        "untrusted",
        fx.pending("untrusted", "feature", "untrusted\n")?,
    );
    assert_eq!(outcome.state, MergeState::AcceptedUnverified, "{outcome:?}");
    assert!(!fx.log("untrusted")?.contains("$ false"));

    trust::set(&fx.project, true)?;
    let pending = fx.pending("sandbox", "feature", "trusted\n")?;
    fx.config(&format!(
        "[sandbox]\nhide = [{:?}]\n[merge]\nsandbox_tests = true\n[tests]\nquick = ['false']",
        pending.worktree.path,
    ))?;
    let outcome = fx.process("sandbox", pending);
    assert_eq!(outcome.state, MergeState::Parked, "{outcome:?}");
    let log = fx.log("sandbox")?;
    assert!(log.contains("Test sandbox unavailable"), "{log}");
    assert!(!log.contains("queued as"), "{log}");
    Ok(())
}

#[test]
fn cancelling_a_quick_check_stops_it_before_the_job_enters_the_queue() -> Result<()> {
    let fx = Fixture::new()?;
    let started = fx.dir.join("quick-started");
    fx.config(&format!(
        r#"
[merge]
sandbox_tests = false
[tests]
quick_timeout = "10s"
quick = ['touch "$STARTED"; sleep 30']
[tests.env]
STARTED = {started:?}
"#
    ))?;
    let queue = Queue::locate(&fx.room)?;
    let jobs = Jobs::new(&fx.room);
    jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let pending = fx.pending(id, "feature", "job\n")?;
            jobs.enter_merge(id)?;
            thread::scope(|scope| -> Result<()> {
                let cancel = scope.spawn(|| -> Result<()> {
                    wait_until("the quick check to start", || started.is_file())?;
                    assert!(!queue.dir.exists());
                    jobs.cancel(&format!("id {id}"))?;
                    Ok(())
                });
                let outcome = fx.process(id, pending);
                cancel.join().expect("canceller thread")?;
                assert_eq!(outcome.state, MergeState::Cancelled, "{outcome:?}");
                assert!(outcome.excerpt.contains("merge cancelled"));
                jobs.finish_merge(id, false, outcome.reason)
            })
        },
        |_| json!({"text": "reply"}),
    )?;
    assert!(!queue.dir.join("seq").exists());
    assert!(queue.entries()?.is_empty());
    assert_eq!(fx.head()?, fx.base);
    Ok(())
}

#[test]
fn a_job_that_only_adds_test_fixture_folders_is_refused() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nsandbox_tests = false\n")?;
    let before = fx.head()?;

    // What 954f75c landed: folders left by interrupted `tempfile` fixtures, nothing else.
    let junk = leaves(
        &fx,
        "junk",
        &[
            "crates/core/.tmp35YutK/workspace/inside.txt",
            "crates/core/.tmpOOf3Yb/outside",
        ],
    )?;
    let head = junk.head.clone();
    let outcome = fx.process("junk", junk);
    assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
    let reason = outcome.reason.as_deref().unwrap_or_default();
    assert!(
        reason.contains("crates/core/.tmp35YutK/workspace/inside.txt"),
        "{reason}"
    );
    assert!(reason.contains("nothing landed"), "{reason}");
    assert!(outcome.recovery.is_some());
    assert_eq!(fx.head()?, before);
    assert!(!fx.landed(&head)?);

    // Paths the room checkout now ignores count as fixtures too.
    fs::write(fx.project.join(".gitignore"), "scratch/\n")?;
    git(&fx.project, &["add", ".gitignore"])?;
    git(&fx.project, &["commit", "-qm", "ignore scratch"])?;
    let before = fx.head()?;
    let ignored = leaves(&fx, "ignored", &["scratch/state", "x/.tmpAbCdEf/y"])?;
    let outcome = fx.process("ignored", ignored);
    assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
    assert_eq!(fx.head()?, before);

    // A source change next to a leftover fixture still lands.
    let mixed = leaves(&fx, "mixed", &["src.rs", "crates/core/.tmpZz9Yy8/left"])?;
    let head = mixed.head.clone();
    let outcome = fx.process("mixed", mixed);
    assert_eq!(outcome.state, MergeState::AcceptedUnverified, "{outcome:?}");
    assert!(fx.landed(&head)?);

    // So does a job that adds an ordinary new file.
    let plain = leaves(&fx, "plain", &["notes/new.md"])?;
    let outcome = fx.process("plain", plain);
    assert!(outcome.state.landed(), "{outcome:?}");
    Ok(())
}

#[test]
#[cfg(unix)]
fn landing_removes_a_checkout_with_an_ignored_nested_worktree() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nsandbox_tests = false\n")?;
    commit(&fx.project, ".gitignore", ".tmp*/\n/.roomia/\n")?;
    let pending = fx.pending("ignored-fixture", "result", "job change")?;
    let head = pending.head.clone();
    let checkout = pending.worktree.path.clone();
    let fixture = checkout.join("crates/roomia-cli/.tmpFixture");
    let repo = fixture.join("repo");
    let nested = fixture.join("state/checkout");
    fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-q"])?;
    commit(&repo, "seed", "fixture")?;
    git(
        &repo,
        &["worktree", "add", "--detach", nested.to_str().unwrap()],
    )?;
    assert!(nested.join(".git").is_file());
    std::os::unix::fs::symlink(fx.room.path(), fixture.join("room-link"))?;

    let outcome = fx.process("ignored-fixture", pending);
    assert!(outcome.state.landed(), "{outcome:?}");
    assert!(outcome.warning.is_none(), "{outcome:?}");
    assert!(fx.landed(&head)?);
    assert!(!checkout.exists());
    assert!(fx.room.path().join("room.toml").is_file());
    Ok(())
}

#[test]
fn an_untracked_file_left_beside_the_real_change_stays_and_nothing_lands() -> Result<()> {
    let fx = Fixture::new()?;
    let before = fx.head()?;
    let worktree = Worktree::create(&fx.room, "extra")?;
    fs::write(worktree.path.join("seed"), "job edit\n")?;
    fs::write(worktree.path.join("deny.toml"), "untested\n")?;
    let path = worktree.path.clone();
    let head = worktree.seal("extra", &[])?;
    assert_eq!(worktree.sealed_paths(&head)?, [PathBuf::from("seed")]);

    let outcome = fx.process("extra", PendingMerge::new(worktree, head));
    assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
    let reason = outcome.reason.as_deref().unwrap_or_default();
    assert!(reason.contains("deny.toml"), "{reason}");
    assert_eq!(fx.head()?, before);
    assert_eq!(fs::read_to_string(path.join("deny.toml"))?, "untested\n");
    Ok(())
}

#[test]
fn a_job_that_left_only_untracked_files_is_blocked_without_a_commit() -> Result<()> {
    let fx = Fixture::new()?;
    let before = fx.head()?;
    let worktree = Worktree::create(&fx.room, "onlynew")?;
    fs::write(worktree.path.join("deny.toml"), "untested\n")?;
    // Staged but never committed is still not committed by the agent.
    fs::write(worktree.path.join("audit.md"), "half\n")?;
    git(&worktree.path, &["add", "audit.md"])?;
    let path = worktree.path.clone();
    let head = worktree.seal("onlynew", &[])?;
    assert_eq!(head, fx.base);

    let outcome = fx.process("onlynew", PendingMerge::new(worktree, head));
    assert_eq!(outcome.state, MergeState::Blocked, "{outcome:?}");
    let reason = outcome.reason.as_deref().unwrap_or_default();
    assert!(reason.contains("deny.toml"), "{reason}");
    assert!(reason.contains("audit.md"), "{reason}");
    assert_eq!(fx.head()?, before);
    assert!(path.join("deny.toml").exists() && path.join("audit.md").exists());
    Ok(())
}

#[test]
fn the_merge_record_says_when_no_tests_ran() -> Result<()> {
    let fx = Fixture::new()?;
    // No test command at all.
    let outcome = fx.process("none", fx.pending("none", "a", "a\n")?);
    let value = outcome.to_value();
    assert_eq!(value["tests_run"], 0, "{value}");
    assert!(
        value["reason"].as_str().unwrap().contains("no tests ran"),
        "{value}"
    );

    // A test command that ran and counted nothing.
    fx.config(
        "[merge]\nsandbox_tests = false\n[tests]\n\
             command = \"echo 'test result: ok. 0 passed; 0 failed; 0 ignored;' # cargo test\"\n",
    )?;
    let outcome = fx.process("zero", fx.pending("zero", "b", "b\n")?);
    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    let value = outcome.to_value();
    assert_eq!(value["tests_run"], 0, "{value}");
    assert!(
        value["reason"].as_str().unwrap().contains("no tests ran"),
        "{value}"
    );

    // A run that counted tests says how many, and nothing about none.
    fx.config(
        "[merge]\nsandbox_tests = false\n[tests]\n\
             command = \"echo 'test result: ok. 3 passed; 0 failed; 1 ignored;' # cargo test\"\n",
    )?;
    let value = fx
        .process("three", fx.pending("three", "c", "c\n")?)
        .to_value();
    assert_eq!(value["tests_run"], 3, "{value}");
    assert!(
        !value["reason"].as_str().unwrap().contains("no tests ran"),
        "{value}"
    );
    Ok(())
}

#[test]
fn a_job_with_no_change_does_not_enter_the_queue() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[merge]\nsandbox_tests = false\n[tests]\ncommand = \"exit 1\"\n")?;
    fs::create_dir_all(fx.room.path().join("jobs"))?;
    let worktree = Worktree::create(&fx.room, "same")?;
    let checkout = worktree.path.clone();
    let head = worktree.seal("same", &[])?;
    fs::write(fx.room.path().join("jobs/same.md"), "Nothing to change.")?;

    let outcome = fx.process("same", PendingMerge::new(worktree, head));

    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert!(outcome.tests.is_empty());
    assert_eq!(fx.head()?, fx.base);
    let log = fx.log("same")?;
    assert!(log.contains("not entering the merge queue"), "{log}");
    assert!(!log.contains("queued as"), "{log}");
    assert!(!checkout.exists());
    assert_eq!(
        fs::read_to_string(fx.room.path().join("jobs/same.md"))?,
        "Nothing to change."
    );
    Ok(())
}

#[test]
fn a_documentation_change_skips_tests_only_when_the_room_says_so() -> Result<()> {
    // (code includes the file, [merge] lines, lands without tests)
    for (included, merge, skipped) in [
        (false, "skip_docs_tests = true", true),
        // Markdown that the code includes is tested all the same.
        (
            true,
            "retry_failed_test = false\nskip_docs_tests = true",
            false,
        ),
        (false, "retry_failed_test = false", false),
    ] {
        let fx = Fixture::new()?;
        if included {
            // Assembled so that this source does not itself include the file.
            let source = format!("const DOC: &str = {}!(\"notes.md\");\n", "include_str");
            commit(&fx.project, "lib.rs", &source)?;
        }
        fx.config(&format!(
            "[merge]\nsandbox_tests = false\n{merge}\n[tests]\ncommand = \"exit 1\"\n"
        ))?;

        let outcome = fx.process("doc", fx.pending("doc", "notes.md", "# Notes\n")?);

        if skipped {
            assert_eq!(outcome.state, MergeState::AcceptedUnverified, "{outcome:?}");
            assert!(outcome.tests.is_empty());
            assert!(!outcome.gate_passed);
            assert_eq!(outcome.tests_run, Some(0));
            let reason = outcome.reason.as_deref().unwrap();
            assert!(reason.contains("only documentation"), "{reason}");
            assert_ne!(fx.head()?, fx.base);
        } else {
            assert_eq!(outcome.state, MergeState::TestsFailed, "{outcome:?}");
            if !included {
                assert_eq!(outcome.tests.len(), 1);
                assert_eq!(fx.head()?, fx.base);
            }
        }
    }
    Ok(())
}

#[test]
#[cfg(unix)]
fn the_merge_record_names_the_folder_command_the_root_one_covers() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let fx = Fixture::new()?;
    let bin = fx.dir.join("bin");
    fs::create_dir(&bin)?;
    let cargo = bin.join("cargo");
    fs::write(&cargo, "#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))?;
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\n[tests]\ncommand = 'cargo test --workspace'\n\
             always = ['.']\n[tests.env]\nPATH = {bin:?}\n\
             [tests.folders]\n'member' = 'cargo test'\n"
    ))?;
    fs::create_dir(fx.project.join("member"))?;
    commit(
        &fx.project,
        "member/Cargo.toml",
        "[package]\nname = 'member'\n",
    )?;
    commit(
        &fx.project,
        "Cargo.toml",
        "[workspace]\nmembers = ['member']\n",
    )?;

    let outcome = fx.process("m", fx.pending("m", "member/a.rs", "pub fn a() {}\n")?);

    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert_eq!(outcome.tests.len(), 1, "{outcome:?}");
    let value = outcome.to_value();
    assert_eq!(value["skipped"][0]["folder"], "member", "{value}");
    assert_eq!(value["skipped"][0]["command"], "cargo test", "{value}");
    let reason = value["skipped"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("cargo test --workspace"), "{reason}");
    let log = fx.log("m")?;
    assert!(log.contains("skipped `cargo test` in member"), "{log}");
    Ok(())
}

#[test]
fn merge_queue_reports_waiting_and_testing_phase_text() -> Result<()> {
    let fx = Fixture::new()?;
    let release = fx.dir.join("release");
    let command = r#"while [ ! -e "$RELEASE" ]; do sleep 0.05; done"#;
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\ntest_timeout = '10s'\n[tests]\ncommand = '{command}'\n\
             [tests.env]\nRELEASE = {release:?}\n"
    ))?;
    let queue = fx.queue()?;
    let turn = queue.try_turn()?.context("could not hold the queue")?;
    let blocker = queue.append(
        &fx.room,
        &fx.dead_entry("first", EntryState::Testing, &fx.base, 0),
    )?;
    let jobs = Jobs::new(&fx.room);
    jobs.run_sync(
        "codex",
        &Config::default(),
        "edit",
        |id| {
            let pending = fx.pending(id, "new-file", "change")?;
            jobs.enter_merge(id)?;
            thread::scope(|scope| -> Result<()> {
                let room = &fx.room;
                let observer = scope.spawn(move || -> Result<()> {
                    let shows = |phase| {
                        jobs::statusline_jobs(room.path())
                            .iter()
                            .any(|job| job.id == id && job.phase() == Some(phase))
                    };
                    let queued = wait_until("queued behind first", || shows("queued behind first"));
                    queue.remove(&blocker)?;
                    drop(turn);
                    queued?;
                    let testing = format!("testing {command}");
                    wait_until(&testing, || shows(&testing))?;
                    fs::write(release, "")?;
                    Ok(())
                });
                let outcome = fx.process(id, pending);
                observer.join().expect("phase observer")?;
                assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
                jobs.finish_merge(id, true, None)?;
                assert!(jobs.status(Some(&format!("id {id}")))?["phase"].is_null());
                Ok(())
            })
        },
        |_| json!({"text": "reply"}),
    )
}

#[test]
fn two_entries_land_in_fifo_order_and_the_second_is_tested_on_the_first() -> Result<()> {
    let fx = Fixture::new()?;
    let record = fx.dir.join("record");
    let queue = fx.queue()?;
    // The first test run ends only once b is queued behind a, so a's entry is there to be seen
    // and b cannot arrive after a has left. The second run finds b's own entry.
    fx.config(&format!(
        "[merge]\nsandbox_tests = false\n[tests]\n\
             command = 'until ls {}/*-b.json >/dev/null 2>&1; do sleep 0.02; done; \
             ls -1 | paste -sd, - >> {}'\n",
        queue.dir.display(),
        record.display()
    ))?;
    let a = fx.pending("a", "a", "a\n")?;
    let b = fx.pending("b", "b", "b\n")?;
    let (a_head, b_head) = (a.head.clone(), b.head.clone());

    let child = fork_merge(&fx, "a", a)?;
    wait_until("the first entry", || entry_of(&queue, "a").is_some())?;
    let second = fx.process("b", b);

    assert_eq!(exit_code(child)?, 0);
    assert_eq!(second.state, MergeState::Accepted, "{second:?}");
    // The first candidate held only a; the second was built on the landed first.
    assert_eq!(fs::read_to_string(&record)?, "a,seed\na,b,seed\n");
    assert_eq!(git(&fx.project, &["rev-parse", "HEAD^1"])?, a_head);
    assert_eq!(git(&fx.project, &["rev-parse", "HEAD^2"])?, b_head);
    assert_eq!(second.tests.len(), 1);
    assert_eq!(second.tests[0].state, "passed");
    assert!(!second.sandboxed);
    assert_eq!(second.from.as_deref(), Some(a_head.as_str()));
    assert!(queue.entries()?.is_empty());
    assert!(Worktree::load(&fx.room, "a").is_err());
    assert!(Worktree::load(&fx.room, "b").is_err());
    Ok(())
}

#[test]
fn a_conflict_with_the_first_blocks_the_second_and_keeps_the_first() -> Result<()> {
    let fx = Fixture::new()?;
    let a = fx.pending("a", "seed", "from a\n")?;
    let b = fx.pending("b", "seed", "from b\n")?;
    let a_head = a.head.clone();

    let first = fx.process("a", a);
    assert_eq!(first.state, MergeState::AcceptedUnverified, "{first:?}");
    let second = fx.process("b", b);
    assert_eq!(second.state, MergeState::Conflict, "{second:?}");
    assert_eq!(second.conflicts, ["seed"]);
    assert!(second.recovery.is_some());
    assert!(second.excerpt.is_empty());
    assert_eq!(fx.head()?, a_head);
    assert_eq!(fs::read_to_string(fx.project.join("seed"))?, "from a\n");
    assert!(!fx.project.join(".git/MERGE_HEAD").exists());
    assert!(Worktree::load(&fx.room, "b").is_ok());

    assert!(fx.queue()?.entries()?.is_empty());
    Ok(())
}

#[test]
fn a_conflict_resolution_returns_the_changed_commit_to_leader_review() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[room]\nchairs = 1\n[merge]\nreview = 'leader'\non_conflict = 'same_agent'\n")?;
    let jobs = Jobs::new(&fx.room);
    let id = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit seed",
        |id| {
            let pending = fx.pending(id, "seed", "job change\n")?;
            jobs.enter_merge(id)?;
            assert_eq!(fx.process(id, pending).state, MergeState::WaitingForReview);
            Ok(id.to_owned())
        },
        |_| serde_json::json!({"text": "agent reply"}),
    )?;
    let first = jobs.review_diff(&fx.room, &id)?;
    let parent = commit(&fx.project, "seed", "leader change\n")?;
    let receipt = first["receipt"].as_str().unwrap();
    let (_, pending, _) = jobs.approve_review(&fx.room, &id, receipt, "Looks good")?;
    let checkout = pending.worktree.path.clone();
    let outcome = process_with(&fx.room, &jobs, &id, pending, &|_, _, _, _| {
        fs::write(checkout.join("seed"), "resolved change\n")?;
        Ok(())
    });
    assert_eq!(outcome.state, MergeState::WaitingForReview, "{outcome:?}");
    assert_eq!(fx.head()?, parent);
    assert!(fx.queue()?.entries()?.is_empty());
    let second = jobs.review_diff(&fx.room, &id)?;
    assert_ne!(first["commit"], second["commit"]);
    assert_eq!(second["base"], parent.as_str());
    assert!(
        second["diff"]
            .as_str()
            .unwrap()
            .contains("+resolved change")
    );
    assert!(
        jobs.approve_review(&fx.room, &id, receipt, "Stale")
            .is_err()
    );
    let approved = approve_review(
        &fx.room,
        &id,
        second["receipt"].as_str().unwrap(),
        "Resolution checked",
    )?;
    assert_eq!(
        approved["merge"]["state"], "accepted_unverified",
        "{approved}"
    );
    assert_eq!(
        fs::read_to_string(fx.project.join("seed"))?,
        "resolved change\n"
    );
    Ok(())
}

#[test]
fn an_approval_with_a_dropped_change_lands_the_rest_and_saves_the_whole() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[room]\nchairs = 1\n[merge]\nreview = 'leader'\n")?;
    let jobs = Jobs::new(&fx.room);
    let id = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit seed and add a file",
        |id| {
            let worktree = Worktree::create(&fx.room, id)?;
            commit(&worktree.path, "seed", "job change\n")?;
            commit(&worktree.path, "extra", "extra\n")?;
            let head = worktree.seal(id, &[])?;
            jobs.enter_merge(id)?;
            let pending = PendingMerge::new(worktree, head);
            assert_eq!(fx.process(id, pending).state, MergeState::WaitingForReview);
            Ok(id.to_owned())
        },
        |_| serde_json::json!({"text": "agent reply"}),
    )?;
    let shown = jobs.review_diff(&fx.room, &id)?;
    let reviewed = shown["commit"].as_str().unwrap().to_owned();
    let units = jobs.review_units(&fx.room, &id, &reviewed)?;
    assert_eq!(units.len(), 2, "{units:?}");
    assert_eq!(units[0].label(), "extra (whole: new file)");

    let approved = approve_review_by(
        &fx.room,
        jobs::Reviewer::Leader,
        &id,
        shown["receipt"].as_str().unwrap(),
        "Without the extra file",
        &[1],
    )?;
    assert_eq!(
        approved["merge"]["state"], "accepted_unverified",
        "{approved}"
    );
    assert_ne!(approved["approved_commit"], reviewed.as_str());
    assert!(approved["dropped"].as_str().unwrap().contains("extra"));
    assert_eq!(fs::read_to_string(fx.project.join("seed"))?, "job change\n");
    assert!(!fx.project.join("extra").exists());
    let saved = format!("roomia/dropped/{id}-{}:extra", &reviewed[..12]);
    assert_eq!(git(&fx.project, &["show", &saved])?.trim(), "extra");
    Ok(())
}

#[test]
fn a_handed_off_approval_lands_only_the_approved_commit() -> Result<()> {
    let fx = Fixture::new()?;
    fx.config("[room]\nchairs = 1\n[merge]\nreview = 'leader'\n")?;
    let jobs = Jobs::new(&fx.room);
    let id = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit seed",
        |id| {
            let pending = fx.pending(id, "seed", "job change\n")?;
            jobs.enter_merge(id)?;
            assert_eq!(fx.process(id, pending).state, MergeState::WaitingForReview);
            Ok(id.to_owned())
        },
        |_| serde_json::json!({"text": "agent reply"}),
    )?;
    let before = fx.head()?;
    let first = jobs.review_diff(&fx.room, &id)?;
    let receipt = first["receipt"].as_str().unwrap();
    let (_, pending, _) = jobs.approve_review(&fx.room, &id, receipt, "Looks good")?;
    // The checkout changes before the runner opens it.
    fs::write(
        pending.worktree.path.join("seed"),
        "changed after approval\n",
    )?;
    drop(pending);
    run_handed_off_approval(&fx.room, &id)?;
    assert!(jobs.waiting_for_review(&id));
    assert_eq!(fx.head()?, before);

    let second = jobs.review_diff(&fx.room, &id)?;
    assert_ne!(first["commit"], second["commit"]);
    let receipt = second["receipt"].as_str().unwrap();
    jobs.approve_review(&fx.room, &id, receipt, "Change checked")?;
    run_handed_off_approval(&fx.room, &id)?;
    assert_eq!(
        fs::read_to_string(fx.project.join("seed"))?,
        "changed after approval\n"
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum FakeResolution {
    Edit,
    Fail,
    LeaveMarkers,
    /// Points the checkout's Git admin folder at another common directory.
    Redirect,
}

fn conflict_resolution(
    merge_config: &str,
    resolver: &str,
    action: FakeResolution,
    test_command: &str,
) -> Result<(Fixture, MergeOutcome, String, String)> {
    let fx = Fixture::new()?;
    fx.config(&format!(
        "[room]\nchairs = 1\n[merge]\nsandbox_tests = false\nretry_failed_test = false\n\
             {merge_config}\n[tests]\ncommand = '{test_command}'\n"
    ))?;
    // Cursor needs senior and no agent is senior by default: routing.toml raises it.
    fs::write(
        fx.room.path().join("routing.toml"),
        "[cursor]\nrole = 'senior'\n",
    )?;
    let calls = std::cell::Cell::new(0);
    let jobs = Jobs::new(&fx.room);
    let (id, outcome, parent) = jobs.run_sync(
        "codex",
        &Config::default(),
        "edit seed",
        |id| {
            jobs.record_session(id, "original-session")?;
            let pending = fx.pending(id, "seed", "job change\n")?;
            let parent = commit(&fx.project, "seed", "leader change\n")?;
            jobs.enter_merge(id)?;
            let resolve = |room: &Room, job: &str, policy: &MergePolicy, prompt: &str| {
                let resolved = adapter::resolve_merge_conflict_with(
                    room,
                    job,
                    policy,
                    prompt,
                    |instance, mut config, prompt| {
                        assert_eq!(instance.name(), resolver);
                        config.home = fx.dir.clone();
                        adapter::call(
                            instance.adapter().name(),
                            room,
                            &config,
                            prompt,
                            |run_room, _, _, session, prompt| {
                                calls.set(calls.get() + 1);
                                let child = jobs::current_id().expect("resolution chair job");
                                assert_ne!(child, id);
                                assert!(Jobs::owns_chair(room.path(), &child, resolver));
                                assert!(!Jobs::owns_chair(room.path(), id, "codex"));
                                assert_eq!(
                                    session.resume.as_deref(),
                                    (resolver == "codex").then_some("original-session")
                                );
                                assert!(prompt.contains("\"seed\""));
                                assert!(prompt.contains("both sides' intent"));
                                let seed = run_room.workspace().join("seed");
                                let markers = fs::read_to_string(&seed)?;
                                assert!(markers.contains("<<<<<<<"));
                                assert!(markers.contains("job change"));
                                assert!(markers.contains("leader change"));
                                match action {
                                    FakeResolution::Edit => fs::write(seed, "both changes\n")?,
                                    FakeResolution::Fail => bail!("fake resolver failed"),
                                    FakeResolution::LeaveMarkers => {}
                                    FakeResolution::Redirect => {
                                        let checkout = Worktree::load(room, id)?.path;
                                        let admin =
                                            git(&checkout, &["rev-parse", "--absolute-git-dir"])?;
                                        fs::write(
                                            Path::new(admin.trim()).join("commondir"),
                                            "/elsewhere\n",
                                        )?;
                                    }
                                }
                                adapter::turn(
                                    Some(session.resume.as_deref().unwrap_or("resolver-session")),
                                    Some("resolution reply"),
                                    adapter::Usage::default(),
                                )
                            },
                        )
                    },
                );
                // The borrowed chair is back with the job, however the resolver ended.
                assert!(Jobs::owns_chair(room.path(), id, "codex"));
                resolved
            };
            let outcome = process_with(&fx.room, &jobs, id, pending, &resolve);
            assert_eq!(jobs::current_id().as_deref(), Some(id));
            jobs.finish_merge(id, outcome.state.landed(), outcome.reason.clone())?;
            let job = jobs.status(Some(&format!("id {id}")))?;
            assert_eq!(job["merge"], outcome.to_value());
            Ok((id.to_owned(), outcome, parent))
        },
        |_| json!({"text": "original reply"}),
    )?;
    assert_eq!(calls.get(), 1);
    assert!(fx.queue()?.entries()?.is_empty());
    Ok((fx, outcome, id, parent))
}

#[test]
fn same_agent_resumes_the_original_session_and_tests_the_resolution() -> Result<()> {
    let (fx, outcome, _, parent) = conflict_resolution(
        "on_conflict = 'same_agent'",
        "codex",
        FakeResolution::Edit,
        r#"grep -qx "both changes" seed"#,
    )?;
    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert_eq!(outcome.tests[0].state, "passed");
    assert_eq!(
        fs::read_to_string(fx.project.join("seed"))?,
        "both changes\n"
    );
    assert_eq!(git(&fx.project, &["rev-parse", "HEAD^1"])?, parent);
    assert_eq!(outcome.head, outcome.to);
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn resolver_agent_gets_a_fresh_session_in_the_conflicted_checkout() -> Result<()> {
    let (fx, outcome, _, _) = conflict_resolution(
        "on_conflict = 'resolver'\nresolver_agent = 'cursor'",
        "cursor",
        FakeResolution::Edit,
        r#"grep -qx "both changes" seed"#,
    )?;
    assert_eq!(outcome.state, MergeState::Accepted, "{outcome:?}");
    assert_eq!(outcome.tests[0].state, "passed");
    assert_eq!(
        fs::read_to_string(fx.project.join("seed"))?,
        "both changes\n"
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn failed_or_unresolved_calls_park_the_original_job() -> Result<()> {
    for (action, reason) in [
        (FakeResolution::Fail, "fake resolver failed"),
        (FakeResolution::LeaveMarkers, "conflict markers remain"),
        // Checked before Git runs in the checkout again, the abort included.
        (FakeResolution::Redirect, "common Git directory"),
    ] {
        let (fx, outcome, id, parent) = conflict_resolution(
            "on_conflict = 'resolver'\nresolver_agent = 'cursor'",
            "cursor",
            action,
            "true",
        )?;
        assert_eq!(outcome.state, MergeState::Conflict, "{outcome:?}");
        assert_eq!(outcome.conflicts, ["seed"]);
        assert!(
            outcome.reason.as_deref().unwrap().contains(reason),
            "{outcome:?}"
        );
        assert!(outcome.tests.is_empty());
        assert_eq!(fx.head()?, parent);
        let kept = Worktree::load(&fx.room, &id)?;
        let seed = fs::read_to_string(kept.path.join("seed"))?;
        if reason == "common Git directory" {
            // No Git ran there again, the abort included: the conflict stays for the leader.
            assert!(seed.contains("<<<<<<<"), "{seed}");
            continue;
        }
        assert_eq!(seed, "job change\n");
        assert!(git(&kept.path, &["rev-parse", "--verify", "MERGE_HEAD"]).is_err());
    }
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_failed_gate_parks_the_resolved_checkout() -> Result<()> {
    let (fx, outcome, id, parent) = conflict_resolution(
        "on_conflict = 'resolver'\nresolver_agent = 'cursor'",
        "cursor",
        FakeResolution::Edit,
        "false",
    )?;
    assert_eq!(outcome.state, MergeState::Conflict, "{outcome:?}");
    assert!(
        outcome
            .reason
            .as_deref()
            .unwrap()
            .contains("merge gate failed")
    );
    assert_eq!(outcome.tests[0].state, "failed");
    assert_eq!(outcome.conflicts, ["seed"]);
    assert_eq!(fx.head()?, parent);
    let kept = Worktree::load(&fx.room, &id)?;
    assert_eq!(
        fs::read_to_string(kept.path.join("seed"))?,
        "both changes\n"
    );
    Ok(())
}

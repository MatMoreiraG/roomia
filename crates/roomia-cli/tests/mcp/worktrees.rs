use super::*;

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn isolated_chairs_run_together_and_merge_distinct_files() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    let project = fixture.room.workspace();
    let test_runs = fixture.root.path().join("test-runs");
    fixture.set_tests(&format!("echo tested >> '{}'", test_runs.display()))?;
    let a = fixture.call(&["chair-a", "parallel", "--role", "junior", "--background"])?;
    let b = fixture.call(&["chair-b", "parallel", "--role", "junior", "--background"])?;
    let a_path = fixture.cwd("chair-a")?;
    let b_path = fixture.cwd("chair-b")?;
    assert_ne!(a_path, b_path);
    assert_ne!(a_path, project);
    assert_ne!(b_path, project);
    for name in ["chair-a", "chair-b"] {
        assert!(!project.join(name).exists());
    }
    let jobs = roomia_core::jobs::Jobs::new(&fixture.room);
    let mut statusline = fixture
        .command()
        .args(["statusline", "--no-color"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    writeln!(
        statusline.stdin.take().unwrap(),
        "{}",
        json!({"cwd":project})
    )?;
    let output = statusline.wait_with_output()?;
    assert!(output.status.success());
    let statusline = String::from_utf8(output.stdout)?;
    for job in [&a, &b] {
        let live = jobs.status(job["id"].as_str())?;
        assert_eq!(live["chair"], job["chair"]);
        assert_eq!(live["status"], "running");
        assert!(
            statusline.contains(&format!(" #{} ", job["chair"])),
            "{statusline}"
        );
    }
    fixture.release("chair-a")?;
    fixture.release("chair-b")?;
    for (name, job, path) in [("chair-a", a, a_path), ("chair-b", b, b_path)] {
        let result = fixture.wait(&job)?;
        assert_eq!(result["text"], "done");
        assert!(result["warning"].is_null(), "{result}");
        assert_eq!(result["merge"]["state"], "accepted");
        assert!(result["merge"]["from"].is_string());
        assert_eq!(jobs.status(job["id"].as_str())?["changes"], name);
        assert_eq!(fs::read_to_string(project.join(name))?, format!("{name}\n"));
        assert!(!path.exists());
    }
    assert_eq!(fixture.git(&project, &["status", "--porcelain"])?, "");
    assert_eq!(fs::read_to_string(test_runs)?, "tested\ntested\n");
    assert_eq!(
        fixture.git(&project, &["branch", "--list", "roomia/*"])?,
        ""
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_failed_merge_test_resumes_the_same_session_and_the_fix_lands() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    let project = fixture.room.workspace();
    let runs = fixture.root.path().join("check-runs");
    // Fails while `fixed` is missing, printing a long output of which only a digest may travel.
    fixture.set_tests(&format!(
        "echo ran >> '{}'; if [ -f fixed ]; then exit 0; fi; \
         n=1; while [ \"$n\" -le 300 ]; do echo \"noise line $n\"; n=$((n + 1)); done; \
         echo 'error: fixed is missing'; echo ' --> src/lib.rs:1:1'; exit 1",
        runs.display()
    ))?;
    let path = fixture.room.path().join("room.toml");
    let mut config = fs::OpenOptions::new().append(true).open(&path)?;
    writeln!(config, "[check]\nenabled = true\nmax_resumes = 3")?;
    drop(config);

    let job = fixture.call(&[
        "chair-a",
        "gate-fixable",
        "--role",
        "junior",
        "--background",
    ])?;
    let result = fixture.wait(&job)?;
    assert_eq!(result["text"], "done", "{result}");
    assert_eq!(result["check"]["state"], "passed", "{result}");
    assert_eq!(result["check"]["resumes"], 1, "{result}");
    assert_eq!(result["check"]["runs"], 2, "{result}");
    // All in the merge queue: two failing runs (the retry), one resume, one passing run.
    assert_eq!(fs::read_to_string(&runs)?, "ran\nran\nran\n");
    assert_eq!(result["merge"]["state"], "accepted", "{result}");
    assert!(result["merge"]["tested"].is_string(), "{result}");
    assert_eq!(fs::read_to_string(project.join("fixed"))?, "fixed\n");

    let prompts = fs::read_to_string(fixture.root.path().join("chair-a/fix-prompts"))?;
    assert!(prompts.contains("resume session-chair-a"), "{prompts}");
    assert!(prompts.contains("error: fixed is missing"), "{prompts}");
    assert!(prompts.contains("--> src/lib.rs:1:1"), "{prompts}");
    assert!(!prompts.contains("noise line 1\n"), "{prompts}");
    assert!(!prompts.contains("noise line 150"), "{prompts}");
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn the_merge_queue_blocks_a_job_that_makes_no_progress_and_roomia_check_prints_the_digest()
-> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    let project = fixture.room.workspace();
    fixture.set_tests("echo 'error: never passes'; exit 1")?;
    let path = fixture.room.path().join("room.toml");
    let mut config = fs::OpenOptions::new().append(true).open(&path)?;
    writeln!(config, "[check]\nenabled = true")?;
    drop(config);

    let job = fixture.call(&["chair-a", "gate-stuck", "--role", "junior", "--background"])?;
    let result = fixture.wait(&job)?;
    assert_eq!(result["status"], "blocked", "{result}");
    assert_eq!(result["check"]["state"], "blocked", "{result}");
    assert_eq!(result["check"]["resumes"], 1, "{result}");
    let error = result["error"].as_str().context("missing error")?;
    assert!(error.contains("no progress"), "{error}");
    assert!(error.contains("error: never passes"), "{error}");
    assert!(error.contains("roomia merge retry"), "{error}");
    assert_eq!(result["merge"]["state"], "tests_failed", "{result}");
    // Nothing landed; the checkout is kept for the leader.
    assert!(!project.join("stuck").exists());
    let id = job["id"].as_str().context("missing job id")?;
    let status = roomia_core::jobs::Jobs::new(&fixture.room).status(Some(id))?;
    assert_eq!(status["status"], "blocked");

    let output = fixture.command().arg("check").output()?;
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.starts_with("Check failed.\n"), "{stdout}");
    assert!(stdout.contains("- error: never passes"), "{stdout}");
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn isolated_merge_conflict_keeps_the_losing_branch_and_both_versions() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(false, "required")?;
    let project = fixture.room.workspace();
    let a = fixture.call(&["chair-a", "conflict", "--worktree", "--background"])?;
    let b = data(
        &transcript(
            &fixture.room,
            fixture.root.path(),
            &[tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"chair-b", "task":"conflict", "worktree":true, "background":true}),
            )],
            false,
        )?[0],
    );
    fixture.cwd("chair-a")?;
    let b_path = fixture.cwd("chair-b")?;
    fixture.release("chair-a")?;
    assert!(fixture.wait(&a)?["warning"].is_null());
    fixture.release("chair-b")?;
    let result = fixture.wait(&b)?;
    assert_eq!(result["worktree_merge_blocked"], true);
    assert_eq!(result["status"], "blocked");
    assert_eq!(result["merge"]["state"], "conflict");
    assert_eq!(result["merge"]["conflicts"], json!(["shared"]));
    let status = roomia_core::jobs::Jobs::new(&fixture.room).status(b["id"].as_str())?;
    assert_eq!(status["status"], "blocked");
    assert_eq!(status["blocked_reason"], result["merge"]["reason"]);
    let warning = result["warning"]
        .as_str()
        .context("missing conflict warning")?;
    let branch = fixture.git(&b_path, &["branch", "--show-current"])?;
    assert!(
        warning.contains("CONFLICT") && warning.contains(branch.trim()),
        "{warning}"
    );
    assert!(
        warning.contains(" status") && warning.contains(&*b_path.to_string_lossy()),
        "{warning}"
    );
    assert!(
        warning.contains("switch -- room-target")
            && warning.contains("merge --no-autostash --no-overwrite-ignore")
    );
    assert_eq!(fixture.git(&project, &["status", "--porcelain"])?, "");
    assert_eq!(fs::read_to_string(project.join("shared"))?, "chair-a\n");
    assert_eq!(fixture.git(&b_path, &["show", "HEAD:shared"])?, "chair-b\n");
    assert_eq!(fs::read_to_string(b_path.join("shared"))?, "chair-b\n");
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn isolated_merge_leaves_the_dirty_main_index_and_working_files_intact() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    let project = fixture.room.workspace();
    let head = fixture.git(&project, &["rev-parse", "HEAD"])?;
    fs::write(project.join("leader"), "staged by leader\n")?;
    fixture.git(&project, &["add", "leader"])?;
    fs::write(project.join("leader"), "unstaged by leader\n")?;
    fs::write(project.join("untracked"), "untracked by leader\n")?;
    let result = fixture.call(&["chair-a", "dirty"])?;
    assert_eq!(result["merge"]["state"], "accepted_unverified", "{result}");
    assert_eq!(fs::read_to_string(project.join("saved"))?, "job change\n");
    assert_ne!(fixture.git(&project, &["rev-parse", "HEAD"])?, head);
    assert_eq!(
        fixture.git(&project, &["show", ":leader"])?,
        "staged by leader\n"
    );
    assert_eq!(
        fs::read_to_string(project.join("leader"))?,
        "unstaged by leader\n"
    );
    assert_eq!(
        fs::read_to_string(project.join("untracked"))?,
        "untracked by leader\n"
    );

    let head = fixture.git(&project, &["rev-parse", "HEAD"])?;
    let index = fs::read(project.join(".git/index"))?;
    let result = fixture.call(&["chair-a", "touch-leader"])?;
    assert_eq!(result["status"], "blocked");
    assert_eq!(result["merge"]["state"], "parked");
    assert!(
        result["merge"]["reason"]
            .as_str()
            .unwrap()
            .contains("leader"),
        "{result}"
    );
    assert_eq!(fixture.git(&project, &["rev-parse", "HEAD"])?, head);
    assert_eq!(fs::read(project.join(".git/index"))?, index);
    assert_eq!(
        fs::read_to_string(project.join("leader"))?,
        "unstaged by leader\n"
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn writing_jobs_use_their_own_checkout_by_default_after_a_disk_estimate() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    fixture.unset_worktrees()?;
    let project = fixture.room.workspace();
    // An ignored build directory the job checkout would rebuild from cold.
    fs::create_dir(project.join("target"))?;
    fs::write(project.join("target/artifact"), vec![1u8; 96 * 1024])?;
    fs::create_dir_all(project.join(".git/info"))?;
    fs::write(project.join(".git/info/exclude"), "/target/\n")?;
    let head = fixture.git(&project, &["rev-parse", "HEAD"])?;

    let first = fixture
        .command()
        .args(OUTSIDE_CALL)
        .arg("--path=.")
        .args(["chair-a", "dirty"])
        .output()?;
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(first.status.success(), "{stderr}");
    let note = stderr
        .lines()
        .find(|line| line.starts_with("Note: Writing jobs get their own Git checkout"))
        .with_context(|| format!("missing checkout estimate: {stderr}"))?;
    assert!(
        note.contains("tracked files")
            && note.contains("target/ in the project uses")
            && note.contains("KiB")
            && note.contains("worktrees = false under [workspace]"),
        "{note}"
    );
    // The note comes before the job, which then ran in its own checkout and landed.
    assert_ne!(
        fs::read_to_string(fixture.root.path().join("chair-a/cwd"))?,
        project.to_str().unwrap()
    );
    assert_eq!(fs::read_to_string(project.join("saved"))?, "job change\n");
    assert_ne!(fixture.git(&project, &["rev-parse", "HEAD"])?, head);

    // Once per room.
    let second = fixture
        .command()
        .args(OUTSIDE_CALL)
        .arg("--path=.")
        .args(["chair-a", "ordinary"])
        .output()?;
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(second.status.success(), "{stderr}");
    assert!(!stderr.contains("Writing jobs get their own"), "{stderr}");
    assert_eq!(
        fs::read_to_string(project.join("ordinary"))?,
        "shared checkout\n"
    );
    assert_eq!(fixture.git(&project, &["status", "--porcelain"])?, "");

    let listed = fixture.command().arg("worktrees").output()?;
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert!(
        stdout.starts_with("Each job checkout: about ") && stdout.contains("(target/)"),
        "{stdout}"
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn the_first_mcp_writing_call_returns_the_disk_estimate_before_its_checkout() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    fixture.unset_worktrees()?;
    let mcp = |name: &str, args: Value| -> Result<Value> {
        let reply = transcript(
            &fixture.room,
            fixture.root.path(),
            &[tool(1, name, args)],
            false,
        )?;
        Ok(data(&reply[0]))
    };
    let call = |task: &str| {
        mcp(
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent": "chair-a", "task": task, "paths": ["."]}),
        )
    };
    // The estimate moves the first call to the background, so the leader reads it while the
    // job starts and can cancel it.
    let first = call("dirty")?;
    let warning = first["warning"].as_str().context("missing estimate")?;
    assert!(
        warning.contains("Writing jobs get their own Git checkout")
            && warning.contains("worktrees = false under [workspace]"),
        "{first}"
    );
    fixture.wait(&first)?;
    let done = mcp("job_result", json!({"id": first["id"]}))?;
    assert_eq!(done["merge"]["state"], "accepted_unverified", "{done}");
    // Later calls stay synchronous and carry no estimate.
    let second = call("ordinary")?;
    assert_eq!(second["text"], "done", "{second}");
    assert!(
        !second["warning"]
            .as_str()
            .unwrap_or_default()
            .contains("Writing jobs get their own"),
        "{second}"
    );
    Ok(())
}

#[test]
fn the_default_falls_back_quietly_outside_git() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    fixture.unset_worktrees()?;
    let project = fixture.room.workspace();
    fs::rename(project.join(".git"), fixture.root.path().join("git-backup"))?;
    let output = fixture
        .command()
        .args(OUTSIDE_CALL)
        .args(["chair-a", "ordinary"])
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        !stderr.contains("worktree unavailable") && !stderr.contains("Writing jobs"),
        "{stderr}"
    );
    assert_eq!(
        fs::read_to_string(project.join("ordinary"))?,
        "shared checkout\n"
    );
    assert!(!fixture.room.path().join(".worktree-notice").exists());
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_room_that_turns_worktrees_off_gets_no_estimate_and_shares_the_checkout() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(false, "required")?;
    let project = fixture.room.workspace();
    let output = fixture
        .command()
        .args(OUTSIDE_CALL)
        .args(["chair-a", "ordinary"])
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("Writing jobs get their own"), "{stderr}");
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("chair-a/cwd"))?,
        project.to_str().unwrap()
    );
    assert!(!fixture.room.path().join(".worktree-notice").exists());
    assert!(!fixture.root.path().join("state/roomia/worktrees").exists());
    let listed = fixture.command().arg("worktrees").output()?;
    assert!(
        String::from_utf8_lossy(&listed.stdout)
            .starts_with("Worktrees are off for this room ([workspace] worktrees = false).")
    );
    Ok(())
}

#[test]
fn call_agent_report_argument_chooses_the_report_or_the_old_footer() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    roomia_core::vault::Vault::init(room.path(), &room.workspace())?;
    // The vault keeps its own Git repository; the fixture PATH has only the fake tools.
    roomia_core::link_test_program(dir.path(), "git", &roomia_core::test_git_program())?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nsandbox = 'off'\n",
    )?;
    let last_prompt = dir.path().join("last-prompt");
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        format!(
            r#"#!/bin/sh
for prompt do :; done
printf '%s' "$prompt" > '{}'
echo '{{"type":"thread.started","thread_id":"fixture"}}'
printf '%s\n' '{{"type":"item.completed","item":{{"type":"agent_message","text":"Done: nothing to change.\nLeft: nothing"}}}}'
echo '{{"type":"turn.completed","usage":{{"input_tokens":1,"output_tokens":1}}}}'
"#,
            last_prompt.display()
        ),
    )?;
    roomia_core::make_test_program(&fake)?;
    let replies = transcript(
        &room,
        dir.path(),
        &[
            request(1, "tools/list", json!({})),
            tool(
                2,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"Answer","report":"no"}),
            ),
        ],
        false,
    )?;
    let call = replies[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "call_agent")
        .unwrap();
    assert_eq!(
        call["inputSchema"]["properties"]["report"]["type"],
        "boolean"
    );
    assert_eq!(replies[1]["result"]["isError"], true);
    assert!(content(&replies[1]).contains("report must be a boolean"));

    let footer = "Reply in at most 5 lines; put details in files.";
    // The built-in role instructions describe the shape; the prompt only picks it (#384).
    let report = "Report form: short.";
    for (args, expect_report) in [
        (json!({}), true),
        (json!({"report": true}), true),
        (json!({"report": false}), false),
    ] {
        let mut call =
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"Answer"});
        call.as_object_mut()
            .unwrap()
            .extend(args.as_object().unwrap().clone());
        let reply = transcript(&room, dir.path(), &[tool(1, "call_agent", call)], false)?;
        assert_eq!(
            data(&reply[0])["text"],
            "Done: nothing to change.\nLeft: nothing"
        );
        let prompt = fs::read_to_string(&last_prompt)?;
        assert_eq!(prompt.contains(report), expect_report, "{args}: {prompt}");
        assert_eq!(prompt.contains(footer), !expect_report, "{args}: {prompt}");
    }
    Ok(())
}

/// The optional fields only add their own text: a call without them, or with blank ones, sends
/// the prompt it always did. No vault, so earlier jobs add no pointers between the calls.
#[test]
fn call_agent_optional_fields_extend_the_task_and_nothing_else() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nsandbox = 'off'\n",
    )?;
    let last_prompt = dir.path().join("last-prompt");
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        format!(
            r#"#!/bin/sh
for prompt do :; done
printf '%s' "$prompt" > '{}'
echo '{{"type":"thread.started","thread_id":"fixture"}}'
echo '{{"type":"item.completed","item":{{"type":"agent_message","text":"done"}}}}'
echo '{{"type":"turn.completed","usage":{{"input_tokens":1,"output_tokens":1}}}}'
"#,
            last_prompt.display()
        ),
    )?;
    roomia_core::make_test_program(&fake)?;
    let prompt_of = |args: Value| -> Result<String> {
        let mut call = json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex"});
        call.as_object_mut()
            .unwrap()
            .extend(args.as_object().unwrap().clone());
        let reply = transcript(&room, dir.path(), &[tool(1, "call_agent", call)], false)?;
        assert_eq!(data(&reply[0])["text"], "done");
        Ok(fs::read_to_string(&last_prompt)?)
    };
    let plain = prompt_of(json!({"task": "Answer"}))?;
    let blank = prompt_of(json!({"task": "Answer", "goal": "", "decided": []}))?;
    assert_eq!(blank.as_bytes(), plain.as_bytes());
    assert!(!plain.contains("Goal:"), "{plain}");
    let full = prompt_of(json!({
        "task": "Answer", "goal": "Be brief", "decided": ["No tables"],
        "limits": "Read nothing", "where": "No file", "done": "One line"
    }))?;
    let added = "Answer\n\nGoal: Be brief\nDecided:\n- No tables\nLimits: Read nothing\n\
                 Where: No file\nDone when: One line";
    assert!(full.contains(added), "{full}");
    let goal_only = prompt_of(json!({"goal": "Be brief"}))?;
    assert!(goal_only.contains("Goal: Be brief"), "{goal_only}");
    let neither = transcript(
        &room,
        dir.path(),
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","done":"One line"}),
        )],
        false,
    )?;
    assert!(content(&neither[0]).contains("call_agent needs a task or a goal"));
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn turned_off_and_read_only_calls_stay_in_the_room_checkout() -> Result<()> {
    skip_without_nested_bwrap!();
    for enabled in [false, true] {
        let fixture = WorktreeFixture::new(enabled, "required")?;
        let project = fixture.room.workspace();
        let head = fixture.git(&project, &["rev-parse", "HEAD"])?;
        let args = if enabled {
            vec!["chair-a", "ordinary", "--worktree=false"]
        } else {
            vec!["chair-a", "ordinary"]
        };
        let result = fixture.call(&args)?;
        assert_eq!(result["text"], "done");
        assert_eq!(
            fs::read_to_string(project.join("ordinary"))?,
            "shared checkout\n"
        );
        assert_eq!(fixture.git(&project, &["rev-parse", "HEAD"])?, head);
        let reader = fixture.call(&[
            "chair-reader",
            "read-only",
            "--role",
            "junior",
            "--read-only",
            "--worktree",
        ])?;
        assert_eq!(reader["text"], "done");
        assert_eq!(
            fs::read_to_string(fixture.root.path().join("chair-a/cwd"))?,
            project.to_str().unwrap()
        );
        assert!(!fixture.root.path().join("chair-reader/cwd").try_exists()?);
        assert!(!fixture.root.path().join("state/roomia/worktrees").exists());
    }
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn explicit_read_only_senior_calls_keep_shell_access_and_block_writes() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    let project = fixture.room.workspace();
    for name in ["chair-a", "chair-b"] {
        let account = fixture.root.path().join(name);
        fs::write(account.join("auth.json"), "fixture")?;
        fs::write(account.join("unrelated.json"), "fixture")?;
    }
    let sync = fixture.call(&[
        "chair-a",
        "verify-read-only in CLI",
        "--role",
        "senior",
        "--read-only",
        "--worktree",
    ])?;
    assert_eq!(sync["text"], "done");
    assert!(sync["merge"].is_null(), "{sync}");

    let replies = transcript(
        &fixture.room,
        fixture.root.path(),
        &[tool(
            1,
            "call_agent",
            json!({
                "plan":"none","reason":OUTSIDE_REASON,
                "agent": "chair-b",
                "task": "verify-read-only in MCP",
                "role": "senior",
                "read_only": true,
                "worktree": true,
                "background": true
            }),
        )],
        false,
    )?;
    let background = fixture.wait(&data(&replies[0]))?;
    assert_eq!(background["text"], "done");
    assert!(background["merge"].is_null(), "{background}");
    assert!(!fixture.root.path().join("state/roomia/worktrees").exists());
    assert!(!fixture.room.path().join(".worktree-notice").exists());
    for name in ["chair-a", "chair-b"] {
        assert!(!fixture.root.path().join(name).join("cwd").try_exists()?);
    }
    assert_eq!(fs::read_to_string(project.join("shared"))?, "original\n");
    assert!(!project.join("report.md").exists());
    assert!(!project.join(".git/review-ref").exists());
    assert!(!fixture.room.path().join("deliverables/review.md").exists());

    let ordinary = fixture.call(&[
        "chair-a",
        "ordinary",
        "--role",
        "senior",
        "--worktree=false",
    ])?;
    assert_eq!(ordinary["text"], "done");
    assert_eq!(
        fs::read_to_string(project.join("ordinary"))?,
        "shared checkout\n"
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_non_git_writer_waits_for_the_shared_checkout_while_a_reader_runs() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    let project = fixture.room.workspace();
    fs::rename(project.join(".git"), fixture.root.path().join("git-backup"))?;
    let first = fixture.call(&["chair-a", "hold-agent", "--background"])?;
    wait_for_file(&fixture.root.path().join("chair-a/holding"))?;
    let second = fixture.call(&["chair-b", "ordinary", "--background"])?;
    let waiting = wait_for_job_status(&fixture.room, second["id"].as_str().unwrap(), "waiting")?;
    assert!(waiting["waiting_on"].as_str().is_some(), "{waiting}");
    assert!(!project.join("ordinary").exists());

    let reader = fixture.call(&[
        "chair-reader",
        "read-only",
        "--role",
        "junior",
        "--read-only",
        "--background",
    ])?;
    let read = fixture.wait(&reader)?;
    assert_eq!(read["text"], "done");
    assert!(
        read["warning"].is_null() && read["merge"].is_null(),
        "{read}"
    );
    assert!(!fixture.root.path().join("chair-reader/cwd").try_exists()?);
    assert!(!fixture.root.path().join("state/roomia/worktrees").exists());
    fixture.release("chair-a")?;
    for job in [&first, &second] {
        let result = fixture.wait(job)?;
        assert_eq!(
            result["warning"],
            "worktree unavailable: workspace is not a Git checkout root; used the shared checkout"
        );
        assert!(result["merge"].is_null());
    }
    assert_eq!(
        fs::read_to_string(project.join("ordinary"))?,
        "shared checkout\n"
    );
    Ok(())
}

#[test]
fn unsupported_git_checkouts_fall_back_to_the_workspace_lock() -> Result<()> {
    for (kind, reason) in [
        ("tracked", "room directory is tracked"),
        ("detached", "HEAD is detached"),
        ("unborn", "has no commit"),
        ("lfs", "uses Git LFS"),
        ("submodule", "uses submodules"),
    ] {
        let fixture = WorktreeFixture::new(true, "off")?;
        let project = fixture.room.workspace();
        match kind {
            "tracked" => {
                fs::write(fixture.room.path().join("tracked"), "tracked\n")?;
                fixture.git(&project, &["add", "-f", ".roomia/tracked"])?;
                fixture.git(&project, &["commit", "-m", "track a room file"])?;
            }
            "detached" => {
                fixture.git(&project, &["checkout", "--detach"])?;
            }
            "unborn" => {
                fs::rename(project.join(".git"), fixture.root.path().join("git-backup"))?;
                fixture.git(&project, &["init", "-b", "unborn"])?;
            }
            "lfs" => {
                fs::create_dir(project.join("assets"))?;
                fs::write(project.join("assets/.gitattributes"), "*.bin filter=lfs\n")?;
                fixture.git(&project, &["add", "assets"])?;
                fixture.git(&project, &["commit", "-m", "configure LFS attributes"])?;
            }
            "submodule" => {
                fs::write(project.join(".gitmodules"), "")?;
                fixture.git(&project, &["add", ".gitmodules"])?;
                fixture.git(&project, &["commit", "-m", "add submodule metadata"])?;
            }
            _ => unreachable!(),
        }
        let result = fixture.call(&["chair-a", "ordinary"])?;
        let warning = result["warning"]
            .as_str()
            .context("missing fallback warning")?;
        assert!(
            warning.starts_with("worktree unavailable: ") && warning.contains(reason),
            "{warning}"
        );
        assert!(warning.ends_with("; used the shared checkout"), "{warning}");
        assert!(result["merge"].is_null());
        assert_eq!(
            fs::read_to_string(project.join("ordinary"))?,
            "shared checkout\n"
        );
        let workspaces = fixture.root.path().join("state/roomia/workspaces");
        assert!(fs::read_dir(workspaces)?.any(|entry| {
            entry.is_ok_and(|entry| entry.path().extension().is_some_and(|ext| ext == "lock"))
        }));
        assert!(!fixture.root.path().join("state/roomia/worktrees").exists());
    }
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_deliverables_only_role_keeps_the_shared_checkout_path() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    let result = fixture.call(&["chair-a", "deliverable", "--role", "intern"])?;
    assert_eq!(result["text"], "done");
    assert!(
        result["merge"].is_null() && result["warning"].is_null(),
        "{result}"
    );
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("chair-a/cwd"))?,
        fixture.room.workspace().to_str().unwrap()
    );
    assert!(!fixture.root.path().join("state/roomia/worktrees").exists());
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn an_agent_or_seal_failure_keeps_the_worktree_and_skips_the_queue() -> Result<()> {
    skip_without_nested_bwrap!();
    for task in ["fail-agent", "seal-error write to requested.md"] {
        let fixture = WorktreeFixture::new(true, "off")?;
        let job = fixture.call(&["chair-a", task, "--role", "senior", "--background"])?;
        let path = fixture.cwd("chair-a")?;
        let seal_error = task.starts_with("seal-error");
        if seal_error {
            wait_for_file(&fixture.root.path().join("chair-a/holding"))?;
            fs::write(
                fixture.room.workspace().join("requested.md"),
                "leader's copy",
            )?;
            fixture.release("chair-a")?;
        }
        let error = format!("{:#}", fixture.wait(&job).unwrap_err());
        assert!(error.contains("Job worktree retained at"), "{error}");
        assert!(path.exists());
        if seal_error {
            assert!(error.contains("could not seal the job worktree"), "{error}");
        } else {
            assert_eq!(fs::read_to_string(path.join("partial"))?, "partial\n");
        }
        let id = job["id"].as_str().unwrap();
        let status = roomia_core::jobs::Jobs::new(&fixture.room).status(Some(id))?;
        assert_eq!(status["status"], "failed");
        assert!(status["merge"].is_null());
        assert!(
            !fixture
                .room
                .path()
                .join(format!("jobs/{id}.merge.log"))
                .exists()
        );
    }
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_failed_job_offers_salvage_and_salvage_lands_its_kept_checkout() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    let job = fixture.call(&["chair-a", "fail-agent", "--role", "senior", "--background"])?;
    assert!(fixture.wait(&job).is_err());
    let id = job["id"].as_str().unwrap();
    let jobs = roomia_core::jobs::Jobs::new(&fixture.room);
    let failure = jobs.peek_result_with_note(&format!("id {id}"), None)?;
    assert_eq!(failure["status"], "failed");
    assert_eq!(failure["salvage"]["job_salvage"], id, "{failure}");
    assert!(failure["salvage"]["checkout"].is_string(), "{failure}");

    let output = fixture.command().args(["merge", "salvage", id]).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let salvaged: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(salvaged["salvaged"], true);
    assert!(
        matches!(
            salvaged["merge"]["state"].as_str(),
            Some("accepted" | "accepted_unverified")
        ),
        "{salvaged}"
    );
    assert_eq!(
        fs::read_to_string(fixture.room.workspace().join("partial"))?,
        "partial\n"
    );
    assert_eq!(jobs.status(Some(id))?["status"], "done");
    let result = jobs.result(&format!("id {id}"))?;
    assert!(
        result["text"].as_str().unwrap().contains("Salvaged"),
        "{result}"
    );
    // Only a job that died mid-work is salvaged, and only once.
    let again = fixture.command().args(["merge", "salvage", id]).output()?;
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("can be salvaged"));
    Ok(())
}

#[test]
fn a_new_file_outside_the_declared_paths_holds_the_job_and_is_named() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let project = fixture.room.workspace();
    let head = fixture.git(&project, &["rev-parse", "HEAD"])?;
    let output = fixture
        .command()
        .args(OUTSIDE_CALL)
        .args(["chair-a", "dirty"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let jobs = roomia_core::jobs::Jobs::new(&fixture.room);
    let id = job_ids(&fixture.room)?.remove(0);
    let result = jobs.peek_result_with_note(&format!("id {id}"), None)?;
    assert_eq!(result["status"], "blocked", "{result}");
    assert!(
        result["error"]
            .as_str()
            .is_some_and(|error| error.contains("saved") && error.contains("merge retry")),
        "{result}"
    );
    assert_eq!(fixture.git(&project, &["rev-parse", "HEAD"])?, head);
    assert!(!project.join("saved").exists());
    assert_eq!(
        fs::read_to_string(fixture.cwd("chair-a")?.join("saved"))?,
        "job change\n"
    );
    Ok(())
}

use super::*;

#[test]
fn a_merging_job_gives_its_chair_to_the_next_job() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let (testing, release) = fixture.gate_tests()?;
    let first = fixture.call(&["chair-a", "dirty", "--background"])?;
    fixture.wait_for_test_gate(&first, &testing)?;
    let id = first["id"].as_str().unwrap();
    let merging = wait_for_job_status(&fixture.room, id, "merging")?;
    assert!(merging["chair"].is_null(), "{merging}");

    let second = fixture.call(&["chair-a", "probe-agent", "--background"])?;
    wait_for_file(&fixture.root.path().join("chair-a/probe"))?;
    let second_chair = wait_for_job_state(&fixture.room, second["id"].as_str().unwrap(), |job| {
        !job["chair"].is_null()
    })?["chair"]
        .clone();
    assert_eq!(
        second_chair, first["chair"],
        "the merging job gave up its chair"
    );
    fs::write(release, "")?;
    for job in [&first, &second] {
        assert_eq!(fixture.wait(job)?["merge"]["state"], "accepted");
    }
    Ok(())
}

#[test]
fn leader_review_requires_the_diff_and_a_fresh_receipt_for_a_changed_commit() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let room = &fixture.room;
    let path = room.path().join("room.toml");
    let text = fs::read_to_string(&path)?.replace("review = 'none'", "review = 'always'");
    fs::write(&path, text)?;
    let mcp = |name, args| -> Result<Value> {
        Ok(transcript(room, fixture.root.path(), &[tool(1, name, args)], false)?.remove(0))
    };
    let started = fixture.call(&["chair-a", "dirty", "--background"])?;
    let id = started["id"].as_str().context("missing job ID")?;
    let parked = wait_for_job_status(room, id, "review")?;
    assert_eq!(parked["phase"], "waiting for leader review");
    assert_eq!(parked["chair"], started["chair"]);
    assert!(parked["chair"].is_number());
    assert!(!room.workspace().join("saved").exists());
    assert_eq!(roomia_core::merge_queue::snapshot(room)?.length, 0);
    let mail = mcp("readmail", json!({}))?;
    assert!(content(&mail).contains(&format!("{id} (chair-a) is waiting for leader review")));
    let inbox = data(&mcp("inbox", json!({}))?);
    assert!(
        inbox["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| { event["kind"] == "review" && event["job"] == id })
    );

    let approve = |receipt| {
        mcp(
            "job_review_approve",
            json!({"id": id, "receipt": receipt, "reason": "Matches the requested change"}),
        )
    };
    assert_eq!(approve("not-a-receipt")?["result"]["isError"], true);
    let diff = data(&mcp("job_review_diff", json!({"id": id}))?);
    assert!(diff["diff"].as_str().unwrap().contains("+job change"));
    let old_receipt = diff["receipt"].as_str().unwrap();

    // Declares only its own file: one that declared everything would start from the job in
    // review and wait for it to land.
    let other = fixture
        .command()
        .args(OUTSIDE_CALL)
        .args(["--path=probe", "chair-b", "probe-agent", "--background"])
        .output()?;
    assert!(
        other.status.success(),
        "{}",
        String::from_utf8_lossy(&other.stderr)
    );
    let other: Value = serde_json::from_slice(&other.stdout)?;
    let other_id = other["id"].as_str().unwrap();
    wait_for_job_status(room, other_id, "review")?;
    let other_diff = data(&mcp("job_review_diff", json!({"id": other_id}))?);
    let other_approved = fixture
        .command()
        .args([
            "merge",
            "approve",
            other_id,
            "--receipt",
            other_diff["receipt"].as_str().unwrap(),
            "--reason",
            "Reviewed the independent change",
        ])
        .output()?;
    assert!(
        other_approved.status.success(),
        "{}",
        String::from_utf8_lossy(&other_approved.stderr)
    );
    // The CLI reply, unlike the MCP one, still carries the diff.
    let printed: Value = serde_json::from_slice(&other_approved.stdout)?;
    assert_eq!(printed["diff"], other_diff["diff"]);
    assert!(room.workspace().join("probe").is_file());
    assert!(!room.workspace().join("saved").exists());

    fs::write(
        fixture.cwd("chair-a")?.join("saved"),
        "changed after review\n",
    )?;
    let stale = approve(old_receipt)?;
    assert_eq!(stale["result"]["isError"], true);
    assert!(content(&stale).contains("job commit changed"));
    assert!(!room.workspace().join("saved").exists());
    assert!(content(&mcp("readmail", json!({}))?).contains(id));

    let review = fixture.command().args(["merge", "review", id]).output()?;
    assert!(
        review.status.success(),
        "{}",
        String::from_utf8_lossy(&review.stderr)
    );
    let text = String::from_utf8(review.stdout)?;
    assert!(text.contains("+changed after review"));
    let receipt = text
        .lines()
        .last()
        .unwrap()
        .strip_prefix("Approval receipt ")
        .unwrap();
    assert_ne!(receipt, old_receipt);
    let approved = data(&approve(receipt)?);
    assert_ne!(approved["approved_commit"], diff["commit"]);
    assert_eq!(approved["id"], id);
    assert!(approved.get("diff").is_none(), "{approved}");
    assert_eq!(approved["status"], "merging");
    let status = wait_for_job_status(room, id, "done")?;
    assert_eq!(status["merge"]["state"], "accepted_unverified");
    assert_eq!(
        fs::read_to_string(room.workspace().join("saved"))?,
        "changed after review\n"
    );
    assert_eq!(
        status["review"]["verdict"]["reason"],
        "Matches the requested change"
    );
    Ok(())
}

#[test]
fn leader_approval_returns_before_the_gate_ends_and_lands_afterwards() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let room = &fixture.room;
    let (testing, release) = fixture.gate_tests()?;
    let path = room.path().join("room.toml");
    let text = fs::read_to_string(&path)?.replace("review = 'none'", "review = 'always'");
    fs::write(&path, text)?;
    let started = fixture.call(&["chair-a", "dirty", "--background"])?;
    let id = started["id"].as_str().context("missing job ID")?;
    wait_for_job_status(room, id, "review")?;
    let diff = roomia_core::jobs::Jobs::new(room).review_diff(room, id)?;
    // Each call has a server of its own, which exits as soon as the reply is read.
    let approve = || -> Result<Value> {
        let arguments = json!({"id": id, "receipt": diff["receipt"], "reason": "Looks right"});
        let lines = [tool(1, "job_review_approve", arguments)];
        Ok(transcript(room, fixture.root.path(), &lines, false)?.remove(0))
    };

    // The gate runs until `release` exists, so only a call that does not wait for it returns.
    let approved = data(&approve()?);
    assert_eq!(approved["id"], id);
    assert_eq!(approved["status"], "merging");
    assert_eq!(approved["approved_commit"], diff["commit"]);
    fixture.wait_for_test_gate(&started, &testing)?;
    assert!(!room.workspace().join("saved").exists());

    let again = approve()?;
    assert_eq!(again["result"]["isError"], true);
    assert!(content(&again).contains("is not waiting for leader review"));

    fs::write(&release, "")?;
    let landed = wait_for_job_status(room, id, "done")?;
    assert_eq!(landed["merge"]["state"], "accepted", "{landed}");
    assert_eq!(
        fs::read_to_string(room.workspace().join("saved"))?,
        "job change\n"
    );
    assert_eq!(approve()?["result"]["isError"], true);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_killed_approval_runner_leaves_the_merge_for_a_retry() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let room = &fixture.room;
    let (testing, release) = fixture.gate_tests()?;
    let path = room.path().join("room.toml");
    let text = fs::read_to_string(&path)?.replace("review = 'none'", "review = 'leader'");
    fs::write(&path, text)?;
    let started = fixture.call(&["chair-a", "dirty", "--background"])?;
    let id = started["id"].as_str().context("missing job ID")?;
    wait_for_job_status(room, id, "review")?;
    let jobs = roomia_core::jobs::Jobs::new(room);
    let receipt = jobs.review_diff(room, id)?["receipt"].clone();
    let arguments = json!({"id": id, "receipt": receipt, "reason": "Looks right"});
    let approve = [tool(1, "job_review_approve", arguments)];
    transcript(room, fixture.root.path(), &approve, false)?;
    fixture.wait_for_test_gate(&started, &testing)?;

    let runner = jobs.status(Some(id))?["pid"].to_string();
    let killed = Command::new("/bin/kill").args(["-9", &runner]).status()?;
    assert!(killed.success());
    let blocked = wait_for_job_status(room, id, "blocked")?;
    assert!(
        blocked["error"]
            .as_str()
            .unwrap()
            .contains("roomia merge retry")
    );
    assert!(!room.workspace().join("saved").exists());
    let again = transcript(room, fixture.root.path(), &approve, false)?;
    assert_eq!(again[0]["result"]["isError"], true);

    fs::write(&release, "")?;
    let retried = fixture.command().args(["merge", "retry", id]).output()?;
    assert!(
        retried.status.success(),
        "{}",
        String::from_utf8_lossy(&retried.stderr)
    );
    assert_eq!(jobs.status(Some(id))?["status"], "done");
    assert!(room.workspace().join("saved").is_file());
    Ok(())
}

#[test]
fn leader_review_send_back_reuses_the_job_and_rejection_keeps_saved_work() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let room = &fixture.room;
    let path = room.path().join("room.toml");
    let text = fs::read_to_string(&path)?.replace("review = 'none'", "review = 'always'");
    fs::write(&path, text.replace("chairs = 4", "chairs = 1"))?;
    let started = fixture.call(&["chair-a", "dirty", "--background"])?;
    let id = started["id"].as_str().context("missing job ID")?;
    let parked = wait_for_job_status(room, id, "review")?;
    let checkout = fixture.cwd("chair-a")?;
    let jobs = roomia_core::jobs::Jobs::new(room);
    let first = jobs.review_diff(room, id)?;

    let sent_back = transcript(
        room,
        fixture.root.path(),
        &[tool(
            1,
            "job_review_send_back",
            json!({"id": id, "note": "Please revise the saved file"}),
        )],
        false,
    )?;
    let result = data(&sent_back[0]);
    assert_eq!(result["id"], id);
    assert_eq!(result["session"], parked["session"]);
    assert_eq!(result["status"], "running");
    assert_eq!(result["chair"], parked["chair"]);
    let revised = wait_for_job_status(room, id, "review")?;
    assert_eq!(fixture.cwd("chair-a")?, checkout);
    assert_eq!(revised["session"], parked["session"]);
    assert_eq!(revised["chair"], parked["chair"]);
    assert_eq!(revised["agent"], parked["agent"]);
    assert_eq!(revised["status"], "review");
    assert_eq!(job_records(room)?, 1);
    let diff = jobs.review_diff(room, id)?;
    assert_ne!(diff["commit"], first["commit"]);
    assert!(
        diff["diff"]
            .as_str()
            .unwrap()
            .contains("+revised after review")
    );

    let rejected = fixture
        .command()
        .args(["merge", "reject", id, "--reason", "Keep for later"])
        .output()?;
    assert!(
        rejected.status.success(),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    let rejected: Value = serde_json::from_slice(&rejected.stdout)?;
    assert_eq!(rejected["verdict"], "rejected");
    // Run from no terminal, so the leader's options: no "let the leader decide".
    let steps = rejected["next_steps"].as_array().context("next steps")?;
    assert_eq!(steps.len(), 4, "{rejected}");
    assert!(steps[0].as_str().unwrap().contains("from_saved"));
    assert_eq!(rejected["work"]["commit"], diff["commit"]);
    assert!(Path::new(rejected["work"]["patch"].as_str().unwrap()).is_file());
    assert_eq!(
        jobs.saved_start(room, id)?.commit,
        diff["commit"].as_str().unwrap()
    );
    assert!(jobs.status(Some(id))?["chair"].is_null());
    assert!(!room.workspace().join("saved").exists());
    assert!(checkout.is_dir());
    let next = fixture.call(&["chair-b", "no changes"])?;
    assert_eq!(next["merge"]["state"], "accepted");
    assert_eq!(next["chair"], parked["chair"]);
    Ok(())
}

/// #416, #429: the approval or the reason a job got for its role also covers its send-back.
// Senior is on by default only on Linux.
#[cfg(target_os = "linux")]
#[test]
fn a_send_back_does_not_ask_again_for_the_role_of_its_job() -> Result<()> {
    for mode in ["ask", "reason"] {
        let fixture = WorktreeFixture::new(true, "off")?;
        let room = &fixture.room;
        let path = room.path().join("room.toml");
        let text = fs::read_to_string(&path)?.replace("review = 'none'", "review = 'always'");
        fs::write(&path, text)?;
        let path = room.path().join("routing.toml");
        let text = fs::read_to_string(&path)?.replacen("role = 'senior'", "role = 'junior'", 1);
        fs::write(&path, text)?;
        let config = fixture.root.path().join(".config/roomia");
        fs::create_dir_all(&config)?;
        fs::write(
            config.join("settings.json"),
            json!({"above_default": {"chair-a": {"role": mode}}, "model_permissions": {"accounts": {
                "chair-a": {"models": {"fixture": "direct"}}
            }}}).to_string(),
        )?;
        let mcp = |name, args| -> Result<Value> {
            Ok(transcript(room, fixture.root.path(), &[tool(1, name, args)], false)?.remove(0))
        };

        let user = (mode == "ask")
            .then(|| answer_role_request(room.path(), call_approval::Answer::Approve));
        let started = data(&mcp(
            "call_agent",
            json!({
                "plan": "none", "reason": OUTSIDE_REASON, "agent": "chair-a", "role": "senior",
                "role_reason": "Needs a shell.", "task": "dirty", "paths": ["."],
                "background": true,
            }),
        )?);
        if let Some(user) = user {
            assert_eq!(user.join().unwrap()?.role.as_deref(), Some("senior"));
        }
        let id = started["id"].as_str().context("missing job ID")?;
        wait_for_job_status(room, id, "review")?;

        // Nobody answers a card here.
        data(&mcp(
            "job_review_send_back",
            json!({"id": id, "note": "Please revise the saved file"}),
        )?);
        let revised = wait_for_job_status(room, id, "review")?;
        assert_eq!(revised["role"], "senior", "{mode}: {revised}");
        assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
        let diff = roomia_core::jobs::Jobs::new(room).review_diff(room, id)?;
        assert!(
            diff["diff"]
                .as_str()
                .unwrap()
                .contains("+revised after review"),
            "{mode}: {diff}"
        );
    }
    Ok(())
}

#[test]
fn continuing_calls_still_serialize_their_agent_runs() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    fixture.call(&["chair-a", "dirty"])?;
    let first = fixture.call(&["chair-a", "hold-agent", "--continue", "--background"])?;
    wait_for_file(&fixture.root.path().join("chair-a/holding"))?;
    let second = fixture.call(&["chair-a", "probe-agent", "--continue", "--background"])?;
    wait_for_job_status(&fixture.room, second["id"].as_str().unwrap(), "queued")?;
    assert!(!fixture.root.path().join("chair-a/probe").exists());
    fixture.release("chair-a")?;
    for job in [&first, &second] {
        let result = fixture.wait(job)?;
        assert_eq!(result["merge"]["state"], "accepted_unverified", "{result}");
    }
    assert!(fixture.root.path().join("chair-a/probe").is_file());
    Ok(())
}

#[test]
fn cancelling_an_agent_before_sealing_keeps_its_worktree_out_of_the_queue() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let first = fixture.call(&["chair-a", "hold-agent", "--background"])?;
    wait_for_file(&fixture.root.path().join("chair-a/holding"))?;
    let worktree = fixture.cwd("chair-a")?;
    let id = first["id"].as_str().unwrap();
    let jobs = roomia_core::jobs::Jobs::new(&fixture.room);
    jobs.cancel(id)?;
    assert!(
        fixture
            .wait(&first)
            .unwrap_err()
            .to_string()
            .contains("cancelled")
    );
    let status = jobs.status(Some(id))?;
    assert!(status["merge"].is_null());
    assert!(
        status["workspace_warning"]
            .as_str()
            .unwrap()
            .contains("retained")
    );
    assert!(
        !fixture
            .room
            .path()
            .join(format!("jobs/{id}.merge.log"))
            .exists()
    );
    assert_eq!(fs::read_to_string(worktree.join("retained"))?, "retained\n");
    assert!(!fixture.room.workspace().join("retained").exists());
    Ok(())
}

#[test]
fn cancelling_during_queue_tests_keeps_the_worktree_and_cancelling_after_landing_is_rejected()
-> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let (testing, release) = fixture.gate_tests()?;
    let first = fixture.call(&["chair-a", "dirty", "--background"])?;
    fixture.wait_for_test_gate(&first, &testing)?;
    let worktree = fixture.cwd("chair-a")?;
    let id = first["id"].as_str().unwrap();
    let jobs = roomia_core::jobs::Jobs::new(&fixture.room);
    jobs.cancel(id)?;
    fs::write(release, "")?;
    let second = fixture.call(&["chair-b", "ordinary", "--background"])?;
    let result = fixture.wait(&second)?;
    // The second merge has used the checkout after the cancelled merge gave up its turn.
    let start = std::time::Instant::now();
    loop {
        let cancelled = jobs.status(Some(id))?;
        if cancelled["merge"]["state"] == "cancelled" {
            assert_eq!(cancelled["error"], "cancelled");
            assert!(cancelled["merge"]["recovery"].is_string());
            break;
        }
        anyhow::ensure!(
            start.elapsed().as_secs() < 4,
            "missing cancelled merge: {cancelled}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(worktree.exists());
    assert!(!fixture.room.workspace().join("saved").exists());

    assert_eq!(result["merge"]["state"], "accepted");
    let id = second["id"].as_str().unwrap();
    assert!(
        jobs.cancel(id)
            .unwrap_err()
            .to_string()
            .contains("already merged")
    );
    assert_eq!(jobs.status(Some(id))?["status"], "done");
    assert!(fixture.room.workspace().join("ordinary").exists());
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn isolated_merge_refuses_to_overwrite_a_main_file_git_ignores() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    let project = fixture.room.workspace();
    fs::create_dir(project.join("ignored"))?;
    fs::write(project.join("ignored/data"), "main copy\n")?;
    let head = fixture.git(&project, &["rev-parse", "HEAD"])?;
    let result = fixture.call(&["chair-a", "ignored-collision"])?;
    assert_eq!(result["worktree_merge_blocked"], true, "{result}");
    assert_eq!(result["merge"]["state"], "parked");
    assert_eq!(fixture.git(&project, &["rev-parse", "HEAD"])?, head);
    assert_eq!(
        fs::read_to_string(project.join("ignored/data"))?,
        "main copy\n"
    );
    let path = fixture.cwd("chair-a")?;
    assert_eq!(
        fixture.git(&path, &["show", "HEAD:ignored/data"])?,
        "job copy\n"
    );
    Ok(())
}

#[test]
fn isolated_protected_path_audit_keeps_the_violation_out_of_main() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "off")?;
    let output = fixture
        .command()
        .args(OUTSIDE_CALL)
        .args(["chair-a", "protected", "--role", "junior"])
        .output()?;
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr)?;
    let path = fixture.cwd("chair-a")?;
    assert!(
        error.contains(&format!(
            "protected path changed: {}",
            path.join("protected").display()
        )),
        "{error}"
    );
    assert_eq!(fs::read_to_string(path.join("protected"))?, "forbidden\n");
    assert_eq!(
        fs::read_to_string(fixture.room.workspace().join("protected"))?,
        "original\n"
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn isolated_merge_cleans_job_files_and_preserves_main_ignored_files() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    let project = fixture.room.workspace();
    let main_ignored = project.join("ignored/data");
    fs::create_dir(project.join("ignored"))?;
    fs::write(&main_ignored, "main copy\n")?;

    let result = fixture.call(&["chair-a", "ignored", "--role", "senior"])?;
    assert_eq!(result["text"], "done");
    assert_eq!(result["merge"]["state"], "accepted_unverified", "{result}");
    assert!(result["warning"].is_null(), "{result}");
    assert_eq!(fs::read_to_string(project.join("saved"))?, "merged\n");
    assert_eq!(fs::read_to_string(main_ignored)?, "main copy\n");
    assert!(!fixture.cwd("chair-a")?.try_exists()?);
    Ok(())
}

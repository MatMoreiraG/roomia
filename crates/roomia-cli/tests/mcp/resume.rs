use super::*;

/// Comms C12: `job_continue` resumes the session of a job that died mid-work, through
/// call_agent, with a note saying where it was cut off.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn job_continue_resumes_a_failed_jobs_session_with_a_cut_off_note() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(false, "off")?;
    let job = fixture.call(&["chair-a", "fail-late", "--role", "senior", "--background"])?;
    assert!(fixture.wait(&job).is_err());
    let id = job["id"].as_str().unwrap();
    let continued = |id: &str| {
        transcript(
            &fixture.room,
            fixture.root.path(),
            &[tool(
                1,
                "job_continue",
                json!({"id": id, "background": false, "task": "Then write the summary."}),
            )],
            false,
        )
        .map(|mut replies| replies.remove(0))
    };
    let reply = continued(id)?;
    assert_eq!(reply["result"]["isError"], false, "{}", content(&reply));
    let prompt = fs::read_to_string(fixture.root.path().join("chair-a/continued"))?;
    assert!(prompt.contains("session-chair-a"), "{prompt}");
    assert!(prompt.contains("failed:"), "{prompt}");
    assert!(prompt.contains("Then write the summary."), "{prompt}");

    // A job that died before its CLI started a session has nothing to resume.
    let early = fixture.call(&["chair-b", "fail-agent", "--role", "senior", "--background"])?;
    assert!(fixture.wait(&early).is_err());
    let refused = continued(early["id"].as_str().unwrap())?;
    assert_eq!(refused["result"]["isError"], true);
    assert!(
        content(&refused).contains("kept no session"),
        "{}",
        content(&refused)
    );
    Ok(())
}

/// C13: makes job `id` a job stopped at a limit whose work was saved, as `Worktree::save_stop`
/// leaves it: the project branch `roomia/job/<id>` one commit over the room branch, and `stop`
/// and `work` in the job record. An existing record keeps its other fields.
fn save_stopped_job(fixture: &WorktreeFixture, id: &str) -> Result<String> {
    let project = fixture.room.workspace();
    let base = fixture
        .git(&project, &["rev-parse", "HEAD"])?
        .trim()
        .to_owned();
    let branch = format!("roomia/job/{id}");
    fixture.git(&project, &["switch", "--quiet", "-c", &branch])?;
    fs::write(project.join("parent-saved"), "saved by the parent\n")?;
    fixture.git(&project, &["add", "parent-saved"])?;
    fixture.git(
        &project,
        &[
            "commit",
            "--quiet",
            "-m",
            &format!("Saved at limit (job {id})"),
        ],
    )?;
    let commit = fixture
        .git(&project, &["rev-parse", "HEAD"])?
        .trim()
        .to_owned();
    fixture.git(&project, &["switch", "--quiet", "room-target"])?;
    assert!(!project.join("parent-saved").exists());
    stopped_record(
        fixture,
        id,
        json!({"branch": branch, "commit": commit, "base": base,
               "worktree": project.join("kept"), "files": ["parent-saved"],
               "diff_stat": "+1 -0", "build": "unknown", "tokens": 3_100_000,
               "seconds": 900.0, "depth": 1}),
    )?;
    Ok(commit)
}

/// Writes job `id` as `stopped_at_limit` at the hard token cap, with `work` when given.
fn stopped_record(fixture: &WorktreeFixture, id: &str, work: Value) -> Result<()> {
    let jobs = fixture.room.path().join("jobs");
    fs::create_dir_all(&jobs)?;
    let path = jobs.join(format!("{id}.json"));
    let now = Utc::now();
    let mut job = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(_) => json!({
            "id": id, "agent": "chair-a", "task": "Parent task stopped at a limit",
            "pid": 0, "started": now - Duration::minutes(15), "background": true,
            "session": null, "model": null, "effort": null,
        }),
    };
    job["status"] = "stopped_at_limit".into();
    job["finished"] = json!(now);
    job["error"] = "stopped at the hard token cap".into();
    job["stop"] = json!({
        "kind": "hard_token_cap", "account": "chair-a",
        "limit": "3.0M hard token cap (senior role)", "reading": "used 3.1M tokens",
        "at": now, "before_or_after": "after",
    });
    if !work.is_null() {
        job["work"] = work;
    }
    fs::write(path, serde_json::to_vec(&job)?)?;
    Ok(())
}

/// C13 (vypr0 to bz62h): `from_saved` starts the new job's checkout at the saved commit, says
/// so in the prompt and records the chain. Run in the background, so the start point survives
/// the job file the runner reads.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn from_saved_starts_at_saved_commit_and_records_the_chain() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    save_stopped_job(&fixture, "parent1")?;
    let job = fixture.call(&[
        "chair-b",
        "see-saved",
        "--role",
        "senior",
        "--from-saved",
        "parent1",
        "--background",
    ])?;
    fixture.wait(&job)?;
    let agent = fixture.root.path().join("chair-b");
    assert_eq!(
        fs::read_to_string(agent.join("seen"))?,
        "saved by the parent\n"
    );
    let prompt = fs::read_to_string(agent.join("prompt"))?;
    assert!(
        prompt.contains(
            "Your checkout starts from the saved work of job parent1: parent-saved, +1 -0."
        ),
        "{prompt}"
    );
    let id = job["id"].as_str().unwrap();
    let status = roomia_core::jobs::Jobs::new(&fixture.room).status(Some(id))?;
    assert_eq!(status["from_saved"], "parent1", "{status:#}");
    assert_eq!(status["chain"], json!(["parent1"]));
    assert_eq!(status["depth"], 2);
    Ok(())
}

/// C13: without saved work (no record, no `work`, or its branch gone) a `from_saved` call is
/// refused before any job, approval card or agent run, and never falls back to a clean checkout.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn from_saved_without_work_refuses() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    stopped_record(&fixture, "nowork", Value::Null)?;
    save_stopped_job(&fixture, "gone")?;
    fixture.git(
        &fixture.room.workspace(),
        &["branch", "--quiet", "-D", "roomia/job/gone"],
    )?;
    let before = job_ids(&fixture.room)?;
    for selector in ["missing", "nowork", "gone"] {
        let output = fixture
            .command()
            .args(OUTSIDE_CALL)
            .args(["chair-b", "see-saved", "--role", "senior"])
            .args(["--from-saved", selector])
            .output()?;
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!("job {selector} has no saved work")),
            "{stderr}"
        );
    }
    let reply = transcript(
        &fixture.room,
        fixture.root.path(),
        &[tool(
            1,
            "call_agent",
            json!({"agent": "chair-b", "task": "see-saved", "role": "senior",
                   "plan": "none", "reason": "follow-up: nowork",
                   "from_saved": "nowork"}),
        )],
        false,
    )?
    .remove(0);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(
        content(&reply).contains("job nowork has no saved work"),
        "{}",
        content(&reply)
    );
    // A dry run lists the refusal with the others.
    let output = fixture
        .command()
        .args(OUTSIDE_CALL)
        .args(["chair-b", "see-saved", "--role", "senior"])
        .args(["--from-saved", "nowork", "--dry-run"])
        .output()?;
    assert!(output.status.success());
    let dry: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(dry["would_start"], false, "{dry:#}");
    assert!(
        dry["refusals"]
            .to_string()
            .contains("job nowork has no saved work"),
        "{dry:#}"
    );
    assert_eq!(job_ids(&fixture.room)?, before);
    // Saved work needs a job checkout: `--worktree=false` is refused, not run in the room.
    save_stopped_job(&fixture, "kept")?;
    let before_shared = job_ids(&fixture.room)?;
    let output = fixture
        .command()
        .args(OUTSIDE_CALL)
        .args(["chair-b", "see-saved", "--role", "senior"])
        .args(["--from-saved", "kept", "--worktree=false"])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("from_saved needs a job checkout"),
        "{stderr}"
    );
    assert_eq!(job_ids(&fixture.room)?, before_shared);
    assert!(!fixture.root.path().join("chair-b/prompt").exists());
    Ok(())
}

/// C13: the leader's answer can combine `continue` (same session) with `from_saved` (saved
/// work); `job_continue` passes `from_saved` through to call_agent.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn job_continue_with_from_saved_resumes_the_session_on_the_saved_work() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    let job = fixture.call(&["chair-a", "fail-late", "--role", "senior", "--background"])?;
    assert!(fixture.wait(&job).is_err());
    let id = job["id"].as_str().unwrap();
    save_stopped_job(&fixture, id)?;
    let reply = transcript(
        &fixture.room,
        fixture.root.path(),
        &[tool(
            1,
            "job_continue",
            json!({"id": id, "from_saved": id, "background": false, "task": "see-saved"}),
        )],
        false,
    )?
    .remove(0);
    assert_eq!(reply["result"]["isError"], false, "{}", content(&reply));
    let agent = fixture.root.path().join("chair-a");
    let prompt = fs::read_to_string(agent.join("prompt"))?;
    assert!(prompt.contains("session-chair-a"), "{prompt}");
    assert!(
        prompt.contains(&format!(
            "Your checkout starts from the saved work of job {id}: parent-saved, +1 -0."
        )),
        "{prompt}"
    );
    assert_eq!(
        fs::read_to_string(agent.join("seen"))?,
        "saved by the parent\n"
    );
    Ok(())
}

/// C13: `roomia job ID --recover` prints the Git steps for a kept checkout, for people; a job
/// without one says so.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn job_recover_prints_the_git_steps_for_a_kept_checkout() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "off")?;
    let job = fixture.call(&["chair-a", "fail-agent", "--role", "senior", "--background"])?;
    assert!(fixture.wait(&job).is_err());
    let path = fixture.cwd("chair-a")?;
    let id = job["id"].as_str().unwrap();
    let output = fixture.command().args(["job", id, "--recover"]).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let steps = String::from_utf8(output.stdout)?;
    assert!(steps.starts_with("Job worktree retained at "), "{steps}");
    assert!(
        steps.contains(&path.to_string_lossy().into_owned()),
        "{steps}"
    );
    assert!(steps.contains("git -C"), "{steps}");

    stopped_record(&fixture, "plain", Value::Null)?;
    let output = fixture
        .command()
        .args(["job", "plain", "--recover"])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("job plain has no kept checkout"),
        "{stderr}"
    );
    let output = fixture
        .command()
        .args(["job", "wait", id, "--recover"])
        .output()?;
    assert!(!output.status.success());
    Ok(())
}

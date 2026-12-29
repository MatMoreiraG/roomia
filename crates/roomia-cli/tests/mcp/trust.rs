use super::*;

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn untrusted_rooms_ignore_widening_and_ask_before_a_higher_role() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nargs = ['--fixture-arg']\n[opencode]\nworkspace = 'shared'\nrole = 'senior'\n",
    )?;
    fs::write(
        room.path().join("room.toml"),
        "[roles.senior]\ncan = ['edit', 'commit', 'push']\n[protect]\npaths = []\n[sandbox]\nhome = 'real'\n",
    )?;
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
printf '%s\n' "$@" > actual-args
printf '%s\n' '{"type":"thread.started","thread_id":"trust-test"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(fake)?;
    let user = answer_role_request(room.path(), call_approval::Answer::Deny);
    let replies = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "room_status", json!({})),
            tool(
                2,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","tier":"light","task":"read"}),
            ),
            tool(
                3,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"opencode","role":"senior","role_reason":"Needs to review the patch.","task":"review"}),
            ),
        ],
        false,
    )?;
    let status = data(&replies[0]);
    assert_eq!(status["trusted"], false);
    assert!(
        status["trust_notice"]
            .as_str()
            .unwrap()
            .contains("roomia trust")
    );
    for key in [
        "codex.args",
        "opencode.role",
        "sandbox.home",
        "opencode.workspace",
        "protect.paths (removals)",
        "backlog.verify",
    ] {
        assert!(
            status["ignored_settings"]
                .as_array()
                .unwrap()
                .contains(&json!(key)),
            "{key}"
        );
    }
    // Role tables from before #98 load but change nothing, trusted or not.
    assert_eq!(status["obsolete_settings"], json!(["roles.senior"]));
    // An untrusted folder cannot raise opencode's highest role, but the user may still approve
    // one call above it.
    assert_eq!(
        status["agents"][3]["allowed_roles"],
        json!(["intern", "junior"])
    );
    assert_eq!(status["agents"][3]["approval_roles"], json!(["senior"]));
    assert_eq!(data(&replies[1])["role"], "junior");
    assert!(
        data(&replies[1])["trust_notice"]
            .as_str()
            .unwrap()
            .contains("untrusted")
    );
    assert!(!fs::read_to_string(room.path().join("actual-args"))?.contains("--fixture-arg"));
    let asked = user.join().unwrap()?;
    assert_eq!(asked.agent, "opencode");
    assert_eq!(asked.role.as_deref(), Some("senior"));
    let refused = content(&replies[2]);
    assert!(refused.contains("DENIED"), "{refused}");
    assert!(refused.contains("Do not repeat"), "{refused}");

    let alias = dir.path().join("room-alias");
    std::os::unix::fs::symlink(room.path(), &alias)?;
    let trusted = cli(&room, dir.path()).arg("trust").arg(alias).output()?;
    assert!(
        trusted.status.success(),
        "{}: {}",
        trusted.status,
        String::from_utf8_lossy(&trusted.stderr)
    );
    let listed = cli(&room, dir.path()).args(["trust", "--list"]).output()?;
    assert_eq!(
        String::from_utf8(listed.stdout)?.trim(),
        room.path().to_str().unwrap()
    );
    let call = cli(&room, dir.path())
        .args(OUTSIDE_CALL)
        .args(["codex", "review", "--role", "junior"])
        .output()?;
    assert!(
        call.status.success(),
        "{}",
        String::from_utf8_lossy(&call.stderr)
    );
    assert!(String::from_utf8(call.stderr)?.contains("Role: junior"));
    assert!(fs::read_to_string(room.path().join("actual-args"))?.contains("--fixture-arg"));
    assert!(
        cli(&room, dir.path())
            .arg("untrust")
            .output()?
            .status
            .success()
    );
    assert_eq!(
        data(
            &transcript(
                &room,
                dir.path(),
                &[tool(4, "room_status", json!({}))],
                false
            )?[0]
        )["trusted"],
        false
    );
    Ok(())
}

#[test]
fn elicitation_handles_trust_promotion_and_exact_backlog_approval() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nrole = 'junior'\n",
    )?;
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
printf '%s\n' '{"type":"thread.started","thread_id":"elicitation-test"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(fake)?;
    let task = room.path().join("backlog/task.md");
    fs::create_dir_all(task.parent().unwrap())?;
    fs::write(&task, "agent: codex\nverify: echo before\n\nA task\n")?;

    let mut child = mcp(&room, dir.path())?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut send = |message: &Value| -> Result<()> {
        writeln!(input, "{message}")?;
        input.flush()?;
        Ok(())
    };
    let accept = |elicitation: &Value, expected: &str| -> Result<Value> {
        anyhow::ensure!(
            elicitation["method"] == "elicitation/create",
            "{elicitation}"
        );
        anyhow::ensure!(
            elicitation["params"]["message"]
                .as_str()
                .unwrap()
                .contains(expected),
            "{elicitation}"
        );
        Ok(json!({
            "jsonrpc":"2.0", "id":elicitation["id"],
            "result":{"action":"accept","content":{"confirm":true}}
        }))
    };
    send(&request(
        1,
        "initialize",
        json!({
            "protocolVersion":"2025-11-25","capabilities":{"elicitation":{"form":{}}}
        }),
    ))?;
    assert_eq!(response(&mut output)?["id"], 1);

    // Trust is asked through elicitation; a role above the highest is not (the app asks it).
    send(&tool(3, "room_status", json!({})))?;
    send(&accept(&response(&mut output)?, "Trust ")?)?;
    let status = data(&response(&mut output)?);
    assert_eq!(status["trusted"], true);
    assert_eq!(status["agents"][0]["default_role"], "junior");

    send(&tool(7, "backlog_approve", json!({"file":"task.md"})))?;
    let decision = accept(&response(&mut output)?, "echo before")?;
    fs::write(&task, "agent: codex\nverify: echo after\n\nA task\n")?;
    send(&decision)?;
    assert!(content(&response(&mut output)?).contains("changed during approval"));
    send(&tool(8, "backlog_approve", json!({"file":"task.md"})))?;
    send(&accept(&response(&mut output)?, "echo after")?)?;
    assert_eq!(data(&response(&mut output)?)["approved"], true);

    drop(input);
    assert!(child.wait()?.success());
    let list = cli(&room, dir.path()).args(["backlog", "list"]).output()?;
    assert_eq!(String::from_utf8(list.stdout)?.trim(), "task.md — approved");
    Ok(())
}

#[test]
fn a_disabled_senior_role_is_refused_without_asking() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    // Even an untrusted folder may turn the role off.
    fs::write(room.path().join("room.toml"), "[roles]\nsenior = false\n")?;
    let replies = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "room_status", json!({})),
            tool(
                2,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","role":"senior","task":"build"}),
            ),
        ],
        false,
    )?;
    let status = data(&replies[0]);
    assert_eq!(status["senior_enabled"], false);
    assert_eq!(status["agents"][0]["max_role"], "junior");
    assert_eq!(status["agents"][0]["default_role"], "junior");
    assert_eq!(status["agents"][0]["disabled_roles"], json!(["senior"]));
    assert_eq!(replies[1]["result"]["isError"], true);
    let refused = content(&replies[1]);
    assert!(refused.contains("this role is disabled"), "{refused}");
    assert!(refused.contains("No approval was asked"), "{refused}");
    assert!(!room.path().join(call_approval::DIR).exists());
    Ok(())
}

/// Comms C12: the role hook guards only the job's own repository. An senior job's test that
/// runs `git init && git commit` in a temporary folder passes; a commit in the room's
/// repository is still refused.
#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn an_senior_job_commits_in_a_scratch_repository_but_not_in_its_own() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nrole = 'senior'\nsandbox = 'off'\n",
    )?;
    fs::write(
        room.path().join("room.toml"),
        "[workspace]\nworktrees = false\n",
    )?;
    confirm_fixture_senior(&room, dir.path())?;
    roomia_core::link_test_program(dir.path(), "git", &roomia_core::test_git_program())?;
    let git = |args: &[&str]| -> Result<String> {
        let output = fixture_git(room.path()).args(args).output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().into())
    };
    git(&["init", "-q"])?;
    git(&["config", "user.name", "Roomia Fixture"])?;
    git(&["config", "user.email", "fixture@example.invalid"])?;
    git(&["commit", "--allow-empty", "-qm", "initial"])?;
    let before = git(&["rev-parse", "HEAD"])?;
    let scratch = dir.path().join("scratch");
    fs::create_dir(&scratch)?;
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        format!(
            r#"#!/bin/sh
here=$(pwd)
cd '{scratch}' || exit 2
git init -q && git -c user.name=t -c user.email=t@example.invalid commit --allow-empty -qm scratch \
    > "$here/scratch-output" 2>&1 || exit 3
cd "$here" || exit 4
git commit --allow-empty -qm should-be-denied > hook-output 2>&1 && exit 5
printf '%s\n' '{{"type":"thread.started","thread_id":"git-scope"}}'
printf '%s\n' '{{"type":"item.completed","item":{{"type":"agent_message","text":"done"}}}}'
printf '%s\n' '{{"type":"turn.completed","usage":{{"input_tokens":14,"output_tokens":8}}}}'
"#,
            scratch = scratch.display()
        ),
    )?;
    roomia_core::make_test_program(&fake)?;
    let replies = transcript(
        &room,
        dir.path(),
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","role":"senior","task":"fixture"}),
        )],
        false,
    )?;
    assert_eq!(
        replies[0]["result"]["isError"],
        false,
        "{}: scratch: {:?}",
        content(&replies[0]),
        fs::read_to_string(room.path().join("scratch-output"))
    );
    let scratch_head = fixture_git(&scratch)
        .args(["log", "--format=%s", "-1"])
        .output()?;
    assert_eq!(String::from_utf8(scratch_head.stdout)?.trim(), "scratch");
    assert!(
        fs::read_to_string(room.path().join("hook-output"))?
            .contains("role senior does not allow git commit")
    );
    assert_eq!(git(&["rev-parse", "HEAD"])?, before);
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn app_approval_and_unwrapped_git_and_protected_path_audit() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    trust_fixture(&room, dir.path())?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nrole = 'junior'\nsandbox = 'off'\n",
    )?;
    fs::write(
        room.path().join("room.toml"),
        // The audit of the shared checkout is under test, not a job worktree.
        "[workspace]\nworktrees = false\n[protect]\npaths = ['deploy/**']\n",
    )?;
    fs::create_dir(room.path().join("deploy"))?;
    fs::write(room.path().join("deploy/settings.txt"), "before")?;
    roomia_core::link_test_program(dir.path(), "git", &roomia_core::test_git_program())?;
    let git = |args: &[&str]| -> Result<String> {
        let output = fixture_git(room.path()).args(args).output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().into())
    };
    git(&["init", "-q"])?;
    git(&["config", "user.name", "Roomia Fixture"])?;
    git(&["config", "user.email", "fixture@example.invalid"])?;
    git(&["add", "deploy/settings.txt"])?;
    git(&["commit", "-qm", "initial"])?;
    let before = git(&["rev-parse", "HEAD"])?;
    let fake = dir.path().join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
if [ "$ROOMIA_ROLE" = junior ]; then
    git commit --allow-empty -qm should-be-denied > hook-output 2>&1 && exit 2
    git commit --allow-empty --no-verify -qm audited || exit 3
    git branch moved || exit 4
    printf 'after' > deploy/settings.txt
fi
printf '%s\n' '{"type":"thread.started","thread_id":"git-audit"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":14,"output_tokens":8}}'
"#,
    )?;
    roomia_core::make_test_program(fake)?;
    let request = |role| {
        tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","role":role,"role_reason":"Needs commit rights.","task":"fixture"}),
        )
    };
    // Without a role_reason a role above codex's highest role is refused and no card opens.
    let refused = transcript(
        &room,
        dir.path(),
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","role":"senior","task":"fixture"}),
        )],
        false,
    )?;
    assert_eq!(refused[0]["result"]["isError"], true);
    assert!(
        content(&refused[0]).contains(
            "codex asks for role senior, above its highest role junior. Add a role_reason with one or two lines explaining why this role is needed."
        ),
        "{}",
        content(&refused[0])
    );
    assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
    // Above codex's highest role: the call waits for the user's answer in the app.
    let user = answer_role_request(room.path(), call_approval::Answer::Deny);
    let denied = transcript(&room, dir.path(), &[request("senior")], false)?;
    let asked = user.join().unwrap()?;
    assert_eq!(asked.agent, "codex");
    assert_eq!(asked.role.as_deref(), Some("senior"));
    assert!(asked.detail.contains("junior"), "{}", asked.detail);
    assert_eq!(denied[0]["result"]["isError"], true);
    let refused = content(&denied[0]);
    assert!(
        refused.contains("DENIED") && refused.contains("Do not repeat"),
        "{refused}"
    );
    assert!(!room.path().join("hook-output").exists());
    let user = answer_role_request(room.path(), call_approval::Answer::Approve);
    let approved = transcript(&room, dir.path(), &[request("senior")], false)?;
    user.join().unwrap()?;
    assert_eq!(data(&approved[0])["role"], "senior");
    assert!(!room.path().join("hook-output").exists());
    // Approval is per call: the next one at senior asks again.
    let user = answer_role_request(room.path(), call_approval::Answer::Deny);
    transcript(&room, dir.path(), &[request("senior")], false)?;
    user.join().unwrap()?;

    let refused = transcript(&room, dir.path(), &[request("junior")], false)?;
    assert_eq!(refused[0]["result"]["isError"], true);
    assert!(content(&refused[0]).contains("junior role violation"));
    assert!(
        fs::read_to_string(room.path().join("hook-output"))?
            .contains("role junior does not allow git commit")
    );
    let jobs = data(
        &transcript(
            &room,
            dir.path(),
            &[tool(2, "job_status", json!({}))],
            false,
        )?[0],
    );
    let failed = jobs["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["status"] == "failed")
        .unwrap();
    let detail = data(
        &transcript(
            &room,
            dir.path(),
            &[tool(3, "job_status", json!({"id":failed["id"]}))],
            false,
        )?[0],
    );
    assert_eq!(detail["role"], "junior");
    let violation = detail["violation"].as_str().unwrap();
    // A ref move cannot be told from the leader's own commit, so it is never blamed.
    assert!(!violation.contains("HEAD moved") && !violation.contains("update-ref"));
    assert!(violation.contains("protected path changed:"));
    assert_eq!(
        fs::read_to_string(room.path().join("deploy/settings.txt"))?,
        "after"
    );
    assert_ne!(git(&["rev-parse", "HEAD"])?, before);
    Ok(())
}

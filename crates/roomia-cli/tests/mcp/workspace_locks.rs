use super::*;

fn workspace_lock_fixture(root: &Path) -> Result<Room> {
    let room = Room::init(root.join("room"))?;
    trust_fixture(&room, root)?;
    // The chair count is automatic when unset; these jobs need three at once.
    let toml = room.path().join("room.toml");
    let text = fs::read_to_string(&toml)?;
    fs::write(
        &toml,
        format!("[admission]\nenabled = false\n[room]\nchairs = 4\n{text}"),
    )?;
    fs::write(
        room.path().join("routing.toml"),
        r#"[codex]
role = "junior"
workspace = "exclusive"

[codex-intern]
adapter = "codex"
role = "intern"

[codex-shared-a]
adapter = "codex"
role = "junior"
workspace = "shared"

[codex-shared-b]
adapter = "codex"
role = "junior"
workspace = "shared"

[codex-reader]
adapter = "codex"
role = "junior"

[codex-waiter]
adapter = "codex"
role = "junior"
hard_timeout = "2s"
"#,
    )?;
    let codex = root.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
case "$*" in
  *hold-workspace-audit*)
    : > writer-started
    while test ! -f ../release-audit; do /bin/sleep 0.01; done
    printf 'written by the writer\n' > deliverables/writer.md
    while test ! -f ../release-writer; do /bin/sleep 0.01; done ;;
  *hold-workspace*)
    : > writer-started
    while test ! -f ../release-writer; do /bin/sleep 0.01; done ;;
  *wait-workspace*)
    : > waiter-started
    while test ! -f ../release-waiter; do /bin/sleep 0.01; done ;;
  *hold-shared-a*)
    : > shared-a-started
    while test ! -f ../release-shared-a; do /bin/sleep 0.01; done ;;
  *hold-shared-b*)
    : > shared-b-started
    while test ! -f ../release-shared-b; do /bin/sleep 0.01; done ;;
  *fail-read*)
    printf '%s\n' '{"type":"thread.started","thread_id":"failed-reader"}'
    while test ! -f deliverables/writer.md; do /bin/sleep 0.01; done
    exit 7 ;;
  *write-protected*) printf 'changed\n' > protected.txt ;;
esac
printf '%s\n' '{"type":"thread.started","thread_id":"workspace-fixture"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(codex)?;
    Ok(room)
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn read_only_jobs_run_while_a_writer_holds_the_workspace() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = workspace_lock_fixture(dir.path())?;
    let writer = data(
        &transcript(
            &room,
            dir.path(),
            &[tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"hold-workspace","timeout":"10s","background":true}),
            )],
            false,
        )?[0],
    );
    wait_for_file(&room.path().join("writer-started"))?;

    let jobs = roomia_core::jobs::Jobs::new(&room);
    let readers = transcript(
        &room,
        dir.path(),
        &[
            tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex-intern","task":"read","read_only":true,"background":true}),
            ),
            tool(
                2,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex-reader","task":"read","read_only":true,"background":true}),
            ),
        ],
        false,
    )?;
    for reader in &readers {
        let reader = data(reader);
        let result = jobs.wait(
            reader["id"].as_str().unwrap(),
            Some(std::time::Duration::from_secs(3)),
        )?;
        assert_eq!(result["text"], "done");
    }
    let writer_id = writer["id"].as_str().unwrap();
    assert_eq!(jobs.status(Some(writer_id))?["status"], "running");
    fs::write(dir.path().join("release-writer"), "")?;
    jobs.wait(writer_id, Some(std::time::Duration::from_secs(3)))?;
    Ok(())
}

fn start_workspace_job(room: &Room, root: &Path, agent: &str, task: &str) -> Result<String> {
    start_job(room, root, agent, task, false)
}

fn start_job(room: &Room, root: &Path, agent: &str, task: &str, read_only: bool) -> Result<String> {
    let replies = transcript(
        room,
        root,
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":agent,"task":task,"timeout":"10s","read_only":read_only,"background":true}),
        )],
        false,
    )?;
    Ok(data(&replies[0])["id"].as_str().unwrap().into())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn workspace_waiter_lists_live_shared_holders_after_a_runner_crashes() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let root = dir.path();
    let room = workspace_lock_fixture(root)?;
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let a = start_workspace_job(&room, root, "codex-shared-a", "hold-shared-a")?;
    wait_for_file(&room.path().join("shared-a-started"))?;
    let b = start_workspace_job(&room, root, "codex-shared-b", "hold-shared-b")?;
    wait_for_file(&room.path().join("shared-b-started"))?;

    let waiter = start_workspace_job(&room, root, "codex-waiter", "wait-workspace")?;
    let waiting = wait_for_job_status(&room, &waiter, "waiting")?;
    let holders = waiting["waiting_on"].as_str().unwrap();
    for id in [&a, &b] {
        let job = jobs.status(Some(id))?;
        let chair = job["chair"].as_u64().unwrap();
        let agent = job["agent"].as_str().unwrap();
        assert!(holders.contains(&format!(
            "chair {chair} in {} ({agent})",
            room.path().display()
        )));
    }

    let pid = jobs.status(Some(&a))?["pid"].as_u64().unwrap();
    assert!(
        Command::new("/bin/kill")
            .args(["-s", "KILL", &pid.to_string()])
            .status()?
            .success()
    );
    fs::write(root.join("release-shared-a"), "")?;
    let waiting = wait_for_job_state(&room, &waiter, |status| {
        status["waiting_on"].as_str().is_some_and(|holders| {
            holders.contains("codex-shared-b") && !holders.contains("codex-shared-a")
        })
    })?;
    assert_eq!(waiting["status"], "waiting");
    assert!(!room.path().join("waiter-started").exists());

    fs::write(root.join("release-shared-b"), "")?;
    jobs.wait(&b, Some(std::time::Duration::from_secs(4)))?;
    wait_for_file(&room.path().join("waiter-started"))?;
    fs::write(root.join("release-waiter"), "")?;
    assert_eq!(
        jobs.wait(&waiter, Some(std::time::Duration::from_secs(4)))?["text"],
        "done"
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn failing_reader_does_not_get_a_writers_changes_or_audit_findings() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let root = dir.path();
    let room = workspace_lock_fixture(root)?;
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let writer = start_workspace_job(&room, root, "codex", "hold-workspace-audit")?;
    wait_for_file(&room.path().join("writer-started"))?;
    let reader = start_job(&room, root, "codex-reader", "fail-read", true)?;
    wait_for_job_state(&room, &reader, |status| {
        status["session"] == "failed-reader"
    })?;

    fs::write(root.join("release-audit"), "")?;
    let failed = wait_for_job_status(&room, &reader, "failed")?;
    assert!(failed["changes"].is_null());
    assert!(failed["violation"].is_null());
    let error = failed["error"].as_str().unwrap();
    assert!(error.contains("exit status: 7"), "{error}");
    assert!(
        !error.contains("writer.md") && !error.contains("usable result"),
        "{error}"
    );
    assert_eq!(jobs.status(Some(&writer))?["status"], "running");
    fs::write(root.join("release-writer"), "")?;
    jobs.wait(&writer, Some(std::time::Duration::from_secs(4)))?;
    assert!(
        jobs.status(Some(&writer))?["changes"]
            .as_str()
            .unwrap()
            .contains("deliverables/writer.md")
    );
    Ok(())
}

#[test]
fn a_local_call_on_an_unavailable_machine_is_refused_without_a_failed_job() -> Result<()> {
    let dir = fixture_dir()?;
    let root = dir.path();
    let room = Room::init(root)?;
    let control = root.join("llm-local");
    fs::write(&control, "#!/bin/sh\nexit 1\n")?;
    roomia_core::make_test_program(&control)?;
    for background in [false, true] {
        let mut call = cli(&room, root);
        call.args(UNNAMED_CALL).args(["local", "summarise"]);
        if background {
            call.arg("--background");
        }
        let output = call.output()?;
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("no job was started"), "{stderr}");
        assert!(stderr.contains("on battery / lid closed / hot"), "{stderr}");
    }
    let jobs = cli(&room, root).args(["jobs", "--json"]).output()?;
    let jobs: Value = serde_json::from_slice(&jobs.stdout)?;
    assert_eq!(jobs["jobs"], json!([]));
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn local_intern_waits_for_the_lock_and_reports_its_deliverable() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let root = dir.path();
    let room = workspace_lock_fixture(root)?;
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let opencode = room.path().join("opencode");
    fs::write(
        &opencode,
        r#"#!/bin/sh
test "$ROOMIA_ROLE" = intern || exit 2
printf 'local result\n' > deliverables/local.md || exit 3
printf '%s\n' '{"type":"text","sessionID":"local-intern","part":{"text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(opencode)?;
    let control = root.join("llm-local");
    fs::write(
        &control,
        r#"#!/bin/sh
case "$1" in
    ok) exit 0 ;;
    start) : > "$HOME/local-started" ;;
    *) exit 2 ;;
esac
"#,
    )?;
    roomia_core::make_test_program(control)?;
    let writer = start_workspace_job(&room, root, "codex", "hold-workspace")?;
    wait_for_file(&room.path().join("writer-started"))?;

    // Give the detached runner its own network namespace so the host's health port is unreachable.
    let background = fixture_command("/usr/bin/unshare", root)
        .args(["--user", "--map-current-user", "--net", "--"])
        .arg(env!("CARGO_BIN_EXE_roomia"))
        .arg("--room")
        .arg(room.path())
        .env("PATH", std::env::join_paths([root, room.path()])?)
        .args(UNNAMED_CALL)
        .args(["local", "write deliverable", "--background"])
        .output()?;
    assert!(
        background.status.success(),
        "{}",
        String::from_utf8_lossy(&background.stderr)
    );
    let local: Value = serde_json::from_slice(&background.stdout)?;
    let local = local["id"].as_str().unwrap();
    let waiting = wait_for_job_status(&room, local, "waiting")?;
    assert!(waiting["waiting_on"].as_str().unwrap().contains("(codex)"));
    let deliverable = room.path().join("deliverables/local.md");
    assert!(!deliverable.exists());

    fs::write(root.join("release-writer"), "")?;
    jobs.wait(&writer, Some(std::time::Duration::from_secs(4)))?;
    assert_eq!(
        jobs.wait(local, Some(std::time::Duration::from_secs(4)))?["text"],
        "done"
    );
    assert!(root.join("local-started").is_file());
    assert_eq!(fs::read_to_string(deliverable)?, "local result\n");
    let status = jobs.status(Some(local))?;
    assert_eq!(status["role"], "intern");
    assert_eq!(status["changes"], "deliverables/local.md");
    assert!(status["violation"].is_null());
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_second_workspace_writer_waits_and_is_audited() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let root = dir.path();
    let room = workspace_lock_fixture(root)?;
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(room.path().join("room.toml"))?;
    writeln!(config, "\n[protect]\npaths = ['protected.txt']")?;
    let mut routing = fs::OpenOptions::new()
        .append(true)
        .open(room.path().join("routing.toml"))?;
    // Without a sandbox the write goes through, so the audit is what catches it.
    writeln!(
        routing,
        "\n[codex-unsandboxed]\nadapter = \"codex\"\nrole = \"junior\"\nsandbox = \"off\""
    )?;
    fs::write(room.path().join("protected.txt"), "before\n")?;
    let writer = start_workspace_job(&room, root, "codex", "hold-workspace")?;
    wait_for_file(&room.path().join("writer-started"))?;
    let second = start_workspace_job(&room, root, "codex-unsandboxed", "write-protected")?;
    wait_for_job_status(&room, &second, "waiting")?;

    fs::write(root.join("release-writer"), "")?;
    let failed = wait_for_job_status(&room, &second, "failed")?;
    assert_eq!(failed["changes"], "protected.txt");
    assert!(
        failed["violation"]
            .as_str()
            .unwrap()
            .contains("protected path changed")
    );
    jobs.wait(&writer, Some(std::time::Duration::from_secs(4)))?;
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn waiting_jobs_show_the_workspace_holder_and_start_timing_on_acquisition() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let room = workspace_lock_fixture(dir.path())?;
    let writer = data(
        &transcript(
            &room,
            dir.path(),
            &[tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"hold-workspace","timeout":"30s","background":true}),
            )],
            false,
        )?[0],
    );
    wait_for_file(&room.path().join("writer-started"))?;

    let waiter = data(
        &transcript(
            &room,
            dir.path(),
            &[tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex-waiter","task":"wait-workspace","estimate":0.1,"background":true}),
            )],
            false,
        )?[0],
    );
    let id = waiter["id"].as_str().unwrap();
    wait_for_job_status(&room, id, "waiting")?;
    std::thread::sleep(std::time::Duration::from_millis(6500));

    let chair = waiter["chair"].to_string();
    let views = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "job_status", json!({"id":chair})),
            tool(2, "room_status", json!({})),
        ],
        false,
    )?;
    let waiting = data(&views[0]);
    assert_eq!(waiting["id"], id);
    assert_eq!(waiting["status"], "waiting");
    assert_eq!(waiting["elapsed"], 0.0);
    assert!(waiting["started"].is_null());
    let holder = waiting["waiting_on"].as_str().unwrap();
    assert!(holder.contains("codex") && holder.contains(&format!("chair {}", writer["chair"])));
    let overview = data(&views[1]);
    assert!(
        overview["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|job| job["id"] == id
                && job["status"] == "waiting"
                && job["waiting_on"] == holder)
    );
    let listing = cli(&room, dir.path()).arg("jobs").output()?;
    assert!(listing.status.success());
    let listing = String::from_utf8(listing.stdout)?;
    assert!(
        listing
            .lines()
            .any(|line| line.contains("waiting") && line.contains(holder))
    );
    assert!(!room.path().join("waiter-started").exists());

    let released = Utc::now();
    fs::write(dir.path().join("release-writer"), "")?;
    wait_for_file(&room.path().join("waiter-started"))?;
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let running = jobs.status(Some(id))?;
    assert_eq!(running["status"], "running");
    assert!(running["waiting_on"].is_null());
    assert!(running["overrun"].is_null());
    let started: chrono::DateTime<Utc> = serde_json::from_value(running["started"].clone())?;
    assert!(started >= released);
    fs::write(dir.path().join("release-waiter"), "")?;
    let result = jobs.wait(id, Some(std::time::Duration::from_secs(20)))?;
    assert_eq!(result["text"], "done");
    assert!(jobs.status(Some(id))?["overrun"].is_null());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workspace_locks_span_rooms_and_track_shared_changes() -> Result<()> {
    let dir = fixture_dir()?;
    let work = dir.path().join("project");
    fs::create_dir(&work)?;
    let a = Room::init_with_workspace(dir.path().join("a"), Some(&work))?;
    let b = Room::init(dir.path().join("b"))?;
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(&work, &alias)?;
    fs::write(
        b.path().join("room.toml"),
        format!(
            "workspace = {:?}\n[leader]\nmax_unread = 1\n",
            alias.to_str().unwrap()
        ),
    )?;
    let b = Room::open(b.path())?;
    trust_fixture(&b, dir.path())?;
    fs::write(
        b.path().join("routing.toml"),
        "[opencode]\nsandbox = 'off'\n",
    )?;
    // Senior codex calls share the workspace lock, which this test tracks.
    raise_to_senior(&a, "codex")?;
    raise_to_senior(&b, "codex")?;
    // With a model list the call has no warning of its own beside the workspace one.
    let routing = a.path().join("routing.toml");
    let text = fs::read_to_string(&routing)?;
    fs::write(
        &routing,
        text.replacen("[codex]\n", "[codex]\nmodels = ['fixture']\n", 1),
    )?;
    let codex = dir.path().join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
# The prompt alone: the role's instructions are among the other arguments.
for prompt do :; done
case "$prompt" in
  *first*)
    : > solo-a
    printf 'a' > common
    : > first-started
    while test ! -f ../release; do /bin/sleep 0.01; done
    : > tail-a ;;
  *) printf 'bb' >> common; : > solo-b ;;
esac
printf '%s\n' '{"type":"thread.started","thread_id":"shared"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(codex)?;
    let opencode = dir.path().join("opencode");
    fs::write(
        &opencode,
        r#"#!/bin/sh
: > exclusive-ran
printf '%s\n' '{"type":"text","sessionID":"exclusive","part":{"text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(opencode)?;
    let mut first = mcp(&a, dir.path())?;
    let mut first_input = first.stdin.take().unwrap();
    let mut first_output = BufReader::new(first.stdout.take().unwrap());
    writeln!(
        first_input,
        "{}",
        tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"first update common.txt; must pass","timeout":"8s"})
        )
    )?;
    wait_for_file(&work.join("first-started"))?;

    let second = transcript(
        &b,
        dir.path(),
        &[
            tool(
                1,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"codex","task":"second","timeout":"4s"}),
            ),
            tool(
                2,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"opencode","task":"wait","background":true}),
            ),
        ],
        false,
    )?;
    let second = [data(&second[0]), data(&second[1])];
    assert!(second[0]["warning"].as_str().unwrap().contains("common"));
    let queued = second[1]["id"].as_str().unwrap();
    wait_for_job_status(&b, queued, "waiting")?;
    let queued_responses = transcript(
        &b,
        dir.path(),
        &[
            tool(1, "job_status", json!({"id":queued})),
            tool(2, "job_cancel", json!({"id":queued})),
            tool(
                3,
                "call_agent",
                json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"opencode","task":"run after release","background":true}),
            ),
        ],
        false,
    )?;
    let blocked = data(&queued_responses[0]);
    assert_eq!(blocked["status"], "waiting");
    assert!(blocked["waiting_on"].as_str().unwrap().contains("codex"));
    assert_eq!(data(&queued_responses[1])["error"], "cancelled");
    assert!(!work.join("exclusive-ran").exists());

    fs::write(dir.path().join("release"), "")?;
    let result = data(&response(&mut first_output)?);
    let warning = result["warning"].as_str().unwrap();
    assert!(warning.contains("chair 1") && warning.contains("common"));
    let status = roomia_core::jobs::Jobs::new(&a).status(result["id"].as_str())?;
    assert_eq!(status["workspace_warning"], warning);
    let changes = status["changes"].as_str().unwrap();
    assert!(changes.contains("solo-a") && changes.contains("tail-a"));
    assert!(!changes.contains("solo-b"));
    drop(first_input);
    assert!(first.wait()?.success());
    let waiting = data(&queued_responses[2]);
    let result = roomia_core::jobs::Jobs::new(&b).wait(
        waiting["id"].as_str().unwrap(),
        Some(std::time::Duration::from_secs(4)),
    )?;
    assert_eq!(result["text"], "done");
    assert!(work.join("exclusive-ran").exists());
    Ok(())
}

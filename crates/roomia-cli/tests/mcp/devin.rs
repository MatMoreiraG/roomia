use super::*;

/// The calls the fake Devin CLI logged, one block of lines per call.
fn devin_calls(home: &Path) -> Result<Vec<String>> {
    Ok(fs::read_to_string(home.join(".local/share/devin/calls"))?
        .split("call\n")
        .filter(|call| !call.is_empty())
        .map(str::to_owned)
        .collect())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn devin_reads_in_normal_mode_behind_a_read_only_sandbox_and_writes_with_smart() -> Result<()> {
    skip_without_nested_bwrap!();
    let root = fixture_dir()?;
    let project = root.path().join("project");
    fs::create_dir(&project)?;
    let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
    fs::write(
        room.path().join("room.toml"),
        format!(
            "[workspace]\npath = {}\nworktrees = false\n",
            serde_json::to_string(&project)?
        ),
    )?;
    trust_fixture(&room, root.path())?;
    raise_to_senior(&room, "devin")?;
    write_fixture_script(&root.path().join("devin"), FAKE_DEVIN)?;
    let call = |args: &[&str]| {
        let mut command = cli(&room, root.path());
        command
            .args(UNNAMED_CALL)
            .args(args)
            .args(["--role", "senior"]);
        if !args.contains(&"--model") {
            command.args(["--model=swe-2-flash", "--model-reason=Fixture."]);
        }
        command.output()
    };
    let stderr =
        |output: &std::process::Output| String::from_utf8_lossy(&output.stderr).into_owned();

    // Read-only: --permission-mode dangerous, and the sandbox refuses the write the CLI attempts.
    let read = call(&["devin", "Review the code", "--read-only"])?;
    assert!(read.status.success(), "{}", stderr(&read));
    assert_eq!(String::from_utf8(read.stdout)?.trim(), "pong");
    assert!(!project.join("pwned.txt").exists());
    let calls = devin_calls(root.path())?;
    let first = &calls[0];
    assert!(first.starts_with("-p\n"), "{first}");
    assert!(first.contains("Review the code"), "{first}");
    assert!(
        first.contains(
            "--respect-workspace-trust\nfalse\n--permission-mode\ndangerous\n--process-model\nin-process\n--export\n"
        ),
        "{first}"
    );
    assert!(
        !first.contains("smart") && !first.contains("normal"),
        "{first}"
    );
    assert!(
        first.contains(&format!("cwd={}\n", project.display())),
        "{first}"
    );
    assert!(first.ends_with("write=blocked\n"), "{first}");

    // Writing under the enforced sandbox: --permission-mode dangerous and the model, in the
    // workspace.
    let write = call(&["devin", "Write the file"])?;
    assert!(write.status.success(), "{}", stderr(&write));
    assert_eq!(fs::read_to_string(project.join("pwned.txt"))?, "written\n");
    let second = &devin_calls(root.path())?[1];
    assert!(
        second.contains("--permission-mode\ndangerous\n--process-model\nin-process\n"),
        "{second}"
    );
    assert!(second.contains("--model\nswe-2-flash\n"), "{second}");
    assert!(second.ends_with("write=ok\n"), "{second}");

    // Usage reaches the cost log from the export's final_metrics.
    let costs: Vec<Value> = fs::read_to_string(room.path().join("costs.log"))?
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(costs.len(), 2);
    assert_eq!(costs[1]["agent"], "devin");
    assert_eq!(costs[1]["model"], "swe-2-flash");
    assert_eq!(
        [
            &costs[1]["input_tokens"],
            &costs[1]["cached_tokens"],
            &costs[1]["output_tokens"]
        ],
        [&json!(140), &json!(40), &json!(20)]
    );

    // Models are checked against `devin models`; the override lets an unknown one through.
    let unknown = call(&[
        "devin",
        "Write",
        "--model",
        "nope",
        "--model-reason",
        "test",
    ])?;
    assert!(!unknown.status.success());
    assert!(
        stderr(&unknown).contains("unsupported model \"nope\""),
        "{}",
        stderr(&unknown)
    );
    let allowed = call(&[
        "devin",
        "Write",
        "--model",
        "nope",
        "--model-reason",
        "test",
        "--allow-unknown-model",
    ])?;
    assert!(allowed.status.success(), "{}", stderr(&allowed));
    assert!(devin_calls(root.path())?[2].contains("--model\nnope\n"));
    // A separate effort has no effect on the chosen model.
    let effort = call(&["devin", "Write", "--effort", "high"])?;
    assert!(effort.status.success(), "{}", stderr(&effort));
    assert!(
        stderr(&effort).contains("ignored effort high"),
        "{}",
        stderr(&effort)
    );
    assert!(!devin_calls(root.path())?[3].contains("--effort"));

    // A quota refusal fails the call as a limit, not a generic CLI failure.
    let failed = call(&["devin", "fail-please"])?;
    assert!(!failed.status.success());
    assert!(
        stderr(&failed).contains("devin usage limit reached"),
        "{}",
        stderr(&failed)
    );
    // A role that restricts the shell is refused before the CLI runs.
    let before = devin_calls(root.path())?.len();
    let intern = cli(&room, root.path())
        .args(UNNAMED_CALL)
        .args(["--model=swe-2-flash", "--model-reason=Fixture."])
        .args(["devin", "Look", "--role", "intern"])
        .output()?;
    assert!(!intern.status.success());
    assert!(
        stderr(&intern).contains("intern role has no shell"),
        "{}",
        stderr(&intern)
    );
    assert_eq!(devin_calls(root.path())?.len(), before);
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_writing_devin_call_works_in_the_job_checkout() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    raise_to_senior(&fixture.room, "devin")?;
    let project = fixture.room.workspace();
    let home = fixture.root.path();
    write_fixture_script(&home.join("devin"), FAKE_DEVIN)?;
    let output = fixture
        .command()
        .args(UNNAMED_CALL)
        .args(["--model=swe-2-flash", "--model-reason=Fixture."])
        .arg("--path=pwned.txt")
        .args(["devin", "Write the file"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let call = &devin_calls(home)?[0];
    let cwd = call
        .lines()
        .find_map(|line| line.strip_prefix("cwd="))
        .context("no cwd")?;
    assert!(
        Path::new(cwd).starts_with(home.join("state/roomia/worktrees")),
        "{call}"
    );
    assert!(call.ends_with("write=ok\n"), "{call}");
    // The job's commit lands on the room branch.
    assert_eq!(fs::read_to_string(project.join("pwned.txt"))?, "written\n");
    Ok(())
}

#[test]
fn devin_is_routed_only_while_logged_in() -> Result<()> {
    let root = fixture_dir()?;
    let room = Room::init(root.path().join("room"))?;
    trust_fixture(&room, root.path())?;
    write_fixture_script(&root.path().join("devin"), FAKE_DEVIN)?;
    let route = || {
        cli(&room, root.path())
            .args(["route", "Format files"])
            .output()
    };
    let picked = route()?;
    assert!(
        picked.status.success(),
        "{}",
        String::from_utf8_lossy(&picked.stderr)
    );
    let stdout = String::from_utf8(picked.stdout)?;
    assert!(stdout.starts_with("devin: light task"), "{stdout}");

    // Logged out (and the cached answer gone): not eligible.
    fs::write(root.path().join("logged-out"), "")?;
    fs::remove_dir_all(root.path().join("cache/roomia/login-status"))?;
    let refused = route()?;
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("no eligible installed"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    Ok(())
}

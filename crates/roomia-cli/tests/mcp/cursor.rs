use super::*;

const FAKE_CURSOR: &str = r#"#!/bin/sh
case "$1" in
    status) [ -e "$HOME/logged-out" ] && exit 1; exit 0 ;;
    --list-models) printf 'Available models\n\nauto - Auto\ncomposer-2.5 - Composer 2.5\n'; exit 0 ;;
esac
log="$HOME/.cursor/calls"
printf 'call\n' >> "$log"
printf '%s\n' "$@" >> "$log"
printf 'cwd=%s\n' "$PWD" >> "$log"
if (printf 'written\n' > pwned.txt) 2>/dev/null; then
    printf 'write=ok\n' >> "$log"
else
    printf 'write=blocked\n' >> "$log"
fi
case "$*" in
    *fail-please*)
        printf '%s\n' '{"type":"result","subtype":"error","is_error":true,"result":"Model quota exhausted","session_id":"chat-err","usage":{"inputTokens":7,"outputTokens":1}}'
        exit 1 ;;
esac
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"result":"pong","session_id":"chat-1","request_id":"r","usage":{"inputTokens":100,"outputTokens":20,"cacheReadTokens":40,"cacheWriteTokens":0,"reasoningTokens":5}}'
"#;

/// The calls the fake Cursor CLI logged, one block of lines per call.
fn cursor_calls(home: &Path) -> Result<Vec<String>> {
    Ok(fs::read_to_string(home.join(".cursor/calls"))?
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
fn cursor_reads_in_ask_mode_behind_a_read_only_sandbox_and_writes_with_force() -> Result<()> {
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
    raise_to_senior(&room, "cursor")?;
    write_fixture_script(&root.path().join("agent"), FAKE_CURSOR)?;
    let call = |args: &[&str]| {
        let mut command = cli(&room, root.path());
        command
            .args(UNNAMED_CALL)
            .args(args)
            .args(["--role", "senior"]);
        if !args.contains(&"--model") {
            command.args(["--model=composer-2.5", "--model-reason=Fixture."]);
        }
        command.output()
    };
    let stderr =
        |output: &std::process::Output| String::from_utf8_lossy(&output.stderr).into_owned();

    // Read-only: --mode ask, no --force, and the sandbox refuses the write the CLI attempts.
    let read = call(&["cursor", "Review the code", "--read-only"])?;
    assert!(read.status.success(), "{}", stderr(&read));
    assert_eq!(String::from_utf8(read.stdout)?.trim(), "pong");
    assert!(!project.join("pwned.txt").exists());
    let calls = cursor_calls(root.path())?;
    let first = &calls[0];
    assert!(
        first.starts_with("-p\n--trust\n--output-format\njson\n--mode\nask\n"),
        "{first}"
    );
    assert!(!first.contains("--force"), "{first}");
    assert!(
        first.contains(&format!("cwd={}\n", project.display())),
        "{first}"
    );
    assert!(first.ends_with("write=blocked\n"), "{first}");

    // Writing: --force and the model, in the workspace.
    let write = call(&["cursor", "Write the file"])?;
    assert!(write.status.success(), "{}", stderr(&write));
    assert_eq!(fs::read_to_string(project.join("pwned.txt"))?, "written\n");
    let second = &cursor_calls(root.path())?[1];
    assert!(
        second.contains("--force\n--model\ncomposer-2.5\n"),
        "{second}"
    );
    assert!(!second.contains("--mode\n"), "{second}");
    assert!(second.ends_with("write=ok\n"), "{second}");

    // Usage reaches the cost log: input counts cache reads.
    let costs: Vec<Value> = fs::read_to_string(room.path().join("costs.log"))?
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(costs.len(), 2);
    assert_eq!(costs[1]["agent"], "cursor");
    assert_eq!(costs[1]["model"], "composer-2.5");
    assert_eq!(
        [
            &costs[1]["input_tokens"],
            &costs[1]["cached_tokens"],
            &costs[1]["output_tokens"]
        ],
        [&json!(140), &json!(40), &json!(20)]
    );

    // Models are checked against `agent --list-models`; the override lets an unknown one through.
    let unknown = call(&[
        "cursor",
        "Write",
        "--model",
        "nope",
        "--model-reason",
        "test",
    ])?;
    assert!(!unknown.status.success());
    assert!(
        stderr(&unknown).contains("unsupported model \"nope\" (allowed: auto, composer-2.5)"),
        "{}",
        stderr(&unknown)
    );
    let allowed = call(&[
        "cursor",
        "Write",
        "--model",
        "nope",
        "--model-reason",
        "test",
        "--allow-unknown-model",
    ])?;
    assert!(allowed.status.success(), "{}", stderr(&allowed));
    assert!(cursor_calls(root.path())?[2].contains("--model\nnope\n"));
    // A separate effort has no effect on the chosen model.
    let effort = call(&["cursor", "Write", "--effort", "high"])?;
    assert!(effort.status.success(), "{}", stderr(&effort));
    assert!(
        stderr(&effort).contains("ignored effort high"),
        "{}",
        stderr(&effort)
    );
    assert!(!cursor_calls(root.path())?[3].contains("--effort"));

    // An error result fails the call with the CLI's message.
    let failed = call(&["cursor", "fail-please"])?;
    assert!(!failed.status.success());
    assert!(
        stderr(&failed).contains("Cursor reported an error: Model quota exhausted"),
        "{}",
        stderr(&failed)
    );
    // A role that restricts the shell is refused before the CLI runs.
    let before = cursor_calls(root.path())?.len();
    let intern = cli(&room, root.path())
        .args(UNNAMED_CALL)
        .args(["--model=composer-2.5", "--model-reason=Fixture."])
        .args(["cursor", "Look", "--role", "intern"])
        .output()?;
    assert!(!intern.status.success());
    assert!(
        stderr(&intern).contains("intern role has no shell"),
        "{}",
        stderr(&intern)
    );
    assert_eq!(cursor_calls(root.path())?.len(), before);
    Ok(())
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn a_writing_cursor_call_works_in_the_job_checkout() -> Result<()> {
    skip_without_nested_bwrap!();
    let fixture = WorktreeFixture::new(true, "required")?;
    raise_to_senior(&fixture.room, "cursor")?;
    let project = fixture.room.workspace();
    let home = fixture.root.path();
    write_fixture_script(&home.join("agent"), FAKE_CURSOR)?;
    let output = fixture
        .command()
        .args(UNNAMED_CALL)
        .args(["--model=composer-2.5", "--model-reason=Fixture."])
        .arg("--path=pwned.txt")
        .args(["cursor", "Write the file"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let call = &cursor_calls(home)?[0];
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
fn cursor_is_routed_only_while_logged_in() -> Result<()> {
    let root = fixture_dir()?;
    let room = Room::init(root.path().join("room"))?;
    trust_fixture(&room, root.path())?;
    write_fixture_script(&root.path().join("agent"), FAKE_CURSOR)?;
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
    assert!(stdout.starts_with("cursor: light task"), "{stdout}");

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

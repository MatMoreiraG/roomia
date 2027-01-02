//! Worker logins and worker folders (#330) and the instructions of each role (#384), with fake
//! programs: what a call runs with before and after `roomia worker login`, which names are refused,
//! and what the agent can write.
#![cfg(target_os = "linux")]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use anyhow::{Result, ensure};
use chrono::{Duration, Utc};
use roomia_core::{TestStateHome, room::Room, test_fixture_dir};
use serde_json::{Value, json};

/// `sign_in` and `signed_in` are shell conditions on the arguments; `reply` prints the CLI's
/// events. A run notes its arguments, its login folder and what it could read and write, and
/// waits while the file `hold` exists. The status of a worker login with a file `broken` exits 2.
fn fake(var: &str, sign_in: &str, signed_in: &str, folders: &[PathBuf], reply: &str) -> String {
    let folders = folders
        .iter()
        .map(|path| format!("'{}'", path.display()))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        r#"#!/bin/sh
if {signed_in}; then
  case "${var}" in
    */worker-logins/*)
      [ -f "${var}/broken" ] && exit 2
      [ -f "${var}/signed-in" ]; exit $? ;;
  esac
  exit 0
fi
if {sign_in}; then
  printf '%s' "${{ANTHROPIC_API_KEY-none}}" > "${var}/signed-in"
  exit 0
fi
if [ "$1" = --help ]; then exit 0; fi
printf '%s\n' "$@" > run-args
printf '%s' "${{{var}-none}}" > run-login
while [ -f hold ]; do /bin/sleep 0.05; done
for folder in {folders}; do
  if [ -r "$folder/instructions.md" ]; then printf 'read %s\n' "$folder"; fi
  if (: > "$folder/instructions.md") 2>/dev/null; then printf 'changed %s\n' "$folder"; fi
  if (: > "$folder/new") 2>/dev/null; then printf 'added to %s\n' "$folder"; fi
done > run-access
{reply}
"#
    )
}

const CLAUDE_REPLY: &str = r#"echo '{"type":"system","subtype":"init","session_id":"claude-1"}'
echo '{"type":"result","result":"Claude reply","usage":{"input_tokens":1,"output_tokens":2}}'"#;

const CODEX_REPLY: &str = r#"echo '{"type":"thread.started","thread_id":"codex-1"}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"Codex reply"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":2}}'"#;

struct Fixture {
    dir: tempfile::TempDir,
    room: Room,
    /// Keeps in-process calls in the state folder `roomia` gives the child.
    _state: TestStateHome,
}

impl Fixture {
    /// A trusted room with the worker folder `strict` and both fake programs.
    fn new() -> Result<Self> {
        let dir = test_fixture_dir(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            Some(Path::new(env!("CARGO_TARGET_TMPDIR"))),
        )?;
        let state = TestStateHome::set(dir.path().join("state"));
        let room = Room::init(dir.path().join("room"))?;
        let fixture = Self {
            dir,
            room,
            _state: state,
        };
        fs::create_dir_all(fixture.config(""))?;
        fs::write(
            fixture.config("settings.json"),
            json!({"model_permissions":{"accounts":{
                "codex":{"models":{"fixture":"direct"}},
                "claude":{"models":{"fixture":"direct"}},
                "opencode":{"models":{"opencode/iceman-free":"direct"}}
            }}})
            .to_string(),
        )?;
        let strict = fixture.strict();
        fs::create_dir_all(&strict)?;
        fs::write(strict.join("instructions.md"), "Be strict.\n")?;
        let folders = [strict, fixture.config("workers/junior")];
        for (program, script) in [
            (
                "claude",
                fake(
                    "CLAUDE_CONFIG_DIR",
                    r#"[ "$1 $2" = "auth login" ]"#,
                    r#"[ "$1 $2" = "auth status" ]"#,
                    &folders,
                    CLAUDE_REPLY,
                ),
            ),
            (
                "codex",
                fake(
                    "CODEX_HOME",
                    r#"[ "$1" = login ]"#,
                    r#"[ "$1 $2" = "login status" ]"#,
                    &folders,
                    CODEX_REPLY,
                ),
            ),
        ] {
            let path = fixture.dir.path().join(program);
            fs::write(&path, script)?;
            roomia_core::make_test_program(&path)?;
        }
        // `roomia trust` needs the user's own terminal, which a test does not have.
        roomia_core::trust::set(&fixture.room.workspace(), true)?;
        Ok(fixture)
    }

    fn strict(&self) -> PathBuf {
        self.room.path().join("workers/strict")
    }

    /// A path in the fixture's roomia config folder.
    fn config(&self, path: &str) -> PathBuf {
        self.dir.path().join(".config/roomia").join(path)
    }

    fn roomia(&self, args: &[&str]) -> Result<Output> {
        let home = self.dir.path();
        Ok(Command::new(env!("CARGO_BIN_EXE_roomia"))
            .env_clear()
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("TMPDIR", home)
            .env("PATH", home)
            .env("TZ", "UTC")
            .env("ROOMIA_MIN_FREE_DISK", "0")
            .env("ROOMIA_MAIL_GATE", "off")
            // Only the login commands see a key, to show that they drop it.
            .envs((args[0] == "worker").then_some(("ANTHROPIC_API_KEY", "sk-fake")))
            .env("GIT_CEILING_DIRECTORIES", home.parent().unwrap())
            .current_dir(home)
            .stdin(Stdio::null())
            .arg("--room")
            .arg(self.room.path())
            .args(args)
            .output()?)
    }

    /// Runs `args`, which must succeed, and returns stdout and stderr.
    fn ok(&self, args: &[&str]) -> Result<(String, String)> {
        let output = self.roomia(args)?;
        let (out, err) = (
            String::from_utf8(output.stdout)?,
            String::from_utf8(output.stderr)?,
        );
        ensure!(output.status.success(), "{args:?}: {err}\n{out}");
        Ok((out, err))
    }

    fn call(&self, agent: &str, extra: &[&str]) -> Result<Output> {
        let mut args = vec![
            "call",
            "--plan=none",
            "--reason=standalone: fixture work.",
            "--shell-free=fixture work",
            "--read=.",
            "--model=fixture",
            "--model-reason=Fixture.",
            agent,
            "Look around",
        ];
        args.extend(extra);
        self.roomia(&args)
    }

    /// A call that must succeed; returns stderr.
    fn called(&self, agent: &str, extra: &[&str]) -> Result<String> {
        let output = self.call(agent, extra)?;
        let err = String::from_utf8(output.stderr)?;
        ensure!(output.status.success(), "{agent} {extra:?}: {err}");
        Ok(err)
    }

    /// Starts a background call and returns the job's id and status.
    fn started(&self, agent: &str, extra: &[&str]) -> Result<(String, String)> {
        let mut args = vec!["--background"];
        args.extend(extra);
        let output = self.call(agent, &args)?;
        let err = String::from_utf8(output.stderr)?;
        ensure!(output.status.success(), "{agent} {extra:?}: {err}");
        let job: Value = serde_json::from_slice(&output.stdout)?;
        let text = |key: &str| job[key].as_str().unwrap_or_default().to_owned();
        Ok((text("id"), text("status")))
    }

    /// Waits for the job `id` and returns the `worker` field of its record.
    fn finished(&self, id: &str) -> Result<Value> {
        self.ok(&["job", "wait", id, "--timeout", "60s"])?;
        let path = self.room.path().join(format!("jobs/{id}.json"));
        let job: Value = serde_json::from_slice(&fs::read(path)?)?;
        Ok(job["worker"].clone())
    }

    /// What the last run of a fake program noted.
    fn ran(&self, what: &str) -> Result<String> {
        Ok(fs::read_to_string(
            self.room.path().join(format!("run-{what}")),
        )?)
    }

    /// The `worker` field of every job record.
    fn jobs(&self) -> Result<Vec<Value>> {
        let dir = self.room.path().join("jobs");
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut jobs = Vec::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                let job: Value = serde_json::from_slice(&fs::read(path)?)?;
                jobs.push(job["worker"].clone());
            }
        }
        Ok(jobs)
    }
}

/// Whether a nested `bwrap` can start here; it cannot inside a sandbox that forbids new user
/// namespaces.
fn nested_bwrap_works() -> bool {
    let works = Command::new("bwrap")
        .args(["--unshare-user", "--ro-bind", "/", "/", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !works {
        eprintln!("skipped: a nested bwrap cannot start in this sandbox");
    }
    works
}

#[test]
fn a_call_keeps_the_account_folder_until_the_worker_login_is_signed_in() -> Result<()> {
    if !nested_bwrap_works() {
        return Ok(());
    }
    let fixture = Fixture::new()?;
    let (listed, _) = fixture.ok(&["worker", "logins"])?;
    for account in ["claude", "codex"] {
        let line = format!("{account}: not signed in, run `roomia worker login {account}`");
        assert!(listed.contains(&line), "{listed}");
    }

    // The account folder is `~/.claude`, so its CLAUDE.md and rules are left out by path.
    let user = fixture.dir.path().join(".claude");
    let excludes = serde_json::json!({
        "claudeMdExcludes": [user.join("CLAUDE.md"), user.join("rules/**")]
    });
    let instructions = fixture.config("workers/junior/instructions.md");
    for (agent, used, unused) in [
        (
            "claude",
            format!(
                "--setting-sources\nuser,project,local\n--settings\n{excludes}\n--append-system-prompt-file\n{}\n",
                instructions.display()
            ),
            "--strict-mcp-config",
        ),
        (
            "codex",
            "-c\ndeveloper_instructions=\"You are a junior".to_owned(),
            "--ignore-user-config",
        ),
    ] {
        let err = fixture.called(agent, &[])?;
        let command = format!("`roomia worker login {agent}`");
        assert_eq!(err.matches(&command).count(), 1, "{err}");
        // Only Codex has no known option that leaves the personal file out.
        assert_eq!(err.contains("may load"), agent == "codex", "{err}");
        let line = format!("Instructions: {}\n", instructions.display());
        assert!(err.contains(&line), "{err}");
        let args = fixture.ran("args")?;
        assert!(args.contains(&used), "{args}");
        assert!(!args.contains(unused), "{args}");
        assert!(!fixture.ran("login")?.contains("worker-logins"));
    }
    // Nothing was made for a login nobody uses.
    assert!(!fixture.config("worker-logins").exists());
    for job in fixture.jobs()? {
        assert!(job["login"].is_null(), "{job}");
        assert_eq!(job["folder"]["name"], "junior", "{job}");
        assert_eq!(
            job["instructions"],
            instructions.display().to_string(),
            "{job}"
        );
        assert!(job["note"].is_string(), "{job}");
    }
    Ok(())
}

/// #384: an agent without worker folders gets the instructions of its role in the prompt.
#[test]
fn an_agent_without_worker_folders_gets_its_instructions_in_the_prompt() -> Result<()> {
    if !nested_bwrap_works() {
        return Ok(());
    }
    let fixture = Fixture::new()?;
    let program = fixture.dir.path().join("opencode");
    fs::write(
        &program,
        r#"#!/bin/sh
[ "$1" = run ] || exit 1
for prompt do :; done
printf '%s' "$prompt" > run-prompt
printf '%s\n' '{"type":"text","sessionID":"s","part":{"text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(&program)?;
    let call = || -> Result<(String, String)> {
        let (_, err) = fixture.ok(&[
            "call",
            "--plan=none",
            "--reason=standalone: fixture work.",
            "--read=.",
            // OpenCode's Free plan refuses a model it does not list.
            "--model=opencode/iceman-free",
            "--allow-unknown-model",
            "--model-reason=Fixture.",
            "opencode",
            "Look around",
        ])?;
        Ok((fixture.ran("prompt")?, err))
    };

    let (prompt, err) = call()?;
    let global = fixture.config("workers/junior/instructions.md");
    let built_in = fs::read_to_string(&global)?;
    assert!(prompt.starts_with("Look around"), "{prompt}");
    assert!(prompt.contains(built_in.trim()), "{prompt}");
    assert!(err.contains("for opencode may load"), "{err}");

    // The room's own folder wins, and the job names the file that was used.
    let own = fixture.room.path().join("workers/junior");
    fs::create_dir_all(&own)?;
    fs::write(own.join("instructions.md"), "House rule.\n")?;
    let (prompt, _) = call()?;
    assert!(prompt.contains("\n\nHouse rule.\n\n"), "{prompt}");
    assert!(!prompt.contains("You are a junior"), "{prompt}");
    let used: Vec<_> = fixture
        .jobs()?
        .iter()
        .filter_map(|job| job["instructions"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(used.len(), 2);
    for path in [global, own.join("instructions.md")] {
        assert!(used.contains(&path.display().to_string()), "{used:?}");
    }
    Ok(())
}

/// #384: `roomia worker reset` is the way back to the built-in instructions.
#[test]
fn reset_restores_the_built_in_instructions_of_a_role() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = fixture.config("workers/senior/instructions.md");
    let (out, _) = fixture.ok(&["worker", "reset", "senior"])?;
    assert!(out.contains(&path.display().to_string()), "{out}");
    let built_in = fs::read_to_string(&path)?;
    fs::write(&path, "Mine.\n")?;
    let (out, _) = fixture.ok(&["worker", "reset", "senior"])?;
    assert_eq!(fs::read_to_string(&path)?, built_in);
    let previous = path.with_file_name("instructions.old.md");
    assert!(out.contains(&previous.display().to_string()), "{out}");
    assert_eq!(fs::read_to_string(previous)?, "Mine.\n");
    assert!(
        !fixture
            .roomia(&["worker", "reset", "strict"])?
            .status
            .success()
    );
    Ok(())
}

#[test]
fn a_call_is_refused_while_the_worker_login_cannot_be_checked() -> Result<()> {
    let fixture = Fixture::new()?;
    for agent in ["claude", "codex"] {
        let login = fixture.config(&format!("worker-logins/{agent}"));
        fs::create_dir_all(&login)?;
        fs::write(login.join("broken"), "")?;
        for extra in [&[][..], &["--worker=strict"][..]] {
            let output = fixture.call(agent, extra)?;
            let err = String::from_utf8(output.stderr)?;
            assert!(!output.status.success(), "{agent} {extra:?} was accepted");
            for part in [
                "could not be checked".to_owned(),
                format!("`roomia worker login {agent}`"),
                "`roomia worker logins`".to_owned(),
            ] {
                assert!(err.contains(&part), "{part}: {err}");
            }
        }
    }
    assert!(fixture.jobs()?.is_empty());
    assert!(!fixture.room.path().join("run-args").exists());

    // The unknown result was not kept, so a repaired login is seen at once.
    for agent in ["claude", "codex"] {
        let login = fixture.config(&format!("worker-logins/{agent}"));
        fs::remove_file(login.join("broken"))?;
        fs::write(login.join("signed-in"), "")?;
        let output = fixture.call(agent, &["--dry-run"])?;
        let out = String::from_utf8(output.stdout)?;
        let dry: Value = serde_json::from_str(&out)?;
        assert_eq!(dry["attempts"][0]["worker"]["login"], "worker", "{out}");
    }
    Ok(())
}

#[test]
fn a_queued_fresh_call_uses_a_worker_login_signed_in_meanwhile() -> Result<()> {
    if !nested_bwrap_works() {
        return Ok(());
    }
    let fixture = Fixture::new()?;
    fs::write(
        fixture.room.path().join("routing.toml"),
        "[codex]\nchairs = 1\n",
    )?;
    // Leaves a session in the account's own folder.
    fixture.called("codex", &[])?;
    fs::remove_file(fixture.room.path().join("run-args"))?;
    let hold = fixture.room.path().join("hold");
    fs::write(&hold, "")?;
    let (running, _) = fixture.started("codex", &[])?;
    let deadline = Utc::now() + Duration::seconds(30);
    while !fixture.room.path().join("run-args").exists() {
        ensure!(Utc::now() < deadline, "the first call did not start");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let (resumed, status) = fixture.started("codex", &["--continue=true"])?;
    assert_eq!(status, "queued");
    let (fresh, status) = fixture.started("codex", &["--worker=strict"])?;
    assert_eq!(status, "queued");

    fixture.ok(&["worker", "login", "codex"])?;
    fs::remove_file(hold)?;
    assert!(fixture.finished(&running)?["login"].is_null());
    let worker = fixture.finished(&fresh)?;
    let login = fixture.config("worker-logins/codex");
    assert_eq!(worker["login"], login.display().to_string(), "{worker}");
    assert_eq!(worker["folder"]["name"], "strict", "{worker}");
    // A call that continues a session keeps the folder it was planned with.
    let worker = fixture.finished(&resumed)?;
    assert!(worker["login"].is_null(), "{worker}");
    Ok(())
}

#[test]
fn a_signed_in_claude_call_uses_its_worker_login_and_folder() -> Result<()> {
    if !nested_bwrap_works() {
        return Ok(());
    }
    let fixture = Fixture::new()?;
    fixture.called("claude", &[])?;
    fixture.ok(&["worker", "login", "claude"])?;
    let login = fixture.config("worker-logins/claude");
    // The login ran in the new folder, without the key of the user's shell.
    assert_eq!(fs::read_to_string(login.join("signed-in"))?, "none");
    let (listed, _) = fixture.ok(&["worker", "logins"])?;
    assert!(listed.contains("claude: signed in\n"), "{listed}");
    assert!(listed.contains("codex: not signed in"), "{listed}");

    // The session saved in the account's own folder is not resumed from the new one.
    let err = fixture.called("claude", &["--continue=true"])?;
    assert!(err.contains("another login folder"), "{err}");
    let args = fixture.ran("args")?;
    let junior = fixture.config("workers/junior");
    assert!(!args.contains("--resume\n"), "{args}");
    assert!(args.contains("--setting-sources\nproject\n"), "{args}");
    assert!(args.contains("--strict-mcp-config\n"), "{args}");
    let settings = junior.join("claude-settings.json");
    assert!(
        args.contains(&format!("--settings\n{}\n", settings.display())),
        "{args}"
    );
    assert_eq!(fixture.ran("login")?, login.display().to_string());

    // The next one is in the same folder, so it is resumed.
    let err = fixture.called("claude", &["--continue=true", "--worker=strict"])?;
    assert!(!err.contains("another login folder"), "{err}");
    let args = fixture.ran("args")?;
    assert!(args.contains("--resume\nclaude-1\n"), "{args}");
    let instructions = fixture.strict().join("instructions.md");
    assert!(
        args.contains(&format!(
            "--append-system-prompt-file\n{}\n",
            instructions.display()
        )),
        "{args}"
    );
    assert!(!args.contains("workers/junior"), "{args}");

    let used: Vec<_> = fixture
        .jobs()?
        .into_iter()
        .filter(|job| job["login"].is_string())
        .filter_map(|job| job["folder"]["name"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(used.len(), 2);
    assert!(used.contains(&"junior".into()) && used.contains(&"strict".into()));

    // The agent could read both folders and write neither.
    assert_eq!(
        fixture.ran("access")?,
        format!(
            "read {}\nread {}\n",
            fixture.strict().display(),
            junior.display()
        )
    );
    assert_eq!(fs::read_to_string(instructions)?, "Be strict.\n");
    Ok(())
}

#[test]
fn a_signed_in_codex_call_uses_its_worker_login_folder_and_quota() -> Result<()> {
    if !nested_bwrap_works() {
        return Ok(());
    }
    let fixture = Fixture::new()?;
    fixture.ok(&["worker", "login", "codex"])?;
    let login = fixture.config("worker-logins/codex");
    fixture.called("codex", &["--worker=strict"])?;
    let args = fixture.ran("args")?;
    assert!(args.contains("--ignore-user-config\n"), "{args}");
    assert!(
        args.contains("-c\ndeveloper_instructions=\"Be strict.\"\n"),
        "{args}"
    );
    assert!(!args.contains("--ignore-rules"), "{args}");
    assert_eq!(fixture.ran("login")?, login.display().to_string());
    assert!(!fixture.ran("access")?.contains("changed"));
    assert!(!fixture.ran("access")?.contains("added"));

    // The only quota readings are in the worker login folder. A capped account needs a reading, so
    // the first call shows that they are found and the second that the cap applies to them.
    fs::write(fixture.config("budgets"), "codex 70 50\n")?;
    let sessions = login.join("sessions");
    fs::create_dir_all(&sessions)?;
    let read = |used: u8| -> Result<()> {
        let now = Utc::now();
        let window = |n: u8| json!({"used_percent": n, "resets_at": now + Duration::hours(3)});
        let limits = json!({"primary": window(used), "secondary": window(10)});
        fs::write(
            sessions.join("rollout-fixture.jsonl"),
            json!({"timestamp": now, "rate_limits": limits}).to_string(),
        )?;
        Ok(())
    };
    read(10)?;
    fixture.called("codex", &[])?;
    read(60)?;
    let refused = fixture.call("codex", &[])?;
    let err = String::from_utf8(refused.stderr)?;
    assert!(!refused.status.success(), "{err}");
    assert!(err.contains("cap reached"), "{err}");
    Ok(())
}

#[test]
fn a_bad_worker_folder_is_refused_before_a_job_exists() -> Result<()> {
    let fixture = Fixture::new()?;
    let outside = fixture.dir.path().join("outside");
    fs::create_dir(&outside)?;
    let workers = fixture.room.path().join("workers");
    std::os::unix::fs::symlink(&outside, workers.join("linked"))?;
    for (name, reason) in [
        ("../strict", "invalid worker folder name"),
        ("a/b", "invalid worker folder name"),
        ("", "invalid worker folder name"),
        ("nope", "unknown worker folder nope"),
        ("linked", "links to a place outside"),
    ] {
        // The worker login is not signed in, and the name is checked all the same.
        for agent in ["claude", "codex"] {
            let output = fixture.call(agent, &[&format!("--worker={name}")])?;
            let err = String::from_utf8(output.stderr)?;
            assert!(!output.status.success(), "{name:?} was accepted");
            assert!(err.contains(reason), "{name:?}: {err}");
        }
    }
    assert!(fixture.jobs()?.is_empty());
    assert!(!fixture.room.path().join("run-args").exists());
    Ok(())
}

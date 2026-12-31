use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Context, Result, ensure};
#[cfg(target_os = "linux")]
use roomia_core::vault::garden;
use roomia_core::{TestStateHome, jobs::Jobs, room::Room, vault::note::Note};
use serde_json::Value;

#[cfg(unix)]
mod terminal;

/// A fixture project with `src/lib.rs` and a room at `.roomia`.
struct Project {
    dir: tempfile::TempDir,
    head: String,
}

impl Project {
    fn new() -> Result<Self> {
        let project = Self::without_git(
            tempfile::Builder::new()
                .prefix("roomia-vault-cli-")
                .tempdir()?,
        )?;
        project.git(&["init", "--quiet", "--initial-branch=main"])?;
        project.git(&["add", "--all"])?;
        project.git(&["commit", "--quiet", "-m", "Start"])?;
        let head = project.git(&["rev-parse", "HEAD"])?;
        Ok(Self { head, ..project })
    }

    fn without_git(dir: tempfile::TempDir) -> Result<Self> {
        let project = Self {
            dir,
            head: String::new(),
        };
        let path = project.path();
        fs::create_dir_all(path.join("src"))?;
        fs::create_dir_all(path.join(".roomia"))?;
        fs::write(path.join(".gitignore"), ".roomia/\n")?;
        fs::write(path.join("src/lib.rs"), "fn alpha() {\n    let a = 1;\n}\n")?;
        fs::write(path.join(".roomia/sessions.json"), "{}")?;
        fs::write(
            path.join(".roomia/room.toml"),
            format!(
                "workspace = {:?}\n[merge]\nreview = 'none'\n",
                path.display().to_string()
            ),
        )?;
        Ok(project)
    }

    fn path(&self) -> PathBuf {
        roomia_core::platform::os::fs::canonicalize(self.dir.path())
            .expect("canonical folder")
            .join("project")
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let out = Command::new("git")
            .current_dir(self.path())
            .env(
                "GIT_CONFIG_GLOBAL",
                roomia_core::platform::os::dirs::null_device(),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()?;
        ensure!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    }

    /// Runs `roomia --room ROOM ARGS` from `cwd` inside the project, with its own home.
    fn roomia(&self, cwd: &str, args: &[&str]) -> Result<Output> {
        self.roomia_env(cwd, &[], args)
    }

    /// The `roomia --room ROOM` command of [`Project::roomia_env`], before it runs.
    fn command(&self, cwd: &str, vars: &[(&str, &str)]) -> Result<Command> {
        let path = self.path();
        let home = self.dir.path().join("home");
        fs::create_dir_all(&home)?;
        // The home folder first, then the programs the fixtures need: on Unix a folder holding
        // only git and grep, on Windows the folder of Git for Windows. Never /usr/bin: roomia
        // would run the agents installed there to list their models, tens of seconds a time.
        let system: Vec<PathBuf> = if cfg!(unix) {
            let tools = self.dir.path().join("tools");
            if !tools.exists() {
                fs::create_dir(&tools)?;
                roomia_core::link_test_program(&tools, "git", &roomia_core::test_git_program())?;
                roomia_core::link_test_program(&tools, "grep", Path::new("/usr/bin/grep"))?;
            }
            vec![tools]
        } else {
            let git = roomia_core::test_git_program();
            git.parent().map(Path::to_path_buf).into_iter().collect()
        };
        let search = std::env::join_paths(std::iter::once(home.clone()).chain(system))?;
        let mut command = Command::new(env!("CARGO_BIN_EXE_roomia"));
        command.current_dir(path.join(cwd)).env_clear();
        // Windows programs need the system folder, and a temporary folder of their own.
        #[cfg(windows)]
        command
            .envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root)))
            .env("TEMP", self.dir.path())
            .env("TMP", self.dir.path());
        command
            .envs(
                std::env::var_os("ROOMIA_CALLS_RUNNER").map(|value| ("ROOMIA_CALLS_RUNNER", value)),
            )
            .env("HOME", &home)
            .env("PATH", search)
            .env("TMPDIR", self.dir.path())
            .env("TZ", "UTC")
            .env(
                "GIT_CONFIG_GLOBAL",
                roomia_core::platform::os::dirs::null_device(),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("TEST_ROOMIA", env!("CARGO_BIN_EXE_roomia"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .envs(vars.iter().copied())
            .arg("--room")
            .arg(path.join(".roomia"));
        Ok(command)
    }

    fn roomia_env(&self, cwd: &str, vars: &[(&str, &str)], args: &[&str]) -> Result<Output> {
        Ok(self.command(cwd, vars)?.args(args).output()?)
    }

    /// [`Project::roomia_env`] with piped standard input, output and error, for a run the test
    /// steers while it goes (such as `vault explain --stop-on-stdin`).
    fn roomia_spawn(
        &self,
        cwd: &str,
        vars: &[(&str, &str)],
        args: &[&str],
    ) -> Result<std::process::Child> {
        Ok(self
            .command(cwd, vars)?
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?)
    }

    fn stdout(&self, cwd: &str, args: &[&str]) -> Result<String> {
        let out = self.roomia(cwd, args)?;
        ensure!(
            out.status.success(),
            "roomia {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?)
    }

    /// Trusts the room's workspace. `roomia trust` needs the user's own terminal, which a test
    /// does not have.
    fn trust(&self) -> Result<()> {
        let _state = TestStateHome::set(self.dir.path().join("home/state"));
        let room = Room::open(self.path().join(".roomia"))?;
        roomia_core::trust::set(&room.workspace(), true)?;
        Ok(())
    }

    fn note(&self, name: &str, kind: &str, summary: &str, paths: &str) -> Result<()> {
        fs::write(
            self.path().join(".roomia/vault/knowledge").join(name),
            format!(
                "---\ntype: {kind}\nsummary: {summary}\npaths: [{paths}]\nstatus: active\n\
                 writer: codex\nchecked: {}\n---\n",
                self.head
            ),
        )?;
        Ok(())
    }

    fn start_agent(&self, draft: &str, options: &[&str]) -> Result<Value> {
        let home = self.dir.path().join("home");
        fs::create_dir_all(home.join("vault-chair"))?;
        let config = home.join("config/roomia");
        fs::create_dir_all(&config)?;
        let path = config.join("settings.json");
        let mut settings: Value = if path.exists() {
            serde_json::from_slice(&fs::read(&path)?)?
        } else {
            serde_json::json!({})
        };
        settings["model_permissions"]["accounts"]["vault-chair"] = serde_json::json!({
            "models": {"fixture-model": "direct"}, "efforts": {"high": "direct"}
        });
        fs::write(path, settings.to_string())?;
        // Keep agents an earlier fixture wrote (the garden tests add `gardener`).
        let routing = self.path().join(".roomia/routing.toml");
        let mut text = fs::read_to_string(&routing).unwrap_or_default();
        if !text.is_empty() {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push('\n');
        }
        text.push_str(
            "[vault-chair]\nadapter = 'codex'\nconfig_dir = '~/vault-chair'\nrole = 'junior'\n\
             sandbox = 'off'\n",
        );
        fs::write(&routing, text)?;
        let fake = home.join("codex");
        fs::write(
            &fake,
            r#"#!/bin/sh
set -eu
for arg do prompt=$arg; done
# The report replaces the Draft line and the footer; the draft itself is still prepared.
if printf '%s\n' "$prompt" | grep '^Draft: ' >/dev/null; then exit 13; fi
draft="$ROOMIA_JOB_ROOM/vault/.drafts/$ROOMIA_JOB/note.md"
job="$ROOMIA_JOB_ROOM/jobs/$ROOMIA_JOB"
case "$prompt" in
    *'Reply format, one block per note'*)
        for i in $(/usr/bin/seq 1 100); do
            if [ -f "$job.wait" ]; then
                printf '%s\n' '{"type":"thread.started","thread_id":"fixture-garden"}'
                printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"Fixture garden reply"}}'
                printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":40,"output_tokens":2}}'
                exit 0
            fi
            /usr/bin/sleep 0.05
        done
        exit 1 ;;
esac
case "$prompt" in
    *no-vault*) printf '%s\n' "$prompt" | grep -F 'Reply in at most 5 lines' >/dev/null ;;
    *) printf '%s\n' "$prompt" | grep -F 'Report form: ' >/dev/null
       if printf '%s\n' "$prompt" | grep -F 'Reply in at most' >/dev/null; then exit 14; fi
       grep -Fx 'paths: auto' "$draft" >/dev/null
       grep -Fx '<!-- Only what the next agent cannot see in the code. Empty is fine. -->' "$draft" >/dev/null ;;
esac
case "$prompt" in
    *filled-draft*)
        "$TEST_ROOMIA" note new trap 'Keep alpha in its function' >/dev/null
        printf '%s\n' 'Callers depend on this function.' >> "$draft" ;;
    *audit-vault*)
        printf '%s\n' 'Dirty text with the writer field removed.' > "$ROOMIA_JOB_ROOM/vault/knowledge/audit-target.md"
        printf '%s\n' 'My unsaved text.' > "$ROOMIA_JOB_ROOM/vault/knowledge/personal.md" ;;
    *change-vault*)
        "$TEST_ROOMIA" note comment audit-target 'Check a second caller.'
        "$TEST_ROOMIA" note ok knowledge/audit-target.md
        if "$TEST_ROOMIA" note mark audit-target wrong; then exit 8; fi
        if "$TEST_ROOMIA" note status use-alpha accepted; then exit 9; fi
        if "$TEST_ROOMIA" note comment knowledge/personal.md 'Forbidden'; then exit 10; fi
        if "$TEST_ROOMIA" note comment log/day.md 'Forbidden'; then exit 11; fi
        if grep -F 'Check a second caller.' "$ROOMIA_JOB_ROOM/vault/knowledge/audit-target.md"; then exit 12; fi ;;
esac
printf 'fn alpha() {\n    let a = 2;\n}\n' > src/lib.rs
printf '%s\n' '{"type":"thread.started","thread_id":"fixture-session"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"First reply line.\nSecond reply line."}}'
"#
            .replace("$TEST_ROOMIA", env!("CARGO_BIN_EXE_roomia")),
        )?;
        roomia_core::make_test_program(&fake)?;
        self.trust()?;
        // `--shell-free` keeps the senior call senior (#247).
        let mut args = vec![
            "call",
            "vault-chair",
            draft,
            "--model",
            "fixture-model",
            "--effort",
            "high",
            "--model-reason",
            "vault fixture work",
            "--shell-free",
            "vault fixture work",
            "--read",
            ".",
        ];
        if !options.contains(&"--plan") {
            args.extend_from_slice(&[
                "--plan",
                "none",
                "--reason",
                "standalone: vault fixture work.",
            ]);
        }
        args.extend_from_slice(options);
        let stdout = self.stdout(".", &args)?;
        assert!(stdout.contains("First reply line."), "{stdout}");
        for entry in fs::read_dir(self.path().join(".roomia/jobs"))? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let job: Value = serde_json::from_slice(&fs::read(path)?)?;
                if job["task"] == draft {
                    return Ok(job);
                }
            }
        }
        anyhow::bail!("missing job record for {draft}");
    }

    fn vault(&self) -> PathBuf {
        self.path().join(".roomia/vault")
    }

    /// The job's session note (`sessions/<month>/Job <id> (<date>).md`).
    fn job_session(&self, job: &Value) -> Result<String> {
        let at = job["vault"]["logged_at"]
            .as_str()
            .context("missing vault date")?;
        let id = job["id"].as_str().context("missing job id")?;
        Ok(fs::read_to_string(self.vault().join(format!(
            "sessions/{}/Job {id} ({}).md",
            &at[..7],
            &at[..10]
        )))?)
    }

    /// Nothing of the job is in the legacy `log/` folder.
    fn assert_no_log(&self) {
        assert!(!self.vault().join("log").exists(), "log/ was written");
    }

    fn authors(&self) -> Result<Vec<String>> {
        let out = Command::new("git")
            .current_dir(self.vault())
            .args(["log", "--format=%an"])
            .output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?
            .lines()
            .map(str::to_owned)
            .collect())
    }
}

#[test]
fn vault_notes_lists_ranked_notes_with_their_flags() -> Result<()> {
    let project = Project::new()?;
    assert!(
        project
            .stdout(".", &["vault", "notes", "src/lib.rs"])?
            .contains("no vault yet")
    );
    project.stdout(".", &["vault", "init"])?;
    assert!(project.path().join(".roomia/vault/.git").is_dir());

    project.note("layout.md", "how", "The src folder layout", "src/")?;
    project.note(
        "alpha.md",
        "trap",
        "Alpha must stay 1",
        "src/lib.rs#fn alpha",
    )?;
    let listed = project.stdout(".", &["vault", "notes", "src/lib.rs"])?;
    let lines: Vec<&str> = listed.lines().skip(1).collect();
    assert_eq!(
        lines,
        [
            "- trap knowledge/alpha.md: Alpha must stay 1",
            "- how knowledge/layout.md: The src folder layout",
        ],
        "{listed}"
    );

    // A relative path is read from the current folder inside the workspace.
    fs::write(
        project.path().join("src/lib.rs"),
        "fn alpha() {\n    let a = 2;\n}\n",
    )?;
    let listed = project.stdout("src", &["vault", "notes", "lib.rs"])?;
    assert!(
        listed.contains("- trap knowledge/alpha.md: Alpha must stay 1 [maybe outdated]\n"),
        "{listed}"
    );
    assert!(
        listed.contains("- how knowledge/layout.md: The src folder layout\n"),
        "{listed}"
    );

    assert_eq!(
        project.stdout("src", &["vault", "notes", "../app"])?,
        "No active notes for app.\n"
    );
    let outside = project.roomia(".", &["vault", "notes", "/etc"])?;
    assert!(!outside.status.success());
    assert!(String::from_utf8_lossy(&outside.stderr).contains("outside the workspace"));
    Ok(())
}

#[test]
fn a_claim_added_by_hand_needs_a_look_after_its_line_is_edited() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["vault", "init", "--no-instructions"])?;
    assert_eq!(
        project.stdout(".", &["vault", "claim", "list"])?,
        "No claims.\n"
    );

    let add = [
        "vault",
        "claim",
        "add",
        "Alpha starts at 1",
        "--lines",
        "lib.rs:2",
    ];
    let refused = project.roomia_env("src", &[("ROOMIA_JOB", "abcde")], &add)?;
    assert!(!refused.status.success());

    let id = project.stdout("src", &add)?.trim().to_owned();
    let listed = project.stdout(".", &["vault", "claim", "list"])?;
    assert!(
        listed.starts_with(&format!("{id}: Alpha starts at 1 (src/lib.rs:2; user, ")),
        "{listed}"
    );
    assert_eq!(
        project.stdout(".", &["vault", "claim", "check"])?,
        format!("current  {id}: Alpha starts at 1\n  current: src/lib.rs:2\n")
    );
    assert_eq!(
        project.stdout("src", &["vault", "claim", "at", "lib.rs:2"])?,
        format!("current  {id}: Alpha starts at 1\n  current: src/lib.rs:2\n")
    );
    assert_eq!(
        project.stdout(".", &["vault", "claim", "at", "src/lib.rs:1"])?,
        "No claim quotes src/lib.rs:1.\n"
    );

    fs::write(
        project.path().join("src/lib.rs"),
        "fn alpha() {\n    let a = 2;\n}\n",
    )?;
    let checked = project.stdout(".", &["vault", "claim", "check", &id])?;
    assert!(
        checked.starts_with(&format!("needs a look  {id}: Alpha starts at 1\n")),
        "{checked}"
    );
    assert!(checked.contains("let a = 1;"), "{checked}");

    let unknown = project.roomia(".", &["vault", "claim", "check", "nothing"])?;
    assert!(!unknown.status.success());
    Ok(())
}

#[test]
fn a_filled_job_draft_is_filed_at_landing_in_one_account_commit() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["init"])?;
    project.stdout(".", &["plan", "propose", "Update alpha", "src/lib.rs"])?;
    let room = Room::open(project.path().join(".roomia"))?;
    let plans = roomia_core::view::saved_plans(&room)?;
    assert_eq!(plans.len(), 1);
    let plan = &plans[0].id;
    let reference = format!("{plan}:1");
    let job = project.start_agent("filled-draft", &["--plan", &reference])?;
    assert_eq!(job["plan_id"], plan.as_str());
    assert_eq!(job["plan_task"], 1);
    let job_note = Note::parse(&project.job_session(&job)?);
    assert_eq!(
        job_note
            .frontmatter
            .as_ref()
            .and_then(|front| front.text("plan")),
        Some(plan.as_str())
    );
    assert_eq!(job["status"], "done");
    let id = job["id"].as_str().context("missing job id")?;
    let account = job["account"].as_str().context("missing account")?;
    let landed = project.git(&["rev-parse", "HEAD"])?;
    assert_ne!(landed, project.head);
    let note = Note::parse(&fs::read_to_string(
        project
            .vault()
            .join("knowledge/keep-alpha-in-its-function.md"),
    )?);
    assert_eq!(note.job(), Some(id));
    assert_eq!(note.writer(), Some(account));
    assert_eq!(note.checked(), Some(landed.as_str()));
    assert_eq!(
        note.created(),
        job["vault"]["logged_at"].as_str().map(|at| &at[..10])
    );
    assert_eq!(note.status(), Some("active"));
    assert_eq!(note.paths(), ["src/lib.rs#fn alpha() {"]);
    assert!(note.body.contains("Callers depend on this function."));
    assert!(!project.vault().join(".drafts").join(id).exists());
    assert!(
        project
            .job_session(&job)?
            .contains("Notes: [[knowledge/keep-alpha-in-its-function]]")
    );
    assert_eq!(project.authors()?, [account, "roomia", "roomia"]);
    project.assert_no_log();
    Ok(())
}

#[test]
fn an_empty_draft_is_deleted_and_only_the_job_facts_are_committed() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["init"])?;
    let job = project.start_agent("empty-draft", &[])?;
    let id = job["id"].as_str().context("missing job id")?;
    assert!(!project.vault().join(".drafts").join(id).exists());
    assert_eq!(fs::read_dir(project.vault().join("knowledge"))?.count(), 0);
    assert!(!project.job_session(&job)?.contains("Notes:"));
    assert_eq!(project.authors()?, ["roomia", "roomia"]);
    Ok(())
}

#[test]
fn the_session_note_and_the_day_page_record_the_landed_job() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["init"])?;
    let job = project.start_agent("empty-draft", &[])?;
    let id = job["id"].as_str().context("missing job id")?;
    let at = job["vault"]["logged_at"]
        .as_str()
        .context("missing vault date")?;
    let entry = Note::parse(&project.job_session(&job)?);
    assert_eq!(entry.note_type(), Some("session"));
    assert_eq!(entry.writer(), Some("roomia"));
    assert_eq!(entry.field("job"), Some(id));
    assert_eq!(entry.field("agent"), Some("vault-chair"));
    assert_eq!(entry.field("model"), Some("fixture-model"));
    assert_eq!(entry.field("role"), Some("junior"));
    assert_eq!(entry.field("effort"), Some("high"));
    assert_eq!(entry.field("outcome"), Some("merged"));
    assert!(
        entry
            .field("seconds")
            .context("missing seconds")?
            .parse::<u64>()
            .is_ok()
    );
    assert_eq!(entry.field("merge_commit"), job["merge"]["to"].as_str());
    assert!(
        entry.body.contains("- Changed: src/lib.rs"),
        "{}",
        entry.body
    );
    let title = format!("Job {id} ({})", &at[..10]);
    let day = fs::read_to_string(project.vault().join(format!("bulletin/{}.md", &at[..10])))?;
    assert!(day.contains(&format!("[[{title}]]")), "{day}");
    let account = job["account"].as_str().context("missing account")?;
    let agent = fs::read_to_string(project.vault().join(format!("agents/{account}.md")))?;
    assert!(agent.contains(&format!("[[{title}]]")), "{agent}");
    project.assert_no_log();
    Ok(())
}

#[test]
fn a_room_without_a_vault_leaves_note_writes_and_jobs_alone() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["init"])?;
    fs::remove_dir_all(project.vault())?;
    assert_eq!(
        project.stdout(".", &["note", "new", "how", "No vault yet"])?,
        ""
    );
    for args in [
        vec!["note", "comment", "missing", "No vault"],
        vec!["note", "ok", "missing"],
        vec!["note", "mark", "missing", "wrong"],
        vec!["note", "status", "missing", "accepted"],
    ] {
        assert_eq!(project.stdout(".", &args)?, "");
    }
    let job = project.start_agent("no-vault", &[])?;
    assert_eq!(job["status"], "done");
    assert!(!project.vault().exists());
    Ok(())
}

#[test]
fn agents_cannot_edit_or_delete_the_persons_notes() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["init"])?;
    let note = project.vault().join("user/mine.md");
    fs::create_dir_all(project.vault().join("user"))?;
    fs::write(&note, "My text.\n")?;
    fs::write(project.path().join("new.md"), "Theirs.\n")?;
    for vars in [
        [("ROOMIA_JOB", "abcde")],
        [("ROOMIA_ROLE", "junior")],
        [("ROOMIA_LEADER", "chair")],
    ] {
        for args in [
            &["note", "edit", "mine", "--file", "new.md"][..],
            &["note", "delete", "mine"][..],
        ] {
            let out = project.roomia_env(".", &vars, args)?;
            assert!(!out.status.success(), "{vars:?} {args:?}");
            assert!(String::from_utf8_lossy(&out.stderr).contains("only the user"));
        }
    }
    assert_eq!(fs::read_to_string(note)?, "My text.\n");
    Ok(())
}

#[cfg(unix)]
#[test]
fn the_user_edits_and_deletes_their_notes_from_a_terminal() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["init"])?;
    let note = project.vault().join("user/mine.md");
    fs::create_dir_all(project.vault().join("user"))?;
    fs::write(&note, "My text.\n")?;
    fs::write(project.path().join("new.md"), "From a file.\n")?;
    let run = |args: &[&str]| -> Result<Output> {
        let mut command = project.command(".", &[])?;
        terminal::terminal_output(command.args(args))
    };

    let out = run(&["note", "edit", "mine", "--file", "new.md"])?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read_to_string(&note)?, "From a file.\n");

    let mut piped = Command::new("/bin/sh");
    let command = project.command(".", &[])?;
    piped
        .current_dir(project.path())
        .args(["-c", r#"printf 'From a pipe.\n' | "$0" "$@""#])
        .arg(command.get_program())
        .args(command.get_args())
        .args(["note", "edit", "user/mine.md"])
        .envs(
            command
                .get_envs()
                .filter_map(|(key, value)| Some((key, value?))),
        );
    let out = terminal::terminal_output(&mut piped)?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read_to_string(&note)?, "From a pipe.\n");

    project.stdout(".", &["note", "new", "decision", "Use alpha"])?;
    assert!(!run(&["note", "delete", "use-alpha"])?.status.success());
    assert!(project.vault().join("decisions/use-alpha.md").exists());

    let out = run(&["note", "delete", "mine"])?;
    assert!(out.status.success(), "{out:?}");
    assert!(!note.exists());
    assert!(project.vault().join(".trash/mine.md").exists());
    Ok(())
}

#[test]
fn vault_path_and_open() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["init"])?;
    let printed = project.stdout(".", &["vault", "path"])?;
    assert!(Path::new(printed.trim()).ends_with(".roomia/vault"));
    // The fixture home has no Obsidian config, so nothing is opened.
    let out = project.roomia(".", &["vault", "open"])?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Open folder as vault"));
    Ok(())
}

#[test]
fn a_leader_can_file_a_note_directly() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["init"])?;
    project.stdout(
        "src",
        &[
            "note",
            "new",
            "decision",
            "Use alpha",
            "--paths",
            "lib.rs#fn alpha",
        ],
    )?;
    let note = Note::parse(&fs::read_to_string(
        project.vault().join("decisions/use-alpha.md"),
    )?);
    assert_eq!(note.checked(), Some(project.head.as_str()));
    assert_eq!(note.paths(), ["src/lib.rs#fn alpha"]);
    assert_eq!(note.writer(), Some("leader"));
    assert_eq!(note.job(), None);
    assert_eq!(project.authors()?, ["leader", "roomia"]);
    Ok(())
}

#[test]
fn a_job_in_the_shared_checkout_files_its_draft_when_it_ends() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["init"])?;
    let job = project.start_agent("filled-draft", &["--worktree=false"])?;
    assert_eq!(job["status"], "done");
    assert!(job["merge"].is_null());
    let note = Note::parse(&fs::read_to_string(
        project
            .vault()
            .join("knowledge/keep-alpha-in-its-function.md"),
    )?);
    assert_eq!(note.checked(), Some(project.head.as_str()));
    assert_eq!(note.paths(), ["src/lib.rs#fn alpha() {"]);
    assert!(
        project
            .job_session(&job)?
            .contains("Notes: [[knowledge/keep-alpha-in-its-function]]")
    );
    Ok(())
}

#[test]
fn a_blocked_draft_waits_and_uses_the_base_commit_on_dismissal() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["init"])?;
    fs::write(
        project.path().join("src/lib.rs"),
        "leader's unsaved changes\n",
    )?;
    let job = project.start_agent("filled-draft", &[])?;
    assert_eq!(job["status"], "blocked");
    let id = job["id"].as_str().context("missing job id")?;
    let draft = project.vault().join(".drafts").join(id).join("note.md");
    // Dismissal abandons a job that never lands: the draft is filed marked `not-landed`.
    let filed = project
        .vault()
        .join("knowledge/not-landed-keep-alpha-in-its.md");
    assert!(draft.is_file());
    assert!(!filed.exists());
    assert!(project.job_session(&job)?.contains("outcome: blocked"));

    let _state = TestStateHome::set(project.dir.path().join("home/state"));
    let room = Room::open(project.path().join(".roomia"))?;
    let jobs = Jobs::new(&room);
    jobs.dismiss(&format!("id {id}"))?;
    assert!(!draft.exists());
    let note = Note::parse(&fs::read_to_string(&filed)?);
    assert_eq!(
        note.summary(),
        Some("Not landed: Keep alpha in its function")
    );
    assert!(note.list("tags").contains(&"not-landed"));
    assert_eq!(note.checked(), Some(project.head.as_str()));
    assert!(
        project
            .job_session(&job)?
            .contains("Notes: [[knowledge/not-landed-keep-alpha-in-its]]")
    );
    // Dismissing records the job again when the local zone differs from the UTC the call ran
    // in, so the history has three or four commits; the filed notes are always the newest.
    let authors = project.authors()?;
    assert!(
        authors.len() >= 3
            && authors[0] == "vault-chair"
            && authors[1..].iter().all(|author| author == "roomia"),
        "{authors:?}"
    );
    jobs.dismiss(&format!("id {id}"))?;
    assert_eq!(project.authors()?, authors);
    Ok(())
}

#[test]
fn rule_cap_pointers_miss_metric_and_stats() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["init"])?;
    for n in 1..=3 {
        project.stdout(
            ".",
            &[
                "note",
                "new",
                "rule",
                &format!("Standing rule {n}"),
                "--scope",
                "room",
            ],
        )?;
    }
    let fourth = project.roomia(
        ".",
        &["note", "new", "rule", "Standing rule 4", "--scope", "room"],
    )?;
    assert!(!fourth.status.success());
    let stderr = String::from_utf8_lossy(&fourth.stderr);
    assert!(stderr.contains("3 standing rules"), "{stderr}");

    // Anchor a trap to src/lib.rs, then run a job whose task does NOT name src/lib.rs.
    project.stdout(
        ".",
        &[
            "note",
            "new",
            "trap",
            "Keep alpha pure",
            "--paths",
            "src/lib.rs",
        ],
    )?;
    // start_agent modifies src/lib.rs, so lib-trap.md is a miss for this job!
    let _job = project.start_agent("unrelated-task", &["--worktree=false"])?;

    let metrics = fs::read_to_string(project.path().join(".roomia/vault-metrics.jsonl"))?;
    let line = metrics.lines().next().context("missing metric line")?;
    let record: Value = serde_json::from_str(line)?;
    assert_eq!(record["lines"], 3);
    assert_eq!(record["misses"], 1);
    assert_eq!(record["draft_filled"], false);

    let stats = project.stdout(".", &["vault", "stats"])?;
    assert!(stats.contains("Vault metrics (1 jobs):"), "{stats}");
    assert!(stats.contains("Misses: 1 across 1/1 jobs"), "{stats}");
    assert!(stats.contains("misses above 10%"), "{stats}");
    Ok(())
}

#[test]
fn an_in_place_job_edit_is_quarantined_and_a_user_note_is_left_alone() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["init"])?;
    project.stdout(".", &["note", "new", "trap", "Audit target"])?;
    let target = project.vault().join("knowledge/audit-target.md");
    let before = fs::read_to_string(&target)?;
    let job = project.start_agent("audit-vault", &[])?;
    assert_eq!(job["status"], "done");
    assert_eq!(fs::read_to_string(target)?, before);
    assert_eq!(
        fs::read_to_string(project.vault().join("knowledge/personal.md"))?,
        "My unsaved text.\n"
    );
    let room = project.path().join(".roomia");
    assert_eq!(
        fs::read_to_string(room.join("vault-quarantine/audit-target.md"))?,
        "Dirty text with the writer field removed.\n"
    );
    let metrics = fs::read_to_string(room.join("vault-metrics.jsonl"))?;
    let first = metrics.lines().next().context("missing audit event")?;
    let event: Value = serde_json::from_str(first)?;
    assert_eq!(event["event"], "vault_edit_quarantined");
    assert_eq!(event["path"], "knowledge/audit-target.md");
    assert_eq!(event["running_jobs"], serde_json::json!([job["id"]]));
    assert!(
        project
            .stdout(".", &["vault", "stats"])?
            .contains("Vault metrics (1 jobs):")
    );
    Ok(())
}

#[test]
fn a_cli_save_copies_idle_edits_without_rewriting_the_original_prose() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["init"])?;
    project.stdout(".", &["note", "new", "trap", "Audit target"])?;
    let target = project.vault().join("knowledge/audit-target.md");
    let before = fs::read_to_string(&target)?;
    fs::write(&target, format!("{before}Notes I typed outside Roomia.\n"))?;
    project.stdout(".", &["note", "comment", "audit-target", "Review soon."])?;
    let current = fs::read_to_string(&target)?;
    assert!(current.starts_with(&before));
    assert!(current.contains("## Comments\n"));
    assert!(current.contains("user: Review soon."));
    assert!(!current.contains("Notes I typed"));
    let copy = Note::parse(&fs::read_to_string(
        project.vault().join("user/audit-target-copy.md"),
    )?);
    assert!(copy.belongs_to_user());
    assert_eq!(copy.field("copied_from"), Some("knowledge/audit-target.md"));
    assert_eq!(copy.body, "Notes I typed outside Roomia.\n");

    project.stdout(
        ".",
        &[
            "note",
            "mark",
            "audit-target",
            "wrong",
            "--reason",
            "The API changed.",
        ],
    )?;
    let marked = Note::parse(&fs::read_to_string(&target)?);
    assert_eq!(marked.status(), Some("wrong"));
    assert_eq!(marked.checked(), Some(project.head.as_str()));
    assert!(marked.body.contains("user: marked wrong: The API changed."));
    assert_eq!(marked.body.matches("## Comments").count(), 1);
    assert_eq!(
        project.authors()?,
        ["user", "user", "user", "leader", "roomia"]
    );
    assert!(!project.path().join(".roomia/vault-quarantine").exists());
    Ok(())
}

#[test]
fn a_job_can_comment_and_confirm_at_landing() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["init"])?;
    project.stdout(".", &["note", "new", "trap", "Audit target"])?;
    project.stdout(".", &["note", "new", "decision", "Use alpha"])?;
    fs::write(project.vault().join("knowledge/personal.md"), "Personal.\n")?;
    let job = project.start_agent("change-vault", &[])?;
    assert_eq!(job["status"], "done");
    let id = job["id"].as_str().context("missing id")?;
    let writer = job["account"].as_str().context("missing account")?;
    let note = Note::parse(&fs::read_to_string(
        project.vault().join("knowledge/audit-target.md"),
    )?);
    assert_eq!(note.writer(), Some("leader"));
    assert_eq!(note.status(), Some("active"));
    assert_eq!(note.checked(), job["merge"]["to"].as_str());
    // The linker may turn "(job ID)" into a wikilink to the session note, so the assertions
    // check the parts around it.
    let named = |text: &str| {
        note.body.contains(&format!("{writer} {text}"))
            || note.body.contains(&format!("[[{writer}]] {text}"))
    };
    assert!(named("("), "{}", note.body);
    assert!(note.body.contains("Check a second caller."));
    assert!(
        note.body.contains(&format!("confirmed by {writer} in "))
            || note
                .body
                .contains(&format!("confirmed by [[{writer}]] in ")),
        "{}",
        note.body
    );
    let decision = Note::parse(&fs::read_to_string(
        project.vault().join("decisions/use-alpha.md"),
    )?);
    assert_eq!(decision.status(), Some("proposed"));
    assert!(!project.vault().join(".drafts").join(id).exists());
    Ok(())
}

#[test]
fn vault_inventory_dumps_commands_and_tools() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["vault", "init"])?;
    project.stdout(".", &["vault", "inventory"])?;
    let other: Value = serde_json::from_slice(&fs::read(
        project.path().join(".roomia/vault-inventory.json"),
    )?)?;
    assert_eq!(other["commands"].as_array().map(Vec::len), Some(0));
    fs::create_dir_all(project.path().join("crates/roomia-cli"))?;
    fs::write(project.path().join("crates/roomia-cli/Cargo.toml"), "")?;
    let said = project.stdout(".", &["vault", "inventory"])?;
    assert!(said.contains("vault-inventory.json"), "{said}");
    let dump: Value = serde_json::from_slice(&fs::read(
        project.path().join(".roomia/vault-inventory.json"),
    )?)?;
    let commands = dump["commands"].as_array().context("commands")?;
    let lint = commands
        .iter()
        .find(|c| c["name"] == "roomia vault lint")
        .context("vault lint")?;
    assert_eq!(lint["surface"], "cli");
    assert!(
        lint["about"]
            .as_str()
            .unwrap_or_default()
            .contains("broken links")
    );
    assert!(
        lint["options"]
            .as_array()
            .is_some_and(|o| o.iter().any(|o| o["name"] == "--strict"))
    );
    let call = commands
        .iter()
        .find(|c| c["name"] == "call_agent")
        .context("call_agent")?;
    assert_eq!(call["surface"], "mcp");
    assert!(call["schema"]["properties"]["task"].is_object());
    assert!(
        dump["files"]
            .as_array()
            .is_some_and(|f| f.iter().any(|f| f["path"] == "src/lib.rs"))
    );
    Ok(())
}

#[test]
fn vault_link_dry_runs_then_applies_with_a_link_commit() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["vault", "init"])?;
    project.stdout(".", &["note", "new", "trap", "Merge queue helper"])?;
    fs::write(
        project.vault().join("knowledge/mentions.md"),
        "---\ntype: how\nsummary: Mentions\nwriter: codex\nstatus: active\nchecked: \
         0000000000000000000000000000000000000000\n---\nSee merge-queue-helper for details.\n",
    )?;

    let dry = project.stdout(".", &["vault", "link"])?;
    assert!(dry.contains("knowledge/mentions.md"), "{dry}");
    assert!(!fs::read_to_string(project.vault().join("knowledge/mentions.md"))?.contains("[["));

    let applied = project.stdout(".", &["vault", "link", "--apply"])?;
    assert!(applied.contains("Linked"), "{applied}");
    let linked = fs::read_to_string(project.vault().join("knowledge/mentions.md"))?;
    assert!(linked.contains("[[merge-queue-helper]]"), "{linked}");
    let head = project.git(&["-C", ".roomia/vault", "log", "-1", "--format=%B"])?;
    assert!(head.contains("Roomia-Kind: link"), "{head}");

    let again = project.stdout(".", &["vault", "link"])?;
    assert!(again.contains("Nothing to link"), "{again}");
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn vault_garden_dispatches_in_background_and_waits_by_id() -> Result<()> {
    // Keep the fake executable outside the temp directories masked by the sandbox.
    let project = Project::without_git(roomia_core::test_fixture_dir(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        Some(Path::new(env!("CARGO_TARGET_TMPDIR"))),
    )?)?;
    // Scaffold files this size as stubs so the garden picks one up.
    fs::write(
        project.path().join("src/lib.rs"),
        "// Fixture source.\n".repeat(roomia_core::scaffold::BRIEF_MAX_LINES),
    )?;
    project.git(&["init", "--quiet"])?;
    project.git(&["add", "src/lib.rs"])?;
    let room = project.path().join(".roomia");
    let _state = TestStateHome::set(project.dir.path().join("home/state"));
    Room::init(&room)?;
    project.trust()?;
    project.stdout(".", &["vault", "init"])?;
    project.stdout(".", &["vault", "inventory"])?;
    project.stdout(".", &["vault", "scaffold", "--apply"])?;
    fs::write(
        room.join("room.toml"),
        format!(
            "workspace = {:?}\n[calls]\nhard_timeout = '10s'\n[vault]\ngarden_daily_tokens = 300000\n",
            project.path().display().to_string()
        ),
    )?;
    fs::write(
        room.join("routing.toml"),
        "[gardener]\nadapter = 'codex'\nconfig_dir = '~/gardener'\nrole = 'intern'\n\
         routes = ['vault']\n",
    )?;
    let home = project.dir.path().join("home");
    fs::create_dir_all(home.join("gardener"))?;
    let fake = home.join("codex");
    fs::write(
        &fake,
        r#"#!/bin/sh
set -eu
job="$ROOMIA_JOB_ROOM/jobs/$ROOMIA_JOB"
/usr/bin/grep -q '"background": true' "$job.json"
/usr/bin/grep -q '"chair": [1-9]' "$job.json"
# Send a reply only once the caller has started waiting for this job ID.
for i in $(/usr/bin/seq 1 100); do
    if [ -f "$job.wait" ]; then
        printf '%s\n' '{"type":"thread.started","thread_id":"fixture-garden"}'
        printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"Fixture garden reply"}}'
        printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":40,"output_tokens":2}}'
        exit 0
    fi
    /usr/bin/sleep 0.05
done
exit 1
"#,
    )?;
    roomia_core::make_test_program(&fake)?;

    // Do not let the fixture fall back to an installed agent.
    roomia_core::link_test_program(&home, "git", &roomia_core::test_git_program())?;
    let output = project.roomia_env(
        ".",
        &[("PATH", home.to_str().context("fixture path is not UTF-8")?)],
        &["vault", "garden", "--apply", "--only", "src/lib.rs"],
    )?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    let runs = garden::runs(&room);
    assert_eq!(runs.len(), 1, "{stdout}");
    let run = &runs[0];
    assert!(run.error.is_none(), "{run:?}");
    assert_eq!(run.account, "gardener");
    assert_eq!(run.tokens, 42);
    let id = run.job.as_deref().context("missing garden job ID")?;
    let reply = fs::read_to_string(room.join("jobs").join(format!("{id}.md")))?;
    assert_eq!(reply.trim(), "Fixture garden reply");
    Ok(())
}

/// The fixture of `vault_garden_dispatches_in_background_and_waits_by_id`: a scaffolded vault,
/// one `gardener` agent on the fake `codex`, the room.toml `room_toml` gives and the fake
/// script `fake` at `home/codex`. `settings` goes to `settings.json` when given. Two stubbed
/// files in different folders give the garden at least two batches.
#[cfg(target_os = "linux")]
fn garden_fixture(
    project: &Project,
    room_toml: &str,
    settings: Option<&str>,
    fake: &str,
) -> Result<()> {
    garden_auto_fixture(
        project,
        room_toml,
        settings,
        fake,
        &["src/lib.rs", "tests/basic.rs"],
    )
}

/// `garden_fixture` with the given workspace files instead of its two: each gets
/// [`roomia_core::scaffold::BRIEF_MAX_LINES`] comment lines so its note is a `stub`.
#[cfg(target_os = "linux")]
fn garden_auto_fixture(
    project: &Project,
    room_toml: &str,
    settings: Option<&str>,
    fake: &str,
    files: &[&str],
) -> Result<()> {
    for file in files {
        let path = project.path().join(file);
        fs::create_dir_all(path.parent().context("fixture file has no folder")?)?;
        fs::write(
            &path,
            "// Fixture source.\n".repeat(roomia_core::scaffold::BRIEF_MAX_LINES),
        )?;
    }
    project.git(&["init", "--quiet"])?;
    project.git(&["add", "--all"])?;
    let room = project.path().join(".roomia");
    let _state = TestStateHome::set(project.dir.path().join("home/state"));
    Room::init(&room)?;
    project.trust()?;
    project.stdout(".", &["vault", "init"])?;
    project.stdout(".", &["vault", "inventory"])?;
    project.stdout(".", &["vault", "scaffold", "--apply"])?;
    fs::write(room.join("room.toml"), room_toml)?;
    fs::write(
        room.join("routing.toml"),
        "[gardener]\nadapter = 'codex'\nconfig_dir = '~/gardener'\nrole = 'intern'\n\
         routes = ['vault']\n",
    )?;
    let home = project.dir.path().join("home");
    fs::create_dir_all(home.join("gardener"))?;
    let fake_bin = home.join("codex");
    fs::write(&fake_bin, fake)?;
    roomia_core::make_test_program(&fake_bin)?;
    if let Some(settings) = settings {
        let config = home.join("config/roomia");
        fs::create_dir_all(&config)?;
        fs::write(config.join("settings.json"), settings)?;
    }
    // Do not let the fixture fall back to an installed agent.
    roomia_core::link_test_program(&home, "git", &roomia_core::test_git_program())?;
    Ok(())
}

/// The fake `codex` of the garden fixture that sleeps before it answers, so calls that run
/// side by side overlap in their job records' `started`/`finished` spans.
#[cfg(target_os = "linux")]
const GARDEN_FAKE_SLOW: &str = r#"#!/bin/sh
set -eu
job="$ROOMIA_JOB_ROOM/jobs/$ROOMIA_JOB"
/usr/bin/sleep 0.2
for i in $(/usr/bin/seq 1 100); do
    if [ -f "$job.wait" ]; then
        printf '%s\n' '{"type":"thread.started","thread_id":"fixture-garden"}'
        printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"Fixture garden reply"}}'
        printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":40,"output_tokens":2}}'
        exit 0
    fi
    /usr/bin/sleep 0.05
done
exit 1
"#;

/// The (started, finished) span of each garden job, read from the job records. `started` is
/// set when the job takes its chair, so the span is the call itself, not its wait in the queue.
#[cfg(target_os = "linux")]
fn garden_spans(
    room: &Path,
) -> Result<Vec<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>> {
    let mut spans = Vec::new();
    for run in garden::runs(room) {
        let Some(id) = run.job.as_deref() else {
            continue;
        };
        let record: Value =
            serde_json::from_slice(&fs::read(room.join("jobs").join(format!("{id}.json")))?)?;
        let start = chrono::DateTime::parse_from_rfc3339(
            record["started"].as_str().context("job has no started")?,
        )?;
        let end = chrono::DateTime::parse_from_rfc3339(
            record["finished"].as_str().context("job has no finished")?,
        )?;
        spans.push((
            start.with_timezone(&chrono::Utc),
            end.with_timezone(&chrono::Utc),
        ));
    }
    Ok(spans)
}

/// The most garden job spans covering one instant.
#[cfg(target_os = "linux")]
fn peak_overlap(spans: &[(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)]) -> usize {
    // The count only rises when a span starts, so looking at each start finds the peak. A
    // hand-over between two batches may overlap by a few milliseconds.
    let slack = chrono::Duration::milliseconds(100);
    spans
        .iter()
        .map(|(instant, _)| {
            spans
                .iter()
                .filter(|(start, end)| start <= instant && *instant + slack < *end)
                .count()
        })
        .max()
        .unwrap_or(0)
}

#[test]
#[cfg(target_os = "linux")]
fn vault_garden_runs_as_many_batches_at_once_as_allowed() -> Result<()> {
    // The extra room.toml lines, the settings, the most batches side by side, and whether the
    // batches must run in the order of the plan.
    for (room_lines, settings, peak, in_plan_order) in [
        // Two chairs are free.
        ("", Some(r#"{"garden": {"max_parallel": 2}}"#), 2, false),
        // One chair is free.
        ("[room]\nchairs = 1\n", None, 1, false),
        // `max_parallel` 1 restores the sequential order.
        ("", Some(r#"{"garden": {"max_parallel": 1}}"#), 1, true),
    ] {
        let case = format!("{room_lines:?} {settings:?}");
        let project = Project::without_git(roomia_core::test_fixture_dir(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            Some(Path::new(env!("CARGO_TARGET_TMPDIR"))),
        )?)?;
        let room = project.path().join(".roomia");
        garden_fixture(
            &project,
            &format!(
                "workspace = {:?}\n{room_lines}[calls]\nhard_timeout = '10s'\n[vault]\ngarden_daily_tokens = 300000\n",
                project.path().display().to_string()
            ),
            settings,
            GARDEN_FAKE_SLOW,
        )?;
        let mut ids: Vec<String> = Vec::new();
        if in_plan_order {
            let plan = project.stdout(".", &["vault", "garden"])?;
            ids = plan
                .lines()
                .filter_map(|line| line.strip_prefix("- "))
                .filter_map(|line| line.split_once(": ").map(|(id, _)| id.to_owned()))
                .collect();
            assert!(ids.len() > 1, "{plan}");
        }
        let output = project.roomia_env(
            ".",
            &[(
                "PATH",
                project
                    .dir
                    .path()
                    .join("home")
                    .to_str()
                    .context("fixture path is not UTF-8")?,
            )],
            &["vault", "garden", "--apply"],
        )?;
        assert!(
            output.status.success(),
            "{case}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let ran: Vec<String> = garden::runs(&room)
            .iter()
            .map(|run| run.batch.clone())
            .collect();
        assert!(ran.len() > 1, "{case}");
        if in_plan_order {
            assert_eq!(ran, ids, "{case}");
        }
        let spans = garden_spans(&room)?;
        assert!(spans.len() > 1, "{case}");
        assert_eq!(peak_overlap(&spans), peak, "{case}");
    }
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn vault_garden_takes_a_model_only_with_a_gardener() -> Result<()> {
    let project = Project::without_git(roomia_core::test_fixture_dir(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        Some(Path::new(env!("CARGO_TARGET_TMPDIR"))),
    )?)?;
    let room = project.path().join(".roomia");
    garden_fixture(
        &project,
        &format!(
            "workspace = {:?}\n[vault]\ngarden_daily_tokens = 300000\n",
            project.path().display().to_string()
        ),
        None,
        GARDEN_FAKE_SLOW,
    )?;
    let home = project.dir.path().join("home");
    let path = [("PATH", home.to_str().context("fixture path is not UTF-8")?)];
    for (args, refusal) in [
        (
            &["vault", "garden", "--apply", "--model", "some-model"][..],
            "--agent",
        ),
        (
            &["vault", "garden", "--apply", "--agent", "nobody"][..],
            "does not list routes",
        ),
    ] {
        let output = project.roomia_env(".", &path, args)?;
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?}");
        assert!(errors.contains(refusal), "{errors}");
    }
    assert!(garden::runs(&room).is_empty());
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn vault_garden_category_limits_what_is_listed_and_sent() -> Result<()> {
    let project = Project::without_git(roomia_core::test_fixture_dir(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        Some(Path::new(env!("CARGO_TARGET_TMPDIR"))),
    )?)?;
    let room = project.path().join(".roomia");
    garden_fixture(
        &project,
        &format!(
            "workspace = {:?}\n[vault]\ngarden_daily_tokens = 300000\n",
            project.path().display().to_string()
        ),
        None,
        GARDEN_FAKE_SLOW,
    )?;
    // Every note of the fixture is a stub.
    let all = project.stdout(".", &["vault", "garden"])?;
    for chosen in ["empty", "empty,stale"] {
        let listed = project.stdout(".", &["vault", "garden", "--category", chosen])?;
        assert_eq!(listed, all, "{chosen}");
    }
    let stale = project.stdout(".", &["vault", "garden", "--category", "stale"])?;
    assert!(stale.starts_with("Garden: 0 batches, 0 notes;"), "{stale}");
    project.stdout(".", &["vault", "garden", "--apply", "--category", "stale"])?;
    assert!(garden::runs(&room).is_empty());
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn vault_garden_a_failing_batch_does_not_stop_its_neighbour() -> Result<()> {
    let project = Project::without_git(roomia_core::test_fixture_dir(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        Some(Path::new(env!("CARGO_TARGET_TMPDIR"))),
    )?)?;
    let room = project.path().join(".roomia");
    garden_fixture(
        &project,
        &format!(
            "workspace = {:?}\n[calls]\nhard_timeout = '10s'\n[vault]\ngarden_daily_tokens = 300000\n",
            project.path().display().to_string()
        ),
        None,
        r#"#!/bin/sh
set -eu
for arg do prompt=$arg; done
case "$prompt" in
    *ZZFAILMARKER*) exit 1 ;;
esac
job="$ROOMIA_JOB_ROOM/jobs/$ROOMIA_JOB"
for i in $(/usr/bin/seq 1 100); do
    if [ -f "$job.wait" ]; then
        printf '%s\n' '{"type":"thread.started","thread_id":"fixture-garden"}'
        printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"Fixture garden reply"}}'
        printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":40,"output_tokens":2}}'
        exit 0
    fi
    /usr/bin/sleep 0.05
done
exit 1
"#,
    )?;
    // The marker sits in the source the failing batch's packet quotes.
    fs::write(
        project.path().join("src/lib.rs"),
        format!(
            "// ZZFAILMARKER fixture source.\n{}",
            "// Fixture source.\n".repeat(roomia_core::scaffold::BRIEF_MAX_LINES)
        ),
    )?;
    project.git(&["add", "src/lib.rs"])?;
    project.git(&["commit", "--quiet", "-m", "Mark the failing batch"])?;
    let output = project.roomia_env(
        ".",
        &[(
            "PATH",
            project
                .dir
                .path()
                .join("home")
                .to_str()
                .context("fixture path is not UTF-8")?,
        )],
        &["vault", "garden", "--apply"],
    )?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The batch quoting the marker failed; every other batch's job finished. A call that
    // fails leaves the run without a job id, so a missing id counts as the failure too.
    let runs = garden::runs(&room);
    assert!(runs.len() > 1);
    let mut failed = Vec::new();
    for run in &runs {
        let bad = run.error.is_some()
            || match run.job.as_deref() {
                Some(id) => {
                    let record: Value = serde_json::from_slice(&fs::read(
                        room.join("jobs").join(format!("{id}.json")),
                    )?)?;
                    record["status"] == "failed"
                }
                None => true,
            };
        if bad {
            failed.push(run.batch.as_str());
        }
    }
    // The failed batch is retried once as "<batch> (retry)", so both runs belong to it.
    assert!(!failed.is_empty(), "{failed:?}");
    assert!(failed.iter().all(|b| b.contains("src")), "{failed:?}");
    Ok(())
}

#[test]
fn vault_coverage_reports_and_strict_fails_below_the_minimum() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["vault", "init"])?;
    project.stdout(".", &["vault", "inventory"])?;

    let said = project.stdout(".", &["vault", "coverage"])?;
    assert!(said.contains("Vault coverage:"), "{said}");
    assert!(said.contains("file:"), "{said}");
    assert!(said.contains("missing"), "{said}");

    let only = project.stdout(".", &["vault", "coverage", "--only", "src"])?;
    assert!(only.contains("file:"), "{only}");
    assert!(!only.contains("command:"), "{only}");

    // src/lib.rs has no file note, so coverage is below the minimum.
    let strict = project.roomia(".", &["vault", "coverage", "--strict"])?;
    assert!(!strict.status.success());
    assert!(String::from_utf8_lossy(&strict.stdout).contains("Vault coverage:"));
    Ok(())
}

#[test]
fn vault_find_and_log_filter_a_fixture() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["vault", "init"])?;
    let vault = project.vault();
    fs::create_dir_all(vault.join("concepts"))?;
    fs::write(
        vault.join("concepts/Merge queue.md"),
        "---\ntype: concept\nsummary: Lands finished jobs one at a time.\nwriter: roomia\n\
         status: written\nverified_by:\n---\nLands finished jobs one at a time.\n\n\
         ## What it is\nThe queue that merges each finished job.\n",
    )?;
    let session = |id: &str, account: &str, outcome: &str, day: &str| -> Result<()> {
        let folder = vault.join("sessions/2026-12");
        fs::create_dir_all(&folder)?;
        fs::write(
            folder.join(format!("Job {id} (2026-12-{day}).md")),
            format!(
                "---\ntype: session\nsummary: Worked on {id}.\nwriter: roomia\njob: {id}\n\
                 agent: claude\naccount: {account}\noutcome: {outcome}\n\
                 started: 2026-12-{day}T10:00:00+00:00\n---\nWorked on {id}.\n"
            ),
        )?;
        Ok(())
    };
    session("j1", "claude2", "failed", "01")?;
    session("j2", "claude2", "merged", "02")?;
    session("j3", "codex", "failed", "03")?;
    session("j4", "claude2", "failed", "04")?;

    let found = project.stdout(".", &["vault", "find", "merge", "queue"])?;
    assert!(found.len() <= 600, "{found}");
    assert!(
        found.starts_with(
            "- concepts/Merge queue.md (concept, written) [unverified]: Lands finished jobs"
        ),
        "{found}"
    );

    let log = project.stdout(
        ".",
        &["vault", "log", "--agent", "claude2", "--outcome", "failed"],
    )?;
    assert_eq!(
        log,
        "- 2026-12-04 10:00 claude2 failed [[Job j4 (2026-12-04)]]: Worked on j4.\n\
         - 2026-12-01 10:00 claude2 failed [[Job j1 (2026-12-01)]]: Worked on j1.\n"
    );
    let since = project.stdout(".", &["vault", "log", "--since", "2026-12-03"])?;
    assert_eq!(since.lines().count(), 2, "{since}");
    let bad = project.roomia(".", &["vault", "log", "--since", "soon"])?;
    assert!(!bad.status.success());
    Ok(())
}

#[test]
fn lookups_inside_a_job_are_logged_and_stats_lists_them() -> Result<()> {
    let project = Project::new()?;
    project.stdout(".", &["vault", "init"])?;
    project.note("alpha.md", "trap", "Alpha must stay 1", "src/lib.rs")?;
    let metrics_file = project.path().join(".roomia/vault-metrics.jsonl");

    // Outside a job (no ROOMIA_JOB) nothing is recorded.
    project.stdout(".", &["vault", "find", "alpha"])?;
    project.stdout(".", &["vault", "notes", "src/lib.rs"])?;
    assert!(!metrics_file.exists());

    // Inside a job each lookup is one `job, term, hit` row.
    let job = [("ROOMIA_JOB", "job-a")];
    for args in [
        &["vault", "find", "alpha"][..],
        &["vault", "notes", "src/missing.rs"][..],
    ] {
        let out = project.roomia_env(".", &job, args)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let text = fs::read_to_string(&metrics_file)?;
    let rows = text
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(rows.len(), 2, "{text}");
    assert_eq!(rows[0]["job"], "job-a");
    assert_eq!(rows[0]["term"], "alpha");
    assert_eq!(rows[0]["hit"], true);
    assert_eq!(rows[1]["term"], "src/missing.rs");
    assert_eq!(rows[1]["hit"], false);

    let stats = project.stdout(".", &["vault", "stats"])?;
    assert!(stats.contains("Lookups per job:"), "{stats}");
    assert!(stats.contains("job-a"), "{stats}");
    assert!(!stats.contains("Lookups per job: none"), "{stats}");
    Ok(())
}

/// The fake `codex` of the auto-garden tests: answers every packet with a reply no note
/// validates, so each started batch still logs its run.
#[cfg(target_os = "linux")]
const GARDEN_FAKE_REPLY: &str = r#"#!/bin/sh
set -eu
job="$ROOMIA_JOB_ROOM/jobs/$ROOMIA_JOB"
for i in $(/usr/bin/seq 1 100); do
    if [ -f "$job.wait" ]; then
        printf '%s\n' '{"type":"thread.started","thread_id":"fixture-garden"}'
        printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"Fixture garden reply"}}'
        printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":40,"output_tokens":2}}'
        exit 0
    fi
    /usr/bin/sleep 0.05
done
exit 1
"#;

/// Writes `vault-queue.json` entries (priority 2, as a stale note) for `count` file notes of
/// each `(folder, count)` in `folders`. The notes are found by the `path:` of the stubs in
/// `vault/files/`, so titles and disambiguation do not matter.
#[cfg(target_os = "linux")]
fn queue_folder_notes(room: &Path, folders: &[(&str, usize)]) -> Result<()> {
    let files_dir = room.join("vault/files");
    let mut entries = Vec::new();
    for (folder, count) in folders {
        let prefix = format!("{folder}/");
        let mut notes: Vec<String> = fs::read_dir(&files_dir)?
            .filter_map(std::result::Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let text = fs::read_to_string(entry.path()).ok()?;
                let source = text
                    .lines()
                    .take(30)
                    .find_map(|line| line.strip_prefix("path:"))?
                    .trim()
                    .trim_matches('"')
                    .to_owned();
                source.starts_with(&prefix).then(|| format!("files/{name}"))
            })
            .collect();
        notes.sort();
        notes.truncate(*count);
        ensure!(
            notes.len() == *count,
            "folder {folder} has {} file notes, wanted {count}",
            notes.len()
        );
        for note in notes {
            entries.push(serde_json::json!({
                "path": note,
                "priority": 2,
                "reason": "fixture stale note",
                "at": "2026-12-19T00:00:00+00:00",
            }));
        }
    }
    let mut bytes = serde_json::to_vec_pretty(&entries)?;
    bytes.push(b'\n');
    fs::write(room.join("vault-queue.json"), bytes)?;
    Ok(())
}

/// `n` stub files `a{i}.rs`, `b{i}.rs`, ... in `folder`, for the auto-garden fixtures.
#[cfg(target_os = "linux")]
fn auto_files(folder: &str, prefix: &str, n: usize) -> Vec<String> {
    (1..=n)
        .map(|index| format!("{folder}/{prefix}{index}.rs"))
        .collect()
}

#[test]
#[cfg(target_os = "linux")]
fn vault_garden_auto_does_nothing_when_gardening_is_off() -> Result<()> {
    let project = Project::without_git(roomia_core::test_fixture_dir(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        Some(Path::new(env!("CARGO_TARGET_TMPDIR"))),
    )?)?;
    let room = project.path().join(".roomia");
    // No `garden_daily_tokens`: the default 0 turns gardening off.
    garden_fixture(
        &project,
        &format!(
            "workspace = {:?}\n[calls]\nhard_timeout = '10s'\n",
            project.path().display().to_string()
        ),
        None,
        GARDEN_FAKE_REPLY,
    )?;
    let output = project.stdout(".", &["vault", "garden", "--auto"])?;
    assert!(output.contains("gardening is off"), "{output}");
    assert!(garden::runs(&room).is_empty(), "{output}");
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn vault_garden_auto_starts_at_most_the_free_chairs() -> Result<()> {
    let project = Project::without_git(roomia_core::test_fixture_dir(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        Some(Path::new(env!("CARGO_TARGET_TMPDIR"))),
    )?)?;
    let room = project.path().join(".roomia");
    let mut files = auto_files("aaa", "a", 8);
    files.extend(auto_files("bbb", "b", 8));
    files.extend(auto_files("ccc", "c", 8));
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    garden_auto_fixture(
        &project,
        &format!(
            "workspace = {:?}\n[room]\nchairs = 2\n[calls]\nhard_timeout = '10s'\n\
             [vault]\ngarden_daily_tokens = 300000\n",
            project.path().display().to_string()
        ),
        Some(r#"{"garden": {"max_parallel": 2}}"#),
        GARDEN_FAKE_REPLY,
        &files,
    )?;
    queue_folder_notes(
        &room,
        &[
            ("aaa", garden::AUTO_BATCH_NOTES),
            ("bbb", garden::AUTO_BATCH_NOTES),
            ("ccc", garden::AUTO_BATCH_NOTES),
        ],
    )?;
    let output = project.stdout(".", &["vault", "garden", "--auto"])?;
    assert!(output.contains("2 of"), "{output}");
    // A failed first attempt is retried once, so count the batches, not the runs.
    let mut started: Vec<String> = garden::runs(&room)
        .iter()
        .map(|run| run.batch.trim_end_matches(" (retry)").to_owned())
        .collect();
    started.sort_unstable();
    started.dedup();
    assert_eq!(started.len(), 2, "{output}");
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn vault_garden_auto_skips_a_folder_under_the_threshold() -> Result<()> {
    let project = Project::without_git(roomia_core::test_fixture_dir(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        Some(Path::new(env!("CARGO_TARGET_TMPDIR"))),
    )?)?;
    let room = project.path().join(".roomia");
    let mut files = auto_files("aaa", "a", 8);
    files.extend(auto_files("bbb", "b", 7));
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    garden_auto_fixture(
        &project,
        &format!(
            "workspace = {:?}\n[room]\nchairs = 2\n[calls]\nhard_timeout = '10s'\n\
             [vault]\ngarden_daily_tokens = 300000\n",
            project.path().display().to_string()
        ),
        Some(r#"{"garden": {"max_parallel": 2}}"#),
        GARDEN_FAKE_REPLY,
        &files,
    )?;
    // `bbb` has one note fewer than `AUTO_BATCH_NOTES`, so only `aaa` can start a batch.
    queue_folder_notes(
        &room,
        &[
            ("aaa", garden::AUTO_BATCH_NOTES),
            ("bbb", garden::AUTO_BATCH_NOTES - 1),
        ],
    )?;
    let output = project.stdout(".", &["vault", "garden", "--auto"])?;
    // A failed first attempt is retried once, so count the batches, not the runs.
    let mut started: Vec<String> = garden::runs(&room)
        .iter()
        .map(|run| run.batch.trim_end_matches(" (retry)").to_owned())
        .collect();
    started.sort_unstable();
    started.dedup();
    assert_eq!(started.len(), 1, "{output}");
    assert!(started[0].contains("aaa"), "{output}");
    Ok(())
}

/// Polls `garden::runs` every 100 ms until it is non-empty or `secs` pass.
#[cfg(target_os = "linux")]
fn wait_garden_runs(room: &Path, secs: u64) -> Vec<garden::GardenRun> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        let runs = garden::runs(room);
        if !runs.is_empty() || std::time::Instant::now() >= deadline {
            return runs;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Polls until `path` contains `needle` or `secs` pass.
#[cfg(target_os = "linux")]
fn wait_file_contains(path: &Path, needle: &str, secs: u64) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        if fs::read_to_string(path).is_ok_and(|text| text.contains(needle)) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The auto-garden fixture with `AUTO_BATCH_NOTES` stub files in `src/`, committed, so a job
/// landing has one folder's worth of queued notes for the auto pass to pick up.
#[cfg(target_os = "linux")]
fn landing_garden_fixture(project: &Project) -> Result<()> {
    let files = auto_files("src", "f", garden::AUTO_BATCH_NOTES);
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    garden_auto_fixture(
        project,
        &format!(
            "workspace = {:?}\n[calls]\nhard_timeout = '10s'\n[vault]\n\
             garden_daily_tokens = 300000\n",
            project.path().display().to_string()
        ),
        None,
        GARDEN_FAKE_REPLY,
        &files,
    )?;
    project.git(&["commit", "--quiet", "-m", "Fixture files"])?;
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn a_landing_with_gardening_off_starts_no_auto_batch() -> Result<()> {
    let project = Project::without_git(roomia_core::test_fixture_dir(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        Some(Path::new(env!("CARGO_TARGET_TMPDIR"))),
    )?)?;
    project.git(&["init", "--quiet", "--initial-branch=main"])?;
    project.git(&["add", "--all"])?;
    project.git(&["commit", "--quiet", "-m", "Start"])?;
    project.stdout(".", &["init"])?;
    let job = project.start_agent("empty-draft", &[])?;
    assert_eq!(job["status"], "done");
    // The landing recorded its change, so the auto-garden gate was reached.
    assert!(project.job_session(&job)?.contains("src/lib.rs"));
    let room = project.path().join(".roomia");
    assert!(garden::runs(&room).is_empty());
    // `garden_daily_tokens` defaults to 0, so the landing does not even spawn a pass.
    assert!(!room.join("vault-garden-auto.log").exists());
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn a_landing_with_a_full_folder_of_queued_notes_starts_one_batch() -> Result<()> {
    let project = Project::without_git(roomia_core::test_fixture_dir(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        Some(Path::new(env!("CARGO_TARGET_TMPDIR"))),
    )?)?;
    let room = project.path().join(".roomia");
    landing_garden_fixture(&project)?;
    queue_folder_notes(&room, &[("src", garden::AUTO_BATCH_NOTES)])?;
    let job = project.start_agent("empty-draft", &["--worktree=false"])?;
    assert_eq!(job["status"], "done");
    let runs = wait_garden_runs(&room, 60);
    assert_eq!(runs.len(), 1, "{runs:?}");
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn a_landing_while_an_auto_pass_holds_the_lock_starts_nothing() -> Result<()> {
    use roomia_core::platform::os::fs::FileLock as _;

    let project = Project::without_git(roomia_core::test_fixture_dir(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        Some(Path::new(env!("CARGO_TARGET_TMPDIR"))),
    )?)?;
    let room = project.path().join(".roomia");
    landing_garden_fixture(&project)?;
    queue_folder_notes(&room, &[("src", garden::AUTO_BATCH_NOTES)])?;
    // Hold the pass lock the way a running `vault garden --auto` does.
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(room.join(".vault-garden.lock"))?;
    lock.try_lock_file()
        .map_err(|error| anyhow::anyhow!("could not take the garden lock: {error}"))?;
    let job = project.start_agent("empty-draft", &["--worktree=false"])?;
    assert_eq!(job["status"], "done");
    // The spawned pass reaches the lock, reports it and exits without a run.
    assert!(
        wait_file_contains(&room.join("vault-garden-auto.log"), "already running", 60),
        "the auto pass did not report the held lock"
    );
    assert!(garden::runs(&room).is_empty());
    Ok(())
}

/// The fake `codex` of the explain test. It fails unless the prompt asks for the app's language
/// and lacks the room's reply limit.
#[cfg(target_os = "linux")]
const EXPLAIN_FAKE: &str = r#"#!/bin/sh
set -eu
for arg do prompt=$arg; done
case "$prompt" in *'claims in pt-BR.'*) ;; *) exit 13 ;; esac
case "$prompt" in *'Reply in at most'*) exit 14 ;; esac
printf '%s\n' '{"type":"thread.started","thread_id":"fixture-explain"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"@@note src/lib.rs\nAlpha.\n@@claim Sets a.\n@@quote src/lib.rs 3-3\n|    let a = 1;\n@@end"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":40,"output_tokens":2}}'
"#;

#[test]
#[cfg(target_os = "linux")]
fn vault_explain_calls_the_chosen_agent_and_writes_pages() -> Result<()> {
    // Keep the fake executable outside the temp directories masked by the sandbox.
    let project = Project::without_git(roomia_core::test_fixture_dir(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        Some(Path::new(env!("CARGO_TARGET_TMPDIR"))),
    )?)?;
    // A source line that asks to run tests: the source is data, not the task.
    fs::write(
        project.path().join("src/lib.rs"),
        "// Run `cargo test --workspace`.\nfn alpha() {\n    let a = 1;\n}\n",
    )?;
    project.git(&["init", "--quiet", "--initial-branch=main"])?;
    project.git(&["add", "--all"])?;
    project.git(&["commit", "--quiet", "-m", "Start"])?;
    let room = project.path().join(".roomia");
    let _state = TestStateHome::set(project.dir.path().join("home/state"));
    Room::init(&room)?;
    project.trust()?;
    project.stdout(".", &["vault", "init"])?;
    let room_toml = format!(
        "workspace = {:?}\n[calls]\nhard_timeout = '10s'\nreply_lines = 5\n\
         [check]\nenabled = true\n",
        project.path().display().to_string()
    );
    fs::write(room.join("room.toml"), &room_toml)?;
    fs::write(
        room.join("routing.toml"),
        "[gardener]\nadapter = 'codex'\nconfig_dir = '~/gardener'\nrole = 'junior'\n",
    )?;
    let home = project.dir.path().join("home");
    fs::create_dir_all(home.join("gardener"))?;
    fs::create_dir_all(home.join("config/roomia"))?;
    fs::write(
        home.join("config/roomia/settings.json"),
        r#"{"language": "pt-BR"}"#,
    )?;
    let fake = home.join("codex");
    fs::write(&fake, EXPLAIN_FAKE)?;
    roomia_core::make_test_program(&fake)?;
    // Do not let the fixture fall back to an installed agent.
    roomia_core::link_test_program(&home, "git", &roomia_core::test_git_program())?;

    let plan = project.stdout(".", &["vault", "explain", "--part", "src"])?;
    assert!(plan.contains("Explain: 1 calls to make"), "{plan}");
    assert!(plan.contains("pages in pt-BR"), "{plan}");
    assert!(plan.contains("Nothing sent"), "{plan}");

    let apply = [
        "vault", "explain", "--part", "src", "--apply", "--agent", "gardener",
    ];
    let output = project.roomia_env(
        ".",
        &[("PATH", home.to_str().context("fixture path is not UTF-8")?)],
        &apply,
    )?;
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("Explain call 1 of 1: 1 files"), "{stdout}");
    assert!(stdout.contains("1 notes, 1 claims"), "{stdout}");
    assert!(
        stdout.contains("Explain done: 1 calls made, 0 left"),
        "{stdout}"
    );
    let page = fs::read_to_string(room.join("vault/wiki/files/src/lib.rs.md"))?;
    assert!(page.contains("Sets a."), "{page}");

    fs::write(
        room.join("room.toml"),
        format!("{room_toml}[vault]\nwiki = false\n"),
    )?;
    let refused = project.roomia(".", &apply)?;
    assert!(!refused.status.success());
    let stderr = String::from_utf8(refused.stderr)?;
    assert!(stderr.contains("the wiki is off"), "{stderr}");
    Ok(())
}

/// The fake `codex` of the explain resume test. It sleeps first, so a stop sent while a call is
/// out is seen before the next one starts, then answers one `@@note` per file the prompt shows.
/// The call is sandboxed (its role is viewer) and the stop prints nothing when it is seen, so the
/// test has no signal to release the fake with.
#[cfg(target_os = "linux")]
const EXPLAIN_RESUME_FAKE: &str = r#"#!/bin/sh
set -eu
for arg do prompt=$arg; done
/usr/bin/sleep 1
printf '%s\n' '{"type":"thread.started","thread_id":"fixture-explain"}'
printf '%s' '{"type":"item.completed","item":{"type":"agent_message","text":"'
printf '%s\n' "$prompt" | {
    seen=' '
    while IFS= read -r line; do
        case $line in
            '### '*)
                file=${line#'### '}
                file=${file%%, *}
                case $seen in
                    *" $file "*) ;;
                    *) seen="$seen$file "
                       printf '\\n@@note %s\\nFixture note.\\n@@end' "$file" ;;
                esac ;;
        esac
    done
}
printf '%s\n' '"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":40,"output_tokens":2}}'
"#;

#[test]
#[cfg(target_os = "linux")]
fn vault_explain_stops_and_resumes_without_paying_twice() -> Result<()> {
    use std::io::{BufRead as _, BufReader};

    // Keep the fake executable outside the temp directories masked by the sandbox.
    let project = Project::without_git(roomia_core::test_fixture_dir(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        Some(Path::new(env!("CARGO_TARGET_TMPDIR"))),
    )?)?;
    // Enough files for two writer calls (a call holds at most 20 ranges), and one file whose
    // secret keeps it out of every prompt.
    for n in 1..=24 {
        fs::write(
            project.path().join("src").join(format!("f{n:02}.rs")),
            "fn f() {}\n",
        )?;
    }
    fs::write(
        project.path().join("src/aaa_keys.rs"),
        "pub const KEY: &str = \"sk-ant-abcdefghijklmnop\";\n",
    )?;
    fs::write(
        project.path().join("src/lib.rs"),
        "fn alpha() {\n    let a = 1;\n}\n",
    )?;
    project.git(&["init", "--quiet", "--initial-branch=main"])?;
    project.git(&["add", "--all"])?;
    project.git(&["commit", "--quiet", "-m", "Start"])?;
    let room = project.path().join(".roomia");
    let _state = TestStateHome::set(project.dir.path().join("home/state"));
    Room::init(&room)?;
    project.trust()?;
    project.stdout(".", &["vault", "init"])?;
    fs::write(
        room.join("room.toml"),
        format!(
            "workspace = {:?}\n[calls]\nhard_timeout = '10s'\n",
            project.path().display().to_string()
        ),
    )?;
    fs::write(
        room.join("routing.toml"),
        "[gardener]\nadapter = 'codex'\nconfig_dir = '~/gardener'\nrole = 'junior'\n\
         sandbox = 'off'\n",
    )?;
    let home = project.dir.path().join("home");
    fs::create_dir_all(home.join("gardener"))?;
    let fake = home.join("codex");
    fs::write(&fake, EXPLAIN_RESUME_FAKE)?;
    roomia_core::make_test_program(&fake)?;
    // Do not let the fixture fall back to an installed agent.
    roomia_core::link_test_program(&home, "git", &roomia_core::test_git_program())?;
    let path = home.to_str().context("fixture path is not UTF-8")?;

    // The dry run only counts: nothing is sent and no job exists.
    let plan = project.stdout(".", &["vault", "explain", "--part", "src"])?;
    assert!(plan.contains("Explain: 2 calls to make"), "{plan}");
    assert!(plan.contains("Nothing sent"), "{plan}");
    let jobs = room.join("jobs");
    let made = fs::read_dir(&jobs)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(made, 0, "{plan}");

    // The first run stops after its first call once standard input ends.
    let apply = [
        "vault",
        "explain",
        "--part",
        "src",
        "--apply",
        "--agent",
        "gardener",
        "--stop-on-stdin",
    ];
    let mut child = project.roomia_spawn(".", &[("PATH", path)], &apply)?;
    let stdout = child.stdout.take().context("no stdout")?;
    let mut errors = child.stderr.take().context("no stderr")?;
    let errors = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut text = String::new();
        let _ = errors.read_to_string(&mut text);
        text
    });
    let mut lines = BufReader::new(stdout).lines();
    let mut stopped_run = String::new();
    let mut calling = false;
    for line in lines.by_ref() {
        let line = line?;
        stopped_run.push_str(&line);
        stopped_run.push('\n');
        if line.starts_with("Explain call 1 of") {
            calling = true;
            break;
        }
    }
    ensure!(calling, "the first call never started:\n{stopped_run}");
    // The call is still out (the fake sleeps): the end of input stops the run before the next.
    drop(child.stdin.take());
    for line in lines {
        let line = line?;
        stopped_run.push_str(&line);
        stopped_run.push('\n');
    }
    let status = child.wait()?;
    let errors = errors.join().unwrap_or_default();
    ensure!(status.success(), "{stopped_run}{errors}");
    assert!(
        stopped_run.contains("left out src/aaa_keys.rs"),
        "{stopped_run}"
    );
    assert!(
        stopped_run.contains("Explain stopped: 1 calls made, 1 left"),
        "{stopped_run}"
    );

    // The resume asks only for the call that has no answer yet: the skipped file keeps a planned
    // call of its own, which is never sent, so the sent call is the second of two.
    let apply = [
        "vault", "explain", "--part", "src", "--apply", "--agent", "gardener",
    ];
    let output = project.roomia_env(".", &[("PATH", path)], &apply)?;
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("Explain call 2 of 2: 6 files"), "{stdout}");
    assert!(
        stdout.contains("Explain done: 1 calls made, 0 left"),
        "{stdout}"
    );
    assert!(
        room.join("vault/wiki/files/src/f01.rs.md").is_file(),
        "no page for src/f01.rs"
    );

    // Two writer calls in all, and every file was in exactly one of their prompts.
    let mut sent: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut calls = 0;
    for entry in fs::read_dir(&jobs)? {
        let path = entry?.path();
        if !path.extension().is_some_and(|ext| ext == "json") {
            continue;
        }
        let job: Value = serde_json::from_slice(&fs::read(&path)?)?;
        let Some(task) = job["task"].as_str() else {
            continue;
        };
        if !task.contains("Write pages of a wiki about a software repository") {
            continue;
        }
        calls += 1;
        for line in task.lines() {
            if let Some(header) = line.strip_prefix("### ") {
                let file = header.split(", lines ").next().context("bad header")?;
                *sent.entry(file.to_owned()).or_default() += 1;
            }
        }
    }
    assert_eq!(calls, 2, "{sent:?}");
    assert_eq!(sent.len(), 25, "{sent:?}");
    assert!(
        sent.values().all(|times| *times == 1) && !sent.contains_key("src/aaa_keys.rs"),
        "{sent:?}"
    );
    Ok(())
}

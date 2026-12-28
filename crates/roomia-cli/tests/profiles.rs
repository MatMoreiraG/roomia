//! Room profiles (#67): `roomia profile list/show/set/diff/reset`, `roomia setup`,
//! `roomia init [NAME]` and the check that keeps an invalid room from starting.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use anyhow::{Context, Result};
use roomia_core::{TestStateHome, room::Room, route::Settings};

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
        fs::create_dir_all(dir.path().join("bin"))?;
        fs::create_dir_all(dir.path().join("project"))?;
        fs::create_dir_all(dir.path().join(".config/roomia/profiles"))?;
        // `init` needs a repository and git on PATH; the fixture PATH holds only what is put
        // in `bin`.
        anyhow::ensure!(
            Command::new("git")
                .args(["init", "--quiet"])
                .arg(dir.path().join("project"))
                .status()?
                .success()
        );
        roomia_core::link_test_program(&dir.path().join("bin"), "git", &real_git()?)?;
        Ok(Self { dir })
    }

    fn home(&self) -> &Path {
        self.dir.path()
    }

    fn project(&self) -> PathBuf {
        self.home().join("project")
    }

    fn room(&self) -> PathBuf {
        self.project().join(".roomia")
    }

    /// Keeps in-process calls in the state folder `run` gives the child.
    fn state_home(&self) -> TestStateHome {
        TestStateHome::set(self.home().join("state"))
    }

    fn profile(&self, name: &str, text: &str) -> Result<()> {
        fs::write(
            self.home()
                .join(".config/roomia/profiles")
                .join(format!("{name}.toml")),
            text,
        )?;
        Ok(())
    }

    /// An executable named `name` on the fixture's PATH.
    fn install(&self, name: &str) -> Result<()> {
        let path = self.home().join("bin").join(name);
        fs::write(&path, "#!/bin/sh\nexit 0\n")?;
        roomia_core::make_test_program(&path)?;
        Ok(())
    }

    fn roomia(&self, args: &[&str]) -> Result<Output> {
        self.run(args, &[], None)
    }

    /// Runs roomia with extra environment and, when given, `input` on stdin.
    fn run(&self, args: &[&str], env: &[(&str, &str)], input: Option<&str>) -> Result<Output> {
        let home = self.home();
        let mut command = Command::new(env!("CARGO_BIN_EXE_roomia"));
        command
            .env_clear()
            .envs(
                std::env::var_os("ROOMIA_CALLS_RUNNER").map(|value| ("ROOMIA_CALLS_RUNNER", value)),
            )
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("PATH", home.join("bin"))
            .envs(env.iter().copied())
            .current_dir(self.project());
        // Windows programs need the system folder, and temp files go to TEMP and TMP.
        #[cfg(windows)]
        command
            .envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root)))
            .env("TEMP", home)
            .env("TMP", home);
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args(args);
        let Some(input) = input else {
            return Ok(command.stdin(Stdio::null()).output()?);
        };
        let mut child = command.stdin(Stdio::piped()).spawn()?;
        child
            .stdin
            .take()
            .context("no stdin")?
            .write_all(input.as_bytes())?;
        Ok(child.wait_with_output()?)
    }

    fn config(&self) -> PathBuf {
        self.home().join(".config/roomia")
    }
}

/// The git on the test runner's own PATH.
fn real_git() -> Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .find_map(|dir| roomia_core::platform::os::fs::program_in(&dir, "git".as_ref()))
        .context("git is not on PATH")
}

/// The uncommented lines of `[name]` in a TOML text.
fn table(text: &str, name: &str) -> Vec<String> {
    text.lines()
        .skip_while(|line| *line != format!("[{name}]"))
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn settings_get_reads_and_set_and_unset_refuse_an_agent_job() -> Result<()> {
    let fixture = Fixture::new()?;
    let file = fixture.config().join("settings.json");
    let before = r#"{"poll": {"room_ms": 1500}}"#;
    fs::write(&file, before)?;
    for (key, value) in [
        ("poll.room_ms", "1500"),
        ("startup.tab", "leader"),
        (
            "model_permissions.accounts.codex.models.gpt-6.3-astra",
            "direct",
        ),
    ] {
        let got = fixture.roomia(&["settings", "get", key])?;
        assert!(got.status.success(), "{}", stderr(&got));
        assert_eq!(stdout(&got).trim(), value, "{key}");
    }
    let unknown = fixture.roomia(&["settings", "get", "no.such"])?;
    assert!(!unknown.status.success());
    assert!(
        stderr(&unknown).contains("no setting no.such"),
        "{}",
        stderr(&unknown)
    );

    for args in [
        &["settings", "set", "poll.room_ms", "2000"][..],
        &["settings", "unset", "poll.room_ms"],
    ] {
        let refused = fixture.run(args, &[("ROOMIA_JOB", "abcde")], None)?;
        assert!(!refused.status.success());
        assert!(
            stderr(&refused).contains("only the user"),
            "{}",
            stderr(&refused)
        );
    }
    assert_eq!(fs::read_to_string(&file)?, before);
    Ok(())
}

#[test]
fn theme_and_hardware_read_and_refuse_to_write_from_an_agent_job() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::create_dir_all(fixture.config().join("themes"))?;
    fs::write(
        fixture.config().join("themes/storm.toml"),
        "name = \"storm\"\n",
    )?;
    let hardware = fixture.config().join("hardware.toml");
    fs::write(&hardware, "level = \"light\"\n")?;

    let list = fixture.roomia(&["theme", "list"])?;
    assert!(list.status.success(), "{}", stderr(&list));
    assert_eq!(stdout(&list), "* default\n  storm\n");
    let show = fixture.roomia(&["hardware", "show"])?;
    assert!(show.status.success(), "{}", stderr(&show));
    assert!(
        stdout(&show).contains("level = light\n"),
        "{}",
        stdout(&show)
    );

    for args in [
        &["theme", "set", "storm"][..],
        &["hardware", "set", "level", "max"],
    ] {
        let refused = fixture.run(args, &[("ROOMIA_JOB", "abcde")], None)?;
        assert!(!refused.status.success());
        assert!(
            stderr(&refused).contains("only the user"),
            "{}",
            stderr(&refused)
        );
    }
    assert_eq!(fs::read_to_string(&hardware)?, "level = \"light\"\n");
    assert!(!fixture.config().join("settings.json").exists());
    Ok(())
}

#[test]
fn room_and_profile_writes_refuse_an_agent_job_and_room_get_reads() -> Result<()> {
    let fixture = Fixture::new()?;
    let created = fixture.roomia(&["init"])?;
    assert!(created.status.success(), "{}", stderr(&created));
    let room = fixture.room();
    let read = || -> Result<(String, String)> {
        Ok((
            fs::read_to_string(room.join("room.toml"))?,
            fs::read_to_string(room.join("routing.toml"))?,
        ))
    };
    let before = read()?;

    let got = fixture.roomia(&["room", "get", "vault.wiki"])?;
    assert!(got.status.success(), "{}", stderr(&got));
    assert_eq!(stdout(&got).trim(), "true");

    for args in [
        &["room", "set", "room.chairs", "7"][..],
        &["profile", "keep", "standard"],
        &["profile", "apply", "standard"],
        &["profile", "save-as", "mine"],
    ] {
        for marker in ["ROOMIA_JOB", "ROOMIA_ROLE"] {
            let refused = fixture.run(args, &[(marker, "junior")], None)?;
            assert!(!refused.status.success(), "{args:?} {marker}");
            assert!(
                stderr(&refused).contains("only the user"),
                "{args:?}: {}",
                stderr(&refused)
            );
        }
    }
    assert_eq!(read()?, before);
    assert!(!fixture.config().join("profiles/mine.toml").exists());
    Ok(())
}

#[test]
fn settings_list_leaves_advanced_keys_out_and_all_marks_them() -> Result<()> {
    let fixture = Fixture::new()?;
    let plain = fixture.roomia(&["settings", "list"])?;
    assert!(plain.status.success(), "{}", stderr(&plain));
    let plain = stdout(&plain);
    assert!(plain.contains("startup.tab"), "{plain}");
    assert!(!plain.contains("poll.room_ms") && !plain.contains("[advanced]"));
    assert!(plain.contains("settings list --all"), "{plain}");

    let all = fixture.roomia(&["settings", "list", "--all"])?;
    assert!(all.status.success(), "{}", stderr(&all));
    let all = stdout(&all);
    let line = |key: &str| {
        all.lines()
            .find(|line| line.split_whitespace().next() == Some(key))
    };
    let room = line("poll.room_ms").expect("poll.room_ms is listed");
    let help = room
        .trim()
        .strip_prefix("poll.room_ms  [advanced]  default: 1000  ")
        .expect("poll.room_ms is marked with its default");
    assert!(!help.is_empty());
    for key in ["startup.tab", "layout.tabs", "level", "enabled"] {
        assert!(!line(key).expect(key).contains("[advanced]"), "{key}");
    }
    for key in [
        "poll.registry_ms",
        "poll.room_ms",
        "poll.files_ms",
        "poll.jobs_ms",
        "poll.memory_ms",
        "poll.activity_ms",
        "switch.timeout_s",
        "quota.refresh_timeout_s",
        "quota.error_visible_s",
        "jobs.cancel_error_visible_s",
        "jobs.cancel_timeout_s",
        "jobs.reply_preview_kib",
        "jobs.progress_bytes",
        "close.cancel_wait_s",
        "leader.end_grace_ms",
        "terminal.quit_grace_ms",
        "posture.stale_minutes",
        "posture.remind_minutes",
        "posture.conserve",
        "posture.balanced",
        "posture.spend",
        "posture.unknown",
        "statusline.keep_prompts",
        "roomia_binary",
        "layout.top_cards",
        "graph.lens",
        "debug.fps_overlay",
        "custom.graph.label_limit",
        "custom.graph.shadow_limit",
        "custom.memory.body_cache",
        "custom.live.poll_scale",
        "tiers",
        "weight",
        "models",
        "args",
        "session",
        "max_context",
        "on_max_context",
        "reply_lines",
        "adapter",
        "config_dir",
        "limits.five_hour",
        "limits.weekly",
    ] {
        assert!(
            line(key).is_some_and(|row| row.contains("[advanced]")),
            "{key}"
        );
    }
    for file in [
        "settings.json",
        "theme.toml",
        "hardware.toml",
        "routing.toml",
        "budgets.toml",
        "room.toml",
    ] {
        assert!(all.lines().any(|line| line == file), "{file}");
    }
    Ok(())
}

#[test]
fn init_without_a_name_uses_standard_and_matches_a_room_made_before_profiles() -> Result<()> {
    let fixture = Fixture::new()?;
    let output = fixture.roomia(&["init"])?;
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("with profile standard"));
    let room = fixture.room();
    let config = fs::read_to_string(room.join("room.toml"))?;
    assert!(
        config.contains("[profile]\nname = \"standard\"\n"),
        "{config}"
    );
    let _state = fixture.state_home();
    let legacy = Room::init(fixture.home().join("legacy"))?;
    assert_eq!(
        fs::read_to_string(room.join("routing.toml"))?,
        fs::read_to_string(legacy.path().join("routing.toml"))?
    );
    assert_eq!(
        Room::open(&room)?.workspace(),
        roomia_core::platform::os::fs::canonicalize(fixture.project())?
    );
    // Running init again keeps the room as it is.
    fs::write(room.join("board.md"), "kept")?;
    let again = fixture.roomia(&["init"])?;
    assert!(again.status.success(), "{}", stderr(&again));
    assert_eq!(fs::read_to_string(room.join("board.md"))?, "kept");
    assert_eq!(fs::read_to_string(room.join("room.toml"))?, config);
    Ok(())
}

#[test]
fn init_with_a_profile_writes_its_settings_and_the_default_comes_from_config() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.install("codex")?;
    fixture.profile(
        "small",
        "description = \"two chairs\"\nagents = [\"codex\"]\n[room]\nchairs = 2\n\
         [routing.codex]\nweight = 7\n",
    )?;
    fs::write(
        fixture.home().join(".config/roomia/config.toml"),
        "[profile]\ndefault = \"small\"\n",
    )?;
    let output = fixture.roomia(&["init"])?;
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("with profile small"));
    let settings: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.config().join("settings.json"))?)?;
    assert_eq!(settings["profile"]["default"], "small");
    assert!(!fixture.config().join("config.toml").exists());
    assert_eq!(
        fs::read_to_string(fixture.config().join("config.toml.migrated"))?,
        "[profile]\ndefault = \"small\"\n"
    );
    let room = fixture.room();
    let config = fs::read_to_string(room.join("room.toml"))?;
    assert!(config.contains("name = \"small\""), "{config}");
    assert!(config.contains("[room]\nchairs = 2\n"), "{config}");
    let routing = fs::read_to_string(room.join("routing.toml"))?;
    let settings = Settings::parse_at(&routing, &room)?;
    assert_eq!(settings.ranking("codex").map(|(_, _, w)| w), Some(7));
    assert_eq!(
        table(&routing, "claude"),
        ["tiers = [\"heavy\"]", "enabled = false"]
    );
    assert!(table(&routing, "codex").contains(&"weight = 7".to_owned()));
    // The room comes up: the check passes and `agents` shows the profile's settings.
    let agents = fixture.roomia(&["agents"])?;
    assert!(agents.status.success(), "{}", stderr(&agents));

    // A named profile on an existing room is refused; nothing changes.
    let again = fixture.roomia(&["init", "standard"])?;
    assert!(!again.status.success());
    assert!(
        stderr(&again).contains("only creates a new room"),
        "{}",
        stderr(&again)
    );
    assert_eq!(fs::read_to_string(room.join("room.toml"))?, config);
    Ok(())
}

#[test]
fn init_keeps_the_json_default_profile_during_migration() -> Result<()> {
    // Only settings.json.
    let fixture = Fixture::new()?;
    fixture.install("codex")?;
    fixture.profile("from-json", "agents = [\"codex\"]\n[room]\nchairs = 2\n")?;
    fs::write(
        fixture.config().join("settings.json"),
        r#"{"profile": {"default": "from-json"}}"#,
    )?;
    let output = fixture.roomia(&["init"])?;
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("with profile from-json"));

    // Keep the profile table from settings.json and migrate the missing chairs table.
    let conflict = Fixture::new()?;
    conflict.install("codex")?;
    conflict.profile("from-json", "agents = [\"codex\"]\n[room]\nchairs = 2\n")?;
    conflict.profile("from-toml", "agents = [\"codex\"]\n[room]\nchairs = 5\n")?;
    fs::write(
        conflict.config().join("config.toml"),
        "[profile]\ndefault = \"from-toml\"\n[chairs]\ncodex = 4\n",
    )?;
    fs::write(
        conflict.config().join("settings.json"),
        r#"{"profile": {"default": "from-json"}}"#,
    )?;
    let output = conflict.roomia(&["init"])?;
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("with profile from-json"));
    let room_toml = fs::read_to_string(conflict.room().join("room.toml"))?;
    assert!(room_toml.contains("chairs = 2"), "{room_toml}");
    let settings: serde_json::Value =
        serde_json::from_slice(&fs::read(conflict.config().join("settings.json"))?)?;
    assert_eq!(settings["profile"]["default"], "from-json");
    assert_eq!(settings["chairs"]["codex"], 4);
    assert!(!conflict.config().join("config.toml").exists());
    assert!(conflict.config().join("config.toml.migrated").is_file());
    Ok(())
}

#[test]
fn profile_show_reports_broken_legacy_config_and_keeps_both_files() -> Result<()> {
    let fixture = Fixture::new()?;
    let config = fixture.config();
    let legacy = config.join("config.toml");
    let settings = config.join("settings.json");
    let broken = "[profile\ndefault = 'mine'\n";
    let json = r#"{"future":{"keep":true}}"#;
    fs::write(&legacy, broken)?;
    fs::write(&settings, json)?;

    let output = fixture.roomia(&["profile", "show"])?;
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).starts_with("# profile standard"));
    let errors = stderr(&output);
    assert_eq!(errors.matches("could not migrate").count(), 1, "{errors}");
    assert!(
        errors.contains("config.toml") && errors.contains("parsing"),
        "{errors}"
    );
    assert_eq!(fs::read_to_string(&legacy)?, broken);
    assert_eq!(fs::read_to_string(&settings)?, json);
    assert!(!config.join("config.toml.migrated").exists());
    Ok(())
}

#[test]
fn init_refuses_a_profile_whose_agent_is_not_installed_and_writes_nothing() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.profile("needs-claude", "agents = [\"claude\"]\n")?;
    let output = fixture.roomia(&["init", "needs-claude"])?;
    assert!(!output.status.success());
    let error = stderr(&output);
    assert!(
        error.contains("agent claude, which is not installed"),
        "{error}"
    );
    assert!(error.contains("`claude` not found on PATH"), "{error}");
    assert!(!fixture.room().exists());

    let missing = fixture.roomia(&["init", "nope"])?;
    assert!(!missing.status.success());
    assert!(
        stderr(&missing).contains("no profile named nope"),
        "{}",
        stderr(&missing)
    );
    fixture.profile("acct", "agents = [\"claude7\"]\n")?;
    let output = fixture.roomia(&["init", "acct"])?;
    assert!(
        stderr(&output).contains("roomia account add"),
        "{}",
        stderr(&output)
    );
    assert!(!fixture.room().exists());
    Ok(())
}

#[test]
fn room_refuses_to_start_and_lists_every_problem() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.install("codex")?;
    fixture.profile("solo", "agents = [\"codex\"]\n")?;
    let created = fixture.roomia(&["init", "solo"])?;
    assert!(created.status.success(), "{}", stderr(&created));
    let mcp = fixture.roomia(&["mcp"])?;
    assert!(mcp.status.success(), "{}", stderr(&mcp));

    // The agent disappears from the machine and room.toml gets a typo.
    fs::remove_file(fixture.home().join("bin/codex"))?;
    // On Windows the fake agent runs through its launcher, `codex.exe`.
    #[cfg(windows)]
    fs::remove_file(fixture.home().join("bin/codex.exe"))?;
    let path = fixture.room().join("room.toml");
    let config = fs::read_to_string(&path)?;
    fs::write(&path, format!("{config}\n[calls]\ntimeot = \"5m\"\n"))?;
    // `roomia worker` runs backlog jobs only on Linux.
    let commands: &[&[&str]] = if cfg!(target_os = "linux") {
        &[&["mcp"], &["worker", "--once"]]
    } else {
        &[&["mcp"]]
    };
    for &command in commands {
        let output = fixture.roomia(command)?;
        assert!(!output.status.success(), "{command:?} started");
        let error = stderr(&output);
        assert!(error.contains("cannot start"), "{error}");
        assert!(error.contains("unknown setting calls.timeot"), "{error}");
        assert!(
            error.contains("agent codex, which is not installed"),
            "{error}"
        );
    }

    // A room whose profile is gone also refuses, and says how to fix it.
    fs::write(&path, &config)?;
    fixture.install("codex")?;
    fs::remove_file(fixture.home().join(".config/roomia/profiles/solo.toml"))?;
    let output = fixture.roomia(&["mcp"])?;
    assert!(!output.status.success());
    let error = stderr(&output);
    assert!(error.contains("no profile named solo"), "{error}");
    assert!(error.contains("remove [profile] from room.toml"), "{error}");
    Ok(())
}

#[test]
fn rooms_without_a_profile_still_start() -> Result<()> {
    let fixture = Fixture::new()?;
    let _state = fixture.state_home();
    Room::init(fixture.room())?;
    let output = fixture.roomia(&["mcp"])?;
    assert!(output.status.success(), "{}", stderr(&output));
    Ok(())
}

#[test]
fn profile_list_and_show() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.profile("mine", "description = \"my room\"\n[room]\nchairs = 3\n")?;
    fixture.profile("broken", "[limits.claude]\nweekly_cap = 200\n")?;
    fixture.profile("standard", "")?;
    let list = fixture.roomia(&["profile", "list"])?;
    assert!(list.status.success(), "{}", stderr(&list));
    let text = stdout(&list);
    let line = |name: &str| {
        text.lines()
            .find(|line| line[2..].starts_with(&format!("{name} ")))
            .unwrap_or_else(|| panic!("{name} missing from {text}"))
            .to_owned()
    };
    assert!(line("standard").starts_with("* standard"), "{text}");
    assert!(line("standard").contains("(built into roomia)"), "{text}");
    assert!(line("mine").contains("my room"), "{text}");
    assert!(line("mine").contains("mine.toml"), "{text}");
    assert!(line("broken").contains("invalid:"), "{text}");
    assert!(line("broken").contains("1 to 100"), "{text}");
    assert!(
        text.lines()
            .any(|line| line.contains("standard.toml") && line.contains("another name")),
        "{text}"
    );

    let show = fixture.roomia(&["profile", "show"])?;
    assert!(show.status.success(), "{}", stderr(&show));
    let shown = stdout(&show);
    assert!(shown.starts_with("# profile standard (built into roomia, the default)"));
    // What `show` prints is itself a valid profile.
    fixture.profile("copy", &shown)?;
    let copy = fixture.roomia(&["profile", "show", "copy"])?;
    assert!(copy.status.success(), "{}", stderr(&copy));
    assert!(stdout(&copy).contains("description = "));

    let broken = fixture.roomia(&["profile", "show", "broken"])?;
    assert!(!broken.status.success());
    assert!(stdout(&broken).contains("[limits.claude]"));
    assert!(stderr(&broken).contains("1 to 100"), "{}", stderr(&broken));
    Ok(())
}

#[test]
fn setup_accepts_every_answer_without_a_terminal_and_sets_the_default() -> Result<()> {
    let fixture = Fixture::new()?;
    let legacy = fixture.config().join("config.toml");
    let archive = fixture.config().join("config.toml.migrated");
    let legacy_text = "# mine\n[posture]\nmode = \"balanced\"\n";
    fs::write(&legacy, legacy_text)?;
    let settings = fixture.config().join("settings.json");
    fs::write(&settings, "{\"future\": {\"keep\": true}}\n")?;
    let output = fixture.roomia(&["setup"])?;
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("mine is your default profile"));
    let text = fs::read_to_string(fixture.config().join("profiles/mine.toml"))?;
    assert!(text.contains("leader_may_change = []"), "{text}");
    let chairs = roomia_core::call_policy::RoomPolicy::default().chairs;
    assert!(
        text.contains(&format!("[room]\nchairs = {chairs}\n")),
        "{text}"
    );
    assert!(!legacy.exists());
    assert_eq!(fs::read_to_string(&archive)?, legacy_text);
    let saved: serde_json::Value = serde_json::from_str(&fs::read_to_string(&settings)?)?;
    assert_eq!(saved["profile"]["default"], "mine");
    assert_eq!(saved["future"]["keep"], true);
    assert_eq!(saved["posture"]["mode"], "balanced");

    // Never over an existing profile; another name can stay out of the default.
    let again = fixture.roomia(&["setup", "--yes"])?;
    assert!(!again.status.success());
    assert!(
        stderr(&again).contains("already exists"),
        "{}",
        stderr(&again)
    );
    assert_eq!(
        fs::read_to_string(fixture.config().join("profiles/mine.toml"))?,
        text
    );
    let other = fixture.roomia(&["setup", "--name", "other", "--no-default"])?;
    assert!(other.status.success(), "{}", stderr(&other));
    let saved: serde_json::Value = serde_json::from_str(&fs::read_to_string(&settings)?)?;
    assert_eq!(saved["profile"]["default"], "mine");
    assert!(!legacy.exists());
    assert_eq!(fs::read_to_string(&archive)?, legacy_text);

    let init = fixture.roomia(&["init"])?;
    assert!(init.status.success(), "{}", stderr(&init));
    assert!(
        stdout(&init).contains("with profile mine"),
        "{}",
        stdout(&init)
    );
    let diff = fixture.roomia(&["profile", "diff"])?;
    assert!(diff.status.success(), "{}", stderr(&diff));
    assert!(
        stdout(&diff).starts_with("profile mine ("),
        "{}",
        stdout(&diff)
    );
    assert!(stdout(&diff).contains("matches its profile"));
    Ok(())
}

#[test]
fn setup_asks_each_setting_with_its_checkbox_and_asks_again_on_a_bad_answer() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.install("codex")?;
    let answers = [
        "team", // name
        "",     // description
        "",     // agents: the installed codex
        "0",    // chairs: refused, asked again
        "3",    // chairs
        "y",    // leader may change room.chairs
        "",     // worktrees
        "",     // its checkbox
        "",     // calls.mode
        "",     // its checkbox
        "soon", // calls.timeout: refused, asked again
        "5m",   // calls.timeout
        "",     // its checkbox
        "",     // leader.max_unread
        "",     // its checkbox
        "",     // merge.sandbox_tests, no checkbox
        "n",    // not the default
    ]
    .join("\n");
    let output = fixture.run(&["setup", "--ask"], &[], Some(&format!("{answers}\n")))?;
    assert!(output.status.success(), "{}", stderr(&output));
    let asked = stdout(&output);
    assert!(
        asked.contains("Agents in the room (names, or all) [codex]"),
        "{asked}"
    );
    assert!(asked.contains("chairs must be positive"), "{asked}");
    assert!(
        asked.contains("leader may change room.chairs? [y/N]"),
        "{asked}"
    );
    assert!(
        !asked.contains("leader may change merge.sandbox_tests"),
        "{asked}"
    );
    let text = fs::read_to_string(fixture.config().join("profiles/team.toml"))?;
    assert!(
        text.contains("leader_may_change = [\"room.chairs\"]"),
        "{text}"
    );
    assert!(text.contains("agents = [\"codex\"]"), "{text}");
    assert!(text.contains("chairs = 3"), "{text}");
    assert!(text.contains("timeout = \"5m\""), "{text}");
    assert!(!fixture.config().join("config.toml").exists());
    assert!(!fixture.config().join("settings.json").exists());

    // Input that ends early keeps every remaining answer.
    let short = fixture.run(&["setup", "--ask"], &[], Some("short\n"))?;
    assert!(short.status.success(), "{}", stderr(&short));
    let text = fs::read_to_string(fixture.config().join("profiles/short.toml"))?;
    let chairs = roomia_core::call_policy::RoomPolicy::default().chairs;
    assert!(text.contains(&format!("chairs = {chairs}")), "{text}");
    assert!(!fixture.config().join("config.toml").exists());
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(fixture.config().join("settings.json"))?)?;
    assert_eq!(saved["profile"]["default"], "short");
    Ok(())
}

const MARKED: &str = "description = \"marked\"\nleader_may_change = [\"room.chairs\"]\n\
                      [room]\nchairs = 2\n[calls]\ntimeout = \"5m\"\n";

#[test]
fn the_leader_changes_only_marked_settings_and_each_change_is_logged() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.profile("marked", MARKED)?;
    let profile_file = fixture.config().join("profiles/marked.toml");
    let created = fixture.roomia(&["init", "marked"])?;
    assert!(created.status.success(), "{}", stderr(&created));
    let room = fixture.room();

    let set = fixture.roomia(&[
        "profile",
        "set",
        "room.chairs",
        "6",
        "--reason",
        "a wide batch",
        "--by",
        "claude2",
    ])?;
    assert!(set.status.success(), "{}", stderr(&set));
    assert!(
        stdout(&set).contains("room.chairs: 2 -> 6"),
        "{}",
        stdout(&set)
    );
    let config = fs::read_to_string(room.join("room.toml"))?;
    assert!(config.contains("[room]\nchairs = 6\n"), "{config}");
    let log = fs::read_to_string(room.join("profile-changes.jsonl"))?;
    let entry: serde_json::Value = serde_json::from_str(log.lines().next().context("no log")?)?;
    assert_eq!(entry["setting"], "room.chairs");
    assert_eq!(entry["from"], 2);
    assert_eq!(entry["to"], 6);
    assert_eq!(entry["reason"], "a wide batch");
    assert_eq!(entry["by"], "claude2");
    assert_eq!(entry["profile"], "marked");
    assert!(entry["at"].is_string());

    // The room still follows its profile.
    let diff = fixture.roomia(&["profile", "diff"])?;
    let shown = stdout(&diff);
    assert!(shown.starts_with("profile marked ("), "{shown}");
    assert!(!shown.contains("(custom)"), "{shown}");
    assert!(
        shown.contains("room.chairs: 6 here, 2 in the profile"),
        "{shown}"
    );
    assert!(shown.contains("by claude2: a wide batch"), "{shown}");
    assert!(!room.join("profile-custom.toml").exists());

    // A fixed setting is refused with the reason; nothing changes.
    let fixed = fixture.roomia(&["profile", "set", "calls.timeout", "9m", "--reason", "x"])?;
    assert!(!fixed.status.success());
    assert!(
        stderr(&fixed).contains("calls.timeout is fixed by profile marked"),
        "{}",
        stderr(&fixed)
    );
    for (setting, why) in [
        ("limits.claude.weekly_cap", "quota is never offered"),
        ("sandbox.home", "trust"),
        ("roles.senior.can", "commit or push"),
        ("tests.command", "not part of a profile"),
        ("workspace.path", "not part of a profile"),
    ] {
        let refused = fixture.roomia(&["profile", "set", setting, "1", "--reason", "x"])?;
        assert!(!refused.status.success(), "{setting}");
        assert!(
            stderr(&refused).contains(why),
            "{setting}: {}",
            stderr(&refused)
        );
    }
    // A bad value is refused by the room's readers; no reason, no change.
    let bad = fixture.roomia(&["profile", "set", "room.chairs", "0", "--reason", "x"])?;
    assert!(
        stderr(&bad).contains("chairs must be positive"),
        "{}",
        stderr(&bad)
    );
    let silent = fixture.roomia(&["profile", "set", "room.chairs", "3", "--reason", " "])?;
    assert!(
        stderr(&silent).contains("give a reason"),
        "{}",
        stderr(&silent)
    );
    // A called agent may not change the room.
    let agent = fixture.run(
        &["profile", "set", "room.chairs", "3", "--reason", "x"],
        &[("ROOMIA_ROLE", "junior")],
        None,
    )?;
    assert!(
        stderr(&agent).contains("only the room's leader"),
        "{}",
        stderr(&agent)
    );
    assert_eq!(fs::read_to_string(room.join("room.toml"))?, config);
    assert_eq!(fs::read_to_string(room.join("profile-changes.jsonl"))?, log);
    assert_eq!(fs::read_to_string(&profile_file)?, MARKED);
    Ok(())
}

#[test]
fn a_room_that_differs_shows_custom_keeps_the_difference_and_goes_back() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.profile("marked", MARKED)?;
    let created = fixture.roomia(&["init", "marked"])?;
    assert!(created.status.success(), "{}", stderr(&created));
    let room = fixture.room();
    let path = room.join("room.toml");
    let original = fs::read_to_string(&path)?;
    let set = fixture.roomia(&["profile", "set", "room.chairs", "5", "--reason", "more"])?;
    assert!(set.status.success(), "{}", stderr(&set));
    // The user changes a fixed setting by hand and adds [tests], which the room owns.
    let text = fs::read_to_string(&path)?.replace("timeout = \"5m\"", "timeout = \"20m\"");
    fs::write(&path, format!("{text}\n[tests]\ncommand = \"true\"\n"))?;

    let diff = fixture.roomia(&["profile", "diff"])?;
    assert!(diff.status.success(), "{}", stderr(&diff));
    let shown = stdout(&diff);
    assert!(shown.starts_with("profile marked (custom)"), "{shown}");
    assert!(
        shown.contains("calls.timeout: \"20m\" here, \"5m\" in the profile"),
        "{shown}"
    );
    assert!(
        !shown.contains("tests.command"),
        "[tests] belongs to the room: {shown}"
    );
    assert!(shown.contains("room.chairs: 5 here"), "{shown}");
    let file = fs::read_to_string(room.join("profile-custom.toml"))?;
    assert!(file.contains("profile = \"marked\""), "{file}");
    assert!(file.contains("[calls]\ntimeout = \"20m\""), "{file}");
    assert!(!file.contains("chairs"), "only fixed differences: {file}");
    assert!(
        !file.contains("tests"),
        "[tests] is not a difference: {file}"
    );

    let reset = fixture.roomia(&["profile", "reset"])?;
    assert!(reset.status.success(), "{}", stderr(&reset));
    assert!(stdout(&reset).contains("follows profile marked again"));
    assert!(!room.join("profile-custom.toml").exists());
    let after = fs::read_to_string(&path)?;
    assert!(
        after.contains("command = \"true\""),
        "reset keeps the room's [tests]: {after}"
    );
    assert!(after.contains("[profile]\nname = \"marked\""), "{after}");
    assert_eq!(roomia_core::call_policy::RoomPolicy::load(&room)?.chairs, 2);
    let _ = original;
    let diff = fixture.roomia(&["profile", "diff"])?;
    assert!(
        stdout(&diff).contains("matches its profile"),
        "{}",
        stdout(&diff)
    );
    assert_eq!(
        fs::read_to_string(fixture.config().join("profiles/marked.toml"))?,
        MARKED
    );
    let log = fs::read_to_string(room.join("profile-changes.jsonl"))?;
    assert_eq!(log.lines().count(), 3, "{log}");
    assert!(log.contains("back to profile marked"), "{log}");
    Ok(())
}

#[test]
fn mcp_profile_change_and_room_status() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.profile("marked", MARKED)?;
    let created = fixture.roomia(&["init", "marked"])?;
    assert!(created.status.success(), "{}", stderr(&created));
    let call = |id: u32, name: &str, arguments: serde_json::Value| {
        serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}})
        .to_string()
    };
    let input = [
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "clientInfo": {"name": "claude-code"}}})
        .to_string(),
        call(
            2,
            "profile_change",
            serde_json::json!({"setting": "room.chairs", "value": 3, "reason": "small job"}),
        ),
        call(
            3,
            "profile_change",
            serde_json::json!({"setting": "calls.timeout", "value": "1m", "reason": "x"}),
        ),
    ];
    // Tool calls run concurrently, so room_status goes in a second session.
    let status = [
        input[0].clone(),
        call(4, "room_status", serde_json::json!({"compact": true})),
    ];
    let mut replies: Vec<serde_json::Value> = Vec::new();
    for session in [&input[..], &status[..]] {
        let input = format!("{}\n", session.join("\n"));
        let output = fixture.run(&["mcp"], &[], Some(&input))?;
        assert!(output.status.success(), "{}", stderr(&output));
        for line in stdout(&output).lines() {
            replies.push(serde_json::from_str(line)?);
        }
    }
    let reply = |id: u32| {
        replies
            .iter()
            .find(|reply| reply["id"] == id)
            .unwrap_or_else(|| panic!("no reply {id}"))
    };
    let text = |id: u32| {
        reply(id)["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
    };
    assert_eq!(reply(2)["result"]["isError"], false, "{}", text(2));
    let changed: serde_json::Value = serde_json::from_str(text(2))?;
    assert_eq!(changed["changed"]["to"], 3);
    assert_eq!(changed["changed"]["by"], "leader (claude-code)");
    assert_eq!(reply(3)["result"]["isError"], true);
    assert!(
        text(3).contains("calls.timeout is fixed by profile marked"),
        "{}",
        text(3)
    );
    let status: serde_json::Value = serde_json::from_str(text(4))?;
    assert_eq!(status["profile"]["label"], "profile marked", "{status}");
    assert_eq!(
        status["profile"]["leader_may_change"],
        serde_json::json!(["room.chairs"])
    );
    assert_eq!(
        status["profile"]["changed_by_leader"],
        serde_json::json!(["room.chairs"])
    );
    assert_eq!(status["chairs"], 3);
    Ok(())
}

/// Every file and folder under `root` with its size, to prove a command wrote nothing.
fn tree(root: &Path) -> Result<Vec<(PathBuf, u64)>> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                pending.push(path.clone());
            }
            found.push((path, meta.len()));
        }
    }
    found.sort();
    Ok(found)
}

#[test]
fn profile_check_answers_file_valid_and_ready_here_separately() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.install("codex")?;
    fixture.profile("solo", "agents = [\"codex\"]\n")?;
    let before = tree(fixture.home())?;
    let output = fixture.roomia(&["profile", "check", "solo"])?;
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("file valid: yes"), "{text}");
    assert!(text.contains("ready here: yes"), "{text}");
    assert_eq!(before, tree(fixture.home())?, "check wrote a file");

    // The built-in standard needs no installed agent.
    let standard = fixture.roomia(&["profile", "check", "standard"])?;
    assert!(standard.status.success(), "{}", stderr(&standard));

    // Valid file, agent missing: only "ready here" fails, with what to do.
    fixture.profile("needs-claude", "agents = [\"claude\"]\n")?;
    let output = fixture.roomia(&["profile", "check", "needs-claude"])?;
    assert!(!output.status.success());
    let text = stdout(&output);
    assert!(text.contains("file valid: yes"), "{text}");
    assert!(text.contains("ready here: NO"), "{text}");
    assert!(text.contains("claude, which is not installed"), "{text}");
    assert!(text.contains("Install it, or remove claude"), "{text}");
    let error = stderr(&output);
    assert!(error.contains("ready here failed"), "{error}");
    assert!(!error.contains("file valid failed"), "{error}");

    // An account that does not exist is also "ready here", not "file valid".
    fixture.profile("acct", "agents = [\"claude7\"]\n")?;
    let output = fixture.roomia(&["profile", "check", "acct"])?;
    assert!(!output.status.success());
    let text = stdout(&output);
    assert!(text.contains("file valid: yes"), "{text}");
    assert!(
        text.contains("ready here: NO") && text.contains("roomia account add"),
        "{text}"
    );
    Ok(())
}

#[test]
fn profile_check_reports_a_bad_file_with_its_line_and_does_not_check_readiness() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.profile("syntax", "description = \"ok\"\nagents = [\n")?;
    fixture.profile("typo", "description = \"ok\"\nbogus = 1\n")?;
    let before = tree(fixture.home())?;
    let output = fixture.roomia(&["profile", "check", "syntax"])?;
    assert!(!output.status.success());
    let text = stdout(&output);
    assert!(text.contains("file valid: NO"), "{text}");
    assert!(text.contains("line 3") || text.contains("line 2"), "{text}");
    assert!(text.contains("ready here: not checked"), "{text}");
    let error = stderr(&output);
    assert!(error.contains("file valid failed"), "{error}");
    assert!(error.contains("did not fall back"), "{error}");

    let output = fixture.roomia(&["profile", "check", "typo"])?;
    assert!(!output.status.success());
    assert!(stdout(&output).contains("bogus"), "{}", stdout(&output));

    let output = fixture.roomia(&["profile", "check", "nope"])?;
    assert!(!output.status.success());
    let text = stdout(&output);
    assert!(text.contains("no profile named nope"), "{text}");
    assert!(text.contains("create or edit"), "{text}");
    assert_eq!(before, tree(fixture.home())?, "check wrote a file");
    Ok(())
}

#[test]
fn profile_check_probes_a_login_without_writing_the_status_cache() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.profile("cursor-room", "agents = [\"cursor\"]\n")?;
    let bin = fixture.home().join("bin/agent");
    // `agent status` exits 1: installed but logged out.
    fs::write(&bin, "#!/bin/sh\nexit 1\n")?;
    roomia_core::make_test_program(&bin)?;
    let before = tree(fixture.home())?;
    let output = fixture.roomia(&["profile", "check", "cursor-room"])?;
    assert!(!output.status.success());
    let text = stdout(&output);
    assert!(text.contains("file valid: yes"), "{text}");
    assert!(text.contains("not logged in"), "{text}");
    assert_eq!(
        before,
        tree(fixture.home())?,
        "check wrote the status cache"
    );

    // Logged in now: the probe runs again instead of reusing an answer.
    fs::write(&bin, "#!/bin/sh\nexit 0\n")?;
    let output = fixture.roomia(&["profile", "check", "cursor-room"])?;
    assert!(output.status.success(), "{}", stdout(&output));
    assert_eq!(
        before,
        tree(fixture.home())?,
        "check wrote the status cache"
    );
    Ok(())
}

#[test]
fn a_broken_profile_never_falls_back_and_the_cli_says_what_it_did() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.profile("broken", "[limits.claude]\nweekly_cap = 200\n")?;
    let init = fixture.roomia(&["init", "broken"])?;
    assert!(!init.status.success());
    let error = stderr(&init);
    assert!(error.contains("1 to 100"), "{error}");
    assert!(error.contains("no room was created"), "{error}");
    assert!(error.contains("did not fall back"), "{error}");
    assert!(error.contains("roomia profile check broken"), "{error}");
    assert!(!fixture.room().exists());

    let show = fixture.roomia(&["profile", "show", "broken"])?;
    assert!(!show.status.success());
    let error = stderr(&show);
    assert!(error.contains("1 to 100"), "{error}");
    assert!(error.contains("did not change it or fall back"), "{error}");

    // A room whose profile later breaks refuses, with the reason and what roomia did.
    fixture.profile("fine", "description = \"ok\"\n")?;
    let created = fixture.roomia(&["init", "fine"])?;
    assert!(created.status.success(), "{}", stderr(&created));
    fixture.profile("fine", "description = \"ok\"\nbogus = 1\n")?;
    for command in [&["mcp"][..], &["profile", "reset"]] {
        let output = fixture.roomia(command)?;
        assert!(!output.status.success(), "{command:?} went on");
        let error = stderr(&output);
        assert!(error.contains("bogus"), "{command:?}: {error}");
        assert!(error.contains("did not fall back"), "{command:?}: {error}");
    }
    Ok(())
}

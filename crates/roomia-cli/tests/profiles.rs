//! Room profiles (#67 part 1): `roomia profile list/show`, `roomia init [NAME]` and the check
//! that keeps an invalid room from starting.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use anyhow::Result;
use roomia_core::{room::Room, route::Settings};

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
        fs::create_dir_all(dir.path().join("bin"))?;
        fs::create_dir_all(dir.path().join("project"))?;
        fs::create_dir_all(dir.path().join(".config/roomia/profiles"))?;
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
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    fn roomia(&self, args: &[&str]) -> Result<Output> {
        let home = self.home();
        Ok(Command::new(env!("CARGO_BIN_EXE_roomia"))
            .env_clear()
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("PATH", home.join("bin"))
            .current_dir(self.project())
            .stdin(Stdio::null())
            .args(args)
            .output()?)
    }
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
    let legacy = Room::init(fixture.home().join("legacy"))?;
    assert_eq!(
        fs::read_to_string(room.join("routing.toml"))?,
        fs::read_to_string(legacy.path().join("routing.toml"))?
    );
    assert_eq!(
        Room::open(&room)?.workspace(),
        fixture.project().canonicalize()?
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
         [routing.codex]\nmodel = \"gpt-test\"\n",
    )?;
    fs::write(
        fixture.home().join(".config/roomia/config.toml"),
        "[profile]\ndefault = \"small\"\n",
    )?;
    let output = fixture.roomia(&["init"])?;
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("with profile small"));
    let room = fixture.room();
    let config = fs::read_to_string(room.join("room.toml"))?;
    assert!(config.contains("name = \"small\""), "{config}");
    assert!(config.contains("[room]\nchairs = 2\n"), "{config}");
    let routing = fs::read_to_string(room.join("routing.toml"))?;
    let settings = Settings::parse_at(&routing, &room)?;
    assert_eq!(settings.model("codex"), Some("gpt-test"));
    assert_eq!(table(&routing, "claude"), ["enabled = false"]);
    assert!(table(&routing, "codex").contains(&"model = \"gpt-test\"".to_owned()));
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
    let path = fixture.room().join("room.toml");
    let config = fs::read_to_string(&path)?;
    fs::write(&path, format!("{config}\n[calls]\ntimeot = \"5m\"\n"))?;
    for command in [&["mcp"][..], &["worker", "--once"]] {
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
    Room::init(fixture.room())?;
    let output = fixture.roomia(&["mcp"])?;
    assert!(output.status.success(), "{}", stderr(&output));
    Ok(())
}

#[test]
fn profile_list_and_show() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.profile("mine", "description = \"my room\"\n[room]\nchairs = 3\n")?;
    fixture.profile("broken", "[limits.claude]\nweekly_cap = 50\n")?;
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
    assert!(line("broken").contains("quota is not part"), "{text}");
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
    assert!(stdout(&copy).contains("[routing.opencode]"));

    let broken = fixture.roomia(&["profile", "show", "broken"])?;
    assert!(!broken.status.success());
    assert!(stdout(&broken).contains("[limits.claude]"));
    assert!(
        stderr(&broken).contains("quota is not part"),
        "{}",
        stderr(&broken)
    );
    Ok(())
}

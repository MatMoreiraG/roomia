//! `roomia lead NAME` for each leader CLI, against fake executables that record their arguments
//! and environment.

use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

use anyhow::Result;
use roomia_core::room::Room;
use serde_json::{Value, json};

mod terminal;
use terminal::terminal_output;

struct Fixture {
    dir: tempfile::TempDir,
    room: Room,
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
        let room = Room::init(dir.path().join("room"))?;
        Ok(Self { dir, room })
    }

    fn home(&self) -> &Path {
        self.dir.path()
    }

    /// A fake `cli` that writes its arguments (one per line) and environment next to it.
    fn fake(&self, cli: &str) -> Result<()> {
        let path = self.home().join(cli);
        fs::write(
            &path,
            format!(
                "#!/bin/sh\nfor arg do printf '%s\\n' \"$arg\"; done > \"$HOME/{cli}.args\"\n\
                 /usr/bin/env > \"$HOME/{cli}.env\"\n"
            ),
        )?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    fn lead(&self, cli: &str, extra: &[&str]) -> Command {
        let home = self.home();
        let mut command = Command::new(env!("CARGO_BIN_EXE_roomia"));
        command
            .env_clear()
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("PATH", home)
            .env(
                format!("ROOMIA_ACCOUNT_CLI_{}", cli.to_uppercase()),
                home.join(cli),
            )
            .current_dir(home)
            .arg("--room")
            .arg(self.room.path())
            .args(["lead", cli]);
        if !extra.is_empty() {
            command.arg("--").args(extra);
        }
        command
    }

    fn args(&self, cli: &str) -> Vec<String> {
        fs::read_to_string(self.home().join(format!("{cli}.args")))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn env(&self, cli: &str) -> Vec<(String, String)> {
        fs::read_to_string(self.home().join(format!("{cli}.env")))
            .unwrap()
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect()
    }

    fn var(&self, cli: &str, key: &str) -> Option<String> {
        self.env(cli)
            .into_iter()
            .find_map(|(name, value)| (name == key).then_some(value))
    }

    fn room_path(&self) -> String {
        self.room
            .path()
            .canonicalize()
            .unwrap()
            .display()
            .to_string()
    }
}

fn run(command: &mut Command) -> Result<std::process::Output> {
    let output = terminal_output(command)?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

#[test]
fn claude_lead_enables_the_roomia_channel_and_keeps_older_clis_working() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.fake("claude")?;
    let executable = fixture.home().join("claude");
    let script = fs::read_to_string(&executable)?;
    fs::write(
        &executable,
        script.replacen(
            "#!/bin/sh\n",
            r#"#!/bin/sh
if [ "$1" = --version ]; then
    printf '%s (Claude Code)\n' "$FAKE_CLAUDE_VERSION"
    exit 0
fi
"#,
            1,
        ),
    )?;
    let mut enabled = fixture.lead("claude", &["an initial prompt"]);
    enabled.env("FAKE_CLAUDE_VERSION", "2.1.80");
    run(&mut enabled)?;
    let args = fixture.args("claude");
    assert_eq!(
        &args[..3],
        [
            "--dangerously-load-development-channels",
            "server:roomia",
            "--mcp-config"
        ]
    );
    let config: Value = serde_json::from_str(&args[3])?;
    assert_eq!(
        config["mcpServers"]["roomia"]["args"],
        json!(["--room", fixture.room_path(), "mcp", "--claude-channel"])
    );
    assert_eq!(args[4], "an initial prompt");

    let config = fixture.room.path().join("room.toml");
    for (version, flag, setting) in [
        ("2.1.79", false, true),
        ("unknown", false, true),
        ("2.1.337", true, true),
        ("2.1.337", false, false),
    ] {
        fs::write(&config, format!("[on_finish]\nchannel = {setting}\n"))?;
        let mut command = fixture.lead("claude", &[]);
        command.env("FAKE_CLAUDE_VERSION", version);
        if flag {
            command.arg("--no-job-notifications");
        }
        run(&mut command)?;
        let args = fixture.args("claude");
        assert_eq!(args[0], "--mcp-config");
        let servers: Value = serde_json::from_str(&args[1])?;
        assert_eq!(
            servers["mcpServers"]["roomia"]["args"],
            json!(["--room", fixture.room_path(), "mcp"])
        );
        assert_eq!(args.len(), 2);
    }
    Ok(())
}

#[test]
fn opencode_leads_with_roomia_in_its_config_content_and_keeps_its_own_environment() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.fake("opencode")?;
    run(fixture
        .lead("opencode", &["--model", "x/y"])
        .env(
            "OPENCODE_CONFIG_CONTENT",
            r#"{"theme":"dark","mcp":{"other":{}}}"#,
        )
        .env("OPENAI_API_KEY", "provider-key"))?;
    assert_eq!(fixture.args("opencode"), ["--model", "x/y"]);
    let config: Value =
        serde_json::from_str(&fixture.var("opencode", "OPENCODE_CONFIG_CONTENT").unwrap())?;
    assert_eq!(config["theme"], "dark");
    assert!(config["mcp"]["other"].is_object());
    let server = &config["mcp"]["roomia"];
    assert_eq!(server["type"], "local");
    assert_eq!(server["enabled"], true);
    assert_eq!(
        server["command"],
        json!([
            env!("CARGO_BIN_EXE_roomia"),
            "--room",
            fixture.room_path(),
            "mcp"
        ])
    );
    assert_eq!(server["environment"]["ROOMIA_LEADER"], "opencode");
    assert_eq!(
        fixture.var("opencode", "ROOMIA_LEADER").as_deref(),
        Some("opencode")
    );
    // Its provider keys are its own; no Claude or Codex conventions are applied.
    assert_eq!(
        fixture.var("opencode", "OPENAI_API_KEY").as_deref(),
        Some("provider-key")
    );
    for claude_only in ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "MCP_TOOL_TIMEOUT"] {
        assert_eq!(fixture.var("opencode", claude_only), None, "{claude_only}");
    }
    Ok(())
}

#[test]
fn copilot_leads_with_an_additional_mcp_config() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.fake("copilot")?;
    run(&mut fixture.lead("copilot", &["--resume"]))?;
    let args = fixture.args("copilot");
    assert_eq!(args[0], "--additional-mcp-config");
    assert_eq!(&args[2..], ["--resume"]);
    let servers: Value = serde_json::from_str(&args[1])?;
    let server = &servers["mcpServers"]["roomia"];
    assert_eq!(server["command"], env!("CARGO_BIN_EXE_roomia"));
    assert_eq!(
        server["args"],
        json!(["--room", fixture.room_path(), "mcp"])
    );
    assert_eq!(server["env"]["ROOMIA_LEADER"], "copilot");
    assert_eq!(
        fixture.var("copilot", "ROOMIA_LEADER").as_deref(),
        Some("copilot")
    );
    assert_eq!(fixture.var("copilot", "CLAUDE_CONFIG_DIR"), None);
    Ok(())
}

#[test]
fn agy_prints_its_one_time_mcp_setup_until_roomia_is_registered() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.fake("agy")?;
    let output = run(&mut fixture.lead("agy", &[]))?;
    assert!(!fixture.home().join("agy.args").exists(), "agy started");
    let stdout = String::from_utf8(output.stdout)?;
    let file = fixture.home().join(".gemini/config/mcp_config.json");
    assert!(stdout.contains(&file.display().to_string()), "{stdout}");
    let block: Value = serde_json::from_str(&stdout[stdout.find('{').unwrap()..])?;
    let server = &block["mcpServers"]["roomia"];
    assert_eq!(server["command"], env!("CARGO_BIN_EXE_roomia"));
    assert_eq!(
        server["args"],
        json!(["--room", fixture.room_path(), "mcp"])
    );
    assert_eq!(server["timeoutSeconds"], 660);
    assert_eq!(server["env"]["ROOMIA_LEADER"], "agy");
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains("agy was not started") && stderr.contains("`roomia lead agy` again"),
        "{stderr}"
    );

    // Once the printed block is in place, agy starts.
    fs::create_dir_all(file.parent().unwrap())?;
    fs::write(&file, block.to_string())?;
    run(&mut fixture.lead("agy", &["--conversation", "c1"]))?;
    assert_eq!(fixture.args("agy"), ["--conversation", "c1"]);
    assert_eq!(fixture.var("agy", "ROOMIA_LEADER").as_deref(), Some("agy"));
    assert_eq!(fixture.var("agy", "CLAUDE_CONFIG_DIR"), None);
    Ok(())
}

#[test]
fn an_unknown_leader_names_the_supported_clis() -> Result<()> {
    let fixture = Fixture::new()?;
    let output = terminal_output(&mut fixture.lead("nobody", &[]))?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains("claude, codex, opencode, copilot, agy"),
        "{stderr}"
    );
    Ok(())
}

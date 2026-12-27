//! `roomia lead NAME` for each leader CLI, against fake executables that record their arguments
//! and environment.

// The fake leaders are shell scripts, so these tests run on Unix only.
#![cfg(unix)]

use std::{fs, path::Path, process::Command};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use anyhow::{Context, Result};
use roomia_core::{TestStateHome, room::Room};
use serde_json::{Value, json};

#[cfg(unix)]
mod terminal;
#[cfg(unix)]
use terminal::terminal_output;

struct Fixture {
    dir: tempfile::TempDir,
    room: Room,
    /// Keeps in-process calls in the state folder `lead` gives the child.
    _state: TestStateHome,
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
        let state = TestStateHome::set(dir.path().join("state"));
        let room = Room::init(dir.path().join("room"))?;
        Ok(Self {
            dir,
            room,
            _state: state,
        })
    }

    fn home(&self) -> &Path {
        self.dir.path()
    }

    /// A fake `cli` that writes its arguments (one per line) and environment next to it.
    #[cfg(unix)]
    fn fake(&self, cli: &str) -> Result<()> {
        self.fake_with(cli, "")
    }

    #[cfg(unix)]
    fn fake_with(&self, cli: &str, script: &str) -> Result<()> {
        let path = self.home().join(cli);
        fs::write(
            &path,
            format!(
                "#!/bin/sh\nfor arg do printf '%s\\n' \"$arg\"; done > \"$HOME/{cli}.args\"\n\
                 /usr/bin/env > \"$HOME/{cli}.env\"\n{script}\n"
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
        self.args_of(&format!("{cli}.args"))
    }

    /// The arguments a fake wrote to `file`, one per line.
    fn args_of(&self, file: &str) -> Vec<String> {
        fs::read_to_string(self.home().join(file))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The arguments without the `--session-id UUID` roomia adds to a new session, checked.
    fn session_args(&self, cli: &str) -> Vec<String> {
        let mut args = self.args(cli);
        let ix = args
            .iter()
            .position(|arg| arg == "--session-id")
            .unwrap_or_else(|| panic!("no --session-id in {args:?}"));
        let id = args.remove(ix + 1);
        args.remove(ix);
        assert_eq!(id.len(), 36, "{id}");
        assert_eq!(id.matches('-').count(), 4, "{id}");
        args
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
        roomia_core::platform::os::fs::canonicalize(self.room.path())
            .unwrap()
            .display()
            .to_string()
    }
}

#[cfg(unix)]
fn run(command: &mut Command) -> Result<std::process::Output> {
    let output = terminal_output(command)?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

/// The fake `claude` answers `--version` and keeps one local-scope `roomia` entry per config dir
/// for `claude mcp get`, `add-json` and `remove`, and the `roomia-local` marketplace and one
/// local-scope installs (the folder and whether each is enabled) per config dir
/// for `claude plugin`, logging each `mcp` and `plugin` call with its folder and config dir to
/// `claude.mcp`. `FAKE_PLUGIN_FAIL=install` (or another `plugin` subcommand) makes that fail.
const FAKE_CLAUDE: &str = r##"#!/bin/sh
if [ "$1" = --version ]; then
    printf '%s (Claude Code)\n' "$FAKE_CLAUDE_VERSION"
    exit 0
fi
if [ "$1" = plugin ]; then
    PATH=/usr/bin:/bin
    printf '%s|%s|%s\n' "$PWD" "${CLAUDE_CONFIG_DIR-}" "$*" >> "$HOME/claude.mcp"
    config="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
    market="$config/marketplace-roomia-local"
    plugin="$config/plugin-roomia"
    cache="$config/plugins/cache/roomia-local/roomia/0.1.0"
    if [ "$FAKE_PLUGIN_FAIL" = "$2" ]; then
        echo 'plugin command failed' >&2
        exit 1
    fi
    case "$2" in
    marketplace)
        case "$3" in
        list)
            if [ -f "$market" ]; then
                printf '[{"name":"roomia-local","source":"directory","path":"%s"}]\n' "$(cat "$market")"
            else
                echo '[]'
            fi
            exit 0 ;;
        add)
            if [ ! -f "$4/.claude-plugin/marketplace.json" ] \
                || [ ! -f "$4/roomia/.claude-plugin/plugin.json" ]; then
                echo "no marketplace at $4" >&2
                exit 1
            fi
            if [ -f "$market" ]; then
                echo 'Marketplace roomia-local is already installed' >&2
                exit 1
            fi
            printf '%s' "$4" > "$market"
            exit 0 ;;
        esac ;;
    list)
        printf '['
        separator=
        for name in roomia roomia-channel; do
            entry="$config/plugin-$name"
            [ -f "$entry" ] || continue
            printf '%s{"id":"%s@roomia-local","scope":"local","projectPath":"%s","enabled":%s,"installPath":"%s"}' \
                "$separator" "$name" "$(sed -n 1p "$entry")" "$(sed -n 2p "$entry")" "$cache"
            separator=,
        done
        printf ']\n'
        exit 0 ;;
    install)
        [ "$3 $4 $5" = 'roomia@roomia-local --scope local' ] || exit 2
        if [ ! -f "$market" ]; then
            echo 'Marketplace roomia-local not found' >&2
            exit 1
        fi
        dir="$(cat "$market")"
        if [ ! -f "$dir/roomia/.claude-plugin/plugin.json" ] \
            || ! grep -q '"source": "./roomia"' "$dir/.claude-plugin/marketplace.json"; then
            echo 'Plugin roomia@roomia-local not found' >&2
            exit 1
        fi
        if [ -f "$plugin" ]; then
            echo 'Plugin roomia@roomia-local is already installed' >&2
            exit 1
        fi
        if [ ! -f "$cache/.claude-plugin/plugin.json" ]; then
            mkdir -p "$cache/.claude-plugin" || exit 1
            cp "$dir/roomia/.claude-plugin/plugin.json" "$cache/.claude-plugin/plugin.json" || exit 1
        fi
        printf '%s\ntrue\n' "$PWD" > "$plugin"
        exit 0 ;;
    enable|disable)
        [ "$4 $5" = '--scope local' ] || exit 2
        case "$3" in
        roomia@roomia-local) ;;
        roomia-channel@roomia-local) plugin="$config/plugin-roomia-channel" ;;
        *) exit 2 ;;
        esac
        [ -f "$plugin" ] || exit 1
        value=true
        [ "$2" = disable ] && value=false
        printf '%s\n%s\n' "$(sed -n 1p "$plugin")" "$value" > "$plugin.new"
        mv "$plugin.new" "$plugin"
        exit 0 ;;
    uninstall)
        [ "$3 $4 $5" = 'roomia-channel@roomia-local --scope local' ] || exit 2
        legacy="$config/plugin-roomia-channel"
        [ "$(sed -n 1p "$legacy")" = "$PWD" ] || exit 1
        rm "$legacy"
        exit $? ;;
    esac
    exit 2
fi
if [ "$1" = mcp ]; then
    PATH=/usr/bin:/bin
    printf '%s|%s|%s\n' "$PWD" "${CLAUDE_CONFIG_DIR-}" "$*" >> "$HOME/claude.mcp"
    entry="${CLAUDE_CONFIG_DIR:-$HOME/.claude}/local-roomia"
    case "$2" in
    get)
        if [ -f "$entry" ]; then
            printf 'roomia:\n  Scope: Local config (private to you in this project)\n'
            printf '  Status: ok\n  Type: stdio\n  Command: %s\n  Args: %s\n' \
                "$(sed 's/.*"command":"\([^"]*\)".*/\1/' "$entry")" \
                "$(sed 's/.*"args":\[\([^]]*\)\].*/\1/' "$entry" | tr -d '"' | tr , ' ')"
            printf '\nTo remove this server, run: claude mcp remove "roomia" -s local\n'
            exit 0
        fi
        echo 'No MCP server named "roomia". Configured servers: other' >&2
        exit 1 ;;
    remove)
        rm "$entry" || exit 1
        exit 0 ;;
    add-json)
        if [ "$FAKE_MCP_FAIL" = add ]; then
            echo 'could not write the config' >&2
            exit 1
        fi
        if [ -f "$entry" ]; then
            echo 'MCP server roomia already exists in local config' >&2
            exit 1
        fi
        printf '%s\n' "$6" > "$entry"
        exit 0 ;;
    esac
    exit 2
fi
"##;

struct Claude {
    fixture: Fixture,
    /// The folder the leader starts in.
    work: std::path::PathBuf,
    /// The leader's config dir.
    config: std::path::PathBuf,
}

impl Claude {
    fn new() -> Result<Self> {
        let fixture = Fixture::new()?;
        // The job notices are off by default; these tests are about the channel.
        let config = fixture.room.path().join("room.toml");
        let mut text = fs::read_to_string(&config).unwrap_or_default();
        text.push_str("\n[on_finish]\nchannel = true\n");
        fs::write(&config, text)?;
        fixture.fake("claude")?;
        let executable = fixture.home().join("claude");
        let script = fs::read_to_string(&executable)?;
        fs::write(&executable, script.replacen("#!/bin/sh\n", FAKE_CLAUDE, 1))?;
        let work = fixture.home().join("work");
        let config = fixture.home().join(".claude-lead");
        fs::create_dir_all(&work)?;
        fs::create_dir_all(&config)?;
        Ok(Self {
            fixture,
            work,
            config,
        })
    }

    fn lead(&self, version: &str, extra: &[&str]) -> Command {
        let mut command = self.fixture.lead("claude", extra);
        command
            .current_dir(&self.work)
            .env("ROOMIA_PRIMARY_CLAUDE_DIR", &self.config)
            .env("FAKE_CLAUDE_VERSION", version);
        command
    }

    fn entry_file(&self) -> std::path::PathBuf {
        self.config.join("local-roomia")
    }

    fn entry(&self) -> Option<Value> {
        let text = fs::read_to_string(self.entry_file()).ok()?;
        Some(serde_json::from_str(&text).unwrap())
    }

    /// `claude mcp` calls since the last one taken.
    fn mcp_calls(&self) -> Vec<String> {
        let log = self.fixture.home().join("claude.mcp");
        let text = fs::read_to_string(&log).unwrap_or_default();
        let _ = fs::remove_file(&log);
        let prefix = format!("{}|{}|", self.work.display(), self.config.display());
        text.lines()
            .map(|line| {
                line.strip_prefix(&prefix)
                    .unwrap_or_else(|| panic!("not in the leader's folder and config: {line}"))
                    .to_owned()
            })
            .collect()
    }

    /// The `--mcp-config` launch without notices.
    fn assert_plain_launch(&self) -> Result<()> {
        let args = self.fixture.session_args("claude");
        assert_eq!(args.len(), 2, "{args:?}");
        assert_eq!(args[0], "--mcp-config");
        let servers: Value = serde_json::from_str(&args[1])?;
        assert_eq!(
            servers["mcpServers"]["roomia"]["args"],
            json!(["--room", self.fixture.room_path(), "mcp"])
        );
        Ok(())
    }
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

const PLUGIN_CHANNEL: [&str; 2] = ["--channels", "plugin:roomia@roomia-local"];
const DEV_CHANNEL: [&str; 2] = ["--dangerously-load-development-channels", "server:roomia"];

#[cfg(unix)]
#[test]
fn claude_lead_installs_the_channel_plugin_in_local_scope_and_drops_the_old_entry() -> Result<()> {
    let claude = Claude::new()?;
    // An entry of ours left by an earlier roomia for another room.
    let old = json!({"type": "stdio", "command": env!("CARGO_BIN_EXE_roomia"),
        "args": ["--room", "/elsewhere/room", "mcp", "--claude-channel"]});
    fs::write(claude.entry_file(), old.to_string())?;
    let output = run(&mut claude.lead("2.1.341", &["an initial prompt"]))?;
    assert_eq!(stderr(&output), "");
    // No `--mcp-config`, so there is one roomia server: the plugin's. The channel option comes
    // last, where it cannot take the prompt as a channel name.
    let mut expected = vec!["an initial prompt"];
    expected.extend(PLUGIN_CHANNEL);
    assert_eq!(claude.fixture.session_args("claude"), expected);
    let var = |key| claude.fixture.var("claude", key);
    assert_eq!(var("ROOMIA_CHANNEL_ROOM"), Some(claude.fixture.room_path()));
    assert_eq!(var("ROOMIA_LEADER").as_deref(), Some("claude"));
    assert_eq!(var("ROOMIA_APP_RECORD").as_deref(), Some(""));
    // The plugin runs `roomia` from `PATH`, so this roomia's folder comes first.
    let exe_dir = Path::new(env!("CARGO_BIN_EXE_roomia")).parent().unwrap();
    let path = var("PATH").unwrap();
    assert_eq!(
        std::env::split_paths(&path).next().as_deref(),
        Some(exe_dir),
        "{path}"
    );
    // The marketplace is the repository's `channel-plugin`, written into roomia's data dir.
    let marketplace = claude
        .fixture
        .home()
        .join(".local/share/roomia/channel-plugin");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../channel-plugin");
    for file in [
        ".claude-plugin/marketplace.json",
        "roomia/.claude-plugin/plugin.json",
    ] {
        assert_eq!(
            fs::read_to_string(marketplace.join(file))?,
            fs::read_to_string(source.join(file))?,
            "{file}"
        );
    }
    assert_eq!(
        claude.mcp_calls(),
        [
            "plugin list --json".to_owned(),
            "plugin marketplace list --json".to_owned(),
            format!("plugin marketplace add {}", marketplace.display()),
            "plugin install roomia@roomia-local --scope local".to_owned(),
            "plugin list --json".to_owned(),
            "mcp get roomia".to_owned(),
            "mcp remove --scope local roomia".to_owned(),
        ]
    );
    assert_eq!(claude.entry(), None);
    // roomia writes nothing in the folder itself.
    assert_eq!(fs::read_dir(&claude.work)?.count(), 0);

    // Installed and enabled: one check each, and a `--` keeps its place.
    run(&mut claude.lead("2.1.341", &["--resume", "--", "-prompt"]))?;
    let mut expected = vec!["--resume"];
    expected.extend(PLUGIN_CHANNEL);
    expected.extend(["--", "-prompt"]);
    assert_eq!(claude.fixture.args("claude"), expected);
    assert_eq!(claude.mcp_calls(), ["plugin list --json", "mcp get roomia"]);

    // Without notices the plugin is disabled in this folder, so its server does not start
    // without a room; the next launch with notices enables it again.
    run(claude.lead("2.1.341", &[]).arg("--no-job-notifications"))?;
    claude.assert_plain_launch()?;
    assert_eq!(
        claude.mcp_calls(),
        [
            "mcp get roomia",
            "plugin list --json",
            "plugin disable roomia@roomia-local --scope local"
        ]
    );
    let output = run(&mut claude.lead("2.1.341", &[]))?;
    assert_eq!(stderr(&output), "");
    assert_eq!(claude.fixture.session_args("claude"), PLUGIN_CHANNEL);
    assert_eq!(
        claude.mcp_calls(),
        [
            "plugin list --json",
            "plugin enable roomia@roomia-local --scope local",
            "mcp get roomia"
        ]
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn claude_lead_refreshes_stale_plugin_files_and_keeps_current_mtimes() -> Result<()> {
    let claude = Claude::new()?;
    let cache = claude
        .config
        .join("plugins/cache/roomia-local/roomia/0.1.0/.claude-plugin/plugin.json");
    fs::create_dir_all(cache.parent().unwrap())?;
    fs::write(&cache, "stale cache")?;
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../channel-plugin/roomia/.claude-plugin/plugin.json");
    let expected = fs::read(source)?;

    let output = run(&mut claude.lead("2.1.341", &[]))?;
    assert_eq!(stderr(&output), "");
    assert_eq!(fs::read(&cache)?, expected);

    let marketplace = claude
        .fixture
        .home()
        .join(".local/share/roomia/channel-plugin");
    let plugin = marketplace.join("roomia/.claude-plugin/plugin.json");
    let manifest = marketplace.join(".claude-plugin/marketplace.json");
    fs::write(&cache, "stale again")?;
    fs::write(&plugin, "stale marketplace copy")?;
    fs::File::options()
        .write(true)
        .open(&manifest)?
        .set_modified(std::time::UNIX_EPOCH)?;
    let manifest_mtime = fs::metadata(&manifest)?.modified()?;

    let output = run(&mut claude.lead("2.1.341", &[]))?;
    assert_eq!(stderr(&output), "");
    assert_eq!(fs::read(&cache)?, expected);
    assert_eq!(fs::read(&plugin)?, expected);
    assert_eq!(fs::metadata(&manifest)?.modified()?, manifest_mtime);

    for path in [&cache, &plugin] {
        fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(std::time::UNIX_EPOCH)?;
    }
    let paths = [cache.as_path(), plugin.as_path(), manifest.as_path()];
    let mtime = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();
    let before = paths.map(mtime);
    let output = run(&mut claude.lead("2.1.341", &[]))?;
    assert_eq!(stderr(&output), "");
    assert_eq!(paths.map(mtime), before);
    Ok(())
}

#[cfg(unix)]
#[test]
fn claude_lead_migrates_the_legacy_channel_plugin_in_local_scope() -> Result<()> {
    let claude = Claude::new()?;
    let marketplace = claude
        .fixture
        .home()
        .join(".local/share/roomia/channel-plugin");
    fs::create_dir_all(marketplace.join(".claude-plugin"))?;
    fs::write(
        marketplace.join(".claude-plugin/marketplace.json"),
        r#"{"name":"roomia-local","plugins":[{"name":"roomia-channel","source":"./roomia-channel"}]}"#,
    )?;
    fs::write(
        claude.config.join("marketplace-roomia-local"),
        marketplace.to_str().unwrap(),
    )?;
    let legacy = claude.config.join("plugin-roomia-channel");
    let current = claude.config.join("plugin-roomia");
    let enabled = format!("{}\ntrue\n", claude.work.display());
    fs::write(&legacy, &enabled)?;

    let output = run(claude
        .lead("2.1.341", &[])
        .env("FAKE_PLUGIN_FAIL", "uninstall"))?;
    let message = stderr(&output);
    assert!(
        message.contains("plugin uninstall roomia-channel@roomia-local"),
        "{message}"
    );
    assert!(message.contains("development channel flag"), "{message}");
    assert_eq!(claude.fixture.session_args("claude"), DEV_CHANNEL);
    assert!(legacy.is_file());
    assert!(!current.exists());
    let calls = claude.mcp_calls();
    assert!(
        calls
            .iter()
            .all(|call| !call.starts_with("plugin install ")),
        "{calls:?}"
    );

    let output = run(&mut claude.lead("2.1.341", &[]))?;
    assert_eq!(stderr(&output), "");
    assert_eq!(claude.fixture.session_args("claude"), PLUGIN_CHANNEL);
    assert!(!legacy.exists());
    assert_eq!(fs::read_to_string(current)?, enabled);
    assert_eq!(
        claude.mcp_calls(),
        [
            "plugin list --json",
            "plugin uninstall roomia-channel@roomia-local --scope local",
            "plugin marketplace list --json",
            "plugin install roomia@roomia-local --scope local",
            "plugin list --json",
            "mcp get roomia",
            "mcp remove --scope local roomia",
        ]
    );
    assert_eq!(claude.entry(), None);
    Ok(())
}

#[cfg(unix)]
#[test]
fn claude_lead_falls_back_to_the_development_channel_when_the_plugin_fails() -> Result<()> {
    let claude = Claude::new()?;
    let output = run(claude
        .lead("2.1.341", &[])
        .env("FAKE_PLUGIN_FAIL", "install"))?;
    let message = stderr(&output);
    assert_eq!(message.trim().lines().count(), 1, "{message}");
    assert!(
        message.contains("could not set up the Roomia channel plugin")
            && message.contains("plugin command failed")
            && message.contains("development channel flag"),
        "{message}"
    );
    assert_eq!(claude.fixture.session_args("claude"), DEV_CHANNEL);
    assert_eq!(
        claude.fixture.var("claude", "ROOMIA_CHANNEL_ROOM"),
        None,
        "only the plugin reads the room from the environment"
    );
    assert!(claude.entry().is_some());
    let calls = claude.mcp_calls();
    assert_eq!(calls.len(), 6, "{calls:?}");
    assert_eq!(calls[3], "plugin install roomia@roomia-local --scope local");
    assert_eq!(calls[4], "mcp get roomia");
    assert!(calls[5].starts_with("mcp add-json --scope local roomia {"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn claude_lead_before_2_1_341_registers_the_channel_server_in_local_scope_and_replaces_a_stale_one()
-> Result<()> {
    let claude = Claude::new()?;
    let output = run(&mut claude.lead("2.1.337", &["an initial prompt"]))?;
    assert_eq!(stderr(&output), "");
    // No `--mcp-config`, so there is one `roomia` server: the registered one. The channel option
    // comes last, where it cannot take the prompt as a server name.
    assert_eq!(
        claude.fixture.session_args("claude"),
        [
            "an initial prompt",
            "--dangerously-load-development-channels",
            "server:roomia"
        ]
    );
    let entry = claude.entry().expect("registered");
    assert_eq!(entry["type"], "stdio");
    assert_eq!(entry["command"], env!("CARGO_BIN_EXE_roomia"));
    assert_eq!(
        entry["args"],
        json!([
            "--room",
            claude.fixture.room_path(),
            "mcp",
            "--claude-channel"
        ])
    );
    assert_eq!(entry["env"]["ROOMIA_LEADER"], "claude");
    let calls = claude.mcp_calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0], "mcp get roomia");
    assert!(calls[1].starts_with("mcp add-json --scope local roomia {"));
    // Nothing is written in the folder itself.
    assert_eq!(fs::read_dir(&claude.work)?.count(), 0);

    // An entry for another room is replaced on the next launch; a `--` keeps its place.
    let stale = entry
        .to_string()
        .replace(&claude.fixture.room_path(), "/elsewhere/room");
    fs::write(claude.entry_file(), stale)?;
    run(&mut claude.lead("2.1.337", &["--resume", "--", "-prompt"]))?;
    assert_eq!(
        claude.fixture.args("claude"),
        [
            "--resume",
            "--dangerously-load-development-channels",
            "server:roomia",
            "--",
            "-prompt"
        ]
    );
    assert_eq!(claude.entry(), Some(entry));
    let calls = claude.mcp_calls();
    assert_eq!(
        calls[..2],
        ["mcp get roomia", "mcp remove --scope local roomia"]
    );
    assert!(calls[2].starts_with("mcp add-json --scope local roomia {"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn claude_lead_keeps_a_foreign_roomia_entry_and_falls_back_on_failure() -> Result<()> {
    let claude = Claude::new()?;
    let foreign = r#"{"type":"stdio","command":"npx","args":["other-server"]}"#;
    fs::write(claude.entry_file(), foreign)?;
    let output = run(&mut claude.lead("2.1.337", &[]))?;
    assert_eq!(fs::read_to_string(claude.entry_file())?, foreign);
    claude.assert_plain_launch()?;
    let message = stderr(&output);
    assert_eq!(message.trim().lines().count(), 1, "{message}");
    assert!(
        message.contains("starting without job notices")
            && message.contains("not Roomia; it was left as it is"),
        "{message}"
    );
    assert_eq!(claude.mcp_calls(), ["mcp get roomia"]);

    // With notices off the foreign entry is not touched and nothing is said.
    let output = run(claude.lead("2.1.337", &[]).arg("--no-job-notifications"))?;
    assert_eq!(stderr(&output), "");
    assert_eq!(fs::read_to_string(claude.entry_file())?, foreign);
    claude.assert_plain_launch()?;

    fs::remove_file(claude.entry_file())?;
    let output = run(claude.lead("2.1.337", &[]).env("FAKE_MCP_FAIL", "add"))?;
    claude.assert_plain_launch()?;
    let message = stderr(&output);
    assert_eq!(message.trim().lines().count(), 1, "{message}");
    assert!(
        message.contains("starting without job notices")
            && message.contains("could not write the config"),
        "{message}"
    );
    assert_eq!(claude.entry(), None);
    Ok(())
}

#[cfg(unix)]
#[test]
fn claude_lead_without_notices_removes_a_leftover_channel_entry() -> Result<()> {
    let claude = Claude::new()?;
    run(&mut claude.lead("2.1.337", &[]))?;
    let registered = claude.entry().expect("registered");
    let config = claude.fixture.room.path().join("room.toml");
    for (version, flag, setting) in [
        ("2.1.79", false, true),
        ("unknown", false, true),
        ("2.1.337", true, true),
        ("2.1.337", false, false),
    ] {
        fs::write(claude.entry_file(), registered.to_string())?;
        fs::write(&config, format!("[on_finish]\nchannel = {setting}\n"))?;
        let mut command = claude.lead(version, &[]);
        if flag {
            command.arg("--no-job-notifications");
        }
        let output = run(&mut command)?;
        assert_eq!(stderr(&output), "", "{version} {flag} {setting}");
        claude.assert_plain_launch()?;
        assert_eq!(claude.entry(), None, "{version} {flag} {setting}");
        claude.mcp_calls();
        // Nothing left: one check each, no other change.
        run(claude.lead(version, &[]).arg("--no-job-notifications"))?;
        assert_eq!(claude.mcp_calls(), ["mcp get roomia", "plugin list --json"]);
    }

    // A roomia entry without the channel flag is the user's own and stays.
    let own = r#"{"type":"stdio","command":"/opt/roomia","args":["--room","/r","mcp"]}"#;
    fs::write(claude.entry_file(), own)?;
    run(claude.lead("2.1.337", &[]).arg("--no-job-notifications"))?;
    assert_eq!(fs::read_to_string(claude.entry_file())?, own);
    Ok(())
}

#[cfg(unix)]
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
    let run_id = fixture.var("opencode", "ROOMIA_LEADER_RUN").unwrap();
    assert_eq!(run_id.len(), 32);
    assert_eq!(server["environment"]["ROOMIA_LEADER_RUN"], run_id.as_str());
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

/// A fake `opencode` whose `serve` listens in name only: it records its call, says it is ready,
/// and ends when its stdin closes. A fake `curl` accepts every request.
#[cfg(unix)]
fn fake_opencode_server(fixture: &Fixture) -> Result<()> {
    fixture.fake_with(
        "opencode",
        r#"if [ "$1" = serve ]; then
  printf '%s\n' "$*" > "$HOME/serve.args"
  /usr/bin/env > "$HOME/serve.env"
  echo '{"url":"http://127.0.0.1"}'
  /bin/cat > /dev/null
  echo ended > "$HOME/serve.ended"
  exit
fi
[ -e "$HOME/serve.ended" ] || echo running > "$HOME/serve.seen""#,
    )?;
    fixture.fake_with("curl", "/bin/cat > \"$HOME/curl.stdin\"\nprintf '{}\\n200'")
}

#[cfg(unix)]
#[test]
fn opencode_leads_on_a_private_server_that_ends_with_it() -> Result<()> {
    let fixture = Fixture::new()?;
    fake_opencode_server(&fixture)?;
    let password = "handed-over-password";
    run(fixture
        .lead("opencode", &["--model", "x/y"])
        .env("ROOMIA_OPENCODE_SERVER_PORT", "43123")
        .env("ROOMIA_OPENCODE_SERVER_PASSWORD", password)
        .env("ROOMIA_OPENCODE_WAKE_STATUS", fixture.home().join("status")))?;

    let args = fixture.args("opencode");
    let session = args[1].clone();
    assert!(session.starts_with("ses_"), "{args:?}");
    let url = "http://127.0.0.1:43123";
    assert_eq!(
        args,
        ["--session", &session, "--server", url, "--model", "x/y"]
    );
    // The session exists before the TUI opens it, so a wake can arrive before the first prompt.
    let created = fixture.args("curl");
    assert!(created.contains(&format!(r#"{{"id":"{session}"}}"#)));
    assert_eq!(created.last().unwrap(), &format!("{url}/api/session"));

    let serve = fs::read_to_string(fixture.home().join("serve.args"))?;
    assert_eq!(serve, "serve --stdio --hostname 127.0.0.1 --port 43123\n");
    // The server runs the leader's shell and MCP servers, so it carries the run too.
    let run_id = fixture.var("serve", "ROOMIA_LEADER_RUN");
    assert!(run_id.is_some());
    assert_eq!(run_id, fixture.var("opencode", "ROOMIA_LEADER_RUN"));
    for cli in ["serve", "opencode"] {
        assert_eq!(
            fixture.var(cli, "OPENCODE_SERVER_PASSWORD").as_deref(),
            Some(password)
        );
        for handoff in ["PORT", "PASSWORD"] {
            let name = format!("ROOMIA_OPENCODE_SERVER_{handoff}");
            assert_eq!(fixture.var(cli, &name), None, "{cli} {name}");
        }
    }
    assert!(!serve.contains(password));
    assert!(!args.concat().contains(password));
    assert!(!created.concat().contains(password));

    assert!(fixture.home().join("serve.seen").exists());
    assert!(fixture.home().join("serve.ended").exists());
    assert!(!fixture.home().join("status").exists());
    // Nothing roomia keeps for the leader holds the password.
    let mut folders = vec![fixture.home().join("state")];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder)? {
            let path = entry?.path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let text = String::from_utf8_lossy(&fs::read(&path)?).into_owned();
                assert!(!text.contains(password), "{}", path.display());
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn opencode_resumes_on_the_private_server_with_one_session_flag() -> Result<()> {
    let fixture = Fixture::new()?;
    fake_opencode_server(&fixture)?;
    run(fixture.lead("opencode", &[]).args(["--resume", "ses_1"]))?;
    let args = fixture.args("opencode");
    assert_eq!(args[..3], ["--session", "ses_1", "--server"]);
    assert_eq!(args.len(), 4);
    // The session exists already.
    assert!(!fixture.home().join("curl.args").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn opencode_leads_as_before_when_its_server_cannot_start() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.fake("opencode")?;
    let status = fixture.home().join("status");
    run(fixture
        .lead("opencode", &["--model", "x/y"])
        .env("OPENCODE_SERVER_PASSWORD", "the-users-own")
        .env("ROOMIA_OPENCODE_SERVER_PORT", "43123")
        .env("ROOMIA_OPENCODE_SERVER_PASSWORD", "handed-over-password")
        .env("ROOMIA_OPENCODE_WAKE_STATUS", &status))?;
    assert_eq!(fixture.args("opencode"), ["--model", "x/y"]);
    assert_eq!(
        fixture
            .var("opencode", "OPENCODE_SERVER_PASSWORD")
            .as_deref(),
        Some("the-users-own")
    );
    let env = fs::read_to_string(fixture.home().join("opencode.env"))?;
    assert!(!env.contains("handed-over-password"));
    assert_eq!(
        fs::read_to_string(status)?,
        "OpenCode wake unavailable: opencode serve ended before it was ready"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn copilot_leads_with_an_additional_mcp_config() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.fake_with(
        "copilot",
        r#"/bin/cat "${COPILOT_CUSTOM_INSTRUCTIONS_DIRS##*,}/AGENTS.md" > "$HOME/startup.md""#,
    )?;
    let local_instructions = fixture.home().join("local-instructions");
    run(fixture
        .lead("copilot", &["--resume"])
        .env("COPILOT_CUSTOM_INSTRUCTIONS_DIRS", &local_instructions))?;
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
    let run_id = fixture.var("copilot", "ROOMIA_LEADER_RUN").unwrap();
    assert_eq!(run_id.len(), 32);
    assert_eq!(server["env"]["ROOMIA_LEADER_RUN"], run_id.as_str());
    assert_eq!(
        fixture.var("copilot", "ROOMIA_LEADER").as_deref(),
        Some("copilot")
    );
    assert_eq!(fixture.var("copilot", "CLAUDE_CONFIG_DIR"), None);
    let dirs = fixture
        .var("copilot", "COPILOT_CUSTOM_INSTRUCTIONS_DIRS")
        .unwrap();
    let (existing, temporary) = dirs.split_once(',').unwrap();
    assert_eq!(Path::new(existing), local_instructions);
    assert!(!Path::new(temporary).exists());
    let startup = fs::read_to_string(fixture.home().join("startup.md"))?;
    assert!(startup.contains("<roomia-leader-card>"));
    assert!(startup.contains("<roomia-agent-card name=\"codex\">"));
    Ok(())
}

/// The fake `agy` records an `mcp` call in `agy.mcp` (failing it when `agy.mcp.fail` exists), and
/// a launch in `agy.args`, `agy.env` and `startup.md`.
#[cfg(unix)]
const FAKE_AGY: &str = r#"#!/bin/sh
if [ "$1" = mcp ]; then
    for arg do printf '%s\n' "$arg"; done > "$HOME/agy.mcp"
    if [ -f "$HOME/agy.mcp.fail" ]; then
        echo 'agy could not add the server' >&2
        exit 3
    fi
    exit 0
fi
for arg do printf '%s\n' "$arg"; done > "$HOME/agy.args"
/usr/bin/env > "$HOME/agy.env"
/bin/cat "$2"/.agents/rules/*.md > "$HOME/startup.md"
"#;

/// The `ROOMIA_LEADER_RUN` of an `agy mcp add` call, after checking the rest of the call.
#[cfg(unix)]
fn agy_registered_run(fixture: &Fixture) -> Result<String> {
    let mut args = fixture.args_of("agy.mcp");
    assert_eq!(args[..2], ["mcp", "add"]);
    let name = args
        .iter()
        .position(|arg| arg == "roomia")
        .context("no server name")?;
    let server = args.split_off(name);
    assert_eq!(
        server,
        [
            "roomia",
            "--",
            env!("CARGO_BIN_EXE_roomia"),
            "--room",
            &fixture.room_path(),
            "mcp"
        ]
    );
    let flags = &args[2..];
    assert_eq!(flags.len(), 6, "{flags:?}");
    assert_eq!(
        [&flags[0], &flags[2], &flags[4]],
        ["--env", "--env", "--env"]
    );
    let env = [flags[1].as_str(), flags[3].as_str(), flags[5].as_str()];
    assert!(env.contains(&"ROOMIA_LEADER=agy"), "{env:?}");
    assert!(env.contains(&"ROOMIA_CLIENT_CALL_SECONDS=180"), "{env:?}");
    let run = env
        .iter()
        .find_map(|pair| pair.strip_prefix("ROOMIA_LEADER_RUN="))
        .context("missing ROOMIA_LEADER_RUN")?;
    assert_eq!(run.len(), 32);
    Ok(run.to_owned())
}

#[cfg(unix)]
#[test]
fn agy_registers_roomia_with_mcp_add_before_starting() -> Result<()> {
    let fixture = Fixture::new()?;
    let agy = fixture.home().join("agy");
    fs::write(&agy, FAKE_AGY)?;
    fs::set_permissions(&agy, fs::Permissions::from_mode(0o755))?;
    // agy's own config, which roomia must neither parse nor write.
    let file = fixture.home().join(".gemini/config/mcp_config.json");
    fs::create_dir_all(file.parent().unwrap())?;
    fs::write(&file, b"{")?;

    run(&mut fixture.lead("agy", &[]))?;
    assert!(
        fixture.home().join("agy.args").exists(),
        "agy did not start"
    );
    let first_run = agy_registered_run(&fixture)?;

    run(&mut fixture.lead("agy", &["--conversation", "c1"]))?;
    assert_ne!(agy_registered_run(&fixture)?, first_run);
    let args = fixture.args("agy");
    assert_eq!(args[0], "--add-dir");
    assert!(!Path::new(&args[1]).exists());
    assert_eq!(args[2..], ["--conversation", "c1"]);
    let startup = fs::read_to_string(fixture.home().join("startup.md"))?;
    assert!(startup.contains("trigger: always_on"));
    assert!(startup.contains("<roomia-leader-card>"));
    assert!(startup.contains("<roomia-agent-card name=\"codex\">"));
    assert_eq!(fixture.var("agy", "ROOMIA_LEADER").as_deref(), Some("agy"));
    assert_eq!(fixture.var("agy", "CLAUDE_CONFIG_DIR"), None);
    assert_eq!(fs::read(&file)?, b"{");

    // A failing `mcp add`, then no agy at all: agy does not start and the command is shown.
    fs::remove_file(fixture.home().join("agy.args"))?;
    fs::write(fixture.home().join("agy.mcp.fail"), b"")?;
    for missing in [false, true] {
        if missing {
            fs::remove_file(&agy)?;
        }
        let output = terminal_output(&mut fixture.lead("agy", &[]))?;
        assert!(!output.status.success());
        let stderr = String::from_utf8(output.stderr)?;
        assert!(stderr.contains("run it by hand"), "{stderr}");
        assert!(stderr.contains(" mcp add --env "), "{stderr}");
        assert!(stderr.contains("ROOMIA_LEADER=agy"), "{stderr}");
        assert!(
            stderr.contains("ROOMIA_CLIENT_CALL_SECONDS=180"),
            "{stderr}"
        );
        assert!(stderr.contains(" roomia -- "), "{stderr}");
        assert!(!fixture.home().join("agy.args").exists());
    }
    assert_eq!(fs::read(&file)?, b"{");
    Ok(())
}

#[cfg(unix)]
#[test]
fn devin_leads_in_process_and_refuses_fork() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.fake("devin")?;
    run(fixture
        .lead("devin", &["--model", "swe-2-flash"])
        .env("DEVIN_API_KEY", "provider-key"))?;
    assert_eq!(
        fixture.args("devin"),
        ["--process-model", "in-process", "--model", "swe-2-flash"]
    );
    assert_eq!(
        fixture.var("devin", "ROOMIA_LEADER").as_deref(),
        Some("devin")
    );
    assert_eq!(
        fixture.var("devin", "DEVIN_API_KEY").as_deref(),
        Some("provider-key")
    );
    for other in ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "MCP_TOOL_TIMEOUT"] {
        assert_eq!(fixture.var("devin", other), None, "{other}");
    }

    run(fixture
        .lead("devin", &[])
        .args(["--resume", "marked-article"]))?;
    assert_eq!(
        fixture.args("devin"),
        [
            "--process-model",
            "in-process",
            "--resume",
            "marked-article"
        ]
    );

    let mut fork = fixture.lead("devin", &[]);
    fork.args(["--resume", "marked-article", "--fork"]);
    let output = terminal_output(&mut fork)?;
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("no option to branch"),
        "{}",
        stderr(&output)
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn an_unknown_leader_names_the_supported_clis() -> Result<()> {
    let fixture = Fixture::new()?;
    let output = terminal_output(&mut fixture.lead("nobody", &[]))?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains("claude, codex, opencode, copilot, agy, devin"),
        "{stderr}"
    );
    Ok(())
}

/// A fake `copilot` that records its arguments, run id and process id, waits for its leader
/// record and copies it, then exits 3. With `MODE=term` it asks its parent (`roomia lead`) to
/// end, expects the `SIGTERM` passed on to it, and exits 7.
const FAKE_RECORDED: &str = r#"#!/bin/sh
for arg do printf '%s\n' "$arg"; done > "$HOME/copilot.args"
printf '%s\n' "$ROOMIA_LEADER_RUN" > "$HOME/copilot.run"
printf '%s\n' "$$" > "$HOME/copilot.pid"
i=0
while [ $i -lt 200 ]; do
    for f in "$XDG_STATE_HOME"/roomia/leaders/*.json; do
        if [ -e "$f" ]; then /bin/cp "$f" "$HOME/record.json"; break 2; fi
    done
    /bin/sleep 0.05
    i=$((i + 1))
done
for f in "$XDG_STATE_HOME"/roomia/leaders/last/*/*.json; do
    if [ -e "$f" ]; then /bin/cp "$f" "$HOME/last-while-running.json"; break; fi
done
if [ "$MODE" = term ]; then
    trap 'echo passed-on > "$HOME/term"; exit 7' TERM
    kill -TERM "$PPID"
    i=0
    while [ $i -lt 100 ]; do /bin/sleep 0.05; i=$((i + 1)); done
    exit 9
fi
exit 3
"#;

impl Fixture {
    #[cfg(unix)]
    fn fake_recorded(&self) -> Result<()> {
        let path = self.home().join("copilot");
        fs::write(&path, FAKE_RECORDED)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    fn leader_records(&self) -> Vec<std::path::PathBuf> {
        fs::read_dir(self.home().join("state/roomia/leaders"))
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect()
    }

    fn line(&self, name: &str) -> String {
        fs::read_to_string(self.home().join(name))
            .unwrap()
            .trim()
            .to_owned()
    }
}

#[cfg(unix)]
#[test]
fn lead_records_the_running_leader_and_removes_the_record_when_it_exits() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.fake_recorded()?;
    // A stale record from a leader that is gone is removed at the next launch.
    let leaders = fixture.home().join("state/roomia/leaders");
    fs::create_dir_all(&leaders)?;
    let stale = leaders.join("stale.json");
    fs::write(
        &stale,
        json!({
            "room": fixture.room_path(), "account": "copilot", "program": "copilot",
            "pid": u32::MAX - 1, "birth": 1, "wrapper": 1, "run": "gone",
            "workspace": "/", "started": "2026-12-01T00:00:00Z",
        })
        .to_string(),
    )?;
    let output = terminal_output(&mut fixture.lead("copilot", &[]))?;
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    assert!(!stale.exists(), "the stale record was not removed");

    let record: Value =
        serde_json::from_str(&fs::read_to_string(fixture.home().join("record.json"))?)?;
    let args = fixture.args("copilot");
    let session = &args[args.iter().position(|arg| arg == "--session-id").unwrap() + 1];
    assert_eq!(record["room"], fixture.room_path());
    assert_eq!(record["account"], "copilot");
    assert_eq!(record["program"], "copilot");
    assert_eq!(record["pid"].to_string(), fixture.line("copilot.pid"));
    assert_eq!(record["run"], fixture.line("copilot.run"));
    assert_eq!(record["session"], session.as_str());
    assert!(record["birth"].as_u64().is_some());
    assert_eq!(record["workspace"], fixture.home().display().to_string());
    assert!(fixture.leader_records().is_empty(), "record left behind");
    let saved_while_running: Value = serde_json::from_str(&fs::read_to_string(
        fixture.home().join("last-while-running.json"),
    )?)?;
    assert_eq!(saved_while_running["session"], session.as_str());
    let saved = roomia_core::leaders::last_session(&leaders, fixture.room.path()).unwrap();
    assert_eq!(saved.session.as_deref(), Some(session.as_str()));
    assert_eq!(saved.workspace, fixture.home());
    Ok(())
}

#[cfg(unix)]
#[test]
fn lead_passes_a_terminate_signal_on_to_the_leader_and_still_removes_its_record() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.fake_recorded()?;
    let output = terminal_output(fixture.lead("copilot", &[]).env("MODE", "term"))?;
    assert_eq!(output.status.code(), Some(7), "{}", stderr(&output));
    assert_eq!(fixture.line("term"), "passed-on");
    assert!(fixture.home().join("record.json").exists());
    assert!(fixture.leader_records().is_empty(), "record left behind");
    Ok(())
}

#[cfg(unix)]
#[test]
fn codex_gets_the_leader_run_id_in_its_mcp_server_env() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.fake("codex")?;
    run(&mut fixture.lead("codex", &[]))?;
    let run_id = fixture.var("codex", "ROOMIA_LEADER_RUN").unwrap();
    assert_eq!(run_id.len(), 32);
    let setting = format!("mcp_servers.roomia.env.ROOMIA_LEADER_RUN=\"{run_id}\"");
    assert!(fixture.args("codex").contains(&setting));
    Ok(())
}

#[cfg(unix)]
#[test]
fn lead_resumes_or_branches_each_program_its_own_way() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.fake("codex")?;
    run(fixture
        .lead("codex", &[])
        .args(["--resume", "019a-session"]))?;
    let args = fixture.args("codex");
    assert_eq!(args[0], "resume");
    assert_eq!(args[1], "-c");
    assert_eq!(args.last().map(String::as_str), Some("019a-session"));

    // Without an id, Codex shows its own list; a branch uses `codex fork`.
    run(fixture.lead("codex", &[]).args(["--resume", "--fork"]))?;
    let args = fixture.args("codex");
    assert_eq!(args[0], "fork");
    assert!(args.last().unwrap().starts_with("mcp_servers.roomia.env"));

    // Programs without a fork option refuse a branch before starting anything.
    fixture.fake("opencode")?;
    let mut opencode = fixture.lead("opencode", &[]);
    opencode.args(["--resume", "ses_1", "--fork"]);
    let output = terminal_output(&mut opencode)?;
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("no option to branch"),
        "{}",
        stderr(&output)
    );
    assert!(!fixture.home().join("opencode.args").exists());
    Ok(())
}

/// A fake `copilot` leader that writes its run id and, with `MODE=note`, a session note through
/// `roomia session note` before it exits.
const FAKE_NOTE_LEADER: &str = r#"#!/bin/sh
printf '%s\n' "$ROOMIA_LEADER_RUN" > "$HOME/copilot.run"
if [ "$MODE" = note ]; then
    "$ROOMIA_EXE" --room "$ROOM" session note --asked "Fix the parser." --done "Fixed it." \
        > "$HOME/note.path" 2> "$HOME/note.err" || exit 5
fi
exit 0
"#;

impl Fixture {
    /// The room's vault, initialised, and a fake leader for [`FAKE_NOTE_LEADER`].
    #[cfg(unix)]
    fn note_leader(&self) -> Result<roomia_core::vault::Vault> {
        let vault = roomia_core::vault::Vault::init(self.room.path(), &self.room.workspace())?;
        let path = self.home().join("copilot");
        fs::write(&path, FAKE_NOTE_LEADER)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(vault)
    }

    fn lead_with_git(&self, mode: &str) -> Command {
        let mut command = self.lead("copilot", &[]);
        // The vault commits with git; the fake leader calls roomia itself.
        command
            .env("PATH", format!("{}:/usr/bin:/bin", self.home().display()))
            .env("MODE", mode)
            .env("ROOM", self.room.path())
            .env("ROOMIA_EXE", env!("CARGO_BIN_EXE_roomia"));
        command
    }
}

/// The leader session notes in the vault, as (file name, text).
fn leader_notes(vault: &roomia_core::vault::Vault) -> Vec<(String, String)> {
    let mut notes = Vec::new();
    for month in fs::read_dir(vault.root().join("sessions"))
        .unwrap()
        .flatten()
    {
        for entry in fs::read_dir(month.path()).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("Session ") {
                notes.push((name, fs::read_to_string(entry.path()).unwrap()));
            }
        }
    }
    notes.sort();
    notes
}

#[cfg(unix)]
#[test]
fn lead_exit_without_a_note_writes_a_skeleton() -> Result<()> {
    let fixture = Fixture::new()?;
    let vault = fixture.note_leader()?;
    let output = terminal_output(&mut fixture.lead_with_git("none"))?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let notes = leader_notes(&vault);
    assert_eq!(notes.len(), 1, "{notes:?}\n{}", stderr(&output));
    let (name, text) = &notes[0];
    assert!(name.starts_with("Session 1 ("), "{name}");
    let note = roomia_core::vault::note::Note::parse(text);
    assert_eq!(note.field("writer"), Some("roomia"));
    assert_eq!(note.field("leader"), Some("copilot"));
    assert_eq!(
        note.field("run"),
        Some(fixture.line("copilot.run").as_str())
    );
    assert_eq!(note.summary(), Some(roomia_core::vault::NO_SUMMARY));
    assert!(text.contains("## Jobs in this session"), "{text}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_leader_note_written_during_the_run_leaves_no_skeleton() -> Result<()> {
    let fixture = Fixture::new()?;
    let vault = fixture.note_leader()?;
    let output = terminal_output(&mut fixture.lead_with_git("note"))?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stderr(&output),
        fs::read_to_string(fixture.home().join("note.err")).unwrap_or_default()
    );
    let notes = leader_notes(&vault);
    assert_eq!(notes.len(), 1, "{notes:?}");
    let (name, text) = &notes[0];
    assert!(fixture.line("note.path").ends_with(name.as_str()));
    let note = roomia_core::vault::note::Note::parse(text);
    assert_eq!(note.field("writer"), Some("copilot"));
    assert_eq!(
        note.field("run"),
        Some(fixture.line("copilot.run").as_str())
    );
    assert_eq!(note.summary(), Some("Fixed it."));
    assert!(
        text.contains("## What the person asked\nFix the parser.\n"),
        "{text}"
    );
    Ok(())
}

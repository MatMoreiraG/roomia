//! User-only CLI commands for confirming senior agents that can run without a required sandbox.

use std::{
    env,
    io::{self, BufRead, IsTerminal, Write},
    path::Path,
};

use anyhow::{Result, ensure};
use clap::Subcommand;
use roomia_core::{
    instances, leaders, roles::Policy, room::Room, route::Settings, sandbox_ack, trust,
};

const NOTICE: &str = "You are allowing an AI to run shell commands without a sandbox.";

const BLOCKED_ENV: [&str; 4] = [
    instances::LEADER_VAR,
    leaders::RUN_VAR,
    "ROOMIA_ROLE",
    "ROOMIA_JOB",
];

#[derive(Subcommand)]
pub enum Action {
    /// List agents whose senior role can run without a required sandbox and whether each is confirmed.
    Status,
    /// Confirm allowing an agent's senior role to run shell commands without a required sandbox.
    Confirm {
        /// Agent or account to confirm.
        agent: String,
        /// Skip the confirmation prompt for scripts; the notice is still printed.
        #[arg(long)]
        yes: bool,
    },
}

pub fn run(action: Action, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    match action {
        Action::Status => {
            print!("{}", status(&room)?);
            Ok(())
        }
        Action::Confirm { agent, yes } => {
            let stdin = io::stdin();
            let terminal = stdin.is_terminal();
            let mut stdout = io::stdout();
            confirm(&room, &agent, yes, terminal, &mut stdin.lock(), &mut stdout)
        }
    }
}

fn status(room: &Room) -> Result<String> {
    let routing = Settings::load(room.path())?;
    let policy = Policy::load(room)?;
    let agents = sandbox_ack::senior_without_sandbox(&routing, &policy, policy.trusted);
    if agents.is_empty() {
        return Ok(
            "No agents have a senior role that can run without a required sandbox in this room.\n"
                .to_owned(),
        );
    }
    let mut lines = Vec::with_capacity(agents.len());
    for agent in agents {
        let state = if sandbox_ack::needs_confirmation(&agent, room, &routing, &policy)? {
            "not confirmed"
        } else {
            "confirmed"
        };
        lines.push(format!("{agent}: {state}"));
    }
    Ok(format!("{}\n", lines.join("\n")))
}

fn confirm(
    room: &Room,
    agent: &str,
    yes: bool,
    terminal: bool,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<()> {
    ensure!(
        !BLOCKED_ENV
            .into_iter()
            .any(|key| env::var_os(key).is_some()),
        "Only the user can confirm running senior without a sandbox."
    );
    let routing = Settings::load(room.path())?;
    let policy = Policy::load(room)?;
    let exposed = sandbox_ack::senior_without_sandbox(&routing, &policy, policy.trusted)
        .iter()
        .any(|name| name == agent);
    ensure!(
        exposed && trust::is_trusted(room)?,
        "{agent} does not need sandbox confirmation in this room."
    );
    writeln!(out, "{NOTICE}")?;
    if !yes {
        ensure!(
            terminal,
            "Not a terminal. Run this command in a terminal, or pass --yes to confirm."
        );
        write!(
            out,
            "Allow {agent} to run senior without a required sandbox in this room? [y/N] "
        )?;
        out.flush()?;
        let mut answer = String::new();
        input.read_line(&mut answer)?;
        ensure!(
            matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
            "Cancelled; nothing changed."
        );
    }
    sandbox_ack::confirm(agent, room, &routing, &policy)?;
    writeln!(
        out,
        "Confirmed: {agent} may run senior without a required sandbox in this room."
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Cursor, path::PathBuf, process::Command};

    use roomia_core::TestStateHome;

    use super::*;

    fn with_isolated_env(
        test: &str,
        extra_env: &[(&str, &str)],
        run: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        const CHILD: &str = "ROOMIA_SANDBOX_CMD_TEST_CHILD";
        if env::var(CHILD).as_deref() == Ok(test) {
            let home = PathBuf::from(env::var_os("HOME").expect("HOME set in test child"));
            let _state = TestStateHome::set(home.join("state"));
            return run(&home);
        }

        let dir = roomia_core::canonical_tempdir()?;
        let mut command = Command::new(env::current_exe()?);
        command
            .args(["--exact", test, "--nocapture"])
            .env_clear()
            .env(CHILD, test)
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join(".config"))
            .env("XDG_DATA_HOME", dir.path().join(".local/share"))
            .env("XDG_CACHE_HOME", dir.path().join("cache"))
            .env("XDG_STATE_HOME", dir.path().join("state"))
            .env("TMPDIR", dir.path())
            .env("PATH", dir.path())
            .env("TZ", "UTC")
            .current_dir(dir.path());
        #[cfg(windows)]
        command
            .envs(env::var_os("SystemRoot").map(|root| ("SystemRoot", root)))
            .env("TEMP", dir.path())
            .env("TMP", dir.path());
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let output = command.output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        ensure!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    fn trusted_senior_room(home: &Path, name: &str) -> Result<Room> {
        let room = Room::init(home.join(name))?;
        trust::set(&room.workspace(), true)?;
        fs::write(room.path().join("room.toml"), "[roles]\nsenior = true\n")?;
        fs::write(
            room.path().join("routing.toml"),
            "[codex]\nrole = 'senior'\nsandbox = 'off'\n[claude]\nrole = 'senior'\nsandbox = 'best-effort'\n",
        )?;
        Ok(room)
    }

    #[test]
    fn status_reports_rooms_with_and_without_senior_without_sandbox() -> Result<()> {
        with_isolated_env(
            "sandbox_cmd::tests::status_reports_rooms_with_and_without_senior_without_sandbox",
            &[],
            |home| {
                let plain = Room::init(home.join("plain"))?;
                let plain_out = status(&plain)?;
                assert!(plain_out.contains("No agents"));

                let exposed = trusted_senior_room(home, "exposed")?;
                let exposed_out = status(&exposed)?;
                assert_eq!(exposed_out, "claude: not confirmed\ncodex: not confirmed\n");
                Ok(())
            },
        )
    }

    #[test]
    fn confirm_is_refused_in_a_leader_environment() -> Result<()> {
        with_isolated_env(
            "sandbox_cmd::tests::confirm_is_refused_in_a_leader_environment",
            &[(instances::LEADER_VAR, "claude")],
            |home| {
                let room = trusted_senior_room(home, "room")?;
                let mut out = Vec::new();
                let error = confirm(&room, "codex", true, false, &mut Cursor::new(""), &mut out)
                    .unwrap_err();
                assert!(error.to_string().contains("Only the user"));
                assert!(out.is_empty());
                assert_eq!(
                    status(&room)?,
                    "claude: not confirmed\ncodex: not confirmed\n"
                );
                Ok(())
            },
        )
    }

    #[test]
    fn confirm_is_refused_in_a_job_environment() -> Result<()> {
        with_isolated_env(
            "sandbox_cmd::tests::confirm_is_refused_in_a_job_environment",
            &[("ROOMIA_JOB", "job-1")],
            |home| {
                let room = trusted_senior_room(home, "room")?;
                let mut out = Vec::new();
                let error = confirm(&room, "codex", true, false, &mut Cursor::new(""), &mut out)
                    .unwrap_err();
                assert!(error.to_string().contains("Only the user"));
                assert!(out.is_empty());
                Ok(())
            },
        )
    }

    #[test]
    fn confirm_then_status_shows_confirmed() -> Result<()> {
        with_isolated_env(
            "sandbox_cmd::tests::confirm_then_status_shows_confirmed",
            &[],
            |home| {
                let room = trusted_senior_room(home, "room")?;

                let mut out = Vec::new();
                let error = confirm(
                    &room,
                    "unknown",
                    true,
                    false,
                    &mut Cursor::new(""),
                    &mut out,
                )
                .unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("does not need sandbox confirmation")
                );
                assert!(out.is_empty());

                let mut out = Vec::new();
                let error = confirm(&room, "codex", false, false, &mut Cursor::new(""), &mut out)
                    .unwrap_err();
                assert!(error.to_string().contains("Not a terminal"));
                assert!(String::from_utf8(out)?.contains(NOTICE));

                let mut out = Vec::new();
                let error = confirm(
                    &room,
                    "codex",
                    false,
                    true,
                    &mut Cursor::new("n\n"),
                    &mut out,
                )
                .unwrap_err();
                assert!(error.to_string().contains("Cancelled"));
                assert!(String::from_utf8(out)?.contains(NOTICE));
                assert_eq!(
                    status(&room)?,
                    "claude: not confirmed\ncodex: not confirmed\n"
                );

                let mut out = Vec::new();
                confirm(
                    &room,
                    "codex",
                    false,
                    true,
                    &mut Cursor::new("y\n"),
                    &mut out,
                )?;
                let text = String::from_utf8(out)?;
                assert!(text.contains(NOTICE));
                assert!(text.contains("Confirmed"));
                assert_eq!(status(&room)?, "claude: not confirmed\ncodex: confirmed\n");

                let mut out = Vec::new();
                confirm(&room, "claude", true, false, &mut Cursor::new(""), &mut out)?;
                let text = String::from_utf8(out)?;
                assert!(text.contains(NOTICE));
                assert!(text.contains("Confirmed"));
                assert_eq!(status(&room)?, "claude: confirmed\ncodex: confirmed\n");
                Ok(())
            },
        )
    }
}

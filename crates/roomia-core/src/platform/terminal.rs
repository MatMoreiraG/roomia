//! The check that a command runs at a user's own terminal, not under an agent or a script.

use std::{fs, path::Path};

use anyhow::{Context, Result, ensure};
use nix::libc;
use roomia_platform::process;

use super::{AGENT_VARS, AGENTS, UserTerminal};

/// Verify that a foreground command inherited its controlling terminal from a non-agent shell.
pub fn user_terminal() -> Result<UserTerminal> {
    verified_terminal(true)
}

/// [`user_terminal`]'s checks for a command whose standard input may be a pipe or a file.
pub fn user_terminal_piped() -> Result<()> {
    verified_terminal(false).map(drop)
}

fn verified_terminal(typed_input: bool) -> Result<UserTerminal> {
    use std::os::fd::AsRawFd;

    let terminal = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .context("requires an interactive terminal with a controlling session")?;
    // The kernel reports the terminal's controlling session and foreground process group.
    // SAFETY: plain queries on descriptors this process owns.
    let (session, foreground, group, input_session) = unsafe {
        (
            libc::tcgetsid(terminal.as_raw_fd()),
            libc::tcgetpgrp(terminal.as_raw_fd()),
            libc::getpgrp(),
            libc::tcgetsid(libc::STDIN_FILENO),
        )
    };
    ensure!(
        session > 0 && (!typed_input || session == input_session) && foreground == group,
        "requires an interactive terminal in the foreground of its controlling session"
    );

    verify_user_terminal(std::process::id())?;
    Ok(UserTerminal {
        input: terminal.try_clone()?,
        output: Box::new(terminal),
    })
}

fn terminal_of(pid: u32) -> Result<process::Terminal> {
    process::terminal(pid).context("checking terminal ancestry")
}

pub(crate) fn verify_user_terminal(pid: u32) -> Result<()> {
    let process::Terminal {
        parent: mut pid,
        session,
        group,
        tty,
        foreground,
    } = terminal_of(pid)?;
    ensure!(
        tty != 0 && group == foreground,
        "requires a foreground controlling terminal"
    );
    ensure!(
        terminal_of(pid)?.session == session,
        "requires an interactive terminal inherited from a user shell"
    );
    while pid > 1 {
        let parent = terminal_of(pid)?.parent;
        let args = process::command_line(pid).context("checking terminal ancestry")?;
        let mut args = args.iter().map(|arg| arg.as_os_str());
        fn name(arg: &std::ffi::OsStr) -> Option<&str> {
            Path::new(arg).file_name()?.to_str()
        }
        let executable = args.next().and_then(name).unwrap_or_default();
        let agent = |name: &str| AGENTS.contains(&name);
        let wrapper = matches!(
            executable,
            "sh" | "bash" | "dash" | "zsh" | "node" | "bun" | "env" | "python" | "python3"
        );
        let agent_command = agent(executable)
            || (wrapper && args.next().and_then(name).is_some_and(agent))
            || (executable == "roomia"
                && args.any(|arg| matches!(arg.to_str(), Some("mcp" | "job-run" | "worker"))));
        let agent_env = match process::environment(pid) {
            Ok(env) => env.iter().any(|entry| {
                let entry = entry.as_encoded_bytes();
                AGENT_VARS
                    .iter()
                    .any(|prefix| entry.starts_with(prefix.as_bytes()))
            }),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => false,
            Err(error) => return Err(error).context("checking terminal ancestry"),
        };
        ensure!(
            !agent_command && !agent_env && executable != "script",
            "requires a user terminal outside agent and script sessions: open a terminal window \
             yourself (not one started by an AI agent or a script) and run the same command there"
        );
        ensure!(parent != pid, "invalid terminal process ancestry");
        pid = parent;
    }
    Ok(())
}

//! What a session runs, and the environment it gets.

use crate::{emulator::Answers, pty::GridSize, settings::TermSettings};
use portable_pty::CommandBuilder;
use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
};

/// The program a session runs on its PTY.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Program {
    /// `$SHELL`, else `/bin/sh`.
    Shell,
    /// A shell command line, for example `roomia --room R lead claude2`, run through
    /// [`Program::shell_script`] so a shell stays as session leader.
    Command(String),
    /// A program and its arguments, run directly as session leader.
    Exec {
        program: OsString,
        args: Vec<OsString>,
    },
}

#[derive(Clone, Debug)]
pub struct SpawnOptions {
    /// Working directory; `None` uses this process's.
    pub cwd: Option<PathBuf>,
    /// Variables set after the inherited environment is cleaned.
    pub env: Vec<(OsString, OsString)>,
    /// Initial grid size.
    pub size: GridSize,
    /// What query replies report.
    pub answers: Answers,
    /// Remove inherited `CLAUDE*` variables (see [`scrubbed`]).
    pub scrub_agent_env: bool,
    /// Scrollback and the other tunables.
    pub settings: TermSettings,
}

impl Default for SpawnOptions {
    fn default() -> Self {
        Self {
            cwd: None,
            env: Vec::new(),
            size: GridSize::new(80, 24),
            answers: Answers::default(),
            scrub_agent_env: true,
            settings: TermSettings::default(),
        }
    }
}

/// Variables that would make a program think it runs inside the terminal that launched us.
pub const FOREIGN_TERMINAL_VARS: &[&str] = &[
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "COLORTERM",
    "VTE_VERSION",
    "KITTY_WINDOW_ID",
    "KITTY_PID",
    "KITTY_PUBLIC_KEY",
    "WEZTERM_EXECUTABLE",
    "WEZTERM_PANE",
    "WEZTERM_UNIX_SOCKET",
    "GHOSTTY_RESOURCES_DIR",
    "GHOSTTY_BIN_DIR",
    "ALACRITTY_SOCKET",
    "ALACRITTY_WINDOW_ID",
    "ALACRITTY_LOG",
    "KONSOLE_VERSION",
    "KONSOLE_DBUS_SESSION",
    "ITERM_SESSION_ID",
    "WT_SESSION",
    "TMUX",
    "TMUX_PANE",
    "STY",
    "COLUMNS",
    "LINES",
];

/// Whether an inherited variable is removed from the child's environment: the launching
/// terminal's variables always, and with `agent` every `CLAUDE*` variable (`CLAUDECODE`,
/// `CLAUDE_CODE_CHILD_SESSION`, ...), which make a Claude TUI started inside the pane act as a
/// child session and lose turns. `ROOMIA_*` variables are kept on purpose: `roomia lead` must
/// still see them and refuse, rather than this crate hiding an agent ancestry.
pub fn scrubbed(name: &OsStr, agent: bool) -> bool {
    FOREIGN_TERMINAL_VARS.iter().any(|var| name == *var)
        || (agent && name.as_encoded_bytes().starts_with(b"CLAUDE"))
}

impl Program {
    /// The `sh -c` script for [`Program::Command`].
    ///
    /// The trailing `exit $?` keeps the shell as session leader and parent, as in a terminal
    /// where the user types the command: `sh -c` would otherwise exec a single command, which
    /// would then lead its own session with this app as its parent, and `roomia lead`'s
    /// user-terminal check would refuse it ("inherited from a user shell").
    ///
    /// Ctrl+C signals the whole foreground group, the shell included. A shell with no INT trap
    /// re-raises SIGINT on itself after a child dies of it, so the session would end with
    /// "signal Interrupt" instead of the child's status. A no-op trap keeps the shell alive to
    /// run `exit $?` and, unlike `trap ''`, is reset on exec, so the command still gets the
    /// default SIGINT action.
    pub fn shell_script(line: &str) -> String {
        format!("trap : INT\n{line}\nexit $?")
    }

    pub(crate) fn command(&self, options: &SpawnOptions) -> CommandBuilder {
        let mut command = match self {
            Program::Shell => {
                CommandBuilder::new(std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into()))
            }
            Program::Command(line) => {
                let mut sh = CommandBuilder::new("/bin/sh");
                sh.arg("-c");
                sh.arg(Self::shell_script(line));
                sh
            }
            Program::Exec { program, args } => {
                let mut exec = CommandBuilder::new(program);
                exec.args(args);
                exec
            }
        };
        if let Some(dir) = options.cwd.clone().or_else(|| std::env::current_dir().ok()) {
            command.cwd(dir);
        }
        for (name, _) in std::env::vars_os() {
            if scrubbed(&name, options.scrub_agent_env) {
                command.env_remove(name);
            }
        }
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        for (name, value) in &options.env {
            command.env(name, value);
        }
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_foreign_terminal_and_agent_variables() {
        assert!(scrubbed(OsStr::new("TMUX"), false));
        assert!(scrubbed(OsStr::new("CLAUDECODE"), true));
        assert!(scrubbed(OsStr::new("CLAUDE_CODE_CHILD_SESSION"), true));
        assert!(!scrubbed(OsStr::new("CLAUDECODE"), false));
        assert!(!scrubbed(OsStr::new("ROOMIA_ROLE"), true));
        assert!(!scrubbed(OsStr::new("PATH"), true));
        assert!(!scrubbed(OsStr::new("MY_CLAUDE"), true));
    }

    #[test]
    fn command_script_keeps_the_shell_as_leader() {
        assert_eq!(
            Program::shell_script("roomia lead x"),
            "trap : INT\nroomia lead x\nexit $?"
        );
    }
}

//! The Windows check that a command runs at a user's own terminal, the counterpart of
//! `terminal.rs`. Windows has no controlling terminal, session or foreground group, so the
//! check is:
//!
//! 1. standard input is a console;
//! 2. the parent process is attached to that console, so this process inherited it;
//! 3. the chain of parents is complete up to the desktop shell (Explorer), every link is a
//!    live process older than its child that can be read, and none of them is an agent, a
//!    script session or carries an agent's variables.
//!
//! A chain that cannot be followed is refused, which also refuses SSH sessions, services,
//! scheduled tasks and terminals whose launcher has exited.
//!
//! It does not prove that a person typed the answer. A process of the same user can choose
//! another parent for a process it starts (`PROC_THREAD_ATTRIBUTE_PARENT_PROCESS`), write
//! keys into a console or a window, and rewrite its own arguments and environment. It stops
//! an agent that runs the command from its shell, not one that sets out to forge a terminal.

use std::path::Path;

use anyhow::{Context, Result, ensure};
#[cfg(windows)]
use roomia_platform::console::{self, Process};

use super::{AGENT_VARS, AGENTS};

/// What [`Process`] carries, so the rules are tested on every platform.
#[cfg(not(windows))]
#[derive(Clone, Debug, Default)]
pub(crate) struct Process {
    pub parent: u32,
    pub birth: u64,
    pub image: std::path::PathBuf,
    pub command_line: std::ffi::OsString,
    pub environment: Vec<std::ffi::OsString>,
}

/// Verify that this command runs in a console inherited from a user's own shell.
#[cfg(windows)]
pub fn user_terminal() -> Result<super::UserTerminal> {
    let console = console::open().context("requires an interactive console")?;
    let attached = console::attached().context("listing the console's processes")?;
    let shell = console::shell().context("requires a desktop session")?;
    let shell_birth =
        roomia_platform::process::birth(shell).context("checking the desktop shell")?;
    verify_chain(
        std::process::id(),
        &attached,
        (shell, shell_birth),
        console::inspect,
    )?;
    Ok(super::UserTerminal {
        input: console.input,
        output: Box::new(console.output),
    })
}

/// Rules 2 and 3 for process `own`. `shell` is the desktop shell's id and start time.
pub(crate) fn verify_chain(
    own: u32,
    attached: &[u32],
    shell: (u32, u64),
    inspect: impl Fn(u32) -> std::io::Result<Process>,
) -> Result<()> {
    const OUTSIDE: &str = "requires a user terminal outside agent and script sessions";

    let mut child = inspect(own).context("checking terminal ancestry")?;
    ensure!(!has_agent_variables(&child), OUTSIDE);
    ensure!(
        attached.contains(&child.parent),
        "requires an interactive console inherited from a user shell"
    );
    // A chain ordered by start time cannot loop; the bound covers equal start times.
    for _ in 0..64 {
        let pid = child.parent;
        if pid == shell.0 {
            ensure!(
                shell.1 <= child.birth,
                "the desktop shell is younger than the process it started"
            );
            return Ok(());
        }
        let parent = inspect(pid).context(
            "cannot follow the terminal's ancestry to the desktop: a parent process has exited \
             or cannot be read",
        )?;
        ensure!(
            parent.birth <= child.birth,
            "cannot follow the terminal's ancestry to the desktop: a parent process has exited \
             and its id was reused"
        );
        ensure!(!is_agent(&parent) && !has_agent_variables(&parent), OUTSIDE);
        child = parent;
    }
    anyhow::bail!("invalid terminal process ancestry")
}

fn has_agent_variables(process: &Process) -> bool {
    process.environment.iter().any(|entry| {
        // Names are case insensitive on Windows.
        let entry = entry.to_string_lossy().to_ascii_uppercase();
        AGENT_VARS.iter().any(|prefix| entry.starts_with(prefix))
    })
}

/// The file name of `path` in lower case, without the extension of a program or script.
fn name(path: &str) -> String {
    let file = path.rsplit(['\\', '/']).next().unwrap_or_default();
    let file = file.to_ascii_lowercase();
    [".exe", ".cmd", ".bat", ".ps1", ".js", ".mjs", ".cjs"]
        .iter()
        .find_map(|extension| file.strip_suffix(extension))
        .map(str::to_owned)
        .unwrap_or(file)
}

/// The arguments of a command line: split at blanks outside double quotes.
fn arguments(line: &str) -> Vec<String> {
    let mut found = vec![String::new()];
    let mut quoted = false;
    for c in line.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => found.push(String::new()),
            c => found.last_mut().expect("never empty").push(c),
        }
    }
    found.retain(|argument| !argument.is_empty());
    found
}

fn is_agent(process: &Process) -> bool {
    let image = process
        .image
        .as_path()
        .to_str()
        .map(str::to_owned)
        .unwrap_or_else(|| Path::new(&process.image).to_string_lossy().into_owned());
    let line = process.command_line.to_string_lossy();
    let arguments = arguments(&line);
    let executable = name(&image);
    // The npm packages run as `node ...\cli.js`, so their folder names them.
    let packaged = [image.as_str(), line.as_ref()].iter().any(|text| {
        let text = text.to_ascii_lowercase().replace('\\', "/");
        [
            "/@anthropic-ai/claude-code/",
            "/@openai/codex/",
            "/@google/gemini-cli/",
            "/@github/copilot/",
            "/node_modules/opencode-ai/",
            "/cursor-agent/",
        ]
        .iter()
        .any(|folder| text.contains(folder))
    });
    let wrapper = matches!(
        executable.as_str(),
        "cmd" | "powershell" | "pwsh" | "sh" | "bash" | "dash" | "zsh" | "node" | "bun" | "env"
    ) || executable.starts_with("python");
    // `cmd /c "claude ..."` holds the whole command in one argument.
    let wraps_agent = wrapper
        && arguments
            .iter()
            .skip(1)
            .flat_map(|argument| argument.split_whitespace())
            .any(|word| AGENTS.contains(&name(word).as_str()));
    AGENTS.contains(&executable.as_str())
        || packaged
        || wraps_agent
        // What gives a program without a console one of its own, as `script` does.
        || matches!(executable.as_str(), "script" | "winpty" | "winpty-agent")
        || (executable == "roomia"
            && arguments
                .iter()
                .any(|argument| matches!(argument.as_str(), "mcp" | "job-run" | "worker")))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    const SHELL: (u32, u64) = (10, 1);

    fn process(parent: u32, birth: u64, image: &str, command_line: &str) -> Process {
        Process {
            parent,
            birth,
            image: image.into(),
            command_line: command_line.into(),
            environment: vec!["Path=C:\\Windows".into()],
        }
    }

    /// Explorer (10), a terminal (20), a shell (30) and roomia (40).
    fn terminal() -> HashMap<u32, Process> {
        HashMap::from([
            (
                20,
                process(10, 2, r"C:\Apps\WindowsTerminal.exe", "WindowsTerminal.exe"),
            ),
            (
                30,
                process(20, 3, r"C:\Program Files\PowerShell\7\pwsh.exe", "pwsh.exe"),
            ),
            (
                40,
                process(30, 4, r"C:\bin\roomia.exe", "roomia approvals approve 1"),
            ),
        ])
    }

    fn verify(processes: &HashMap<u32, Process>) -> Result<()> {
        verify_chain(40, &[30, 40], SHELL, |pid| {
            processes
                .get(&pid)
                .cloned()
                .ok_or_else(|| std::io::ErrorKind::NotFound.into())
        })
    }

    #[test]
    fn a_shell_under_the_desktop_passes() {
        verify(&terminal()).unwrap();
    }

    #[test]
    fn a_console_the_parent_does_not_share_is_refused() {
        let processes = terminal();
        let result = verify_chain(40, &[40], SHELL, |pid| Ok(processes[&pid].clone()));
        assert!(result.unwrap_err().to_string().contains("inherited"));
    }

    #[test]
    fn a_chain_that_does_not_reach_the_desktop_is_refused() {
        // The terminal's launcher exited.
        let mut orphan = terminal();
        orphan.get_mut(&20).unwrap().parent = 99;
        assert!(verify(&orphan).is_err());
        // Its id went to a younger process.
        let mut reused = terminal();
        reused.get_mut(&20).unwrap().birth = 9;
        assert!(verify(&reused).is_err());
        // A service tree ends without the shell.
        let mut service = terminal();
        service.get_mut(&20).unwrap().parent = 0;
        assert!(verify(&service).is_err());
        // A cycle of equal start times.
        let mut cycle = terminal();
        cycle.get_mut(&20).unwrap().parent = 30;
        cycle.get_mut(&20).unwrap().birth = 3;
        assert!(verify(&cycle).is_err());
        // The shell started after the terminal that names it.
        let processes = terminal();
        let late = verify_chain(40, &[30], (10, 5), |pid| Ok(processes[&pid].clone()));
        assert!(late.is_err());
    }

    #[test]
    fn an_agent_or_script_ancestor_is_refused() {
        for (image, line) in [
            (r"C:\Users\a\.local\bin\Claude.EXE", "claude"),
            (r"C:\bin\codex.exe", "codex exec"),
            (
                r"C:\Program Files\nodejs\node.exe",
                r#""node.exe" "C:\Users\a b\npm\node_modules\@anthropic-ai\claude-code\cli.js""#,
            ),
            (r"C:\nodejs\node.exe", r"node C:\tools\gemini.js"),
            (
                r"C:\Windows\System32\cmd.exe",
                r#"cmd /d /s /c "claude.cmd -p hi""#,
            ),
            (r"C:\bin\roomia.exe", "roomia --room r mcp"),
            (r"C:\bin\roomia.exe", "roomia job-run 1"),
            (r"C:\Git\usr\bin\winpty.exe", "winpty roomia"),
        ] {
            let mut processes = terminal();
            let parent = processes.get_mut(&20).unwrap();
            parent.image = image.into();
            parent.command_line = line.into();
            let error = verify(&processes).unwrap_err().to_string();
            assert!(error.contains("outside agent"), "{line}: {error}");
        }
    }

    #[test]
    fn agent_variables_are_refused_in_any_process_of_the_chain() {
        for pid in [20, 30, 40] {
            for variable in [
                "ClaudeCode=1",
                "CODEX_THREAD_ID=1",
                "ROOMIA_ROLE=x",
                "ROOMIA_LEADER=x",
            ] {
                let mut processes = terminal();
                processes
                    .get_mut(&pid)
                    .unwrap()
                    .environment
                    .push(variable.into());
                assert!(verify(&processes).is_err(), "{pid} {variable}");
            }
        }
    }
}

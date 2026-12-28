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
    const OUTSIDE: &str = "requires a user terminal outside agent and script sessions: open a \
         terminal window yourself (not one started by an AI agent or a script) and run the same \
         command there";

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

/// The arguments of a command line, split at blanks outside double quotes, each with the
/// position where it starts.
fn spans(line: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    let mut start = None;
    let mut argument = String::new();
    let mut quoted = false;
    for (index, c) in line.char_indices() {
        if c.is_whitespace() && !quoted {
            if let Some(start) = start.take() {
                found.push((start, std::mem::take(&mut argument)));
            }
            continue;
        }
        start.get_or_insert(index);
        match c {
            '"' => quoted = !quoted,
            c => argument.push(c),
        }
    }
    if let Some(start) = start {
        found.push((start, argument));
    }
    found.retain(|(_, argument)| !argument.is_empty());
    found
}

fn arguments(line: &str) -> Vec<String> {
    spans(line)
        .into_iter()
        .map(|(_, argument)| argument)
        .collect()
}

/// A word of a shell command and whether it was written in quotes.
type Word = (String, bool);

/// The commands of a shell payload, each as its words. A quote opens only where a word starts,
/// so the apostrophe in a folder name does not hide what follows it.
fn commands(payload: &str) -> Vec<Vec<Word>> {
    let mut found = vec![Vec::new()];
    let mut word = Word::default();
    let mut quote = None;
    for c in payload.chars() {
        let separator = quote.is_none() && "&|;\r\n(){}`".contains(c);
        if let Some(open) = quote {
            if c == open {
                quote = None;
            } else {
                word.0.push(c);
            }
        } else if separator || c.is_whitespace() {
            if !word.0.is_empty() {
                found
                    .last_mut()
                    .expect("never empty")
                    .push(std::mem::take(&mut word));
            }
            word = Word::default();
            if separator {
                found.push(Vec::new());
            }
        } else if word.0.is_empty() && (c == '"' || c == '\'') {
            quote = Some(c);
            word.1 = true;
        } else {
            word.0.push(c);
        }
    }
    if !word.0.is_empty() {
        found.last_mut().expect("never empty").push(word);
    }
    found
}

/// Whether the program a shell command starts is an agent. Its other words are only its
/// arguments, such as the folder of `cd C:\src\codex`.
fn starts_agent(words: &[Word]) -> bool {
    // Words that run the program named after them.
    const PREFIXES: &[&str] = &[
        "call",
        "exec",
        "nohup",
        "time",
        "command",
        "start",
        "env",
        "npx",
        "bunx",
        "saps",
        "start-process",
        "iex",
        "invoke-expression",
        "source",
        ".",
        "then",
        "do",
        "else",
    ];
    let mut prefixed = false;
    for (index, (word, quoted)) in words.iter().enumerate() {
        let word = word.trim_start_matches('@');
        // A quoted word with blanks is a program only when it is a path, not a sentence.
        if *quoted
            && word.contains(char::is_whitespace)
            && !word
                .split_whitespace()
                .next()
                .is_some_and(|first| first.contains(['\\', '/']))
        {
            if prefixed {
                continue; // the window title of `start`
            }
            return false;
        }
        let program = name(word);
        if PREFIXES.contains(&program.as_str()) {
            prefixed = true;
            continue;
        }
        // Assignments before the program, and the switches and values of a prefix.
        let assignment = word
            .split_once('=')
            .is_some_and(|(variable, _)| !variable.contains(['\\', '/']));
        let switch = word.starts_with('-')
            || (prefixed && word.starts_with('/') && !word[1..].contains('/'));
        if word.is_empty() || assignment || switch {
            continue;
        }
        if AGENTS.contains(&program.as_str()) {
            return true;
        }
        if is_wrapper(&program) {
            let rest: Vec<_> = words[index + 1..]
                .iter()
                .map(|(word, quoted)| {
                    if *quoted {
                        format!("\"{word}\"")
                    } else {
                        word.clone()
                    }
                })
                .collect();
            return wraps_agent(&program, &format!("{program} {}", rest.join(" ")));
        }
        // `start "title" program`: a quoted word after a prefix may be the title.
        if !(prefixed && *quoted) {
            return false;
        }
    }
    false
}

fn is_wrapper(executable: &str) -> bool {
    matches!(
        executable,
        "cmd" | "powershell" | "pwsh" | "sh" | "bash" | "dash" | "zsh" | "node" | "bun" | "env"
    ) || executable.starts_with("python")
}

/// Whether the shell or interpreter `executable`, run as `line`, is asked to run an agent.
fn wraps_agent(executable: &str, line: &str) -> bool {
    let spans = spans(line);
    let rest = spans.get(1..).unwrap_or_default();
    match executable {
        "cmd" => rest
            .iter()
            .find_map(|(start, argument)| {
                let lower = argument.to_ascii_lowercase();
                let flag = lower
                    .starts_with('/')
                    .then(|| lower.find("/c").or_else(|| lower.find("/k")))??;
                // The command may be attached to the switch, as in `/cclaude`.
                let raw = line[*start..].trim_start_matches('"');
                Some(raw.get(flag + 2..).unwrap_or_default())
            })
            .is_some_and(|payload| payload_starts_agent(payload, None)),
        "powershell" | "pwsh" => powershell_starts_agent(line, rest),
        "sh" | "bash" | "dash" | "zsh" => {
            let mut command = false;
            for (start, argument) in rest {
                if argument.starts_with('-') || argument.starts_with('+') {
                    command |= !argument.starts_with("--") && argument.contains('c');
                    continue;
                }
                let single = command.then_some(argument.as_str());
                return payload_starts_agent(&line[*start..], single);
            }
            false
        }
        "env" => commands(line)
            .first()
            .is_some_and(|words| starts_agent(words)),
        _ => script_is_agent(executable, rest),
    }
}

fn powershell_starts_agent(line: &str, rest: &[(usize, String)]) -> bool {
    // Options whose next argument is their value, such as a working directory.
    const VALUED: &[&str] = &[
        "executionpolicy",
        "windowstyle",
        "workingdirectory",
        "inputformat",
        "outputformat",
        "configurationname",
        "version",
        "psconsolefile",
        "settingsfile",
        "custompipename",
        "encodedcommand",
    ];
    let mut arguments = rest.iter();
    while let Some((start, argument)) = arguments.next() {
        let Some(flag) = argument.strip_prefix(['-', '/']) else {
            // No `-Command`: the first other argument starts the command or names the script.
            return payload_starts_agent(&line[*start..], Some(argument));
        };
        let flag = flag.trim_start_matches('-').to_ascii_lowercase();
        if flag.is_empty() {
            continue;
        }
        if "command".starts_with(&flag)
            || "file".starts_with(&flag)
            || matches!(flag.as_str(), "cwa" | "commandwithargs")
        {
            return arguments.next().is_some_and(|(start, argument)| {
                payload_starts_agent(&line[*start..], Some(argument))
            });
        }
        if matches!(
            flag.as_str(),
            "w" | "v" | "o" | "wd" | "ep" | "ec" | "e" | "if" | "of"
        ) || (flag.len() >= 2 && VALUED.iter().any(|option| option.starts_with(&flag)))
        {
            arguments.next();
        }
    }
    false
}

/// Whether a command starts an agent. `payload` is the rest of the command line as written and
/// `single` its first argument alone. The quotes around a payload may belong to the command line
/// or to the program's path, so each reading is checked.
fn payload_starts_agent(payload: &str, single: Option<&str>) -> bool {
    let payload = payload.trim().replace("\\\"", "\"");
    let inner = payload
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'));
    [Some(payload.as_str()), inner, single]
        .into_iter()
        .flatten()
        .any(|text| commands(text).iter().any(|words| starts_agent(words)))
}

/// Whether the script or module that node, bun or python runs is an agent.
fn script_is_agent(executable: &str, rest: &[(usize, String)]) -> bool {
    let python = executable.starts_with("python");
    let mut arguments = rest.iter().map(|(_, argument)| argument.as_str());
    while let Some(argument) = arguments.next() {
        match argument {
            "-m" if python => {
                return arguments
                    .next()
                    .is_some_and(|module| AGENTS.contains(&name(module).as_str()));
            }
            "-c" if python => return false,
            "-e" | "--eval" | "-p" | "--print" if !python => return false,
            "-W" | "-X" if python => {
                arguments.next();
            }
            "-r"
            | "--require"
            | "--import"
            | "--loader"
            | "--experimental-loader"
            | "-C"
            | "--conditions"
                if !python =>
            {
                arguments.next();
            }
            "run" | "x" if executable == "bun" => {}
            _ if argument.starts_with('-') => {}
            script => return AGENTS.contains(&name(script).as_str()),
        }
    }
    false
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
    AGENTS.contains(&executable.as_str())
        || packaged
        || (is_wrapper(&executable) && wraps_agent(&executable, &line))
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

    fn parent_is(image: &str, line: &str) -> HashMap<u32, Process> {
        let mut processes = terminal();
        let parent = processes.get_mut(&20).unwrap();
        parent.image = image.into();
        parent.command_line = line.into();
        processes
    }

    /// #359: a folder or argument with an agent's name is not the program a wrapper runs.
    #[test]
    fn an_agent_name_that_is_only_an_argument_passes() {
        for (image, line) in [
            ("cmd.exe", r"cmd.exe /k cd /d C:\src\codex"),
            ("cmd.exe", r#"cmd /s /k "cd /d "C:\my src\codex"""#),
            (
                "cmd.exe",
                r#"cmd /c "git -C C:\src\claude status && dir codex""#,
            ),
            (
                "pwsh.exe",
                r"pwsh.exe -NoExit -WorkingDirectory C:\src\codex",
            ),
            (
                "pwsh.exe",
                r#"pwsh -NoExit -Command "Set-Location C:\src\codex""#,
            ),
            (
                "powershell.exe",
                r"powershell -ExecutionPolicy Bypass -File C:\codex\build.ps1",
            ),
            ("bash.exe", r#"bash -c "cd /c/src/codex && make""#),
            ("bash.exe", r"bash --login -i"),
            ("node.exe", r"node C:\src\codex\server.js claude"),
            ("python.exe", r"python -X utf8 C:\tools\build.py codex"),
        ] {
            let result = verify(&parent_is(image, line));
            assert!(result.is_ok(), "{line}: {result:?}");
        }
    }

    #[test]
    fn a_wrapper_that_runs_an_agent_is_refused() {
        for (image, line) in [
            ("cmd.exe", "cmd /c claude -p hi"),
            ("cmd.exe", "cmd.exe /d/cclaude"),
            ("cmd.exe", r#"cmd /c "C:\Program Files\x\claude.cmd""#),
            (
                "cmd.exe",
                r#"cmd /s /c ""C:\Program Files\x\claude.cmd" -p hi""#,
            ),
            ("cmd.exe", r"cmd /c cd /d C:\work && call codex"),
            ("cmd.exe", r#"cmd /c start "my title" /b claude"#),
            ("cmd.exe", "cmd /c npx -y @openai/codex"),
            (
                "pwsh.exe",
                r#"pwsh -NoProfile -Command "& 'C:\a b\claude.ps1' -p""#,
            ),
            ("pwsh.exe", r#"pwsh -c "cd C:\x; codex exec""#),
            ("powershell.exe", r"powershell -ep Bypass C:\bin\claude.ps1"),
            ("powershell.exe", r#"powershell -Command "cmd /c claude""#),
            ("bash.exe", r#"bash -lc "FOO=1 exec claude""#),
            ("bash.exe", r#"bash -c "cd x; codex" _"#),
            ("env.exe", "env -i FOO=1 claude"),
            ("node.exe", r#"node -r x "C:\a b\claude.js""#),
            ("python.exe", "python -m codex"),
            ("bun.exe", "bun x opencode"),
        ] {
            let result = verify(&parent_is(image, line));
            assert!(result.is_err(), "{line}");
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

use std::{
    borrow::Cow,
    env,
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    str::FromStr,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    call_policy::DEFAULT_TIMEOUT,
    jobs,
    quota::Quota,
    room::{CostEntry, Room, atomic_write},
};

pub trait Adapter {
    fn name(&self) -> &str;
    fn call(&self, room: &Room, prompt: &str) -> Result<Turn>;
    fn interactive_cmd(&self, room: &Room) -> Option<Command>;
    fn quota(&self, room: &Room) -> Quota;
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug)]
pub struct Turn {
    pub session_id: String,
    pub text: String,
    pub usage: Usage,
    pub seconds: f64,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub const ALL: [Self; 5] = [Self::Low, Self::Medium, Self::High, Self::Xhigh, Self::Max];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl FromStr for Effort {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|level| level.name() == value)
            .with_context(|| {
                format!("unsupported effort {value:?}; expected low, medium, high, xhigh, or max")
            })
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub home: PathBuf,
    pub model: Option<String>,
    pub args: Vec<String>,
    pub effort: Option<Effort>,
    pub estimate: Option<f64>,
    pub timeout: Duration,
    pub local_ctl: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            home: env::var_os("HOME").map(PathBuf::from).unwrap_or_default(),
            model: None,
            args: Vec::new(),
            effort: None,
            estimate: None,
            local_ctl: env::var_os("ROOMIA_LOCAL_CTL")
                .map(PathBuf::from)
                .unwrap_or_else(|| "llm-local".into()),
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

impl Config {
    pub(crate) fn effort_arg(&self, cmd: &mut Command) {
        if let Some(effort) = self.effort {
            cmd.args(["--effort", effort.name()]);
        }
    }

    pub fn effective_model(&self, agent: &str) -> Option<String> {
        let model = self.model.as_ref()?;
        if matches!(agent, "opencode" | "local")
            && let Some(effort) = self.effort
        {
            let base = model
                .split_once('#')
                .map_or(model.as_str(), |(base, _)| base);
            return Some(format!("{base}#{}", effort.name()));
        }
        Some(model.clone())
    }

    pub(crate) fn model_arg(&self, cmd: &mut Command, flag: &str) {
        if let Some(model) = &self.model {
            cmd.args([flag, model]);
        }
    }
}

pub(crate) fn call(
    agent: &str,
    room: &Room,
    config: &Config,
    prompt: &str,
    run: impl FnOnce(Option<&str>, &str) -> Result<Turn>,
) -> Result<Turn> {
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(room.path().join(format!(".{agent}.lock")))?;
    if jobs::active() {
        loop {
            jobs::check_cancelled()?;
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(20)),
                Err(error) => return Err(error.into()),
            }
        }
    } else {
        lock.lock()?;
    }
    if jobs::active() {
        jobs::check_cancelled()?;
    }
    let session = room.read_session(agent)?;
    let marker = room.path().join(format!(".{agent}.interrupted"));
    let had_interruption = marker.try_exists()?;
    let prompt = workspace_prompt(room, prompt);
    let prompt = if had_interruption {
        format!("Your previous request was cancelled before it finished; ignore it unless this message repeats it.\n{prompt}").into()
    } else {
        prompt
    };
    let started = Instant::now();
    let result = run(session.as_deref(), &prompt);
    let cancelled = if jobs::active() {
        jobs::check_cancelled()
    } else {
        Ok(())
    };
    if cancelled.is_err()
        || result
            .as_ref()
            .is_err_and(|error| error.is::<CallTimeout>())
    {
        atomic_write(&marker, b"")?;
    } else if had_interruption {
        fs::remove_file(&marker)?;
    }
    cancelled?;
    let mut turn = result?;
    turn.seconds = started.elapsed().as_secs_f64();
    room.set_session(agent, &turn.session_id)?;
    room.log_cost(CostEntry {
        time: Utc::now(),
        agent: agent.into(),
        model: config.effective_model(agent),
        effort: config.effort,
        note: (agent == "opencode" && config.effort.is_some() && config.model.is_none())
            .then(|| "Effort ignored: OpenCode needs a model to select a variant.".into()),
        input_tokens: turn.usage.input_tokens,
        cached_tokens: turn.usage.cached_tokens,
        output_tokens: turn.usage.output_tokens,
        seconds: turn.seconds,
        session: turn.session_id.clone(),
    })?;
    Ok(turn)
}

pub(crate) fn json_lines(bytes: &[u8]) -> impl Iterator<Item = Value> + '_ {
    bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
}

pub(crate) fn turn(session: Option<&str>, text: Option<&str>, usage: Usage) -> Result<Turn> {
    Ok(Turn {
        session_id: session
            .filter(|id| !id.is_empty())
            .context("CLI did not return a session ID")?
            .into(),
        text: text.context("CLI did not return a reply")?.into(),
        usage,
        seconds: 0.0,
    })
}

pub(crate) fn tokens(usage: &Value, key: &str) -> u64 {
    usage[key].as_u64().unwrap_or_default()
}

pub(crate) fn command(agent: &str, workspace: &Path) -> Command {
    let mut cmd = Command::new(agent);
    cmd.current_dir(workspace);
    cmd
}

pub(crate) fn workspace_prompt<'a>(room: &Room, prompt: &'a str) -> Cow<'a, str> {
    match room.notes_dir() {
        Some(dir) => format!(
            "Room notes (minutes.md, board.md, memory/, deliverables/) are in {}.\n{prompt}",
            dir.display()
        )
        .into(),
        None => prompt.into(),
    }
}

pub(crate) struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    /// Fails with the CLI's own error text (last lines of stderr, or stdout if stderr is empty).
    pub fn ensure_success(&self, cli: &str) -> Result<()> {
        if self.status.success() {
            return Ok(());
        }
        let source = if self.stderr.iter().any(|b| !b.is_ascii_whitespace()) {
            &self.stderr
        } else {
            &self.stdout
        };
        let text = String::from_utf8_lossy(source);
        let background = jobs::active();
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| {
                !line.trim().is_empty()
                    && !(background && serde_json::from_str::<Value>(line).is_ok())
            })
            .collect();
        if background && lines.is_empty() {
            bail!("{cli} CLI exited with {}; see the job log", self.status);
        }
        let tail = lines[lines.len().saturating_sub(ERROR_LINES)..].join("\n");
        bail!("{cli} CLI exited with {}:\n{tail}", self.status)
    }
}

const ERROR_LINES: usize = 20;

#[derive(Debug)]
pub struct CallTimeout(Duration);

impl std::fmt::Display for CallTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CLI timed out after {} seconds", self.0.as_secs_f64())
    }
}

impl std::error::Error for CallTimeout {}

enum Message {
    Line(Vec<u8>),
    StdoutDone(std::io::Result<()>),
    Stderr(Vec<u8>),
    StderrDone(std::io::Result<()>),
}

pub(crate) fn spawn(
    cmd: Command,
    timeout: Duration,
    on_line: impl FnMut(&[u8]) -> Result<()>,
) -> Result<Output> {
    spawn_checked(cmd, timeout, on_line, || Ok(()))
}

pub(crate) fn spawn_checked(
    mut cmd: Command,
    timeout: Duration,
    mut on_line: impl FnMut(&[u8]) -> Result<()>,
    mut check: impl FnMut() -> Result<()>,
) -> Result<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    if jobs::active() {
        jobs::check_cancelled()?;
    }
    let mut child = cmd.spawn().context("could not start CLI")?;
    let started = Instant::now();
    let stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let (send, recv) = mpsc::sync_channel(32);
    let send_err = send.clone();

    let result = (|| {
        thread::Builder::new().spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = Vec::new();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if send.send(Message::Line(line)).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        let _ = send.send(Message::StdoutDone(Err(error)));
                        return;
                    }
                }
            }
            let _ = send.send(Message::StdoutDone(Ok(())));
        })?;
        thread::Builder::new().spawn(move || {
            let mut buffer = [0; 8192];
            loop {
                match stderr.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(size) => {
                        if send_err
                            .send(Message::Stderr(buffer[..size].to_vec()))
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(error) => {
                        let _ = send_err.send(Message::StderrDone(Err(error)));
                        return;
                    }
                }
            }
            let _ = send_err.send(Message::StderrDone(Ok(())));
        })?;

        let mut stdout = Vec::new();
        let mut stdout_done = false;
        let mut stderr = Vec::new();
        let mut stderr_done = false;
        let log_output = jobs::active();
        while started.elapsed() < timeout {
            if log_output {
                jobs::check_cancelled()?;
            }
            check()?;
            if stdout_done
                && stderr_done
                && let Some(status) = child.try_wait()?
            {
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            let wait = timeout
                .saturating_sub(started.elapsed())
                .min(Duration::from_millis(20));
            match recv.recv_timeout(wait) {
                Ok(Message::Line(line)) => {
                    if log_output {
                        jobs::output(&line)?;
                    }
                    on_line(&line)?;
                    stdout.extend(line);
                }
                Ok(Message::StdoutDone(result)) => {
                    result?;
                    stdout_done = true;
                }
                Ok(Message::Stderr(bytes)) => {
                    if log_output {
                        jobs::output(&bytes)?;
                    }
                    stderr.extend(bytes);
                }
                Ok(Message::StderrDone(result)) => {
                    result?;
                    stderr_done = true;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => thread::sleep(wait),
            }
        }
        Err(CallTimeout(timeout).into())
    })();
    if result.is_err() {
        terminate(&mut child);
    }
    result
}

fn terminate(child: &mut Child) {
    #[cfg(target_os = "linux")]
    {
        use nix::{
            sys::signal::{Signal, killpg},
            unistd::Pid,
        };
        let _ = killpg(Pid::from_raw(child.id() as i32), Signal::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_points_to_room_only_for_a_separate_workspace() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room_path = dir.path().join("room");
        let room = Room::init(&room_path)?;
        assert_eq!(workspace_prompt(&room, "Do the task"), "Do the task");

        let room = Room::init_with_workspace(&room_path, Some(dir.path()))?;
        assert_eq!(
            workspace_prompt(&room, "Do the task"),
            format!(
                "Room notes (minutes.md, board.md, memory/, deliverables/) are in {}.\nDo the task",
                room.path().display()
            )
        );
        Ok(())
    }
}

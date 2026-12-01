use std::{
    borrow::Cow,
    collections::BTreeSet,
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
use serde_json::{Value, json};

use crate::{
    call_policy::{Continue, DEFAULT_TIMEOUT, OnMaxContext, SessionOptions},
    jobs::{self, Jobs},
    quota::Quota,
    room::{CostEntry, Room, atomic_write},
    workspace_diff::WorkspaceDiff,
};

pub trait Adapter {
    fn name(&self) -> &str;
    fn call(&self, room: &Room, prompt: &str) -> Result<Turn>;
    fn interactive_cmd(&self, room: &Room) -> Option<Command>;
    fn quota(&self, room: &Room) -> Quota;
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
}

impl Usage {
    pub(crate) fn add(&mut self, usage: Self) {
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(usage.cached_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
    }

    pub(crate) fn since(self, previous: Self) -> Self {
        if self.input_tokens < previous.input_tokens {
            return self;
        }
        Self {
            input_tokens: self.input_tokens - previous.input_tokens,
            cached_tokens: self.cached_tokens.saturating_sub(previous.cached_tokens),
            output_tokens: self.output_tokens.saturating_sub(previous.output_tokens),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct CallMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_start: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_end: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<u64>,
}

impl CallMetrics {
    pub(crate) fn request(&mut self, input_tokens: Option<u64>) {
        if self.steps.is_none() {
            self.context_start = input_tokens;
        }
        self.context_end = input_tokens;
        *self.steps.get_or_insert(0) += 1;
    }
}

#[derive(Debug)]
pub struct Turn {
    pub session_id: String,
    pub text: String,
    pub usage: Usage,
    pub seconds: f64,
    pub metrics: CallMetrics,
    pub(crate) session_totals: Option<Usage>,
}

impl Turn {
    pub fn result(&self, agent: &str, config: &Config) -> Value {
        let mut result = json!({
            "agent": agent,
            "model": config.effective_model(agent),
            "effort": config.effort,
            "text": self.text,
            "session_id": self.session_id,
            "input_tokens": self.usage.input_tokens,
            "cached_tokens": self.usage.cached_tokens,
            "output_tokens": self.usage.output_tokens,
            "seconds": self.seconds,
        });
        if let (Some(result), Value::Object(metrics)) =
            (result.as_object_mut(), json!(self.metrics))
        {
            result.extend(metrics);
        }
        result
    }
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
    pub sessions: SessionOptions,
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
            sessions: SessionOptions::default(),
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

#[derive(Default)]
pub(crate) struct SessionRun {
    pub resume: Option<String>,
    pub compact: Option<u64>,
    pub(crate) observed: Option<String>,
    pub(crate) measured: Option<MeasuredUsage>,
}

#[derive(Clone, Copy)]
pub(crate) struct MeasuredUsage {
    pub usage: Usage,
    pub totals: Option<Usage>,
    pub metrics: CallMetrics,
}

impl SessionRun {
    pub(crate) fn observe(&mut self, event: &Value, key: &str) {
        if let Some(id) = event[key].as_str().filter(|id| !id.is_empty()) {
            self.observed = Some(id.into());
        }
    }
}

pub(crate) fn call(
    agent: &str,
    room: &Room,
    config: &Config,
    prompt: &str,
    run: impl FnOnce(&mut SessionRun, &str) -> Result<Turn>,
) -> Result<Turn> {
    let jobs = Jobs::new(room);
    let Some(job) = jobs::current_id() else {
        return jobs.run_sync(
            agent,
            config,
            prompt,
            |_| call(agent, room, config, prompt, run),
            |turn| turn.result(agent, config),
        );
    };
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(room.path().join(format!(".{agent}.lock")))?;
    if jobs::cancellable() {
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
    if jobs::cancellable() {
        jobs::check_cancelled()?;
    }
    let options = &config.sessions;
    let costs = if options.continuation == Continue::Latest(false) {
        Vec::new()
    } else {
        room.costs()?
    };
    let resume = match &options.continuation {
        Continue::Latest(false) => None,
        Continue::Latest(true) => {
            let last_cost = costs
                .iter()
                .rev()
                .find(|entry| entry.agent == agent)
                .map(|entry| (entry.time, entry.session.clone()));
            jobs.latest_session(agent)?
                .into_iter()
                .chain(last_cost)
                .max()
                .map(|(_, id)| id)
        }
        Continue::Job(id) => Some(jobs.session_job(id, Some(agent))?.session),
    };
    let previous = || {
        costs.iter().rev().filter(|entry| {
            entry.agent == agent && resume.as_deref() == Some(entry.session.as_str())
        })
    };
    let mut note = (agent == "opencode" && config.effort.is_some() && config.model.is_none())
        .then(|| "Effort ignored: OpenCode needs a model to select a variant.".to_owned());
    let mut session = SessionRun::default();
    let mut prompt = workspace_prompt(room, prompt);
    if options.max_context > 0
        && previous()
            .find_map(|entry| entry.metrics.context_end)
            .is_some_and(|size| size > options.max_context)
    {
        if options.on_max_context == OnMaxContext::Compact {
            if agent == "codex"
                || agent == "claude"
                    && crate::adapters::claude::supports_compact(room, options.max_context)
            {
                session.compact = Some(options.max_context);
            } else {
                let message = "Requested CLI compaction is unavailable at this limit. Started a fresh session with a summary.";
                note =
                    Some(note.map_or_else(|| message.into(), |note| format!("{note} {message}")));
            }
        }
        if session.compact.is_none() {
            if let Some((id, previous_session)) =
                previous().find_map(|entry| Some((entry.job.as_deref()?, entry.session.as_str())))
            {
                let summary = jobs.previous_task(id, agent, previous_session)?;
                prompt = format!("{summary}\n\nCurrent task\n{prompt}").into();
            }
        } else {
            session.resume.clone_from(&resume);
        }
    } else {
        session.resume.clone_from(&resume);
    }
    let marker = room.path().join(format!(".{agent}.interrupted"));
    let mut interrupted: BTreeSet<String> = match fs::read(&marker) {
        Ok(bytes) if bytes.is_empty() => BTreeSet::new(),
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
        Err(error) => return Err(error.into()),
    };
    let had_interruption = session
        .resume
        .as_ref()
        .is_some_and(|id| interrupted.contains(id));
    let prompt = if had_interruption {
        format!("Your previous request was cancelled before it finished; ignore it unless this message repeats it.\n{prompt}").into()
    } else {
        prompt
    };
    let workspace = WorkspaceDiff::capture(&room.workspace());
    let started = Instant::now();
    let mut result = run(&mut session, &prompt);
    let seconds = started.elapsed().as_secs_f64();
    let cancelled = if jobs::cancellable() {
        jobs::check_cancelled()
    } else {
        Ok(())
    };
    let measurement = if let Ok(turn) = &mut result {
        turn.seconds = seconds;
        if let Some(totals) = turn.session_totals {
            let baseline = previous().find_map(|entry| {
                entry
                    .session_totals
                    .or_else(|| entry.job.is_none().then(|| entry.usage()))
            });
            if let Some(measured) = session
                .measured
                .filter(|sample| sample.totals == Some(totals))
            {
                turn.usage = measured.usage;
            } else if session.resume.as_deref() == Some(turn.session_id.as_str())
                && let Some(baseline) = baseline
            {
                turn.usage = totals.since(baseline);
            }
        }
        Some(MeasuredUsage {
            usage: turn.usage,
            totals: turn.session_totals,
            metrics: turn.metrics,
        })
    } else {
        session.measured
    };
    let session_id = result
        .as_ref()
        .ok()
        .map(|turn| turn.session_id.as_str())
        .or(session.observed.as_deref())
        .or(session.resume.as_deref());
    if let Some(id) = session_id {
        let changed =
            if cancelled.is_err() || result.as_ref().is_err_and(|err| err.is::<CallTimeout>()) {
                interrupted.insert(id.to_owned())
            } else {
                result.is_ok() && had_interruption && interrupted.remove(id)
            };
        if changed {
            atomic_write(&marker, &serde_json::to_vec(&interrupted)?)?;
        }
        let reply = result.as_ref().ok().map(|turn| turn.text.as_str());
        jobs.record_call(&job, id, reply, workspace.and_then(WorkspaceDiff::changes))?;
        if result.is_ok() || session.observed.is_some() {
            room.set_session(agent, id)?;
        }
        if let Some(measurement) = measurement {
            room.log_cost(CostEntry {
                time: Utc::now(),
                agent: agent.into(),
                model: config.effective_model(agent),
                effort: config.effort,
                note,
                input_tokens: measurement.usage.input_tokens,
                cached_tokens: measurement.usage.cached_tokens,
                output_tokens: measurement.usage.output_tokens,
                seconds,
                session: id.into(),
                job: Some(job),
                metrics: measurement.metrics,
                session_totals: measurement.totals,
            })?;
        }
    }
    cancelled?;
    result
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
        metrics: CallMetrics::default(),
        session_totals: None,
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
        let background = jobs::cancellable();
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
    if jobs::cancellable() {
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
            if jobs::cancellable() {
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

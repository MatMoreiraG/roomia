use super::{Turn, env_allowed, passed_value};
use crate::activity;
use crate::jobs;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use serde_json::Value;
use std::env;
use std::ffi::OsStr;
#[cfg(any(unix, test))]
use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    /// Keep a specific failure event. Otherwise a nonzero exit wins over partial text.
    pub(crate) fn check_exit(
        &self,
        cli: &str,
        parsed: &Result<Turn>,
        error_prefix: &str,
    ) -> Result<()> {
        if parsed
            .as_ref()
            .is_err_and(|error| error.to_string().starts_with(error_prefix))
        {
            return Ok(());
        }
        self.ensure_success(cli)
    }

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
pub enum CallTimeout {
    Idle(Duration),
    Hard(Duration),
}

impl std::fmt::Display for CallTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Idle(limit) => write!(
                f,
                "CLI timed out after {} seconds without output",
                limit.as_secs_f64()
            ),
            Self::Hard(limit) => write!(
                f,
                "CLI timed out after {} seconds (hard limit)",
                limit.as_secs_f64()
            ),
        }
    }
}

impl std::error::Error for CallTimeout {}

enum Message {
    Stdout(Vec<u8>),
    StdoutDone(std::io::Result<()>),
    Stderr(Vec<u8>),
    StderrDone(std::io::Result<()>),
}

/// How long a CLI may keep running after it printed its final event (Claude's `result`) before
/// roomia stops its process group and finishes the job with that result (T45, job `eytp1`).
pub(crate) const RESULT_EXIT_GRACE: Duration = Duration::from_secs(30);

/// How long a user's Claude `Stop` hook may run after the final reply before roomia stops the CLI
/// and finishes the job with that reply (#372).
pub(super) const STOP_HOOK_GRACE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
pub(crate) struct ProcessLimits {
    pub(super) hard: Duration,
    pub(super) idle: Option<Duration>,
    pub(super) spent: Duration,
    pub(super) cli: bool,
    pub(super) log: bool,
    pub(super) output_limit: Option<usize>,
    /// Time allowed to exit after the final event; only `spawn_until_final` reads it.
    pub(super) result_grace: Duration,
    /// How long a `Stop` hook may run after the final reply; only the Claude adapter reads it.
    pub(crate) stop_hook_grace: Duration,
}

impl From<Duration> for ProcessLimits {
    fn from(hard: Duration) -> Self {
        Self {
            hard,
            idle: None,
            spent: Duration::ZERO,
            cli: false,
            log: true,
            output_limit: None,
            result_grace: RESULT_EXIT_GRACE,
            stop_hook_grace: STOP_HOOK_GRACE,
        }
    }
}

impl ProcessLimits {
    pub(crate) fn for_cli(self) -> Self {
        Self { cli: true, ..self }
    }

    pub(crate) fn silent(self) -> Self {
        Self { log: false, ..self }
    }

    /// Short idle and grace limits for tests of the end-of-job paths; `grace` is both the exit
    /// grace and the Stop hook grace.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn with_grace(self, idle: Duration, grace: Duration) -> Self {
        Self {
            idle: Some(idle),
            result_grace: grace,
            stop_hook_grace: grace,
            ..self
        }
    }

    pub(crate) fn remaining(self, elapsed: Duration) -> Result<Self> {
        let spent = self.spent.saturating_add(elapsed);
        if spent >= self.hard {
            return Err(CallTimeout::Hard(self.hard).into());
        }
        Ok(Self { spent, ..self })
    }
}

pub(crate) fn spawn(
    cmd: Command,
    limits: impl Into<ProcessLimits>,
    on_line: impl FnMut(&[u8]) -> Result<()>,
) -> Result<Output> {
    spawn_checked(cmd, limits, on_line, || Ok(()))
}

pub(crate) fn missing_program_error(program: &str) -> anyhow::Error {
    let name = std::path::Path::new(program)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let message = match name.as_ref() {
        "bwrap" => "bubblewrap (bwrap) is not installed. Install with `pacman -S bubblewrap` on Arch or `apt install bubblewrap` on Debian/Ubuntu.".to_owned(),
        "git" | "git.exe" => "git was not found in the system's program folders (roomia never takes it from PATH). Install the git package, or set ROOMIA_GIT to the full path of git.".to_owned(),
        _ => format!("{name} is not installed. Install it and ensure it is on PATH."),
    };
    std::io::Error::new(std::io::ErrorKind::NotFound, message).into()
}

/// Run a provider command without terminal input or job logging.
pub fn capture(cmd: Command, timeout: Duration) -> Result<Output> {
    spawn(
        cmd,
        ProcessLimits {
            log: false,
            ..timeout.into()
        },
        |_| Ok(()),
    )
}

/// Capture a catalog without logging, with a bound on stdout and stderr together.
pub(crate) fn capture_model_catalog(cmd: Command, timeout: Duration) -> Result<Output> {
    watch_model_catalog(cmd, timeout, |_| Ok(()))
}

/// As [`capture_model_catalog`] for a server: it is stopped when `on_line` fails.
pub(crate) fn watch_model_catalog(
    cmd: Command,
    timeout: Duration,
    on_line: impl FnMut(&[u8]) -> Result<()>,
) -> Result<Output> {
    spawn(
        cmd,
        ProcessLimits {
            log: false,
            output_limit: Some(16 << 20),
            ..timeout.into()
        },
        on_line,
    )
}

/// Keep the private, initially empty directory alive until the CLI exits. The account
/// environment still selects the login, but the CLI must not discover a project in the
/// caller's working directory or in a shared temporary directory.
pub(crate) fn probe_directory(cmd: &mut Command) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("roomia-probe-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let dir = builder.tempdir()?;
    cmd.current_dir(dir.path()).env("PWD", dir.path());
    Ok(dir)
}

/// Starts a CLI login check with only [`BASE_ENV`] and the session bus, where a login may sit in
/// the desktop keyring.
pub(crate) fn login_check_command(program: &OsStr) -> Command {
    let mut cmd = roomia_platform::cli::command(program);
    cmd.env_clear();
    let names = ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"];
    for (key, value) in env::vars_os() {
        if !env_allowed(&key, &[], &names, &[], cfg!(windows)) {
            continue;
        }
        match passed_value(&key, &value) {
            Some(Some(clean)) => cmd.env(key, clean),
            Some(None) => cmd.env(key, value),
            None => continue,
        };
    }
    cmd
}

/// Runs a status command without opening a pipe for any of its output.
pub(crate) fn quiet_exit_code(mut cmd: Command, timeout: Duration) -> Option<i32> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) => {}
            Err(_) => break,
        }
        thread::sleep(remaining.min(Duration::from_millis(20)));
    }
    terminate(&mut child);
    None
}

pub(crate) fn spawn_checked(
    cmd: Command,
    limits: impl Into<ProcessLimits>,
    on_line: impl FnMut(&[u8]) -> Result<()>,
    check: impl FnMut() -> Result<()>,
) -> Result<Output> {
    spawn_checked_observed(cmd, limits, |_| {}, on_line, check)
}

/// `spawn_checked` that also tells `spawned` the pid of the child once it runs (it leads its own
/// process group), so the caller can watch the process tree while the call lasts.
pub(crate) fn spawn_checked_observed(
    cmd: Command,
    limits: impl Into<ProcessLimits>,
    spawned: impl FnOnce(u32),
    mut on_line: impl FnMut(&[u8]) -> Result<()>,
    check: impl FnMut() -> Result<()>,
) -> Result<Output> {
    spawn_watched(
        cmd,
        limits.into(),
        spawned,
        |line| on_line(line).map(|()| StreamLine::Output),
        |_| Ok(()),
        check,
    )
    .map(|(output, _)| output)
}

/// `spawn_checked` that also hands every raw stderr chunk to `on_stderr`; an error from it stops
/// the process group and fails the call.
pub(crate) fn spawn_checked_stderr(
    cmd: Command,
    limits: impl Into<ProcessLimits>,
    mut on_line: impl FnMut(&[u8]) -> Result<()>,
    on_stderr: impl FnMut(&[u8]) -> Result<()>,
) -> Result<Output> {
    spawn_watched(
        cmd,
        limits.into(),
        |_| {},
        |line| on_line(line).map(|()| StreamLine::Output),
        on_stderr,
        || Ok(()),
    )
    .map(|(output, _)| output)
}

/// What one line of a CLI's stream means for the limits of the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamLine {
    /// Output: the idle limit starts again.
    Output,
    /// A sign of life that is not the agent's work: the idle limit runs on.
    Quiet,
    /// The final event: the process now has `result_grace` to exit.
    Final,
    /// The reply is complete though no final event came: stop the process group now.
    Stop,
}

/// `spawn` for a CLI whose stream has a final event. `on_line` returns [`StreamLine::Final`] on
/// that event. From then on the process gets `result_grace` to exit; if it, or a background child
/// it left in its process group, is still running, roomia stops the group and returns what was
/// read, with `true`. The idle and hard limits no longer end the call with a timeout once the
/// final event was seen. [`StreamLine::Stop`] ends the call the same way without a grace. A call
/// with neither behaves as `spawn`.
pub(crate) fn spawn_until_final(
    cmd: Command,
    limits: ProcessLimits,
    on_line: impl FnMut(&[u8]) -> Result<StreamLine>,
) -> Result<(Output, bool)> {
    spawn_watched(cmd, limits, |_| {}, on_line, |_| Ok(()), || Ok(()))
}

fn spawn_watched(
    mut cmd: Command,
    limits: ProcessLimits,
    spawned: impl FnOnce(u32),
    mut on_line: impl FnMut(&[u8]) -> Result<StreamLine>,
    mut on_stderr: impl FnMut(&[u8]) -> Result<()>,
    mut check: impl FnMut() -> Result<()>,
) -> Result<(Output, bool)> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    if let Some(lock) = super::follow_up::BATCH_FIX_LOCK
        .with_borrow(|lock| lock.as_ref().map(fs::File::try_clone).transpose())?
    {
        // The file is empty, keeping the usual EOF on stdin while the CLI holds the lock.
        cmd.stdin(Stdio::from(lock));
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    if jobs::cancellable() {
        jobs::check_cancelled()?;
    }
    let program = cmd.get_program().to_string_lossy().into_owned();
    let dir = cmd.get_current_dir().map(|dir| dir.display().to_string());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(missing_program_error(&program));
        }
        Err(error) => {
            return Err(error).with_context(|| match &dir {
                Some(dir) => format!("could not start {program} in {dir}"),
                None => format!("could not start {program}"),
            });
        }
    };
    if limits.cli {
        jobs::update_cli(|cli| cli.spawned = true);
    }
    spawned(child.id());
    let started = Instant::now();
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let (send, recv) = mpsc::sync_channel(32);
    let send_err = send.clone();

    let result = (|| {
        thread::Builder::new().spawn(move || {
            let mut buffer = [0; 8192];
            loop {
                match stdout.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(size) => {
                        if send.send(Message::Stdout(buffer[..size].to_vec())).is_err() {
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
        let mut line_start = 0;
        let mut last_output = started;
        let mut stdout_done = false;
        let mut stderr = Vec::new();
        let mut stderr_done = false;
        let mut files = limits.idle.and_then(|_| activity::Poller::start());
        let log_output = limits.log && jobs::active();
        let mut stdout_line = |line: &[u8]| {
            if log_output {
                jobs::output(line);
            }
            if limits.cli {
                jobs::observe_cli_output(line);
            }
            on_line(line)
        };
        // When the final event arrived: the process then has `result_grace` to exit.
        let mut final_at: Option<Instant> = None;
        // The last complete line that counts was `StreamLine::Stop`.
        let mut stop = false;
        // When the last bytes of a line that is not complete yet arrived. They count as output
        // until the whole line can be judged.
        let mut partial_at: Option<Instant> = None;
        loop {
            let status = child.try_wait()?;
            if limits.cli && status.is_some_and(|status| status.success()) {
                jobs::update_cli(|cli| cli.succeeded = true);
            }
            if jobs::cancellable() {
                jobs::check_cancelled()?;
            }
            check()?;
            if limits.cli
                && status.is_none()
                && let Err(error) = crate::share_watch::check()
                && child.try_wait()?.is_none()
            {
                return Err(error.into());
            }
            if stdout_done
                && stderr_done
                && let Some(status) = status
            {
                return Ok((
                    Output {
                        status,
                        stdout,
                        stderr,
                    },
                    false,
                ));
            }
            let now = Instant::now();
            let waited = final_at.map(|at| now - at);
            if stop || waited.is_some_and(|waited| waited >= limits.result_grace) {
                let output = stop_after_result(&mut child, stdout, stderr, log_output, waited)?;
                return Ok((output, true));
            }
            if files.as_mut().is_some_and(|files| files.active(now)) {
                last_output = now;
            }
            let hard_left = limits
                .hard
                .saturating_sub(limits.spent.saturating_add(now - started));
            let counted_output = partial_at.map_or(last_output, |at| at.max(last_output));
            let idle_left = limits
                .idle
                .map(|idle| idle.saturating_sub(now - counted_output));
            let timeout = if hard_left.is_zero() {
                Some(CallTimeout::Hard(limits.hard))
            } else {
                limits
                    .idle
                    .zip(idle_left)
                    .filter(|(_, remaining)| remaining.is_zero())
                    .map(|(idle, _)| CallTimeout::Idle(idle))
            };
            if let Some(timeout) = timeout {
                if final_at.is_none() && !stdout_done && line_start < stdout.len() {
                    // A final JSON event can arrive without a newline before the CLI stalls.
                    match stdout_line(&stdout[line_start..]) {
                        Ok(StreamLine::Final) => final_at = Some(now),
                        Ok(StreamLine::Stop) => stop = true,
                        Ok(StreamLine::Output | StreamLine::Quiet) | Err(_) => {}
                    }
                }
                // After the final event the reply is complete: stop the CLI, not the job.
                if stop || final_at.is_some() {
                    let waited = final_at.map(|at| now - at);
                    let output = stop_after_result(&mut child, stdout, stderr, log_output, waited)?;
                    return Ok((output, true));
                }
                return Err(timeout.into());
            }
            let grace_left = final_at.map(|at| limits.result_grace.saturating_sub(now - at));
            let wait = hard_left
                .min(idle_left.unwrap_or(hard_left))
                .min(grace_left.unwrap_or(hard_left))
                .min(Duration::from_millis(20));
            match recv.recv_timeout(wait) {
                Ok(Message::Stdout(bytes)) => {
                    anyhow::ensure!(
                        limits
                            .output_limit
                            .is_none_or(|max| stdout.len() + stderr.len() + bytes.len() <= max),
                        "CLI output exceeded its limit"
                    );
                    let read_at = Instant::now();
                    let offset = stdout.len();
                    stdout.extend(&bytes);
                    for (i, _) in bytes.iter().enumerate().filter(|(_, byte)| **byte == b'\n') {
                        let end = offset + i + 1;
                        let kind = stdout_line(&stdout[line_start..end])?;
                        match kind {
                            StreamLine::Output => {}
                            StreamLine::Quiet => {
                                line_start = end;
                                continue;
                            }
                            StreamLine::Final => {
                                final_at.get_or_insert(read_at);
                            }
                            StreamLine::Stop => {}
                        }
                        // A later line takes a stop back: the CLI went on.
                        stop = kind == StreamLine::Stop;
                        if !stop {
                            last_output = read_at;
                        }
                        line_start = end;
                    }
                    partial_at = (line_start < stdout.len()).then_some(read_at);
                }
                Ok(Message::StdoutDone(result)) => {
                    result?;
                    if line_start < stdout.len() {
                        match stdout_line(&stdout[line_start..])? {
                            StreamLine::Final => {
                                final_at.get_or_insert_with(Instant::now);
                            }
                            StreamLine::Stop => stop = true,
                            StreamLine::Output | StreamLine::Quiet => {}
                        }
                    }
                    line_start = stdout.len();
                    stdout_done = true;
                }
                Ok(Message::Stderr(bytes)) => {
                    anyhow::ensure!(
                        limits
                            .output_limit
                            .is_none_or(|max| stdout.len() + stderr.len() + bytes.len() <= max),
                        "CLI output exceeded its limit"
                    );
                    last_output = Instant::now();
                    if log_output {
                        jobs::output(&bytes);
                    }
                    on_stderr(&bytes)?;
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
    })();
    if result.is_err() {
        if limits.cli
            && child
                .try_wait()
                .is_ok_and(|status| status.is_some_and(|status| status.success()))
        {
            jobs::update_cli(|cli| cli.succeeded = true);
        }
        terminate(&mut child);
    }
    result
}

/// Stop a CLI that is still running, or whose process group still holds its output open,
/// `waited` after its final event, and record that in the job log. `waited` is `None` when the
/// caller ended the call with [`StreamLine::Stop`], without a final event.
fn stop_after_result(
    child: &mut Child,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    log: bool,
    waited: Option<Duration>,
) -> Result<Output> {
    // The CLI itself may have exited while a background child in its group keeps the pipes
    // open; `terminate` skips an exited CLI, so signal the group here as well. The group still
    // has members, so its id cannot have been reused.
    kill_groups(child);
    terminate(child);
    let status = child.wait()?;
    if log {
        let line = match waited {
            Some(waited) => format!(
                "\nroomia: the CLI was still running {:.0} s after its result event; stopped its process group and kept the result.\n",
                waited.as_secs_f64()
            ),
            None => "\nroomia: a Stop hook was still running after the final reply; stopped \
                     the CLI's process group and kept the reply.\n"
                .to_owned(),
        };
        jobs::output(line.as_bytes());
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn terminate(child: &mut Child) -> bool {
    if child.try_wait().is_ok_and(|status| status.is_some()) {
        return false;
    }
    kill_groups(child);
    let _ = child.kill();
    let _ = child.wait();
    true
}

/// Kill the CLI's process group (it leads one, see `spawn`), and on macOS first the groups of
/// its children that left it for a session of their own: roomwrap runs the command so, and
/// nothing stops that session when roomwrap dies (bubblewrap's `--die-with-parent` watches the
/// other way round). Once the command is gone roomwrap sweeps what it started and exits; it is
/// given the time that sweep can take, since killing it mid-sweep leaves the rest running.
fn kill_groups(child: &mut Child) {
    #[cfg(unix)]
    {
        use nix::{
            sys::signal::{Signal, killpg},
            unistd::{Pid, getsid},
        };
        let kill = |group: u32| {
            if let Ok(group) = roomia_platform::process::checked_group(i64::from(group)) {
                let _ = killpg(Pid::from_raw(group), Signal::SIGKILL);
            }
        };
        let own = child.id();
        let mut exited = false;
        if cfg!(target_os = "macos") {
            // Only groups in a session other than roomia's: one in roomia's session could be
            // a sibling's that a child joined.
            let ours = getsid(None).ok();
            let groups: Vec<u32> = roomia_platform::process::list()
                .into_iter()
                .filter(|process| process.parent == own && !process.exited)
                .filter_map(|process| process.group)
                .filter(|group| *group != own)
                .filter(|group| {
                    let session = getsid(Some(Pid::from_raw(*group as i32))).ok();
                    session.is_some() && session != ours
                })
                .collect();
            for group in &groups {
                kill(*group);
            }
            let wrapped = roomia_platform::process::command_line(own)
                .and_then(|argv| argv.into_iter().next())
                .is_some_and(|program| {
                    Path::new(&program)
                        .file_stem()
                        .is_some_and(|name| name == "roomwrap")
                });
            if wrapped && !groups.is_empty() {
                // roomwrap's sweep is bounded (thousands of passes); a minute covers it.
                let until = Instant::now() + Duration::from_secs(60);
                loop {
                    exited = child.try_wait().is_ok_and(|status| status.is_some());
                    if exited || Instant::now() >= until {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                if !exited {
                    jobs::output(
                        b"\nroomia: roomwrap was still clearing the sandboxed command's processes after a minute; stopped it, so some may still run.\n",
                    );
                }
            }
        }
        // Once the CLI is reaped its group id may go to another process.
        if !exited {
            kill(own);
        }
    }
    #[cfg(not(unix))]
    let _ = child;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{Usage, explain_timeout, turn};
    use crate::call_policy::DEFAULT_TIMEOUT;

    #[test]
    fn probes_get_separate_private_directories_until_they_finish() -> Result<()> {
        let mut cmd = Command::new("codex");
        let first = probe_directory(&mut cmd)?;
        let path = first.path().to_owned();
        assert_eq!(cmd.get_current_dir(), Some(path.as_path()));
        assert!(fs::read_dir(&path)?.next().is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o077, 0);
        }
        fs::write(path.join(".env"), "fixture")?;
        let second = probe_directory(&mut cmd)?;
        assert_ne!(second.path(), path);
        assert!(fs::read_dir(second.path())?.next().is_none());
        drop(first);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn empty_turns_fail_and_timeout_context_keeps_the_error_type() {
        for blank in ["", "  \n"] {
            assert!(turn(Some("id"), Some(blank), Usage::default()).is_err());
            assert!(turn(Some(blank), Some("answer"), Usage::default()).is_err());
        }
        for (timeout, hint) in [
            (CallTimeout::Idle(DEFAULT_TIMEOUT), "stalled"),
            (CallTimeout::Hard(DEFAULT_TIMEOUT), "wall time"),
        ] {
            let error = explain_timeout("chair-2", timeout.into());
            assert!(error.is::<CallTimeout>());
            assert!(error.to_string().contains("chair-2"));
            assert!(error.to_string().contains(hint));
        }
    }

    #[test]
    fn a_missing_program_gets_a_clear_install_message() {
        let message = |program: &str| {
            spawn_checked(
                Command::new(program),
                Duration::from_secs(5),
                |_| Ok(()),
                || Ok(()),
            )
            .err()
            .expect("a missing program cannot start")
            .to_string()
        };
        let cases: [(&str, &[&str]); 2] = [
            (
                "/nonexistent/roomia-test-cli",
                &["roomia-test-cli is not installed. Install it and ensure it is on PATH."],
            ),
            (
                "/nonexistent/bwrap",
                &[
                    "bubblewrap (bwrap) is not installed",
                    "pacman -S bubblewrap",
                    "apt install bubblewrap",
                ],
            ),
        ];
        for (program, parts) in cases {
            let message = message(program);
            for part in parts {
                assert!(message.contains(part), "{program}: {message}");
            }
        }
        // Git's message is pinned whole.
        assert_eq!(
            message("/nonexistent/git"),
            "git was not found in the system's program folders (roomia never takes it from PATH). Install the git package, or set ROOMIA_GIT to the full path of git."
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn idle_limit_counts_partial_stdout_and_stderr_but_hard_limit_still_applies() -> Result<()> {
        // The margins are wide enough that a loaded machine cannot stretch a `sleep` plus a
        // process spawn past the idle limit, nor the five short sleeps past the hard limit.
        let idle = Duration::from_millis(500);
        let hard = Duration::from_millis(1500);
        let limits = ProcessLimits {
            idle: Some(idle),
            ..hard.into()
        };
        let mut silent = roomia_platform::shell::posix();
        silent.args(["-c", "/bin/sleep 5"]);
        let error = spawn(silent, limits, |_| Ok(())).err().unwrap();
        assert!(
            matches!(error.downcast_ref::<CallTimeout>(), Some(CallTimeout::Idle(limit)) if *limit == idle)
        );

        for output in ["printf x", "printf x >&2"] {
            let mut active = roomia_platform::shell::posix();
            active.args([
                "-c",
                &format!("while :; do {output}; /bin/sleep 0.05; done"),
            ]);
            let error = spawn(active, limits, |_| Ok(())).err().unwrap();
            assert!(
                matches!(error.downcast_ref::<CallTimeout>(), Some(CallTimeout::Hard(limit)) if *limit == hard)
            );
        }
        let mut succeeds = roomia_platform::shell::posix();
        succeeds.args([
            "-c",
            "for n in 1 2 3 4 5; do printf x; /bin/sleep 0.08; done",
        ]);
        let mut lines = Vec::new();
        let output = spawn(succeeds, limits, |line| {
            lines.push(line.to_vec());
            Ok(())
        })?;
        assert!(output.status.success());
        assert_eq!(output.stdout, b"xxxxx");
        assert_eq!(lines, [b"xxxxx".to_vec()]);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn file_changes_in_watched_directories_reset_the_idle_timer() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let idle = Duration::from_secs(1);
        let limits = ProcessLimits {
            idle: Some(idle),
            ..Duration::from_secs(10).into()
        };
        // Silent on stdout and stderr, but writes a file every 100 ms for about 2.5 s. The idle
        // limit leaves almost a second of slack per write, so a busy machine cannot stall the
        // child or the poll loop long enough to trip it.
        let script = format!(
            "for n in $(seq 1 25); do echo $n > {}/out; /bin/sleep 0.1; done",
            dir.path().display()
        );
        let run = || {
            let mut cmd = roomia_platform::shell::posix();
            cmd.args(["-c", &script]);
            spawn(cmd, limits, |_| Ok(()))
        };
        let watch = activity::watch(
            dir.path(),
            vec![dir.path().to_owned()],
            Duration::from_millis(50),
        );
        assert!(run()?.status.success());
        drop(watch);

        // Without the watch the same silent CLI is killed by the idle timeout.
        let error = run().err().unwrap();
        assert!(matches!(
            error.downcast_ref::<CallTimeout>(),
            Some(CallTimeout::Idle(limit)) if *limit == idle
        ));

        // A watched directory that stays untouched does not keep a silent CLI alive.
        let _watch = activity::watch(
            dir.path(),
            vec![dir.path().to_owned()],
            Duration::from_millis(50),
        );
        let mut silent = roomia_platform::shell::posix();
        silent.args(["-c", "/bin/sleep 5"]);
        let error = spawn(silent, limits, |_| Ok(())).err().unwrap();
        assert!(matches!(
            error.downcast_ref::<CallTimeout>(),
            Some(CallTimeout::Idle(_))
        ));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminate_skips_reaped_child_and_kills_live_child() -> Result<()> {
        let mut exited = Command::new("/bin/true").spawn()?;
        assert!(exited.wait()?.success());
        assert!(!terminate(&mut exited));

        let mut running = Command::new("/bin/sleep");
        running.arg("5");
        let mut child = running.spawn()?;
        assert!(terminate(&mut child));
        assert!(!terminate(&mut child));
        Ok(())
    }

    /// roomwrap on macOS runs the command in a session of its own: stopping the CLI stops it too.
    #[cfg(target_os = "macos")]
    #[test]
    fn terminate_stops_a_child_in_a_session_of_its_own() -> Result<()> {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("pid");
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(r#"perl -MPOSIX -e 'POSIX::setsid(); open(F, ">", $ARGV[0]); print F $$; close F; sleep 300' "$0" & wait"#)
            .arg(&pid_file)
            .process_group(0);
        let mut child = cmd.spawn()?;
        let until = std::time::Instant::now() + Duration::from_secs(10);
        let pid = loop {
            if let Ok(pid) = fs::read_to_string(&pid_file)
                && let Ok(pid) = pid.trim().parse::<i32>()
            {
                break pid;
            }
            anyhow::ensure!(std::time::Instant::now() < until, "the child never started");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(terminate(&mut child));
        let alive = || nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while alive() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive(), "the command in its own session outlived the CLI");
        Ok(())
    }
}

//! Running a command in its own process group with a time limit.

use std::fs::File;
use std::io::Read;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Exited(i32),
    Signaled(i32),
    TimedOut,
    FailedToStart(String),
}

impl Status {
    pub fn success(&self) -> bool {
        *self == Status::Exited(0)
    }

    /// `None` on success, otherwise a short description.
    pub fn error(&self) -> Option<String> {
        match self {
            Status::Exited(0) => None,
            Status::Exited(code) => Some(format!("exit {code}")),
            Status::Signaled(signal) => Some(format!("killed by signal {signal}")),
            Status::TimedOut => Some("timed out".to_string()),
            Status::FailedToStart(error) => Some(format!("could not start: {error}")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub status: Status,
    pub seconds: f64,
}

/// What a command runs with.
pub struct Spec<'a> {
    pub argv: &'a [String],
    pub cwd: &'a Path,
    pub env_set: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    pub timeout: Duration,
    /// Receives stdout and stderr, interleaved.
    pub output: &'a Path,
}

/// Runs the command with stdin closed. On timeout the whole process group
/// is killed. After a normal exit the group is killed too, so background
/// children an agent left behind do not outlive its run.
pub fn run(spec: &Spec) -> Outcome {
    let began = Instant::now();
    let finish = |status| Outcome {
        status,
        seconds: began.elapsed().as_secs_f64(),
    };
    let Some((program, args)) = spec.argv.split_first() else {
        return finish(Status::FailedToStart("empty command".to_string()));
    };
    let file = match File::create(spec.output) {
        Ok(file) => file,
        Err(e) => {
            return finish(Status::FailedToStart(format!(
                "{}: {e}",
                spec.output.display()
            )));
        }
    };
    let stderr = match file.try_clone() {
        Ok(f) => f,
        Err(e) => return finish(Status::FailedToStart(e.to_string())),
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(spec.cwd)
        .stdin(Stdio::null())
        .stdout(file)
        .stderr(stderr)
        .process_group(0);
    for key in &spec.env_remove {
        command.env_remove(key);
    }
    for (key, value) in &spec.env_set {
        command.env(key, value);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return finish(Status::FailedToStart(format!("{program}: {e}"))),
    };
    let group = child.id();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                break match (status.code(), status.signal()) {
                    (Some(code), _) => Status::Exited(code),
                    (None, Some(signal)) => Status::Signaled(signal),
                    (None, None) => Status::Exited(-1),
                };
            }
            Ok(None) if began.elapsed() >= spec.timeout => {
                kill_group(group);
                let _ = child.wait();
                break Status::TimedOut;
            }
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                kill_group(group);
                let _ = child.wait();
                break Status::FailedToStart(e.to_string());
            }
        }
    };
    kill_group(group);
    finish(status)
}

fn kill_group(group: u32) {
    // `kill` from the system avoids a libc dependency; a negative id names a group.
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{group}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Reads a file as text, replacing invalid UTF-8; empty if unreadable.
pub fn read_lossy(path: &Path) -> String {
    let mut bytes = Vec::new();
    if let Ok(mut file) = File::open(path) {
        let _ = file.read_to_end(&mut bytes);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

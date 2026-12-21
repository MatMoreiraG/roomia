//! Codex client adapter for the session-bound wake watcher core.
//!
//! [`CodexTransport`] implements [`crate::wake::Transport`] by running
//! `codex queue --resume --thread <uuid> --message <text>` for the registration's exact
//! provider session id. `--resume` is mandatory: without it codex only records the message
//! and no turn runs. The message text is passed as a single argv element and is never logged
//! or printed; error reasons carry only the child's first stderr line.

use std::{
    io::Read,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::wake::{Accepted, Error, Registration, Transport};

/// How often the deliver loop polls the child before the timeout fires.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Default wall-clock limit for one `codex queue` call.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// [`Transport`] that wakes a Codex session by queueing the wake line on its exact thread.
pub struct CodexTransport {
    /// Path to the codex executable; tests point this at a fake script.
    pub program: PathBuf,
    /// Wall-clock limit for one delivery. On expiry the child is killed and the outcome is
    /// reported [`Error::Ambiguous`] because the message may already be queued.
    pub timeout: Duration,
}

impl Default for CodexTransport {
    fn default() -> Self {
        Self {
            program: PathBuf::from("codex"),
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

impl CodexTransport {
    /// Transport using the `codex` binary found on `PATH`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Transport using `program` as the codex executable path.
    pub fn with_program(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            ..Self::default()
        }
    }
}

impl Transport for CodexTransport {
    fn deliver(
        &self,
        registration: &Registration,
        _delivery_id: &str,
        text: &str,
    ) -> Result<Accepted, Error> {
        if registration.program != "codex" {
            return Err(Error::Permanent(format!(
                "codex transport cannot deliver to program {:?}",
                registration.program
            )));
        }
        let Some(thread_id) = registration.session_id.as_deref() else {
            return Err(Error::Permanent(
                "codex registration has no session id".to_string(),
            ));
        };

        let mut child = Command::new(&self.program)
            .args([
                "queue",
                "--resume",
                "--thread",
                thread_id,
                "--message",
                text,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::Permanent(format!("failed to spawn {:?}: {e}", self.program)))?;

        let stdout = child.stdout.take().map(drain);
        let stderr = child.stderr.take().map(drain);

        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        join(stdout);
                        join(stderr);
                        return Err(Error::Ambiguous(format!(
                            "codex queue did not finish within {:?}",
                            self.timeout
                        )));
                    }
                    thread::sleep(POLL_INTERVAL);
                }
                Err(e) => return Err(Error::Transient(format!("failed to wait for codex: {e}"))),
            }
        };

        let stdout = join(stdout);
        let stderr = join(stderr);

        if !status.success() {
            let reason = first_line(&stderr)
                .or_else(|| first_line(&stdout))
                .map(str::to_string)
                .unwrap_or_else(|| status.to_string());
            return Err(Error::Transient(reason));
        }

        if String::from_utf8_lossy(&stdout).contains("Queued message") {
            Ok(Accepted)
        } else {
            Err(Error::Ambiguous(
                "codex exited successfully without queue confirmation".to_string(),
            ))
        }
    }
}

/// Reads a piped child stream to EOF on a helper thread so a chatty child cannot deadlock
/// the `try_wait` loop on a full pipe.
fn drain(pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let mut pipe = pipe;
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

fn join(handle: Option<thread::JoinHandle<Vec<u8>>>) -> Vec<u8> {
    handle.and_then(|h| h.join().ok()).unwrap_or_default()
}

/// First non-empty trimmed line of a captured stream, as a string slice.
fn first_line(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?;
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("roomia-wake-codex-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_script(dir: &PathBuf, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn registration(program: &str, session_id: Option<&str>) -> Registration {
        Registration::new(
            "/tmp/room",
            "leader",
            program,
            session_id.map(str::to_string),
            1,
            "endpoint",
        )
    }

    const THREAD: &str = "11111111-2222-3333-4444-555555555555";
    const TEXT: &str = "Mail is waiting in the leader mailbox; run readmail.";

    #[test]
    fn success_records_argv_and_accepts() {
        let dir = temp_dir("ok");
        let args_file = dir.join("args.txt");
        let script = write_script(
            &dir,
            "codex",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\necho 'Queued message 42'\n",
                args_file.display()
            ),
        );
        let transport = CodexTransport::with_program(&script);
        let reg = registration("codex", Some(THREAD));

        assert_eq!(transport.deliver(&reg, "d1", TEXT), Ok(Accepted));

        let args = fs::read_to_string(&args_file).unwrap();
        let lines: Vec<&str> = args.lines().collect();
        assert_eq!(
            lines,
            ["queue", "--resume", "--thread", THREAD, "--message", TEXT]
        );
    }

    #[test]
    fn missing_session_id_is_permanent() {
        let transport = CodexTransport::new();
        let reg = registration("codex", None);
        assert!(matches!(
            transport.deliver(&reg, "d", TEXT),
            Err(Error::Permanent(_))
        ));
    }

    #[test]
    fn other_program_is_permanent() {
        let transport = CodexTransport::new();
        let reg = registration("claude", Some(THREAD));
        assert!(matches!(
            transport.deliver(&reg, "d", TEXT),
            Err(Error::Permanent(_))
        ));
    }

    #[test]
    fn nonzero_exit_is_transient_with_stderr_first_line() {
        let dir = temp_dir("fail");
        let script = write_script(
            &dir,
            "codex",
            "#!/bin/sh\necho 'first problem' >&2\necho 'second problem' >&2\nexit 3\n",
        );
        let transport = CodexTransport::with_program(&script);
        let reg = registration("codex", Some(THREAD));

        match transport.deliver(&reg, "d", TEXT) {
            Err(Error::Transient(reason)) => assert_eq!(reason, "first problem"),
            other => panic!("expected transient, got {other:?}"),
        }
    }

    #[test]
    fn slow_child_is_ambiguous() {
        let dir = temp_dir("slow");
        let script = write_script(&dir, "codex", "#!/bin/sh\nsleep 30\n");
        let mut transport = CodexTransport::with_program(&script);
        transport.timeout = Duration::from_millis(300);
        let reg = registration("codex", Some(THREAD));

        assert!(matches!(
            transport.deliver(&reg, "d", TEXT),
            Err(Error::Ambiguous(_))
        ));
    }

    #[test]
    fn missing_binary_is_permanent() {
        let dir = temp_dir("missing");
        let transport = CodexTransport::with_program(dir.join("no-such-codex"));
        let reg = registration("codex", Some(THREAD));

        assert!(matches!(
            transport.deliver(&reg, "d", TEXT),
            Err(Error::Permanent(_))
        ));
    }
}

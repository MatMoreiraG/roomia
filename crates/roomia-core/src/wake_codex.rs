//! Codex client adapter for the session-bound wake watcher core.
//!
//! [`CodexTransport`] implements [`crate::wake::Transport`] by running
//! `codex queue --resume --thread <uuid> --message <text>` for the registration's exact
//! provider session id. `--resume` is mandatory: without it codex only records the message
//! and no turn runs. The message text is passed as a single argv element and is never logged
//! or printed; error reasons carry only the child's first stderr line.

use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;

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
            if status.code().is_none() {
                return Err(Error::Ambiguous(
                    "codex was terminated by a signal; the wake may already be queued".to_string(),
                ));
            }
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

/// The `sessions` folder of the Codex account `account` leads as (`roomia lead ACCOUNT`).
///
/// A registered account runs with `CODEX_HOME` at its interactive directory
/// (`accounts::Account::interactive_dir`, the same choice `roomia lead` makes), so its
/// rollouts live under `<dir>/sessions`; the built-in `codex` lead runs on the primary login
/// and reads `quota::codex_sessions`. `None` when `account` is not a Codex lead account.
pub fn sessions_dir(account: &str) -> Option<PathBuf> {
    if let Ok(Some(found)) = crate::accounts::find(account) {
        return (found.service == "codex")
            .then(|| found.interactive_dir())
            .flatten()
            .map(|dir| dir.join("sessions"));
    }
    (account == "codex")
        .then(|| roomia_platform::dirs::home().map(|home| crate::quota::codex_sessions(&home)))
        .flatten()
}

/// The Codex thread id of the session this launch started, read from the `session_meta` line
/// of its rollout under `sessions` (the account's sessions folder, see [`sessions_dir`]).
///
/// A rollout binds only when its `payload.cwd` is `cwd` (the leader's working directory) and
/// its start time is not before `since` (the leader record's `started`); the start comes from
/// `payload.timestamp`, the line's own `timestamp`, or the `rollout-<stamp>-*.jsonl` name, in
/// that order. When several rollouts qualify the earliest start wins: it is the first turn of
/// this launch. `None` while no rollout proves the binding; never falls back to the newest
/// rollout.
pub fn find_thread(sessions: &Path, cwd: &Path, since: DateTime<Utc>) -> Option<String> {
    let mut files = Vec::new();
    crate::quota::rollouts(sessions, &mut files);
    let cwd = canonical_dir(cwd);
    let mut found: Option<(DateTime<Utc>, String)> = None;
    for (modified, path) in files {
        // A rollout untouched since before the launch cannot hold this launch's session.
        if DateTime::<Utc>::from(modified) < since {
            continue;
        }
        let Some((id, started, meta_cwd)) = session_meta(&path) else {
            continue;
        };
        if started < since || canonical_dir(&meta_cwd) != cwd {
            continue;
        }
        if found.as_ref().is_none_or(|(best, _)| started < *best) {
            found = Some((started, id));
        }
    }
    found.map(|(_, id)| id)
}

/// The `(thread id, start, cwd)` of a rollout's first `session_meta` line.
fn session_meta(path: &Path) -> Option<(String, DateTime<Utc>, PathBuf)> {
    let file = File::open(path).ok()?;
    let mut line = String::new();
    BufReader::new(file).read_line(&mut line).ok()?;
    let meta: Value = serde_json::from_str(line.trim()).ok()?;
    if meta["type"] != "session_meta" {
        return None;
    }
    let payload = &meta["payload"];
    let id = payload["id"].as_str()?.to_owned();
    let started = crate::quota::timestamp(&payload["timestamp"])
        .or_else(|| crate::quota::timestamp(&meta["timestamp"]))
        .or_else(|| file_name_start(path))?;
    let cwd = payload["cwd"].as_str().map(PathBuf::from)?;
    Some((id, started, cwd))
}

/// The creation stamp in a `rollout-YYYY-MM-DDTHH-MM-SS-*.jsonl` file name (UTC), used when the
/// `session_meta` line carries no timestamp.
fn file_name_start(path: &Path) -> Option<DateTime<Utc>> {
    let name = path.file_name()?.to_str()?;
    let stamp = name
        .strip_prefix("rollout-")?
        .strip_suffix(".jsonl")?
        .get(..19)?;
    NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H-%M-%S")
        .ok()
        .map(|time| time.and_utc())
}

fn canonical_dir(path: &Path) -> PathBuf {
    roomia_platform::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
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

#[cfg(all(test, unix))]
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

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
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
        let script = write_script(&dir, "codex", "#!/bin/sh\nwhile :; do :; done\n");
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

    fn rollout(dir: &Path, stamp: &str, id: &str, meta: &str) -> PathBuf {
        let path = dir.join(format!("sessions/2026/12/21/rollout-{stamp}-{id}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("{meta}\n")).unwrap();
        path
    }

    #[test]
    fn find_thread_binds_this_launch_and_never_the_newest_rollout() {
        let dir = temp_dir("find");
        let sessions = dir.join("sessions");
        let cwd = dir.join("work");
        fs::create_dir_all(&cwd).unwrap();
        // `since` is the launch time; rollout starts and file names are placed around it.
        let since = Utc::now() - chrono::Duration::hours(1);
        let at = |offset: chrono::Duration| (since + offset).to_rfc3339();
        let stamp =
            |offset: chrono::Duration| (since + offset).format("%Y-%m-%dT%H-%M-%S").to_string();
        let meta = |id: &str, cwd: &Path, at: &str| {
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"timestamp\":\"{at}\",\"cwd\":\"{}\"}}}}",
                cwd.display()
            )
        };

        // Two rollouts that cannot be this launch: one in another working directory, one
        // started before the launch. Neither may be picked even though they are newest.
        rollout(
            &dir,
            &stamp(chrono::Duration::minutes(30)),
            "other-cwd",
            &meta(
                "11111111-0000-0000-0000-000000000001",
                &dir.join("elsewhere"),
                &at(chrono::Duration::minutes(30)),
            ),
        );
        rollout(
            &dir,
            &stamp(chrono::Duration::minutes(-30)),
            "too-early",
            &meta(
                "11111111-0000-0000-0000-000000000002",
                &cwd,
                &at(chrono::Duration::minutes(-30)),
            ),
        );
        assert_eq!(find_thread(&sessions, &cwd, since), None);

        // This launch's first turn writes its rollout after `since`; an older same-cwd
        // rollout does not shadow it.
        rollout(
            &dir,
            &stamp(chrono::Duration::minutes(-60)),
            "old-same-cwd",
            &meta(
                "11111111-0000-0000-0000-000000000003",
                &cwd,
                &at(chrono::Duration::minutes(-60)),
            ),
        );
        assert_eq!(find_thread(&sessions, &cwd, since), None);
        rollout(
            &dir,
            &stamp(chrono::Duration::minutes(30)),
            THREAD,
            &meta(THREAD, &cwd, &at(chrono::Duration::minutes(30))),
        );
        assert_eq!(find_thread(&sessions, &cwd, since), Some(THREAD.to_owned()));

        // Without payload timestamps the rollout file name still proves the start.
        let stamped = dir.join(format!(
            "sessions-nostamp/2026/12/21/rollout-{}-no-stamp.jsonl",
            stamp(chrono::Duration::minutes(45))
        ));
        fs::create_dir_all(stamped.parent().unwrap()).unwrap();
        fs::write(
            &stamped,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"no-stamp\",\"cwd\":\"{}\"}}}}\n",
                cwd.display()
            ),
        )
        .unwrap();
        assert_eq!(
            find_thread(&dir.join("sessions-nostamp"), &cwd, since),
            Some("no-stamp".to_owned())
        );
    }
}

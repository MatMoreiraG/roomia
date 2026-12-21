//! OpenCode wake adapter for the session-bound wake watcher core.
//!
//! [`OpenCodeTransport`] implements [`crate::wake::Transport`] by POSTing the wake line to
//! `{endpoint}/api/session/{session_id}/synthetic` through `curl`. The endpoint must be a
//! loopback `http://127.0.0.1` or `http://localhost` base URL and the session id is the exact
//! `ses_...` id from the registration, never the newest session. The message id is derived
//! from the wake `delivery_id`, so a retried delivery replays the same id and OpenCode returns
//! the original item without starting a second turn.
//!
//! The server password comes from `OPENCODE_SERVER_PASSWORD` at deliver time and is passed to
//! curl on stdin through `--config -`; it never appears in argv, logs or error reasons.

use std::{
    io::{Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::wake::{Accepted, Error, Registration, Transport};

/// How often the deliver loop polls the child before the timeout fires.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Default wall-clock limit for one curl call; `-m 15` already bounds the HTTP exchange.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Environment variable holding the OpenCode server password, read at deliver time.
const PASSWORD_ENV: &str = "OPENCODE_SERVER_PASSWORD";

/// [`Transport`] that wakes an OpenCode session by posting a synthetic message to its exact
/// session endpoint over loopback HTTP.
pub struct OpenCodeTransport {
    /// Path to the curl executable; tests point this at a fake script.
    pub program: PathBuf,
    /// Wall-clock limit for one delivery. On expiry the child is killed and the outcome is
    /// reported [`Error::Ambiguous`] because the message may already be queued.
    pub timeout: Duration,
}

impl Default for OpenCodeTransport {
    fn default() -> Self {
        Self {
            program: PathBuf::from("curl"),
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

impl OpenCodeTransport {
    /// Transport using the `curl` binary found on `PATH`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Transport using `program` as the curl executable path.
    pub fn with_program(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            ..Self::default()
        }
    }
}

/// Stable per-delivery message id: `msg_` followed by the ASCII alphanumerics of
/// `delivery_id`, so a retried delivery replays the same id to the same session.
fn message_id(delivery_id: &str) -> String {
    let mut id = String::with_capacity(delivery_id.len() + 4);
    id.push_str("msg_");
    id.extend(delivery_id.chars().filter(|c| c.is_ascii_alphanumeric()));
    id
}

/// Escapes `\` and `"` so the password survives inside the quoted curl config `user` value.
fn escape_config_value(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// True when `endpoint` is a plain-http loopback URL: `http://` followed by the host
/// `127.0.0.1` or `localhost` exactly, then end of string, a port, a path or a query.
/// Everything else is rejected, including `127.0.0.1.example.com`, `localhost.example.com`,
/// userinfo (`@`) and `https://`, so the server password is never sent off-box.
fn is_loopback_http(endpoint: &str) -> bool {
    let Some(rest) = endpoint.strip_prefix("http://") else {
        return false;
    };
    let host_end = rest
        .find(|c| matches!(c, '/' | ':' | '?'))
        .unwrap_or(rest.len());
    let host = &rest[..host_end];
    !host.contains('@') && matches!(host, "127.0.0.1" | "localhost")
}

impl Transport for OpenCodeTransport {
    fn deliver(
        &self,
        registration: &Registration,
        delivery_id: &str,
        text: &str,
    ) -> Result<Accepted, Error> {
        if registration.program != "opencode" {
            return Err(Error::Permanent(format!(
                "opencode transport cannot deliver to program {:?}",
                registration.program
            )));
        }
        let Some(session_id) = registration.session_id.as_deref() else {
            return Err(Error::Permanent(
                "opencode registration has no session id".to_string(),
            ));
        };
        let endpoint = registration.endpoint.as_str();
        if !is_loopback_http(endpoint) {
            return Err(Error::Permanent(format!(
                "opencode endpoint {endpoint:?} is not a loopback http URL"
            )));
        }
        let password = std::env::var(PASSWORD_ENV)
            .ok()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| Error::Permanent(format!("{PASSWORD_ENV} is not set or is empty")))?;

        let url = format!(
            "{}/api/session/{}/synthetic",
            endpoint.trim_end_matches('/'),
            session_id
        );
        let body = serde_json::json!({
            "id": message_id(delivery_id),
            "text": text,
            "delivery": "queue",
        })
        .to_string();
        let config = format!("user = \"opencode:{}\"\n", escape_config_value(&password));

        let mut child = Command::new(&self.program)
            .args([
                "-s",
                "-m",
                "15",
                "-o",
                "-",
                "-w",
                "\\n%{http_code}",
                "--config",
                "-",
                "-H",
                "Content-Type: application/json",
                "--data",
                &body,
                &url,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::Permanent(format!("failed to spawn {:?}: {e}", self.program)))?;

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(config.as_bytes());
        }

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
                            "curl did not finish within {:?}",
                            self.timeout
                        )));
                    }
                    thread::sleep(POLL_INTERVAL);
                }
                Err(e) => return Err(Error::Transient(format!("failed to wait for curl: {e}"))),
            }
        };

        let stdout = join(stdout);
        let stderr = join(stderr);

        match status.code() {
            Some(0) => {}
            Some(28) => {
                return Err(Error::Ambiguous(
                    "curl timed out after 15s; the wake may already be queued".to_string(),
                ));
            }
            Some(code) => {
                let reason = first_line(&stderr)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("curl exited with status {code}"));
                return Err(Error::Transient(reason));
            }
            None => {
                return Err(Error::Ambiguous(
                    "curl was terminated by a signal; the wake may already be queued".to_string(),
                ));
            }
        }

        let output = String::from_utf8_lossy(&stdout);
        let Some(code_line) = output.lines().next_back() else {
            return Err(Error::Ambiguous(
                "curl returned no HTTP status line".to_string(),
            ));
        };
        let Ok(http_status) = code_line.trim().parse::<u16>() else {
            return Err(Error::Ambiguous(format!(
                "could not parse opencode response status {code_line:?}"
            )));
        };

        match http_status {
            200 | 201 => Ok(Accepted),
            401 | 404 | 409 => Err(Error::Permanent(format!(
                "opencode server rejected the wake with status {http_status}"
            ))),
            500..=599 => Err(Error::Transient(format!(
                "opencode server returned status {http_status}"
            ))),
            _ => Err(Error::Ambiguous(format!(
                "opencode server returned unexpected status {http_status}"
            ))),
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
    use std::{fs, os::unix::fs::PermissionsExt, sync::Mutex};

    /// Serialises tests that mutate the process-wide `OPENCODE_SERVER_PASSWORD`.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    const SESSION: &str = "ses_abc123";
    const ENDPOINT: &str = "http://127.0.0.1:4096";
    const PASSWORD: &str = "test-password";
    const TEXT: &str = "Mail is waiting in the leader mailbox; run readmail.";

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("roomia-wake-opencode-{}-{tag}", std::process::id()));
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

    fn registration(program: &str, session_id: Option<&str>, endpoint: &str) -> Registration {
        Registration::new(
            "/tmp/room",
            "leader",
            program,
            session_id.map(str::to_string),
            1,
            endpoint,
        )
    }

    /// Runs `f` with `OPENCODE_SERVER_PASSWORD` set to `password` (or removed when `None`),
    /// restoring the previous value afterwards. Holds `ENV_LOCK` for the whole call.
    fn with_server_password<T>(password: Option<&str>, f: impl FnOnce() -> T) -> T {
        let _guard = ENV_LOCK.lock().unwrap();
        // SAFETY: ENV_LOCK serialises every mutation of OPENCODE_SERVER_PASSWORD in this
        // test binary, and no other code reads it concurrently.
        let previous = std::env::var(PASSWORD_ENV).ok();
        match password {
            Some(value) => unsafe { std::env::set_var(PASSWORD_ENV, value) },
            None => unsafe { std::env::remove_var(PASSWORD_ENV) },
        }
        let result = f();
        match previous {
            Some(value) => unsafe { std::env::set_var(PASSWORD_ENV, value) },
            None => unsafe { std::env::remove_var(PASSWORD_ENV) },
        }
        result
    }

    /// Fake curl that consumes the `--config -` stdin, records argv and the `--data` body to
    /// files, and prints `body\n<status>` the way `-w "\n%{http_code}"` would.
    fn status_script(dir: &PathBuf, status: u16) -> (PathBuf, PathBuf, PathBuf) {
        let argv_file = dir.join("argv.txt");
        let data_file = dir.join("data.json");
        let script = write_script(
            dir,
            "curl",
            &format!(
                "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' \"$@\" > {}\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--data\" ]; then shift; printf '%s' \"$1\" > {}; fi\n  shift\ndone\nprintf 'ok\\n{}\\n'\n",
                argv_file.display(),
                data_file.display(),
                status
            ),
        );
        (script, argv_file, data_file)
    }

    #[test]
    fn status_200_is_accepted() {
        let dir = temp_dir("ok");
        let (script, argv_file, data_file) = status_script(&dir, 200);
        let transport = OpenCodeTransport::with_program(&script);
        let reg = registration("opencode", Some(SESSION), ENDPOINT);

        with_server_password(Some(PASSWORD), || {
            assert_eq!(transport.deliver(&reg, "d1", TEXT), Ok(Accepted));
        });

        let argv = fs::read_to_string(&argv_file).unwrap();
        assert!(!argv.contains(PASSWORD), "password leaked into argv");
        assert!(argv.contains("--config"));
        assert!(argv.contains(&format!("/api/session/{SESSION}/synthetic")));

        let body: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&data_file).unwrap()).unwrap();
        assert_eq!(body["text"], TEXT);
        assert_eq!(body["delivery"], "queue");
        let id = body["id"].as_str().unwrap();
        assert!(id.starts_with("msg_"));
        assert!(id[4..].chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn client_error_statuses_are_permanent() {
        for status in [409u16, 401] {
            let dir = temp_dir(&format!("err{status}"));
            let (script, _, _) = status_script(&dir, status);
            let transport = OpenCodeTransport::with_program(&script);
            let reg = registration("opencode", Some(SESSION), ENDPOINT);

            with_server_password(Some(PASSWORD), || {
                assert!(
                    matches!(transport.deliver(&reg, "d", TEXT), Err(Error::Permanent(_))),
                    "status {status} should be permanent"
                );
            });
        }
    }

    #[test]
    fn status_503_is_transient() {
        let dir = temp_dir("503");
        let (script, _, _) = status_script(&dir, 503);
        let transport = OpenCodeTransport::with_program(&script);
        let reg = registration("opencode", Some(SESSION), ENDPOINT);

        with_server_password(Some(PASSWORD), || {
            assert!(matches!(
                transport.deliver(&reg, "d", TEXT),
                Err(Error::Transient(_))
            ));
        });
    }

    #[test]
    fn curl_exit_28_is_ambiguous() {
        let dir = temp_dir("timeout");
        let script = write_script(&dir, "curl", "#!/bin/sh\ncat >/dev/null\nexit 28\n");
        let transport = OpenCodeTransport::with_program(&script);
        let reg = registration("opencode", Some(SESSION), ENDPOINT);

        with_server_password(Some(PASSWORD), || {
            assert!(matches!(
                transport.deliver(&reg, "d", TEXT),
                Err(Error::Ambiguous(_))
            ));
        });
    }

    #[test]
    fn message_id_is_stable_per_delivery() {
        let dir = temp_dir("ids");
        let (script, _, data_file) = status_script(&dir, 200);
        let transport = OpenCodeTransport::with_program(&script);
        let reg = registration("opencode", Some(SESSION), ENDPOINT);

        with_server_password(Some(PASSWORD), || {
            assert_eq!(transport.deliver(&reg, "delivery-abc", TEXT), Ok(Accepted));
            let first = fs::read_to_string(&data_file).unwrap();
            assert_eq!(transport.deliver(&reg, "delivery-abc", TEXT), Ok(Accepted));
            let second = fs::read_to_string(&data_file).unwrap();
            assert_eq!(
                first, second,
                "same delivery_id must replay the same message id"
            );

            assert_eq!(transport.deliver(&reg, "delivery-xyz", TEXT), Ok(Accepted));
            let other = fs::read_to_string(&data_file).unwrap();
            assert_ne!(first, other);
        });
    }

    #[test]
    fn missing_session_id_is_permanent() {
        let transport = OpenCodeTransport::new();
        let reg = registration("opencode", None, ENDPOINT);
        assert!(matches!(
            transport.deliver(&reg, "d", TEXT),
            Err(Error::Permanent(_))
        ));
    }

    #[test]
    fn non_loopback_endpoint_is_permanent() {
        let transport = OpenCodeTransport::new();
        for endpoint in [
            "http://192.168.1.10:4096",
            "http://127.0.0.1.example.com",
            "http://localhost.example.com",
            "http://user@127.0.0.1:4096",
            "https://127.0.0.1:4096",
        ] {
            let reg = registration("opencode", Some(SESSION), endpoint);
            assert!(
                matches!(transport.deliver(&reg, "d", TEXT), Err(Error::Permanent(_))),
                "endpoint {endpoint} should be permanent"
            );
        }
    }

    #[test]
    fn loopback_endpoints_are_accepted() {
        let dir = temp_dir("loopback");
        let (script, _, _) = status_script(&dir, 200);
        let transport = OpenCodeTransport::with_program(&script);

        with_server_password(Some(PASSWORD), || {
            for endpoint in ["http://localhost:4096", "http://127.0.0.1"] {
                let reg = registration("opencode", Some(SESSION), endpoint);
                assert_eq!(
                    transport.deliver(&reg, "d", TEXT),
                    Ok(Accepted),
                    "endpoint {endpoint} should be accepted"
                );
            }
        });
    }

    #[test]
    fn other_program_is_permanent() {
        let transport = OpenCodeTransport::new();
        let reg = registration("codex", Some(SESSION), ENDPOINT);
        assert!(matches!(
            transport.deliver(&reg, "d", TEXT),
            Err(Error::Permanent(_))
        ));
    }

    #[test]
    fn unset_password_is_permanent() {
        let dir = temp_dir("nopw");
        let (script, _, _) = status_script(&dir, 200);
        let transport = OpenCodeTransport::with_program(&script);
        let reg = registration("opencode", Some(SESSION), ENDPOINT);

        with_server_password(Some(PASSWORD), || {
            assert_eq!(transport.deliver(&reg, "d", TEXT), Ok(Accepted));
            // SAFETY: still inside with_server_password's ENV_LOCK critical section.
            unsafe { std::env::remove_var(PASSWORD_ENV) };
            match transport.deliver(&reg, "d", TEXT) {
                Err(Error::Permanent(reason)) => {
                    assert!(!reason.contains(PASSWORD));
                }
                other => panic!("expected permanent, got {other:?}"),
            }
        });
    }
}

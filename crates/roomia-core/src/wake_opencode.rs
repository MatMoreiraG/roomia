//! OpenCode wake adapter for the session-bound wake watcher core.
//!
//! [`OpenCodeTransport`] implements [`crate::wake::Transport`] by POSTing the wake line to
//! `{endpoint}/api/session/{session_id}/synthetic` through `curl`. The endpoint must be a loopback
//! `http://127.0.0.1` or `http://localhost` base URL and the session id is the exact `ses_...` from registration, never
//! the newest session. The message id derives from the wake `delivery_id`, so a retried delivery replays the same id
//! and OpenCode returns the original item without a second turn.
//! The server password comes from an in-process host or `OPENCODE_SERVER_PASSWORD` for a standalone watcher; passed to
//! curl on stdin via `--config -`, it never appears in argv, logs or error reasons.

use std::{path::PathBuf, process::Command, time::Duration};

use crate::{
    leaders::new_session_uuid,
    wake::{Accepted, ChildEnd, Error, MAX_CHILD_OUTPUT, Registration, Transport, run_bounded},
};

/// Default wall-clock limit for one curl call; `-m 15` already bounds the HTTP exchange.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Environment variable holding the OpenCode server password, read at deliver time.
pub const PASSWORD_ENV: &str = "OPENCODE_SERVER_PASSWORD";

/// App-to-`roomia lead` handoff for the selected loopback port. The value is not a secret.
pub const PORT_ENV: &str = "ROOMIA_OPENCODE_SERVER_PORT";

/// App-to-`roomia lead` handoff for the server password. It has a name of its own, so a launch
/// without the private server leaves the user's own [`PASSWORD_ENV`] as it was.
pub const HANDOFF_PASSWORD_ENV: &str = "ROOMIA_OPENCODE_SERVER_PASSWORD";

/// App-to-`roomia lead` handoff for a private file that receives only a server startup failure.
/// The file never contains the password.
pub const STATUS_ENV: &str = "ROOMIA_OPENCODE_WAKE_STATUS";

/// The variables only `roomia lead` reads; it removes them from every CLI it starts.
pub const HANDOFF_VARS: [&str; 3] = [PORT_ENV, HANDOFF_PASSWORD_ENV, STATUS_ENV];

/// A random password for one server launch.
pub fn new_password() -> String {
    format!("{}{}", new_session_uuid(), new_session_uuid()).replace('-', "")
}

/// Creates the session `session_id` on the server at `endpoint`. The TUI creates it only with the
/// first prompt, and a wake before that would get a 404. Creating it starts no turn and costs
/// nothing, and an existing session is returned unchanged (measured on OpenCode 2.5.0).
pub fn create_session(endpoint: &str, password: &str, session_id: &str) -> Result<(), Error> {
    OpenCodeTransport::with_password(password).create_session(endpoint, session_id)
}

/// The HTTP status and answer of `path` on the loopback server at `port`, within `timeout`.
pub(crate) fn get(
    port: u16,
    password: &str,
    path: &str,
    timeout: Duration,
) -> Result<(u16, String), Error> {
    let mut transport = OpenCodeTransport::with_password(password);
    transport.timeout = timeout;
    transport.request(&format!("http://127.0.0.1:{port}"), path, None)
}

/// [`Transport`] that wakes an OpenCode session by posting a synthetic message to its exact
/// session endpoint over loopback HTTP.
pub struct OpenCodeTransport {
    /// Path to the curl executable; tests point this at a fake script.
    pub program: PathBuf,
    /// Wall-clock limit for one delivery. On expiry the child's process group is killed and the
    /// outcome is reported [`Error::Ambiguous`] because the message may already be queued.
    pub timeout: Duration,
    /// Password held by an in-process watcher. `None` falls back to [`PASSWORD_ENV`].
    password: Option<String>,
}

impl Default for OpenCodeTransport {
    fn default() -> Self {
        Self {
            program: PathBuf::from("curl"),
            timeout: DEFAULT_TIMEOUT,
            password: None,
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

    /// Transport with one in-memory server password. The password is never read from or written
    /// to process environment by this transport.
    pub fn with_password(password: impl Into<String>) -> Self {
        Self {
            password: Some(password.into()),
            ..Self::default()
        }
    }

    fn create_session(&self, endpoint: &str, session_id: &str) -> Result<(), Error> {
        let body = serde_json::json!({ "id": session_id });
        match self.post(endpoint, "/api/session", &body)? {
            200 | 201 => Ok(()),
            status => Err(Error::Permanent(format!(
                "opencode server refused to create the session with status {status}"
            ))),
        }
    }

    /// POSTs `body` to `path` on the loopback server at `endpoint`; returns the HTTP status.
    fn post(&self, endpoint: &str, path: &str, body: &serde_json::Value) -> Result<u16, Error> {
        Ok(self.request(endpoint, path, Some(body))?.0)
    }

    /// POSTs `body`, or GETs without one; returns the HTTP status and the answer.
    fn request(
        &self,
        endpoint: &str,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<(u16, String), Error> {
        if !is_loopback_http(endpoint) {
            return Err(Error::Permanent(format!(
                "opencode endpoint {endpoint:?} is not a loopback http URL"
            )));
        }
        let password = self
            .password
            .clone()
            .or_else(|| std::env::var(PASSWORD_ENV).ok())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| Error::Permanent(format!("{PASSWORD_ENV} is not set or is empty")))?;

        let url = format!("{}{path}", endpoint.trim_end_matches('/'));
        let config = format!("user = \"opencode:{}\"\n", escape_config_value(&password));

        let mut cmd = Command::new(&self.program);
        // `-q` works only as the first argument. It skips `~/.curlrc`, and `--noproxy` overrides
        // the proxy variables, so the password goes to the loopback server and nowhere else.
        cmd.args([
            "-q",
            "--noproxy",
            "*",
            "-s",
            "-m",
            "15",
            "-o",
            "-",
            "-w",
            "\\n%{http_code}",
            "--config",
            "-",
        ]);
        if let Some(body) = body {
            cmd.args(["-H", "Content-Type: application/json", "--data"])
                .arg(body.to_string());
        }
        cmd.arg(&url);
        let output = run_bounded(&mut cmd, Some(config.as_bytes()), self.timeout)
            .map_err(|e| Error::Transient(format!("failed to spawn {:?}: {e}", self.program)))?;
        let (stdout, stderr) = (output.stdout, output.stderr);
        let status = match output.end {
            ChildEnd::Exited(status) => status,
            ChildEnd::TimedOut => {
                return Err(Error::Ambiguous(format!(
                    "curl did not finish within {:?}",
                    self.timeout
                )));
            }
            ChildEnd::Lost(e) => {
                return Err(Error::Ambiguous(format!("failed to wait for curl: {e}")));
            }
        };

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

        // Cut there, so the last line can be the answer's and not curl's.
        if stdout.len() >= MAX_CHILD_OUTPUT {
            return Err(Error::Ambiguous("the answer is too long".to_string()));
        }
        let output = String::from_utf8_lossy(&stdout);
        let Some((answer, code_line)) = output.trim_end().rsplit_once('\n') else {
            return Err(Error::Ambiguous(
                "curl returned no HTTP status line".to_string(),
            ));
        };
        let status = code_line.trim().parse::<u16>().map_err(|_| {
            Error::Ambiguous(format!(
                "could not parse opencode response status {code_line:?}"
            ))
        })?;
        Ok((status, answer.to_owned()))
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
/// `127.0.0.1` or `localhost` exactly, then an optional numeric port, then end of string, a path
/// or a query. Everything else is rejected, including `127.0.0.1.example.com`,
/// `localhost.example.com`, userinfo (`127.0.0.1:x@example.com`) and `https://`, so the server
/// password is never sent off-box.
fn is_loopback_http(endpoint: &str) -> bool {
    let Some(rest) = endpoint.strip_prefix("http://") else {
        return false;
    };
    let authority = &rest[..rest.find(['/', '?']).unwrap_or(rest.len())];
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    let numeric = |port: &str| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    matches!(host, "127.0.0.1" | "localhost") && port.is_none_or(numeric)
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
        let body = serde_json::json!({
            "id": message_id(delivery_id),
            "text": text,
            "delivery": "queue",
        });
        let path = format!("/api/session/{session_id}/synthetic");
        match self.post(&registration.endpoint, &path, &body)? {
            200 | 201 => Ok(Accepted),
            status @ (401 | 404 | 409) => Err(Error::Permanent(format!(
                "opencode server rejected the wake with status {status}"
            ))),
            status @ 500..=599 => Err(Error::Transient(format!(
                "opencode server returned status {status}"
            ))),
            status => Err(Error::Ambiguous(format!(
                "opencode server returned unexpected status {status}"
            ))),
        }
    }
}

/// First non-empty trimmed line of a captured stream, as a string slice.
fn first_line(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?;
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, path::Path, sync::Mutex, time::Instant};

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

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        crate::make_test_program(&path).unwrap();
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
    fn status_script(dir: &Path, status: u16) -> (PathBuf, PathBuf, PathBuf) {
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
    fn in_memory_password_needs_no_process_environment_and_stays_out_of_argv() {
        let dir = temp_dir("in-memory-password");
        let (script, argv_file, _) = status_script(&dir, 200);
        let mut transport = OpenCodeTransport::with_password(PASSWORD);
        transport.program = script;
        let reg = registration("opencode", Some(SESSION), ENDPOINT);

        with_server_password(None, || {
            assert_eq!(transport.deliver(&reg, "d1", TEXT), Ok(Accepted));
        });

        let argv = fs::read_to_string(argv_file).unwrap();
        assert!(!argv.contains(PASSWORD));
    }

    #[test]
    fn curl_ignores_its_config_file_and_every_proxy() {
        let dir = temp_dir("noproxy");
        let (script, argv_file, _) = status_script(&dir, 200);
        let transport = OpenCodeTransport::with_program(&script);
        let reg = registration("opencode", Some(SESSION), ENDPOINT);

        with_server_password(Some(PASSWORD), || {
            assert_eq!(transport.deliver(&reg, "d", TEXT), Ok(Accepted));
        });

        let argv = fs::read_to_string(&argv_file).unwrap();
        let args: Vec<&str> = argv.lines().collect();
        assert_eq!(args[0], "-q", "curl honours -q only as its first argument");
        assert!(args.windows(2).any(|pair| pair == ["--noproxy", "*"]));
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

    /// The answer's own last line is never taken for the status, not even when the answer is so
    /// long that curl's line is cut.
    #[test]
    fn an_answer_cannot_give_the_status() {
        let dir = temp_dir("posing");
        for (name, more) in [("short", 1), ("long", MAX_CHILD_OUTPUT)] {
            let script = write_script(
                &dir,
                name,
                &format!(
                    "#!/bin/sh\ncat >/dev/null\nprintf 'ok\\n200\\n'\n\
                     head -c {more} /dev/zero | tr '\\0' '\\n'\nprintf '\\n401'\n"
                ),
            );
            let transport = OpenCodeTransport::with_program(&script);
            let reg = registration("opencode", Some(SESSION), ENDPOINT);
            with_server_password(Some(PASSWORD), || {
                let outcome = transport.deliver(&reg, "d", TEXT);
                assert!(outcome.is_err(), "{name}: {outcome:?}");
            });
        }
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
    fn timeout_does_not_wait_for_a_grandchild_holding_the_pipes() {
        let dir = temp_dir("slow-tree");
        let script = write_script(
            &dir,
            "curl",
            "#!/bin/sh\ncat >/dev/null\nsleep 30 &\nwait\n",
        );
        let mut transport = OpenCodeTransport::with_program(&script);
        transport.timeout = Duration::from_millis(300);
        let reg = registration("opencode", Some(SESSION), ENDPOINT);

        with_server_password(Some(PASSWORD), || {
            let started = Instant::now();
            let outcome = transport.deliver(&reg, "d", TEXT);
            assert!(matches!(outcome, Err(Error::Ambiguous(_))), "{outcome:?}");
            assert!(started.elapsed() < Duration::from_secs(10));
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
            "http://127.0.0.1:x@other.host",
            "http://127.0.0.1:4096@other.host",
            "http://localhost:4096:x@other.host/path",
            "https://127.0.0.1:4096",
        ] {
            let reg = registration("opencode", Some(SESSION), endpoint);
            // The reason is checked because an unset password is Permanent too.
            match transport.deliver(&reg, "d", TEXT) {
                Err(Error::Permanent(reason)) => {
                    assert!(reason.contains("not a loopback"), "{endpoint}: {reason}");
                }
                other => panic!("endpoint {endpoint} should be permanent, got {other:?}"),
            }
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

    #[test]
    fn create_session_names_the_exact_id_and_keeps_the_password_out_of_argv() {
        for (status, created) in [(200, true), (400, false)] {
            let dir = temp_dir(&format!("create-{status}"));
            let (script, argv_file, data_file) = status_script(&dir, status);
            let mut transport = OpenCodeTransport::with_password(PASSWORD);
            transport.program = script;

            let result = transport.create_session(ENDPOINT, SESSION);
            assert_eq!(result.is_ok(), created, "{result:?}");
            let argv = fs::read_to_string(argv_file).unwrap();
            assert!(!argv.contains(PASSWORD));
            assert!(argv.ends_with("/api/session\n"));
            let body: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(data_file).unwrap()).unwrap();
            assert_eq!(body, serde_json::json!({ "id": SESSION }));
        }
    }

    #[test]
    fn passwords_are_random_and_long() {
        let (first, second) = (new_password(), new_password());
        assert_ne!(first, second);
        assert_eq!(first.len(), 64);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
    }
}

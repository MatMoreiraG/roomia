//! Codex client adapter for the session-bound wake watcher core.
//!
//! [`CodexTransport`] implements [`crate::wake::Transport`] by running
//! `codex queue --resume --thread <uuid> --message <text>` for the registration's exact
//! provider session id. `--resume` is mandatory: without it codex only records the message
//! and no turn runs. The message text is passed as a single argv element and is never logged
//! or printed; error reasons carry only the child's first stderr line. The command runs with the
//! `CODEX_HOME` the leader was started with ([`codex_home`]), since a thread exists only there.

use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::Context as _;
use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;

use crate::{
    accounts, leaders, quota,
    wake::{Accepted, ChildEnd, Error, Registration, Transport, run_bounded},
};

/// Default wall-clock limit for one `codex queue` call.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// The variable Codex reads its folder (login, threads) from.
const HOME_VAR: &str = "CODEX_HOME";

/// [`Transport`] that wakes a Codex session by queueing the wake line on its exact thread.
pub struct CodexTransport {
    /// Path to the codex executable; tests point this at a fake script.
    pub program: PathBuf,
    /// Wall-clock limit for one delivery. On expiry the child's process group is killed and the
    /// outcome is reported [`Error::Ambiguous`] because the message may already be queued.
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

        let mut cmd = roomia_platform::cli::command(&self.program);
        cmd.args([
            "queue",
            "--resume",
            "--thread",
            thread_id,
            "--message",
            text,
        ]);
        set_home(
            &mut cmd,
            registration.codex_home.as_deref(),
            quota::primary_override("codex"),
        );
        // Nothing was sent, and the program can be back soon (an upgrade replaces it): retry.
        let output = run_bounded(&mut cmd, None, self.timeout)
            .map_err(|e| Error::Transient(format!("failed to spawn {:?}: {e}", self.program)))?;
        let (stdout, stderr) = (output.stdout, output.stderr);
        let status = match output.end {
            ChildEnd::Exited(status) => status,
            ChildEnd::TimedOut => {
                return Err(Error::Ambiguous(format!(
                    "codex queue did not finish within {:?}",
                    self.timeout
                )));
            }
            ChildEnd::Lost(e) => {
                return Err(Error::Ambiguous(format!("failed to wait for codex: {e}")));
            }
        };

        let queued = String::from_utf8_lossy(&stdout).contains("Queued message");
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
            // The notice is stored, whatever failed after it: sending it again would store another.
            return Err(if queued {
                Error::Ambiguous(format!("codex queued the wake and then failed: {reason}"))
            } else {
                Error::Transient(reason)
            });
        }

        if queued {
            Ok(Accepted)
        } else {
            Err(Error::Ambiguous(
                "codex exited successfully without queue confirmation".to_string(),
            ))
        }
    }
}

/// Points `cmd` at the leader's Codex login the way `roomia lead` does: no inherited sign-in
/// variables, and `CODEX_HOME` at `home`, else at the moved main login `primary`, else unset so
/// the CLI uses its default folder.
fn set_home(cmd: &mut Command, home: Option<&Path>, primary: Option<PathBuf>) {
    for variable in accounts::AUTH_VARS {
        cmd.env_remove(variable);
    }
    match home.map(Path::to_owned).or(primary) {
        Some(home) => cmd.env(HOME_VAR, home),
        None => cmd.env_remove(HOME_VAR),
    };
}

/// The `CODEX_HOME` the Codex leader in `record` was started with; `None` for the CLI's default
/// folder.
///
/// Read from the running CLI's own environment where the platform allows it. Otherwise it is the
/// choice `roomia lead` makes for the account: a registered account's interactive directory
/// (`accounts::Account::interactive_dir`), or for the built-in `codex` the main login's folder
/// when `ROOMIA_PRIMARY_CODEX_DIR` moved it. Fails when the account is not a Codex account.
pub fn codex_home(record: &leaders::Record) -> anyhow::Result<Option<PathBuf>> {
    let started = roomia_platform::process::environment(record.pid)
        .ok()
        .and_then(|entries| home_in(&entries, &record.run));
    let home = match started {
        Some(home) => home,
        None => account_home(&record.account)?,
    };
    // A relative folder is relative to where the leader runs.
    Ok(home.map(|home| record.workspace.join(home)))
}

/// The `CODEX_HOME` among a process's environment `entries`, `Some(None)` when it is unset.
/// `None` when the entries are not those of leader run `run`.
fn home_in(entries: &[OsString], run: &str) -> Option<Option<PathBuf>> {
    let value = |name: &str| {
        entries.iter().find_map(|entry| {
            let (key, value) = entry.to_str()?.split_once('=')?;
            (key == name).then_some(value)
        })
    };
    (value(leaders::RUN_VAR)? == run).then(|| {
        value(HOME_VAR)
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
    })
}

fn account_home(account: &str) -> anyhow::Result<Option<PathBuf>> {
    if account == "codex" {
        return Ok(quota::primary_override("codex"));
    }
    let found = accounts::find(account)?
        .filter(|found| found.service == "codex")
        .with_context(|| format!("no Codex account named {account}"))?;
    let dir = found.interactive_dir().context("HOME is not set")?;
    Ok(Some(dir))
}

/// The `sessions` folder under the Codex home `home` (see [`codex_home`]), `None` being the CLI's
/// default folder.
pub fn sessions_dir(home: Option<&Path>) -> Option<PathBuf> {
    home.map(Path::to_owned)
        .or_else(|| quota::default_dir("codex"))
        .map(|dir| dir.join("sessions"))
}

/// The Codex thread id of the session this launch started, read from the `session_meta` line
/// of its rollout under `sessions` (the leader's sessions folder, see [`sessions_dir`]).
///
/// A rollout binds only when its `payload.cwd` is `cwd` (the leader's working directory) and
/// its start time is not before `since` (the leader record's `started`); the start comes from
/// `payload.timestamp`, the line's own `timestamp`, or the `rollout-<stamp>-*.jsonl` name, in
/// that order. A job's thread never binds: rollouts not marked as interactive
/// ([`is_interactive`]) are skipped, and so are the ids in `job_threads` (asked for only when
/// some rollout qualifies). `None` while no rollout proves the binding, and when several do:
/// nothing here tells the leader's thread from another session in the same folder.
pub fn find_thread(
    sessions: &Path,
    cwd: &Path,
    since: DateTime<Utc>,
    job_threads: impl FnOnce() -> BTreeSet<String>,
) -> Option<String> {
    let mut files = Vec::new();
    crate::quota::rollouts(sessions, &mut files);
    let cwd = canonical_dir(cwd);
    let mut found = BTreeSet::new();
    for (modified, path) in files {
        // A rollout untouched since before the launch cannot hold this launch's session.
        if DateTime::<Utc>::from(modified) < since {
            continue;
        }
        let Some(meta) = session_meta(&path) else {
            continue;
        };
        if meta.interactive && meta.started >= since && canonical_dir(&meta.cwd) == cwd {
            found.insert(meta.id);
        }
    }
    if found.is_empty() {
        return None;
    }
    for job in job_threads() {
        found.remove(&job);
    }
    if found.len() > 1 {
        return None;
    }
    found.pop_first()
}

/// What a rollout's `session_meta` line says about its thread.
struct SessionMeta {
    id: String,
    started: DateTime<Utc>,
    cwd: PathBuf,
    interactive: bool,
}

/// Whether a `session_meta` payload is marked as a session a person opened. `codex exec`, which
/// runs roomia's jobs, marks its rollouts with the source `exec` and the originator `codex_exec`;
/// a subagent's source is an object. A payload with neither field proves nothing.
fn is_interactive(payload: &Value) -> bool {
    let source = &payload["source"];
    let originator = payload["originator"].as_str();
    if source.is_object()
        || matches!(source.as_str(), Some("exec" | "mcp"))
        || originator.is_some_and(|name| name.contains("exec"))
    {
        return false;
    }
    source.is_string() || originator.is_some()
}

/// Reads a rollout's first line, which must be its `session_meta`.
fn session_meta(path: &Path) -> Option<SessionMeta> {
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
    Some(SessionMeta {
        id,
        started,
        cwd,
        interactive: is_interactive(payload),
    })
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

/// First non-empty trimmed line of a captured stream, as a string slice.
fn first_line(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?;
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{ffi::OsStr, fs, thread, time::Instant};

    use crate::{
        mailbox::Watermark,
        wake::{ACCEPTED_ONCE_WAIT_SECONDS, Watcher},
    };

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
        crate::make_test_program(&path).unwrap();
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
    fn nonzero_exit_after_the_queue_confirmation_is_not_sent_again() {
        let dir = temp_dir("queued-fail");
        let script = write_script(
            &dir,
            "codex",
            "#!/bin/sh\necho 'Queued message 42'\necho 'resume failed' >&2\nexit 1\n",
        );
        let transport = CodexTransport::with_program(&script);
        let mut reg = registration("codex", Some(THREAD));
        reg.room = dir.clone();

        match transport.deliver(&reg, "d", TEXT) {
            Err(Error::Ambiguous(reason)) => assert!(reason.contains("resume failed"), "{reason}"),
            other => panic!("expected ambiguous, got {other:?}"),
        }

        let mut watcher = Watcher::in_memory(&dir);
        watcher.register(reg).unwrap();
        let mail = Watermark {
            unread: Some(1),
            acknowledged: 0,
        };
        let start = Utc::now();
        let mut sent = 0;
        for offset in [0, 5, 35, 155] {
            let now = start + chrono::Duration::seconds(offset);
            sent += watcher.tick(now, mail, &transport).unwrap().len();
        }
        assert_eq!(sent, 1);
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
    fn timeout_kills_grandchildren_and_does_not_wait_for_their_pipes() {
        let dir = temp_dir("slow-tree");
        let pid_file = dir.join("pid");
        let script = write_script(
            &dir,
            "codex",
            &format!(
                "#!/bin/sh\nsleep 30 &\necho $! > {}\nwait\n",
                pid_file.display()
            ),
        );
        let mut transport = CodexTransport::with_program(&script);
        transport.timeout = Duration::from_secs(1);
        let reg = registration("codex", Some(THREAD));

        let started = Instant::now();
        let outcome = transport.deliver(&reg, "d", TEXT);
        assert!(matches!(outcome, Err(Error::Ambiguous(_))), "{outcome:?}");
        assert!(started.elapsed() < Duration::from_secs(10));

        let pid = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone_by = Instant::now() + Duration::from_secs(5);
        while roomia_platform::process::birth(pid).is_some() {
            assert!(Instant::now() < gone_by, "the grandchild was not killed");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn exited_child_is_judged_by_its_output_while_a_grandchild_holds_the_pipes() {
        let dir = temp_dir("held-pipes");
        let reg = registration("codex", Some(THREAD));
        for (name, line, accepted) in [
            ("confirmed", "echo 'Queued message 42'", true),
            ("silent", "true", false),
        ] {
            let body = format!("#!/bin/sh\nsleep 15 &\n{line}\n");
            let transport = CodexTransport::with_program(write_script(&dir, name, &body));

            let started = Instant::now();
            let outcome = transport.deliver(&reg, "d", TEXT);
            assert!(started.elapsed() < Duration::from_secs(10));
            if accepted {
                assert_eq!(outcome, Ok(Accepted));
            } else {
                assert!(matches!(outcome, Err(Error::Ambiguous(_))), "{outcome:?}");
            }
        }
    }

    #[test]
    fn delivery_runs_in_the_registered_codex_home() {
        let dir = temp_dir("home");
        let home_file = dir.join("home.txt");
        let script = write_script(
            &dir,
            "codex",
            &format!(
                "#!/bin/sh\nprintf '%s' \"$CODEX_HOME\" > {}\necho 'Queued message 42'\n",
                home_file.display()
            ),
        );
        let mut reg = registration("codex", Some(THREAD));
        reg.codex_home = Some(dir.join("codex2"));

        let transport = CodexTransport::with_program(&script);
        assert_eq!(transport.deliver(&reg, "d", TEXT), Ok(Accepted));
        assert_eq!(
            fs::read_to_string(&home_file).unwrap(),
            dir.join("codex2").display().to_string()
        );
    }

    #[test]
    fn home_falls_back_to_the_moved_main_login_then_to_the_default() {
        let home_of = |home: Option<&Path>, primary: Option<PathBuf>| {
            let mut cmd = Command::new("codex");
            set_home(&mut cmd, home, primary);
            assert!(
                cmd.get_envs()
                    .any(|(key, value)| key == "OPENAI_API_KEY" && value.is_none())
            );
            cmd.get_envs()
                .find(|(key, _)| *key == HOME_VAR)
                .map(|(_, value)| value.map(OsStr::to_owned))
        };
        let own = Path::new("/homes/codex2");
        let moved = PathBuf::from("/homes/main");
        assert_eq!(
            home_of(Some(own), Some(moved.clone())),
            Some(Some(own.into()))
        );
        assert_eq!(home_of(None, Some(moved.clone())), Some(Some(moved.into())));
        assert_eq!(home_of(None, None), Some(None), "CODEX_HOME is removed");
    }

    #[test]
    fn leader_home_is_read_only_from_its_own_run() {
        let entries = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
        let started = entries(&["ROOMIA_LEADER_RUN=r1", "CODEX_HOME=/homes/codex2"]);
        assert_eq!(
            home_in(&started, "r1"),
            Some(Some(PathBuf::from("/homes/codex2")))
        );
        assert_eq!(home_in(&started, "r2"), None);
        assert_eq!(
            home_in(&entries(&["ROOMIA_LEADER_RUN=r1"]), "r1"),
            Some(None)
        );
        assert_eq!(home_in(&[], "r1"), None);
    }

    #[test]
    fn missing_binary_is_retried_then_reported_and_a_new_launch_wakes_once() {
        let dir = temp_dir("missing");
        let transport = CodexTransport::with_program(dir.join("codex"));
        let mut reg = registration("codex", Some(THREAD));
        reg.room = dir.clone();
        let mut watcher = Watcher::in_memory(&dir);
        watcher.register(reg.clone()).unwrap();
        let mail = Watermark {
            unread: Some(1),
            acknowledged: 0,
        };
        let start = Utc::now();
        let attempts = |watcher: &mut Watcher, offset: i64| {
            let now = start + chrono::Duration::seconds(offset);
            watcher.tick(now, mail, &transport).unwrap().len()
        };

        for offset in [0, 5, 35, 155] {
            assert!(watcher.failure(mail).is_none());
            assert_eq!(attempts(&mut watcher, offset), 1, "at {offset} s");
        }
        assert_eq!(attempts(&mut watcher, 1000), 0, "the retries are bounded");
        let reason = watcher.failure(mail).unwrap().last_error.clone().unwrap();
        assert!(
            reason.contains("3 retries") && reason.contains("failed to spawn"),
            "{reason}"
        );

        // Codex is installed and the same thread is resumed: the mail wakes it, once.
        write_script(&dir, "codex", "#!/bin/sh\necho 'Queued message 42'\n");
        reg.generation = 2;
        watcher.register(reg.clone()).unwrap();
        assert_eq!(attempts(&mut watcher, 1001), 1);
        assert!(watcher.failure(mail).is_none());
        let expired = 1001 + ACCEPTED_ONCE_WAIT_SECONDS as i64 + 60;
        assert_eq!(attempts(&mut watcher, expired), 0);
        reg.generation = 3;
        watcher.register(reg).unwrap();
        assert_eq!(attempts(&mut watcher, expired + 1), 0);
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
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"timestamp\":\"{at}\",\"cwd\":\"{}\",\"source\":\"cli\"}}}}",
                cwd.display()
            )
        };
        let find_thread = |sessions: &Path, cwd: &Path, since| {
            super::find_thread(sessions, cwd, since, BTreeSet::new)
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
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"no-stamp\",\"cwd\":\"{}\",\"source\":\"cli\"}}}}\n",
                cwd.display()
            ),
        )
        .unwrap();
        assert_eq!(
            find_thread(&dir.join("sessions-nostamp"), &cwd, since),
            Some("no-stamp".to_owned())
        );
    }

    #[test]
    fn find_thread_never_binds_a_job_and_leaves_an_ambiguous_leader_unbound() {
        let dir = temp_dir("find-job");
        let sessions = dir.join("sessions");
        let since = Utc::now() - chrono::Duration::hours(1);
        let start = |id: &str, marks: Value| {
            let mut payload = serde_json::json!({
                "id": id, "timestamp": Utc::now().to_rfc3339(), "cwd": &dir,
            });
            payload
                .as_object_mut()
                .unwrap()
                .extend(marks.as_object().unwrap().clone());
            let meta = serde_json::json!({"type": "session_meta", "payload": payload});
            rollout(&dir, "2026-12-21T10-00-00", id, &meta.to_string());
        };
        let jobs = || BTreeSet::from(["known-job".to_owned()]);
        let find = || find_thread(&sessions, &dir, since, jobs);

        // Sessions of this folder, started after the leader, that are not the leader's.
        start("exec", serde_json::json!({"source": "exec"}));
        start("exec-old", serde_json::json!({"originator": "codex_exec"}));
        start(
            "subagent",
            serde_json::json!({"source": {"subagent": "review"}, "originator": "codex_cli_rs"}),
        );
        start("unmarked", serde_json::json!({}));
        start("known-job", serde_json::json!({"source": "cli"}));
        assert_eq!(find(), None);

        start(THREAD, serde_json::json!({"source": "cli"}));
        assert_eq!(find(), Some(THREAD.to_owned()));

        // A second interactive session in the folder: either could be the leader's.
        start("other-terminal", serde_json::json!({"source": "cli"}));
        assert_eq!(find(), None);
    }
}

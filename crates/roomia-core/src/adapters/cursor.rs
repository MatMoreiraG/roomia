//! Cursor CLI (`agent`, also installed as `cursor-agent`): headless calls only (v1).
//!
//! A call runs `agent -p --trust --output-format json` in the call's workdir and reads the one
//! `{"type":"result",...}` object it prints. A read-only call adds `--mode ask` and runs inside
//! roomia's role sandbox, which mounts the workspace and room read-only; a writing call adds
//! `--force` so the CLI applies its edits in the job's checkout. The quota comes
//! from `quota::read_cursor` (`agent usage`). The login stays in the user's Cursor account: roomia only runs the CLI, never
//! reads its credentials, and drops `CURSOR_API_KEY` from the child environment.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    adapter::{self, Adapter, Config, MeasuredUsage, Turn, Usage, command, spawn_checked, turn},
    quota::{Quota, Reading, Window, cache_dir},
    roles::{EditScope, Resolved},
    room::Room,
};

/// The executable the Cursor CLI installs (`cursor-agent` is the same program).
pub const CLI: &str = "agent";
const ERROR_PREFIX: &str = "Cursor reported an error";
/// The model the CLI picks without `--model`.
pub const DEFAULT_MODEL: &str = "auto";
const MODELS_FILE: &str = "cursor-models.json";
const STATUS_FILE: &str = "cursor-status.json";
/// How long a model list stays fresh before `agent --list-models` runs again.
const MODELS_TTL: TimeDelta = TimeDelta::hours(24);
/// How long a logged-in (or logged-out) answer from `agent status` is reused.
const LOGGED_IN_TTL: TimeDelta = TimeDelta::minutes(10);
const LOGGED_OUT_TTL: TimeDelta = TimeDelta::minutes(1);
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Default)]
pub struct Cursor(pub Config);

impl Adapter for Cursor {
    fn name(&self) -> &str {
        "cursor"
    }

    fn call(&self, room: &Room, prompt: &str) -> Result<Turn> {
        adapter::call(
            self.name(),
            room,
            &self.0,
            prompt,
            |room, config, role, session, prompt| {
                ensure_role(role)?;
                let cmd = headless_cmd(config, room, session.resume.as_deref(), prompt, role);
                let cmd = adapter::role_command(cmd, self.name(), config, room, role, || {
                    state_dirs(&config.home)
                })?;
                let output = spawn_checked(
                    cmd,
                    config.process_limits().for_cli(),
                    |line| {
                        if let Ok(event) = serde_json::from_slice::<Value>(line) {
                            session.observe(&event, "session_id");
                        }
                        Ok(())
                    },
                    || Ok(()),
                )?;
                let parsed = parse(&output.stdout);
                if let Some(usage) = result_event(&output.stdout).and_then(|event| usage(&event)) {
                    session.measured = Some(MeasuredUsage {
                        usage,
                        metrics: Default::default(),
                        totals: None,
                    });
                }
                finish_call(&output, parsed, || {
                    crate::quota::record_cursor_limit(&config.home, Utc::now())
                })
            },
        )
    }

    fn interactive_cmd(&self, _room: &Room) -> Option<Command> {
        None
    }

    fn quota(&self, _room: &Room) -> Quota {
        crate::quota::read_cursor(&self.0.home, Utc::now())
    }
}

fn finish_call(
    output: &adapter::Output,
    parsed: Result<Turn>,
    record_limit: impl FnOnce() -> Result<()>,
) -> Result<Turn> {
    if parsed.is_err() {
        // A usage-limit refusal is not a generic CLI failure: the router skips the agent.
        if quota_refusal(&output.stdout, &output.stderr) {
            let _ = record_limit();
            return Err(QuotaRefused.into());
        }
        // The result's own message is the most precise; otherwise use the CLI's stderr.
        if let Err(error) = &parsed
            && !error.to_string().starts_with(ERROR_PREFIX)
        {
            output.ensure_success("cursor")?;
        }
    }
    parsed
}

/// The CLI's usage-limit refusal ("You've hit your usage limit ..."), matched on a failed call's
/// combined output.
fn quota_refusal(stdout: &[u8], stderr: &[u8]) -> bool {
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    )
    .to_lowercase();
    text.contains("hit your usage limit")
}

/// The CLI's usage-limit refusal, recognized like Devin's so the router can skip the agent
/// instead of reporting a generic failure.
#[derive(Debug)]
pub struct QuotaRefused;

impl std::fmt::Display for QuotaRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cursor usage limit reached")
    }
}

impl std::error::Error for QuotaRefused {}

/// The CLI has no headless switch to turn its shell tool off, so a role without a shell (viewer,
/// contributor) is refused instead of being run with a shell it does not allow.
fn ensure_role(role: &Resolved) -> Result<()> {
    ensure!(
        role.capabilities.unrestricted_shell(),
        "cursor: the {} role has no shell, and the Cursor CLI cannot turn its shell off in a \
         headless call; only the operator role can run it",
        role.name
    );
    Ok(())
}

fn headless_cmd(
    config: &Config,
    room: &Room,
    session: Option<&str>,
    prompt: &str,
    role: &Resolved,
) -> Command {
    // `--trust` trusts the current directory only: the call's workdir (the job's checkout for a
    // writing job, the workspace for a read-only one).
    let mut cmd = command(CLI, &room.workspace());
    cmd.args(["-p", "--trust", "--output-format", "json"]);
    if role.capabilities.scope() == EditScope::ReadOnly {
        cmd.args(["--mode", "ask"]);
    } else {
        // Without --force a print-mode call only proposes its edits.
        cmd.arg("--force");
    }
    if let Some(model) = &config.model {
        cmd.args(["--model", model]);
    }
    if let Some(id) = session {
        cmd.args(["--resume", id]);
    }
    cmd.args(&config.args);
    // Only the user's own login: never an API key from the environment.
    cmd.env_remove("CURSOR_API_KEY");
    cmd.env("NO_COLOR", "1");
    // A prompt that starts with '-' would be read as an option.
    if prompt.starts_with('-') {
        cmd.arg(format!(" {prompt}"));
    } else {
        cmd.arg(prompt);
    }
    cmd
}

/// Writable state for the sandboxed CLI: `~/.cursor` (created when missing) and, when it exists,
/// `~/.config/cursor`.
fn state_dirs(home: &Path) -> Result<Vec<PathBuf>> {
    let home = home
        .canonicalize()
        .context("could not resolve Cursor home")?;
    let mut dirs = Vec::new();
    for (relative, create) in [(".cursor", true), (".config/cursor", false)] {
        let path = home.join(relative);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => ensure!(
                metadata.is_dir(),
                "Cursor sandbox path must be a directory: {}",
                path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !create {
                    continue;
                }
                fs::create_dir_all(&path)?;
            }
            Err(error) => return Err(error.into()),
        }
        let resolved = path.canonicalize()?;
        ensure!(resolved == path, "Cursor sandbox path changed");
        dirs.push(resolved);
    }
    Ok(dirs)
}

/// The `{"type":"result",...}` object: the whole output, or the last such JSON line.
fn result_event(bytes: &[u8]) -> Option<Value> {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes)
        && value["type"] == "result"
    {
        return Some(value);
    }
    adapter::json_lines(bytes)
        .filter(|event| event["type"] == "result")
        .last()
}

/// Tokens of the call. `inputTokens` leaves out cache reads and writes (Cursor lists them apart),
/// so input counts all three, as for the other adapters; `outputTokens` already holds the
/// reasoning tokens.
fn usage(event: &Value) -> Option<Usage> {
    let usage = event.get("usage").filter(|usage| usage.is_object())?;
    let count = |key: &str| usage[key].as_u64().unwrap_or_default();
    let cached = count("cacheReadTokens");
    Some(Usage {
        input_tokens: count("inputTokens")
            .saturating_add(count("cacheWriteTokens"))
            .saturating_add(cached),
        cached_tokens: cached,
        output_tokens: count("outputTokens"),
    })
}

fn parse(bytes: &[u8]) -> Result<Turn> {
    let event = result_event(bytes).context("Cursor printed no result")?;
    if event["is_error"].as_bool() == Some(true)
        || event["subtype"]
            .as_str()
            .is_some_and(|kind| kind != "success")
    {
        let message = event["result"]
            .as_str()
            .or_else(|| event["error"].as_str())
            .or_else(|| event["error"]["message"].as_str())
            .or_else(|| event["subtype"].as_str())
            .filter(|message| !message.trim().is_empty())
            .unwrap_or("unknown error");
        bail!("{ERROR_PREFIX}: {}", message.trim());
    }
    turn(
        event["session_id"].as_str(),
        event["result"].as_str(),
        usage(&event).unwrap_or_default(),
    )
}

/// The quota before any reading (or after one that failed): unknown. With no plan, routing
/// treats it as paid with no reading: last on a weight tie. `quota::read_cursor` returns this
/// until `agent usage` has been read.
pub fn quota() -> Quota {
    Quota {
        agent: "cursor".into(),
        windows: vec![Window {
            name: "Usage".into(),
            used: Reading::Unknown,
            resets_at: None,
            read_at: None,
            credits: None,
        }],
        limits: Default::default(),
        plan: None,
        error: Some("Cursor quota not read yet; quota unknown".into()),
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Models {
    read_at: Option<DateTime<Utc>>,
    #[serde(default)]
    models: Vec<String>,
}

/// The model ids `agent --list-models` reports, cached in `$XDG_CACHE_HOME/roomia` for a day.
/// `None` when the CLI never gave a list (not installed, logged out).
pub fn models(home: &Path) -> Option<Vec<String>> {
    models_with(&cache_dir(home).join(MODELS_FILE), Utc::now(), || {
        let mut cmd = Command::new(CLI);
        cmd.arg("--list-models")
            .env("NO_COLOR", "1")
            .env_remove("CURSOR_API_KEY");
        let output = adapter::capture(cmd, PROBE_TIMEOUT).ok()?;
        output
            .status
            .success()
            .then(|| parse_models(&String::from_utf8_lossy(&output.stdout)))
            .filter(|models| !models.is_empty())
    })
}

fn models_with(
    path: &Path,
    now: DateTime<Utc>,
    fetch: impl FnOnce() -> Option<Vec<String>>,
) -> Option<Vec<String>> {
    let cached: Models = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let fresh = cached
        .read_at
        .is_some_and(|at| at <= now && now - at < MODELS_TTL);
    if fresh && !cached.models.is_empty() {
        return Some(cached.models);
    }
    match fetch() {
        Some(models) => {
            let entry = Models {
                read_at: Some(now),
                models,
            };
            if let Some(parent) = path.parent()
                && fs::create_dir_all(parent).is_ok()
                && let Ok(text) = serde_json::to_vec(&entry)
            {
                let _ = fs::write(path, text);
            }
            Some(entry.models)
        }
        // A stale list beats none.
        None => (!cached.models.is_empty()).then_some(cached.models),
    }
}

/// Ids from `id - Label` lines; headers, blank lines and anything else are skipped.
fn parse_models(text: &str) -> Vec<String> {
    let mut models: Vec<String> = text
        .lines()
        .filter_map(|line| {
            let (id, _) = line.trim().split_once(" - ")?;
            let id = id.trim();
            (!id.is_empty()
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':')))
            .then(|| id.to_owned())
        })
        .collect();
    models.dedup();
    models
}

#[derive(Deserialize, Serialize)]
struct Status {
    checked_at: DateTime<Utc>,
    logged_in: bool,
}

/// Whether `agent status` exits 0 (logged in), reusing the answer for a few minutes. Only the exit
/// status is kept; the CLI's output and credentials are never read.
pub fn logged_in(home: &Path) -> bool {
    logged_in_with(&cache_dir(home).join(STATUS_FILE), Utc::now(), probe)
}

/// Runs `agent status` now, without reading or writing the status cache.
pub fn probe() -> bool {
    let mut cmd = Command::new(CLI);
    cmd.arg("status")
        .env("NO_COLOR", "1")
        .env_remove("CURSOR_API_KEY");
    adapter::capture(cmd, PROBE_TIMEOUT).is_ok_and(|output| output.status.success())
}

/// The last known login status, regardless of the refresh interval.
pub fn logged_in_cached(home: &Path) -> Option<bool> {
    read_status(&cache_dir(home).join(STATUS_FILE)).map(|status| status.logged_in)
}

fn read_status(path: &Path) -> Option<Status> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Status>(&bytes).ok())
}

fn logged_in_with(path: &Path, now: DateTime<Utc>, check: impl FnOnce() -> bool) -> bool {
    if let Some(status) = read_status(path) {
        let ttl = if status.logged_in {
            LOGGED_IN_TTL
        } else {
            LOGGED_OUT_TTL
        };
        if status.checked_at <= now && now - status.checked_at < ttl {
            return status.logged_in;
        }
    }
    let logged_in = check();
    if let Some(parent) = path.parent()
        && fs::create_dir_all(parent).is_ok()
        && let Ok(text) = serde_json::to_vec(&Status {
            checked_at: now,
            logged_in,
        })
    {
        let _ = fs::write(path, text);
    }
    logged_in
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roles::{Assignment, Policy};

    /// A cursor role as a call gets it, with the operator role switched on whatever the
    /// platform's default.
    fn role(room: &Room, name: Option<&str>) -> Result<Resolved> {
        let mut policy = Policy::load(room)?;
        policy.operator = true;
        policy.resolve(
            room,
            "cursor",
            "cursor",
            &Assignment::default(),
            name,
            false,
        )
    }

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn writing_calls_force_edits_and_read_only_calls_use_ask_mode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let config = Config {
            model: Some("gpt-5.3-codex".into()),
            effort: Some(crate::adapter::Effort::High),
            args: vec!["--fixture".into()],
            ..Config::default()
        };
        let mut role = role(&room, Some("operator"))?;
        let cmd = headless_cmd(&config, &room, Some("chat-1"), "prompt", &role);
        let writing = args(&cmd);
        assert_eq!(
            writing,
            [
                "-p",
                "--trust",
                "--output-format",
                "json",
                "--force",
                "--model",
                "gpt-5.3-codex",
                "--resume",
                "chat-1",
                "--fixture",
                "prompt"
            ]
        );
        assert_eq!(cmd.get_program(), CLI);
        assert_eq!(cmd.get_current_dir(), Some(room.workspace().as_path()));
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "CURSOR_API_KEY" && value.is_none())
        );

        role.capabilities.restrict_to_read_only();
        let reading = args(&headless_cmd(
            &Config::default(),
            &room,
            None,
            "-look",
            &role,
        ));
        assert_eq!(
            reading,
            [
                "-p",
                "--trust",
                "--output-format",
                "json",
                "--mode",
                "ask",
                " -look"
            ]
        );
        Ok(())
    }

    #[test]
    fn roles_without_a_free_shell_are_refused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        assert!(ensure_role(&role(&room, Some("operator"))?).is_ok());
        assert_eq!(role(&room, None)?.name, "operator");
        for name in ["viewer", "contributor"] {
            let error = ensure_role(&role(&room, Some(name))?)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("{name} role has no shell")),
                "{error}"
            );
        }
        Ok(())
    }

    #[test]
    fn parses_the_result_and_its_usage() -> Result<()> {
        let out = br#"{"type":"result","subtype":"success","is_error":false,"duration_ms":2100,"result":"pong","session_id":"chat-9","request_id":"r1","usage":{"inputTokens":8363,"outputTokens":27,"cacheReadTokens":4224,"cacheWriteTokens":10,"reasoningTokens":26}}"#;
        let reply = parse(out)?;
        assert_eq!(
            (reply.session_id.as_str(), reply.text.as_str()),
            ("chat-9", "pong")
        );
        assert_eq!(
            reply.usage,
            Usage {
                input_tokens: 8363 + 4224 + 10,
                cached_tokens: 4224,
                output_tokens: 27,
            }
        );
        // Pretty-printed or after other lines, the result is still found.
        let lines = b"note\n{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\",\"session_id\":\"s\"}\n";
        assert_eq!(parse(lines)?.text, "ok");
        let pretty = b"{\n  \"type\": \"result\",\n  \"is_error\": false,\n  \"result\": \"ok\",\n  \"session_id\": \"s\"\n}\n";
        assert_eq!(parse(pretty)?.usage, Usage::default());
        Ok(())
    }

    #[test]
    fn an_error_result_fails_with_the_cli_message() {
        let out = br#"{"type":"result","subtype":"error","is_error":true,"result":"Model not available: nope","session_id":"chat-2","usage":{"inputTokens":5,"outputTokens":0}}"#;
        let error = parse(out).unwrap_err().to_string();
        assert_eq!(error, "Cursor reported an error: Model not available: nope");
        assert_eq!(
            result_event(out).and_then(|event| usage(&event)),
            Some(Usage {
                input_tokens: 5,
                cached_tokens: 0,
                output_tokens: 0
            })
        );
        let bare = br#"{"type":"result","is_error":true,"session_id":"chat-3"}"#;
        assert_eq!(
            parse(bare).unwrap_err().to_string(),
            "Cursor reported an error: unknown error"
        );
        assert!(
            parse(b"Error: not logged in\n")
                .unwrap_err()
                .to_string()
                .contains("no result")
        );
    }

    #[test]
    fn quota_is_unknown_and_not_free() {
        let quota = quota();
        assert_eq!(quota.agent, "cursor");
        assert!(quota.windows.iter().all(|w| w.used == Reading::Unknown));
        assert!(!crate::posture::is_free(
            "cursor",
            quota.plan.as_deref(),
            None
        ));
    }

    #[test]
    fn reads_model_ids_from_the_list() {
        let text = "Available models\n\nauto - Auto\ncomposer-2.5 - Composer 2.5\ngpt-5.3-codex - GPT-5.3 Codex (current)\nclaude-sonnet-5-thinking-high - Sonnet 5 Thinking High\ncursor-grok-4.5-high - Grok 4.5 High\nTip: use --model <id>\n";
        assert_eq!(
            parse_models(text),
            [
                "auto",
                "composer-2.5",
                "gpt-5.3-codex",
                "claude-sonnet-5-thinking-high",
                "cursor-grok-4.5-high"
            ]
        );
    }

    #[test]
    fn model_list_is_cached_for_a_day_and_kept_when_a_refresh_fails() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cache").join(MODELS_FILE);
        let now = Utc::now();
        assert_eq!(models_with(&path, now, || None), None);
        let first = models_with(&path, now, || Some(vec!["auto".into(), "a".into()]));
        assert_eq!(first.as_deref(), Some(&["auto".into(), "a".into()][..]));
        // Fresh: the CLI is not asked again.
        let cached = models_with(&path, now + TimeDelta::hours(1), || {
            panic!("a fresh list must not run the CLI")
        });
        assert_eq!(cached, first);
        // Stale: asked again; a failure keeps the old list.
        let later = now + TimeDelta::hours(25);
        assert_eq!(models_with(&path, later, || None), first);
        assert_eq!(
            models_with(&path, later, || Some(vec!["b".into()])),
            Some(vec!["b".into()])
        );
        Ok(())
    }

    #[test]
    fn login_check_is_cached_briefly() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(STATUS_FILE);
        let now = Utc::now();
        assert!(!logged_in_with(&path, now, || false));
        // A logged-out answer is rechecked after a minute.
        assert!(!logged_in_with(&path, now + TimeDelta::seconds(30), || {
            panic!("cached")
        }));
        assert!(logged_in_with(&path, now + TimeDelta::minutes(2), || true));
        assert!(logged_in_with(&path, now + TimeDelta::minutes(8), || {
            panic!("cached")
        }));
        assert!(!logged_in_with(&path, now + TimeDelta::minutes(13), || {
            false
        }));
        Ok(())
    }

    #[test]
    fn state_dirs_create_the_cursor_folder_and_keep_an_existing_config() -> Result<()> {
        let home = tempfile::tempdir()?;
        let dirs = state_dirs(home.path())?;
        let base = home.path().canonicalize()?;
        assert_eq!(dirs, [base.join(".cursor")]);
        fs::create_dir_all(home.path().join(".config/cursor"))?;
        assert_eq!(
            state_dirs(home.path())?,
            [base.join(".cursor"), base.join(".config/cursor")]
        );
        fs::remove_dir(home.path().join(".cursor"))?;
        fs::write(home.path().join(".cursor"), "")?;
        assert!(state_dirs(home.path()).is_err());
        Ok(())
    }

    const LIMIT_TEXT: &str = "You've hit your usage limit. Upgrade or wait until Dec 15";

    #[test]
    fn quota_refusal_matches_the_usage_limit_text_only() {
        let result = format!(
            r#"{{"type":"result","subtype":"error","is_error":true,"result":"{LIMIT_TEXT}"}}"#
        );
        assert!(quota_refusal(result.as_bytes(), b""));
        assert!(quota_refusal(b"", LIMIT_TEXT.as_bytes()));
        assert!(quota_refusal(
            b"",
            "you\u{2019}ve hit your usage limit".as_bytes()
        ));
        assert!(!quota_refusal(b"", b"Error: not logged in"));
        assert!(!quota_refusal(b"Model not available: nope", b""));
    }

    #[cfg(unix)]
    fn failed(stdout: &str, stderr: &str) -> crate::adapter::Output {
        use std::os::unix::process::ExitStatusExt;

        crate::adapter::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_usage_limit_failure_is_a_quota_refusal_and_limits_the_next_call() {
        let cache = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let record = || crate::quota::record_cursor_limit_in(cache.path(), now);
        let result = format!(
            r#"{{"type":"result","subtype":"error","is_error":true,"result":"{LIMIT_TEXT}","session_id":"chat-4"}}"#
        );
        for output in [failed(&result, ""), failed("", LIMIT_TEXT)] {
            let error = finish_call(&output, parse(&output.stdout), record).unwrap_err();
            assert!(error.is::<QuotaRefused>(), "{error:#}");
        }
        let quota = crate::quota::read_cursor_in(cache.path(), now);
        assert_eq!(quota.windows[0].used, Reading::Limited);
        assert!(quota.check_limited().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_normal_failure_stays_a_plain_failure() {
        let cache = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let record = || -> Result<()> { panic!("only a usage limit is recorded") };
        let result = r#"{"type":"result","subtype":"error","is_error":true,"result":"Model not available: nope"}"#;
        for output in [failed(result, ""), failed("", "Error: not logged in")] {
            let error = finish_call(&output, parse(&output.stdout), record).unwrap_err();
            assert!(!error.is::<QuotaRefused>(), "{error:#}");
        }
        let quota = crate::quota::read_cursor_in(cache.path(), now);
        assert_eq!(quota.windows[0].used, Reading::Unknown);
    }
}

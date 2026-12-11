//! Devin CLI (`devin`): headless calls only (v1).
//!
//! A call runs `devin -p PROMPT --respect-workspace-trust false --permission-mode MODE
//! --process-model in-process --export FILE` in the call's workdir and reads the reply from
//! stdout. A read-only call uses `normal`, which auto-approves only read-only tools (a write is
//! rejected in print mode); a writing call uses `smart`, which also auto-approves the edits and
//! safe commands an operator needs. `--process-model in-process` keeps the agent loop
//! inside roomia's role sandbox instead of the shared background daemon. The reply's session id
//! and token totals come from the `--export` file the CLI writes next to its own state. Devin
//! quota comes from `quota::read_devin` (its `/usage` screen, read on a pseudo-terminal); a
//! "quota exhausted"/"usage limit" failure is a
//! [`QuotaRefused`] so routing can skip the agent. The login stays in the user's Devin account:
//! roomia only runs the CLI, never reads its credentials.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    adapter::{
        self, Adapter, Config, MeasuredUsage, SessionRun, Turn, Usage, command, spawn_checked, turn,
    },
    quota::{Quota, Reading, Window, cache_dir},
    roles::{EditScope, Resolved},
    room::Room,
};

/// The executable the Devin CLI installs.
pub const CLI: &str = "devin";
const MODELS_FILE: &str = "devin-models.json";
const STATUS_FILE: &str = "devin-status.json";
/// How long a model list stays fresh before `devin models` runs again.
const MODELS_TTL: TimeDelta = TimeDelta::hours(24);
/// How long a logged-in (or logged-out) answer from `devin auth status` is reused.
const LOGGED_IN_TTL: TimeDelta = TimeDelta::minutes(10);
const LOGGED_OUT_TTL: TimeDelta = TimeDelta::minutes(1);
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Default)]
pub struct Devin(pub Config);

impl Adapter for Devin {
    fn name(&self) -> &str {
        "devin"
    }

    fn call(&self, room: &Room, prompt: &str) -> Result<Turn> {
        adapter::call(
            self.name(),
            room,
            &self.0,
            prompt,
            |room, config, role, session, prompt| {
                ensure_role(role)?;
                // The export must land where the sandbox mounts writable: the CLI's own data
                // dir, which `state_dirs` below provides.
                let export = export_path(&config.home);
                let cmd = headless_cmd(
                    config,
                    room,
                    session.resume.as_deref(),
                    prompt,
                    role,
                    &export,
                );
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
                let export = read_export(&export);
                finish_call(&output, export.as_ref(), session)
            },
        )
    }

    fn interactive_cmd(&self, _room: &Room) -> Option<Command> {
        None
    }

    fn quota(&self, _room: &Room) -> Quota {
        crate::quota::read_devin(&self.0.home, Utc::now())
    }
}

/// The CLI has no headless switch that keeps the shell tool while turning writes off for every
/// role, so a role that restricts the shell is refused instead of being run with a shell it does
/// not allow.
fn finish_call(
    output: &crate::adapter::Output,
    export: Option<&Value>,
    session: &mut SessionRun,
) -> Result<Turn> {
    let parsed = parse(&output.stdout, export);
    if let Some(usage) = export.and_then(export_usage) {
        session.measured = Some(MeasuredUsage {
            usage,
            metrics: Default::default(),
            totals: None,
        });
    }
    if parsed.is_err() {
        // A quota refusal is not a generic CLI failure: the router skips the agent.
        if quota_refusal(&output.stdout, &output.stderr) {
            return Err(QuotaRefused.into());
        }
        output.ensure_success("devin")?;
    }
    parsed
}

fn ensure_role(role: &Resolved) -> Result<()> {
    ensure!(
        role.capabilities.unrestricted_shell(),
        "devin: the {} role has no shell, and the Devin CLI cannot turn its shell off in a \
         headless call; only the operator role can run it",
        role.name
    );
    Ok(())
}

static EXPORT_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A unique `--export` target inside the CLI's own data dir (mounted writable by the role
/// sandbox); removed once read.
fn export_path(home: &Path) -> PathBuf {
    let unique = EXPORT_COUNTER.fetch_add(1, Ordering::Relaxed);
    home.join(".local/share/devin").join(format!(
        "roomia-export-{}-{unique}.json",
        std::process::id()
    ))
}

fn headless_cmd(
    config: &Config,
    room: &Room,
    session: Option<&str>,
    prompt: &str,
    role: &Resolved,
    export: &Path,
) -> Command {
    let mut cmd = command(CLI, &room.workspace());
    // `-p` takes the prompt as its value, so it goes first: a prompt that starts with '-' would
    // otherwise be read as an option, and a trailing `config.args` option could swallow it.
    // A leading space keeps a '-'-prompt from being parsed as a flag anyway.
    cmd.arg("-p");
    if prompt.starts_with('-') {
        cmd.arg(format!(" {prompt}"));
    } else {
        cmd.arg(prompt);
    }
    // `normal` auto-approves read-only tools only: a write is rejected in print mode (verified).
    // `smart` also auto-approves workspace edits and the safe commands a writing role needs.
    let mode = match role.capabilities.scope() {
        EditScope::ReadOnly => "normal",
        _ => "smart",
    };
    cmd.args([
        "--respect-workspace-trust",
        "false",
        "--permission-mode",
        mode,
        // In-process keeps the agent loop inside roomia's sandbox; the shared daemon would run
        // the tools outside it.
        "--process-model",
        "in-process",
        "--export",
    ])
    .arg(export);
    if let Some(model) = &config.model {
        cmd.args(["--model", model]);
    }
    if let Some(id) = session {
        cmd.args(["--resume", id]);
    }
    cmd.args(&config.args);
    // The CLI rejects a non-boolean DEVIN_SANDBOX before flags apply; roomia sandboxes itself.
    cmd.env_remove("DEVIN_SANDBOX");
    cmd.env("NO_COLOR", "1");
    cmd
}

/// Writable state for the sandboxed CLI: `~/.local/share/devin` (credentials and sessions,
/// created when missing) and, when it exists, `~/.config/devin`.
fn state_dirs(home: &Path) -> Result<Vec<PathBuf>> {
    let home = home
        .canonicalize()
        .context("could not resolve Devin home")?;
    let mut dirs = Vec::new();
    for (relative, create) in [(".local/share/devin", true), (".config/devin", false)] {
        let path = home.join(relative);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => ensure!(
                metadata.is_dir(),
                "Devin sandbox path must be a directory: {}",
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
        ensure!(resolved == path, "Devin sandbox path changed");
        dirs.push(resolved);
    }
    Ok(dirs)
}

/// Reads and removes the `--export` file. `None` when the CLI wrote nothing readable (a failed
/// call may still export a partial conversation).
fn read_export(path: &Path) -> Option<Value> {
    let export = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let _ = fs::remove_file(path);
    export
}

/// Token totals of the call from the export's `final_metrics`. `total_prompt_tokens` is taken as
/// the input count as reported (whether it already includes the cached share is unverified);
/// `total_cached_tokens` is the cached part and `total_completion_tokens` the output.
fn export_usage(export: &Value) -> Option<Usage> {
    let metrics = export.get("final_metrics")?.as_object()?;
    let count = |key: &str| metrics.get(key)?.as_u64();
    Some(Usage {
        input_tokens: count("total_prompt_tokens")?,
        cached_tokens: count("total_cached_tokens").unwrap_or_default(),
        output_tokens: count("total_completion_tokens").unwrap_or_default(),
    })
}

fn parse(bytes: &[u8], export: Option<&Value>) -> Result<Turn> {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim();
    ensure!(!text.is_empty(), "Devin printed no reply");
    let export = export.context("Devin printed a reply but wrote no session export")?;
    let session = export["session_id"]
        .as_str()
        .context("Devin's session export has no session_id")?;
    let usage = export_usage(export).unwrap_or_default();
    turn(Some(session), Some(text), usage)
}

/// The CLI's own quota/usage-limit refusal, matched on a failed call's combined output. The
/// exact wording was not observed live (the free plan's error was not triggered); these are the
/// phrases the CLI and its API use.
fn quota_refusal(stdout: &[u8], stderr: &[u8]) -> bool {
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    )
    .to_lowercase();
    [
        "quota exhausted",
        "usage limit",
        "usage paused",
        "rate limit",
        "resource_exhausted",
        "too many requests",
        "usage quota has been exhausted",
        "-32011",
    ]
    .iter()
    .any(|phrase| text.contains(phrase))
}

/// The CLI's quota refusal, recognized like OpenCode's free-limit hit so the router can skip the
/// agent instead of reporting a generic failure.
#[derive(Debug)]
pub struct QuotaRefused;

impl std::fmt::Display for QuotaRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("devin usage limit reached")
    }
}

impl std::error::Error for QuotaRefused {}

/// The quota before any reading (or after one that failed): unknown. With no plan, routing
/// treats it as paid with no reading: last on a weight tie. `quota::read_devin` returns this
/// until the `/usage` screen has been read.
pub fn quota() -> Quota {
    Quota {
        agent: "devin".into(),
        windows: vec![Window {
            name: "Usage".into(),
            used: Reading::Unknown,
            resets_at: None,
            read_at: None,
            credits: None,
        }],
        limits: Default::default(),
        plan: None,
        error: Some("Devin quota not read yet; quota unknown".into()),
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Models {
    read_at: Option<DateTime<Utc>>,
    #[serde(default)]
    models: Vec<String>,
}

/// The model ids `devin models` accepts (family slugs, aliases and member UIDs), cached in
/// `$XDG_CACHE_HOME/roomia` for a day. `None` when the CLI never gave a list (not installed,
/// logged out).
pub fn models(home: &Path) -> Option<Vec<String>> {
    models_with(&cache_dir(home).join(MODELS_FILE), Utc::now(), || {
        let mut cmd = Command::new(CLI);
        cmd.arg("models")
            .env("NO_COLOR", "1")
            .env_remove("DEVIN_SANDBOX");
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

fn model_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
}

/// Ids from `devin models`: family headers `Name (slug)`, indented member lines whose first
/// token is the model UID, and `aliases: a, b` lines. Headers, prices and the footer are skipped.
fn parse_models(text: &str) -> Vec<String> {
    let mut models = Vec::new();
    let mut push = |id: &str| {
        let id = id.trim();
        if model_id(id) && !models.iter().any(|known| known == id) {
            models.push(id.to_owned());
        }
    };
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(aliases) = trimmed.strip_prefix("aliases:") {
            for alias in aliases.split(',') {
                push(alias);
            }
        } else if line.starts_with(char::is_whitespace) {
            // A member line: `  model-uid   Label  [price]`.
            if let Some(id) = trimmed.split_whitespace().next() {
                push(id);
            }
        } else if trimmed.ends_with(')')
            && let Some((_, slug)) = trimmed.rsplit_once('(')
        {
            // A family header: `Family Name (family-slug)`.
            push(slug.trim_end_matches(')'));
        }
    }
    models
}

#[derive(Deserialize, Serialize)]
struct Status {
    checked_at: DateTime<Utc>,
    logged_in: bool,
}

/// Whether `devin auth status` exits 0 (logged in), reusing the answer for a few minutes. Only
/// the exit status is kept; the CLI's output and credentials are never read.
pub fn logged_in(home: &Path) -> bool {
    logged_in_with(&cache_dir(home).join(STATUS_FILE), Utc::now(), probe)
}

/// Runs `devin auth status` now, without reading or writing the status cache.
pub fn probe() -> bool {
    let mut cmd = Command::new(CLI);
    cmd.arg("auth")
        .arg("status")
        .env("NO_COLOR", "1")
        .env_remove("DEVIN_SANDBOX");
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

    /// A devin role as a call gets it, with the operator role switched on whatever the
    /// platform's default.
    fn role(room: &Room, name: Option<&str>) -> Result<Resolved> {
        let mut policy = Policy::load(room)?;
        policy.operator = true;
        policy.resolve(room, "devin", "devin", &Assignment::default(), name, false)
    }

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn writing_calls_use_smart_mode_and_read_only_calls_use_normal() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let home = dir.path().join("home");
        let config = Config {
            model: Some("swe-2-flash-high".into()),
            args: vec!["--fixture".into()],
            ..Config::default()
        };
        let mut role = role(&room, Some("operator"))?;
        let export = export_path(&home);
        let cmd = headless_cmd(&config, &room, Some("chat-1"), "prompt", &role, &export);
        assert_eq!(
            args(&cmd),
            [
                "-p",
                "prompt",
                "--respect-workspace-trust",
                "false",
                "--permission-mode",
                "smart",
                "--process-model",
                "in-process",
                "--export",
                export.to_str().unwrap(),
                "--model",
                "swe-2-flash-high",
                "--resume",
                "chat-1",
                "--fixture",
            ]
        );
        assert_eq!(cmd.get_program(), CLI);
        assert_eq!(cmd.get_current_dir(), Some(room.workspace().as_path()));
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "DEVIN_SANDBOX" && value.is_none())
        );

        role.capabilities.restrict_to_read_only();
        let reading = args(&headless_cmd(
            &Config::default(),
            &room,
            None,
            "-look",
            &role,
            &export,
        ));
        let mode = reading
            .windows(2)
            .find(|pair| pair[0] == "--permission-mode")
            .map(|pair| pair[1].as_str());
        assert_eq!(mode, Some("normal"));
        assert_eq!(reading[1], " -look");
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
    fn parses_the_reply_session_and_usage_from_the_export() -> Result<()> {
        let export = serde_json::json!({
            "schema_version": "ATIF-v1.7",
            "session_id": "marked-article",
            "steps": [],
            "final_metrics": {
                "total_prompt_tokens": 16303,
                "total_completion_tokens": 27,
                "total_cached_tokens": 5376,
                "total_steps": 8
            }
        });
        let reply = parse(b"pong\n", Some(&export))?;
        assert_eq!(
            (reply.session_id.as_str(), reply.text.as_str()),
            ("marked-article", "pong")
        );
        assert_eq!(
            reply.usage,
            Usage {
                input_tokens: 16303,
                cached_tokens: 5376,
                output_tokens: 27,
            }
        );
        assert!(parse(b"", Some(&export)).is_err());
        assert!(parse(b"pong\n", None).is_err());
        Ok(())
    }

    #[test]
    fn quota_phrases_are_recognized_only_as_failures() {
        assert!(quota_refusal(
            b"",
            b"Error: Quota exhausted, please upgrade"
        ));
        assert!(quota_refusal(b"", b"Usage limit reached"));
        assert!(quota_refusal(b"", b"HTTP 429 resource_exhausted"));
        assert!(!quota_refusal(b"all good", b""));
        assert!(!quota_refusal(b"", b"Error: not logged in"));
    }

    #[test]
    fn quota_refusal_matches_json_rpc_code_and_usage_quota_text() {
        let stdout = br#"{"jsonrpc":"2.0","error":{"code":-32011,"message":"Your weekly usage quota has been exhausted"}}"#;
        assert!(quota_refusal(stdout, b""));
        assert!(quota_refusal(
            b"",
            b"{\"error\":{\"code\":-32011,\"message\":\"Your weekly usage quota has been exhausted\"}}"
        ));
    }

    #[test]
    fn quota_is_unknown_and_not_free() {
        let quota = quota();
        assert_eq!(quota.agent, "devin");
        assert!(quota.windows.iter().all(|w| w.used == Reading::Unknown));
        assert!(!crate::posture::is_free(
            "devin",
            quota.plan.as_deref(),
            None
        ));
    }

    #[test]
    fn reads_model_ids_from_the_models_list() {
        let text = "Available models (3 families)\n\nAdaptive (adaptive)\n  adaptive    Adaptive  [$0.5 / 1M Input]\n\nSWE-2 (swe-2)\n  aliases: swe\n  swe-2-high    SWE-2 High  [$0.5 / 1M Input]\n  swe-2-medium  SWE-2 Medium  [$0.5 / 1M Input]\n\nPass a family slug, alias, or model UID to `--model`.\n";
        assert_eq!(
            parse_models(text),
            ["adaptive", "swe-2", "swe", "swe-2-high", "swe-2-medium"]
        );
    }

    #[test]
    fn model_list_is_cached_for_a_day_and_kept_when_a_refresh_fails() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cache").join(MODELS_FILE);
        let now = Utc::now();
        assert_eq!(models_with(&path, now, || None), None);
        let first = models_with(&path, now, || Some(vec!["adaptive".into(), "a".into()]));
        assert_eq!(first.as_deref(), Some(&["adaptive".into(), "a".into()][..]));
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
    fn state_dirs_create_the_devin_data_dir_and_keep_an_existing_config() -> Result<()> {
        let home = tempfile::tempdir()?;
        let dirs = state_dirs(home.path())?;
        let base = home.path().canonicalize()?;
        assert_eq!(dirs, [base.join(".local/share/devin")]);
        fs::create_dir_all(home.path().join(".config/devin"))?;
        assert_eq!(
            state_dirs(home.path())?,
            [base.join(".local/share/devin"), base.join(".config/devin")]
        );
        fs::remove_dir_all(home.path().join(".local/share/devin"))?;
        fs::create_dir_all(home.path().join(".local/share"))?;
        fs::write(home.path().join(".local/share/devin"), "")?;
        assert!(state_dirs(home.path()).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_call_still_records_measured_usage_from_export() {
        use std::os::unix::process::ExitStatusExt;

        let output = crate::adapter::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: Vec::new(),
            stderr: b"boom".to_vec(),
        };
        let export = serde_json::json!({
            "final_metrics": {
                "total_prompt_tokens": 1200,
                "total_cached_tokens": 300,
                "total_completion_tokens": 45
            }
        });
        let mut session = SessionRun::default();
        assert!(finish_call(&output, Some(&export), &mut session).is_err());
        let measured = session.measured.expect("export usage must be recorded");
        assert_eq!(
            measured.usage,
            Usage {
                input_tokens: 1200,
                cached_tokens: 300,
                output_tokens: 45,
            }
        );
    }
}

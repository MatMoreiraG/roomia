//! Devin CLI (`devin`): headless calls and `LEAD_SESSIONS` for `roomia lead devin`.
//!
//! A call runs `devin -p PROMPT --respect-workspace-trust false --permission-mode MODE
//! --process-model in-process --export FILE` in the call's workdir and reads the reply from
//! stdout. Every call uses `dangerous`, so `check_sandbox` refuses to run outside the enforced
//! sandbox (the read-only mounts stop a read-only call writing). Repeated confirmation refusals
//! on stderr fail the call fast.
//! `--process-model in-process` keeps the agent loop
//! inside roomia's role sandbox instead of the shared background daemon. The reply's session id
//! and token totals come from the `--export` file the CLI writes next to its own state. Devin
//! quota comes from `quota::read_devin` (its `/usage` screen, read on a pseudo-terminal); a
//! "quota exhausted"/"usage limit" refusal, on a failed call or on the CLI's own `Error:` line
//! even when a reply parsed, is a [`QuotaRefused`] so routing can skip the agent. The login
//! stays in the user's Devin account: roomia only runs the CLI, never reads its credentials.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result, ensure};
use chrono::Utc;
use serde_json::Value;

use crate::{
    adapter::{
        self, Adapter, Config, MeasuredUsage, SessionRun, Turn, Usage, command,
        spawn_checked_stderr, turn,
    },
    models::{self, CATALOG_TIMEOUT, Catalog, CatalogCache, catalog_entry, model_id},
    platform::{SandboxHome, SandboxMode},
    quota::{Quota, Reading, Window, cache_dir},
    roles::Resolved,
    room::Room,
};

/// The executable the Devin CLI installs.
pub const CLI: &str = "devin";
const MODELS_FILE: &str = "devin-models.json";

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
                // `check_sandbox` (run by `role_command` below) fails the call unless the
                // sandbox is enforced, so `dangerous` never runs outside it.
                let cmd = headless_cmd(config, room, session.resume.as_deref(), prompt, &export);
                let cmd = adapter::role_command(cmd, self.name(), config, room, role, || {
                    state_dirs(&config.home)
                })?;
                let mut watch = RefusalWatch::default();
                let output = spawn_checked_stderr(
                    cmd,
                    config.process_limits().for_cli(),
                    |line| {
                        if let Ok(event) = serde_json::from_slice::<Value>(line) {
                            session.observe(&event, "session_id");
                        }
                        Ok(())
                    },
                    |bytes| watch.feed(bytes),
                );
                let export = read_export(&export);
                record_export(export.as_ref(), session);
                finish_call(
                    &watch.explain_stall(output, PERMISSION_MODE)?,
                    export.as_ref(),
                )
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

fn record_export(export: Option<&Value>, session: &mut SessionRun) {
    if let Some(export) = export {
        session.observe(export, "session_id");
        session.measured = export_usage(export).map(|usage| MeasuredUsage {
            usage,
            metrics: Default::default(),
            totals: None,
        });
    }
}

fn finish_call(output: &crate::adapter::Output, export: Option<&Value>) -> Result<Turn> {
    let parsed = parse(&output.stdout, export);
    // A read-only run can print progress, write an export and exit zero, then end with the
    // CLI's quota error line; that error still makes the call a limit hit, not a done job.
    if quota_error(&output.stdout, &output.stderr) {
        return Err(QuotaRefused.into());
    }
    if parsed.is_err() && quota_refusal(&output.stdout, &output.stderr) {
        return Err(QuotaRefused.into());
    }
    output.ensure_success("devin")?;
    parsed
}

fn ensure_role(role: &Resolved) -> Result<()> {
    ensure!(
        role.capabilities.unrestricted_shell(),
        "{}",
        crate::contract::shell_refusal("devin", &role.name)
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

/// `dangerous` never asks, so it runs only inside the enforced sandbox ([`check_sandbox`]).
const PERMISSION_MODE: &str = "dangerous";

/// Devin cannot turn its shell off and runs with every tool approved, so the sandbox is the only
/// limit: it runs only with the sandbox enforced and the sandbox home hiding secrets.
pub(crate) fn check_sandbox(sandbox: SandboxMode, home: SandboxHome) -> Result<()> {
    ensure!(
        sandbox == SandboxMode::Required
            && matches!(home, SandboxHome::HideSecrets | SandboxHome::Private),
        "devin runs with every tool approved, so it needs the sandbox on and the sandbox home set \
         to hide-secrets or private"
    );
    Ok(())
}

const REFUSAL: &str = "rejected a tool call that requires confirmation";
const REFUSAL_LIMIT: usize = 3;
const REFUSAL_ERROR: &str = "Devin requires tool approval in non-interactive mode.";

/// Line-buffered view of devin's stderr that fails the call after [`REFUSAL_LIMIT`] confirmation
/// refusals in a row (any other non-blank line resets the count).
#[derive(Default)]
struct RefusalWatch {
    partial: Vec<u8>,
    refusals: usize,
    seen: bool,
}

impl RefusalWatch {
    fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        self.partial.extend_from_slice(bytes);
        while let Some(end) = self.partial.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=end).collect();
            self.line(&line)?;
        }
        // A newline-less flood must not grow without bound.
        if self.partial.len() > 64 * 1024 {
            self.partial.clear();
        }
        Ok(())
    }

    /// An idle timeout after at least one refusal is the CLI waiting on an approval nobody can
    /// give, so it reports that instead of the generic stall.
    fn explain_stall<T>(&self, result: Result<T>, mode: &str) -> Result<T> {
        result.map_err(|error| {
            if self.seen
                && matches!(
                    error.downcast_ref::<adapter::CallTimeout>(),
                    Some(adapter::CallTimeout::Idle(_))
                )
            {
                anyhow::anyhow!("{REFUSAL_ERROR} Permission mode used: {mode}.")
            } else {
                error
            }
        })
    }

    fn line(&mut self, line: &[u8]) -> Result<()> {
        let text = String::from_utf8_lossy(line).to_lowercase();
        if text.contains(REFUSAL) {
            self.seen = true;
            self.refusals += 1;
            ensure!(self.refusals < REFUSAL_LIMIT, "{REFUSAL_ERROR}");
        } else if !text.trim().is_empty() {
            self.refusals = 0;
        }
        Ok(())
    }
}

fn headless_cmd(
    config: &Config,
    room: &Room,
    session: Option<&str>,
    prompt: &str,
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
    cmd.args([
        "--respect-workspace-trust",
        "false",
        "--permission-mode",
        PERMISSION_MODE,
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
/// created when missing) and, when they exist, `~/.config/devin` and the same two under XDG
/// folders the user moved.
pub(crate) fn state_dirs(home: &Path) -> Result<Vec<PathBuf>> {
    let home = roomia_platform::fs::canonicalize(home).context("could not resolve Devin home")?;
    let mut dirs = Vec::new();
    for (relative, create) in [(".local/share/devin", true), (".config/devin", false)] {
        let path = home.join(relative);
        // `~/.config/devin` holds only configuration: linked, the sandbox keeps it read-only.
        if !create && let Some(real) = crate::platform::linked_config_folder(&path)? {
            dirs.push(real);
            continue;
        }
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
        let resolved = roomia_platform::fs::canonicalize(&path)?;
        ensure!(resolved == path, "Devin sandbox path changed");
        dirs.push(resolved);
    }
    let moved = [("XDG_DATA_HOME", "devin"), ("XDG_CONFIG_HOME", "devin")];
    for dir in crate::platform::moved_state(&home, &moved)? {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    // Devin loads plugins from `cli/plugins_cache` outside the sandbox too, so the folder must
    // exist for the sandbox to bind it read-only (see `STATE_CODE`).
    let mut data = crate::platform::moved_state(&home, &[("XDG_DATA_HOME", "devin")])?;
    data.push(home.join(".local/share/devin"));
    for dir in data {
        crate::platform::make_missing(&dir, &["cli"])?;
        let cli = dir.join("cli");
        ensure!(
            fs::symlink_metadata(&cli)?.is_dir(),
            "Devin sandbox path must be a directory: {}",
            cli.display()
        );
        crate::platform::make_missing(&cli, &["plugins_cache"])?;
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

/// Phrases the CLI and its API print for a quota refusal. `-32011` is the JSON-RPC code and
/// `usage quota has been exhausted` the wording seen live.
const QUOTA_PHRASES: [&str; 8] = [
    "quota exhausted",
    "usage limit",
    "usage paused",
    "rate limit",
    "resource_exhausted",
    "too many requests",
    "usage quota has been exhausted",
    "-32011",
];

fn has_quota_phrase(text: &str) -> bool {
    let text = text.to_lowercase();
    QUOTA_PHRASES.iter().any(|phrase| text.contains(phrase))
}

/// The CLI's own quota/usage-limit refusal, matched on a failed call's combined output.
fn quota_refusal(stdout: &[u8], stderr: &[u8]) -> bool {
    has_quota_phrase(&format!(
        "{}\n{}",
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    ))
}

/// The CLI's quota error line, such as
/// `Error: Agent error: Your daily usage quota has been exhausted.`. A read-only run may print
/// progress and a reply and still write an export, so the reply parses even though the call
/// stopped at the limit; this line makes it a limit hit whether the CLI exited zero or not.
/// Only a line carrying the CLI's `Error:` marker counts, so a normal reply that merely
/// mentions quotas stays a reply.
fn quota_error(stdout: &[u8], stderr: &[u8]) -> bool {
    [stdout, stderr].into_iter().any(|bytes| {
        String::from_utf8_lossy(bytes).lines().any(|line| {
            line.trim_start().to_lowercase().starts_with("error:") && has_quota_phrase(line)
        })
    })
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

/// The full model ids, including aliases and member UIDs, used for call validation.
pub fn models(home: &Path) -> Option<Vec<String>> {
    let cache = list_cache(home, true);
    (!cache.models.is_empty()).then_some(cache.models)
}

pub(crate) fn picker_catalog(home: &Path, refresh: bool) -> Option<Catalog> {
    let cache = list_cache(home, refresh);
    catalog_from_ids(cache.current()?)
}

fn list_cache(home: &Path, refresh: bool) -> CatalogCache<Vec<String>> {
    let path = cache_dir(home).join(MODELS_FILE);
    if refresh {
        models::update_cache(&path, |cache: &mut CatalogCache<Vec<String>>| {
            cache.refresh(Utc::now(), || {
                let mut cmd = models::catalog_command(CLI, &Config::default());
                cmd.arg("models");
                models::capture_catalog(cmd, parse_models, CATALOG_TIMEOUT)
            })
        })
    } else {
        models::read_cache(&path)
    }
}

fn catalog_from_ids(ids: &[String]) -> Option<Catalog> {
    let mut entries = Vec::new();
    for id in ids {
        let variant = ["-lightning", "-priority", ""]
            .into_iter()
            .find_map(|speed| {
                let (base, effort) = id.strip_suffix(speed)?.rsplit_once('-')?;
                (base.starts_with("swe-")
                    && crate::adapter::Effort::ALL
                        .iter()
                        .any(|known| known.name() == effort))
                .then(|| (format!("{base}{speed}"), effort))
            });
        if let Some((base, effort)) = variant {
            let entry = catalog_entry(&mut entries, &base);
            entry.efforts.push(effort.to_owned());
            entry.variants.push((effort.to_owned(), id.clone()));
        } else {
            catalog_entry(&mut entries, id);
        }
    }
    // A family without an unqualified callable id needs an effort, even on its first selection.
    for entry in &mut entries {
        if !ids.contains(&entry.id)
            && let Some((_, id)) = entry.variants.first()
        {
            entry.id.clone_from(id);
            entry.requires_variant = true;
        }
    }
    Catalog::from_entries(entries)
}

/// Ids from `devin models`: family headers `Name (slug)`, indented member lines whose first
/// token is the model UID, and `aliases: a, b` lines. Headers, prices and the footer are skipped.
fn parse_models(text: &str) -> Option<Vec<String>> {
    let mut models = Vec::new();
    let mut push = |id: &str| {
        let id = id.trim();
        if model_id(id) && !models.iter().any(|known| known == id) {
            models.push(id.to_owned());
        }
    };
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let bare_ids = lines.clone().all(model_id) && lines.clone().any(|id| id.starts_with("swe-"));
    let mut in_family = false;
    let mut has_header = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Available models") {
            has_header = true;
            in_family = false;
        } else if let Some(aliases) = trimmed.strip_prefix("aliases:").filter(|_| in_family) {
            for alias in aliases.split(',') {
                push(alias);
            }
        } else if has_header
            && trimmed.ends_with(')')
            && let Some((name, slug)) = trimmed.rsplit_once('(')
            && !name.trim().is_empty()
            && model_id(slug.trim_end_matches(')'))
        {
            push(slug.trim_end_matches(')'));
            in_family = true;
        } else if (bare_ids || (in_family && line.starts_with(char::is_whitespace)))
            && let Some(id) = trimmed.split_whitespace().next()
        {
            push(id);
        }
    }
    (!models.is_empty()).then_some(models)
}

/// The last definitive login state if the shared cache is still fresh.
pub fn logged_in_cached(home: &Path) -> Option<bool> {
    crate::instances::cached_default_login(home, crate::instances::Agent::Devin)
}

/// Session support of `roomia lead devin` (`leaders::support`). `--resume ID` resumes a named
/// session (as headless calls already pass); Devin has no option to pick a new session's id and
/// no fork option. Whether bare `--resume` opens an interactive picker was not confirmed against
/// the local CLI here, so `resume_picker` stays false.
pub const LEAD_SESSIONS: crate::leaders::SessionSupport = crate::leaders::SessionSupport {
    sets_session_id: false,
    resume_by_id: true,
    resume_picker: false,
    fork_by_id: false,
    fork_picker: false,
    checked: "docs.devin.ai and adapters/devin.rs (local devin --help blocked by sandbox)",
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roles::{Assignment, Policy};

    /// A devin role as a call gets it, with the senior role switched on whatever the
    /// platform's default.
    fn role(room: &Room, name: Option<&str>) -> Result<Resolved> {
        let mut policy = Policy::load(room)?;
        policy.senior = true;
        // No agent is senior by default: routing.toml raises the ceiling.
        policy.trusted = true;
        let senior = Assignment::take(&mut toml::from_str("role = 'senior'")?)?;
        policy.resolve(room, "devin", "devin", &senior, name, false)
    }

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn calls_pass_dangerous_mode_and_the_trust_flag() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let home = dir.path().join("home");
        let config = Config {
            model: Some("swe-2-flash-high".into()),
            args: vec!["--fixture".into()],
            ..Config::default()
        };
        let export = export_path(&home);
        let cmd = headless_cmd(&config, &room, Some("chat-1"), "prompt", &export);
        assert_eq!(
            args(&cmd),
            [
                "-p",
                "prompt",
                "--respect-workspace-trust",
                "false",
                "--permission-mode",
                "dangerous",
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
        let dashed = args(&headless_cmd(
            &Config::default(),
            &room,
            None,
            "-look",
            &export,
        ));
        assert_eq!(dashed[1], " -look");
        Ok(())
    }

    #[test]
    fn check_sandbox_needs_the_enforced_sandbox_and_a_private_home() {
        for home in [SandboxHome::HideSecrets, SandboxHome::Private] {
            assert!(check_sandbox(SandboxMode::Required, home).is_ok());
        }
        for sandbox in [SandboxMode::Off, SandboxMode::BestEffort] {
            let error = check_sandbox(sandbox, SandboxHome::HideSecrets)
                .unwrap_err()
                .to_string();
            assert!(error.contains("every tool approved"), "{error}");
        }
        assert!(check_sandbox(SandboxMode::Required, SandboxHome::Real).is_err());
    }

    #[test]
    fn a_stall_after_one_refusal_reports_the_approval_message() {
        let mut watch = RefusalWatch::default();
        let line = "rejected a tool call that requires confirmation\n";
        assert!(watch.feed(line.as_bytes()).is_ok());
        let idle = || -> Result<()> {
            Err(adapter::CallTimeout::Idle(std::time::Duration::from_secs(60)).into())
        };
        let error = watch.explain_stall(idle(), "normal").unwrap_err();
        assert_eq!(
            error.to_string(),
            "Devin requires tool approval in non-interactive mode. Permission mode used: normal."
        );
        let quiet = RefusalWatch::default().explain_stall(idle(), "normal");
        assert!(quiet.unwrap_err().is::<adapter::CallTimeout>());
    }

    #[test]
    fn three_confirmation_refusals_in_a_row_fail_the_call() {
        let line = "ERROR rejected a tool call that requires confirmation. Running in non-interactive mode\n";
        let mut watch = RefusalWatch::default();
        assert!(watch.feed(line.as_bytes()).is_ok());
        assert!(watch.feed(line.as_bytes()).is_ok());
        let error = watch.feed(line.as_bytes()).unwrap_err().to_string();
        assert_eq!(
            error,
            "Devin requires tool approval in non-interactive mode."
        );
    }

    #[test]
    fn refusal_lines_split_across_chunks_are_buffered_and_other_lines_reset() {
        let line = "rejected a tool call that requires confirmation\n";
        let mut watch = RefusalWatch::default();
        for _ in 0..2 {
            let (a, b) = line.split_at(20);
            assert!(watch.feed(a.as_bytes()).is_ok());
            assert!(watch.feed(b.as_bytes()).is_ok());
        }
        // An unrelated line and blank lines: the unrelated one resets the count.
        assert!(watch.feed(b"\nworking on it\n").is_ok());
        assert!(watch.feed(line.as_bytes()).is_ok());
        assert!(watch.feed(line.as_bytes()).is_ok());
        assert!(watch.feed(line.as_bytes()).is_err());
        // An unfinished line never counts.
        let mut partial = RefusalWatch::default();
        for _ in 0..5 {
            assert!(partial.feed(line.trim_end().as_bytes()).is_ok());
        }
    }

    #[test]
    fn roles_without_a_free_shell_are_refused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        assert!(ensure_role(&role(&room, Some("senior"))?).is_ok());
        assert_eq!(role(&room, None)?.name, "senior");
        for name in ["intern", "junior"] {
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
    fn a_refused_role_points_at_a_read_only_senior_call_that_runs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let error = ensure_role(&role(&room, Some("intern"))?)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("call it as senior with read_only: true"),
            "{error}"
        );
        let mut senior = role(&room, Some("senior"))?;
        senior.capabilities.restrict_to_read_only();
        assert!(ensure_role(&senior).is_ok());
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
    fn quota_error_matches_the_live_error_line_but_not_a_reply_that_names_quotas() {
        assert!(quota_error(
            b"ran the tests\nAll good.\nError: Agent error: Your daily usage quota has been exhausted.",
            b""
        ));
        assert!(quota_error(
            b"",
            b"Error: Agent error: Your daily usage quota has been exhausted.\n"
        ));
        // A progress line or a reply that only talks about quotas is not the CLI's error line.
        assert!(!quota_error(b"Daily usage quota: 40% used.\n", b""));
        assert!(!quota_error(b"Quota exhausted after 12 requests.\n", b""));
        assert!(!quota_error(b"Usage limit: 100 requests a day.\n", b""));
        assert!(!quota_error(b"", b"Error: not logged in\n"));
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
            parse_models(text).unwrap(),
            ["adaptive", "swe-2", "swe", "swe-2-high", "swe-2-medium"]
        );
    }

    #[test]
    fn model_list_groups_swe_efforts_and_speed_variants() {
        let ids = parse_models("Available models (1 family)\n\nSWE-2.1 (swe-2-1)\n  swe-2-1-low    SWE-2.1 Low\n  swe-2-1-medium\n  swe-2-1\n  swe-2-1-high\n  swe-2-1-xhigh\n  swe-2-1-max\n  swe-2-1-lightning\n  swe-2-1-low-lightning\n  swe-2-1-high-lightning\n  swe-2-1-priority\n  swe-2-1-max-priority\n").unwrap();
        let catalog = catalog_from_ids(&ids).unwrap();
        assert_eq!(
            catalog.efforts_for("devin", "swe-2-1"),
            ["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(
            catalog.efforts_for("devin", "swe-2-1-high-lightning"),
            ["low", "high"]
        );
        assert_eq!(catalog.efforts_for("devin", "swe-2-1-priority"), ["max"]);
        let models = catalog.choices("devin", "Pro");
        assert_eq!(models[0].variants[0], ("low".into(), "swe-2-1-low".into()));
        assert_eq!(models.len(), 3);
        assert!(parse_models("Error (Unauthorized)").is_none());
        assert_eq!(
            parse_models("adaptive\nswe-2-1-high\n").unwrap(),
            ["adaptive", "swe-2-1-high"]
        );
    }

    #[test]
    fn state_dirs_create_the_devin_data_dir_and_keep_an_existing_config() -> Result<()> {
        let home = tempfile::tempdir()?;
        let dirs = state_dirs(home.path())?;
        let base = roomia_platform::fs::canonicalize(home.path())?;
        assert_eq!(dirs, [base.join(".local/share/devin")]);
        assert!(dirs[0].join("cli/plugins_cache").is_dir());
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
        record_export(Some(&export), &mut session);
        assert!(finish_call(&output, Some(&export)).is_err());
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

    #[cfg(unix)]
    #[test]
    fn a_quota_error_after_a_reply_is_a_limit_hit_with_or_without_a_zero_exit() {
        use std::os::unix::process::ExitStatusExt;

        let export = serde_json::json!({
            "session_id": "chat-quota",
            "final_metrics": {
                "total_prompt_tokens": 100,
                "total_completion_tokens": 12,
                "total_cached_tokens": 0
            }
        });
        // The read-only run printed progress and a reply, wrote an export and exited zero,
        // then ended with the CLI's quota error line: it must be a limit hit, not a done job.
        let output = crate::adapter::Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: b"Read src/lib.rs\nWrote a note\nError: Agent error: Your daily usage quota has been exhausted.\n"
                .to_vec(),
            stderr: Vec::new(),
        };
        let mut session = SessionRun::default();
        record_export(Some(&export), &mut session);
        assert_eq!(session.observed.as_deref(), Some("chat-quota"));
        let error = finish_call(&output, Some(&export)).unwrap_err();
        assert!(error.is::<QuotaRefused>(), "{error:#}");
        assert!(
            session.measured.is_some(),
            "the export usage must still be recorded"
        );

        // The same error on stderr with a failed exit is a limit hit too.
        let failed = crate::adapter::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: b"progress\n".to_vec(),
            stderr: b"Error: Agent error: Your daily usage quota has been exhausted.\n".to_vec(),
        };
        assert!(
            finish_call(&failed, Some(&export))
                .unwrap_err()
                .is::<QuotaRefused>()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_reply_that_only_mentions_quotas_is_not_a_limit_hit() {
        use std::os::unix::process::ExitStatusExt;

        let export = serde_json::json!({
            "session_id": "chat-plain",
            "final_metrics": {
                "total_prompt_tokens": 20,
                "total_completion_tokens": 8,
                "total_cached_tokens": 0
            }
        });
        let reply = "Daily usage quota: 40% used. The free usage limit resets at noon.";
        let output = crate::adapter::Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: reply.as_bytes().to_vec(),
            stderr: b"Quota read a moment ago.\n".to_vec(),
        };
        let turn = finish_call(&output, Some(&export)).unwrap();
        assert_eq!(turn.text, reply);
    }
}

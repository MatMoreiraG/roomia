use std::{
    fs::File,
    io::{BufRead, BufReader, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    adapter::{
        self, Adapter, CallMetrics, Config, MeasuredUsage, SessionRun, Turn, Usage, command,
        json_lines, tokens, turn,
    },
    quota::{Quota, cache_codex_rates, codex_sessions, read_codex_account, rollouts},
    room::Room,
};

#[derive(Default)]
pub struct Codex(pub Config);

#[derive(Deserialize)]
pub struct Model {
    pub slug: String,
    #[serde(default)]
    pub supported_reasoning_levels: Vec<ReasoningLevel>,
}

#[derive(Deserialize)]
pub struct ReasoningLevel {
    pub effort: String,
}

/// Codex refreshes this account-local list. An absent or unreadable cache gives no restriction.
pub fn model_catalog(dir: &Path) -> Option<Vec<Model>> {
    #[derive(Deserialize)]
    struct Catalog {
        models: Vec<Model>,
    }
    let file = File::open(dir.join("models_cache.json")).ok()?;
    let mut models = serde_json::from_reader::<_, Catalog>(BufReader::new(file))
        .ok()?
        .models;
    models.retain(|model| !model.slug.is_empty());
    models.sort_by(|a, b| a.slug.cmp(&b.slug));
    models.dedup_by(|a, b| a.slug == b.slug);
    (!models.is_empty()).then_some(models)
}

/// Only picker metadata is retained from `codex debug models`.
pub(crate) fn parse_debug_models(text: &str) -> Option<crate::models::Catalog> {
    use crate::models::{Catalog, CatalogModel, model_id};

    #[derive(Deserialize)]
    struct DebugCatalog {
        models: Vec<Entry>,
    }

    #[derive(Deserialize)]
    struct Entry {
        slug: String,
        visibility: Option<String>,
        supported_reasoning_levels: Vec<ReasoningLevel>,
    }

    let catalog: DebugCatalog = serde_json::from_str(text).ok()?;
    let mut entries: Vec<CatalogModel> = Vec::new();
    for model in catalog.models {
        if !model_id(&model.slug)
            || model
                .supported_reasoning_levels
                .iter()
                .any(|level| !model_id(&level.effort))
        {
            return None;
        }
        if !entries.iter().any(|entry| entry.id == model.slug) {
            entries.push(CatalogModel {
                id: model.slug,
                hidden: model
                    .visibility
                    .as_deref()
                    .is_some_and(|visibility| visibility != "list"),
                efforts: model
                    .supported_reasoning_levels
                    .into_iter()
                    .map(|level| level.effort)
                    .collect(),
                ..CatalogModel::default()
            });
        }
    }
    Catalog::from_entries(entries)
}

impl Codex {
    /// Whether the headless command explicitly disables the Codex shell tool.
    pub fn shell_enforced_off(capabilities: &crate::roles::Capabilities) -> bool {
        !capabilities.unrestricted_shell()
    }

    pub(crate) fn private_review(role: &crate::roles::Resolved) -> bool {
        cfg!(target_os = "linux")
            && role.senior_enabled
            && role.capabilities.scope() == crate::roles::EditScope::ReadOnly
            && role.capabilities.can.is_empty()
    }

    /// `allow_connected_apps` in the agent's routing.toml entry; an untrusted room cannot
    /// grant it.
    fn connected_apps_allowed(&self, room: &Room) -> bool {
        crate::trust::is_trusted(room).unwrap_or(false)
            && crate::route::Settings::load(room.path())
                .is_ok_and(|settings| settings.allow_connected_apps(self.0.agent("codex")))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn account(config: &Config) -> PathBuf {
        config
            .worker_login()
            .or(config.config_dir.as_deref())
            .map(Path::to_owned)
            .or_else(|| crate::quota::primary_override("codex"))
            .unwrap_or_else(|| config.home.join(".codex"))
    }

    fn sessions(config: &Config) -> PathBuf {
        config
            .worker_login()
            .or(config.config_dir.as_deref())
            .map_or_else(|| codex_sessions(&config.home), |dir| dir.join("sessions"))
    }

    fn exec_args(&self, cmd: &mut Command) {
        cmd.args(["--skip-git-repo-check", "--json"]);
        cmd.args(self.0.worker_args());
        for arg in &self.0.args {
            if arg == "--search" {
                cmd.args(["-c", "web_search=\"live\""]);
            } else {
                cmd.arg(arg);
            }
        }
        self.0.model_arg(cmd, "-m");
        if let Some(effort) = self.0.effort {
            cmd.args([
                "-c",
                &format!("model_reasoning_effort=\"{}\"", effort.name()),
            ]);
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn clean_cmd(&self, workspace: &Path, prompt: &str) -> Command {
        let mut cmd = command(self.name(), workspace);
        // The outer sandbox owns the writable roots. Nested workspace-write would
        // create protected mount points in the delivery.
        cmd.args(["exec", "--sandbox", "danger-full-access", "--cd"])
            .arg(workspace);
        self.exec_args(&mut cmd);
        cmd.args([
            "--ephemeral",
            "--ignore-user-config",
            "--no-read-memories",
            "--no-subagents",
            "-c",
            "features.multi_agent_v2=false",
            "-c",
            "features.multi_agent=false",
            "-c",
            "features.apps=false",
            "-c",
            "features.browser_use_external=false",
            "-c",
            "features.plugins=false",
            "-c",
            "features.remote_plugin=false",
            "-c",
            "features.hooks=false",
            "-c",
            "features.external_agent_memory_import=false",
            "-c",
            "features.skip_host_skill_discovery=true",
            "-c",
            "project_doc_max_bytes=0",
            "--",
            prompt,
        ]);
        cmd
    }

    pub(crate) fn headless_cmd(
        &self,
        room: &Room,
        session: &SessionRun,
        prompt: &str,
        role: Option<&crate::roles::Resolved>,
    ) -> Command {
        use crate::roles::{Action, EditScope};

        let mut cmd = command(self.name(), &room.workspace());
        let sandbox = if role.is_some_and(|role| {
            role.capabilities.scope() == EditScope::ReadOnly
                && !role.capabilities.can.contains(&Action::Commit)
        }) {
            "read-only"
        } else {
            "workspace-write"
        };
        cmd.args(["exec", "--sandbox", sandbox]);
        cmd.arg("--cd").arg(room.workspace());
        // Codex's own bubblewrap creates protected mount points (`.git`, `.aws`...) in every
        // writable root. A room the role sandbox mounts read-only, as in an isolated checkout,
        // makes that fail and no shell command starts (#79). Codex can still read it.
        if let Some(dir) = room.notes_dir()
            && role.is_none_or(crate::roles::Resolved::room_writable)
        {
            cmd.arg("--add-dir").arg(dir);
        }
        adapter::add_draft_dir(&mut cmd, room, role);
        self.exec_args(&mut cmd);
        if let Some(limit) = session.compact {
            cmd.args(["-c", &format!("model_auto_compact_token_limit={limit}")]);
        }
        if let Some(role) = role {
            // Private scratch changes the mounts, never the role's tools.
            if Self::shell_enforced_off(&role.capabilities) {
                cmd.args(["-c", "features.shell_tool=false"]);
            } else if Self::private_review(role) || (self.0.meeting_guest && self.0.read_only) {
                cmd.args(["-c", "features.shell_tool=true"]);
            }
            if !role.capabilities.delegate {
                cmd.args([
                    "-c",
                    "features.multi_agent=false",
                    "-c",
                    "features.multi_agent_v2=false",
                ]);
            }
        }
        // A read-only call must not reach the account's connected apps or account-level MCP
        // tools: they can send room content to outside services. `allow_connected_apps` in
        // the agent's routing.toml entry lifts this in a trusted room.
        let read_only = self.0.read_only
            || role.is_some_and(|role| {
                role.capabilities.scope() == EditScope::ReadOnly
                    && !role.capabilities.can.contains(&Action::Commit)
            });
        if read_only && !self.connected_apps_allowed(room) {
            cmd.args([
                "-c",
                "features.apps=false",
                "-c",
                "features.browser_use_external=false",
            ]);
        }
        if let Some(id) = &session.resume {
            cmd.args(["resume", id]);
        }
        cmd.args(["--", prompt]);
        cmd
    }
}

impl Adapter for Codex {
    fn name(&self) -> &str {
        "codex"
    }

    fn call(&self, room: &Room, prompt: &str) -> Result<Turn> {
        adapter::call(
            self.name(),
            room,
            &self.0,
            prompt,
            |room, config, role, session, prompt| {
                let sessions = Self::sessions(config);
                let before = session.resume.as_deref().and_then(|id| {
                    let path = rollout(&sessions, id)?;
                    let offset = path.metadata().ok()?.len();
                    Some((path, offset))
                });
                let cmd = Self(config.clone()).headless_cmd(room, session, prompt, Some(role));
                let cmd = adapter::role_command(cmd, self.name(), config, room, role, || {
                    crate::platform::native_state(self.name(), &config.home)
                })?;
                let mut requests = Requests::default();
                #[cfg(target_os = "linux")]
                let mut review = Self::private_review(role)
                    .then(|| {
                        review::Supervisor::new(config, session.resume.as_deref(), before.as_ref())
                    })
                    .transpose()?;
                let pid = std::cell::Cell::new(0);
                let limits = config.process_limits().for_cli();
                // Raw tool output and CLI diagnostics can contain private account data.
                let limits = if Self::private_review(role) {
                    limits.silent()
                } else {
                    limits
                };
                let output = adapter::spawn_checked_observed(
                    cmd,
                    limits,
                    |child| pid.set(child),
                    |line| {
                        #[cfg(target_os = "linux")]
                        if let Some(review) = &mut review
                            && review.start(pid.get(), line)?
                        {
                            return Ok(());
                        }
                        if let Ok(event) = serde_json::from_slice(line) {
                            session.observe(&event, "thread_id");
                            requests.observe(&event);
                            if let Some(measured) = requests.measurement() {
                                role.check_usage(measured.usage)?;
                            }
                        }
                        Ok(())
                    },
                    || Ok(()),
                );
                #[cfg(target_os = "linux")]
                if let Some(review) = review
                    && let Some(id) = session.observed.as_deref().or(session.resume.as_deref())
                    && let Err(error) = review.finish(id)
                {
                    session.bookkeeping_error =
                        Some(error.context("saving read-only Codex session"));
                }
                let parsed = output.and_then(|output| {
                    // Debug builds only: lets a test see why its fake CLI or the sandbox failed.
                    let show_stderr = cfg!(debug_assertions)
                        && std::env::var_os("ROOMIA_TEST_REVIEW_STDERR").is_some();
                    if Self::private_review(role) && !output.status.success() && !show_stderr {
                        bail!("Codex CLI exited with {}", output.status);
                    }
                    if !output.status.success()
                        && let Some(message) = failure(&output.stdout)
                    {
                        anyhow::bail!("Codex reported a failed turn: {message}");
                    }
                    output.ensure_success("Codex")?;
                    parse(&output.stdout)
                });
                let streamed = parsed
                    .as_ref()
                    .map_or(requests.metrics, |reply| reply.metrics);
                let id = session.observed.as_deref().or(session.resume.as_deref());
                let mut fallback = Requests::default();
                if (parsed.is_err()
                    || streamed.context_start.is_none()
                    || streamed.context_end.is_none()
                    || streamed.steps.is_none())
                    && let Some(path) = id.and_then(|id| rollout(&sessions, id))
                {
                    let offset = before
                        .filter(|(old, _)| old == &path)
                        .map_or(0, |(_, len)| len);
                    fallback = rollout_requests(&path, offset);
                }
                session.measured = fallback.measurement().or_else(|| requests.measurement());
                let mut reply = parsed.map_err(|error| {
                    let used = session.measured.map(|measured| measured.usage);
                    explain_failure(error, fallback.error.take(), used)
                })?;
                let metrics = &mut reply.metrics;
                metrics.context_start = metrics.context_start.or(fallback.metrics.context_start);
                metrics.context_end = metrics.context_end.or(fallback.metrics.context_end);
                metrics.steps = metrics.steps.or(fallback.metrics.steps);
                if reply.session_totals.is_none()
                    && let Some(measured) = session.measured
                {
                    reply.session_totals = measured.totals;
                    reply.usage = measured.usage;
                }
                Ok(reply)
            },
        )
    }

    fn interactive_cmd(&self, room: &Room) -> Option<Command> {
        let id = self.0.interactive_session(room, self.name())?;
        let mut cmd = command(self.name(), &room.workspace());
        cmd.args(&self.0.args).args(["resume", &id]);
        if let Some(dir) = room.notes_dir() {
            cmd.arg("--add-dir").arg(dir);
        }
        Some(cmd)
    }

    fn quota(&self, _room: &Room) -> Quota {
        read_codex_account(&self.0.home, self.0.config_dir.as_deref(), Utc::now())
    }
}

/// Adds what the session file says to a failed run: the provider's error (a safety refusal, for
/// example, which `codex exec` does not print) and the tokens the run used before it stopped.
fn explain_failure(
    error: anyhow::Error,
    provider: Option<String>,
    used: Option<Usage>,
) -> anyhow::Error {
    let tokens = used
        .filter(|used| used.input_tokens.saturating_add(used.output_tokens) > 0)
        .map(|used| {
            format!(
                " after using {} input tokens ({} cached) and {} output tokens",
                used.input_tokens, used.cached_tokens, used.output_tokens
            )
        });
    match (provider, tokens) {
        (Some(message), tokens) => error.context(format!(
            "Codex stopped{}: {message}",
            tokens.unwrap_or_default()
        )),
        (None, Some(tokens)) => error.context(format!("Codex failed{tokens}")),
        (None, None) => error,
    }
}

/// The text of an error in a session record: a string, or an object with a message.
fn error_text(error: &Value) -> Option<String> {
    let text = match error {
        Value::Null => return None,
        Value::String(text) => text.clone(),
        Value::Object(fields) => fields
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| error.to_string(), str::to_owned),
        other => other.to_string(),
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.chars().take(500).collect())
}

/// The error message of a `turn.failed` event, if the run had one.
fn failure(bytes: &[u8]) -> Option<String> {
    json_lines(bytes)
        .find(|event| event["type"] == "turn.failed")
        .and_then(|event| event["error"]["message"].as_str().map(str::to_owned))
}

pub(crate) fn event_text(event: &Value) -> Option<&str> {
    (event["type"] == "item.completed" && event["item"]["type"] == "agent_message")
        .then(|| event["item"]["text"].as_str())
        .flatten()
}

fn parse(bytes: &[u8]) -> Result<Turn> {
    parse_observed(bytes, None)
}

pub(crate) fn parse_observed(
    bytes: &[u8],
    mut details: Option<&mut crate::clean_call::Report>,
) -> Result<Turn> {
    let mut session = None;
    let mut text = None;
    let mut totals = None;
    let mut reported = CallMetrics::default();
    let mut requests = Requests::default();
    let mut shell = Vec::new();
    for event in json_lines(bytes) {
        requests.observe(&event);
        if let Some(report) = &mut details {
            report.usage = totals.unwrap_or(requests.usage);
            // Startup events can name the requested model before a fallback.
            let answer = matches!(
                event["type"].as_str(),
                Some("model.request.completed" | "turn.completed")
            ) || event_text(&event).is_some();
            if answer
                && let Some(model) = event["model"]
                    .as_str()
                    .or_else(|| event["item"]["model"].as_str())
            {
                report.model = Some(model.to_owned());
            }
        }
        match event["type"].as_str() {
            Some("thread.started") => session = event["thread_id"].as_str().map(str::to_owned),
            Some("item.completed") if event["item"]["type"] == "agent_message" => {
                text = event_text(&event).map(str::to_owned);
            }
            // `exec --json` reports each shell command as a `command_execution` item (#247).
            Some("item.completed") if event["item"]["type"] == "command_execution" => {
                shell.extend(event["item"]["command"].as_str().map(str::to_owned));
            }
            Some("turn.completed") => {
                let counts: &Value = &event["usage"];
                totals = counts["input_tokens"].is_u64().then(|| usage(counts));
                if let Some(report) = &mut details {
                    report.usage = totals.unwrap_or(requests.usage);
                    report.completed = true;
                    // A completed turn supersedes transient retry notices.
                    report.provider_error = None;
                }
                let metric = |key: &str| event[key].as_u64().or_else(|| counts[key].as_u64());
                reported = CallMetrics {
                    context_start: metric("context_start"),
                    context_end: metric("context_end"),
                    steps: metric("steps"),
                };
            }
            Some("error") => {
                if let Some(report) = &mut details {
                    report.provider_error = error_text(&event["message"]);
                }
            }
            Some("turn.failed") => {
                if let Some(report) = &mut details {
                    use crate::clean_call::AgentFailure;
                    report.failure = match event["error"]["code"].as_str() {
                        Some(
                            "max_turns"
                            | "budget_exhausted"
                            | "max_tokens"
                            | "context_length_exceeded",
                        ) => Some(AgentFailure::BudgetExhausted),
                        Some("turn_timeout") => Some(AgentFailure::Timeout),
                        Some("invalid_submission" | "agent_aborted") => {
                            Some(AgentFailure::InvalidSubmission)
                        }
                        _ => None,
                    };
                    if report.failure.is_none() {
                        report.provider_error =
                            error_text(&event["error"]).or_else(|| report.provider_error.take());
                    }
                }
                anyhow::bail!("Codex reported a failed turn")
            }
            _ => {}
        }
    }
    let mut reply = turn(
        session.as_deref(),
        text.as_deref(),
        totals.unwrap_or_default(),
    )?;
    reply.session_totals = totals;
    reply.metrics = CallMetrics {
        context_start: reported.context_start.or(requests.metrics.context_start),
        context_end: reported.context_end.or(requests.metrics.context_end),
        steps: reported.steps.or(requests.metrics.steps),
    };
    reply.shell_commands = Some(shell);
    Ok(reply)
}

fn usage(counts: &Value) -> Usage {
    Usage {
        input_tokens: tokens(counts, "input_tokens"),
        cached_tokens: tokens(counts, "cached_input_tokens"),
        output_tokens: tokens(counts, "output_tokens"),
    }
}

/// Retain a handle to the job's tmpfs until after bwrap exits (including timeouts).
/// Only Roomia can open a host file for writing. The CLI never receives that handle.
#[cfg(target_os = "linux")]
mod review {
    use super::*;
    use crate::platform::linux::review_home;
    use roomia_platform::fs::{create_private, open_dir_nofollow, open_nofollow};
    use std::{
        fs::{self, OpenOptions},
        io::{self, Read},
        os::{fd::AsRawFd, unix::fs::MetadataExt},
    };

    const MAX_ROLLOUT: u64 = 64 * 1024 * 1024;

    fn path(dir: &File) -> PathBuf {
        format!("/proc/self/fd/{}", dir.as_raw_fd()).into()
    }

    fn regular(file: &File, max: u64) -> Result<Vec<u8>> {
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.nlink() == 1 && meta.len() <= max,
            "unsafe or oversized Codex file"
        );
        let mut bytes = Vec::new();
        file.take(max + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= max, "oversized Codex file");
        Ok(bytes)
    }

    pub(super) struct Supervisor {
        account: File,
        missing: Option<std::ffi::OsString>,
        resume: Option<(PathBuf, u64)>,
        sessions: Option<File>,
    }

    impl Supervisor {
        pub(super) fn new(
            config: &Config,
            resume: Option<&str>,
            before: Option<&(PathBuf, u64)>,
        ) -> Result<Self> {
            let account = Codex::account(config);
            let resume = resume
                .map(|id| -> Result<_> {
                    let (old, len) = before.context("missing Codex rollout for resume")?;
                    let relative = old.strip_prefix(account.join("sessions"))?;
                    validate_name(relative, id)?;
                    Ok((relative.to_owned(), *len))
                })
                .transpose()?;
            let (account, missing) = match roomia_platform::fs::canonicalize(&account) {
                Ok(dir) => (open_dir_nofollow(&dir)?, None),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    let parent = account.parent().context("missing Codex account parent")?;
                    let name = account.file_name().context("invalid Codex account")?;
                    (
                        open_dir_nofollow(&roomia_platform::fs::canonicalize(parent)?)?,
                        Some(name.to_owned()),
                    )
                }
                Err(e) => return Err(e.into()),
            };
            Ok(Self {
                account,
                missing,
                resume,
                sessions: None,
            })
        }

        pub(super) fn start(&mut self, pid: u32, line: &[u8]) -> Result<bool> {
            if self.sessions.is_some() {
                return Ok(false);
            }
            let home = review_home(pid, line)?;
            self.seed(&path(&home))?;
            Ok(true)
        }

        fn seed(&mut self, home: &Path) -> Result<()> {
            let codex = home.join(".codex");
            let sessions = codex.join("sessions");
            fs::create_dir(&sessions)?;
            // bubblewrap mounts the CLI's login and settings read-only; roomia reads neither.
            if let Some((relative, len)) = &self.resume {
                ensure!(self.missing.is_none(), "missing Codex account for resume");
                let mut dir = open_dir_nofollow(&path(&self.account).join("sessions"))?;
                for part in relative.parent().unwrap() {
                    dir = open_dir_nofollow(&path(&dir).join(part))?;
                }
                let old = path(&dir).join(relative.file_name().unwrap());
                let file = open_nofollow(&old, OpenOptions::new().read(true))?;
                let bytes = regular(&file, MAX_ROLLOUT)?;
                ensure!(
                    bytes.len() as u64 == *len,
                    "Codex session changed before resume"
                );
                let dest = sessions.join(relative);
                fs::create_dir_all(dest.parent().unwrap())?;
                roomia_platform::fs::write_private(&dest, &bytes)?;
            }
            self.sessions = Some(open_dir_nofollow(&sessions)?);
            File::create_new(home.join(".ready"))?;
            Ok(())
        }

        pub(super) fn finish(self, id: &str) -> Result<()> {
            let Some(sessions) = self.sessions else {
                return Ok(());
            };
            let root = path(&sessions);
            let Some(relative) = current_rollout(&root, id)? else {
                // A CLI may fail before creating a rollout. Streamed usage still counts.
                return Ok(());
            };
            validate_name(&relative, id)?;
            let file = open_nofollow(&root.join(&relative), OpenOptions::new().read(true))?;
            let bytes = regular(&file, MAX_ROLLOUT)?;
            let first = bytes.split(|b| *b == b'\n').next().unwrap_or_default();
            let meta: Value =
                serde_json::from_slice(first).context("invalid Codex session metadata")?;
            ensure!(
                meta["type"] == "session_meta" && meta["payload"]["id"] == id,
                "Codex rollout does not match the reported thread"
            );
            if let Some((old, _)) = &self.resume {
                ensure!(old == &relative, "Codex changed session during resume");
            }
            // Walk the validated date components relative to pinned directories.
            // No symlink, even in a parent, may redirect a write.
            let account = match self.missing {
                None => self.account,
                Some(name) => crate::room::open_child_directory(&self.account, &name)?,
            };
            let mut dir = crate::room::open_child_directory(&account, "sessions".as_ref())?;
            for part in relative.parent().unwrap() {
                dir = crate::room::open_child_directory(&dir, part)?;
            }
            let target = path(&dir).join(relative.file_name().unwrap());
            if let Some((_, len)) = self.resume {
                let mut file = open_nofollow(&target, OpenOptions::new().read(true).append(true))?;
                let old = regular(&file, MAX_ROLLOUT)?;
                ensure!(
                    old.len() as u64 == len && bytes.starts_with(&old),
                    "refusing to replace Codex session history"
                );
                file.write_all(&bytes[old.len()..])?;
            } else {
                create_private(OpenOptions::new().write(true).create_new(true))
                    .open(target)?
                    .write_all(&bytes)?;
            }
            Ok(())
        }
    }

    fn validate_name(relative: &Path, id: &str) -> Result<()> {
        let name = relative
            .file_name()
            .and_then(|v| v.to_str())
            .context("invalid Codex rollout name")?;
        let stamp = name
            .strip_prefix("rollout-")
            .and_then(|s| s.strip_suffix(&format!("-{id}.jsonl")))
            .context("unexpected Codex rollout name")?;
        let time = chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H-%M-%S")?;
        ensure!(
            relative.parent() == Some(Path::new(&time.format("%Y/%m/%d").to_string()))
                && !id.is_empty()
                && id.len() <= 128
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "invalid Codex rollout path"
        );
        Ok(())
    }

    /// The scratch tree is untrusted. Bound both traversal depth and total work.
    fn current_rollout(root: &Path, id: &str) -> Result<Option<PathBuf>> {
        let suffix = format!("-{id}.jsonl");
        let mut todo = vec![(root.to_owned(), 0)];
        let mut found = None;
        let mut count = 0;
        while let Some((dir, depth)) = todo.pop() {
            for entry in fs::read_dir(dir)? {
                count += 1;
                ensure!(count <= 256, "too many private Codex session files");
                let entry = entry?;
                let kind = entry.file_type()?;
                if depth < 3 && kind.is_dir() {
                    todo.push((entry.path(), depth + 1));
                } else if depth == 3
                    && kind.is_file()
                    && entry
                        .file_name()
                        .to_str()
                        .is_some_and(|s| s.starts_with("rollout-") && s.ends_with(&suffix))
                {
                    ensure!(found.is_none(), "multiple rollouts for one Codex thread");
                    found = Some(entry.path().strip_prefix(root)?.to_owned());
                }
            }
        }
        Ok(found)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const ROLLOUT: &str = "sessions/2026/12/16/rollout-2026-12-16T12-34-56-review-id.jsonl";
        const META: &[u8] = b"{\"type\":\"session_meta\",\"payload\":{\"id\":\"review-id\"}}\n";
        const EVENT: &[u8] =
            b"{\"type\":\"model.request.completed\",\"usage\":{\"input_tokens\":27}}\n";

        #[test]
        fn only_the_current_rollout_survives_and_resume_accounts_for_new_events() -> Result<()> {
            let fixture = tempfile::tempdir()?;
            let account = fixture.path().join("selected");
            fs::create_dir(&account)?;
            for name in ["auth.json", "config.toml", "history.jsonl"] {
                fs::write(account.join(name), "fixture")?;
            }
            let config = Config {
                config_dir: Some(account.clone()),
                ..Config::default()
            };
            let saved = account.join(ROLLOUT);
            for round in 0..3 {
                let home = tempfile::tempdir()?;
                let codex = home.path().join(".codex");
                fs::create_dir(&codex)?;
                let resume = (round > 0).then_some("review-id");
                let before = resume.map(|_| (saved.clone(), fs::metadata(&saved).unwrap().len()));
                let mut review = Supervisor::new(&config, resume, before.as_ref())?;
                review.seed(home.path())?;
                assert!(!codex.join("auth.json").exists());
                // The settings are mounted read-only by bubblewrap, never copied.
                assert!(!codex.join("config.toml").exists());
                assert!(!codex.join("history.jsonl").exists());
                fs::write(codex.join("unrelated"), "private")?;
                let current = codex.join(ROLLOUT);
                if round == 0 {
                    fs::create_dir_all(current.parent().unwrap())?;
                    fs::write(&current, META)?;
                } else if round == 2 {
                    fs::write(current, META)?;
                    assert!(review.finish("review-id").is_err());
                    assert_eq!(rollout_requests(&saved, 0).usage.input_tokens, 54);
                    break;
                }
                OpenOptions::new()
                    .append(true)
                    .open(current)?
                    .write_all(EVENT)?;
                review.finish("review-id")?;
                assert!(!account.join("unrelated").exists());
                assert!(fs::read(account.join("config.toml"))? == b"fixture");
                assert_eq!(
                    rollout_requests(&saved, before.map_or(0, |(_, len)| len))
                        .usage
                        .input_tokens,
                    27
                );
            }
            Ok(())
        }

        #[test]
        fn account_symlinks_cannot_redirect_rollouts() -> Result<()> {
            use std::os::unix::fs::symlink;
            let account = tempfile::tempdir()?;
            let outside = tempfile::tempdir()?;
            let config = Config {
                config_dir: Some(account.path().into()),
                ..Config::default()
            };
            symlink(outside.path(), account.path().join("sessions"))?;
            let home = tempfile::tempdir()?;
            let codex = home.path().join(".codex");
            fs::create_dir(&codex)?;
            let mut review = Supervisor::new(&config, None, None)?;
            review.seed(home.path())?;
            let current = codex.join(ROLLOUT);
            fs::create_dir_all(current.parent().unwrap())?;
            fs::write(current, META)?;
            assert!(review.finish("review-id").is_err());
            assert_eq!(fs::read_dir(outside.path())?.count(), 0);
            Ok(())
        }
    }
}

fn rollout(root: &Path, id: &str) -> Option<PathBuf> {
    let mut files = Vec::new();
    rollouts(root, &mut files);
    let suffix = format!("-{id}.jsonl");
    files
        .into_iter()
        .filter(|(_, path)| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(&suffix))
        })
        .max()
        .map(|(_, path)| path)
}

/// What a whole rollout used, counted as a job's requests are.
pub(crate) fn rollout_usage(path: &Path) -> Usage {
    rollout_requests(path, 0).usage
}

fn rollout_requests(path: &Path, offset: u64) -> Requests {
    let mut requests = Requests::default();
    if let Ok(mut file) = File::open(path)
        && file.seek(SeekFrom::Start(offset)).is_ok()
    {
        for line in BufReader::new(file).split(b'\n').map_while(Result::ok) {
            if let Ok(event) = serde_json::from_slice(&line) {
                requests.observe(&event);
            }
        }
    }
    requests
}

#[derive(Default)]
struct Requests {
    last_total: Option<Usage>,
    metrics: CallMetrics,
    usage: Usage,
    /// The provider's error from the session file: `task_complete.error`, else an `error` event.
    error: Option<String>,
}

impl Requests {
    fn observe(&mut self, event: &Value) {
        let event = if event["type"] == "event_msg" {
            &event["payload"]
        } else {
            event
        };
        if event["type"] == "model.request.completed" {
            self.metrics
                .request(event["usage"]["input_tokens"].as_u64());
            self.usage.add(usage(&event["usage"]));
        }
        if event["type"] == "task_complete"
            && let Some(error) = error_text(&event["error"])
        {
            self.error = Some(error);
        } else if event["type"] == "error"
            && self.error.is_none()
            && let Some(error) = error_text(&event["message"])
        {
            self.error = Some(error);
        }
        if event["type"] != "token_count" {
            return;
        }
        let info = event.get("info").unwrap_or(event);
        let Some(input) = info["last_token_usage"]["input_tokens"].as_u64() else {
            return;
        };
        let total = &info["total_token_usage"];
        if total["input_tokens"].is_u64() {
            let total = usage(total);
            if self.last_total.replace(total) == Some(total) {
                return;
            }
        }
        self.metrics.request(Some(input));
        self.usage.add(usage(&info["last_token_usage"]));
    }

    fn measurement(&self) -> Option<MeasuredUsage> {
        self.metrics.steps?;
        if self.last_total.is_some_and(|total| {
            self.usage.input_tokens > total.input_tokens
                || self.usage.cached_tokens > total.cached_tokens
                || self.usage.output_tokens > total.output_tokens
        }) {
            return None;
        }
        Some(MeasuredUsage {
            usage: self.usage,
            totals: self.last_total,
            metrics: self.metrics,
        })
    }
}

/// The three lines that make `codex app-server` answer the rate limits without calling a model.
pub(crate) const APP_SERVER_REQUESTS: &str = concat!(
    r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"roomia","title":"roomia","version":"0"}}}"#,
    "\n",
    r#"{"method":"initialized"}"#,
    "\n",
    r#"{"id":2,"method":"account/rateLimits/read"}"#,
    "\n"
);

/// Ask the account's Codex CLI for its rate limits and cache them. No model is called and no
/// stored credential is read here; only the CLI's own app-server answers.
pub fn refresh_quota(config: &Config) -> Result<()> {
    let mut cmd = roomia_platform::cli::command("codex");
    config.env_args(&mut cmd, "codex");
    let _probe = adapter::probe_directory(&mut cmd)?;
    cmd.arg("app-server");
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(crate::adapter::missing_program_error(
                &cmd.get_program().to_string_lossy(),
            ));
        }
        Err(error) => return Err(error).context("could not start codex app-server"),
    };
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let (send, recv) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    let result = stdin
        .write_all(APP_SERVER_REQUESTS.as_bytes())
        .and_then(|()| stdin.flush())
        .context("could not talk to codex app-server")
        .and_then(|()| {
            rate_limits_reply(|| {
                recv.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .ok()
            })
        });
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let rates = result?;
    cache_codex_rates(
        &config.home,
        config.config_dir.as_deref(),
        &rates,
        Utc::now(),
    )
}

/// Read lines until the reply to request 2 and turn it into the session-file shape. Other lines
/// (the initialize reply, notifications) are ignored.
fn rate_limits_reply(mut next_line: impl FnMut() -> Option<String>) -> Result<Value> {
    while let Some(line) = next_line() {
        if let Some(rates) = rate_limits_line(line.as_bytes())? {
            return Ok(rates);
        }
    }
    bail!("codex app-server sent no rate-limit reply within 20 s")
}

pub(crate) fn rate_limits_line(line: &[u8]) -> Result<Option<Value>> {
    let Ok(reply) = serde_json::from_slice::<Value>(line) else {
        return Ok(None);
    };
    if reply["id"] != 2 {
        return Ok(None);
    }
    if let Some(message) = reply["error"]["message"].as_str() {
        bail!("codex app-server: {message}");
    }
    let limits = &reply["result"]["rateLimits"];
    let mut rates = serde_json::Map::new();
    for key in ["primary", "secondary"] {
        let window = &limits[key];
        if let Some(used) = window["usedPercent"].as_f64() {
            rates.insert(
                key.into(),
                json!({"used_percent": used, "resets_at": window["resetsAt"]}),
            );
        }
    }
    ensure!(
        !rates.is_empty(),
        "codex app-server reported no rate-limit windows"
    );
    if let Some(plan) = limits["planType"].as_str() {
        rates.insert("plan_type".into(), plan.into());
    }
    Ok(Some(Value::Object(rates)))
}

/// Session support of `roomia lead codex` (`leaders::support`). Checked against codex-cli
/// 0.167.0's `--help`: `codex resume [SESSION_ID]` and `codex fork [SESSION_ID]`, each showing a
/// picker of this folder's sessions without an id. Codex has no option to set the id at start and
/// roomia has no verified way to read a running session's id, so the app offers the pickers.
pub const LEAD_SESSIONS: crate::leaders::SessionSupport = crate::leaders::SessionSupport {
    sets_session_id: false,
    resume_by_id: true,
    resume_picker: true,
    fork_by_id: true,
    fork_picker: true,
    checked: "codex-cli 0.167.0 --help",
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const REPLY: &str = r#"{"id":2,"result":{"ordinaryUsageAllowed":true,"rateLimits":{"limitId":"codex","primary":{"usedPercent":0,"windowDurationMins":300,"resetsAt":1796359418},"secondary":{"usedPercent":28,"windowDurationMins":10080,"resetsAt":1796890480},"credits":{"hasCredits":false,"unlimited":false,"balance":"0"},"spendControlReached":false,"planType":"plus","rateLimitReachedType":null}}}"#;

    fn lines(lines: &[&str]) -> impl FnMut() -> Option<String> {
        let mut lines = lines
            .iter()
            .map(|line| (*line).to_owned())
            .collect::<Vec<_>>()
            .into_iter();
        move || lines.next()
    }

    #[test]
    fn app_server_reply_becomes_two_windows() -> Result<()> {
        let rates = rate_limits_reply(lines(&[REPLY]))?;
        let now = "2026-12-03T10:00:00Z".parse()?;
        let home = tempfile::tempdir()?;
        let (sessions, cache) = (home.path().join("sessions"), home.path().join("cache"));
        crate::quota::write_codex_cache(&cache, &rates, now)?;
        let quota = crate::quota::read_codex_in(&[sessions], &cache, now);
        assert_eq!(quota.plan.as_deref(), Some("plus"));
        assert_eq!(quota.windows.len(), 2);
        assert_eq!(quota.windows[0].name, "5 h");
        assert_eq!(quota.windows[0].used.to_string(), "0%");
        assert_eq!(
            quota.windows[0].resets_at.map(|t| t.timestamp()),
            Some(1796359418)
        );
        assert_eq!(quota.windows[1].name, "Weekly");
        assert_eq!(quota.windows[1].used.to_string(), "28%");
        assert_eq!(
            quota.windows[1].resets_at.map(|t| t.timestamp()),
            Some(1796890480)
        );
        assert_eq!(quota.windows[1].read_at, Some(now));
        Ok(())
    }

    #[test]
    fn noise_is_ignored_and_a_missing_reply_is_an_error() {
        let noise = [
            r#"{"id":1,"result":{"userAgent":"codex"}}"#,
            "not json",
            r#"{"method":"remoteControl/status/changed","params":{}}"#,
            r#"{"method":"account/updated","params":{}}"#,
        ];
        let mut all = noise.to_vec();
        all.push(REPLY);
        assert!(rate_limits_reply(lines(&all)).is_ok());
        let error = rate_limits_reply(lines(&noise)).unwrap_err();
        assert!(error.to_string().contains("no rate-limit reply"));
        let failed = r#"{"id":2,"error":{"code":-32600,"message":"not logged in"}}"#;
        let error = rate_limits_reply(lines(&[failed])).unwrap_err();
        assert!(error.to_string().contains("not logged in"));
        let empty = r#"{"id":2,"result":{"rateLimits":{"primary":null}}}"#;
        assert!(rate_limits_reply(lines(&[empty])).is_err());
    }

    #[test]
    fn counts_requests_from_events_and_new_rollout_records() -> Result<()> {
        let bytes = br#"{"type":"thread.started","thread_id":"test-thread"}
{"type":"model.request.completed","usage":{"input_tokens":24}}
{"type":"model.request.completed","usage":{"input_tokens":31}}
{"type":"item.completed","item":{"type":"agent_message","text":"Done"}}
{"type":"turn.completed","usage":{"input_tokens":55,"cached_input_tokens":0,"output_tokens":4}}
"#;
        assert_eq!(
            parse(bytes)?.metrics,
            CallMetrics {
                context_start: Some(24),
                context_end: Some(31),
                steps: Some(2)
            }
        );
        let dir = tempfile::tempdir()?;
        let date = dir.path().join("2026/12/01");
        fs::create_dir_all(&date)?;
        let path = date.join("rollout-date-test-thread.jsonl");
        fs::write(&path, br#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":900},"last_token_usage":{"input_tokens":900}}}}
"#)?;
        let offset = path.metadata()?.len();
        fs::OpenOptions::new().append(true).open(&path)?.write_all(br#"{"type":"event_msg","payload":{"type":"task_started"}}
{"type":"event_msg","payload":{"type":"token_count","info":null}}
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000},"last_token_usage":{"input_tokens":100}}}}
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000},"last_token_usage":{"input_tokens":100}}}}
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1130},"last_token_usage":{"input_tokens":130}}}}
{"type":"event_msg","payload":{"type":"task_complete"}}
"#)?;
        assert_eq!(rollout(dir.path(), "test-thread"), Some(path.clone()));
        assert_eq!(
            rollout_requests(&path, offset).metrics,
            CallMetrics {
                context_start: Some(100),
                context_end: Some(130),
                steps: Some(2)
            }
        );
        Ok(())
    }

    #[test]
    fn a_failed_run_reports_the_provider_error_and_tokens_from_the_session_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-date-refused.jsonl");
        fs::write(
            &path,
            br#"{"type":"event_msg","payload":{"type":"task_started"}}
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":916000,"cached_input_tokens":800000,"output_tokens":2000},"last_token_usage":{"input_tokens":916000,"cached_input_tokens":800000,"output_tokens":2000}}}}
{"type":"event_msg","payload":{"type":"error","message":"stream error"}}
{"type":"event_msg","payload":{"type":"task_complete","error":{"message":"This request was flagged for possible cybersecurity risk."}}}
"#,
        )?;
        let requests = rollout_requests(&path, 0);
        let used = requests.measurement().map(|measured| measured.usage);
        let error = explain_failure(
            anyhow::anyhow!("Codex exited with status 1: Reading additional input from stdin..."),
            requests.error,
            used,
        );
        let text = format!("{error:#}");
        assert!(
            text.starts_with(
                "Codex stopped after using 916000 input tokens (800000 cached) and 2000 output \
                 tokens: This request was flagged for possible cybersecurity risk."
            ),
            "{text}"
        );
        assert!(text.contains("Reading additional input"), "{text}");
        // Without a provider error the tokens still show; with neither the error is unchanged.
        let error = explain_failure(anyhow::anyhow!("exit 1"), None, used);
        assert!(format!("{error:#}").starts_with("Codex failed after using 916000"));
        let error = explain_failure(anyhow::anyhow!("exit 1"), None, None);
        assert_eq!(format!("{error:#}"), "exit 1");
        assert_eq!(
            error_text(&serde_json::json!("plain")).as_deref(),
            Some("plain")
        );
        assert_eq!(
            error_text(&serde_json::json!({"code": 1})).as_deref(),
            Some(r#"{"code":1}"#)
        );
        assert_eq!(error_text(&Value::Null), None);
        Ok(())
    }

    #[test]
    fn read_only_never_grants_a_shell() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let mut policy = crate::roles::Policy::load(&room)?;
        policy.senior = true;
        for name in ["intern", "junior", "senior"] {
            let mut role = policy.resolve(
                &room,
                "codex",
                "codex",
                &Default::default(),
                Some(name),
                true,
            )?;
            role.capabilities.restrict_to_read_only();
            let cmd =
                Codex::default().headless_cmd(&room, &SessionRun::default(), "review", Some(&role));
            assert_eq!(
                cmd.get_args().any(|arg| arg == "features.shell_tool=false"),
                name != "senior"
            );
            assert_eq!(
                cmd.get_args().any(|arg| arg == "features.shell_tool=true"),
                name == "senior" && cfg!(target_os = "linux")
            );
        }
        Ok(())
    }

    #[test]
    fn disabling_senior_keeps_read_only_reviews_shell_free() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        fs::write(room.path().join("room.toml"), "[roles]\nsenior = false\n")?;
        let policy = crate::roles::Policy::load(&room)?;
        let settings = crate::route::Settings::default();
        for name in ["intern", "junior"] {
            let mut role = settings.resolve_adapter_role(
                &room,
                &policy,
                "codex",
                "codex",
                Some(name),
                false,
            )?;
            role.capabilities.restrict_to_read_only();
            assert!(!Codex::private_review(&role));
            let cmd =
                Codex::default().headless_cmd(&room, &SessionRun::default(), "review", Some(&role));
            assert!(cmd.get_args().any(|arg| arg == "features.shell_tool=false"));
        }
        Ok(())
    }

    #[test]
    fn read_only_disables_connected_apps_unless_the_agent_allows_them() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let mut policy = crate::roles::Policy::load(&room)?;
        policy.senior = true;
        let mut role = policy.resolve(
            &room,
            "codex",
            "codex",
            &Default::default(),
            Some("intern"),
            true,
        )?;
        role.capabilities.restrict_to_read_only();
        let flags = |room: &Room| {
            let cmd =
                Codex::default().headless_cmd(room, &SessionRun::default(), "review", Some(&role));
            [
                cmd.get_args().any(|arg| arg == "features.apps=false"),
                cmd.get_args()
                    .any(|arg| arg == "features.browser_use_external=false"),
            ]
        };
        assert_eq!(flags(&room), [true, true]);
        // An untrusted room cannot lift the switch.
        fs::write(
            room.path().join("routing.toml"),
            "[codex]\nallow_connected_apps = true\n",
        )?;
        assert_eq!(flags(&room), [true, true]);
        crate::trust::set(&room.workspace(), true)?;
        assert_eq!(flags(&room), [false, false]);
        // A writing call never carries the switch.
        let senior = policy.resolve(
            &room,
            "codex",
            "codex",
            &Default::default(),
            Some("senior"),
            true,
        )?;
        let cmd =
            Codex::default().headless_cmd(&room, &SessionRun::default(), "write", Some(&senior));
        assert!(!cmd.get_args().any(|arg| arg == "features.apps=false"));
        Ok(())
    }

    #[test]
    fn builds_headless_args_with_extra_options_and_effort() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let config = Config {
            args: vec!["--search".into(), "--enable".into(), "fixture".into()],
            model: Some("provider/model".into()),
            effort: Some(crate::adapter::Effort::Xhigh),
            ..Config::default()
        };
        let session = SessionRun {
            resume: Some("session".into()),
            ..SessionRun::default()
        };
        let cmd = Codex(config).headless_cmd(&room, &session, "prompt", None);
        let args: Vec<_> = cmd.get_args().collect();
        let expected = &[
            "-c",
            "web_search=\"live\"",
            "--enable",
            "fixture",
            "-m",
            "provider/model",
            "-c",
            "model_reasoning_effort=\"xhigh\"",
            "resume",
            "session",
            "--",
            "prompt",
        ];
        assert_eq!(&args[args.len() - expected.len()..], expected);
        Ok(())
    }

    #[test]
    fn worker_options_come_before_resume_and_its_sessions_are_read() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let config = Config {
            config_dir: Some("/accounts/two".into()),
            worker: Some(crate::worker_folders::WorkerCall {
                login: Some("/logins/two".into()),
                args: vec!["--ignore-user-config".into()],
                ..Default::default()
            }),
            ..Config::default()
        };
        assert_eq!(Codex::sessions(&config), Path::new("/logins/two/sessions"));
        let session = SessionRun {
            resume: Some("session".into()),
            ..SessionRun::default()
        };
        let cmd = Codex(config).headless_cmd(&room, &session, "prompt", None);
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
        let position = |name| args.iter().position(|arg| *arg == name).unwrap();
        assert!(position("--ignore-user-config") < position("resume"));
        Ok(())
    }

    #[test]
    fn parses_final_message_and_usage() -> Result<()> {
        let reply = parse(
            br#"
{"type":"thread.started","thread_id":"thread-1"}
{"type":"item.completed","item":{"type":"agent_message","text":"Working"}}
{"type":"item.completed","item":{"type":"agent_message","text":"Done"}}
{"type":"turn.completed","usage":{"input_tokens":14,"cached_input_tokens":3,"output_tokens":8}}
"#,
        )?;
        assert_eq!(reply.session_id, "thread-1");
        assert_eq!(reply.text, "Done");
        assert_eq!(
            reply.usage,
            Usage {
                input_tokens: 14,
                cached_tokens: 3,
                output_tokens: 8
            }
        );
        // No command ran: observed and clean, not unobservable.
        assert_eq!(reply.shell_commands, Some(Vec::new()));
        Ok(())
    }

    #[test]
    fn shell_commands_come_from_command_execution_items() -> Result<()> {
        let reply = parse(
            br#"
{"type":"thread.started","thread_id":"thread-1"}
{"type":"item.started","item":{"id":"c1","type":"command_execution","command":"bash -lc 'cargo fmt'","status":"in_progress"}}
{"type":"item.completed","item":{"id":"c1","type":"command_execution","command":"bash -lc 'cargo fmt'","exit_code":0,"status":"completed"}}
{"type":"item.completed","item":{"id":"c2","type":"command_execution","command":"bash -lc 'rm -rf target'","exit_code":0,"status":"completed"}}
{"type":"item.completed","item":{"type":"agent_message","text":"Done"}}
{"type":"turn.completed","usage":{"input_tokens":14,"cached_input_tokens":3,"output_tokens":8}}
"#,
        )?;
        let ran = reply.shell_commands.unwrap();
        assert_eq!(ran, ["bash -lc 'cargo fmt'", "bash -lc 'rm -rf target'"]);
        let found = crate::expected_shell::deviations(&["cargo fmt*".into()], &ran).unwrap();
        assert_eq!(found.commands, ["bash -lc 'rm -rf target'"]);
        Ok(())
    }
}

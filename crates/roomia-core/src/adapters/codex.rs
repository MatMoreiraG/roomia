use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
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
        json_lines, spawn, tokens, turn,
    },
    quota::{Quota, cache_codex_rates, codex_sessions, primary_dir, read_codex_account, rollouts},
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

const CATALOG_DEADLINE: Duration = Duration::from_secs(20);
/// The catalog is about 1 MB, as every entry carries its instructions; a longer one is dropped.
const CATALOG_LIMIT: u64 = 16 << 20;

/// The ids the account's Codex CLI offers in its picker: `codex debug models`, or the account's
/// `models_cache.json` when that command is missing or fails. A catalog, not what the plan
/// includes. No model is called.
pub fn listed_models(config: &Config) -> Option<Vec<String>> {
    let cmd = command("codex", &std::env::temp_dir());
    listed_from(cmd, config, CATALOG_DEADLINE, CATALOG_LIMIT)
}

fn listed_from(
    mut cmd: Command,
    config: &Config,
    deadline: Duration,
    limit: u64,
) -> Option<Vec<String>> {
    config.env_args(&mut cmd, "codex");
    cmd.args(["debug", "models"]);
    debug_models(cmd, deadline, limit).or_else(|| {
        let dir = config.config_dir.clone().or_else(|| primary_dir("codex"))?;
        Some(model_catalog(&dir)?.into_iter().map(|m| m.slug).collect())
    })
}

/// The slugs the command's `{"models": [...]}` marks for listing; nothing else of the output is
/// kept or printed. `None` when it fails, lists nothing, or passes the deadline or the limit.
fn debug_models(mut cmd: Command, deadline: Duration, limit: u64) -> Option<Vec<String>> {
    #[derive(Deserialize)]
    struct Catalog {
        models: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        #[serde(default)]
        slug: String,
        #[serde(default)]
        visibility: String,
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let deadline = Instant::now() + deadline;
    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take().expect("piped stdout");
    let (send, recv) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = stdout.take(limit + 1).read_to_end(&mut bytes);
        let _ = send.send(read.map(|_| bytes));
    });
    let bytes = recv
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
        .and_then(Result::ok)
        .filter(|bytes| bytes.len() as u64 <= limit);
    // With its output read, the process has the rest of the deadline to exit.
    let mut status = None;
    while bytes.is_some() && status.is_none() && Instant::now() < deadline {
        status = child.try_wait().ok().flatten();
        if status.is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    if !status?.success() {
        return None;
    }
    let catalog: Catalog = serde_json::from_slice(&bytes?).ok()?;
    let slugs: Vec<String> = catalog
        .models
        .into_iter()
        .filter(|entry| entry.visibility == "list" && !entry.slug.is_empty())
        .map(|entry| entry.slug)
        .collect();
    (!slugs.is_empty()).then_some(slugs)
}

impl Codex {
    fn sessions(&self) -> PathBuf {
        self.0
            .config_dir
            .as_ref()
            .map_or_else(|| codex_sessions(&self.0.home), |dir| dir.join("sessions"))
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
        cmd.args(["--skip-git-repo-check", "--json"]);
        for arg in &self.0.args {
            if arg == "--search" {
                cmd.args(["-c", "web_search=\"live\""]);
            } else {
                cmd.arg(arg);
            }
        }
        self.0.model_arg(&mut cmd, "-m");
        if let Some(effort) = self.0.effort {
            cmd.args([
                "-c",
                &format!("model_reasoning_effort=\"{}\"", effort.name()),
            ]);
        }
        if let Some(limit) = session.compact {
            cmd.args(["-c", &format!("model_auto_compact_token_limit={limit}")]);
        }
        if let Some(role) = role {
            if role.capabilities.shell != ["*"] {
                cmd.args(["-c", "features.shell_tool=false"]);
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
                let sessions = self.sessions();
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
                let output = spawn(cmd, config.process_limits().for_cli(), |line| {
                    if let Ok(event) = serde_json::from_slice(line) {
                        session.observe(&event, "thread_id");
                        requests.observe(&event);
                        if let Some(measured) = requests.measurement() {
                            role.check_usage(measured.usage)?;
                        }
                    }
                    Ok(())
                });
                let parsed = output.and_then(|output| {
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
        .filter(|used| used.input_tokens + used.output_tokens > 0)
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
    let mut session = None;
    let mut text = None;
    let mut totals = None;
    let mut reported = CallMetrics::default();
    let mut requests = Requests::default();
    for event in json_lines(bytes) {
        requests.observe(&event);
        match event["type"].as_str() {
            Some("thread.started") => session = event["thread_id"].as_str().map(str::to_owned),
            Some("item.completed") if event["item"]["type"] == "agent_message" => {
                text = event_text(&event).map(str::to_owned);
            }
            Some("turn.completed") => {
                let counts: &Value = &event["usage"];
                totals = counts["input_tokens"].is_u64().then(|| usage(counts));
                let metric = |key: &str| event[key].as_u64().or_else(|| counts[key].as_u64());
                reported = CallMetrics {
                    context_start: metric("context_start"),
                    context_end: metric("context_end"),
                    steps: metric("steps"),
                };
            }
            Some("turn.failed") => anyhow::bail!("Codex reported a failed turn"),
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
    Ok(reply)
}

fn usage(counts: &Value) -> Usage {
    Usage {
        input_tokens: tokens(counts, "input_tokens"),
        cached_tokens: tokens(counts, "cached_input_tokens"),
        output_tokens: tokens(counts, "output_tokens"),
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
const APP_SERVER_REQUESTS: &str = concat!(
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
    let mut cmd = command("codex", &std::env::temp_dir());
    config.env_args(&mut cmd, "codex");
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
        let Ok(reply) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if reply["id"] != 2 {
            continue;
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
        return Ok(Value::Object(rates));
    }
    bail!("codex app-server sent no rate-limit reply within 20 s")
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

    /// Runs `script` with sh in place of the codex CLI, for an account whose cache lists
    /// `cached`.
    fn listed(script: &str, deadline: Duration, limit: u64) -> Result<Option<Vec<String>>> {
        let account = tempfile::tempdir()?;
        fs::write(
            account.path().join("models_cache.json"),
            r#"{"models": [{"slug": "cached"}]}"#,
        )?;
        let fake = account.path().join("codex");
        fs::write(&fake, script)?;
        let config = Config {
            config_dir: Some(account.path().to_path_buf()),
            ..Config::default()
        };
        let mut cmd = Command::new("sh");
        cmd.arg(fake);
        Ok(listed_from(cmd, &config, deadline, limit))
    }

    const LONG: Duration = Duration::from_secs(20);

    #[test]
    fn debug_models_lists_only_the_picker_entries_of_the_account() -> Result<()> {
        // The last entry is printed only if the command and CODEX_HOME are the expected ones.
        let script = r#"
[ "$1 $2" = "debug models" ] || exit 2
[ -f "$CODEX_HOME/models_cache.json" ] || exit 3
cat <<END
{"models": [
  {"slug": "gpt-6.2-sol", "display_name": "GPT-6.2-Sol", "visibility": "list", "x": 1},
  {"slug": "gpt-reserve", "display_name": "GPT-Reserve", "visibility": "hide"},
  {"slug": "no-visibility"},
  {"slug": "gpt-6-sol", "visibility": "list"}
]}
END
"#;
        assert_eq!(
            listed(script, LONG, CATALOG_LIMIT)?,
            Some(vec!["gpt-6.2-sol".to_owned(), "gpt-6-sol".to_owned()])
        );
        Ok(())
    }

    #[test]
    fn a_failing_slow_or_huge_debug_models_falls_back_to_the_cache() -> Result<()> {
        let list = r#"echo '{"models": [{"slug": "live", "visibility": "list"}]}'"#;
        let cached = Some(vec!["cached".to_owned()]);
        let short = Duration::from_millis(300);
        let cases = [
            ("exit 2".to_owned(), LONG, CATALOG_LIMIT),
            (format!("{list}\nexit 1"), LONG, CATALOG_LIMIT),
            ("echo not-json".to_owned(), LONG, CATALOG_LIMIT),
            ("exec sleep 30".to_owned(), short, CATALOG_LIMIT),
            (
                format!("{list}\nexec >&-\nexec sleep 30"),
                short,
                CATALOG_LIMIT,
            ),
            (list.to_owned(), LONG, 10),
        ];
        for (script, deadline, limit) in cases {
            let started = Instant::now();
            assert_eq!(listed(&script, deadline, limit)?, cached, "{script}");
            assert!(started.elapsed() < Duration::from_secs(10), "{script}");
        }
        assert_eq!(
            listed(list, LONG, CATALOG_LIMIT)?,
            Some(vec!["live".to_owned()])
        );
        Ok(())
    }

    #[test]
    fn app_server_reply_becomes_two_windows() -> Result<()> {
        let rates = rate_limits_reply(lines(&[REPLY]))?;
        let now = "2026-12-03T10:00:00Z".parse()?;
        let home = tempfile::tempdir()?;
        let (sessions, cache) = (home.path().join("sessions"), home.path().join("cache"));
        crate::quota::write_codex_cache(&cache, &rates, now)?;
        let quota = crate::quota::read_codex_in(&sessions, &cache, now);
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
        Ok(())
    }
}

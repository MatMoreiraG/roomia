//! OpenCode: the door to free models (DeepSeek, etc.). Suite v1 and v2 of the benchmark showed free models pass
//! well-specified tasks, so this is where a leader routes junior work to save the paid quotas.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    adapter::{
        self, Adapter, CallMetrics, Config, MeasuredUsage, ProcessLimits, Turn, Usage, command,
        json_lines, spawn_checked, tokens, turn,
    },
    quota::{
        Quota, cache_dir, opencode_limited, read_opencode, record_opencode_limit,
        record_provider_outcome,
    },
    room::Room,
};

const ERROR_PREFIX: &str = "OpenCode reported an error";
pub const DEFAULT_FREE_MODEL: &str = "opencode/deepseek-v4.1-flash-free";
const MODELS_FILE: &str = "opencode-models.json";
/// How long a model list stays fresh before `opencode models` runs again.
const MODELS_TTL: TimeDelta = TimeDelta::hours(24);
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Default)]
pub struct OpenCode(pub Config);

impl Adapter for OpenCode {
    fn name(&self) -> &str {
        "opencode"
    }

    fn call(&self, room: &Room, prompt: &str) -> Result<Turn> {
        call(self.name(), &self.0, room, prompt, |_| Ok(()), || Ok(()))
    }

    fn interactive_cmd(&self, room: &Room) -> Option<Command> {
        interactive_cmd(self.name(), &self.0, room)
    }

    fn quota(&self, _room: &Room) -> Quota {
        read_opencode(&self.0, Utc::now())
    }
}

pub(super) fn call(
    agent: &str,
    config: &Config,
    room: &Room,
    prompt: &str,
    prepare: impl Fn(ProcessLimits) -> Result<()>,
    mut check: impl FnMut() -> Result<()>,
) -> Result<Turn> {
    let result = adapter::call(
        agent,
        room,
        config,
        prompt,
        |room, config, role, session, prompt| {
            if agent == "opencode"
                && let Some(until) = opencode_limited(config, Utc::now())?
            {
                return Err(FreeLimit {
                    until: Some(until),
                    notes: Vec::new(),
                    before_work: true,
                }
                .into());
            }
            let began = Instant::now();
            let limits = config.process_limits();
            prepare(limits.remaining(began.elapsed())?)?;
            let mut cmd = headless_cmd(agent, config, room, session.resume.as_deref(), prompt);
            let content = cmd
                .get_envs()
                .find(|(key, _)| *key == "OPENCODE_CONFIG_CONTENT")
                .and_then(|(_, value)| value)
                .and_then(|value| value.to_str())
                .unwrap_or("{}");
            let content = role_config(content, role);
            cmd.env("OPENCODE_CONFIG_CONTENT", content);
            if !role.capabilities.unrestricted_shell() {
                cmd.env_remove("OPENCODE_PERMISSION");
                cmd.env("SHELL", "/bin/false");
            }
            let cmd =
                adapter::role_command(cmd, agent, config, room, role, || state_dirs(&config.home))?;
            let mut steps = Steps::default();
            let mut limit = None;
            let mut tool_used = false;
            let output = spawn_checked(
                cmd,
                limits.remaining(began.elapsed())?.for_cli(),
                |line| {
                    if let Ok(event) = serde_json::from_slice(line) {
                        if agent == "opencode"
                            && let Some(delay) = free_limit(&event)
                        {
                            limit.get_or_insert_with(|| {
                                let now = Utc::now();
                                let until = delay.and_then(|delay| now.checked_add_signed(delay));
                                let sample =
                                    record_opencode_limit(config, now, until).ok().flatten();
                                (until, sample)
                            });
                            return Ok(());
                        }
                        session.observe(&event, "sessionID");
                        tool_used |= event["type"] == "tool_use";
                        steps.observe(&event);
                        role.check_usage(steps.usage)?;
                    }
                    Ok(())
                },
                &mut check,
            );
            if steps.metrics.steps.is_some() {
                session.measured = Some(MeasuredUsage {
                    usage: steps.usage,
                    metrics: steps.metrics,
                    totals: None,
                });
            }
            if let Some((until, sample)) = limit {
                if let Some(sample) = sample {
                    let _ = sample.collect(config);
                }
                return Err(FreeLimit {
                    until,
                    notes: Vec::new(),
                    before_work: !tool_used && steps.metrics.steps.is_none(),
                }
                .into());
            }
            let output = output?;
            let parsed = parse(&output.stdout);
            // An error event is the most precise message; otherwise fall back to the CLI's stderr.
            if let Err(error) = &parsed
                && !error.to_string().starts_with(ERROR_PREFIX)
            {
                output.ensure_success("opencode")?;
            }
            parsed
        },
    );
    // A provider model (`groq/...`) keeps its own availability: a limit-like failure marks the
    // provider, a success clears it. Roomia's own refusals never reached the provider.
    if agent == "opencode" {
        let error = match &result {
            Ok(_) => None,
            Err(error) if error.is::<FreeLimit>() || error.is::<crate::quota::LimitReached>() => {
                Some(String::new())
            }
            Err(error) => Some(format!("{error:#}")),
        };
        let _ = record_provider_outcome(
            config,
            config.model.as_deref(),
            error.as_deref(),
            Utc::now(),
        );
    }
    result.map_err(limit_first)
}

fn role_config(content: &str, role: &crate::roles::Resolved) -> String {
    use crate::roles::EditScope;
    use serde_json::json;
    let cap = &role.capabilities;
    let mut config: Map<String, Value> = serde_json::from_str(content).unwrap_or_default();
    let restricted_shell = !cap.unrestricted_shell();
    if restricted_shell {
        // The shell matcher operates on scanner-produced text, so it cannot enforce an argv
        // allowlist. Disable the interpreter as well as the tool for configured agent overrides.
        config.insert("shell".into(), "/bin/false".into());
        if let Some(rules) = config.get_mut("permissions").and_then(Value::as_array_mut) {
            rules.push(json!({"action": "shell", "resource": "*", "effect": "deny"}));
        }
    }
    let permission = permission_object(&mut config);
    if restricted_shell {
        permission["bash"] = "deny".into();
    }
    if !cap.delegate {
        permission["task"] = "deny".into();
    }
    if !cap.network {
        permission["webfetch"] = "deny".into();
        permission["websearch"] = "deny".into();
    }
    match cap.scope() {
        EditScope::Workspace => {}
        EditScope::ReadOnly => permission["edit"] = "deny".into(),
        EditScope::Deliverables => {
            let mut edit =
                json!({"*": "deny", "deliverables/*": "allow", "deliverables/**/*": "allow"});
            for path in role.protection.delivery_dirs() {
                edit[format!("{}/*", path.display())] = "allow".into();
                edit[format!("{}/**/*", path.display())] = "allow".into();
            }
            permission["edit"] = edit;
        }
    }
    Value::Object(config).to_string()
}

fn headless_cmd(
    agent: &str,
    config: &Config,
    room: &Room,
    session: Option<&str>,
    prompt: &str,
) -> Command {
    let workspace = room.workspace();
    let mut cmd = command("opencode", &workspace);
    // `--standalone`: a private server, so a call never depends on (or disturbs) the user's TUI service.
    cmd.args(["run", "--standalone", "--format", "json"]);
    // A fixed title skips OpenCode's extra title-generation request (one model call saved per turn; on a
    // local thinking model that request alone took 180 s).
    if session.is_none() {
        cmd.args(["--title", "roomia"]);
    }
    if let Some(id) = session {
        cmd.args(["--session", id]);
    }
    cmd.args(&config.args);
    if let Some(model) = config.effective_model(agent) {
        cmd.args(["--model", &model]);
    }
    // OpenCode takes its project dir from $PWD, not the process cwd (found in the benchmark).
    cmd.env("PWD", &workspace);
    cmd.env(
        "OPENCODE_CONFIG_CONTENT",
        restricted_config(
            env::var("OPENCODE_CONFIG_CONTENT").ok().as_deref(),
            room.notes_dir(),
        ),
    );
    cmd.args(["--", prompt]);
    cmd
}

pub(super) fn interactive_cmd(agent: &str, config: &Config, room: &Room) -> Option<Command> {
    let id = config.interactive_session(room, agent)?;
    let workspace = room.workspace();
    let mut cmd = command("opencode", &workspace);
    cmd.env("PWD", &workspace).args(["--session", &id]);
    cmd.args(&config.args);
    Some(cmd)
}

fn restricted_config(existing: Option<&str>, notes_dir: Option<&Path>) -> String {
    let mut config = existing
        .and_then(|text| serde_json::from_str::<Map<String, Value>>(text).ok())
        .unwrap_or_default();
    permission_object(&mut config)["external_directory"] = match notes_dir {
        Some(dir) => serde_json::json!({
            "*": "deny",
            dir.display().to_string(): "allow",
            format!("{}/*", dir.display()): "allow",
        }),
        None => "deny".into(),
    };
    Value::Object(config).to_string()
}

fn permission_object(config: &mut Map<String, Value>) -> &mut Value {
    let permission = config
        .entry("permission")
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(rule) = permission.as_str() {
        // OpenCode accepts a single action as shorthand for the wildcard rule.
        *permission = serde_json::json!({"*": rule});
    } else if !permission.is_object() {
        *permission = Value::Object(Map::new());
    }
    permission
}

fn state_dirs(home: &Path) -> Result<Vec<PathBuf>> {
    let home = home
        .canonicalize()
        .context("could not resolve OpenCode home")?;
    let real_home = env::var_os("HOME")
        .map(PathBuf::from)
        .and_then(|path| path.canonicalize().ok());
    let use_xdg = real_home.as_deref() == Some(home.as_path());
    state_dirs_with(&home, |var| {
        use_xdg
            .then(|| env::var_os(var).map(PathBuf::from))
            .flatten()
    })
}

fn state_dirs_with(
    home: &Path,
    mut xdg_var: impl FnMut(&str) -> Option<PathBuf>,
) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for (var, relative, optional) in [
        ("XDG_DATA_HOME", ".local/share/opencode", false),
        ("XDG_CACHE_HOME", ".cache/opencode", false),
        ("XDG_STATE_HOME", ".local/state/opencode", false),
        ("XDG_CONFIG_HOME", ".config/opencode", true),
    ] {
        let custom = xdg_var(var).filter(|path| path.is_absolute());
        let (base, tail) = if let Some(base) = custom {
            if !base.try_exists()? {
                if optional {
                    continue;
                }
                fs::create_dir_all(&base)?;
            }
            let base = base.canonicalize()?;
            (base, Path::new("opencode"))
        } else {
            (home.to_path_buf(), Path::new(relative))
        };
        let path = base.join(tail);
        // Check each component before creating directories so an alias cannot widen the bind.
        let mut component_path = base;
        for component in tail.components() {
            component_path.push(component);
            match fs::symlink_metadata(&component_path) {
                Ok(metadata) => ensure!(
                    metadata.is_dir(),
                    "OpenCode sandbox path must be a directory: {}",
                    component_path.display()
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if optional {
                        break;
                    }
                    fs::create_dir_all(&component_path)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        if path.try_exists()? {
            dirs.push(path.canonicalize()?);
            ensure!(dirs.last() == Some(&path), "OpenCode sandbox path changed");
        }
    }
    Ok(dirs)
}

pub fn quota() -> Quota {
    read_opencode(&Config::default(), Utc::now())
}

#[derive(Default, Deserialize, Serialize)]
struct Models {
    read_at: Option<DateTime<Utc>>,
    #[serde(default)]
    models: Vec<String>,
}

/// The `provider/model` ids `opencode models` prints (it reads its own catalog and makes no model
/// call), cached in `$XDG_CACHE_HOME/roomia` for a day. `None` when the CLI never gave a list
/// (not installed, failed).
pub fn models(home: &Path) -> Option<Vec<String>> {
    read_models(home, |_| MODELS_TTL)
}

/// [`models`] for the local agent's setup check: a cached list without a `local/` id is read
/// again once it is older than [`LOCAL_MISS_TTL`], so a `local` provider the user just added to
/// `opencode.json` shows up in minutes rather than a day.
pub fn models_for_local(home: &Path) -> Option<Vec<String>> {
    read_models(home, local_ttl)
}

/// How long a cached list without a `local/` id stays fresh.
const LOCAL_MISS_TTL: TimeDelta = TimeDelta::minutes(5);

fn local_ttl(models: &[String]) -> TimeDelta {
    if models.iter().any(|id| id.starts_with("local/")) {
        MODELS_TTL
    } else {
        LOCAL_MISS_TTL
    }
}

fn read_models(home: &Path, ttl: impl Fn(&[String]) -> TimeDelta) -> Option<Vec<String>> {
    models_with(&cache_dir(home).join(MODELS_FILE), Utc::now(), ttl, || {
        let mut cmd = Command::new("opencode");
        cmd.arg("models").env("NO_COLOR", "1");
        let output = adapter::capture(cmd, PROBE_TIMEOUT).ok()?;
        output
            .status
            .success()
            .then(|| parse_models(&String::from_utf8_lossy(&output.stdout)))
            .filter(|models| !models.is_empty())
    })
}

/// The cached list while `ttl` of it says it is fresh, else what `fetch` gives (and cache it).
fn models_with(
    path: &Path,
    now: DateTime<Utc>,
    ttl: impl Fn(&[String]) -> TimeDelta,
    fetch: impl FnOnce() -> Option<Vec<String>>,
) -> Option<Vec<String>> {
    let cached: Models = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let fresh = cached
        .read_at
        .is_some_and(|at| at <= now && now - at < ttl(&cached.models));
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

/// One `provider/model` per line; blank lines, log lines and anything with a space are skipped.
fn parse_models(text: &str) -> Vec<String> {
    let mut models: Vec<String> = Vec::new();
    for line in text.lines() {
        let id = line.trim();
        let valid = id.contains('/')
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'));
        if valid && !models.iter().any(|known| known == id) {
            models.push(id.to_owned());
        }
    }
    models
}

/// Session support of `roomia lead opencode` (`leaders::support`). Checked against OpenCode
/// 2.2.6's `--help`: `--session ID` continues a session ("or creates it if it does not exist"),
/// `--continue` takes the last one; no fork option, and its CLI docs list none. The accepted id
/// format is not documented, so roomia does not set one and the running session's id stays
/// unknown: resuming it is not offered.
pub const LEAD_SESSIONS: crate::leaders::SessionSupport = crate::leaders::SessionSupport {
    sets_session_id: false,
    resume_by_id: true,
    resume_picker: false,
    fork_by_id: false,
    fork_picker: false,
    checked: "OpenCode 2.2.6 --help and CLI docs",
};

/// A quota reading for tests that reads no cache, whatever the real account is doing.
#[cfg(test)]
pub(crate) fn fresh_quota() -> Quota {
    use crate::quota::{Reading, Window};
    Quota {
        agent: "opencode".into(),
        windows: vec![Window {
            name: "Free".into(),
            used: Reading::Unknown,
            resets_at: None,
            read_at: None,
            credits: None,
        }],
        limits: Default::default(),
        plan: Some("free".into()),
        error: Some("No learned OpenCode free allowance".into()),
    }
}

#[derive(Debug)]
pub struct FreeLimit {
    until: Option<DateTime<Utc>>,
    /// Warnings and notes the call added around the limit; shown after it, never before.
    notes: Vec<String>,
    pub(crate) before_work: bool,
}

/// Messages added around a limit error (a token warning, a workspace note) would print before
/// it. Move them behind the limit so the first words say what is limited and until when.
pub fn limit_first(error: anyhow::Error) -> anyhow::Error {
    let wrapped = || -> Vec<String> {
        let chain: Vec<String> = error.chain().map(ToString::to_string).collect();
        chain[..chain.len().saturating_sub(1)].to_vec()
    };
    if let Some(limit) = error.downcast_ref::<FreeLimit>() {
        let mut notes = wrapped();
        notes.extend(limit.notes.iter().cloned());
        return FreeLimit {
            until: limit.until,
            notes,
            before_work: limit.before_work,
        }
        .into();
    }
    if let Some(limit) = error.downcast_ref::<crate::adapters::claude::QuotaRefused>() {
        return limit.with_notes(wrapped()).into();
    }
    error
}

impl std::fmt::Display for FreeLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OpenCode free usage limit reached")?;
        if let Some(until) = self.until {
            write!(
                f,
                " (limited until {})",
                until.with_timezone(&chrono::Local).format("%H:%M")
            )?;
        }
        for note in &self.notes {
            write!(f, "\n{note}")?;
        }
        Ok(())
    }
}

impl std::error::Error for FreeLimit {}

fn free_limit(event: &Value) -> Option<Option<TimeDelta>> {
    let error = &event["error"];
    (event["type"] == "error" && error["type"] == "provider.free-limit").then(|| {
        error["retryAfterMs"]
            .as_i64()
            .filter(|delay| *delay >= 0)
            .and_then(TimeDelta::try_milliseconds)
    })
}

pub(crate) fn event_text(event: &Value) -> Option<&str> {
    (event["type"] == "text")
        .then(|| event["part"]["text"].as_str())
        .flatten()
}

fn parse(bytes: &[u8]) -> Result<Turn> {
    let mut session = None;
    let mut text = Vec::new();
    let mut steps = Steps::default();
    for event in json_lines(bytes) {
        steps.observe(&event);
        if let Some(id) = event["sessionID"].as_str() {
            session = Some(id.to_owned());
        }
        match event["type"].as_str() {
            Some("error") => {
                let error = &event["error"];
                let message = error["message"]
                    .as_str()
                    .or_else(|| error["data"]["message"].as_str())
                    .unwrap_or("unknown error");
                bail!("{ERROR_PREFIX}: {message}");
            }
            Some("text") => {
                if let Some(part) = event_text(&event) {
                    text.push(part.to_owned());
                }
            }
            _ => {}
        }
    }
    let text = (!text.is_empty()).then(|| text.join("\n"));
    let mut reply = turn(session.as_deref(), text.as_deref(), steps.usage)?;
    reply.metrics = steps.metrics;
    Ok(reply)
}

#[derive(Default)]
struct Steps {
    usage: Usage,
    metrics: CallMetrics,
}

impl Steps {
    fn observe(&mut self, event: &Value) {
        if event["type"] != "step_finish" {
            return;
        }
        let usage = &event["part"]["tokens"];
        let cached = tokens(&usage["cache"], "read");
        let input = usage["input"].as_u64().map(|input| {
            input
                .saturating_add(cached)
                .saturating_add(tokens(&usage["cache"], "write"))
        });
        self.metrics.request(input);
        self.usage.add(Usage {
            input_tokens: input.unwrap_or_default(),
            cached_tokens: cached,
            output_tokens: tokens(usage, "output").saturating_add(tokens(usage, "reasoning")),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_list_is_parsed_and_cached_for_a_day() -> Result<()> {
        let text = "opencode/big-pickle\nINFO starting\n\nopencode/deepseek-v4.1-flash-free\nopencode/big-pickle\n";
        let ids = parse_models(text);
        assert_eq!(
            ids,
            ["opencode/big-pickle", "opencode/deepseek-v4.1-flash-free"]
        );
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cache").join(MODELS_FILE);
        let now = Utc::now();
        let day = |_: &[String]| MODELS_TTL;
        assert_eq!(
            models_with(&path, now, day, || Some(ids.clone())),
            Some(ids.clone())
        );
        // Fresh: the CLI is not asked again.
        assert_eq!(
            models_with(&path, now, day, || panic!("fetched")),
            Some(ids.clone())
        );
        // Stale and the CLI fails: the old list stays.
        let later = now + TimeDelta::hours(25);
        assert_eq!(models_with(&path, later, day, || None), Some(ids.clone()));
        assert_eq!(
            models_with(&dir.path().join("none.json"), now, day, || None),
            None
        );

        // The local check reads a list without a `local/` id again after a few minutes, and a
        // list with one keeps for the day.
        let soon = now + TimeDelta::minutes(6);
        let with_local = vec!["local/local".to_owned()];
        assert_eq!(
            models_with(&path, soon, local_ttl, || Some(with_local.clone())),
            Some(with_local.clone())
        );
        assert_eq!(
            models_with(&path, soon + TimeDelta::hours(1), local_ttl, || panic!(
                "fetched"
            )),
            Some(with_local)
        );
        Ok(())
    }

    #[test]
    fn roles_without_a_shell_deny_it_in_both_permission_formats() -> Result<()> {
        use crate::roles::{Assignment, Policy};
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        for name in ["viewer", "contributor"] {
            let role = Policy::load(&room)?.resolve(
                &room,
                "opencode",
                "opencode",
                &Assignment::default(),
                Some(name),
                false,
            )?;
            let content = restricted_config(
                Some(
                    r#"{"permission":{"bash":"allow"},"permissions":[{"action":"shell","resource":"*","effect":"allow"}]}"#,
                ),
                None,
            );
            let config: Value = serde_json::from_str(&role_config(&content, &role))?;
            assert_eq!(config["permission"]["bash"], "deny", "{name}");
            assert_eq!(config["shell"], "/bin/false", "{name}");
            assert_eq!(
                config["permissions"]
                    .as_array()
                    .and_then(|rules| rules.last()),
                Some(&serde_json::json!({"action": "shell", "resource": "*", "effect": "deny"}))
            );
            let legacy: Value =
                serde_json::from_str(&role_config(&restricted_config(None, None), &role))?;
            assert_eq!(legacy["permission"]["bash"], "deny", "{name}");
            assert!(legacy.get("permissions").is_none());
        }
        Ok(())
    }

    #[test]
    fn read_only_call_denies_edits_and_keeps_the_role_shell() -> Result<()> {
        use crate::roles::{Assignment, Policy};

        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        // Operator is above opencode's highest role: the user approved it for this call.
        let mut policy = Policy::load(&room)?;
        policy.operator = true;
        let mut role = policy.resolve(
            &room,
            "opencode",
            "opencode",
            &Assignment::default(),
            Some("operator"),
            true,
        )?;
        role.capabilities.restrict_to_read_only();
        let content = r#"{"permission":{"edit":"allow","bash":"allow"}}"#;
        let config: Value = serde_json::from_str(&role_config(content, &role))?;
        assert_eq!(config["permission"]["edit"], "deny");
        assert_eq!(config["permission"]["bash"], "allow");
        assert!(config.get("shell").is_none());
        Ok(())
    }

    #[test]
    fn role_config_normalizes_non_object_permissions() -> Result<()> {
        use crate::roles::{Assignment, Policy};

        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let role = Policy::load(&room)?.resolve(
            &room,
            "opencode",
            "opencode",
            &Assignment::default(),
            Some("viewer"),
            false,
        )?;
        for permission in [
            serde_json::json!("allow"),
            serde_json::json!([]),
            serde_json::json!(true),
            Value::Null,
        ] {
            let expected_wildcard = permission.as_str().map(Value::from).unwrap_or(Value::Null);
            let input = serde_json::json!({"permission": permission, "model": "fixture/model"});
            let config: Value = serde_json::from_str(&role_config(&input.to_string(), &role))?;
            assert_eq!(config["permission"]["*"], expected_wildcard);
            assert_eq!(config["permission"]["bash"], "deny");
            assert_eq!(config["permission"]["task"], "deny");
            assert_eq!(config["permission"]["edit"]["*"], "deny");
            assert_eq!(config["model"], "fixture/model");
        }
        Ok(())
    }

    #[test]
    fn builds_headless_args_with_extra_options_and_effort() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let config = Config {
            args: vec!["--agent".into(), "fixture".into()],
            model: Some("provider/model".into()),
            effort: Some(crate::adapter::Effort::Xhigh),
            ..Config::default()
        };
        let cmd = headless_cmd("opencode", &config, &room, Some("session"), "prompt");
        let args: Vec<_> = cmd.get_args().collect();
        let expected = &[
            "--agent",
            "fixture",
            "--model",
            "provider/model#xhigh",
            "--",
            "prompt",
        ];
        assert_eq!(&args[args.len() - expected.len()..], expected);
        Ok(())
    }

    #[test]
    fn merges_external_directory_deny() {
        for (existing, expected) in [
            (
                Some(
                    r#"{"model":"example/model","permission":{"external_directory":"allow","bash":"ask"}}"#,
                ),
                serde_json::json!({"model":"example/model","permission":{"external_directory":"deny","bash":"ask"}}),
            ),
            (
                Some(r#"{"permission":"ask"}"#),
                serde_json::json!({"permission":{"*":"ask","external_directory":"deny"}}),
            ),
            (
                Some("invalid JSON"),
                serde_json::json!({"permission":{"external_directory":"deny"}}),
            ),
            (
                None,
                serde_json::json!({"permission":{"external_directory":"deny"}}),
            ),
        ] {
            assert_eq!(
                serde_json::from_str::<Value>(&restricted_config(existing, None)).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn allows_external_access_to_the_room() -> Result<()> {
        let config: Value =
            serde_json::from_str(&restricted_config(None, Some(Path::new("/tmp/room"))))?;
        assert_eq!(
            config["permission"]["external_directory"],
            serde_json::json!({"*": "deny", "/tmp/room": "allow", "/tmp/room/*": "allow"})
        );
        Ok(())
    }

    #[test]
    fn parses_reply_across_steps() -> Result<()> {
        let out = br#"{"type":"step_start","sessionID":"ses_1","part":{"type":"step-start"}}
{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"Looking."}}
{"type":"step_finish","sessionID":"ses_1","part":{"tokens":{"input":100,"output":5,"reasoning":2,"cache":{"read":40,"write":0}}}}
{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"Done"}}
{"type":"step_finish","sessionID":"ses_1","part":{"tokens":{"input":10,"output":3,"reasoning":0,"cache":{"read":60,"write":0}}}}
"#;
        let reply = parse(out)?;
        assert_eq!(reply.session_id, "ses_1");
        assert_eq!(reply.text, "Looking.\nDone");
        assert_eq!(
            reply.metrics,
            CallMetrics {
                context_start: Some(140),
                context_end: Some(70),
                steps: Some(2)
            }
        );
        assert_eq!(
            reply.usage,
            Usage {
                input_tokens: 210,
                cached_tokens: 100,
                output_tokens: 10
            }
        );
        Ok(())
    }

    #[test]
    fn limit_error_states_the_limit_before_warnings() {
        let until = Utc::now() + chrono::Duration::hours(2);
        let error = anyhow::Error::from(FreeLimit {
            until: Some(until),
            notes: Vec::new(),
            before_work: false,
        })
        .context("contributor role token warning threshold exceeded: 511534 > 300000")
        .context("opencode: no model list available");
        let error = limit_first(error);
        assert!(error.is::<FreeLimit>());
        let text = format!("{error:#}");
        let first = text.lines().next().unwrap();
        assert!(first.starts_with("OpenCode free usage limit reached (limited until "));
        assert!(
            text.contains("\nopencode: no model list available\ncontributor role token warning")
        );
        let plain = anyhow::Error::msg("other failure").context("note");
        assert_eq!(format!("{:#}", limit_first(plain)), "note: other failure");
    }

    #[test]
    fn reports_error_event() {
        let out = br#"{"type":"error","sessionID":"ses_2","error":{"type":"provider.no-route","message":"Model unavailable: opencode/nope"}}"#;
        let error = parse(out).unwrap_err().to_string();
        assert!(
            error.contains("Model unavailable: opencode/nope"),
            "{error}"
        );
    }

    #[test]
    fn state_dirs_follow_custom_xdg_paths() -> Result<()> {
        let home = tempfile::tempdir()?;
        let xdg = tempfile::tempdir()?;
        let data = xdg.path().join("data");
        let cache = xdg.path().join("cache");
        let state = xdg.path().join("state");
        let config = xdg.path().join("config");
        fs::create_dir_all(config.join("opencode"))?;
        let home_canon = home.path().canonicalize()?;
        let dirs = state_dirs_with(&home_canon, |var| match var {
            "XDG_DATA_HOME" => Some(data.clone()),
            "XDG_CACHE_HOME" => Some(cache.clone()),
            "XDG_STATE_HOME" => Some(state.clone()),
            "XDG_CONFIG_HOME" => Some(config.clone()),
            _ => None,
        })?;
        let xdg_canon = xdg.path().canonicalize()?;
        assert_eq!(
            dirs,
            vec![
                xdg_canon.join("data/opencode"),
                xdg_canon.join("cache/opencode"),
                xdg_canon.join("state/opencode"),
                xdg_canon.join("config/opencode"),
            ]
        );
        Ok(())
    }
}

use roomia_platform::fs::FileLock as _;
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::BTreeSet,
    env,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    process::{self, Child, Command, ExitStatus, Stdio},
    str::FromStr,
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    activity,
    call_policy::{
        Continue, DEFAULT_HARD_TIMEOUT, DEFAULT_TIMEOUT, MergePolicy, Notes, OnConflict,
        OnMaxContext, PromptOptions, ReportForm, RoomPolicy, SessionOptions,
    },
    instances::Instance,
    jobs::{self, FreshSession, Jobs, PromptPart},
    merge_queue::{self, MergeOutcome, PendingMerge, Settled},
    platform::{self, HomeMounts, SandboxHome, SandboxMode, SandboxPolicy},
    quota::{self, Budgets, Quota},
    roles::{self, Audit, Resolved},
    room::{CostEntry, Room, atomic_write},
    route::Settings,
    test_runner,
    vault::Vault,
    worker_folders::{self, WorkerCall},
    workspace::{self, Access, Workspace, Worktree},
};

// Keep the legacy worktree wrapper available in normal builds until it is retired.
const _: fn(&Worktree, &Room, &str) -> Result<Option<String>> = Worktree::finish;

/// Result of checking whether a `continue` call exceeds `max_context` and starts a fresh session
/// instead of resuming the previous one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaxContextFresh {
    pub fresh: FreshSession,
    pub compaction_unavailable: bool,
}

impl MaxContextFresh {
    pub fn warning(self) -> String {
        fresh_session_warning(self.fresh, self.compaction_unavailable)
    }

    /// Why a `continue` naming a job is refused until the caller says which way to go on (#375).
    pub fn refusal(self) -> String {
        let FreshSession {
            last_context,
            max_context,
        } = self.fresh;
        let compaction = if self.compaction_unavailable {
            "Requested CLI compaction is unavailable at this limit. "
        } else {
            ""
        };
        format!(
            "{compaction}The last context of this session ({last_context} tokens) exceeds max_context ({max_context}); no job was started. Pass `max_context: <number>` of at least {last_context} (CLI --max-context) to keep the session, or `fresh: true` (CLI --fresh) to start again with a summary."
        )
    }
}

/// Warning emitted when a `continue` call starts a fresh session because the previous session's
/// last context passed `max_context`.
pub fn fresh_session_warning(fresh: FreshSession, compaction_unavailable: bool) -> String {
    let FreshSession {
        last_context,
        max_context,
    } = fresh;
    if compaction_unavailable {
        format!(
            "Requested CLI compaction is unavailable at this limit. Started a fresh session with a summary because the last context ({last_context} tokens) exceeded max_context ({max_context}). To keep the session, raise max_context or use a larger preset."
        )
    } else {
        format!(
            "Started a fresh session with a summary because the last context ({last_context} tokens) exceeded max_context ({max_context}). To keep the session, raise max_context, use a larger preset, or set on_max_context = \"compact\"."
        )
    }
}

fn can_compact(room: &Room, adapter: &str, max_context: u64, config: &Config) -> bool {
    adapter == "codex"
        || adapter == "claude"
            && crate::adapters::claude::supports_compact(room, max_context, config)
}

pub(crate) fn check_max_context(
    last_context: Option<u64>,
    options: &SessionOptions,
    compact_available: bool,
) -> Option<MaxContextFresh> {
    if options.max_context == 0 {
        return None;
    }
    let last_context = last_context.filter(|&size| size > options.max_context)?;
    let compaction_unavailable = match options.on_max_context {
        OnMaxContext::Compact if compact_available => return None,
        OnMaxContext::Compact => true,
        OnMaxContext::FreshSummary => false,
    };
    Some(MaxContextFresh {
        fresh: FreshSession {
            last_context,
            max_context: options.max_context,
        },
        compaction_unavailable,
    })
}

fn resolve_resume_session(
    jobs: &Jobs,
    agent: &str,
    adapter: &str,
    config: &Config,
    costs: &[CostEntry],
) -> Result<Option<String>> {
    match &config.sessions.continuation {
        Continue::Latest(false) => Ok(None),
        Continue::Latest(true) => {
            let dir = config.account_dir(adapter);
            let account = config.account_name(adapter);
            let last_cost = costs
                .iter()
                .rev()
                .find(|entry| {
                    config.cost_agent(adapter, entry)
                        && jobs.cost_matches_account(entry.job.as_deref(), dir.as_deref())
                })
                .map(|entry| (entry.time, entry.session.clone()));
            Ok(jobs
                .latest_session(agent, Some(account), dir.as_deref(), costs)?
                .into_iter()
                .chain(last_cost)
                .max()
                .map(|(_, id)| id))
        }
        Continue::Job(id) => {
            let past = jobs.session_job_with_costs(id, Some(agent), costs)?;
            anyhow::ensure!(
                config.matches_account(adapter, &past),
                "{} belongs to a different account",
                past.label
            );
            Ok(Some(past.session))
        }
    }
}

/// Whether `session` was saved under another login folder than the one this call uses, so the CLI
/// cannot find it.
fn login_changed(jobs: &Jobs, adapter: &str, config: &Config, session: &str) -> Result<bool> {
    Ok(worker_folders::supports(adapter)
        && jobs.session_login(session)?.as_deref() != config.worker_login())
}

/// Why a `continue` call starts a fresh session instead of resuming.
enum FreshStart {
    LoginChanged,
    MaxContext(MaxContextFresh),
}

/// Check whether a `continue` call for `adapter` with `config` will start a fresh session because
/// the target session was saved under another login folder, or because its last context passed
/// `max_context`.
pub fn max_context_fresh_warning(
    room: &Room,
    jobs: &Jobs,
    adapter: &str,
    config: &Config,
) -> Option<String> {
    Some(match fresh_start(room, jobs, adapter, config)? {
        FreshStart::LoginChanged => worker_folders::LOGIN_CHANGED.into(),
        FreshStart::MaxContext(fresh) => fresh.warning(),
    })
}

/// The refusal for a session over `max_context` (#375). `None` when the call resumes it, or starts
/// fresh for a reason that no limit changes.
pub fn max_context_refusal(
    room: &Room,
    jobs: &Jobs,
    adapter: &str,
    config: &Config,
) -> Option<String> {
    match fresh_start(room, jobs, adapter, config)? {
        FreshStart::LoginChanged => None,
        FreshStart::MaxContext(fresh) => Some(fresh.refusal()),
    }
}

fn fresh_start(room: &Room, jobs: &Jobs, adapter: &str, config: &Config) -> Option<FreshStart> {
    let options = &config.sessions;
    if options.continuation == Continue::Latest(false) {
        return None;
    }
    let costs = room.costs().ok()?;
    let agent = config.agent(adapter);
    let resume = resolve_resume_session(jobs, agent, adapter, config, &costs).ok()??;
    if login_changed(jobs, adapter, config, &resume).ok()? {
        return Some(FreshStart::LoginChanged);
    }
    if options.max_context == 0 {
        return None;
    }
    let account_dir = config.account_dir(adapter);
    let last_context = costs
        .iter()
        .rev()
        .filter(|entry| {
            config.cost_agent(adapter, entry)
                && entry.session == resume
                && jobs.cost_matches_account(entry.job.as_deref(), account_dir.as_deref())
        })
        .find_map(|entry| entry.metrics.context_end);
    let compact_available = options.on_max_context == OnMaxContext::Compact
        && can_compact(room, adapter, options.max_context, config);
    check_max_context(last_context, options, compact_available).map(FreshStart::MaxContext)
}

pub trait Adapter {
    fn name(&self) -> &str;
    fn call(&self, room: &Room, prompt: &str) -> Result<Turn>;
    fn interactive_cmd(&self, room: &Room) -> Option<Command>;
    fn quota(&self, room: &Room) -> Quota;
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
}

impl Usage {
    pub(crate) fn add(&mut self, usage: Self) {
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(usage.cached_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
    }

    pub(crate) fn since(self, previous: Self) -> Self {
        if self.input_tokens < previous.input_tokens {
            return self;
        }
        Self {
            input_tokens: self.input_tokens - previous.input_tokens,
            cached_tokens: self.cached_tokens.saturating_sub(previous.cached_tokens),
            output_tokens: self.output_tokens.saturating_sub(previous.output_tokens),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct CallMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_start: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_end: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<u64>,
}

impl CallMetrics {
    pub(crate) fn request(&mut self, input_tokens: Option<u64>) {
        if self.steps.is_none() {
            self.context_start = input_tokens;
        }
        self.context_end = input_tokens;
        *self.steps.get_or_insert(0) += 1;
    }
}

#[derive(Debug)]
pub struct Turn {
    pub session_id: String,
    pub text: String,
    pub usage: Usage,
    pub seconds: f64,
    pub metrics: CallMetrics,
    pub(crate) session_totals: Option<Usage>,
    pub(crate) warning: Option<TurnReport>,
    pub(crate) verification_denials: Vec<String>,
    pub(crate) worktree_merge_blocked: bool,
    pub(crate) cost_note: Option<String>,
    /// How `[check]` ended in the merge queue for a job checkout (issues 88 and 350).
    pub(crate) check: Option<crate::check::GateOutcome>,
    /// The shell commands the agent ran, where the adapter's output shows them (#247). `None`
    /// when the adapter cannot see them: nothing is recorded then.
    pub(crate) shell_commands: Option<Vec<String>>,
}

/// The warning stays displayable for the worker while the turn carries a structured outcome.
#[derive(Debug, Default)]
pub(crate) struct TurnReport {
    warning: Option<String>,
    merge: Option<Value>,
}

impl std::fmt::Display for TurnReport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.warning.as_deref().unwrap_or_default())
    }
}

pub(crate) fn merge_warning(outcome: &MergeOutcome) -> Option<String> {
    if outcome.state == merge_queue::MergeState::WaitingForReview {
        return outcome.reason.clone();
    }
    if outcome.state.landed() {
        return outcome.warning.clone();
    }
    let reason = outcome.reason.as_deref().unwrap_or("merge blocked");
    let warning = format!("Automatic merge blocked: {reason}");
    Some(match &outcome.recovery {
        Some(recovery) => format!("{warning}\n{recovery}"),
        None => warning,
    })
}

impl Turn {
    /// Rebuild the turn a waiting caller needs from a finished job's result (`Jobs::wait`), the
    /// inverse of [`Self::result`] for the reply, the session, the usage and a blocked merge.
    /// A job that ended `blocked` counts as a blocked merge.
    pub fn from_job_result(result: &Value) -> Self {
        let text = |name: &str| result[name].as_str().map(str::to_owned);
        let tokens = |name: &str| result[name].as_u64().unwrap_or_default();
        let blocked = result["status"] == "blocked";
        let warning = text("warning").or_else(|| blocked.then(|| text("error")).flatten());
        Self {
            session_id: text("session_id").unwrap_or_default(),
            text: text("text").unwrap_or_default(),
            usage: Usage {
                input_tokens: tokens("input_tokens"),
                cached_tokens: tokens("cached_tokens"),
                output_tokens: tokens("output_tokens"),
            },
            seconds: result["seconds"].as_f64().unwrap_or_default(),
            metrics: CallMetrics::default(),
            session_totals: None,
            warning: (warning.is_some() || !result["merge"].is_null()).then(|| TurnReport {
                warning,
                merge: (!result["merge"].is_null()).then(|| result["merge"].clone()),
            }),
            verification_denials: serde_json::from_value(result["verification_denials"].clone())
                .unwrap_or_default(),
            worktree_merge_blocked: blocked || result["worktree_merge_blocked"] == true,
            cost_note: None,
            check: None,
            shell_commands: None,
        }
    }

    pub fn merge(&self) -> Option<&Value> {
        self.warning.as_ref()?.merge.as_ref()
    }

    pub(crate) fn add_verification_denials(&mut self, denied: impl IntoIterator<Item = String>) {
        let previous = self.verification_denials.len();
        for command in denied {
            if !self.verification_denials.contains(&command) {
                self.verification_denials.push(command);
            }
        }
        let added = &self.verification_denials[previous..];
        if !added.is_empty() {
            self.text = format!(
                "Claude denied permission for {}.\n{}",
                added.join(", "),
                self.text
            );
        }
    }

    /// This turn and the fix round after it as one: the later reply, with the usage and the time
    /// of both.
    pub(crate) fn followed_by(mut self, mut next: Self) -> Self {
        next.add_verification_denials(self.verification_denials.drain(..));
        let mut usage = self.usage;
        usage.add(next.usage);
        Self {
            usage,
            seconds: self.seconds + next.seconds,
            warning: self.warning,
            cost_note: self.cost_note.or(next.cost_note.clone()),
            ..next
        }
    }

    pub fn result(&self, agent: &str, config: &Config) -> Value {
        let mut result = json!({
            "agent": config.agent(agent),
            "role": config.role.as_deref().unwrap_or_else(|| roles::default_role(agent).name()),
            "model": config.effective_model(agent),
            "effort": config.effort,
            "text": self.text,
            "session_id": self.session_id,
            "input_tokens": self.usage.input_tokens,
            "cached_tokens": self.usage.cached_tokens,
            "output_tokens": self.usage.output_tokens,
            "seconds": self.seconds,
        });
        result["account"] = config.account_name(agent).into();
        if let Some(worker) = config.worker.as_ref().and_then(WorkerCall::record) {
            result["worker"] = worker;
        }
        if let (Some(result), Value::Object(metrics)) =
            (result.as_object_mut(), json!(self.metrics))
        {
            result.extend(metrics);
        }
        // One field only: a `warnings` copy of the same text doubled large results.
        if let Some(warning) = self
            .warning
            .as_ref()
            .and_then(|report| report.warning.as_ref())
        {
            result["warning"] = warning.as_str().into();
        }
        if let Some(merge) = self.merge() {
            result["merge"] = merge.clone();
        }
        if !self.verification_denials.is_empty() {
            result["verification_denials"] = json!(self.verification_denials);
        }
        if self.worktree_merge_blocked {
            result["worktree_merge_blocked"] = true.into();
        }
        if let Some(check) = &self.check {
            result["check"] = check.to_value();
        }
        result
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    Ultra,
}

impl Effort {
    pub const ALL: [Self; 5] = [Self::Low, Self::Medium, Self::High, Self::Xhigh, Self::Max];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
        }
    }

    /// Codex can run its catalog's ultra level when the role allows maximum effort.
    pub fn allowed_by(self, adapter: &str, ceiling: Self) -> bool {
        if self == Self::Ultra {
            return adapter == "codex" && ceiling >= Self::Max;
        }
        self <= ceiling
    }
}

impl FromStr for Effort {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .chain([Self::Ultra])
            .find(|level| level.name() == value)
            .with_context(|| {
                format!(
                    "unsupported effort {value:?}; expected low, medium, high, xhigh, max, or ultra"
                )
            })
    }
}

/// Child-only environment. Its `Debug` output never shows the values.
#[derive(Clone, Default)]
pub struct SecretEnv(pub Vec<(String, String)>);

impl std::fmt::Debug for SecretEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|(key, _)| key))
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub home: PathBuf,
    pub role: Option<String>,
    /// Forbid workspace and room writes for this call.
    pub read_only: bool,
    pub model: Option<String>,
    pub args: Vec<String>,
    pub effort: Option<Effort>,
    pub estimate: Option<f64>,
    pub override_quota_prediction: bool,
    /// The user approved this call at the quota ask level in the app (`call_approval`). Without
    /// it, dispatch does not start a call past an ask level.
    pub quota_approved: bool,
    /// The user approved this call's role, above the agent's highest role, in the app (#98).
    /// Without it, dispatch does not start a call above the ceiling.
    pub role_approved: bool,
    pub worktree: Option<bool>,
    pub timeout: Duration,
    pub hard_timeout: Duration,
    pub local_ctl: PathBuf,
    pub sessions: SessionOptions,
    pub prompt: PromptOptions,
    /// Environment set only on the child process (account instances).
    pub env: SecretEnv,
    /// Variables of the parent process the child must not inherit.
    pub env_remove: Vec<String>,
    /// Name of the selected login when it differs from the primary adapter account.
    pub account: Option<String>,
    pub instance: Option<String>,
    pub config_dir: Option<PathBuf>,
    pub hidden_account_dirs: Vec<PathBuf>,
    /// The job whose saved work this call's checkout starts from (`from_saved`, C13).
    pub from_saved: Option<String>,
    /// The worker login, the worker folder and the instructions of the call (#330, #384).
    /// `config_dir` stays the account the call counts for.
    pub worker: Option<WorkerCall>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            // `HOME`, or `USERPROFILE` on Windows, where `HOME` is usually unset.
            home: roomia_platform::dirs::home().unwrap_or_default(),
            role: None,
            read_only: false,
            model: None,
            args: Vec::new(),
            effort: None,
            estimate: None,
            override_quota_prediction: false,
            quota_approved: false,
            role_approved: false,
            worktree: None,
            local_ctl: env::var_os("ROOMIA_LOCAL_CTL")
                .map(PathBuf::from)
                .unwrap_or_else(|| "llm-local".into()),
            timeout: DEFAULT_TIMEOUT,
            hard_timeout: DEFAULT_HARD_TIMEOUT,
            sessions: SessionOptions::default(),
            prompt: PromptOptions::default(),
            env: SecretEnv::default(),
            env_remove: Vec::new(),
            account: None,
            instance: None,
            config_dir: None,
            hidden_account_dirs: Vec::new(),
            from_saved: None,
            worker: None,
        }
    }
}

/// Sign-in variables per service that another account's session may carry.
const AUTH_VARS: &[(&str, &[&str])] = &[
    (
        "claude",
        &[
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_CUSTOM_HEADERS",
            "ANTHROPIC_BASE_URL",
        ],
    ),
    (
        "codex",
        &["OPENAI_API_KEY", "CODEX_API_KEY", "OPENAI_BASE_URL"],
    ),
];

/// The built-in `claude` and `codex` always run on the primary login. When roomia was started from
/// a session of another account (its `CLAUDE_CONFIG_DIR` or `CODEX_HOME` points elsewhere), the
/// child must not inherit that directory nor the session's sign-in variables.
fn primary_env(cmd: &mut Command, adapter: &str, session: Option<PathBuf>) {
    let Some(variable) = quota::dir_variable(adapter) else {
        return;
    };
    let primary = quota::primary_dir(adapter);
    if session.is_none() || session == primary {
        return;
    }
    match quota::primary_override(adapter) {
        Some(primary) => cmd.env(variable, primary),
        None => cmd.env_remove(variable),
    };
    for (service, names) in AUTH_VARS {
        if *service == adapter {
            for name in *names {
                cmd.env_remove(name);
            }
        }
    }
}

/// Variables every spawned process may inherit: lookup paths, locale, terminal, proxy and CA.
const BASE_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
    "SYSTEMROOT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PATHEXT",
    "COMSPEC",
    // Where Windows and its programs find the system and the shared program folders; none of
    // them holds a secret.
    "WINDIR",
    "SYSTEMDRIVE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "COMMONPROGRAMW6432",
    "ALLUSERSPROFILE",
    "PUBLIC",
    // Python's `getpass.getuser()` fails on Windows without it; the home's path names the user
    // anyway.
    "USERNAME",
    "OS",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "NUMBER_OF_PROCESSORS",
];

/// The roomia variables that a called agent, its Git hooks or roomia inside the sandbox read,
/// by name: a prefix would also pass an unrelated `ROOMIA_TOKEN`.
pub(crate) const ROOMIA_VARS: &[&str] = &[
    "ROOMIA_CALLS_RUNNER",
    "ROOMIA_CAN",
    "ROOMIA_CHANNEL_ROOM",
    "ROOMIA_DELEGATE",
    "ROOMIA_GIT_SCOPE",
    "ROOMIA_JOB",
    "ROOMIA_JOB_DRAFT",
    "ROOMIA_JOB_ROOM",
    "ROOMIA_LEADER_RUN",
    "ROOMIA_LOCAL_CTL",
    "ROOMIA_PRIMARY_CLAUDE_DIR",
    "ROOMIA_PRIMARY_CODEX_DIR",
    "ROOMIA_ROLE",
    "ROOMIA_ROOM_WRITES",
];

/// What an adapter's own CLI reads besides [`BASE_ENV`]: the prefixes of its provider's own
/// namespace, and single names where a prefix would reach other services' secrets
/// (`GITHUB_APP_PRIVATE_KEY`, `GOOGLE_CLIENT_SECRET`). None of them passes a login: roomia never
/// hands a CLI a key or token from the caller's environment ([`names_a_login`]). Each CLI signs in
/// with its own login, or an older account's saved token or key ([`Config::env`]); a new API key is
/// used through OpenCode, which keeps it itself.
pub(crate) fn adapter_env_allow(
    adapter: &str,
) -> (&'static [&'static str], &'static [&'static str]) {
    match adapter {
        "claude" => (&["CLAUDE_", "ANTHROPIC_"], &[]),
        "codex" => (&["CODEX_", "OPENAI_"], &[]),
        "agy" => (&["GEMINI_"], &[]),
        // Its login can live in the desktop keyring, reached over the session bus.
        "copilot" => (
            &["COPILOT_"],
            &["GH_HOST", "DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"],
        ),
        "opencode" => (&["OPENCODE_"], &[]),
        "local" => (
            &[],
            &[
                "OPENCODE_CONFIG",
                "OPENCODE_CONFIG_DIR",
                "OPENCODE_CONFIG_CONTENT",
            ],
        ),
        "cursor" => (&["CURSOR_"], &[]),
        "devin" => (&["DEVIN_", "WINDSURF_"], &[]),
        _ => (&[], &[]),
    }
}

/// Variables that hold one URL roomia passes on for everyone (proxies, Rust's download mirrors),
/// which may carry a user name and password. Any other `*_URL` or `*_HOST` that passes, such as
/// Copilot's `GH_HOST`, is checked the same way, and also dropped when it has a query, which can
/// carry a key.
const URL_VARS: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "RUSTUP_DIST_SERVER",
    "RUSTUP_UPDATE_ROOT",
];

/// `url` without the user name and password before its host, or `None` when it has none.
fn without_userinfo(url: &str) -> Option<String> {
    // Only a real scheme ends at `://`; a password may hold one too.
    let scheme_end = url.find("://").filter(|&at| {
        let mut chars = url[..at].chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    });
    let (scheme, rest) = match scheme_end {
        Some(at) => url.split_at(at + 3),
        None => ("", url),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let at = rest[..end].rfind('@')?;
    Some(format!("{scheme}{}{}", &rest[at + 1..end], &rest[end..]))
}

/// What a passed variable's value becomes. One of [`URL_VARS`] loses the user name and password
/// before its host, and is dropped (`None`) when an `@` is still left (a password with an
/// unencoded `/`, `?` or `#`) or it isn't text. `Some(None)` keeps the value as it is.
fn passed_value(key: &std::ffi::OsStr, value: &std::ffi::OsStr) -> Option<Option<String>> {
    let upper = key.to_string_lossy().to_ascii_uppercase();
    let address = upper.ends_with("_URL") || upper.ends_with("_HOST");
    if !URL_VARS.contains(&upper.as_str()) && !address {
        return Some(None);
    }
    let text = value.to_str()?;
    if address && !URL_VARS.contains(&upper.as_str()) && text.contains('?') {
        return None;
    }
    match without_userinfo(text) {
        Some(clean) if !clean.contains('@') => Some(Some(clean)),
        None if !text.contains('@') => Some(None),
        _ => None,
    }
}

/// Restrict the inherited environment of `cmd` to `BASE_ENV`, the variables starting with one of
/// `prefixes` and those named in `names`. Variables already set (or removed) on `cmd` stay, but a
/// proxy or mirror URL, inherited or set, keeps its host and loses any user name and password,
/// see [`passed_value`]. Call it after everything else is set on `cmd`.
///
/// The variables kept by a prefix or a name are set on `cmd` explicitly, so a sandbox that wraps
/// it (which passes on only `BASE_ENV` and what the command sets) hands them on too.
pub(crate) fn restrict_env(cmd: &mut Command, prefixes: &[&str], names: &[&str]) {
    let windows = cfg!(windows);
    let explicit: Vec<std::ffi::OsString> = cmd.get_envs().map(|(key, _)| key.to_owned()).collect();
    // Removing (not `env_clear`) keeps each removal visible in `get_envs`, which `wrap` copies.
    for (key, value) in env::vars_os() {
        if explicit.iter().any(|name| same_var(&key, name, windows)) {
            continue;
        }
        let base = env_allowed(&key, &[], &[], &[], windows);
        if !base && !env_allowed(&key, prefixes, names, &[], windows) {
            cmd.env_remove(key);
            continue;
        }
        match passed_value(&key, &value) {
            None => {
                cmd.env_remove(key);
            }
            Some(Some(clean)) => {
                cmd.env(key, clean);
            }
            Some(None) if !base => {
                cmd.env(key, value);
            }
            Some(None) => {}
        }
    }
    // A value set on the command is kept, but a proxy in it loses its login like an inherited one.
    let set: Vec<_> = cmd
        .get_envs()
        .filter_map(|(key, value)| Some((key.to_owned(), value?.to_owned())))
        .collect();
    for (key, value) in set {
        match passed_value(&key, &value) {
            None => {
                cmd.env_remove(key);
            }
            Some(Some(clean)) => {
                cmd.env(key, clean);
            }
            Some(None) => {}
        }
    }
}

/// Restricts `cmd` to what `adapter`'s own CLI reads, for a command roomia runs outside an agent
/// call (a quota or catalog check), as [`Config::env_args`] does for a call.
pub(crate) fn restrict_for(cmd: &mut Command, adapter: &str) {
    let (prefixes, names) = adapter_env_allow(adapter);
    restrict_env(cmd, prefixes, names);
    cmd.env_remove(crate::wake_opencode::PASSWORD_ENV);
}

/// Whether `a` and `b` name the same variable. Windows ignores case in variable names (its own
/// are spelled `Path` and `SystemRoot`), so there removing `Path` would remove an explicit `PATH`.
fn same_var(a: &std::ffi::OsStr, b: &std::ffi::OsStr, windows: bool) -> bool {
    if windows {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Whether a variable may hold a login or point a CLI at another way to sign in. Its name holds
/// one of [`LOGIN_WORDS`] anywhere (`ANTHROPIC_APIKEY` and `OPENAI_BEARER` as much as
/// `ANTHROPIC_API_KEY`), or it is one of [`LOGIN_SETTINGS`]: a gateway, Bedrock, Vertex or
/// Foundry setup is an API key's world, which roomia leaves to OpenCode. The few settings in
/// [`SETTINGS_WITH_LOGIN_WORDS`] pass all the same.
fn names_a_login(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    if SETTINGS_WITH_LOGIN_WORDS.contains(&upper.as_str()) {
        return false;
    }
    // `PATH` is a file's place, never a login (`CLAUDE_CODE_GIT_BASH_PATH`).
    let words = upper.replace("PATH", "_");
    LOGIN_WORDS.iter().any(|word| words.contains(word)) || LOGIN_SETTINGS.contains(&upper.as_str())
}

/// Parts of a variable name that mark a login.
const LOGIN_WORDS: &[&str] = &[
    "KEY", "TOKEN", "SECRET", "PASS", "AUTH", "BEARER", "CRED", "COOKIE", "SESSION", "PRIVATE",
    "HEADER", "PAT",
];

/// Settings that send a CLI to an API gateway or a cloud account instead of its own login.
const LOGIN_SETTINGS: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_VERTEX_BASE_URL",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_FOUNDRY_RESOURCE",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "OPENAI_BASE_URL",
    "OPENAI_ORGANIZATION",
    "OPENAI_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
];

/// Plain settings whose names happen to hold a login word.
const SETTINGS_WITH_LOGIN_WORDS: &[&str] = &[
    "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
    "CLAUDE_CODE_FILE_READ_MAX_OUTPUT_TOKENS",
    // Where the desktop keyring's bus is, not a login.
    "DBUS_SESSION_BUS_ADDRESS",
];

/// Whether the inherited variable `key` may stay: it is on `BASE_ENV`, starts with one of
/// `prefixes` (an empty one matches nothing) or is one of `names`, and does not hold a login
/// ([`names_a_login`]), or was set on the command. On Windows names compare without case.
fn env_allowed(
    key: &std::ffi::OsStr,
    prefixes: &[&str],
    names: &[&str],
    explicit: &[std::ffi::OsString],
    windows: bool,
) -> bool {
    BASE_ENV
        .iter()
        .any(|name| same_var(key, std::ffi::OsStr::new(name), windows))
        || key.to_str().is_some_and(|key| {
            !names_a_login(key)
                && (prefixes
                    .iter()
                    .filter(|prefix| !prefix.is_empty())
                    .any(|prefix| {
                        if windows {
                            key.get(..prefix.len())
                                .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
                        } else {
                            key.starts_with(prefix)
                        }
                    })
                    || names
                        .iter()
                        .any(|name| same_var(key.as_ref(), std::ffi::OsStr::new(name), windows)))
        })
        || explicit.iter().any(|name| same_var(key, name, windows))
}

impl Config {
    pub fn agent<'a>(&'a self, adapter: &'a str) -> &'a str {
        self.instance.as_deref().unwrap_or(adapter)
    }

    pub fn account_name<'a>(&'a self, adapter: &'a str) -> &'a str {
        self.account.as_deref().unwrap_or(adapter)
    }

    pub fn account_dir(&self, adapter: &str) -> Option<PathBuf> {
        quota::account_dir(adapter, self.config_dir.as_deref())
    }

    /// The worker login folder the call signs in with, when it uses one.
    pub fn worker_login(&self) -> Option<&Path> {
        self.worker.as_ref()?.login.as_deref()
    }

    /// The CLI options that give the call its worker folder.
    pub(crate) fn worker_args(&self) -> &[String] {
        self.worker
            .as_ref()
            .map_or(&[], |worker| worker.args.as_slice())
    }

    pub fn matches_account(&self, adapter: &str, job: &jobs::SessionJob) -> bool {
        job.account.as_deref().unwrap_or(adapter) == self.account_name(adapter)
            && job
                .config_dir
                .as_ref()
                .is_none_or(|dir| Some(dir) == self.account_dir(adapter).as_ref())
    }

    pub(crate) fn cost_agent(&self, adapter: &str, entry: &CostEntry) -> bool {
        entry.account == self.account
            && (entry.agent == self.agent(adapter)
                || self.account.as_deref() == self.instance.as_deref()
                    && self.instance.is_some()
                    && entry.agent == adapter)
    }

    /// The session `roomia open` resumes for this agent.
    pub fn interactive_session(&self, room: &Room, adapter: &str) -> Option<String> {
        let agent = self.agent(adapter);
        let session = room.session(agent);
        if self.instance.is_some() && session.is_some() {
            return session;
        }
        let costs = room.costs().ok()?;
        if let Some(session) = session
            && !costs
                .iter()
                .rev()
                .find(|entry| entry.agent == adapter && entry.session == session)
                .is_some_and(|entry| entry.account.is_some())
        {
            return Some(session);
        }
        costs
            .iter()
            .rev()
            .find(|entry| self.cost_agent(adapter, entry))
            .map(|entry| entry.session.clone())
    }

    /// Whether `adapter` has an effort setting for `model`; without one, the effort of routing.toml is not added.
    pub fn takes_effort(adapter: &str, model: Option<&str>) -> bool {
        let base = model.map(|model| model.split_once('#').map_or(model, |(base, _)| base));
        match adapter {
            // An OpenCode variant is part of the chosen model, never a separate effort.
            "cursor" | "devin" | "local" | "opencode" => false,
            "agy" => {
                base != Some("gemini-pro-orchestrator")
                    && !crate::adapters::agy::model_names_effort(base)
            }
            "copilot" => !matches!(base, None | Some("auto")),
            _ => true,
        }
    }

    /// Catch incompatible account settings before asking for approval. The command
    /// builder still checks the actual flags and sandbox immediately before launch.
    pub fn check_sandbox_settings(
        &self,
        adapter: &str,
        room: &Room,
        settings: &Settings,
        policy: &roles::Policy,
        role: roles::Role,
    ) -> Result<()> {
        let mode = settings.sandbox_mode(self.agent(adapter), policy.trusted);
        if adapter == "agy" && role == roles::Role::Operator {
            let home = if policy.trusted {
                crate::call_policy::sandbox_home(room.path())?.0
            } else {
                SandboxHome::HideSecrets
            };
            crate::adapters::agy::check_tool_role(role, mode, home)?;
        }
        // Read-only and deliverables calls force Required in effective_sandbox_mode.
        let cap = policy.of(role);
        let effective =
            if self.read_only || cap.scope() != roles::EditScope::Workspace || !cap.network {
                SandboxMode::Required
            } else {
                mode
            };
        if policy.trusted {
            check_routing_args(adapter, &self.args, effective)?;
        }
        match adapter {
            "cursor" => require_sandbox(adapter, "--trust", effective),
            "copilot" => require_sandbox(adapter, "--allow-all-tools", effective),
            "devin" => {
                let home = if policy.trusted {
                    crate::call_policy::sandbox_home(room.path())?.0
                } else {
                    SandboxHome::HideSecrets
                };
                crate::adapters::devin::check_sandbox(effective, home)
            }
            _ => Ok(()),
        }
    }

    pub fn apply_role(
        &mut self,
        adapter: &str,
        role: &str,
        capabilities: &roles::Capabilities,
    ) -> Result<()> {
        let takes_effort = Self::takes_effort(adapter, self.model.as_deref());
        if !takes_effort {
            self.effort = None;
        }
        anyhow::ensure!(
            self.effort
                .is_none_or(|effort| effort.allowed_by(adapter, capabilities.max_effort)),
            "{role} role caps effort at {}",
            capabilities.max_effort.name()
        );
        if self.effort.is_none() && capabilities.max_effort < Effort::Max && takes_effort {
            self.effort = Some(capabilities.max_effort);
        }
        anyhow::ensure!(
            capabilities.session_continue || self.sessions.continuation == Continue::Latest(false),
            "{role} role does not allow session continuation"
        );
        self.role = Some(role.into());
        self.hard_timeout = self.hard_timeout.min(capabilities.max_time);
        Ok(())
    }

    pub(crate) fn process_limits(&self) -> ProcessLimits {
        ProcessLimits {
            hard: self.hard_timeout,
            idle: Some(self.timeout),
            spent: Duration::ZERO,
            cli: false,
            log: true,
            output_limit: None,
            result_grace: RESULT_EXIT_GRACE,
            stop_hook_grace: STOP_HOOK_GRACE,
        }
    }

    pub(crate) fn effort_arg(&self, cmd: &mut Command) {
        if let Some(effort) = self.effort {
            cmd.args(["--effort", effort.name()]);
        }
    }

    pub fn effective_model(&self, _agent: &str) -> Option<String> {
        self.model.clone()
    }

    pub fn env_args(&self, cmd: &mut Command, adapter: &str) {
        // Agents get an allow list, never the caller's whole environment (credentials).
        let (prefixes, names) = adapter_env_allow(adapter);
        let names: Vec<&str> = names.iter().chain(ROOMIA_VARS).copied().collect();
        // Another account's directory gets none of the provider variables of the session roomia
        // runs in, only what the account sets in `env` below. No directory gets a login from
        // the session ([`names_a_login`]). A worker login is one of its own.
        let worker = self.worker_login();
        let other_account = worker.is_some()
            || self.config_dir.as_deref().is_some_and(|dir| {
                let dir = roomia_platform::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned());
                quota::primary_dir(adapter).as_deref() != Some(dir.as_path())
            });
        restrict_env(cmd, if other_account { &[] } else { prefixes }, &names);
        for key in &self.env_remove {
            cmd.env_remove(key);
        }
        for (key, value) in &self.env.0 {
            // A token saved for the account's own folder would take the place of the sign-in in
            // the worker login.
            if worker.is_none() || !crate::accounts::AUTH_VARS.contains(&key.as_str()) {
                cmd.env(key, value);
            }
        }
        if worker.is_some() {
            for key in crate::accounts::AUTH_VARS {
                cmd.env_remove(key);
            }
        }
        // A called agent is never the leader `roomia lead` named.
        cmd.env_remove("ROOMIA_LEADER");
        // Nor does it get the password of an OpenCode leader's private server.
        cmd.env_remove(crate::wake_opencode::PASSWORD_ENV);
        let dir = worker.or(self.config_dir.as_deref());
        if dir.is_none() {
            primary_env(cmd, adapter, quota::session_dir(adapter));
        }
        if let Some(dir) = dir {
            match adapter {
                "codex" => {
                    cmd.env("CODEX_HOME", dir);
                }
                "claude" => {
                    cmd.env("CLAUDE_CONFIG_DIR", dir);
                }
                "opencode" => {
                    for (var, subdir) in [
                        ("XDG_CONFIG_HOME", "config"),
                        ("XDG_DATA_HOME", "data"),
                        ("XDG_STATE_HOME", "state"),
                        ("XDG_CACHE_HOME", "cache"),
                    ] {
                        cmd.env(var, dir.join(subdir));
                    }
                }
                _ => {}
            }
        }
    }

    pub(crate) fn model_arg(&self, cmd: &mut Command, flag: &str) {
        if let Some(model) = &self.model {
            cmd.args([flag, model]);
        }
    }
}

#[derive(Default)]
pub(crate) struct SessionRun {
    pub resume: Option<String>,
    pub compact: Option<u64>,
    pub(crate) observed: Option<String>,
    /// Job to save the session on as soon as the CLI reports it, so a call that times out or is
    /// killed can still be continued.
    pub(crate) save_to: Option<(Jobs, String)>,
    pub(crate) measured: Option<MeasuredUsage>,
    pub(crate) bookkeeping_error: Option<anyhow::Error>,
}

#[derive(Clone, Copy)]
pub(crate) struct MeasuredUsage {
    pub usage: Usage,
    pub totals: Option<Usage>,
    pub metrics: CallMetrics,
}

impl SessionRun {
    pub(crate) fn observe(&mut self, event: &Value, key: &str) {
        if let Some(id) = event[key].as_str().filter(|id| !id.is_empty()) {
            self.set_observed(id);
        }
    }

    pub(crate) fn set_observed(&mut self, id: &str) {
        if id.trim().is_empty() || self.observed.as_deref() == Some(id) {
            return;
        }
        self.observed = Some(id.into());
        if let Some((jobs, job)) = &self.save_to {
            // Best effort: the call's own bookkeeping saves it again at the end.
            let _ = jobs.record_session(job, id);
        }
    }
}

fn read_interrupted(marker: &Path) -> Result<BTreeSet<String>> {
    Ok(match fs::read(marker) {
        Ok(bytes) if bytes.is_empty() => BTreeSet::new(),
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
        Err(error) => return Err(error.into()),
    })
}

/// Adds or removes one session in the agent's interrupted marker. Fresh calls of one agent
/// finish concurrently, so the update re-reads the marker under the room lock (the one
/// `Room::set_session` uses) instead of writing back what the call read when it started.
fn mark_interrupted(room: &Room, marker: &Path, id: &str, interrupted: bool) -> Result<()> {
    let lock = roomia_platform::fs::open_dir_lock(room.path())?;
    lock.lock_file()?;
    let mut sessions = read_interrupted(marker)?;
    let changed = if interrupted {
        sessions.insert(id.to_owned())
    } else {
        sessions.remove(id)
    };
    if changed {
        atomic_write(marker, &serde_json::to_vec(&sessions)?)?;
    }
    Ok(())
}

/// Whether a call of `adapter` with `config` would write nothing in the room checkout: it only
/// reads, or it works in its own checkout. The scheduler makes no such jobs wait for each other on
/// declared files (#350). The same test as [`run_call`]'s, taken before the job starts.
pub(crate) fn stays_out_of_room_checkout(
    room: &Room,
    adapter: &str,
    config: &Config,
) -> Result<bool> {
    let policy = RoomPolicy::load(room.path())?;
    let mut role = Settings::load(room.path())?.resolve_adapter_role(
        room,
        &roles::Policy::load(room)?,
        config.agent(adapter),
        adapter,
        config.role.as_deref(),
        config.role_approved,
    )?;
    if config.read_only {
        role.capabilities.restrict_to_read_only();
    }
    let scope = role.capabilities.scope();
    if scope == roles::EditScope::ReadOnly
        && !role.capabilities.can.contains(&roles::Action::Commit)
    {
        return Ok(true);
    }
    Ok(scope != roles::EditScope::Deliverables
        && config.worktree.unwrap_or(policy.worktrees())
        && worktree_unavailable(room)?.is_none())
}

/// Checks the input checkout before creating a private clone. Setup errors after these
/// checks still fail the call, since they are not a reason to switch to the shared checkout.
fn worktree_unavailable(room: &Room) -> Result<Option<&'static str>> {
    let project = roomia_platform::fs::canonicalize(room.workspace())?;
    let git = |args: &[&str]| -> Result<_> {
        #[cfg(test)]
        let mut command = crate::test_git(&project);
        #[cfg(not(test))]
        let mut command = roomia_platform::programs::git();
        command
            .current_dir(&project)
            .stdin(Stdio::null())
            .env("LC_ALL", "C")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(["-c", "core.fsmonitor=false"]);
        for key in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_NAMESPACE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
        ] {
            command.env_remove(key);
        }
        command.args(args).output().context("could not run git")
    };
    let checked = |output: process::Output, operation: &str| -> Result<Vec<u8>> {
        anyhow::ensure!(
            output.status.success(),
            "git {operation} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(output.stdout)
    };
    let root = match git(&["rev-parse", "--show-toplevel"]) {
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(Some("Git is not installed"));
        }
        root => root?,
    };
    let error = String::from_utf8_lossy(&root.stderr);
    if !root.status.success()
        && (error.contains("not a git repository") || error.contains("must be run in a work tree"))
    {
        return Ok(Some("workspace is not a Git checkout root"));
    }
    let root = checked(root, "rev-parse --show-toplevel")?;
    if roomia_platform::fs::canonicalize(Path::new(
        std::str::from_utf8(&root)?.trim_end_matches('\n'),
    ))? != project
    {
        return Ok(Some("workspace is not a Git checkout root"));
    }
    let branch = git(&["symbolic-ref", "--quiet", "HEAD"])?;
    if branch.status.code() == Some(1) {
        return Ok(Some(
            "HEAD is detached; worktree mode needs a checked-out branch",
        ));
    }
    checked(branch, "symbolic-ref HEAD")?;
    let head = git(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
    if head.status.code() == Some(1) {
        return Ok(Some("the checked-out branch has no commit"));
    }
    let head = checked(head, "rev-parse HEAD")?;
    let head = std::str::from_utf8(&head)?.trim_end_matches('\n');

    let entries = checked(
        git(&["ls-tree", "-r", "-z", "--full-tree", head])?,
        "ls-tree",
    )?;
    let room_relative = room
        .path()
        .strip_prefix(&project)
        .ok()
        .filter(|p| !p.as_os_str().is_empty());
    if let Some(relative) = room_relative {
        let relative = relative
            .to_str()
            .context("room path must be UTF-8 for worktree mode")?;
        let staged = checked(
            git(&["--literal-pathspecs", "ls-files", "-z", "--", relative])?,
            "ls-files",
        )?;
        if !staged.is_empty() {
            return Ok(Some("the room directory is tracked in Git"));
        }
    }
    for entry in entries.split(|byte| *byte == 0) {
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let path = roomia_platform::fs::path_from_bytes(&entry[tab + 1..]);
        if room_relative.is_some_and(|relative| path.starts_with(relative)) {
            return Ok(Some("the room directory is tracked in Git"));
        }
        if entry.starts_with(b"160000 ")
            || path.file_name().is_some_and(|name| name == ".gitmodules")
        {
            return Ok(Some("the Git checkout uses submodules"));
        }
    }
    if project.join(".gitmodules").try_exists()? {
        return Ok(Some("the Git checkout uses submodules"));
    }

    let lfs = git(&[
        "grep",
        "--quiet",
        "--no-textconv",
        "-E",
        "-e",
        r"^[[:space:]]*[^#[:space:]][^[:space:]]*[[:space:]]+([^[:space:]]+[[:space:]]+)*filter=lfs([[:space:]]|$)",
        head,
        "--",
        ":(glob)**/.gitattributes",
    ])?;
    if lfs.status.code() == Some(1) {
        return Ok(None);
    }
    checked(lfs, "grep for Git LFS attributes")?;
    Ok(Some("the Git checkout uses Git LFS"))
}

#[derive(Debug)]
pub(crate) struct WorktreeSealFailed;

impl std::fmt::Display for WorktreeSealFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("could not seal the job worktree")
    }
}

pub(crate) fn call(
    adapter: &str,
    room: &Room,
    config: &Config,
    prompt: &str,
    mut run: impl FnMut(&Room, &Config, &Resolved, &mut SessionRun, &str) -> Result<Turn>,
) -> Result<Turn> {
    if let Some(job) = MERGE_FIX.take() {
        return fix_call(adapter, room, config, prompt, &mut run, &job);
    }
    let mut worktree = None;
    let result = run_call(adapter, room, config, prompt, run, &mut worktree);
    let (mut turn, head) = match &worktree {
        // A job stopped at a limit was saved (C13): its text carries the ask, and the recovery
        // steps stay with `roomia job ID --recover`.
        Some(worktree) if result.is_err() && Jobs::new(room).stopped_at_limit(worktree.id()) => {
            result?
        }
        Some(worktree) => result.with_context(|| worktree.recovery())?,
        None => result?,
    };
    if let Some((worktree, head)) = worktree.zip(head) {
        let jobs = Jobs::new(room);
        let id = worktree.id().to_owned();
        if jobs::cancellable() {
            jobs::check_cancelled().with_context(|| worktree.recovery())?;
        }
        jobs.enter_merge(&id).with_context(|| worktree.recovery())?;
        let pending = PendingMerge::new(worktree, head);
        let settled = match crate::vault::declared_unfinished(&turn.text) {
            Some(left) => Settled::new(merge_queue::park_unfinished(
                room, &jobs, &id, &pending, &left,
            )),
            None => merge_queue::process_and_fix(room, &jobs, &id, pending)?,
        };
        if let Some(fixed) = settled.turn {
            turn = turn.followed_by(fixed);
        }
        turn.check = settled.check;
        let outcome = settled.outcome;
        let landed = outcome.state.landed();
        let waiting_for_review = outcome.state == merge_queue::MergeState::WaitingForReview;
        turn.worktree_merge_blocked = !landed && !waiting_for_review;
        turn.warning = Some(TurnReport {
            warning: merge_warning(&outcome),
            merge: Some(outcome.to_value()),
        });
        if !waiting_for_review {
            jobs.finish_merge(&id, landed, outcome.reason)?;
        }
    }
    Ok(turn)
}

thread_local! {
    static CONFLICT_CHECKOUT: RefCell<Option<String>> = const { RefCell::new(None) };
    static REVIEW_REVISION: RefCell<Option<String>> = const { RefCell::new(None) };
    // The job whose fix round the next `call` runs; that call takes it.
    static MERGE_FIX: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The agent of `job` and the call that resumes its session for a fix round, or why that is not
/// possible.
fn fix_author(room: &Room, jobs: &Jobs, job: &str) -> Result<(Instance, Config)> {
    let (agent, config) = jobs.conflict_author(job)?;
    let (instance, mut config) =
        checkout_call_config(room, &agent, config, Continue::Job(job.into()))?;
    jobs.keep_limits(job, &mut config)?;
    // The job already runs with this role: if it is above the agent's highest one, the user
    // approved that before the job started.
    config.role_approved = true;
    let adapter = instance.adapter().name();
    let previous = jobs.session_job_with_costs(job, Some(&agent), &room.costs()?)?;
    anyhow::ensure!(
        config.matches_account(adapter, &previous),
        "the original account for job {job} changed"
    );
    let role = call_role(room, adapter, &config)?;
    if let Some(reason) = crate::check::cannot_resume(
        adapter,
        &previous.session,
        role.capabilities.session_continue,
    ) {
        bail!("{reason}");
    }
    Ok((instance, config))
}

/// Why a fix round cannot resume the session of `job`, or `None` when it can.
pub(crate) fn cannot_fix(room: &Room, job: &str) -> Option<String> {
    fix_author(room, &Jobs::new(room), job)
        .err()
        .map(|error| format!("{error:#}"))
}

/// Resumes the author of `job`, whose tests failed in the merge queue, in its checkout and
/// session with `prompt`, and seals what it leaves (#350). The job holds a chair.
pub(crate) fn fix_failed_merge(room: &Room, job: &str, prompt: &str) -> Result<Turn> {
    let jobs = Jobs::new(room);
    let (instance, config) = fix_author(room, &jobs, job)?;
    jobs.as_job(job, || {
        let previous = MERGE_FIX.replace(Some(job.into()));
        let result = instance.adapter().adapter(config).call(room, prompt);
        MERGE_FIX.set(previous);
        result
    })
    .map_err(|error| match Worktree::load(room, job) {
        Ok(worktree) if !jobs.stopped_at_limit(job) => error.context(worktree.recovery()),
        _ => error,
    })
}

fn call_role(room: &Room, adapter: &str, config: &Config) -> Result<Resolved> {
    let role = Settings::load(room.path())?.resolve_adapter_role(
        room,
        &roles::Policy::load(room)?,
        config.agent(adapter),
        adapter,
        config.role.as_deref(),
        config.role_approved,
    )?;
    if let Some(reason) = crate::contract::role_refusal(adapter, role.role) {
        bail!("{reason}");
    }
    Ok(role)
}

pub fn send_back_for_review(room: &Room, selector: &str, note: &str) -> Result<Value> {
    check_send_back_note(room, note)?;
    let jobs = Jobs::new(room);
    jobs.run_review_revision(selector, note, |job| revise(room, &jobs, job, note))
}

/// Like [`send_back_for_review`], but a detached runner calls the agent (#326) and this returns
/// the job's state at once.
pub fn hand_off_send_back(room: &Room, selector: &str, note: &str) -> Result<Value> {
    check_send_back_note(room, note)?;
    Jobs::new(room).hand_off_revision(room, selector, note, None)
}

/// [`hand_off_send_back`] for a caller that is not roomia itself (the app): `program` is the
/// `roomia` to run.
pub fn hand_off_send_back_by(
    room: &Room,
    selector: &str,
    note: &str,
    program: &Path,
) -> Result<Value> {
    check_send_back_note(room, note)?;
    Jobs::new(room).hand_off_revision(room, selector, note, Some(program))
}

/// The runner's part of [`hand_off_send_back`].
pub fn run_handed_off_send_back(room: &Room, id: &str, note: &str) -> Result<()> {
    let jobs = Jobs::new(room);
    jobs.run_handed_off_revision(id, |job| revise(room, &jobs, job, note))
}

fn check_send_back_note(room: &Room, note: &str) -> Result<()> {
    if RoomPolicy::load(room.path())?.check.enabled
        && let Some(request) = crate::prompt_checks::asks_to_run_tests(note)
    {
        bail!(
            "The send-back note asks the agent to run tests ({request}). The merge queue runs them."
        );
    }
    Ok(())
}

/// Resumes the author of `job` in its checkout and session with the leader's note.
fn revise(room: &Room, jobs: &Jobs, job: &str, note: &str) -> Result<Value> {
    let (agent, config) = jobs.conflict_author(job)?;
    let (instance, config) = checkout_call_config(room, &agent, config, Continue::Job(job.into()))?;
    let adapter = instance.adapter().name();
    let previous = jobs.session_job_with_costs(job, Some(&agent), &room.costs()?)?;
    anyhow::ensure!(
        config.matches_account(adapter, &previous),
        "the original account for job {job} changed"
    );
    let prompt = format!(
        "The leader sent your work back for revision. Continue in this checkout and address their \
         note.\n\n{}",
        note.trim()
    );
    let previous = REVIEW_REVISION.replace(Some(job.into()));
    let result = instance
        .adapter()
        .adapter(config.clone())
        .call(room, &prompt);
    REVIEW_REVISION.replace(previous);
    result.map(|turn| {
        let mut result = turn.result(adapter, &config);
        result["id"] = job.into();
        result
    })
}

/// `call_agent`/`roomia call` `conversation` turn (#249): a follow-up on a job holding an open
/// conversation re-runs the agent on the same job record with the job's session, the way a
/// review revision does. The record keeps its chair and the turn's reply becomes its new
/// result. `task` is the leader's next message; the session carries the earlier turns.
pub fn conversation_turn(room: &Room, selector: &str, task: &str) -> Result<Value> {
    let jobs = Jobs::new(room);
    jobs.run_conversation_turn(selector, |job| {
        let (agent, mut config) = jobs.conflict_author(job)?;
        config.read_only = true;
        let (instance, config) =
            checkout_call_config(room, &agent, config, Continue::Job(job.into()))?;
        let adapter = instance.adapter().name();
        let previous = jobs.session_job_with_costs(job, Some(&agent), &room.costs()?)?;
        anyhow::ensure!(
            config.matches_account(adapter, &previous),
            "the original account for job {job} changed"
        );
        instance
            .adapter()
            .adapter(config.clone())
            .call(room, task)
            .map(|turn| {
                let mut result = turn.result(adapter, &config);
                result["id"] = job.into();
                result
            })
    })
}

pub(crate) fn resolve_merge_conflict(
    room: &Room,
    job: &str,
    policy: &MergePolicy,
    prompt: &str,
) -> Result<()> {
    resolve_merge_conflict_with(room, job, policy, prompt, |instance, config, prompt| {
        instance.adapter().adapter(config).call(room, prompt)
    })
}

pub(crate) fn resolve_merge_conflict_with(
    room: &Room,
    job: &str,
    policy: &MergePolicy,
    prompt: &str,
    run: impl FnOnce(&Instance, Config, &str) -> Result<Turn>,
) -> Result<()> {
    let jobs = Jobs::new(room);
    let (agent, config) = match policy.on_conflict {
        OnConflict::SameAgent => jobs.conflict_author(job)?,
        OnConflict::Resolver => (policy.resolver_agent.trim().to_owned(), Config::default()),
        OnConflict::AskLeader => bail!("no conflict resolution agent requested"),
    };
    let continuation = match policy.on_conflict {
        OnConflict::SameAgent => Continue::Job(job.to_owned()),
        _ => Continue::Latest(false),
    };
    let (instance, config) = checkout_call_config(room, &agent, config, continuation)?;
    let adapter = instance.adapter().name();
    CONFLICT_CHECKOUT.with(|checkout| {
        let previous = checkout.replace(Some(job.to_owned()));
        // The resolver works for this job, in the chair the merge queue took for it.
        let result = jobs.run_in_chair_of(
            job,
            adapter,
            &config,
            prompt,
            |_| run(&instance, config.clone(), prompt),
            |turn| turn.result(adapter, &config),
        );
        checkout.replace(previous);
        result.with_context(|| format!("conflict resolution call to {agent} failed"))?;
        Ok(())
    })
}

/// The call of the automatic reviewer for `job` (#226), through the same path as any call: its
/// role, quota and limit checks apply. It only reads and has no shell (the intern role), starts
/// a fresh session and runs in a chair the job takes for it. Returns the reply.
pub(crate) fn call_reviewer_with(
    room: &Room,
    job: &str,
    agent: &str,
    model: Option<String>,
    prompt: &str,
    run: &dyn Fn(&Instance, Config, &str) -> Result<Turn>,
) -> Result<String> {
    let config = Config {
        role: Some("intern".into()),
        read_only: true,
        model,
        effort: Some(Effort::Low),
        ..Config::default()
    };
    let (instance, mut config) =
        checkout_call_config(room, agent, config, Continue::Latest(false))?;
    config.prompt = PromptOptions {
        notes: Notes::None,
        reply_lines: 0,
        report: false,
    };
    let adapter = instance.adapter().name();
    let jobs = Jobs::new(room);
    jobs.seat_helper(job, "automatic review")?;
    let result = jobs.run_in_chair_of(
        job,
        adapter,
        &config,
        prompt,
        |_| run(&instance, config.clone(), prompt),
        |turn| turn.result(adapter, &config),
    );
    jobs.unseat_resolver(job)?;
    Ok(result?.text)
}

fn checkout_call_config(
    room: &Room,
    agent: &str,
    mut config: Config,
    continuation: Continue,
) -> Result<(Instance, Config)> {
    let settings = Settings::load(room.path())?;
    let instance = Instance::resolve(room, &settings, agent)?;
    let room_policy = RoomPolicy::load(room.path())?;
    (config.timeout, config.hard_timeout, _) = settings.call_limits(instance.name(), &room_policy);
    config.args = settings.args(instance.name()).to_vec();
    let general = crate::settings::SettingsFile::load_default()
        .map(|file| file.settings().clone())
        .unwrap_or_default();
    config.model = config.model.or_else(|| {
        settings
            .default_model(instance.name(), &general)
            .map(str::to_owned)
    });
    config.effort = config.effort.or_else(|| settings.effort(instance.name()));
    config.sessions.continuation = continuation;
    // This round must use the exact requested session even when it is over the context limit
    // that would normally make an adapter start fresh with a summary.
    config.sessions.max_context = 0;
    instance.configure(&mut config);
    if instance.dir().is_some()
        && let Some(login) = instance.login()
    {
        let account = crate::accounts::find(login)?
            .with_context(|| format!("account {login} no longer exists"))?;
        // An account set up earlier with a saved token or key still signs in with it (#340); one
        // that uses its CLI's own login gives nothing here.
        let env = crate::accounts::saved_login_env(&account)?;
        config.env.0.extend(env);
    }
    config.hidden_account_dirs = crate::accounts::all()
        .iter()
        .flat_map(crate::accounts::Account::session_dirs)
        .collect();
    Ok((instance, config))
}

/// A call past an ask level starts only after the user approved it in the app; the leader's call
/// asked before the job existed. Anything else at the ask level (backlog, scheduled or queued
/// work, a fallback account) has no one waiting to approve it, so it is not started.
fn unattended_ask(quota: &Quota, ask: Option<quota::AskCrossing>, approved: bool) -> Result<()> {
    match ask {
        Some(ask) if !approved => Err(quota::LimitReached(crate::call_approval::unattended(
            &quota.agent,
            &ask.details,
        ))
        .into()),
        _ => Ok(()),
    }
}

fn call_lock(room: &Room, name: &str, access: Access) -> Result<crate::state::UnlockOnDrop> {
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(room.path().join(name))?;
    workspace::acquire(&lock, access)?;
    Ok(crate::state::UnlockOnDrop(lock))
}

/// The user's own CLI configuration in the home: folders, and the file [`CLAUDE_JSON`].
const CLI_CONFIG: [&str; 4] = [".claude", CLAUDE_JSON, ".codex", ".agents"];
const CLAUDE_JSON: &str = ".claude.json";

/// What the sandbox binds read-only for the worker part of a call: the global worker folders and,
/// with a worker login, the user's own CLI folders where the sandbox would otherwise leave them
/// writable. That is with the `[sandbox] home` `real`, and on Linux also with `hide-secrets` when
/// the call edits the shared checkout: the whole root is writable there, `~/.agents` is not
/// hidden, and a missing folder could be made. A private home does not show those folders.
pub(crate) fn worker_read_only(
    adapter: &str,
    room: &Room,
    config: &Config,
    role: &Resolved,
) -> Result<Vec<PathBuf>> {
    let mut paths: Vec<_> = worker_folders::global_dir().into_iter().collect();
    if config.worker_login().is_none() {
        return Ok(paths);
    }
    // As in `role_command_with`: an untrusted room doesn't choose the mode.
    let home = if role.trusted {
        crate::call_policy::sandbox_home(room.path())?.0
    } else {
        SandboxHome::HideSecrets
    };
    // As in `linux::native_workspace`.
    let writable_root = cfg!(target_os = "linux")
        && role.protection.isolated.is_none()
        && role.capabilities.scope() == roles::EditScope::Workspace;
    if home == SandboxHome::Real || (home == SandboxHome::HideSecrets && writable_root) {
        let settings = Settings::load(room.path())?;
        let sandbox = settings.sandbox_mode(config.agent(adapter), role.trusted);
        if writable_root
            && platform::effective_sandbox_mode(Some(role), sandbox) != SandboxMode::Off
        {
            reserve_cli_config(&config.home)?;
        }
        let own = CLI_CONFIG
            .into_iter()
            .map(|name| config.home.join(name))
            .chain(quota::primary_dir(adapter))
            .chain(config.account_dir(adapter))
            // One linked to `/dev/null` has nothing to protect, and can't be mounted.
            .filter(|path| !platform::is_device(path));
        paths.extend(own);
    }
    Ok(paths)
}

/// Makes the user's own CLI folders and `~/.claude.json` that are missing in `home`, for a sandbox
/// with a writable root. A mount needs something to cover, and bubblewrap would make it on the
/// host itself, with an empty `.claude.json` that is not valid JSON. Existing ones never change.
fn reserve_cli_config(home: &Path) -> Result<()> {
    for name in CLI_CONFIG {
        let path = home.join(name);
        let made = if name == CLAUDE_JSON {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            roomia_platform::fs::create_private(&mut options)
                .open(&path)
                .and_then(|mut file| std::io::Write::write_all(&mut file, b"{}\n"))
        } else {
            fs::create_dir(&path)
        };
        if let Err(error) = made
            && error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error).with_context(|| format!("cannot create {}", path.display()));
        }
        // The agent could make what a broken link points to.
        roomia_platform::fs::canonicalize(&path).with_context(|| {
            format!(
                "cannot keep {} read-only for the agent: it is a broken link",
                path.display()
            )
        })?;
    }
    Ok(())
}

/// Reads the quota of the call's account.
fn quota_reader(
    adapter: &str,
    room: &Room,
    config: &Config,
) -> impl Fn(DateTime<Utc>) -> Quota + use<> {
    let (adapter, home, room, dir, model) = (
        adapter.to_owned(),
        config.home.clone(),
        room.path().to_owned(),
        config.config_dir.clone(),
        config.effective_model(adapter),
    );
    let account = config.account_name(&adapter).to_owned();
    move |now| {
        let mut quota = match adapter.as_str() {
            "claude" => quota::read_claude_account(&home, &room, dir.as_deref(), now),
            "codex" => quota::read_codex_account(&home, dir.as_deref(), now),
            "agy" => quota::read_agy(&home, &room, now).for_model(model.as_deref()),
            _ => unreachable!("unsupported quota limits"),
        };
        quota.agent.clone_from(&account);
        quota
    }
}

/// Starts the watch that stops the call at the quota share of its account. Claude and Codex
/// update their readings during calls; agy can only use externally refreshed ones.
fn watch_share(
    adapter: &str,
    room: &Room,
    config: &Config,
    settings: &Settings,
    baseline: Option<&Quota>,
    checked_at: DateTime<Utc>,
) -> Option<crate::share_watch::Guard> {
    if !matches!(adapter, "claude" | "codex" | "agy") {
        return None;
    }
    let read = quota_reader(adapter, room, config);
    let path = room.path().to_owned();
    let dir = config.config_dir.clone();
    let account = config.account_name(adapter).to_owned();
    let adapter = adapter.to_owned();
    let settings = settings.clone();
    let limits = move || {
        settings.account_limits(
            &path,
            &adapter,
            &account,
            dir.as_deref(),
            &Budgets::load(Some(&path)),
        )
    };
    let first = limits();
    Some(crate::share_watch::start(
        Box::new(move |now| read(now).with_limits(limits())),
        first,
        baseline,
        checked_at,
        Instant::now() + crate::share_watch::INTERVAL,
    ))
}

fn run_call(
    adapter: &str,
    room: &Room,
    config: &Config,
    prompt: &str,
    mut run: impl FnMut(&Room, &Config, &Resolved, &mut SessionRun, &str) -> Result<Turn>,
    worktree: &mut Option<Worktree>,
) -> Result<(Turn, Option<String>)> {
    let jobs = Jobs::new(room);
    let routing = room.ensure_routing_config()?;
    let paths = [room.path().join("room.toml"), routing];
    let revision = || {
        paths
            .iter()
            .map(fs::read)
            .collect::<std::io::Result<Vec<_>>>()
    };
    let configured = revision()?;
    let policy = RoomPolicy::load(room.path())?;
    let role_policy = roles::Policy::load(room)?;
    let settings = Settings::load(room.path())?;
    let agent = config.agent(adapter);
    anyhow::ensure!(
        crate::route::valid_agent_name(agent)
            && settings.adapter(agent).is_none_or(|value| value == adapter),
        "invalid instance {agent} for adapter {adapter}"
    );
    let mut role = settings.resolve_adapter_role(
        room,
        &role_policy,
        agent,
        adapter,
        config.role.as_deref(),
        config.role_approved,
    )?;
    if let Some(reason) = crate::contract::role_refusal(adapter, role.role) {
        bail!("{reason}");
    }
    let mut config = config.clone();
    if !role_policy.trusted {
        // A queued call may have been configured before trust or account state changed.
        if let Some(dir) = &config.config_dir {
            crate::instances::require_account_dir(adapter, config.account_name(adapter), dir)?;
        }
        config.args.clear();
    }
    if config.read_only {
        role.capabilities.restrict_to_read_only();
    }
    config.apply_role(adapter, &role.name, &role.capabilities)?;
    worker_folders::bind(&mut config, adapter, role.role, room, role_policy.trusted)?;
    // A `from_saved` job without saved work is refused before the call waits for a chair:
    // waiting cannot give it saved work, and every chair may be held by finished jobs.
    if let Some(parent) = config.from_saved.as_deref() {
        jobs.saved_start(room, parent)?;
    }
    let Some(job) = jobs::current_id() else {
        return jobs
            .run_sync(
                adapter,
                &config,
                prompt,
                |_| call(adapter, room, &config, prompt, run),
                |turn| turn.result(adapter, &config),
            )
            .map(|turn| (turn, None));
    };
    jobs.attempt(&job, adapter, &config)?;
    let revising = REVIEW_REVISION.with_borrow(|current| current.as_deref() == Some(&job));
    if revising {
        *worktree = Some(Worktree::load(room, &job)?);
    }
    let conflict_checkout = CONFLICT_CHECKOUT
        .with_borrow(Clone::clone)
        .map(|id| Worktree::load(room, &id))
        .transpose()?;
    let resolving = conflict_checkout.is_some();
    // Fresh calls of one agent run side by side and only share the agent lock. A call that
    // continues a stored session holds the session lock for its whole run, so two calls never
    // resume one session, and takes the agent lock alone until it has picked that session, so
    // it never picks one a running call is still writing.
    let continues = config.sessions.continuation != Continue::Latest(false);
    let _session_lock = continues
        .then(|| call_lock(room, &format!(".{agent}.session.lock"), Access::Exclusive))
        .transpose()?;
    let agent_lock = call_lock(
        room,
        &format!(".{agent}.lock"),
        if continues {
            Access::Exclusive
        } else {
            Access::Shared
        },
    )?;
    let capabilities = &role.capabilities;
    // Adapters enforce the resolved scope. Even deliverables-only roles can write to
    // workspace/deliverables, which other writers can also edit.
    let scope = capabilities.scope();
    anyhow::ensure!(
        !resolving || scope == roles::EditScope::Workspace,
        "the {} role cannot edit files in the conflict checkout",
        role.name
    );
    let can_commit = capabilities.can.contains(&roles::Action::Commit);
    let writes_workspace = scope != roles::EditScope::ReadOnly || can_commit;
    let mut fallback_warning = None;
    // `from_saved` (C13): the checkout starts from another job's saved work, or the call is
    // refused; it never falls back to a clean checkout.
    let saved = config
        .from_saved
        .as_deref()
        .map(|parent| jobs.saved_start(room, parent))
        .transpose()?;
    // Worktrees are on by default. Falling back to the shared checkout (no Git, submodules, a
    // detached HEAD...) is only reported when the call or room.toml asked for a worktree.
    let requested = config.worktree.or(policy.worktrees);
    if !resolving
        && !revising
        && scope != roles::EditScope::Deliverables
        && writes_workspace
        && requested.unwrap_or(policy.worktrees())
    {
        jobs::update_cli(|cli| *cli = Default::default());
        let unavailable = match worktree_unavailable(room)? {
            Some(reason) => Some(reason),
            None => {
                // Only a fresh call starts from the pending work on its files (#350): saved work
                // has its own start, and a continued session starts from the room branch.
                let parents = if saved.is_some() || continues {
                    Vec::new()
                } else {
                    jobs.pin_parents(room, &job).unwrap_or_else(|error| {
                        eprintln!("roomia: could not look for pending work: {error:#}");
                        Vec::new()
                    })
                };
                match Worktree::create_with(room, &job, saved.as_ref(), &parents) {
                    Ok(created) => {
                        let used = created.parents().to_vec();
                        *worktree = Some(created);
                        jobs.record_parents(&job, &used)?;
                        if used.is_empty()
                            && let Some(parent) = parents.first()
                        {
                            jobs.append_warning(
                                &job,
                                format!(
                                    "the job started from the room branch without the pending \
                                     work of job {} on its files: it landed meanwhile or does \
                                     not merge cleanly",
                                    parent.job
                                ),
                            )?;
                        }
                        None
                    }
                    // The leader can change the checkout between checking it and creating the
                    // worktree.
                    Err(error) => match worktree_unavailable(room)? {
                        Some(reason) if saved.is_none() => Some(reason),
                        _ => return Err(error),
                    },
                }
            }
        };
        fallback_warning = unavailable
            .filter(|_| requested.is_some())
            .map(|reason| format!("worktree unavailable: {reason}; used the shared checkout"));
    }
    // The job was queued expecting its own checkout and writes the room's after all: later jobs
    // on its files wait for it.
    if writes_workspace && worktree.is_none() && !resolving {
        jobs.record_shared_checkout(&job)?;
    }
    if let Some(saved) = &saved {
        anyhow::ensure!(
            worktree.is_some(),
            "from_saved needs a job checkout, and this call runs without one; the saved work of \
             job {} stays on its branch",
            saved.job
        );
    }
    if let Some(worktree) = &worktree {
        jobs.record_workspace_warning(&job, Some(worktree.recovery()))?;
    }
    let saved_line = match (&saved, &config.sessions.continuation) {
        (Some(saved), _) => {
            let work = jobs.record_from_saved(&job, &saved.job)?;
            let mut files: Vec<&str> = work.files.iter().take(20).map(String::as_str).collect();
            let more = work.files.len().saturating_sub(files.len());
            let more_text = format!("{more} more");
            if more > 0 {
                files.push(&more_text);
            }
            Some(format!(
                "Your checkout starts from the saved work of job {}: {}, {}.",
                saved.job,
                if files.is_empty() {
                    "no files".to_owned()
                } else {
                    files.join(", ")
                },
                work.diff_stat
            ))
        }
        (None, Continue::Job(parent)) if !resolving => jobs.unused_saved_work(parent),
        _ => None,
    };
    let workspace = (writes_workspace && worktree.is_none() && !resolving)
        .then(|| {
            let access = settings.role_access(agent, &policy, &role_policy, &role);
            Workspace::lock_for_job(room, access, &jobs, &job)
        })
        .transpose()?;
    if workspace.is_none() {
        jobs.start_workspace_run(&job)?;
    }
    anyhow::ensure!(
        configured == revision()? && role.trusted == crate::trust::is_trusted(room)?,
        "room settings or trust changed while waiting for the workspace; retry the call"
    );
    let limits = settings.account_limits(
        room.path(),
        adapter,
        config.account_name(adapter),
        config.config_dir.as_deref(),
        &Budgets::load(Some(room.path())),
    );
    limits.validate(config.account_name(adapter))?;
    let read_quota = quota_reader(adapter, room, &config);
    let measured = matches!(adapter, "claude" | "codex");
    let options = &config.sessions;
    let costs = if options.continuation == Continue::Latest(false) {
        Vec::new()
    } else {
        room.costs()?
    };
    let resume = resolve_resume_session(&jobs, agent, adapter, &config, &costs)?;
    if continues {
        // The session is picked and its lock held: fresh calls of this agent may start again.
        drop(agent_lock);
    }
    let account_dir = config.account_dir(adapter);
    let previous = || {
        costs.iter().rev().filter(|entry| {
            config.cost_agent(adapter, entry)
                && resume.as_deref() == Some(entry.session.as_str())
                && jobs.cost_matches_account(entry.job.as_deref(), account_dir.as_deref())
        })
    };
    let mut note: Option<String> = None;
    if resolving {
        note = Some("merge conflict resolution".into());
    } else if revising {
        note = Some("leader review revision".into());
    }
    let mut session = SessionRun::default();
    let resume_adapter = if revising && adapter == "local" {
        "opencode"
    } else {
        adapter
    };
    if (resolving || revising)
        && let Some(session) = &resume
        && let Some(reason) =
            crate::check::cannot_resume(resume_adapter, session, capabilities.session_continue)
    {
        bail!("{reason}");
    }
    let other_login = resume
        .as_deref()
        .map(|session| login_changed(&jobs, adapter, &config, session))
        .transpose()?
        .unwrap_or(false);
    anyhow::ensure!(
        !(other_login && (resolving || revising)),
        "the session of this job was saved under another login folder of its account, and its CLI \
         cannot resume it from this one"
    );
    let worktree = conflict_checkout.as_ref().or(worktree.as_ref());
    let isolated_room = if let Some(worktree) = worktree {
        role.protection.use_worktree(worktree);
        Some(room.in_worktree(&worktree.path))
    } else {
        None
    };
    let task = prompt;
    let mut prompt_parts = jobs.prompt_parts(&job, prompt)?;
    let run_room = isolated_room.as_ref().unwrap_or(room);
    let project = room.workspace();
    let vault = Vault::at(room.path(), &project).fenced(room.fence());
    let report = (!resolving)
        .then(|| report_form(&config, &policy, &vault))
        .flatten();
    // The fixed parts of the prompt live in the built-in role instructions (#384); a call that
    // got one of those files does not get them repeated here. A custom, missing or `default`
    // file keeps them, since its text does not carry them.
    let builtin = worker_folders::builtin_role(config.worker.as_ref());
    let builtin_writing =
        matches!(builtin, Some(roles::Role::Contributor | roles::Role::Operator));
    let mut prompt = workspace_prompt(
        run_room,
        prompt,
        config.prompt,
        policy.notes_path.as_deref(),
        report.is_some(),
        builtin.is_none(),
    )?;
    record_prompt_append(
        &mut prompt_parts,
        task.len(),
        &prompt,
        "call_options",
        "room",
    );
    if worktree.is_some() && !resolving && !builtin_writing {
        let start = prompt.len();
        prompt.to_mut().push_str("\n\nThis checkout is reserved for your chair. Work here and put any deliverables here. Roomia saves and merges your changes after the call: edits to tracked files, and new files inside the paths the call declared (`paths`, or access edit and move; end a folder with /). Any other new file holds the merge until the leader reviews it, so name the new files in your reply and remove your scratch files.");
        if vault.exists() && !config.read_only {
            prompt.to_mut().push_str(&format!(
                " Optional: to rewrite a vault note in full, put it in {}/<note name>.md; it is checked and filed after the merge.",
                crate::workspace::OUTBOX
            ));
        }
        record_prompt_append(&mut prompt_parts, start, &prompt, "worktree", "roomia");
    }
    if let Some(line) = &saved_line {
        let start = prompt.len();
        prompt.to_mut().push_str("\n\n");
        prompt.to_mut().push_str(line);
        record_prompt_append(&mut prompt_parts, start, &prompt, "saved_work", "job");
    }
    if let Some(worktree) = worktree.filter(|_| !resolving && !revising)
        && !worktree.parents().is_empty()
    {
        let start = prompt.len();
        let pending: Vec<String> = worktree
            .parents()
            .iter()
            .map(|parent| format!("job {} at commit {}", parent.job, parent.commit))
            .collect();
        prompt.to_mut().push_str(&format!(
            "\n\nYour checkout starts from the room branch plus work on your files that is not on it yet: {}. Build on it and do not undo it. Your own change lands only after that work landed.",
            pending.join(", ")
        ));
        record_prompt_append(&mut prompt_parts, start, &prompt, "pending_work", "room");
    }
    let last_context = previous().find_map(|entry| entry.metrics.context_end);
    let mut fresh_warning = None;
    if other_login {
        fresh_warning = Some(worker_folders::LOGIN_CHANGED.to_owned());
    } else if options.max_context > 0 && last_context.is_some_and(|size| size > options.max_context)
    {
        let compact_available = options.on_max_context == OnMaxContext::Compact
            && can_compact(room, adapter, options.max_context, &config);
        if let Some(fresh) = check_max_context(last_context, options, compact_available) {
            jobs.record_fresh_session(&job, fresh.fresh)?;
            fresh_warning = Some(fresh.warning());
        } else {
            session.compact = Some(options.max_context);
            session.resume.clone_from(&resume);
        }
    } else {
        session.resume.clone_from(&resume);
    }
    if let Some(warning) = fresh_warning {
        note = Some(note.map_or_else(|| warning.clone(), |note| format!("{note} {warning}")));
        jobs.append_warning(&job, warning)?;
        if let Some((id, previous_session)) =
            previous().find_map(|entry| Some((entry.job.as_deref()?, entry.session.as_str())))
        {
            let summary = jobs.previous_task(id, previous_session)?;
            let prefix = format!("{summary}\n\nCurrent task\n");
            prepend_prompt_part(&mut prompt_parts, prefix.len(), "previous_session", "job");
            prompt = format!("{prefix}{prompt}").into();
        }
    }
    let marker = room.path().join(format!(".{agent}.interrupted"));
    let interrupted = read_interrupted(&marker)?;
    let had_interruption = session
        .resume
        .as_ref()
        .is_some_and(|id| interrupted.contains(id));
    let prompt = if had_interruption {
        let prefix = "Your previous request was cancelled before it finished; ignore it unless this message repeats it.\n";
        prepend_prompt_part(&mut prompt_parts, prefix.len(), "interruption", "roomia");
        format!("{prefix}{prompt}").into()
    } else {
        prompt
    };
    let worktree_before = worktree.map(Worktree::snapshot).transpose()?;
    let forecast = if measured && !limits.is_empty() {
        jobs.quota_history()?.forecast(adapter, &config)
    } else {
        Default::default()
    };
    // Wait until session and workspace preparation are done to take the preflight reading.
    let quota = (measured || !limits.is_empty())
        .then(|| read_quota(Utc::now()).with_limits(limits.clone()));
    let quota_checked_at = Utc::now();
    if let Some(quota) = &quota {
        let check = quota.check_gate(
            forecast.for_dispatch(config.override_quota_prediction),
            quota_checked_at,
        );
        let check = check.and_then(|ask| unattended_ask(quota, ask, config.quota_approved));
        if let Some(warning) = quota.limits.warning() {
            jobs.append_warning(&job, warning.to_owned())?;
        }
        check?;
    }
    let quota_attempt = quota.as_ref().filter(|_| measured).map(|quota| {
        crate::action_cost::QuotaAttempt::start(
            adapter,
            &config,
            quota,
            quota_checked_at,
            Utc::now(),
        )
    });
    if let Some(attempt) = &quota_attempt {
        // Bookkeeping only: a failed write must not fail the job.
        let _ = jobs.record_quota_attempt(&job, attempt.clone());
    }
    let workspace_call = workspace
        .as_ref()
        .map(|workspace| workspace.start(room, &job))
        .transpose()?;
    let mut prompt = prompt;
    if !resolving
        && let Some(prepared) = jobs.prepare_vault(
            &job,
            &vault,
            task,
            worktree.map(Worktree::base),
            scope != roles::EditScope::ReadOnly,
            report.is_some(),
        )?
    {
        if !prepared.pointers.block.is_empty() {
            let start = prompt.len();
            prompt.to_mut().push_str("\n\n");
            prompt.to_mut().push_str(&prepared.pointers.block);
            record_prompt_append(&mut prompt_parts, start, &prompt, "vault_pointers", "vault");
        }
        if report.is_none()
            && let Some(draft) = prepared.draft
        {
            let sep = if prepared.pointers.block.is_empty() {
                "\n\n"
            } else {
                "\n"
            };
            // A long job always leaves a short report; a short one only notes surprises.
            let ask = if policy.requires_short_report(config.estimate) {
                "before you finish, write a short report there in the vault note format: what you \
                 changed and why, traps you hit, what the next agent should know, 3-10 lines; do \
                 not leave it empty on a job this size"
            } else {
                "fill only if you learned something; empty is normal"
            };
            let start = prompt.len();
            prompt
                .to_mut()
                .push_str(&format!("{sep}Draft: {} ({ask})", draft.display()));
            record_prompt_append(&mut prompt_parts, start, &prompt, "vault_draft", "vault");
        }
    }
    // Facts come from stored claims alone, so they do not depend on the wiki.
    if !resolving {
        let checkout = run_room.workspace();
        let declared = jobs.declared_paths(&job);
        match vault.select_facts(&checkout, task, &declared) {
            Ok(selection) if !selection.text.is_empty() => {
                let start = prompt.len();
                prompt.to_mut().push_str("\n\n");
                prompt.to_mut().push_str(&selection.text);
                record_prompt_append(&mut prompt_parts, start, &prompt, "stored_facts", "vault");
            }
            Ok(_) => {}
            Err(error) => jobs.append_warning(&job, format!("no facts given: {error:#}"))?,
        }
    }
    // The checks the merge queue runs on this job's work, so the agent does not run them
    // itself. The gate resolves its commands from the paths that changed; the call only knows
    // the paths it declared, which is the closest plan available before the work exists.
    if !resolving && writes_workspace {
        let mut changed: Vec<PathBuf> = jobs
            .declared_paths(&job)
            .iter()
            .map(PathBuf::from)
            .collect();
        if let Some(access) = jobs.declared_access(&job) {
            changed.extend(
                access
                    .edit
                    .iter()
                    .chain(&access.moved)
                    .chain(&access.shared)
                    .map(PathBuf::from),
            );
        }
        if let Some(block) =
            gate_commands_block(room, &policy, &run_room.workspace(), &changed, builtin_writing)
        {
            let start = prompt.len();
            prompt.to_mut().push_str("\n\n");
            prompt.to_mut().push_str(&block);
            record_prompt_append(
                &mut prompt_parts,
                start,
                &prompt,
                "automatic_gate",
                "roomia",
            );
        }
    }
    // A round that resumes the job's own session has them in that session already.
    if !((resolving || revising) && session.resume.is_some())
        && let Some(text) = worker_folders::prompt_text(adapter, &config)?
    {
        let start = prompt.len();
        prompt.to_mut().push_str("\n\n");
        prompt.to_mut().push_str(&text);
        record_prompt_append(
            &mut prompt_parts,
            start,
            &prompt,
            "role_instructions",
            "roomia",
        );
    }
    let report_requested = report.is_some();
    if let Some(form) = report {
        // The report replaces the Draft line, the verification line and the footer. With the
        // built-in role instructions the prompt keeps only the per-job form; their text holds
        // the shape (#384). Any other instructions file keeps the whole suffix, so a replaced
        // role file does not leave the reply without the format the vault parses.
        let start = prompt.len();
        prompt.to_mut().push_str("\n\n");
        if builtin.is_some() {
            prompt
                .to_mut()
                .push_str(&form.selector(config.prompt.reply_lines));
        } else {
            prompt
                .to_mut()
                .push_str(&form.suffix(config.prompt.reply_lines));
            if writes_workspace {
                prompt.to_mut().push_str(JOB_FACTS);
            }
        }
        record_prompt_append(&mut prompt_parts, start, &prompt, "report", "roomia");
    }
    if config.prompt.notes != Notes::None
        || config.prompt.reply_lines > 0
        || report.is_some()
        || config.read_only
        || worktree.is_some()
    {
        let start = prompt.len();
        prompt.to_mut().push_str("\n\n");
        prompt.to_mut().push_str(&capabilities_footer(
            &role.name,
            writes_workspace,
            worktree.is_some(),
            report.is_some(),
        ));
        record_prompt_append(&mut prompt_parts, start, &prompt, "capabilities", "roomia");
    }
    jobs.record_prompt_parts(&job, prompt_parts)?;
    jobs::update_cli(|cli| *cli = Default::default());
    if scope == roles::EditScope::Workspace || role.capabilities.room_writes {
        role.protection.reserve_worker_folders()?;
    }
    let read_only = worker_read_only(adapter, room, &config, &role)?;
    role.protection.keep_read_only(read_only);
    // Only the CLI needs the options of the worker folder, built for the checkout it runs in.
    let mut call_config = config.clone();
    worker_folders::prepare(
        &mut call_config,
        adapter,
        &run_room.workspace(),
        role.trusted,
    )?;
    let before = Audit::capture(&role)?;
    let read_only_call = (!writes_workspace)
        .then(|| workspace::ReadOnlyCall::start(room))
        .transpose()?;
    let deliverables_before = activity::DeliverablesBeforeCall::capture(
        run_room.workspace(),
        role.protection.delivery_dirs(),
    );
    let started = Instant::now();
    let started_at = SystemTime::now();
    session.save_to = Some((Jobs::new(room), job.clone()));
    let mut result = {
        let _watch = writes_workspace.then(|| activity::watch_room(run_room));
        let _share = watch_share(
            adapter,
            room,
            &config,
            &settings,
            quota.as_ref(),
            quota_checked_at,
        );
        role.protection.clear_room_read_only();
        run(run_room, &call_config, &role, &mut session, &prompt)
            .map_err(|error| explain_timeout(agent, error))
    };
    let seconds = started.elapsed().as_secs_f64();
    if let Some(mut attempt) = quota_attempt {
        let finished = Utc::now();
        attempt.finish(&read_quota(finished), finished);
        let _ = jobs.record_quota_attempt(&job, attempt);
    }
    if result
        .as_ref()
        .is_err_and(|error| provider_refusal(error).is_some())
    {
        jobs.record_limit_hit(&job)?;
    }
    let report = if let Some((worktree, before)) = worktree.zip(worktree_before.as_ref()) {
        worktree.report(before)
    } else if let Some(call) = workspace_call {
        call.finish()
    } else if let Some(call) = read_only_call {
        call.finish()
    } else {
        Ok(workspace::Report::read_only())
    }
    .map(|mut report| {
        if let Some(fallback) = fallback_warning {
            report.warning = Some(match report.warning {
                Some(warning) => format!("{fallback}\n{warning}"),
                None => fallback,
            });
        }
        report
    });
    if let Ok(turn) = &mut result {
        anyhow::ensure!(
            !revising || resume.as_deref() == Some(turn.session_id.as_str()),
            "the agent did not resume the original job session"
        );
        jobs.save_reply(&job, &turn.text)?;
        record_shell(&jobs, &job, turn);
        if let Ok(report) = &report {
            turn.warning = report.warning.clone().map(|warning| TurnReport {
                warning: Some(warning),
                merge: None,
            });
        }
        if let Some(cost_note) = &turn.cost_note {
            note = Some(match note.take() {
                Some(existing) => format!("{existing} {cost_note}"),
                None => cost_note.clone(),
            });
        }
    }
    let (mut report, report_error) = match report {
        Ok(report) => (Some(report), None),
        Err(error) => (None, Some(error)),
    };
    let violation = if let Some(report) = &mut report {
        let after = Audit::capture(&role)?;
        before.exclude_room_writes(&after, &role, report);
        before.violation(&after, &role, report)
    } else {
        None
    };
    if let Some(report) = &mut report {
        if !writes_workspace {
            // Interns use the comparison for the audit. Their results and retries
            // have always excluded workspace changes observed during the call.
            *report = workspace::Report::read_only();
        }
        jobs.record_vault_changes(&job, &vault, &run_room.workspace(), report)?;
    }
    if let Some(warning) = report.as_ref().and_then(|report| report.warning.as_ref()) {
        jobs.append_warning(&job, warning.clone())?;
    }
    let left_behind = || {
        writes_workspace
            .then(|| {
                activity::failure_note(
                    run_room,
                    report.as_ref().and_then(|report| report.changes.as_deref()),
                    started_at,
                )
            })
            .flatten()
    };
    // Any failure can leave work on disk: a timeout, a stop at the quota share, or the CLI
    // dying on the provider's 429 halfway through.
    let failure_note = result.is_err().then(left_behind).flatten();
    if let Some(note) = &failure_note
        && let Err(error) = result
    {
        result = Err(error.context(note.clone()));
    }
    let cancelled = if jobs::cancellable() {
        jobs::check_cancelled()
    } else {
        Ok(())
    };
    let measurement = if let Ok(turn) = &mut result {
        turn.seconds = seconds;
        if let Some(totals) = turn.session_totals {
            let baseline = previous().find_map(|entry| {
                entry
                    .session_totals
                    .or_else(|| entry.job.is_none().then(|| entry.usage()))
            });
            if let Some(measured) = session
                .measured
                .filter(|sample| sample.totals == Some(totals))
            {
                turn.usage = measured.usage;
            } else if session.resume.as_deref() == Some(turn.session_id.as_str())
                && let Some(baseline) = baseline
            {
                turn.usage = totals.since(baseline);
            }
        }
        Some(MeasuredUsage {
            usage: turn.usage,
            totals: turn.session_totals,
            metrics: turn.metrics,
        })
    } else {
        session.measured
    };
    // Passing the role's soft token threshold is normal for a large job that works; it is
    // only worth saying when the job also failed. Past the hard cap the violation says it.
    if let Some(measurement) = &measurement
        && role.check_usage(measurement.usage).is_ok()
        && let Some(warning) = role.usage_warning(measurement.usage)
        && result.is_err()
    {
        jobs.append_warning(&job, warning.clone())?;
        eprintln!("Warning: {warning}");
    }
    let session_id = result
        .as_ref()
        .ok()
        .map(|turn| turn.session_id.as_str())
        .or(session.observed.as_deref())
        .or(session.resume.as_deref());
    // Past the role's hard token cap roomia stops the job and saves its work (C13): a stop at a
    // limit, not a scope violation. The adapters' own mid-run check ends the run with the same
    // error.
    let hard_cap = measurement
        .as_ref()
        .and_then(|measurement| role.check_usage(measurement.usage).err())
        .or_else(|| {
            result
                .as_ref()
                .err()
                .and_then(|error| error.downcast_ref::<roles::HardCapReached>().cloned())
        });
    let used_tokens = measurement
        .as_ref()
        .map_or(0, |measurement| roles::weighted_tokens(measurement.usage));
    let (unchanged, changes, warning) = match report {
        Some(report) => (report.unchanged, report.changes, report.warning),
        None => (false, None, None),
    };
    let did_work = changes
        .as_deref()
        .is_some_and(|changes| !changes.trim().is_empty());
    if session_id.is_some() || changes.is_some() || warning.is_some() || violation.is_some() {
        jobs.record_call(
            &job,
            session_id,
            changes,
            warning.or_else(|| worktree.map(Worktree::recovery)),
            violation.clone(),
        )?;
    }
    if let Some(id) = session_id {
        if cancelled.is_err()
            || hard_cap.is_some()
            || result.as_ref().is_err_and(|err| {
                err.is::<CallTimeout>()
                    || err.is::<crate::share_watch::ShareReached>()
                    || provider_refusal(err).is_some()
            })
        {
            mark_interrupted(room, &marker, id, true)?;
        } else if result.is_ok() && had_interruption {
            mark_interrupted(room, &marker, id, false)?;
        }
        if result.is_ok() || session.observed.is_some() {
            room.set_session(agent, id)?;
        }
        if let Some(measurement) = measurement {
            room.log_cost(CostEntry {
                time: Utc::now(),
                agent: agent.into(),
                account: config.account.clone(),
                role: Some(role.name.clone()),
                model: config.effective_model(adapter),
                effort: config.effort,
                note,
                input_tokens: measurement.usage.input_tokens,
                cached_tokens: measurement.usage.cached_tokens,
                output_tokens: measurement.usage.output_tokens,
                seconds,
                session: id.into(),
                job: Some(job.clone()),
                metrics: measurement.metrics,
                session_totals: measurement.totals,
            })?;
        }
    }
    if let Some(error) = report_error {
        return Err(error);
    }
    if let Some(violation) = violation {
        bail!("{violation}");
    }
    cancelled?;
    let stopped = StoppedRun {
        room,
        jobs: &jobs,
        job: &job,
        worktree: if resolving { None } else { worktree },
        account: config.account_name(adapter),
        tokens: used_tokens,
        seconds,
    };
    if let Some(cap) = hard_cap {
        return Err(stopped.stop(cap.into(), did_work, deliverables_before.kept_changes()));
    }
    let result = match result {
        Err(error) => Err(stopped.stop(error, did_work, None)),
        ok => ok,
    };
    if let Some(error) = session.bookkeeping_error {
        return Err(error);
    }
    jobs::take_log_error()?;
    if resolving {
        return result.map(|turn| (turn, None));
    }
    let keep_facts = |turn: &Turn, head: Option<&str>| {
        if writes_workspace
            && report_requested
            && let Err(error) = jobs.keep_job_facts(&job, &turn.text, head)
        {
            eprintln!("Warning: could not save facts of job {job}: {error:#}");
        }
    };
    if let Some(worktree) = worktree {
        let turn = result?;
        let head = seal_turn(room, &jobs, &job, &vault, worktree, &turn)?;
        keep_facts(&turn, Some(&head));
        jobs.save_merge_result(&job, turn.result(adapter, &config))?;
        return Ok((turn, Some(head)));
    }
    if let Err(error) = &result {
        let refused = error.is::<crate::adapters::local::LocalPowerUnavailable>()
            || provider_refusal(error).is_some();
        jobs::update_cli(|cli| {
            let can_retry =
                if let Some(limit) = error.downcast_ref::<crate::adapters::opencode::FreeLimit>() {
                    limit.before_work && !cli.replied
                } else {
                    !cli.succeeded && (!cli.spawned || !cli.replied || refused)
                };
            cli.retry_safe = unchanged
                && failure_note.is_none()
                && can_retry
                && !error.is::<crate::share_watch::ShareReached>();
        });
    }
    result.map(|turn| {
        keep_facts(&turn, None);
        (turn, None)
    })
}

/// Moves the notes the agent left in the checkout's outbox into the vault drafts right before
/// a seal (see `vault/outbox.rs`). A failure only warns: the outbox stays excluded from Git.
fn harvest_outbox(vault: &Vault, job: &str, worktree: &Worktree) {
    if let Err(error) = vault.harvest_outbox(job, &worktree.path) {
        eprintln!("Warning: could not harvest the outbox of job {job}: {error:#}");
    }
}

/// The longest one `[merge] format` command may run.
const FORMAT_TIMEOUT: Duration = Duration::from_secs(60);

/// Runs the `[merge] format` commands in the checkout of `job` before its work is sealed (#377),
/// keeping only what they change in the job's own files. A command that cannot run, fails or
/// times out leaves a warning and the work as the agent left it. An error means the checkout
/// could not be put back, so nothing may be sealed.
fn format_checkout(room: &Room, jobs: &Jobs, job: &str, worktree: &Worktree) -> Result<()> {
    let warn = |text: String| {
        eprintln!("Warning: {text}");
        if let Err(error) = jobs.append_warning(job, text) {
            eprintln!("Warning: could not record the warning of job {job}: {error:#}");
        }
    };
    let policy = match RoomPolicy::load(room.path()) {
        Ok(policy) => policy,
        Err(error) => {
            warn(format!(
                "`[merge] format` did not run: {}",
                first_line(&format!("{error:#}"))
            ));
            return Ok(());
        }
    };
    let commands = &policy.merge.format;
    // An approved commit lands exactly as reviewed; a revert is roomia's own commit. A checkout
    // that fails the tamper checks is left to the seal, which reports it.
    if commands.is_empty()
        || jobs.is_revert(job)
        || jobs.review_approved_at(job).is_some()
        || worktree.verify_git().is_err()
    {
        return Ok(());
    }
    let not_run = |reason: String| {
        format!(
            "`[merge] format` command `{}` did not run: {reason}",
            commands[0]
        )
    };
    let before = match worktree.before_format() {
        Ok(Some(before)) => before,
        Ok(None) => return Ok(()),
        Err(error) => {
            warn(not_run(first_line(&format!("{error:#}"))));
            return Ok(());
        }
    };
    // The same trust, sandbox and environment as the gate's test commands.
    if !crate::trust::is_trusted(room)? {
        warn(not_run(crate::trust::notice(room)));
        return Ok(());
    }
    let sandbox = if policy.merge.sandbox_tests {
        match platform::test_sandbox(room, &worktree.path) {
            Ok(sandbox) => Some(sandbox),
            Err(error) => {
                warn(not_run(first_line(&format!(
                    "test sandbox unavailable ({error:#})"
                ))));
                return Ok(());
            }
        }
    } else {
        None
    };
    let opts = test_runner::RunOpts {
        timeout: FORMAT_TIMEOUT,
        retry_failed: false,
        env: policy.tests.env.clone(),
        tail_lines: merge_queue::LOG_TAIL_LINES,
        gate_test_threads: policy.merge.gate_test_threads,
        ..Default::default()
    };
    let mut failure = None;
    for command in commands {
        let cmd = test_runner::TestCmd {
            folder: PathBuf::new(),
            command: command.clone(),
        };
        let run = test_runner::run_cancellable(
            &worktree.path,
            &[cmd],
            &opts,
            sandbox
                .as_ref()
                .map(|wrap| wrap as &dyn Fn(Command) -> Command),
            || jobs::cancellable() && jobs::check_cancelled().is_err(),
        );
        if !run.is_passed() {
            let error = match run.commands.first() {
                Some(ran) if ran.timed_out => {
                    format!("timed out after {} s", FORMAT_TIMEOUT.as_secs())
                }
                Some(ran) if !ran.excerpt.trim().is_empty() => first_line(&ran.excerpt),
                Some(ran) => ran
                    .status
                    .map_or_else(|| "failed".into(), |code| format!("exit {code}")),
                None => "cancelled".into(),
            };
            failure = Some(format!(
                "`[merge] format` command `{command}` failed, so the formatting was discarded: \
                 {error}"
            ));
            break;
        }
    }
    worktree
        .after_format(&before, failure.is_some())
        .context("could not restore the files after `[merge] format`")?;
    if let Some(failure) = failure {
        warn(failure);
    }
    Ok(())
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_owned()
}

/// Commits what the agent left in the checkout of `job` and shows it to the leader. Returns the
/// job head.
fn seal_turn(
    room: &Room,
    jobs: &Jobs,
    job: &str,
    vault: &Vault,
    worktree: &Worktree,
    turn: &Turn,
) -> Result<String> {
    let paths = jobs.declared_paths(job);
    harvest_outbox(vault, job, worktree);
    format_checkout(room, jobs, job, worktree).context(WorktreeSealFailed)?;
    let head = worktree.seal(job, &paths).context(WorktreeSealFailed)?;
    record_provisional(jobs, job, worktree, &turn.text, &head);
    Ok(head)
}

/// Lets the leader read what the agent left as soon as it stops, before the merge queue (#350).
/// A failure only warns: the job goes on to the queue either way.
fn record_provisional(jobs: &Jobs, job: &str, worktree: &Worktree, reply: &str, head: &str) {
    let base = worktree.review_base();
    let recorded = worktree
        .review_diff(base, head)
        .and_then(|diff| jobs.record_provisional(job, reply, base, head, &diff));
    if let Err(error) = recorded {
        eprintln!("Warning: could not save the provisional result of job {job}: {error:#}");
    }
}

/// A call that may have ended at a limit (C13): what [`StoppedRun::stop`] needs to save the
/// work and record the stop.
#[derive(Clone, Copy)]
struct StoppedRun<'a> {
    room: &'a Room,
    jobs: &'a Jobs,
    job: &'a str,
    worktree: Option<&'a Worktree>,
    account: &'a str,
    tokens: u64,
    seconds: f64,
}

impl StoppedRun<'_> {
    /// When `error` is a stop at a limit (a cap guard, a provider window after work, the hard
    /// token cap), saves the job's work in its checkout, records the `stop` and `work` records,
    /// and makes sure no other agent is tried in its place. Returns the error either way. A
    /// failed save is a warning: the checkout is kept, and the stop is still recorded.
    fn stop(
        &self,
        error: anyhow::Error,
        did_work: bool,
        deliverables: Option<String>,
    ) -> anyhow::Error {
        let Some(mut stop) = jobs::Stop::from_error(&error, self.account, did_work) else {
            return error;
        };
        jobs::update_cli(|cli| cli.retry_safe = false);
        let work =
            self.worktree
                .and_then(|worktree| match worktree.save_stop(self.room, self.job) {
                    Ok(mut work) => {
                        work.tokens = self.tokens;
                        work.seconds = self.seconds;
                        Some(work)
                    }
                    Err(save) => {
                        let _ = self.jobs.append_warning(
                            self.job,
                            format!("could not save the work of the stopped job: {save:#}"),
                        );
                        None
                    }
                });
        let error = if let Some(files) = &deliverables {
            error.context(format!(
                "Job stopped at the hard token cap with deliverables kept on disk ({files})"
            ))
        } else if stop.kind == jobs::StopKind::HardTokenCap
            && let Some(branch) = work.as_ref().and_then(|work| work.branch.as_deref())
        {
            error.context(format!(
                "Job stopped at the hard token cap with work saved on {branch}"
            ))
        } else {
            error
        };
        stop.kept_deliverables = deliverables;
        if let Err(record) = self.jobs.record_stop(self.job, stop, work) {
            return error.context(format!("could not record the stop: {record:#}"));
        }
        error
    }
}

/// What a fix round needs of the job whose tests failed in the merge queue.
struct FixCall<'a> {
    adapter: &'a str,
    agent: &'a str,
    room: &'a Room,
    run_room: &'a Room,
    config: &'a Config,
    role: &'a Resolved,
    jobs: &'a Jobs,
    job: &'a str,
    worktree: &'a Worktree,
    /// The checkout before the agent's first round, for the job's total changes.
    started: &'a crate::workspace_diff::WorkspaceDiff,
    vault: &'a Vault,
    marker: &'a Path,
    /// Starts the quota share watch for one fix round, as for the first round.
    watch: &'a dyn Fn() -> Option<crate::share_watch::Guard>,
}

/// The adapter call of [`fix_failed_merge`]: resumes the job's session with `prompt` alone,
/// without the text, the vault notes and the quota check of a new call, then seals the checkout
/// and saves the job's result.
fn fix_call(
    adapter: &str,
    room: &Room,
    config: &Config,
    prompt: &str,
    run: &mut impl FnMut(&Room, &Config, &Resolved, &mut SessionRun, &str) -> Result<Turn>,
    job: &str,
) -> Result<Turn> {
    let jobs = Jobs::new(room);
    let worktree = Worktree::load(room, job)?;
    let settings = Settings::load(room.path())?;
    let mut role = call_role(room, adapter, config)?;
    let mut config = config.clone();
    if !role.trusted {
        if let Some(dir) = &config.config_dir {
            crate::instances::require_account_dir(adapter, config.account_name(adapter), dir)?;
        }
        config.args.clear();
    }
    config.apply_role(adapter, &role.name, &role.capabilities)?;
    worker_folders::bind(&mut config, adapter, role.role, room, role.trusted)?;
    worker_folders::prepare(&mut config, adapter, &worktree.path, role.trusted)?;
    let agent = config.agent(adapter);
    // Shared: the fix rounds of other jobs resume other sessions and run side by side, while a
    // call that continues a stored session of this agent could pick this one.
    let _session_lock = call_lock(room, &format!(".{agent}.session.lock"), Access::Shared)?;
    let costs = room.costs()?;
    let session = jobs
        .session_job_with_costs(job, Some(agent), &costs)?
        .session;
    let totals = costs
        .iter()
        .rev()
        .filter(|entry| config.cost_agent(adapter, entry) && entry.session == session)
        .find_map(|entry| {
            entry
                .session_totals
                .or_else(|| entry.job.is_none().then(|| entry.usage()))
        });
    role.protection.use_worktree(&worktree);
    let read_only = worker_read_only(adapter, room, &config, &role)?;
    role.protection.keep_read_only(read_only);
    let run_room = room.in_worktree(&worktree.path);
    let vault = Vault::at(room.path(), &room.workspace()).fenced(room.fence());
    let call = FixCall {
        adapter,
        agent,
        room,
        run_room: &run_room,
        config: &config,
        role: &role,
        jobs: &jobs,
        job,
        worktree: &worktree,
        started: &worktree.started(),
        vault: &vault,
        marker: &room.path().join(format!(".{agent}.interrupted")),
        watch: &|| watch_share(adapter, room, &config, &settings, None, Utc::now()),
    };
    let before = jobs.saved_usage(job)?;
    let started = Instant::now();
    let turn = fix_round(&call, run, &session, totals, prompt).map_err(|error| {
        // A fix round past the hard token cap stops the job like the first round.
        let Some(round) = error
            .downcast_ref::<roles::HardCapReached>()
            .map(|cap| cap.tokens)
        else {
            return error;
        };
        StoppedRun {
            room,
            jobs: &jobs,
            job,
            worktree: Some(&worktree),
            account: config.account_name(adapter),
            tokens: roles::weighted_tokens(before).saturating_add(round),
            seconds: started.elapsed().as_secs_f64(),
        }
        .stop(error, true, None)
    })?;
    seal_turn(room, &jobs, job, &vault, &worktree, &turn)?;
    jobs.save_fix_result(job, turn.result(adapter, &config))?;
    Ok(turn)
}

/// One fix round: resumes the agent's session in its checkout with `prompt`, audited and
/// logged like a call of its own.
fn fix_round(
    call: &FixCall<'_>,
    run: &mut impl FnMut(&Room, &Config, &Resolved, &mut SessionRun, &str) -> Result<Turn>,
    session_id: &str,
    totals: Option<Usage>,
    prompt: &str,
) -> Result<Turn> {
    if jobs::cancellable() {
        jobs::check_cancelled()?;
    }
    let role = call.role;
    let audit = Audit::capture(role)?;
    let snapshot = call.worktree.snapshot()?;
    let mut session = SessionRun {
        resume: Some(session_id.to_owned()),
        save_to: Some((Jobs::new(call.room), call.job.to_owned())),
        ..SessionRun::default()
    };
    jobs::update_cli(|cli| *cli = Default::default());
    let started = Instant::now();
    let mut result = {
        let _watch = activity::watch_room(call.run_room);
        let _share = (call.watch)();
        role.protection.clear_room_read_only();
        run(call.run_room, call.config, role, &mut session, prompt)
            .map_err(|error| explain_timeout(call.agent, error))
    };
    let seconds = started.elapsed().as_secs_f64();
    let cancelled = if jobs::cancellable() {
        jobs::check_cancelled()
    } else {
        Ok(())
    };
    let round = call.worktree.report(&snapshot)?;
    let total = call.worktree.report(call.started)?;
    call.jobs
        .record_vault_changes(call.job, call.vault, &call.run_room.workspace(), &total)?;
    let violation = audit.violation(&Audit::capture(role)?, role, &round);
    if let Ok(turn) = &mut result {
        turn.seconds = seconds;
        if let Some(now) = turn.session_totals {
            if let Some(measured) = session.measured.filter(|sample| sample.totals == Some(now)) {
                turn.usage = measured.usage;
            } else if let Some(before) = totals {
                turn.usage = now.since(before);
            }
        }
    }
    let measurement = match &result {
        Ok(turn) => Some(MeasuredUsage {
            usage: turn.usage,
            totals: turn.session_totals,
            metrics: turn.metrics,
        }),
        Err(_) => session.measured,
    };
    // Past the hard token cap the round ends the job as a stop at a limit (C13), saved by the
    // caller; it is no violation.
    let hard_cap = measurement
        .as_ref()
        .and_then(|measurement| role.check_usage(measurement.usage).err());
    let id = result
        .as_ref()
        .ok()
        .map(|turn| turn.session_id.clone())
        .or_else(|| session.observed.clone())
        .unwrap_or_else(|| session_id.to_owned());
    call.jobs.record_call(
        call.job,
        Some(&id),
        total.changes,
        total.warning.or_else(|| Some(call.worktree.recovery())),
        violation.clone(),
    )?;
    if cancelled.is_err()
        || hard_cap.is_some()
        || result.as_ref().is_err_and(|error| {
            error.is::<CallTimeout>()
                || error.is::<crate::share_watch::ShareReached>()
                || provider_refusal(error).is_some()
                || error.is::<roles::HardCapReached>()
        })
    {
        mark_interrupted(call.room, call.marker, &id, true)?;
    }
    if result.is_ok() || session.observed.is_some() {
        call.room.set_session(call.agent, &id)?;
    }
    if let Some(measurement) = measurement {
        call.room.log_cost(CostEntry {
            time: Utc::now(),
            agent: call.agent.into(),
            account: call.config.account.clone(),
            role: Some(role.name.clone()),
            model: call.config.effective_model(call.adapter),
            effort: call.config.effort,
            note: Some("check fix round".into()),
            input_tokens: measurement.usage.input_tokens,
            cached_tokens: measurement.usage.cached_tokens,
            output_tokens: measurement.usage.output_tokens,
            seconds,
            session: id.clone(),
            job: Some(call.job.to_owned()),
            metrics: measurement.metrics,
            session_totals: measurement.totals,
        })?;
    }
    if let Some(violation) = violation {
        bail!("{violation}");
    }
    cancelled?;
    if let Some(cap) = hard_cap {
        return Err(cap.into());
    }
    let turn = result.context("the check fix round failed")?;
    call.jobs.save_reply(call.job, &turn.text)?;
    record_shell(call.jobs, call.job, &turn);
    if let Some(error) = session.bookkeeping_error {
        return Err(error);
    }
    jobs::take_log_error()?;
    Ok(turn)
}

/// Keeps the turn's shell commands outside the job's `expected_shell` on the job (#247). Record
/// only: a failure to write is dropped and never stops the job.
pub(crate) fn record_shell(jobs: &Jobs, job: &str, turn: &Turn) {
    if let Some(commands) = &turn.shell_commands {
        let _ = jobs.record_shell_commands(job, commands);
    }
}

pub(crate) fn json_lines(bytes: &[u8]) -> impl Iterator<Item = Value> + '_ {
    bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
}

/// The provider's own refusal, even when the job added recovery instructions.
/// Roomia quota gates and token caps have separate retry and recovery rules.
pub fn provider_refusal(error: &anyhow::Error) -> Option<&(dyn std::error::Error + 'static)> {
    use crate::adapters::{agy, claude, copilot, cursor, devin, opencode};
    error.chain().find(|cause| {
        cause.is::<opencode::FreeLimit>()
            || cause.is::<claude::QuotaRefused>()
            || cause.is::<agy::QuotaRefused>()
            || cause.is::<copilot::QuotaRefused>()
            || cause.is::<cursor::QuotaRefused>()
            || cause.is::<devin::QuotaRefused>()
    })
}

fn explain_timeout(agent: &str, error: anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<CallTimeout>() {
        Some(CallTimeout::Idle(_)) => error.context(format!(
            "{agent} stalled with no output or watched file changes. Check the job log before raising the idle timeout"
        )),
        Some(CallTimeout::Hard(_)) => error.context(format!(
            "{agent} reached the wall time limit. Split the task before retrying"
        )),
        None => error,
    }
}

pub(crate) fn turn(session: Option<&str>, text: Option<&str>, usage: Usage) -> Result<Turn> {
    Ok(Turn {
        session_id: session
            .filter(|id| !id.trim().is_empty())
            .context("CLI did not return a session ID")?
            .into(),
        text: text
            .filter(|text| !text.trim().is_empty())
            .context("CLI did not return a reply")?
            .into(),
        usage,
        seconds: 0.0,
        metrics: CallMetrics::default(),
        session_totals: None,
        warning: None,
        verification_denials: Vec::new(),
        worktree_merge_blocked: false,
        cost_note: None,
        check: None,
        shell_commands: None,
    })
}

pub(crate) fn tokens(usage: &Value, key: &str) -> u64 {
    usage[key].as_u64().unwrap_or_default()
}

pub(crate) fn command(agent: &str, workspace: &Path) -> Command {
    let mut cmd = roomia_platform::cli::command(agent);
    cmd.current_dir(workspace);
    cmd
}

pub(crate) fn add_draft_dir(cmd: &mut Command, room: &Room, role: Option<&Resolved>) {
    if let Some(draft) = role.and_then(|role| crate::vault::active_draft(room.path(), role))
        && let Some(dir) = draft.parent()
    {
        cmd.arg("--add-dir").arg(dir);
    }
}

/// True when `role_command` runs this call under the enforced sandbox: the mode is `Required`, so
/// a sandbox that cannot be prepared fails the call instead of falling back to an unsandboxed run.
pub(crate) fn sandbox_required(
    agent: &str,
    config: &Config,
    room: &Room,
    role: &Resolved,
) -> Result<bool> {
    let settings = Settings::load(room.path())?;
    let mode = settings.sandbox_mode(config.agent(agent), role.trusted);
    Ok(platform::effective_sandbox_mode(Some(role), mode) == SandboxMode::Required)
}

pub(crate) fn role_command(
    cmd: Command,
    agent: &str,
    config: &Config,
    room: &Room,
    role: &Resolved,
    writable: impl FnOnce() -> Result<Vec<PathBuf>>,
) -> Result<Command> {
    role_command_with(cmd, agent, config, room, role, writable, || Ok(Vec::new()))
}

fn require_sandbox(agent: &str, flag: &str, mode: SandboxMode) -> Result<()> {
    anyhow::ensure!(
        mode == SandboxMode::Required,
        "{agent}: {flag} needs an enforced sandbox. Set sandbox = \"required\" for this account in routing.toml."
    );
    Ok(())
}

fn check_routing_args(agent: &str, extra: &[String], mode: SandboxMode) -> Result<()> {
    for (index, arg) in extra.iter().enumerate() {
        let flag = arg.split('=').next().unwrap_or_default();
        if agent == "codex" {
            // Codex also accepts feature toggles outside the ordered -c overrides.
            let value = arg
                .split_once('=')
                .map(|(_, v)| v)
                .or_else(|| extra.get(index + 1).map(String::as_str));
            anyhow::ensure!(
                !(flag == "--enable" && value == Some("shell_tool")),
                "codex: remove --enable shell_tool from routing args. Roomia sets shell access from the role."
            );
            if (matches!(flag, "--ask-for-approval" | "-a") && value == Some("never"))
                || arg == "-anever"
                || (arg.contains("approval_policy") && arg.contains("never"))
            {
                require_sandbox(agent, "approval policy override", mode)?;
            }
        }
        anyhow::ensure!(
            flag != "--"
                && !matches!(
                    (agent, flag),
                    (
                        "devin",
                        "--process-model"
                            | "--permission-mode"
                            | "--respect-workspace-trust"
                            | "--cloud"
                    ) | ("copilot", "--allow-all" | "--allow-all-tools" | "--yolo")
                        | ("cursor", "-f" | "--force" | "--trust")
                ),
            "{agent}: remove {flag} from routing args. Roomia sets permissions from the role."
        );
    }
    Ok(())
}

/// Check the final command against the very mode passed to platform::sandbox. An earlier
/// settings read in a command builder cannot authorize an unsandboxed fallback.
fn check_permissions(
    agent: &str,
    cmd: &Command,
    extra: &[String],
    mode: SandboxMode,
) -> Result<()> {
    check_routing_args(agent, extra, mode)?;
    if mode != SandboxMode::Required {
        let mut args = cmd.get_args().peekable();
        while let Some(arg) = args.next() {
            let Some(arg) = arg.to_str() else { continue };
            let (flag, value) = arg
                .split_once('=')
                .map_or((arg, None), |(key, value)| (key, Some(value)));
            let bypass = flag == "--permission-mode"
                && !matches!(
                    value.or_else(|| args.peek().and_then(|arg| arg.to_str())),
                    Some("normal" | "smart")
                );
            if matches!(
                flag,
                "--force"
                    | "-f"
                    | "--trust"
                    | "--respect-workspace-trust"
                    | "--allow-all"
                    | "--allow-all-tools"
                    | "--allow-all-paths"
                    | "--allow-all-urls"
                    | "--allow-tool"
                    | "--allowedTools"
                    | "--allowed-tools"
                    | "--dangerously-skip-permissions"
                    | "--dangerously-bypass-approvals-and-sandbox"
                    | "--yolo"
                    | "--auto-approve"
                    | "--full-auto"
                    | "--dangerously-bypass-hook-trust"
                    | "--allow-dangerously-skip-permissions"
            ) || bypass
            {
                require_sandbox(agent, flag, mode)?;
            }
        }
    }
    Ok(())
}

/// `role_command` plus `additional_writable` directories that stay writable even when the call's
/// account has its own `config_dir` (which replaces `writable` then).
pub(crate) fn role_command_with(
    mut cmd: Command,
    agent: &str,
    config: &Config,
    room: &Room,
    role: &Resolved,
    writable: impl FnOnce() -> Result<Vec<PathBuf>>,
    additional_writable: impl FnOnce() -> Result<Vec<PathBuf>>,
) -> Result<Command> {
    role.protection.clear_room_read_only();
    let routing = room.path().join("routing.toml");
    let workspace = roomia_platform::fs::canonicalize(room.workspace())?;
    let settings = Settings::load(room.path())?;
    let sandbox = settings.sandbox_mode(config.agent(agent), role.trusted);
    let (mut mode, mut hide) = crate::call_policy::sandbox_home(room.path())?;
    hide.extend(
        settings
            .agents()
            .filter_map(|name| settings.config_dir(name).map(Path::to_owned)),
    );
    hide.extend(config.hidden_account_dirs.iter().cloned());
    let worker_login = config.worker_login();
    if worker_login.is_some() && agent == "codex" {
        // Codex reads the user's own skills from here, whatever its home folder is.
        hide.push(".agents/skills".into());
    }
    config.env_args(&mut cmd, agent);
    if let Some(id) = jobs::current_id() {
        cmd.env("ROOMIA_JOB", id)
            .env("ROOMIA_JOB_ROOM", room.path());
        if crate::vault::active_draft(room.path(), role).is_some() {
            cmd.env("ROOMIA_JOB_DRAFT", "1");
        } else {
            cmd.env_remove("ROOMIA_JOB_DRAFT");
        }
    }
    if !role.trusted {
        mode = SandboxHome::HideSecrets;
    }
    if agent == "agy" {
        crate::adapters::agy::check_tool_role(role.role, sandbox, mode)?;
    }
    if agent == "devin" {
        crate::adapters::devin::check_sandbox(sandbox, mode)?;
    }
    check_permissions(
        agent,
        &cmd,
        &config.args,
        platform::effective_sandbox_mode(Some(role), sandbox),
    )?;
    let review = agent == "codex" && crate::adapters::Codex::private_review(role);
    let hooks = roles::git_hooks(room, &mut cmd, role, review)?;
    #[cfg(target_os = "linux")]
    if review {
        // Never consult the optional sandbox mode or the writable provider directories.
        let wrapper = platform::linux::codex_review(
            cmd,
            room.path(),
            &workspace,
            role,
            &hooks,
            HomeMounts {
                home: &config.home,
                mode,
                hide: &hide,
            },
            &crate::adapters::Codex::account(config),
        )
        .context("Codex read-only sandbox unavailable")?;
        // A review binds the whole host read-only, the room included.
        role.protection.mark_room_read_only();
        return Ok(wrapper);
    }
    // The sandbox hides the session bus; a CLI with its login in the keyring gets it from here.
    #[cfg(target_os = "linux")]
    let keyring = platform::effective_sandbox_mode(Some(role), sandbox) != SandboxMode::Off
        && platform::keyring::needs_proxy(agent)?;
    #[cfg(not(target_os = "linux"))]
    let keyring = false;
    // With `Required`, success means wrapped. Only bubblewrap's mounts count: what roomwrap
    // enforces on macOS and Windows is outside this repository.
    let room_read_only = cfg!(target_os = "linux")
        && role.capabilities.scope() != roles::EditScope::Workspace
        && platform::effective_sandbox_mode(Some(role), sandbox) == SandboxMode::Required;
    let wrapper = platform::sandbox(
        cmd,
        room.path(),
        &workspace,
        SandboxPolicy {
            routing: &routing,
            role: Some(role),
            hooks: Some(&hooks),
            native: !matches!(agent, "opencode" | "copilot" | "cursor" | "devin" | "local"),
            keyring,
            cli: Some(if worker_login.is_some() && agent == "codex" {
                "codex-worker"
            } else {
                agent
            }),
        },
        sandbox,
        HomeMounts {
            home: &config.home,
            mode,
            hide: &hide,
        },
        move || {
            let mut dirs = match worker_login.or(config.config_dir.as_deref()) {
                // OpenCode's account keeps its XDG folders below it (see `env_args`).
                Some(dir) if agent == "opencode" => crate::adapters::opencode::account_state(dir)?,
                Some(dir) => vec![dir.to_owned()],
                None => writable()?,
            };
            for dir in additional_writable()? {
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
            Ok(dirs)
        },
    )?;
    if room_read_only {
        role.protection.mark_room_read_only();
    }
    Ok(wrapper)
}

const JOB_FACTS: &str = "
Optionally append up to 5 facts about code you changed that save the next agent a search or mistake. Omit if none. For each, give two lines without copying source:
@@claim One sentence of at most 300 characters.
@@quote path/to/file 12-15";

/// The report this call's final reply should be, or `None` when the prompt keeps the old
/// verification line and footer: the call passed `report: false` (`--no-report`), the room has
/// no vault to file it in, or room.toml sets `[vault] report = false`.
fn report_form(config: &Config, policy: &RoomPolicy, vault: &Vault) -> Option<ReportForm> {
    (config.prompt.report && vault.exists() && vault.report())
        .then(|| policy.report_form(config.estimate))
}

fn record_prompt_append(
    parts: &mut Vec<PromptPart>,
    start: usize,
    prompt: &str,
    name: &str,
    author: &str,
) {
    let end = prompt.len();
    if end > start {
        parts.push(PromptPart {
            name: name.into(),
            author: author.into(),
            start: start as u64,
            end: end as u64,
        });
    }
}

fn prepend_prompt_part(parts: &mut Vec<PromptPart>, prefix_len: usize, name: &str, author: &str) {
    for part in parts.iter_mut() {
        part.start += prefix_len as u64;
        part.end += prefix_len as u64;
    }
    parts.insert(
        0,
        PromptPart {
            name: name.into(),
            author: author.into(),
            start: 0,
            end: prefix_len as u64,
        },
    );
}

/// The most tokens the gate-commands block of one prompt takes, header included.
const GATE_TOKENS: u64 = 480;

/// The checks the merge queue's gate runs on a job's work, as a prompt block, so the agent
/// knows they run automatically and does not run them itself. The commands are the same plan
/// the gate resolves ([`test_runner::plan_with_closure`], as in `check::run` and
/// `merge_queue`'s `test`) for `changed`, the paths the call declared it may touch. `None`
/// when the plan is empty — `[tests]` unconfigured or no command for these paths — and the
/// prompt stays as it was. Commands past [`GATE_TOKENS`] are counted, not listed.
fn gate_commands_block(
    room: &Room,
    policy: &RoomPolicy,
    checkout: &Path,
    changed: &[PathBuf],
    commands_only: bool,
) -> Option<String> {
    let (cmds, _, _) = test_runner::plan_with_closure(room, &policy.tests, checkout, changed);
    if cmds.is_empty() {
        return None;
    }
    // `commands_only`: the fixed sentence lives in the role instructions (#384), which know
    // the list by its short label.
    let mut block = if commands_only {
        "Merge queue checks:"
    } else {
        "Checks that run automatically when your work lands; the merge queue runs them, so do \
         not run them yourself:"
    }
    .to_owned();
    let mut shown = 0;
    for cmd in &cmds {
        let line = if cmd.folder.as_os_str().is_empty() {
            format!("- `{}`", cmd.command)
        } else {
            format!("- `{}` (in {})", cmd.command, cmd.folder.display())
        };
        let next = format!("{block}\n{line}");
        if crate::contract::prompt_tokens(&next) > GATE_TOKENS {
            break;
        }
        block = next;
        shown += 1;
    }
    let rest = cmds.len() - shown;
    if rest > 0 {
        block.push_str(&format!("\n- …and {rest} more in [tests]"));
    }
    Some(block)
}

/// One-line summary of the call's resolved capabilities, placed at the end of every worker prompt.
fn capabilities_footer(role: &str, writable: bool, own_checkout: bool, report: bool) -> String {
    let scope = if writable { "writable" } else { "read-only" };
    let checkout = if own_checkout { "own" } else { "shared" };
    let report = if report { "on" } else { "off" };
    format!(
        "Role {role}. Scope {scope}. Checkout {checkout}. Report {report}. If already satisfied, say so and stop without changes."
    )
}

fn workspace_prompt<'a>(
    room: &Room,
    prompt: &'a str,
    options: PromptOptions,
    notes_path: Option<&Path>,
    report: bool,
    unverified_line: bool,
) -> Result<Cow<'a, str>> {
    let mut prompt = Cow::Borrowed(prompt);
    match options.notes {
        Notes::Pointer => {
            let workspace = room.workspace();
            let notes = notes_path.map(|path| workspace.join(path)).or_else(|| {
                ["NOTES.md", "crates/NOTES.md", "AGENTS.md"]
                    .into_iter()
                    .map(|path| workspace.join(path))
                    .find(|path| path.is_file())
            });
            let notes = notes
                .filter(|path| path.is_file())
                .map_or_else(String::new, |path| {
                    format!("{} for project notes, ", path.display())
                });
            prompt.to_mut().push_str(&format!(
                "\n\nSee {notes}{} for the board and {} for minutes. Put deliverables in {}.",
                room.path().join("board.md").display(),
                room.path().join("minutes.md").display(),
                room.deliverables().display(),
            ));
        }
        Notes::Brief => {
            let board = room.read_board()?;
            let mut include = false;
            for line in board.lines() {
                if let Some(title) = line.strip_prefix("## ") {
                    let title = title.split_once(" (").map_or(title, |(name, _)| name);
                    include = matches!(title.trim(), "Now" | "Decisions");
                    if include {
                        prompt.to_mut().push('\n');
                    }
                } else if line.starts_with("# ") {
                    include = false;
                }
                if include {
                    prompt.to_mut().push('\n');
                    prompt.to_mut().push_str(line);
                }
            }
        }
        Notes::None => {}
    }
    // With the report on, the report suffix (added after the vault pointers) asks for both.
    if report {
        return Ok(prompt);
    }
    // The built-in role instructions already say never to claim a check that was not run.
    if unverified_line && (options.notes != Notes::None || options.reply_lines > 0) {
        prompt.to_mut().push_str(
            "\n\nIf you cannot run a verification step requested in the task, name it in your reply and say what blocked it.",
        );
    }
    if options.reply_lines > 0 {
        prompt.to_mut().push_str(&format!(
            "\n\nReply in at most {} lines; put details in files.",
            options.reply_lines,
        ));
    }
    Ok(prompt)
}

pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    /// Keep a specific failure event. Otherwise a nonzero exit wins over partial text.
    pub(crate) fn check_exit(
        &self,
        cli: &str,
        parsed: &Result<Turn>,
        error_prefix: &str,
    ) -> Result<()> {
        if parsed
            .as_ref()
            .is_err_and(|error| error.to_string().starts_with(error_prefix))
        {
            return Ok(());
        }
        self.ensure_success(cli)
    }

    /// Fails with the CLI's own error text (last lines of stderr, or stdout if stderr is empty).
    pub fn ensure_success(&self, cli: &str) -> Result<()> {
        if self.status.success() {
            return Ok(());
        }
        let source = if self.stderr.iter().any(|b| !b.is_ascii_whitespace()) {
            &self.stderr
        } else {
            &self.stdout
        };
        let text = String::from_utf8_lossy(source);
        let background = jobs::cancellable();
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| {
                !line.trim().is_empty()
                    && !(background && serde_json::from_str::<Value>(line).is_ok())
            })
            .collect();
        if background && lines.is_empty() {
            bail!("{cli} CLI exited with {}; see the job log", self.status);
        }
        let tail = lines[lines.len().saturating_sub(ERROR_LINES)..].join("\n");
        bail!("{cli} CLI exited with {}:\n{tail}", self.status)
    }
}

const ERROR_LINES: usize = 20;

#[derive(Debug)]
pub enum CallTimeout {
    Idle(Duration),
    Hard(Duration),
}

impl std::fmt::Display for CallTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Idle(limit) => write!(
                f,
                "CLI timed out after {} seconds without output",
                limit.as_secs_f64()
            ),
            Self::Hard(limit) => write!(
                f,
                "CLI timed out after {} seconds (hard limit)",
                limit.as_secs_f64()
            ),
        }
    }
}

impl std::error::Error for CallTimeout {}

enum Message {
    Stdout(Vec<u8>),
    StdoutDone(std::io::Result<()>),
    Stderr(Vec<u8>),
    StderrDone(std::io::Result<()>),
}

/// How long a CLI may keep running after it printed its final event (Claude's `result`) before
/// roomia stops its process group and finishes the job with that result (T45, job `eytp1`).
pub(crate) const RESULT_EXIT_GRACE: Duration = Duration::from_secs(30);

/// How long a user's Claude `Stop` hook may run after the final reply before roomia stops the CLI
/// and finishes the job with that reply (#372).
const STOP_HOOK_GRACE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
pub(crate) struct ProcessLimits {
    hard: Duration,
    idle: Option<Duration>,
    spent: Duration,
    cli: bool,
    log: bool,
    output_limit: Option<usize>,
    /// Time allowed to exit after the final event; only `spawn_until_final` reads it.
    result_grace: Duration,
    /// How long a `Stop` hook may run after the final reply; only the Claude adapter reads it.
    pub(crate) stop_hook_grace: Duration,
}

impl From<Duration> for ProcessLimits {
    fn from(hard: Duration) -> Self {
        Self {
            hard,
            idle: None,
            spent: Duration::ZERO,
            cli: false,
            log: true,
            output_limit: None,
            result_grace: RESULT_EXIT_GRACE,
            stop_hook_grace: STOP_HOOK_GRACE,
        }
    }
}

impl ProcessLimits {
    pub(crate) fn for_cli(self) -> Self {
        Self { cli: true, ..self }
    }

    pub(crate) fn silent(self) -> Self {
        Self { log: false, ..self }
    }

    /// Short idle and grace limits for tests of the end-of-job paths; `grace` is both the exit
    /// grace and the Stop hook grace.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn with_grace(self, idle: Duration, grace: Duration) -> Self {
        Self {
            idle: Some(idle),
            result_grace: grace,
            stop_hook_grace: grace,
            ..self
        }
    }

    pub(crate) fn remaining(self, elapsed: Duration) -> Result<Self> {
        let spent = self.spent.saturating_add(elapsed);
        if spent >= self.hard {
            return Err(CallTimeout::Hard(self.hard).into());
        }
        Ok(Self { spent, ..self })
    }
}

pub(crate) fn spawn(
    cmd: Command,
    limits: impl Into<ProcessLimits>,
    on_line: impl FnMut(&[u8]) -> Result<()>,
) -> Result<Output> {
    spawn_checked(cmd, limits, on_line, || Ok(()))
}

pub(crate) fn missing_program_error(program: &str) -> anyhow::Error {
    let name = std::path::Path::new(program)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let message = match name.as_ref() {
        "bwrap" => "bubblewrap (bwrap) is not installed. Install with `pacman -S bubblewrap` on Arch or `apt install bubblewrap` on Debian/Ubuntu.".to_owned(),
        "git" | "git.exe" => "git was not found in the system's program folders (roomia never takes it from PATH). Install the git package, or set ROOMIA_GIT to the full path of git.".to_owned(),
        _ => format!("{name} is not installed. Install it and ensure it is on PATH."),
    };
    anyhow::anyhow!(message)
}

/// Run a provider command without terminal input or job logging.
pub fn capture(cmd: Command, timeout: Duration) -> Result<Output> {
    spawn(
        cmd,
        ProcessLimits {
            log: false,
            ..timeout.into()
        },
        |_| Ok(()),
    )
}

/// Capture a catalog without logging, with a bound on stdout and stderr together.
pub(crate) fn capture_model_catalog(cmd: Command, timeout: Duration) -> Result<Output> {
    watch_model_catalog(cmd, timeout, |_| Ok(()))
}

/// As [`capture_model_catalog`] for a server: it is stopped when `on_line` fails.
pub(crate) fn watch_model_catalog(
    cmd: Command,
    timeout: Duration,
    on_line: impl FnMut(&[u8]) -> Result<()>,
) -> Result<Output> {
    spawn(
        cmd,
        ProcessLimits {
            log: false,
            output_limit: Some(16 << 20),
            ..timeout.into()
        },
        on_line,
    )
}

/// Keep the private, initially empty directory alive until the CLI exits. The account
/// environment still selects the login, but the CLI must not discover a project in the
/// caller's working directory or in a shared temporary directory.
pub(crate) fn probe_directory(cmd: &mut Command) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("roomia-probe-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let dir = builder.tempdir()?;
    cmd.current_dir(dir.path()).env("PWD", dir.path());
    Ok(dir)
}

/// Starts a CLI login check with only [`BASE_ENV`] and the session bus, where a login may sit in
/// the desktop keyring.
pub(crate) fn login_check_command(program: &OsStr) -> Command {
    let mut cmd = roomia_platform::cli::command(program);
    cmd.env_clear();
    let names = ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"];
    for (key, value) in env::vars_os() {
        if !env_allowed(&key, &[], &names, &[], cfg!(windows)) {
            continue;
        }
        match passed_value(&key, &value) {
            Some(Some(clean)) => cmd.env(key, clean),
            Some(None) => cmd.env(key, value),
            None => continue,
        };
    }
    cmd
}

/// Runs a status command without opening a pipe for any of its output.
pub(crate) fn quiet_exit_code(mut cmd: Command, timeout: Duration) -> Option<i32> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) => {}
            Err(_) => break,
        }
        thread::sleep(remaining.min(Duration::from_millis(20)));
    }
    terminate(&mut child);
    None
}

pub(crate) fn spawn_checked(
    cmd: Command,
    limits: impl Into<ProcessLimits>,
    on_line: impl FnMut(&[u8]) -> Result<()>,
    check: impl FnMut() -> Result<()>,
) -> Result<Output> {
    spawn_checked_observed(cmd, limits, |_| {}, on_line, check)
}

/// `spawn_checked` that also tells `spawned` the pid of the child once it runs (it leads its own
/// process group), so the caller can watch the process tree while the call lasts.
pub(crate) fn spawn_checked_observed(
    cmd: Command,
    limits: impl Into<ProcessLimits>,
    spawned: impl FnOnce(u32),
    mut on_line: impl FnMut(&[u8]) -> Result<()>,
    check: impl FnMut() -> Result<()>,
) -> Result<Output> {
    spawn_watched(
        cmd,
        limits.into(),
        spawned,
        |line| on_line(line).map(|()| StreamLine::Output),
        |_| Ok(()),
        check,
    )
    .map(|(output, _)| output)
}

/// `spawn_checked` that also hands every raw stderr chunk to `on_stderr`; an error from it stops
/// the process group and fails the call.
pub(crate) fn spawn_checked_stderr(
    cmd: Command,
    limits: impl Into<ProcessLimits>,
    mut on_line: impl FnMut(&[u8]) -> Result<()>,
    on_stderr: impl FnMut(&[u8]) -> Result<()>,
) -> Result<Output> {
    spawn_watched(
        cmd,
        limits.into(),
        |_| {},
        |line| on_line(line).map(|()| StreamLine::Output),
        on_stderr,
        || Ok(()),
    )
    .map(|(output, _)| output)
}

/// What one line of a CLI's stream means for the limits of the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamLine {
    /// Output: the idle limit starts again.
    Output,
    /// A sign of life that is not the agent's work: the idle limit runs on.
    Quiet,
    /// The final event: the process now has `result_grace` to exit.
    Final,
    /// The reply is complete though no final event came: stop the process group now.
    Stop,
}

/// `spawn` for a CLI whose stream has a final event. `on_line` returns [`StreamLine::Final`] on
/// that event. From then on the process gets `result_grace` to exit; if it, or a background child
/// it left in its process group, is still running, roomia stops the group and returns what was
/// read, with `true`. The idle and hard limits no longer end the call with a timeout once the
/// final event was seen. [`StreamLine::Stop`] ends the call the same way without a grace. A call
/// with neither behaves as `spawn`.
pub(crate) fn spawn_until_final(
    cmd: Command,
    limits: ProcessLimits,
    on_line: impl FnMut(&[u8]) -> Result<StreamLine>,
) -> Result<(Output, bool)> {
    spawn_watched(cmd, limits, |_| {}, on_line, |_| Ok(()), || Ok(()))
}

fn spawn_watched(
    mut cmd: Command,
    limits: ProcessLimits,
    spawned: impl FnOnce(u32),
    mut on_line: impl FnMut(&[u8]) -> Result<StreamLine>,
    mut on_stderr: impl FnMut(&[u8]) -> Result<()>,
    mut check: impl FnMut() -> Result<()>,
) -> Result<(Output, bool)> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    if jobs::cancellable() {
        jobs::check_cancelled()?;
    }
    let program = cmd.get_program().to_string_lossy().into_owned();
    let dir = cmd.get_current_dir().map(|dir| dir.display().to_string());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(missing_program_error(&program));
        }
        Err(error) => {
            return Err(error).with_context(|| match &dir {
                Some(dir) => format!("could not start {program} in {dir}"),
                None => format!("could not start {program}"),
            });
        }
    };
    if limits.cli {
        jobs::update_cli(|cli| cli.spawned = true);
    }
    spawned(child.id());
    let started = Instant::now();
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let (send, recv) = mpsc::sync_channel(32);
    let send_err = send.clone();

    let result = (|| {
        thread::Builder::new().spawn(move || {
            let mut buffer = [0; 8192];
            loop {
                match stdout.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(size) => {
                        if send.send(Message::Stdout(buffer[..size].to_vec())).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        let _ = send.send(Message::StdoutDone(Err(error)));
                        return;
                    }
                }
            }
            let _ = send.send(Message::StdoutDone(Ok(())));
        })?;
        thread::Builder::new().spawn(move || {
            let mut buffer = [0; 8192];
            loop {
                match stderr.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(size) => {
                        if send_err
                            .send(Message::Stderr(buffer[..size].to_vec()))
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(error) => {
                        let _ = send_err.send(Message::StderrDone(Err(error)));
                        return;
                    }
                }
            }
            let _ = send_err.send(Message::StderrDone(Ok(())));
        })?;

        let mut stdout = Vec::new();
        let mut line_start = 0;
        let mut last_output = started;
        let mut stdout_done = false;
        let mut stderr = Vec::new();
        let mut stderr_done = false;
        let mut files = limits.idle.and_then(|_| activity::Poller::start());
        let log_output = limits.log && jobs::active();
        let mut stdout_line = |line: &[u8]| {
            if log_output {
                jobs::output(line);
            }
            if limits.cli {
                jobs::observe_cli_output(line);
            }
            on_line(line)
        };
        // When the final event arrived: the process then has `result_grace` to exit.
        let mut final_at: Option<Instant> = None;
        // The last complete line that counts was `StreamLine::Stop`.
        let mut stop = false;
        // When the last bytes of a line that is not complete yet arrived. They count as output
        // until the whole line can be judged.
        let mut partial_at: Option<Instant> = None;
        loop {
            let status = child.try_wait()?;
            if limits.cli && status.is_some_and(|status| status.success()) {
                jobs::update_cli(|cli| cli.succeeded = true);
            }
            if jobs::cancellable() {
                jobs::check_cancelled()?;
            }
            check()?;
            if limits.cli
                && status.is_none()
                && let Err(error) = crate::share_watch::check()
                && child.try_wait()?.is_none()
            {
                return Err(error.into());
            }
            if stdout_done
                && stderr_done
                && let Some(status) = status
            {
                return Ok((
                    Output {
                        status,
                        stdout,
                        stderr,
                    },
                    false,
                ));
            }
            let now = Instant::now();
            let waited = final_at.map(|at| now - at);
            if stop || waited.is_some_and(|waited| waited >= limits.result_grace) {
                let output = stop_after_result(&mut child, stdout, stderr, log_output, waited)?;
                return Ok((output, true));
            }
            if files.as_mut().is_some_and(|files| files.active(now)) {
                last_output = now;
            }
            let hard_left = limits
                .hard
                .saturating_sub(limits.spent.saturating_add(now - started));
            let counted_output = partial_at.map_or(last_output, |at| at.max(last_output));
            let idle_left = limits
                .idle
                .map(|idle| idle.saturating_sub(now - counted_output));
            let timeout = if hard_left.is_zero() {
                Some(CallTimeout::Hard(limits.hard))
            } else {
                limits
                    .idle
                    .zip(idle_left)
                    .filter(|(_, remaining)| remaining.is_zero())
                    .map(|(idle, _)| CallTimeout::Idle(idle))
            };
            if let Some(timeout) = timeout {
                if final_at.is_none() && !stdout_done && line_start < stdout.len() {
                    // A final JSON event can arrive without a newline before the CLI stalls.
                    match stdout_line(&stdout[line_start..]) {
                        Ok(StreamLine::Final) => final_at = Some(now),
                        Ok(StreamLine::Stop) => stop = true,
                        Ok(StreamLine::Output | StreamLine::Quiet) | Err(_) => {}
                    }
                }
                // After the final event the reply is complete: stop the CLI, not the job.
                if stop || final_at.is_some() {
                    let waited = final_at.map(|at| now - at);
                    let output = stop_after_result(&mut child, stdout, stderr, log_output, waited)?;
                    return Ok((output, true));
                }
                return Err(timeout.into());
            }
            let grace_left = final_at.map(|at| limits.result_grace.saturating_sub(now - at));
            let wait = hard_left
                .min(idle_left.unwrap_or(hard_left))
                .min(grace_left.unwrap_or(hard_left))
                .min(Duration::from_millis(20));
            match recv.recv_timeout(wait) {
                Ok(Message::Stdout(bytes)) => {
                    anyhow::ensure!(
                        limits
                            .output_limit
                            .is_none_or(|max| stdout.len() + stderr.len() + bytes.len() <= max),
                        "CLI output exceeded its limit"
                    );
                    let read_at = Instant::now();
                    let offset = stdout.len();
                    stdout.extend(&bytes);
                    for (i, _) in bytes.iter().enumerate().filter(|(_, byte)| **byte == b'\n') {
                        let end = offset + i + 1;
                        let kind = stdout_line(&stdout[line_start..end])?;
                        match kind {
                            StreamLine::Output => {}
                            StreamLine::Quiet => {
                                line_start = end;
                                continue;
                            }
                            StreamLine::Final => {
                                final_at.get_or_insert(read_at);
                            }
                            StreamLine::Stop => {}
                        }
                        // A later line takes a stop back: the CLI went on.
                        stop = kind == StreamLine::Stop;
                        if !stop {
                            last_output = read_at;
                        }
                        line_start = end;
                    }
                    partial_at = (line_start < stdout.len()).then_some(read_at);
                }
                Ok(Message::StdoutDone(result)) => {
                    result?;
                    if line_start < stdout.len() {
                        match stdout_line(&stdout[line_start..])? {
                            StreamLine::Final => {
                                final_at.get_or_insert_with(Instant::now);
                            }
                            StreamLine::Stop => stop = true,
                            StreamLine::Output | StreamLine::Quiet => {}
                        }
                    }
                    line_start = stdout.len();
                    stdout_done = true;
                }
                Ok(Message::Stderr(bytes)) => {
                    anyhow::ensure!(
                        limits
                            .output_limit
                            .is_none_or(|max| stdout.len() + stderr.len() + bytes.len() <= max),
                        "CLI output exceeded its limit"
                    );
                    last_output = Instant::now();
                    if log_output {
                        jobs::output(&bytes);
                    }
                    on_stderr(&bytes)?;
                    stderr.extend(bytes);
                }
                Ok(Message::StderrDone(result)) => {
                    result?;
                    stderr_done = true;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => thread::sleep(wait),
            }
        }
    })();
    if result.is_err() {
        if limits.cli
            && child
                .try_wait()
                .is_ok_and(|status| status.is_some_and(|status| status.success()))
        {
            jobs::update_cli(|cli| cli.succeeded = true);
        }
        terminate(&mut child);
    }
    result
}

/// Stop a CLI that is still running, or whose process group still holds its output open,
/// `waited` after its final event, and record that in the job log. `waited` is `None` when the
/// caller ended the call with [`StreamLine::Stop`], without a final event.
fn stop_after_result(
    child: &mut Child,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    log: bool,
    waited: Option<Duration>,
) -> Result<Output> {
    // The CLI itself may have exited while a background child in its group keeps the pipes
    // open; `terminate` skips an exited CLI, so signal the group here as well. The group still
    // has members, so its id cannot have been reused.
    kill_groups(child);
    terminate(child);
    let status = child.wait()?;
    if log {
        let line = match waited {
            Some(waited) => format!(
                "\nroomia: the CLI was still running {:.0} s after its result event; stopped its process group and kept the result.\n",
                waited.as_secs_f64()
            ),
            None => "\nroomia: a Stop hook was still running after the final reply; stopped \
                     the CLI's process group and kept the reply.\n"
                .to_owned(),
        };
        jobs::output(line.as_bytes());
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn terminate(child: &mut Child) -> bool {
    if child.try_wait().is_ok_and(|status| status.is_some()) {
        return false;
    }
    kill_groups(child);
    let _ = child.kill();
    let _ = child.wait();
    true
}

/// Kill the CLI's process group (it leads one, see `spawn`), and on macOS first the groups of
/// its children that left it for a session of their own: roomwrap runs the command so, and
/// nothing stops that session when roomwrap dies (bubblewrap's `--die-with-parent` watches the
/// other way round). Once the command is gone roomwrap sweeps what it started and exits; it is
/// given the time that sweep can take, since killing it mid-sweep leaves the rest running.
fn kill_groups(child: &mut Child) {
    #[cfg(unix)]
    {
        use nix::{
            sys::signal::{Signal, killpg},
            unistd::{Pid, getsid},
        };
        let kill = |group: u32| {
            if let Ok(group) = roomia_platform::process::checked_group(i64::from(group)) {
                let _ = killpg(Pid::from_raw(group), Signal::SIGKILL);
            }
        };
        let own = child.id();
        let mut exited = false;
        if cfg!(target_os = "macos") {
            // Only groups in a session other than roomia's: one in roomia's session could be
            // a sibling's that a child joined.
            let ours = getsid(None).ok();
            let groups: Vec<u32> = roomia_platform::process::list()
                .into_iter()
                .filter(|process| process.parent == own && !process.exited)
                .filter_map(|process| process.group)
                .filter(|group| *group != own)
                .filter(|group| {
                    let session = getsid(Some(Pid::from_raw(*group as i32))).ok();
                    session.is_some() && session != ours
                })
                .collect();
            for group in &groups {
                kill(*group);
            }
            let wrapped = roomia_platform::process::command_line(own)
                .and_then(|argv| argv.into_iter().next())
                .is_some_and(|program| {
                    Path::new(&program)
                        .file_stem()
                        .is_some_and(|name| name == "roomwrap")
                });
            if wrapped && !groups.is_empty() {
                // roomwrap's sweep is bounded (thousands of passes); a minute covers it.
                let until = Instant::now() + Duration::from_secs(60);
                loop {
                    exited = child.try_wait().is_ok_and(|status| status.is_some());
                    if exited || Instant::now() >= until {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                if !exited {
                    jobs::output(
                        b"\nroomia: roomwrap was still clearing the sandboxed command's processes after a minute; stopped it, so some may still run.\n",
                    );
                }
            }
        }
        // Once the CLI is reaped its group id may go to another process.
        if !exited {
            kill(own);
        }
    }
    #[cfg(not(unix))]
    let _ = child;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_get_separate_private_directories_until_they_finish() -> Result<()> {
        let mut cmd = Command::new("codex");
        let first = probe_directory(&mut cmd)?;
        let path = first.path().to_owned();
        assert_eq!(cmd.get_current_dir(), Some(path.as_path()));
        assert!(fs::read_dir(&path)?.next().is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o077, 0);
        }
        fs::write(path.join(".env"), "fixture")?;
        let second = probe_directory(&mut cmd)?;
        assert_ne!(second.path(), path);
        assert!(fs::read_dir(second.path())?.next().is_none());
        drop(first);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn empty_turns_fail_and_timeout_context_keeps_the_error_type() {
        for blank in ["", "  \n"] {
            assert!(turn(Some("id"), Some(blank), Usage::default()).is_err());
            assert!(turn(Some(blank), Some("answer"), Usage::default()).is_err());
        }
        for (timeout, hint) in [
            (CallTimeout::Idle(DEFAULT_TIMEOUT), "stalled"),
            (CallTimeout::Hard(DEFAULT_TIMEOUT), "wall time"),
        ] {
            let error = explain_timeout("chair-2", timeout.into());
            assert!(error.is::<CallTimeout>());
            assert!(error.to_string().contains("chair-2"));
            assert!(error.to_string().contains(hint));
        }
    }

    #[test]
    fn routing_cannot_enable_the_codex_shell_or_skip_approval_outside_isolation() {
        let check = |args: &[&str], mode| {
            let extra: Vec<_> = args.iter().map(|s| (*s).to_owned()).collect();
            check_permissions("codex", &Command::new("codex"), &extra, mode)
        };
        assert!(check(&["--enable", "shell_tool"], SandboxMode::Required).is_err());
        assert!(check(&["--enable=shell_tool"], SandboxMode::Required).is_err());
        assert!(check(&["--enable", "fixture"], SandboxMode::Off).is_ok());
        assert!(check(&["-a", "never"], SandboxMode::Off).is_err());
        assert!(check(&["--ask-for-approval=never"], SandboxMode::BestEffort).is_err());
        assert!(check(&["-c", "approval_policy='never'"], SandboxMode::Off).is_err());
        assert!(check(&["-c", "approval_policy='on-request'"], SandboxMode::Off).is_ok());
    }

    #[test]
    fn devin_without_a_required_sandbox_is_refused_before_approval() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let policy = crate::roles::Policy::from_table(toml::Table::new(), true)?;
        let config = Config::default();
        let settings = |sandbox: &str| {
            Settings::parse_at(
                &format!("[devin]\nadapter = \"devin\"\nsandbox = \"{sandbox}\"\n"),
                room.path(),
            )
        };
        let role = crate::roles::Role::Operator;
        let error = config
            .check_sandbox_settings("devin", &room, &settings("off")?, &policy, role)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("devin runs with every tool approved")
        );
        config.check_sandbox_settings("devin", &room, &settings("required")?, &policy, role)?;
        Ok(())
    }

    #[test]
    fn headless_approval_flags_cannot_survive_a_sandbox_fallback() {
        for (agent, flag) in [
            ("copilot", "--allow-all-tools"),
            ("cursor", "--force"),
            ("cursor", "--trust"),
            ("devin", "--respect-workspace-trust"),
            ("agy", "--dangerously-skip-permissions"),
            ("claude", "--allowedTools"),
            ("codex", "--yolo"),
            ("devin", "--permission-mode=dangerous"),
        ] {
            let mut cmd = Command::new(agent);
            cmd.arg(flag);
            for mode in [SandboxMode::Off, SandboxMode::BestEffort] {
                assert!(check_permissions(agent, &cmd, &[], mode).is_err());
            }
            assert!(check_permissions(agent, &cmd, &[], SandboxMode::Required).is_ok());
        }
        let mut cmd = Command::new("devin");
        cmd.args(["--permission-mode", "dangerous"]);
        assert!(check_permissions("devin", &cmd, &[], SandboxMode::Off).is_err());
        for arg in [
            "--process-model=daemon",
            "--permission-mode=dangerous",
            "--cloud",
            "--",
        ] {
            assert!(
                check_permissions(
                    "devin",
                    &Command::new("devin"),
                    &[arg.into()],
                    SandboxMode::Required
                )
                .is_err()
            );
        }
    }

    #[test]
    fn no_login_passes_from_the_callers_environment() {
        let allowed = |key: &str, adapter: &str| {
            let (prefixes, names) = adapter_env_allow(adapter);
            env_allowed(std::ffi::OsStr::new(key), prefixes, names, &[], false)
        };
        for (key, adapter) in [
            ("ANTHROPIC_API_KEY", "claude"),
            ("ANTHROPIC_AUTH_TOKEN", "claude"),
            ("ANTHROPIC_CUSTOM_HEADERS", "claude"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "claude"),
            ("OPENAI_API_KEY", "codex"),
            ("CODEX_API_KEY", "codex"),
            ("GEMINI_API_KEY", "agy"),
            ("GOOGLE_API_KEY", "agy"),
            ("GOOGLE_APPLICATION_CREDENTIALS", "agy"),
            ("GH_TOKEN", "copilot"),
            ("GITHUB_TOKEN", "copilot"),
            ("COPILOT_GITHUB_TOKEN", "copilot"),
            ("CURSOR_API_KEY", "cursor"),
            ("DEVIN_API_KEY", "devin"),
            ("ANTHROPIC_APIKEY", "claude"),
            ("CLAUDE_CODE_OAUTHTOKEN", "claude"),
            ("ANTHROPIC_BASE_URL", "claude"),
            ("CLAUDE_CODE_USE_BEDROCK", "claude"),
            ("OPENAI_BEARER", "codex"),
            ("OPENAI_ACCESSKEY", "codex"),
            ("CODEX_KEY2", "codex"),
            ("OPENAI_BASE_URL", "codex"),
            ("GEMINI_PRIVATE", "agy"),
            ("GOOGLE_GENAI_USE_VERTEXAI", "agy"),
            ("COPILOT_GH_SESSION", "copilot"),
            ("CURSOR_SESSION", "cursor"),
            ("DEVIN_PASS", "devin"),
        ] {
            assert!(!allowed(key, adapter), "{key} reached {adapter}");
        }
        for (key, adapter) in [
            ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "claude"),
            ("ANTHROPIC_MODEL", "claude"),
            ("CODEX_HOME", "codex"),
            ("GEMINI_MODEL", "agy"),
            ("CLAUDE_CODE_GIT_BASH_PATH", "claude"),
            ("GH_HOST", "copilot"),
        ] {
            assert!(allowed(key, adapter), "{key} was dropped for {adapter}");
        }
        let value = |key: &str, value: &str| {
            passed_value(std::ffi::OsStr::new(key), std::ffi::OsStr::new(value))
        };
        assert_eq!(value("GH_HOST", "github.example"), Some(None));
        assert_eq!(
            value("GH_HOST", "https://u:sk@github.example"),
            Some(Some("https://github.example".into()))
        );
        assert_eq!(value("CODEX_PROXY_URL", "https://gw.example/?key=sk"), None);
    }

    #[test]
    fn windows_variable_names_compare_without_case() {
        let os = |name: &str| std::ffi::OsString::from(name);
        let prefixes = ["CLAUDE_"];
        let explicit = [os("PATH")];
        for (key, windows, allowed) in [
            ("Path", true, true),
            ("SystemRoot", true, true),
            ("ComSpec", true, true),
            ("claude_config_dir", true, true),
            ("path", true, true),
            ("GH_TOKEN", true, false),
            ("Gh_Token", true, false),
            ("SystemRoot", false, false),
            ("claude_config_dir", false, false),
            ("path", false, false),
            ("PATH", false, true),
        ] {
            assert_eq!(
                env_allowed(
                    std::ffi::OsStr::new(key),
                    &prefixes,
                    &[],
                    &explicit,
                    windows
                ),
                allowed,
                "{key} on windows={windows}"
            );
        }
        // An empty prefix matches nothing.
        assert!(!env_allowed(
            std::ffi::OsStr::new("GH_TOKEN"),
            &[""],
            &[],
            &[],
            false
        ));
        // Names match whole, never as a start.
        for (key, allowed) in [("ROOMIA_ROLE", true), ("ROOMIA_ROLE_TOKEN", false)] {
            assert_eq!(
                env_allowed(std::ffi::OsStr::new(key), &[], &["ROOMIA_ROLE"], &[], false),
                allowed,
                "{key}"
            );
        }
    }

    /// cargo sets `CARGO_PKG_NAME` for every test: kept by a prefix, it must be set on the
    /// command explicitly, so a sandbox wrapping it (which keeps only what is set) passes it on.
    #[test]
    fn variables_kept_by_a_prefix_are_set_explicitly() {
        let inherited = std::env::var_os("CARGO_PKG_NAME").unwrap();
        let mut cmd = Command::new("true");
        restrict_env(&mut cmd, &["CARGO_PKG_"], &[]);
        let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        assert_eq!(
            envs[std::ffi::OsStr::new("CARGO_PKG_NAME")],
            Some(inherited.as_os_str())
        );
        assert_eq!(envs[std::ffi::OsStr::new("CARGO_MANIFEST_DIR")], None);
        // A value the caller set wins over the inherited one.
        let mut cmd = Command::new("true");
        cmd.env("CARGO_PKG_NAME", "mine");
        restrict_env(&mut cmd, &["CARGO_PKG_"], &[]);
        let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        assert_eq!(
            envs[std::ffi::OsStr::new("CARGO_PKG_NAME")],
            Some(std::ffi::OsStr::new("mine"))
        );
    }

    /// On Windows the system's own variables (spelled `Path`, `SystemRoot`) must survive, or
    /// nothing the agent starts finds a program or the network stack.
    #[cfg(windows)]
    #[test]
    fn restrict_env_keeps_the_windows_system_variables_in_any_case() {
        let mut cmd = Command::new("cmd.exe");
        restrict_env(&mut cmd, &[], &[]);
        for (key, value) in cmd.get_envs() {
            let key = key.to_string_lossy().to_ascii_uppercase();
            assert!(
                value.is_some() || !["PATH", "SYSTEMROOT", "COMSPEC", "WINDIR"].contains(&&*key),
                "{key} was removed"
            );
        }
        let output = cmd
            .args(["/d", "/c", "echo %SystemRoot%;%Path%"])
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(
            !out.contains("%SystemRoot%") && !out.contains("%Path%"),
            "{out}"
        );
    }

    #[test]
    fn proxy_urls_lose_their_user_name_and_password() {
        for (url, clean) in [
            ("http://user:pass@proxy:8080", Some("http://proxy:8080")),
            (
                "http://user:p%40ss@proxy:8080/x?y#z",
                Some("http://proxy:8080/x?y#z"),
            ),
            ("user:pass@proxy:3128", Some("proxy:3128")),
            ("socks5://a@b@proxy", Some("socks5://proxy")),
            ("http://proxy:8080", None),
            ("http://proxy/path@x", None),
            ("http://u:p@[::1]:8080", Some("http://[::1]:8080")),
        ] {
            assert_eq!(without_userinfo(url).as_deref(), clean, "{url}");
        }
        let os = std::ffi::OsStr::new;
        for (key, value, passed) in [
            (
                "HTTPS_PROXY",
                "user:pass@proxy:3128",
                Some(Some("proxy:3128")),
            ),
            ("http_proxy", "http://bob:s3/cr@proxy:8080", None),
            ("ALL_PROXY", "socks5://bob:s#cr@proxy:1080", None),
            (
                "RUSTUP_DIST_SERVER",
                "https://u:p@mirror.invalid",
                Some(Some("https://mirror.invalid")),
            ),
            ("RUSTUP_DIST_SERVER", "https://mirror.invalid", Some(None)),
            // A password holding `://` is no scheme.
            ("https_proxy", "user:pw://x@proxy.invalid:3128", None),
            // Any address loses its user name and password too, and one with a query is dropped.
            (
                "ANTHROPIC_BASE_URL",
                "https://u:p@litellm.invalid/v1",
                Some(Some("https://litellm.invalid/v1")),
            ),
            ("OPENAI_BASE_URL", "https://gw.invalid/v1?key=secret", None),
            (
                "OPENCODE_CONFIG_CONTENT",
                r#"{"npm":"@ai-sdk/openai-compatible","options":{"baseURL":"http://127.0.0.1:8080"}}"#,
                Some(None),
            ),
        ] {
            assert_eq!(
                passed_value(os(key), os(value)),
                passed.map(|clean| clean.map(str::to_owned)),
                "{key}={value}"
            );
        }
    }

    /// A Claude Code session's variables, in any case on Windows.
    #[test]
    fn claude_session_variables_are_found_in_any_case_on_windows() {
        use crate::adapters::claude::claude_session_var as session;
        assert!(session(std::ffi::OsStr::new("CLAUDE_CODE_OAUTH_TOKEN")));
        assert!(session(std::ffi::OsStr::new("CLAUDECODE")));
        assert_eq!(
            session(std::ffi::OsStr::new("claude_code_oauth_token")),
            cfg!(windows)
        );
        assert!(!session(std::ffi::OsStr::new("CLAUDE_CONFIG_DIR")));
    }

    #[test]
    fn a_local_model_gets_no_providers_key() {
        let (prefixes, names) = adapter_env_allow("local");
        for key in ["OPENAI_API_KEY", "ANTHROPIC_AUTH_TOKEN", "OPENCODE_API_KEY"] {
            assert!(
                !env_allowed(std::ffi::OsStr::new(key), prefixes, names, &[], false),
                "{key}"
            );
        }
        assert!(env_allowed(
            std::ffi::OsStr::new("OPENCODE_CONFIG"),
            prefixes,
            names,
            &[],
            false
        ));
    }

    /// The whole path through a real child process: this test runs itself again with secrets in
    /// its environment (and on Unix a variable whose name isn't UTF-8), builds the command the
    /// way a call does, then the account and no-push removals that follow it, runs it and reads
    /// what the child got.
    #[test]
    fn a_real_child_gets_none_of_the_callers_secrets() {
        const CHILD: &str = "ROOMIA_ENV_CHILD_TEST";
        let secrets = [
            ("GH_TOKEN", "secret-gh"),
            ("GITHUB_TOKEN", "secret-github"),
            ("GITHUB_PAT", "secret-pat"),
            ("GITHUB_APP_PRIVATE_KEY", "secret-app-key"),
            ("GOOGLE_CLIENT_SECRET", "secret-google"),
            ("GOOGLE_APPLICATION_CREDENTIALS", "secret-adc"),
            ("COPILOT_GITHUB_TOKEN", "secret-copilot"),
            // Sign-in state for other agents: the SSH agent, GPG and Kerberos.
            ("SSH_AUTH_SOCK", "secret-ssh-auth-sock"),
            ("GPG_AGENT_INFO", "secret-gpg-agent"),
            ("KRB5CCNAME", "secret-krb5-ccname"),
            ("AWS_SECRET_ACCESS_KEY", "secret-aws"),
            ("ROOMIA_TOKEN", "secret-roomia"),
            ("RUSTUP_TOKEN", "secret-rustup"),
            ("OPENAI_API_KEY", "secret-openai"),
            ("ANTHROPIC_AUTH_TOKEN", "secret-auth"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "secret-oauth"),
            ("ANTHROPIC_CUSTOM_HEADERS", "x-secret-header"),
            ("HTTPS_PROXY", "http://user:secret-proxy@proxy.invalid:8080"),
            // Passwords with an unencoded `?`, `/` or `#`: dropped whole.
            ("http_proxy", "http://bob:secret-q?t@proxy.invalid:8080"),
            ("ALL_PROXY", "socks5://bob:secret-h#t@proxy.invalid:1080"),
        ];
        if std::env::var_os(CHILD).is_none() {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "adapter::tests::a_real_child_gets_none_of_the_callers_secrets",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("ROOMIA_ROLE", "intern")
                .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/bus-socket")
                .envs(secrets);
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                child.env(
                    std::ffi::OsStr::from_bytes(b"ROOMIA_ROLE\xff"),
                    "secret-bytes",
                );
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let printer = || {
            if cfg!(windows) {
                let mut cmd = Command::new("cmd.exe");
                cmd.args(["/d", "/c", "set"]);
                cmd
            } else {
                Command::new("/usr/bin/env")
            }
        };
        let run = |cmd: &mut Command| {
            let output = cmd.output().unwrap();
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        // A local model, a Claude account instance and a copilot role that may not push.
        let mut local = printer();
        Config::default().env_args(&mut local, "local");
        // Another Claude account, by its own directory.
        let instance = Config {
            config_dir: Some(std::env::temp_dir().join("roomia-second-account")),
            ..Config::default()
        };
        let mut claude = printer();
        instance.env_args(&mut claude, "claude");
        let mut copilot = printer();
        Config::default().env_args(&mut copilot, "copilot");
        crate::roles::remove_push_access(&mut copilot);
        let mut agy = printer();
        Config::default().env_args(&mut agy, "agy");
        // A login check starts from an empty environment.
        let mut login = login_check_command(printer().get_program());
        if cfg!(windows) {
            login.args(["/d", "/c", "set"]);
        }
        instance.env_args(&mut login, "claude");
        // A quota check run outside any call.
        let mut quota = printer();
        restrict_for(&mut quota, "devin");
        // A merge test or the worker's verify script, with a proxy the room set itself.
        let mut build = printer();
        build.env("HTTPS_PROXY", "http://u:secret-room@proxy.invalid:8080");
        crate::test_runner::restrict_build_env(&mut build);
        for (name, cmd) in [
            ("local", &mut local),
            ("claude", &mut claude),
            ("copilot", &mut copilot),
            ("agy", &mut agy),
            ("login", &mut login),
            ("quota", &mut quota),
            ("build", &mut build),
        ] {
            let out = run(cmd);
            for (_, value) in secrets {
                let secret = value
                    .split(['@', ':'])
                    .find(|part| part.starts_with("secret"));
                assert!(
                    !out.contains(secret.unwrap_or(value)),
                    "{name} got {value}:\n{out}"
                );
            }
            assert!(!out.contains("secret-bytes"), "{name}:\n{out}");
            // The session bus address is for keyrings: Copilot's and the login checks'.
            assert_eq!(
                out.contains("bus-socket"),
                matches!(name, "copilot" | "login"),
                "{name}:\n{out}"
            );
            if !matches!(name, "build" | "quota") {
                assert!(out.contains("ROOMIA_ROLE=intern"), "{name}:\n{out}");
            }
            assert!(
                out.to_ascii_uppercase()
                    .contains("HTTPS_PROXY=HTTP://PROXY.INVALID:8080"),
                "{name}:\n{out}"
            );
        }
        // The primary's own directory doesn't get the session's sign-in either: no login passes.
        if let Some(dir) = quota::primary_dir("claude") {
            let mut primary = printer();
            Config {
                config_dir: Some(dir),
                ..Config::default()
            }
            .env_args(&mut primary, "claude");
            assert!(!run(&mut primary).contains("secret-oauth"));
        }
    }

    fn intern_effort(
        adapter: &str,
        model: Option<&str>,
        effort: Option<Effort>,
    ) -> Result<Option<Effort>> {
        let mut config = Config {
            model: model.map(Into::into),
            effort,
            ..Config::default()
        };
        config.apply_role(adapter, "intern", &roles::Role::Viewer.capabilities())?;
        Ok(config.effort)
    }

    #[test]
    fn an_opencode_intern_call_without_effort_carries_none() -> Result<()> {
        assert_eq!(intern_effort("opencode", None, None)?, None);
        let default = crate::adapters::opencode::DEFAULT_FREE_MODEL;
        assert_eq!(intern_effort("opencode", Some(default), None)?, None);
        Ok(())
    }

    #[test]
    fn claude_and_codex_intern_calls_still_get_the_role_cap_effort() -> Result<()> {
        for adapter in ["claude", "codex"] {
            assert_eq!(
                intern_effort(adapter, None, None)?,
                Some(Effort::Medium),
                "{adapter}"
            );
        }
        Ok(())
    }

    #[test]
    fn agents_that_take_no_effort_get_none_from_the_intern_cap() -> Result<()> {
        for adapter in ["devin", "cursor", "local", "copilot"] {
            assert_eq!(intern_effort(adapter, None, None)?, None, "{adapter}");
        }
        assert_eq!(intern_effort("copilot", Some("auto"), None)?, None);
        assert_eq!(
            intern_effort("agy", Some("gemini-4-hydrogen-high"), None)?,
            None
        );
        assert_eq!(intern_effort("agy", None, None)?, Some(Effort::Medium));
        Ok(())
    }

    #[test]
    fn unsupported_effort_does_not_change_a_model_or_consume_the_role_cap() -> Result<()> {
        for (agent, model) in [
            ("opencode", "example/model#low"),
            ("local", "local/local"),
            ("agy", "gemini-4-hydrogen-low"),
            ("copilot", "auto"),
        ] {
            let mut config = Config {
                model: Some(model.into()),
                effort: Some(Effort::High),
                ..Config::default()
            };
            config.apply_role(agent, "intern", &roles::Role::Viewer.capabilities())?;
            assert_eq!(config.effort, None);
            assert_eq!(config.effective_model(agent).as_deref(), Some(model));
        }
        assert!(intern_effort("codex", None, Some(Effort::High)).is_err());
        Ok(())
    }

    #[test]
    fn an_unapproved_job_at_the_ask_level_is_not_started() {
        let quota = Quota {
            agent: "claude2".into(),
            windows: Vec::new(),
            limits: quota::Limits::default(),
            plan: None,
            error: None,
        };
        let ask = || {
            Some(quota::AskCrossing {
                window: "5 h".into(),
                percent: Some(72.0),
                details: "reached: 5 h 72% (ask 70, cap 85)".into(),
            })
        };
        assert!(unattended_ask(&quota, None, false).is_ok());
        assert!(unattended_ask(&quota, ask(), true).is_ok());
        let error = unattended_ask(&quota, ask(), false).unwrap_err();
        assert!(error.is::<quota::LimitReached>());
        let text = error.to_string();
        assert!(text.contains("claude2: quota ask level reached"), "{text}");
        assert!(
            text.contains("Not started") && text.contains("backlog"),
            "{text}"
        );
    }

    #[test]
    fn a_missing_program_gets_a_clear_install_message() {
        let error = spawn_checked(
            Command::new("/nonexistent/roomia-test-cli"),
            Duration::from_secs(5),
            |_| Ok(()),
            || Ok(()),
        )
        .err()
        .expect("a missing program cannot start");
        assert!(
            error
                .to_string()
                .contains("roomia-test-cli is not installed. Install it and ensure it is on PATH.")
        );
    }

    #[test]
    fn missing_bubblewrap_names_supported_install_commands() {
        let error = spawn_checked(
            Command::new("/nonexistent/bwrap"),
            Duration::from_secs(5),
            |_| Ok(()),
            || Ok(()),
        )
        .err()
        .expect("a missing program cannot start");
        let message = error.to_string();
        assert!(
            message.contains("bubblewrap (bwrap) is not installed"),
            "{message}"
        );
        assert!(message.contains("pacman -S bubblewrap"), "{message}");
        assert!(message.contains("apt install bubblewrap"), "{message}");
    }

    #[test]
    fn missing_git_names_the_package_to_install() {
        let error = spawn_checked(
            Command::new("/nonexistent/git"),
            Duration::from_secs(5),
            |_| Ok(()),
            || Ok(()),
        )
        .err()
        .expect("a missing program cannot start");
        assert_eq!(
            error.to_string(),
            "git was not found in the system's program folders (roomia never takes it from PATH). Install the git package, or set ROOMIA_GIT to the full path of git."
        );
    }

    #[test]
    fn concurrent_calls_keep_each_others_interrupted_sessions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let marker = room.path().join(".codex.interrupted");
        mark_interrupted(&room, &marker, "old", true)?;
        thread::scope(|scope| {
            for call in 0..8 {
                let (room, marker) = (&room, &marker);
                scope.spawn(move || {
                    mark_interrupted(room, marker, &format!("s{call}"), true).unwrap();
                    if call == 0 {
                        mark_interrupted(room, marker, "old", false).unwrap();
                    }
                });
            }
        });
        let expected: BTreeSet<_> = (0..8).map(|call| format!("s{call}")).collect();
        assert_eq!(read_interrupted(&marker)?, expected);
        Ok(())
    }

    #[test]
    fn a_result_carries_its_warning_in_one_field_only() -> Result<()> {
        let mut turn = turn(Some("s"), Some("reply"), Usage::default())?;
        let warning = "Workspace changes between snapshots shared with chair 2";
        turn.warning = Some(TurnReport {
            warning: Some(warning.into()),
            merge: None,
        });
        let result = turn.result("codex", &Config::default());
        assert_eq!(result["warning"], warning);
        assert!(result.get("warnings").is_none(), "{result}");
        Ok(())
    }

    #[test]
    fn built_in_agents_run_on_the_primary_even_from_another_accounts_session() {
        const CHILD: &str = "ROOMIA_PRIMARY_ENV_TEST_CHILD";
        if env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "adapter::tests::built_in_agents_run_on_the_primary_even_from_another_accounts_session",
                ])
                .env_clear()
                .env(CHILD, "1")
                .env("HOME", home.path())
                .env("TMPDIR", home.path())
                .current_dir(home.path())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}"
            );
            return;
        }
        let removed = |adapter: &str, session: Option<PathBuf>| {
            let mut cmd = Command::new("true");
            primary_env(&mut cmd, adapter, session);
            cmd.get_envs()
                .filter(|(_, value)| value.is_none())
                .map(|(key, _)| key.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let home = tempfile::tempdir().unwrap();
        let other = Some(home.path().join("other-account"));
        let claude = removed("claude", other.clone());
        for name in [
            "CLAUDE_CONFIG_DIR",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
        ] {
            assert!(claude.iter().any(|key| key == name), "{claude:?}");
        }
        assert!(!claude.iter().any(|key| key == "OPENAI_API_KEY"));
        let codex = removed("codex", other);
        assert!(codex.iter().any(|key| key == "CODEX_HOME"));
        assert!(codex.iter().any(|key| key == "OPENAI_API_KEY"));
        // The primary's own session (or an explicit `CLAUDE_CONFIG_DIR=~/.claude`) is kept.
        assert!(removed("claude", quota::primary_dir("claude")).is_empty());
        assert!(removed("opencode", Some("/x".into())).is_empty());
        // Every call drops the leader's name so a called agent never takes the leader's place.
        let mut cmd = Command::new("true");
        Config::default().env_args(&mut cmd, "opencode");
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "ROOMIA_LEADER" && value.is_none())
        );
    }

    /// #340: a follow-up on a job hands the CLI the key saved for its account, and a login account
    /// gets none, whether from a file left in its folder or from the caller's environment.
    #[test]
    fn a_follow_up_call_signs_in_with_the_saved_key_of_its_account() -> Result<()> {
        const CHILD: &str = "ROOMIA_SAVED_LOGIN_TEST_CHILD";
        if env::var_os(CHILD).is_none() {
            let home = crate::canonical_tempdir()?;
            let output = Command::new(env::current_exe()?)
                .args([
                    "--exact",
                    "adapter::tests::a_follow_up_call_signs_in_with_the_saved_key_of_its_account",
                ])
                .env(CHILD, "1")
                .env("HOME", home.path())
                .env("XDG_CONFIG_HOME", home.path().join(".config"))
                .env("XDG_DATA_HOME", home.path().join("data"))
                .env("XDG_STATE_HOME", home.path().join("state"))
                .env("XDG_CACHE_HOME", home.path().join("cache"))
                .env("ANTHROPIC_API_KEY", "inherited")
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "stdout: {stdout}\nstderr: {stderr}"
            );
            return Ok(());
        }

        let root = quota::config_root().context("no config folder")?;
        let dir = root.join("accounts/claude2");
        roomia_platform::fs::create_private_dir(&dir)?;
        let file = dir.join(".roomia-secret");
        roomia_platform::fs::write_private(&file, b"sk-fake-saved\n")?;
        let temp = crate::canonical_tempdir()?;
        let room = Room::init(temp.path())?;
        for (auth, key) in [("key", Some("sk-fake-saved")), ("login", None)] {
            let accounts = json!({"claude2": {"service": "claude", "dir": dir, "auth": auth}});
            fs::write(root.join("accounts.json"), accounts.to_string())?;
            let config = Config::default();
            let (_, config) =
                checkout_call_config(&room, "claude2", config, Continue::Latest(false))?;
            assert!(!format!("{config:?}").contains("sk-fake-saved"));
            assert!(config.hidden_account_dirs.contains(&dir));
            let mut cmd = Command::new("true");
            config.env_args(&mut cmd, "claude");
            let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
            assert_eq!(
                envs[std::ffi::OsStr::new("ANTHROPIC_API_KEY")],
                key.map(std::ffi::OsStr::new),
                "{auth}"
            );
        }
        assert_eq!(fs::read_to_string(file)?, "sk-fake-saved\n");
        Ok(())
    }

    #[test]
    fn prompt_appends_the_selected_notes_and_reply_budget() -> Result<()> {
        let dir = crate::canonical_tempdir()?;
        let room_path = dir.path().join("room");
        let room = Room::init_with_workspace(&room_path, Some(dir.path()))?;
        room.write_board(
            "# Board\n\n## Now (today)\nCurrent work.\n### Detail\nMore.\n\n## Next\nLater.\n\n## Decisions\nAgreed.\n\n## Rules\nOther.\n",
        )?;
        let default = |notes| {
            workspace_prompt(
                &room,
                "Do the task",
                PromptOptions::default(),
                notes,
                false,
                true,
            )
        };
        assert!(!default(None)?.contains("for project notes"));
        fs::write(dir.path().join("AGENTS.md"), "")?;
        assert!(default(None)?.contains("AGENTS.md for project notes"));
        fs::create_dir(dir.path().join("crates"))?;
        fs::write(dir.path().join("crates/NOTES.md"), "")?;
        let pointer = default(None)?;
        assert!(pointer.starts_with("Do the task\n\n"));
        let line = pointer.lines().nth(2).unwrap();
        for path in [
            dir.path().join("crates/NOTES.md"),
            room.path().join("board.md"),
            room.path().join("minutes.md"),
        ] {
            assert!(line.contains(path.to_str().unwrap()));
        }
        assert!(pointer.ends_with("Reply in at most 5 lines; put details in files."));
        assert!(pointer.contains("name it in your reply and say what blocked it."));
        assert!(!pointer.contains("Current work."));
        fs::write(dir.path().join("NOTES.md"), "")?;
        assert!(!default(None)?.contains("crates/NOTES.md"));
        assert!(default(Some(Path::new("AGENTS.md")))?.contains("AGENTS.md for project notes"));
        let brief = workspace_prompt(
            &room,
            "Do the task",
            PromptOptions {
                notes: Notes::Brief,
                reply_lines: 2,
                report: true,
            },
            None,
            false,
            true,
        )?;
        assert!(brief.contains("## Now (today)\nCurrent work.\n### Detail\nMore."));
        assert!(brief.contains("## Decisions\nAgreed."));
        assert!(!brief.contains("Later."));
        assert!(!brief.contains("Other."));
        assert!(brief.ends_with("Reply in at most 2 lines; put details in files."));
        let none = workspace_prompt(
            &room,
            "Do the task",
            PromptOptions {
                notes: Notes::None,
                reply_lines: 0,
                report: true,
            },
            None,
            false,
            true,
        )?;
        assert_eq!(none, "Do the task");
        Ok(())
    }

    /// One call through `call` with a fake agent that replies `reply`. Returns the prompt it got,
    /// with the temporary directory shown as `$TMP`, and the job's session note if one was filed.
    fn fake_call(
        vault: bool,
        room_toml: &str,
        prompt: PromptOptions,
        estimate: Option<f64>,
        reply: &str,
    ) -> Result<(String, Option<String>)> {
        // No workspace repository: the shared checkout needs none and the call stays simple.
        let temp = crate::canonical_tempdir()?;
        let room = Room::init(temp.path().join(".roomia"))?;
        fs::write(room.path().join("room.toml"), room_toml)?;
        let workspace = room.workspace();
        if vault {
            Vault::init(room.path(), &workspace)?;
        }
        let config = Config {
            home: temp.path().to_path_buf(),
            worktree: Some(false),
            estimate,
            prompt,
            ..Config::default()
        };
        let mut seen = String::new();
        call(
            "codex",
            &room,
            &config,
            "Do the task",
            |_, _, _, _, prompt| {
                seen = prompt.to_owned();
                turn(Some("sess-report"), Some(reply), Usage::default())
            },
        )?;
        let notes = room.path().join("vault/sessions");
        let note = fs::read_dir(&notes)
            .ok()
            .and_then(|mut months| months.next())
            .and_then(|month| fs::read_dir(month.ok()?.path()).ok()?.next())
            .map(|note| fs::read_to_string(note?.path()))
            .transpose()?;
        let tmp = temp.path().to_str().context("temp path")?;
        Ok((seen.replace(tmp, "$TMP"), note))
    }

    /// Everything the prompt adds after the task and the notes line.
    /// The prompt after its file pointers, with `/` for the separators of the paths in it.
    fn ending(prompt: &str) -> String {
        let notes = prompt.find(" for minutes. Put deliverables in ").unwrap();
        let rest = &prompt[notes..];
        rest[rest.find("\n\n").map_or(rest.len(), |end| end + 2)..].replace('\\', "/")
    }

    const FULL_REPORT: &str = "Done: changed `a.rs` to fix the parser.\nLeft: nothing\n";

    #[test]
    fn report_suffix_replaces_the_draft_line_and_footer() -> Result<()> {
        let room_toml = "[calls]\nreport_after_minutes = 5\n";
        let reply_lines = |lines| PromptOptions {
            reply_lines: lines,
            ..PromptOptions::default()
        };

        // Long form: an estimate at or past `report_after_minutes`. `{n}` is reply_lines + 3.
        let (long, note) = fake_call(true, room_toml, reply_lines(5), Some(10.0), FULL_REPORT)?;
        let cap_on = "Role junior. Scope writable. Checkout shared. Report on. If already satisfied, say so and stop without changes.";
        assert_eq!(
            ending(&long),
            format!(
                "Your final reply is your report. Roomia files it as this job's note in the project log, and the leader reads it. If the task asks for an answer in a set format, give that answer first, then the report. Write plain sentences, at most 8 lines, and leave out a label with nothing under it. Name files, commands and concepts exactly as in the code; roomia links them.\n\
                 Done: what you changed or found, and why. Name each file.\n\
                 Went wrong: errors, dead ends, your own mistakes, and any verification step you could not run, with what blocked it.\n\
                 Learned: one line per fact the code does not show, as `name: fact`. If a vault note is wrong, `name: wrong: what is true`.\n\
                 Decisions: a choice you made and the alternative you rejected.\n\
                 Left: what is unfinished or should be checked; \"nothing\" if nothing.{JOB_FACTS}\n\n\
                 {cap_on}"
            ),
            "{long}"
        );
        // A fake agent's report gives a `report: full` session note.
        let note = note.context("session note")?;
        assert_eq!(
            crate::vault::note::Note::parse(&note).field("report"),
            Some("full"),
            "{note}"
        );
        // With reply_lines = 0 the sentence about at most {n} lines is dropped.
        let (unbounded, _) = fake_call(true, room_toml, reply_lines(0), Some(10.0), "x")?;
        assert!(
            ending(&unbounded).starts_with(
                "Your final reply is your report. Roomia files it as this job's note in the project log, and the leader reads it. If the task asks for an answer in a set format, give that answer first, then the report. Write plain sentences, and leave out a label"
            ),
            "{unbounded}"
        );

        // Short form: an estimate under `report_after_minutes`, or none.
        for estimate in [Some(4.9), None] {
            let (short, _) = fake_call(true, room_toml, reply_lines(5), estimate, "x")?;
            assert_eq!(
                ending(&short),
                format!(
                    "Your final reply is your report, in two lines: `Done: ...` and `Left: ...` (\"nothing\" is fine). Add `Went wrong:` or `Learned: name: fact` only if there is one. If the task asks for an answer in a set format, give it first.{JOB_FACTS}\n\n\
                     {cap_on}"
                ),
                "{short}"
            );
        }

        // Neither form keeps the Draft line, the verification line or the footer.
        for prompt in [&long, &unbounded] {
            assert!(!prompt.contains("Draft: "), "{prompt}");
            assert!(!prompt.contains("verification step requested"), "{prompt}");
            assert!(!prompt.contains("Reply in at most"), "{prompt}");
        }
        Ok(())
    }

    #[test]
    fn report_off_keeps_the_draft_line_and_footer() -> Result<()> {
        let cap_off = "Role junior. Scope writable. Checkout shared. Report off. If already satisfied, say so and stop without changes.";
        let old = |draft: &str| {
            format!(
                "If you cannot run a verification step requested in the task, name it in your reply and say what blocked it.\n\n\
                 Reply in at most 5 lines; put details in files.{draft}\n\n\
                 {cap_off}"
            )
        };
        let draft = |id: &str| {
            format!(
                "\n\nDraft: $TMP/.roomia/vault/.drafts/{id}/note.md (fill only if you learned something; empty is normal)"
            )
        };
        let job_id = |note: &Option<String>| -> Result<String> {
            let note = note.as_deref().context("session note")?;
            Ok(crate::vault::note::Note::parse(note)
                .field("job")
                .context("job field")?
                .to_owned())
        };

        // `report: false` (`call_agent` `report`, `roomia call --no-report`).
        let off = PromptOptions {
            report: false,
            ..PromptOptions::default()
        };
        let (prompt, note) = fake_call(true, "", off, None, FULL_REPORT)?;
        assert_eq!(ending(&prompt), old(&draft(&job_id(&note)?)), "{prompt}");
        let note = note.unwrap();
        assert_eq!(
            crate::vault::note::Note::parse(&note).field("report"),
            Some("off"),
            "{note}"
        );

        // `[vault] report = false` in room.toml.
        let (prompt, note) = fake_call(
            true,
            "[vault]\nreport = false\n",
            PromptOptions::default(),
            None,
            FULL_REPORT,
        )?;
        assert_eq!(ending(&prompt), old(&draft(&job_id(&note)?)), "{prompt}");

        // A room without a vault: nothing files the report, so the prompt is today's.
        let (prompt, note) = fake_call(false, "", PromptOptions::default(), None, FULL_REPORT)?;
        assert_eq!(ending(&prompt), old(""), "{prompt}");
        assert!(note.is_none());
        Ok(())
    }

    #[test]
    fn worker_prompt_ends_with_resolved_capabilities_footer() -> Result<()> {
        // Junior read-only shared call with report off.
        let temp = crate::canonical_tempdir()?;
        let room = Room::init(temp.path().join(".roomia"))?;
        let junior = Config {
            home: temp.path().to_path_buf(),
            role: Some("junior".into()),
            read_only: true,
            worktree: Some(false),
            prompt: PromptOptions {
                report: false,
                ..PromptOptions::default()
            },
            ..Config::default()
        };
        let mut seen = String::new();
        call("codex", &room, &junior, "Inspect", |_, _, _, _, prompt| {
            seen = prompt.to_owned();
            turn(Some("sess-ro"), Some("ok"), Usage::default())
        })?;
        assert!(
            seen.ends_with(
                "\n\nRole junior. Scope read-only. Checkout shared. Report off. If already satisfied, say so and stop without changes."
            ),
            "{seen}"
        );
        assert!(!seen.contains("This call is read-only."), "{seen}");

        // Senior is switched off by default outside Linux, so the senior half runs only there.
        if !cfg!(target_os = "linux") {
            return Ok(());
        }
        // Senior writable own-checkout call with report on.
        let (temp, room, project) = git_room()?;
        Vault::init(room.path(), &project)?;
        let senior = Config {
            role: Some("senior".into()),
            role_approved: true,
            ..checkout_config(&temp)
        };
        let mut seen = String::new();
        call(
            "codex",
            &room,
            &senior,
            "Implement",
            |_, _, _, _, prompt| {
                seen = prompt.to_owned();
                turn(Some("sess-sr"), Some(FULL_REPORT), Usage::default())
            },
        )?;
        assert!(
            seen.ends_with(
                "\n\nRole senior. Scope writable. Checkout own. Report on. If already satisfied, say so and stop without changes."
            ),
            "{seen}"
        );
        assert!(
            seen.contains("This checkout is reserved for your chair."),
            "{seen}"
        );
        assert!(seen.contains("Your final reply is your report"), "{seen}");
        Ok(())
    }

    /// #384: with the built-in role instructions the prompt keeps only what changes per job —
    /// the gate's commands, the report form — while a custom instructions file keeps the fixed
    /// parts, so a replaced role file is not left without the report format the vault parses.
    #[test]
    fn built_in_role_instructions_replace_the_fixed_prompt_parts() -> Result<()> {
        let (temp, room, project) = git_room()?;
        fs::write(
            room.path().join("room.toml"),
            "[tests]\ncommand = \"cargo test --workspace\"\n",
        )?;
        Vault::init(room.path(), &project)?;
        let instructions = temp.path().join("instructions.md");
        fs::write(
            &instructions,
            worker_folders::built_in("junior").context("built-in")?,
        )?;
        let worker = || {
            Some(WorkerCall {
                instructions: Some(instructions.clone()),
                ..WorkerCall::default()
            })
        };
        let mut seen = String::new();
        call(
            "codex",
            &room,
            &Config {
                worker: worker(),
                ..checkout_config(&temp)
            },
            "Implement",
            |_, _, _, _, prompt| {
                seen = prompt.to_owned();
                turn(Some("sess-bi"), Some(FULL_REPORT), Usage::default())
            },
        )?;
        assert!(
            !seen.contains("This checkout is reserved for your chair."),
            "{seen}"
        );
        assert!(!seen.contains("Checks that run automatically"), "{seen}");
        assert!(
            seen.contains("Merge queue checks:\n- `cargo test --workspace`"),
            "{seen}"
        );
        assert!(!seen.contains("Your final reply is your report"), "{seen}");
        assert!(!seen.contains(JOB_FACTS), "{seen}");
        assert!(!seen.contains("verification step requested"), "{seen}");
        assert!(seen.contains("Report form: short."), "{seen}");

        // A replaced role file keeps the fixed parts.
        fs::write(&instructions, "Be brief.")?;
        let mut seen = String::new();
        call(
            "codex",
            &room,
            &Config {
                worker: worker(),
                ..checkout_config(&temp)
            },
            "Implement",
            |_, _, _, _, prompt| {
                seen = prompt.to_owned();
                turn(Some("sess-custom"), Some(FULL_REPORT), Usage::default())
            },
        )?;
        assert!(
            seen.contains("This checkout is reserved for your chair."),
            "{seen}"
        );
        assert!(seen.contains("Checks that run automatically"), "{seen}");
        assert!(seen.contains("Your final reply is your report"), "{seen}");
        assert!(seen.contains(JOB_FACTS), "{seen}");

        // Report off: the built-in instructions also cover the verification line.
        fs::write(
            room.path().join("room.toml"),
            "[tests]\ncommand = \"cargo test --workspace\"\n[vault]\nreport = false\n",
        )?;
        fs::write(
            &instructions,
            worker_folders::built_in("junior").context("built-in")?,
        )?;
        let mut seen = String::new();
        call(
            "codex",
            &room,
            &Config {
                worker: worker(),
                ..checkout_config(&temp)
            },
            "Implement",
            |_, _, _, _, prompt| {
                seen = prompt.to_owned();
                turn(Some("sess-bi-off"), Some("ok"), Usage::default())
            },
        )?;
        assert!(!seen.contains("verification step requested"), "{seen}");
        assert!(seen.contains("Reply in at most"), "{seen}");
        Ok(())
    }

    const CLAIMED: &str = "pub fn hold_lock() {\n    let first = open();\n    wait(first);\n}\n";

    /// Stores a claim on line 2 of `file`.
    fn claim_line(vault: &Vault, text: &str, file: &str) -> Result<()> {
        let actor = crate::vault::NoteActor::Agent {
            writer: "claude2",
            job: "j4x9z",
        };
        let evidence = vault.quote(file, 2, 2)?;
        vault.file_claim(actor, text, vec![evidence])?;
        Ok(())
    }

    /// The prompt of a call about `src/lock.rs` in a room with the wiki off and, if asked, one
    /// claim on `claimed`.
    fn prompt_with_claim(claimed: Option<&str>) -> Result<String> {
        let temp = crate::canonical_tempdir()?;
        let room = Room::init(temp.path().join(".roomia"))?;
        fs::write(room.path().join("room.toml"), "[vault]\nwiki = false\n")?;
        let workspace = room.workspace();
        let vault = Vault::init(room.path(), &workspace)?;
        fs::create_dir(workspace.join("src"))?;
        fs::write(workspace.join("src/lock.rs"), CLAIMED)?;
        fs::write(workspace.join("src/other.rs"), CLAIMED)?;
        if let Some(file) = claimed {
            claim_line(&vault, "Opening comes first", file)?;
        }
        let config = Config {
            home: temp.path().to_path_buf(),
            worktree: Some(false),
            ..Config::default()
        };
        let mut seen = String::new();
        call(
            "codex",
            &room,
            &config,
            "Fix src/lock.rs",
            |_, _, _, _, prompt| {
                seen = prompt.to_owned();
                turn(Some("sess-facts"), Some("ok"), Usage::default())
            },
        )?;
        let tmp = temp.path().to_str().context("temp path")?;
        Ok(seen.replace(tmp, "$TMP"))
    }

    #[test]
    fn facts_join_the_prompt_and_no_facts_leave_it_byte_identical() -> Result<()> {
        let block = "\n\nFacts about this code, checked against your checkout:\n\
                     - Opening comes first (src/lock.rs:2)";
        let without = prompt_with_claim(None)?;
        // A claim the task does not touch adds nothing.
        assert_eq!(prompt_with_claim(Some("src/other.rs"))?, without);
        let with = prompt_with_claim(Some("src/lock.rs"))?;
        assert!(with.contains(block), "{with}");
        assert_eq!(with.replacen(block, "", 1), without);
        Ok(())
    }

    #[test]
    fn landed_report_teaches_the_next_call_with_wiki_off() -> Result<()> {
        let (temp, room, project) = git_room()?;
        fs::write(room.path().join("room.toml"), "[vault]\nwiki = false\n")?;
        git_out(&project, &["mv", "seed", "lock.rs"])?;
        git_out(
            &project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@localhost",
                "commit",
                "-qm",
                "lock",
            ],
        )?;
        let vault = Vault::init(room.path(), &project)?;
        let config = checkout_config(&temp);
        let reply = "Done: changed lock.rs.\nLeft: nothing\n@@claim Opening comes first.\n@@quote lock.rs 2-2\n@@claim Bad range.\n@@quote lock.rs 99-100";
        let first = call(
            "codex",
            &room,
            &config,
            "Fix lock.rs",
            |checkout, _, _, _, prompt| {
                assert!(prompt.contains(JOB_FACTS));
                fs::write(checkout.workspace().join("lock.rs"), CLAIMED)?;
                turn(Some("sess-write"), Some(reply), Usage::default())
            },
        )?;
        assert_eq!(first.text, reply);
        // A synchronous call declares no paths, so its edit waits for leader review.
        let pending = only_job(&room)?;
        let id = pending["id"].as_str().context("job id")?;
        let review = Jobs::new(&room).review_diff(&room, id)?;
        assert!(
            review["diff"]
                .as_str()
                .is_some_and(|diff| diff.contains("hold_lock"))
        );
        assert!(vault.claims()?.claims.is_empty());
        let receipt = review["receipt"].as_str().context("review receipt")?;
        let approved = merge_queue::approve_review(&room, id, receipt, "Checked hold_lock")?;
        assert_eq!(
            fs::read_to_string(project.join("lock.rs"))?,
            CLAIMED,
            "{approved}"
        );
        let job = only_job(&room)?;
        assert!(
            job["warnings"]
                .to_string()
                .contains("cannot quote 99 to 100"),
            "{job}"
        );
        let claims = vault.claims()?.claims;
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].writer, "codex");
        assert_eq!(claims[0].job.as_deref(), job["id"].as_str());
        call(
            "codex",
            &room,
            &config,
            "Review lock.rs",
            |_, _, _, _, prompt| {
                assert!(
                    prompt.contains("Opening comes first. (lock.rs:2)"),
                    "{prompt}"
                );
                assert!(!prompt.contains("Bad range. (lock.rs:"));
                turn(Some("sess-read"), Some(FULL_REPORT), Usage::default())
            },
        )?;
        Ok(())
    }

    #[test]
    fn facts_are_checked_in_the_jobs_own_checkout() -> Result<()> {
        let (temp, room, project) = git_room()?;
        let vault = Vault::init(room.path(), &project)?;
        fs::create_dir(project.join("src"))?;
        fs::write(project.join("src/lock.rs"), CLAIMED)?;
        git_out(&project, &["add", "src/lock.rs"])?;
        git_out(
            &project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@localhost",
                "commit",
                "-qm",
                "lock",
            ],
        )?;
        // Untracked, so current in the workspace and absent from the job's checkout.
        fs::write(project.join("src/draft.rs"), CLAIMED)?;
        claim_line(&vault, "Opening comes first", "src/lock.rs")?;
        claim_line(&vault, "Only in the workspace", "src/draft.rs")?;

        let mut seen = String::new();
        call(
            "codex",
            &room,
            &checkout_config(&temp),
            "Fix src/lock.rs and src/draft.rs",
            |_, _, _, _, prompt| {
                seen = prompt.to_owned();
                turn(Some("sess-own"), Some("ok"), Usage::default())
            },
        )?;
        assert!(seen.contains("Checkout own."), "{seen}");
        assert!(
            seen.contains("\n- Opening comes first (src/lock.rs:2)"),
            "{seen}"
        );
        assert!(!seen.contains("Only in the workspace"), "{seen}");
        Ok(())
    }

    /// The prompt of a call in a room whose room.toml holds exactly `room_toml`.
    fn prompt_in_room(room_toml: &str) -> Result<String> {
        let temp = crate::canonical_tempdir()?;
        let room = Room::init(temp.path().join(".roomia"))?;
        fs::write(room.path().join("room.toml"), room_toml)?;
        let config = Config {
            home: temp.path().to_path_buf(),
            worktree: Some(false),
            ..Config::default()
        };
        let mut seen = String::new();
        call("codex", &room, &config, "Fix it", |_, _, _, _, prompt| {
            seen = prompt.to_owned();
            turn(Some("sess-gate"), Some("ok"), Usage::default())
        })?;
        Ok(seen)
    }

    #[test]
    fn gate_commands_join_the_prompt_only_when_tests_are_configured() -> Result<()> {
        let configured = "[tests]\ncommand = \"cargo test --workspace\"\n";
        let seen = prompt_in_room(configured)?;
        let block = "Checks that run automatically when your work lands; the merge queue runs \
                     them, so do not run them yourself:\n- `cargo test --workspace`";
        assert!(seen.contains(block), "{seen}");

        // No [tests]: the gate lands without tests, so the prompt stays as it was.
        let seen = prompt_in_room("")?;
        assert!(!seen.contains("Checks that run automatically"), "{seen}");
        Ok(())
    }

    #[test]
    fn gate_commands_match_the_plan_for_the_declared_paths() -> Result<()> {
        let temp = crate::canonical_tempdir()?;
        let room = Room::init(temp.path().join(".roomia"))?;
        fs::write(
            room.path().join("room.toml"),
            "[tests]\ncommand = \"cargo test --workspace\"\n\
             [tests.folders]\n\"crates/app\" = \"cargo test -p app\"\n",
        )?;
        let policy = RoomPolicy::load(room.path())?;
        let checkout = room.workspace();
        // Nothing declared: the plan falls back to the root command, as the gate's does.
        let block = gate_commands_block(&room, &policy, &checkout, &[], false).context("block")?;
        assert_eq!(
            block,
            "Checks that run automatically when your work lands; the merge queue runs them, \
             so do not run them yourself:\n- `cargo test --workspace`"
        );
        // A change under the folder selects its command instead of the root one.
        let block = gate_commands_block(
            &room,
            &policy,
            &checkout,
            &[PathBuf::from("crates/app/src/main.rs")],
            false,
        )
        .context("block")?;
        let folder = Path::new("crates").join("app");
        assert!(
            block.contains(&format!("- `cargo test -p app` (in {})", folder.display())),
            "{block}"
        );
        assert!(!block.contains("cargo test --workspace"), "{block}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn idle_limit_counts_partial_stdout_and_stderr_but_hard_limit_still_applies() -> Result<()> {
        // The margins are wide enough that a loaded machine cannot stretch a `sleep` plus a
        // process spawn past the idle limit, nor the five short sleeps past the hard limit.
        let idle = Duration::from_millis(500);
        let hard = Duration::from_millis(1500);
        let limits = ProcessLimits {
            idle: Some(idle),
            ..hard.into()
        };
        let mut silent = roomia_platform::shell::posix();
        silent.args(["-c", "/bin/sleep 5"]);
        let error = spawn(silent, limits, |_| Ok(())).err().unwrap();
        assert!(
            matches!(error.downcast_ref::<CallTimeout>(), Some(CallTimeout::Idle(limit)) if *limit == idle)
        );

        for output in ["printf x", "printf x >&2"] {
            let mut active = roomia_platform::shell::posix();
            active.args([
                "-c",
                &format!("while :; do {output}; /bin/sleep 0.05; done"),
            ]);
            let error = spawn(active, limits, |_| Ok(())).err().unwrap();
            assert!(
                matches!(error.downcast_ref::<CallTimeout>(), Some(CallTimeout::Hard(limit)) if *limit == hard)
            );
        }
        let mut succeeds = roomia_platform::shell::posix();
        succeeds.args([
            "-c",
            "for n in 1 2 3 4 5; do printf x; /bin/sleep 0.08; done",
        ]);
        let mut lines = Vec::new();
        let output = spawn(succeeds, limits, |line| {
            lines.push(line.to_vec());
            Ok(())
        })?;
        assert!(output.status.success());
        assert_eq!(output.stdout, b"xxxxx");
        assert_eq!(lines, [b"xxxxx".to_vec()]);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn file_changes_in_watched_directories_reset_the_idle_timer() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let idle = Duration::from_secs(1);
        let limits = ProcessLimits {
            idle: Some(idle),
            ..Duration::from_secs(10).into()
        };
        // Silent on stdout and stderr, but writes a file every 100 ms for about 2.5 s. The idle
        // limit leaves almost a second of slack per write, so a busy machine cannot stall the
        // child or the poll loop long enough to trip it.
        let script = format!(
            "for n in $(seq 1 25); do echo $n > {}/out; /bin/sleep 0.1; done",
            dir.path().display()
        );
        let run = || {
            let mut cmd = roomia_platform::shell::posix();
            cmd.args(["-c", &script]);
            spawn(cmd, limits, |_| Ok(()))
        };
        let watch = activity::watch(
            dir.path(),
            vec![dir.path().to_owned()],
            Duration::from_millis(50),
        );
        assert!(run()?.status.success());
        drop(watch);

        // Without the watch the same silent CLI is killed by the idle timeout.
        let error = run().err().unwrap();
        assert!(matches!(
            error.downcast_ref::<CallTimeout>(),
            Some(CallTimeout::Idle(limit)) if *limit == idle
        ));

        // A watched directory that stays untouched does not keep a silent CLI alive.
        let _watch = activity::watch(
            dir.path(),
            vec![dir.path().to_owned()],
            Duration::from_millis(50),
        );
        let mut silent = roomia_platform::shell::posix();
        silent.args(["-c", "/bin/sleep 5"]);
        let error = spawn(silent, limits, |_| Ok(())).err().unwrap();
        assert!(matches!(
            error.downcast_ref::<CallTimeout>(),
            Some(CallTimeout::Idle(_))
        ));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminate_skips_reaped_child_and_kills_live_child() -> Result<()> {
        let mut exited = Command::new("/bin/true").spawn()?;
        assert!(exited.wait()?.success());
        assert!(!terminate(&mut exited));

        let mut running = Command::new("/bin/sleep");
        running.arg("5");
        let mut child = running.spawn()?;
        assert!(terminate(&mut child));
        assert!(!terminate(&mut child));
        Ok(())
    }

    /// roomwrap on macOS runs the command in a session of its own: stopping the CLI stops it too.
    #[cfg(target_os = "macos")]
    #[test]
    fn terminate_stops_a_child_in_a_session_of_its_own() -> Result<()> {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("pid");
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(r#"perl -MPOSIX -e 'POSIX::setsid(); open(F, ">", $ARGV[0]); print F $$; close F; sleep 300' "$0" & wait"#)
            .arg(&pid_file)
            .process_group(0);
        let mut child = cmd.spawn()?;
        let until = std::time::Instant::now() + Duration::from_secs(10);
        let pid = loop {
            if let Ok(pid) = fs::read_to_string(&pid_file)
                && let Ok(pid) = pid.trim().parse::<i32>()
            {
                break pid;
            }
            anyhow::ensure!(std::time::Instant::now() < until, "the child never started");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(terminate(&mut child));
        let alive = || nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while alive() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive(), "the command in its own session outlived the CLI");
        Ok(())
    }

    fn init_git_repo(dir: &Path) -> Result<()> {
        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.name", "Test"][..],
            &["config", "user.email", "test@example.com"][..],
        ] {
            let status = Command::new("git").args(args).current_dir(dir).status()?;
            anyhow::ensure!(status.success(), "git {args:?} failed");
        }
        fs::write(dir.join("README.md"), "hello\n")?;
        for args in [&["add", "README.md"][..], &["commit", "-m", "initial"][..]] {
            let status = Command::new("git").args(args).current_dir(dir).status()?;
            anyhow::ensure!(status.success(), "git {args:?} failed");
        }
        Ok(())
    }

    /// A job in its own checkout that edited `a.txt` and left `b.txt` alone, in a trusted room.
    #[cfg(unix)]
    struct FormatFixture {
        _temp: tempfile::TempDir,
        room: Room,
        jobs: Jobs,
        job: String,
        worktree: Worktree,
    }

    #[cfg(unix)]
    impl FormatFixture {
        fn new(format: &str) -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let project = roomia_platform::fs::canonicalize(temp.path())?;
            init_git_repo(&project)?;
            for file in ["a.txt", "b.txt"] {
                fs::write(project.join(file), "seed\n")?;
            }
            for args in [
                &["add", "a.txt", "b.txt"][..],
                &["commit", "-m", "seed"][..],
            ] {
                let status = Command::new("git")
                    .args(args)
                    .current_dir(&project)
                    .status()?;
                anyhow::ensure!(status.success(), "git {args:?} failed");
            }
            let room = Room::init(&project)?;
            crate::trust::set(&project, true)?;
            fs::write(
                room.path().join("room.toml"),
                format!("[merge]\nsandbox_tests = false\n{format}\n"),
            )?;
            let jobs = Jobs::new(&room);
            let record = jobs.start(&room, "codex", &Config::default(), "edit", json!({}))?;
            let job = record["id"].as_str().context("job id")?.to_owned();
            let worktree = Worktree::create(&room, &job)?;
            fs::write(worktree.path.join("a.txt"), "job\n")?;
            Ok(Self {
                _temp: temp,
                room,
                jobs,
                job,
                worktree,
            })
        }

        fn format_and_seal(&self) -> Result<String> {
            format_checkout(&self.room, &self.jobs, &self.job, &self.worktree)?;
            self.worktree.seal(&self.job, &[])
        }

        fn read(&self, file: &str) -> Result<String> {
            Ok(fs::read_to_string(self.worktree.path.join(file))?)
        }

        fn record(&self) -> Result<Value> {
            Ok(serde_json::from_slice(&fs::read(
                self.jobs.path(&self.job, "json")?,
            )?)?)
        }
    }

    #[cfg(unix)]
    const APPEND: &str = "echo formatted >> a.txt; echo formatted >> b.txt; echo new > made.txt";

    #[cfg(unix)]
    #[test]
    fn format_edits_of_the_jobs_files_land_and_other_files_are_restored() -> Result<()> {
        let fx = FormatFixture::new(&format!("format = ['{APPEND}', 'echo second >> a.txt']"))?;
        let head = fx.format_and_seal()?;
        assert_eq!(fx.read("a.txt")?, "job\nformatted\nsecond\n");
        assert_eq!(fx.read("b.txt")?, "seed\n");
        assert!(!fx.worktree.path.join("made.txt").exists());
        assert_eq!(fx.worktree.sealed_paths(&head)?, [PathBuf::from("a.txt")]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_format_command_keeps_the_work_and_warns() -> Result<()> {
        let fx = FormatFixture::new(&format!("format = '{APPEND}; echo boom >&2; exit 1'"))?;
        let head = fx.format_and_seal()?;
        assert_eq!(fx.read("a.txt")?, "job\n");
        assert_eq!(fx.read("b.txt")?, "seed\n");
        assert!(!fx.worktree.path.join("made.txt").exists());
        assert_eq!(fx.worktree.sealed_paths(&head)?, [PathBuf::from("a.txt")]);
        let record = fx.record()?;
        let warning = record["warnings"][0].as_str().context("warning")?;
        assert!(
            warning.contains("exit 1") && warning.ends_with(": boom"),
            "{warning}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unset_format_runs_nothing() -> Result<()> {
        let fx = FormatFixture::new("")?;
        fx.format_and_seal()?;
        assert_eq!(fx.read("a.txt")?, "job\n");
        assert!(fx.record()?["warnings"][0].is_null());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn an_approved_commit_is_not_formatted() -> Result<()> {
        let fx = FormatFixture::new(&format!("format = '{APPEND}'"))?;
        let approved = fx.worktree.seal(&fx.job, &[])?;
        let mut record = fx.record()?;
        let at = Utc::now();
        record["reviews"] = json!([{
            "base": fx.worktree.review_base(),
            "commit": approved,
            "requested": at,
            "verdict": {"action": "approved", "reason": "ok", "at": at},
        }]);
        fs::write(fx.jobs.path(&fx.job, "json")?, serde_json::to_vec(&record)?)?;
        assert!(fx.jobs.review_approved_at(&fx.job).is_some());
        assert_eq!(fx.format_and_seal()?, approved);
        assert_eq!(fx.read("a.txt")?, "job\n");
        Ok(())
    }

    #[test]
    fn fix_round_starts_the_quota_share_watch_before_the_agent_runs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        init_git_repo(temp.path())?;
        let room = Room::init(temp.path())?;
        let config = Config::default();
        let role_policy = crate::roles::Policy::load(&room)?;
        let role =
            role_policy.resolve(&room, "codex", "codex", &Default::default(), None, false)?;
        let jobs = Jobs::new(&room);
        let job_record = jobs.start(&room, "codex", &config, "fix", serde_json::json!({}))?;
        let job_id = job_record["id"].as_str().expect("job id");
        let worktree = Worktree::create(&room, job_id)?;
        let run_room = room.in_worktree(&worktree.path);
        let started = worktree.started();
        let vault = Vault::at(room.path(), &room.workspace());
        let marker = room.path().join(".codex.interrupted");
        let watches = std::cell::Cell::new(0);
        let call = FixCall {
            adapter: "codex",
            agent: "codex",
            room: &room,
            run_room: &run_room,
            config: &config,
            role: &role,
            jobs: &jobs,
            job: job_id,
            worktree: &worktree,
            started: &started,
            vault: &vault,
            marker: &marker,
            watch: &|| {
                watches.set(watches.get() + 1);
                None
            },
        };
        let mut watched_when_run = 0;
        let _ = fix_round(
            &call,
            &mut |_room, _config, _role, _session, _prompt| {
                watched_when_run = watches.get();
                bail!("stop here");
            },
            "sess-fix-2",
            None,
            "fix it",
        );
        assert_eq!(
            watched_when_run, 1,
            "the watch starts before the round runs"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fix_round_marks_session_interrupted_when_cancelled_mid_round() -> Result<()> {
        const CHILD: &str = "ROOMIA_FIX_ROUND_CANCEL_TEST_CHILD";
        if env::var_os(CHILD).is_none() {
            let output = Command::new(env::current_exe()?)
                .args([
                    "--exact",
                    "adapter::tests::fix_round_marks_session_interrupted_when_cancelled_mid_round",
                ])
                .env(CHILD, "1")
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "stdout: {stdout}\nstderr: {stderr}"
            );
            return Ok(());
        }

        let temp = tempfile::tempdir()?;
        init_git_repo(temp.path())?;
        let room = Room::init(temp.path())?;
        let config = Config::default();
        let role_policy = crate::roles::Policy::load(&room)?;
        let role =
            role_policy.resolve(&room, "codex", "codex", &Default::default(), None, false)?;
        let jobs = Jobs::new(&room);
        let job_record = jobs.start(&room, "codex", &config, "fix", serde_json::json!({}))?;
        let job_id = job_record["id"].as_str().expect("job id");
        let worktree = Worktree::create(&room, job_id)?;
        let run_room = room.in_worktree(&worktree.path);
        let started = worktree.started();
        let vault = Vault::at(room.path(), &room.workspace());
        let marker = room.path().join(".codex.interrupted");
        let call = FixCall {
            adapter: "codex",
            agent: "codex",
            room: &room,
            run_room: &run_room,
            config: &config,
            role: &role,
            jobs: &jobs,
            job: job_id,
            worktree: &worktree,
            started: &started,
            vault: &vault,
            marker: &marker,
            watch: &|| None,
        };
        let log_file = fs::File::create(temp.path().join("fix.log"))?;
        let outcome = jobs::with_test_output(job_id, log_file, true, || {
            fix_round(
                &call,
                &mut |_room, _config, _role, _session, _prompt| {
                    crate::platform::linux::set_worker_stop(true);
                    bail!("job cancelled");
                },
                "sess-fix-1",
                None,
                "fix it",
            )
        });
        assert!(outcome.is_err());
        assert!(
            read_interrupted(&marker)?.contains("sess-fix-1"),
            "cancelled fix round must mark session interrupted"
        );
        Ok(())
    }

    #[test]
    fn report_failure_still_records_session_and_cost() -> Result<()> {
        let temp = tempfile::tempdir()?;
        init_git_repo(temp.path())?;
        let room = Room::init(temp.path())?;
        let config = Config {
            home: temp.path().to_path_buf(),
            ..Config::default()
        };
        let outcome = call(
            "codex",
            &room,
            &config,
            "do work",
            |run_room, _, _, _, _| {
                // Break the worktree's `.git` pointer so `worktree.report(before)` fails.
                fs::write(
                    run_room.workspace().join(".git"),
                    "gitdir: /nonexistent/path\n",
                )?;
                turn(
                    Some("sess-w6"),
                    Some("done"),
                    Usage {
                        input_tokens: 500,
                        cached_tokens: 100,
                        output_tokens: 50,
                    },
                )
            },
        );
        assert!(outcome.is_err(), "broken worktree report must return Err");
        assert_eq!(room.session("codex").as_deref(), Some("sess-w6"));
        let costs = fs::read_to_string(room.path().join("costs.log"))?;
        assert!(
            costs.contains("sess-w6"),
            "costs.log missing session: {costs}"
        );
        assert!(costs.contains("500"), "costs.log missing usage: {costs}");
        Ok(())
    }

    // C13: a job stopped at a limit is saved and recorded, not failed.

    /// A Git project with one commit and its room, for calls that run in a job checkout.
    fn git_room() -> Result<(tempfile::TempDir, Room, PathBuf)> {
        let temp = tempfile::tempdir()?;
        let project = roomia_platform::fs::canonicalize(temp.path())?.join("project");
        fs::create_dir(&project)?;
        fs::write(project.join("seed"), "seed\n")?;
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", "seed"],
            &["commit", "-qm", "base"],
        ] {
            let output = crate::test_git(&project)
                .current_dir(&project)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@localhost")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@localhost")
                .args(args)
                .output()?;
            anyhow::ensure!(output.status.success(), "git {args:?} failed");
        }
        let room = Room::init(&project)?;
        Ok((temp, room, project))
    }

    /// The record of the only job in the room, as written.
    fn only_job(room: &Room) -> Result<Value> {
        let mut records = fs::read_dir(room.path().join("jobs"))?
            .map(|entry| Ok(entry?.path()))
            .collect::<Result<Vec<_>>>()?;
        records.retain(|path| path.extension() == Some(OsStr::new("json")));
        anyhow::ensure!(records.len() == 1, "jobs: {records:?}");
        Ok(serde_json::from_slice(&fs::read(&records[0])?)?)
    }

    fn git_out(project: &Path, args: &[&str]) -> Result<String> {
        let output = crate::test_git(project)
            .current_dir(project)
            .args(args)
            .output()?;
        anyhow::ensure!(output.status.success(), "git {args:?} failed");
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn checkout_config(temp: &tempfile::TempDir) -> Config {
        Config {
            home: temp.path().to_path_buf(),
            worktree: Some(true),
            ..Config::default()
        }
    }

    /// Asserts the job ended `stopped_at_limit` with `kind`, its work saved on its branch and in
    /// its patch, and returns the record.
    fn assert_stopped(room: &Room, project: &Path, kind: &str, files: &[&str]) -> Result<Value> {
        let job = only_job(room)?;
        let id = job["id"].as_str().context("id")?;
        assert_eq!(job["status"], "stopped_at_limit", "{job:#}");
        assert_eq!(job["stop"]["kind"], kind, "{job:#}");
        assert!(job.get("violation").is_none(), "{job:#}");
        let work = &job["work"];
        assert_eq!(work["files"], json!(files), "{job:#}");
        let branch = format!("roomia/job/{id}");
        assert_eq!(work["branch"], branch.as_str());
        assert_eq!(
            git_out(project, &["rev-parse", &format!("refs/heads/{branch}")])?,
            work["commit"].as_str().context("commit")?
        );
        assert!(
            Path::new(work["patch"].as_str().context("patch")?).is_file(),
            "{job:#}"
        );
        // The checkout is kept, and its recovery steps are not pasted into the job text.
        assert!(Path::new(work["worktree"].as_str().context("worktree")?).is_dir());
        assert!(job.get("workspace_warning").is_none(), "{job:#}");
        assert!(
            !job["error"]
                .as_str()
                .unwrap_or_default()
                .contains("Job worktree retained at"),
            "{job:#}"
        );
        // Never merged: the room branch did not move.
        assert_eq!(git_out(project, &["log", "--format=%s", "-1"])?, "base");
        Ok(job)
    }

    #[test]
    fn hard_cap_is_a_stop_not_a_violation() -> Result<()> {
        let (temp, room, project) = git_room()?;
        let error = call(
            "codex",
            &room,
            &checkout_config(&temp),
            "Do the task",
            |run_room, _, _, _, _| {
                for name in ["a.rs", "b.rs"] {
                    fs::write(run_room.workspace().join(name), "work\n")?;
                }
                turn(
                    Some("sess-cap"),
                    Some("half done"),
                    Usage {
                        input_tokens: 900_000_000,
                        ..Usage::default()
                    },
                )
            },
        )
        .err()
        .context("the call passed its hard cap")?;
        assert!(error.is::<roles::HardCapReached>(), "{error:#}");
        assert!(!format!("{error:#}").contains("Job worktree retained at"));

        let job = assert_stopped(&room, &project, "hard_token_cap", &["a.rs", "b.rs"])?;
        assert_eq!(job["stop"]["before_or_after"], "after");
        assert!(
            job["stop"]["limit"]
                .as_str()
                .is_some_and(|limit| limit.contains("hard token cap")),
            "{job:#}"
        );
        assert!(job["work"]["tokens"].as_u64() >= Some(900_000_000));
        assert_eq!(job["work"]["depth"], 1);
        assert_eq!(job["partial_work"], true);
        // The session is marked interrupted: a later `continue` does not resume it blindly.
        let marker = fs::read_to_string(room.path().join(".codex.interrupted"))?;
        assert!(marker.contains("sess-cap"), "{marker}");
        // A sync call answers the leader directly. Run in the background (what the detached
        // runner records), the stop is logged as an event that carries the leader's ask.
        let id = job["id"].as_str().unwrap();
        assert!(crate::events::load(room.path()).is_empty());
        let record = room.path().join(format!("jobs/{id}.json"));
        let mut background = job.clone();
        background["background"] = true.into();
        fs::write(&record, serde_json::to_vec(&background)?)?;
        Jobs::new(&room).sync_events(true)?;
        let event = crate::events::load(room.path())
            .into_iter()
            .find(|event| event.kind == crate::events::Kind::StoppedAtLimit)
            .context("stopped_at_limit event")?;
        assert_eq!(
            event.line,
            format!("{id}: stopped at limit (saved: roomia/job/{id})")
        );
        let text = event.text.context("event text")?;
        assert!(text.contains("was stopped at a limit"), "{text}");
        assert!(text.contains("Changed: 2 files, +2 -0."), "{text}");
        Ok(())
    }

    #[test]
    fn hard_cap_error_names_the_interns_kept_deliverable() -> Result<()> {
        let (temp, _, project) = git_room()?;
        let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
        let config = Config {
            role: Some("intern".into()),
            ..checkout_config(&temp)
        };
        let report = room.deliverables().join("report.md");
        let error = call(
            "codex",
            &room,
            &config,
            "Review the project and write a report",
            |_, _, _, _, _| {
                fs::write(&report, "Study results\n")?;
                // Windows needs write access to change a file's times.
                fs::OpenOptions::new()
                    .write(true)
                    .open(&report)?
                    .set_modified(SystemTime::now() - Duration::from_secs(60))?;
                turn(
                    Some("sess-cap"),
                    Some("Report written"),
                    Usage {
                        input_tokens: 360_001,
                        ..Usage::default()
                    },
                )
            },
        )
        .err()
        .context("the intern passed its hard cap")?;

        assert!(error.is::<roles::HardCapReached>(), "{error:#}");
        let job = only_job(&room)?;
        assert_eq!(job["status"], "stopped_at_limit", "{job:#}");
        assert_eq!(job["stop"]["kind"], "hard_token_cap", "{job:#}");
        assert_eq!(job["partial_work"], true, "{job:#}");
        assert_eq!(
            job["error"],
            "Job stopped at the hard token cap with deliverables kept on disk (.roomia/deliverables/report.md): intern role hard token cap exceeded: 360001 > 360000"
        );
        let result = Jobs::new(&room).result(job["id"].as_str().context("id")?);
        let message = result.unwrap_err().to_string();
        assert!(
            message.contains("Deliverables kept on disk: .roomia/deliverables/report.md."),
            "{message}"
        );
        assert_eq!(fs::read_to_string(report)?, "Study results\n");
        Ok(())
    }

    #[test]
    fn share_reached_ends_stopped_at_limit() -> Result<()> {
        let (temp, room, project) = git_room()?;
        let error = call(
            "codex",
            &room,
            &checkout_config(&temp),
            "Do the task",
            |run_room, _, _, _, _| {
                fs::write(run_room.workspace().join("guard.rs"), "work\n")?;
                Err(crate::share_watch::ShareReached(
                    "codex is rising about 9.3 points a minute and would cross its cap before \
                     the next reading: 5h window 85% cap"
                        .into(),
                    true,
                )
                .into())
            },
        )
        .err()
        .context("the cap guard stopped the call")?;
        assert!(error.is::<crate::share_watch::ShareReached>(), "{error:#}");
        let job = assert_stopped(&room, &project, "cap_guard", &["guard.rs"])?;
        assert_eq!(job["stop"]["before_or_after"], "before");
        assert_eq!(job["stop"]["limit"], "codex 5h window 85% cap");
        assert!(
            job["stop"]["reading"]
                .as_str()
                .is_some_and(|reading| reading.starts_with("codex is rising")),
            "{job:#}"
        );
        assert!(job.get("limit_hit").is_none(), "{job:#}");
        Ok(())
    }

    #[test]
    fn provider_refusal_after_work_is_a_stop_and_before_work_a_limit_hit() -> Result<()> {
        let (temp, room, project) = git_room()?;
        call(
            "codex",
            &room,
            &checkout_config(&temp),
            "Do the task",
            |run_room, _, _, _, _| {
                fs::write(run_room.workspace().join("w.rs"), "work\n")?;
                Err(crate::adapters::devin::QuotaRefused.into())
            },
        )
        .err()
        .context("the provider refused")?;
        let job = assert_stopped(&room, &project, "provider_window", &["w.rs"])?;
        assert_eq!(job["stop"]["account"], "codex");

        // Refused before any work: `limit_hit`, as before C13.
        let (temp, room, _project) = git_room()?;
        call(
            "codex",
            &room,
            &checkout_config(&temp),
            "Do the task",
            |_, _, _, _, _| Err(crate::adapters::devin::QuotaRefused.into()),
        )
        .err()
        .context("the provider refused")?;
        let job = only_job(&room)?;
        assert_eq!(job["status"], "limit_hit", "{job:#}");
        assert!(job.get("stop").is_none() && job.get("work").is_none());
        Ok(())
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the role sandbox is Linux-only (bubblewrap) for now"
    )]
    fn cursor_usage_limit_is_a_limit_hit_not_a_plain_failure() -> Result<()> {
        // Cursor needs senior, which is above its built-in junior: the call names it and the
        // user approved it.
        let senior = |temp: &tempfile::TempDir| Config {
            role: Some("senior".into()),
            role_approved: true,
            ..checkout_config(temp)
        };
        let (temp, room, project) = git_room()?;
        call(
            "cursor",
            &room,
            &senior(&temp),
            "Do the task",
            |run_room, _, _, _, _| {
                fs::write(run_room.workspace().join("w.rs"), "work\n")?;
                Err(crate::adapters::cursor::QuotaRefused.into())
            },
        )
        .err()
        .context("the provider refused")?;
        assert_stopped(&room, &project, "provider_window", &["w.rs"])?;

        let (temp, room, _project) = git_room()?;
        call(
            "cursor",
            &room,
            &senior(&temp),
            "Do the task",
            |_, _, _, _, _| Err(crate::adapters::cursor::QuotaRefused.into()),
        )
        .err()
        .context("the provider refused")?;
        let job = only_job(&room)?;
        assert_eq!(job["status"], "limit_hit", "{job:#}");
        assert_eq!(job["limit_hit"], true, "{job:#}");
        Ok(())
    }

    fn job_record(room: &Room, id: &str) -> Result<Value> {
        Ok(serde_json::from_slice(&fs::read(
            room.path().join(format!("jobs/{id}.json")),
        )?)?)
    }

    fn checkout_files(root: &Path) -> Result<Vec<String>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(root)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.') {
                files.push(name);
            }
        }
        files.sort();
        Ok(files)
    }

    /// The vypr0 to bz62h failure: a job stopped at the hard cap after writing files, and its
    /// continuation started from a clean checkout. With `from_saved` the next job starts from
    /// the saved commit and sees every file.
    #[test]
    fn vypr0_bz62h_continuation_sees_saved_work() -> Result<()> {
        let (temp, room, project) = git_room()?;
        let names = ["f1.rs", "f2.rs", "f3.rs", "f4.rs", "f5.rs"];
        call(
            "codex",
            &room,
            &checkout_config(&temp),
            "Write five files",
            |run_room, _, _, _, _| {
                for name in names {
                    fs::write(run_room.workspace().join(name), name)?;
                }
                turn(
                    Some("sess-a"),
                    Some("ran out"),
                    Usage {
                        input_tokens: 900_000_000,
                        ..Usage::default()
                    },
                )
            },
        )
        .err()
        .context("job A passed its hard cap")?;
        let parent = assert_stopped(&room, &project, "hard_token_cap", &names)?;
        let parent_id = parent["id"].as_str().unwrap().to_owned();

        // Job B starts from A's saved work in a fresh session.
        let config = Config {
            from_saved: Some(parent_id.clone()),
            ..checkout_config(&temp)
        };
        let (mut seen, mut prompt_seen) = (Vec::new(), String::new());
        call(
            "codex",
            &room,
            &config,
            "Finish it",
            |run_room, _, _, _, prompt| {
                seen = checkout_files(&run_room.workspace())?;
                prompt_seen = prompt.to_owned();
                turn(Some("sess-b"), Some("looked"), Usage::default())
            },
        )?;
        assert_eq!(seen, ["f1.rs", "f2.rs", "f3.rs", "f4.rs", "f5.rs", "seed"]);
        assert!(
            prompt_seen.contains(&format!(
                "Your checkout starts from the saved work of job {parent_id}: f1.rs, f2.rs, \
                 f3.rs, f4.rs, f5.rs, +5 -0."
            )),
            "{prompt_seen}"
        );
        let child_id = fs::read_dir(room.path().join("jobs"))?
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                let id = path.file_stem()?.to_str()?.to_owned();
                (path.extension() == Some(OsStr::new("json")) && id != parent_id).then_some(id)
            })
            .next()
            .context("job B")?;
        let child = job_record(&room, &child_id)?;
        assert_eq!(child["from_saved"], parent_id.as_str(), "{child:#}");
        assert_eq!(child["chain"], json!([parent_id]), "{child:#}");

        // Without saved work the call is refused before the agent runs: no clean checkout.
        let mut ran = false;
        let config = Config {
            from_saved: Some(child_id.clone()),
            ..checkout_config(&temp)
        };
        let error = call("codex", &room, &config, "Again", |_, _, _, _, _| {
            ran = true;
            turn(None, Some("x"), Usage::default())
        })
        .err()
        .context("from_saved without saved work")?;
        assert!(!ran);
        assert!(
            format!("{error:#}").contains(&format!("job {child_id} has no saved work")),
            "{error:#}"
        );
        Ok(())
    }

    #[test]
    fn roomia_bookkeeping_during_a_intern_job_keeps_it_done() -> Result<()> {
        for read_only in [false, true] {
            let (temp, _, project) = git_room()?;
            let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
            let config = Config {
                role: Some("intern".into()),
                read_only,
                ..checkout_config(&temp)
            };
            call(
                "codex",
                &room,
                &config,
                "Review the project",
                |room, _, _, _, _| {
                    room.append_minutes("roomia", "A different job finished")?;
                    room.write_board("Updated by the leader")?;
                    room.set_session("claude", "other-session")?;
                    crate::events::append(
                        room.path(),
                        [serde_json::from_value(json!({
                            "at": Utc::now(),
                            "kind": "finished",
                            "key": "job:other-job",
                            "line": "A different job finished",
                        }))?],
                    )?;
                    crate::vault::metrics::record_lookup(
                        room.path(),
                        "other-job",
                        "related note",
                        true,
                    )?;
                    crate::room::atomic_write(&room.path().join("vault-index.json"), b"{}\n")?;
                    turn(Some("sess-intern"), Some("done"), Usage::default())
                },
            )?;
            assert!(room.recent_minutes(1)?.contains("A different job finished"));
            let job = only_job(&room)?;
            assert_eq!(job["status"], "done", "{job:#}");
            assert!(job.get("violation").is_none(), "{job:#}");
            assert!(job.get("changes").is_none(), "{job:#}");
        }
        Ok(())
    }

    #[test]
    fn a_intern_edit_to_minutes_still_fails_after_a_roomia_append() -> Result<()> {
        let (temp, _, project) = git_room()?;
        let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
        let config = Config {
            role: Some("intern".into()),
            read_only: true,
            ..checkout_config(&temp)
        };
        let result = call(
            "codex",
            &room,
            &config,
            "Review the project",
            |room, _, _, _, _| {
                fs::write(room.path().join("minutes.md"), "unauthorized edit")?;
                room.append_minutes("roomia", "A different job finished")?;
                turn(Some("sess-intern"), Some("done"), Usage::default())
            },
        );
        assert!(result.is_err());
        let job = only_job(&room)?;
        assert_eq!(job["status"], "failed", "{job:#}");
        assert!(
            job["violation"]
                .as_str()
                .is_some_and(|text| text.replace('\\', "/").contains(".roomia/minutes.md")),
            "{job:#}"
        );
        Ok(())
    }

    #[test]
    fn scope_violation_still_fails() -> Result<()> {
        let (temp, room, project) = git_room()?;
        let config = Config {
            role: Some("intern".into()),
            ..checkout_config(&temp)
        };
        let error = call(
            "codex",
            &room,
            &config,
            "Do the task",
            |run_room, _, _, _, _| {
                // A intern writes an ordinary source file.
                fs::write(run_room.workspace().join("outside.rs"), "edit\n")?;
                turn(
                    Some("sess-intern"),
                    Some("done"),
                    Usage {
                        input_tokens: 900_000_000,
                        ..Usage::default()
                    },
                )
            },
        )
        .err()
        .context("the violation failed the call")?;
        assert!(!error.is::<roles::HardCapReached>(), "{error:#}");
        let job = only_job(&room)?;
        assert_eq!(job["status"], "failed", "{job:#}");
        assert!(
            job["violation"]
                .as_str()
                .is_some_and(|text| text.contains("outside.rs")),
            "{job:#}"
        );
        assert!(
            job.get("stop").is_none() && job.get("work").is_none(),
            "{job:#}"
        );
        assert!(!room.path().join("saved").exists());
        let branches = git_out(&project, &["branch", "--list", "roomia/job/*"])?;
        assert!(branches.is_empty(), "{branches}");
        Ok(())
    }

    #[test]
    fn continue_over_max_context_warns_and_records_fresh_session() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let first_config = Config {
            home: temp.path().to_path_buf(),
            worktree: Some(false),
            ..Config::default()
        };
        call(
            "codex",
            &room,
            &first_config,
            "First task",
            |_, _, _, _, _| {
                let mut reply = turn(Some("sess-1"), Some("First reply"), Usage::default())?;
                reply.metrics.context_end = Some(121_425);
                Ok(reply)
            },
        )?;
        let first_id = room
            .costs()?
            .into_iter()
            .next()
            .and_then(|entry| entry.job)
            .context("first job id")?;
        let second_config = Config {
            sessions: SessionOptions {
                continuation: Continue::Job(first_id),
                max_context: 120_000,
                on_max_context: OnMaxContext::FreshSummary,
            },
            ..first_config
        };
        let preflight_warning = max_context_fresh_warning(&room, &jobs, "codex", &second_config)
            .context("expected preflight fresh-session warning")?;
        assert!(
            preflight_warning.contains("fresh session"),
            "{preflight_warning}"
        );
        assert!(preflight_warning.contains("121425"), "{preflight_warning}");
        assert!(preflight_warning.contains("120000"), "{preflight_warning}");
        assert!(
            preflight_warning.contains("max_context"),
            "{preflight_warning}"
        );
        assert!(preflight_warning.contains("preset"), "{preflight_warning}");
        assert!(
            preflight_warning.contains("on_max_context = \"compact\""),
            "{preflight_warning}"
        );

        let mut resumed = Some(String::new());
        call(
            "codex",
            &room,
            &second_config,
            "Follow-up task",
            |_, _, _, session, _| {
                resumed.clone_from(&session.resume);
                turn(Some("sess-2"), Some("Second reply"), Usage::default())
            },
        )?;
        assert_eq!(resumed, None);

        let costs = room.costs()?;
        assert_eq!(costs.len(), 2);
        let second_id = costs[1].job.as_deref().context("second job id")?;
        assert_eq!(costs[1].note.as_deref(), Some(preflight_warning.as_str()));

        let selector = format!("id {second_id}");
        let result = jobs.result(&selector)?;
        assert_eq!(result["warnings"], json!([preflight_warning]));
        assert_eq!(
            result["fresh_session"],
            json!({"last_context": 121_425, "max_context": 120_000})
        );

        let record: Value = serde_json::from_slice(&fs::read(
            room.path().join("jobs").join(format!("{second_id}.json")),
        )?)?;
        assert_eq!(
            record["fresh_session"],
            json!({"last_context": 121_425, "max_context": 120_000})
        );
        assert_eq!(record["warnings"], json!([preflight_warning]));
        Ok(())
    }

    fn worker_config(login: &Path) -> Config {
        Config {
            worker: Some(WorkerCall {
                login: Some(login.to_owned()),
                args: vec!["--worker-option".into()],
                ..WorkerCall::default()
            }),
            ..Config::default()
        }
    }

    /// #330: the worker login takes the place of the account's folder and of its saved token.
    #[test]
    fn a_worker_login_replaces_the_account_folder_and_its_token() {
        for (adapter, variable) in [("claude", "CLAUDE_CONFIG_DIR"), ("codex", "CODEX_HOME")] {
            let config = Config {
                config_dir: Some("/accounts/two".into()),
                env: SecretEnv(vec![
                    ("CLAUDE_CODE_OAUTH_TOKEN".into(), "saved".into()),
                    ("OPENAI_API_KEY".into(), "saved".into()),
                    ("OTHER".into(), "kept".into()),
                ]),
                ..worker_config(Path::new("/logins/two"))
            };
            let mut cmd = Command::new(adapter);
            config.env_args(&mut cmd, adapter);
            let env: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
            let value = |name: &str| env.get(OsStr::new(name)).copied().flatten();
            assert_eq!(value(variable), Some(OsStr::new("/logins/two")));
            assert_eq!(value("CLAUDE_CODE_OAUTH_TOKEN"), None);
            assert_eq!(value("OPENAI_API_KEY"), None);
            assert_eq!(value("OTHER"), Some(OsStr::new("kept")));
            assert_eq!(
                config.account_dir(adapter),
                Some(PathBuf::from("/accounts/two"))
            );
        }
    }

    /// #330: a session saved under one login folder is not resumed from another, in either
    /// direction, and the job says so.
    #[test]
    fn a_session_of_another_login_folder_starts_fresh() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let config = |worker: bool, continuation: Continue| Config {
            home: temp.path().to_path_buf(),
            worktree: Some(false),
            sessions: SessionOptions {
                continuation,
                max_context: 0,
                ..SessionOptions::default()
            },
            ..if worker {
                worker_config(Path::new("/logins/codex"))
            } else {
                Config::default()
            }
        };
        let run = |config: &Config, id: &str| -> Result<(Option<String>, String)> {
            let mut seen = (None, String::new());
            call(
                "codex",
                &room,
                config,
                "Task",
                |_, _, _, session, prompt| {
                    seen = (session.resume.clone(), prompt.to_owned());
                    turn(Some(id), Some("Reply"), Usage::default())
                },
            )?;
            Ok(seen)
        };
        let newest = || -> Result<String> {
            room.costs()?
                .into_iter()
                .next_back()
                .and_then(|entry| entry.job)
                .context("job id")
        };

        run(&config(false, Continue::Latest(false)), "old-1")?;
        let changed = config(true, Continue::Job(newest()?));
        assert_eq!(
            max_context_fresh_warning(&room, &jobs, "codex", &changed).as_deref(),
            Some(worker_folders::LOGIN_CHANGED)
        );
        let (resume, prompt) = run(&changed, "new-1")?;
        assert_eq!(resume, None);
        assert!(prompt.contains("Previous task\nTask"), "{prompt}");
        let result = jobs.result(&format!("id {}", newest()?))?;
        assert_eq!(result["warnings"], json!([worker_folders::LOGIN_CHANGED]));
        assert_eq!(result["worker"]["login"], "worker");

        // The same login folder resumes it.
        let same = config(true, Continue::Job(newest()?));
        assert_eq!(
            max_context_fresh_warning(&room, &jobs, "codex", &same),
            None
        );
        assert_eq!(run(&same, "new-1")?.0.as_deref(), Some("new-1"));

        // Back in the account's own folder, it is out of reach again.
        let back = config(false, Continue::Job(newest()?));
        assert_eq!(run(&back, "old-2")?.0, None);
        Ok(())
    }

    /// #375: a fix round resumes its job's session however large it is, so nothing refuses it.
    #[test]
    fn a_fix_round_over_max_context_is_not_refused() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let first_config = Config {
            home: temp.path().to_path_buf(),
            worktree: Some(false),
            ..Config::default()
        };
        call(
            "codex",
            &room,
            &first_config,
            "First task",
            |_, _, _, _, _| {
                let mut reply = turn(Some("sess-1"), Some("First reply"), Usage::default())?;
                reply.metrics.context_end = Some(500_000);
                Ok(reply)
            },
        )?;
        let first_id = room
            .costs()?
            .into_iter()
            .next()
            .and_then(|entry| entry.job)
            .context("first job id")?;
        let (_, config) =
            checkout_call_config(&room, "codex", first_config, Continue::Job(first_id))?;
        assert_eq!(config.sessions.max_context, 0);
        assert_eq!(max_context_refusal(&room, &jobs, "codex", &config), None);
        Ok(())
    }

    #[test]
    fn continue_under_max_context_resumes_without_warning() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let first_config = Config {
            home: temp.path().to_path_buf(),
            worktree: Some(false),
            ..Config::default()
        };
        call(
            "codex",
            &room,
            &first_config,
            "First task",
            |_, _, _, _, _| {
                let mut reply = turn(Some("sess-1"), Some("First reply"), Usage::default())?;
                reply.metrics.context_end = Some(119_000);
                Ok(reply)
            },
        )?;
        let first_id = room
            .costs()?
            .into_iter()
            .next()
            .and_then(|entry| entry.job)
            .context("first job id")?;
        let second_config = Config {
            sessions: SessionOptions {
                continuation: Continue::Job(first_id),
                max_context: 120_000,
                on_max_context: OnMaxContext::FreshSummary,
            },
            ..first_config
        };
        assert_eq!(
            max_context_fresh_warning(&room, &jobs, "codex", &second_config),
            None
        );

        let mut resumed = None;
        call(
            "codex",
            &room,
            &second_config,
            "Follow-up task",
            |_, _, _, session, _| {
                resumed.clone_from(&session.resume);
                turn(Some("sess-1"), Some("Second reply"), Usage::default())
            },
        )?;
        assert_eq!(resumed.as_deref(), Some("sess-1"));

        let costs = room.costs()?;
        assert_eq!(costs.len(), 2);
        let second_id = costs[1].job.as_deref().context("second job id")?;
        assert!(costs[1].note.is_none(), "{:?}", costs[1].note);

        let selector = format!("id {second_id}");
        let result = jobs.result(&selector)?;
        assert!(result.get("warnings").is_none(), "{result}");
        assert!(result.get("fresh_session").is_none(), "{result}");

        let record: Value = serde_json::from_slice(&fs::read(
            room.path().join("jobs").join(format!("{second_id}.json")),
        )?)?;
        assert!(record.get("fresh_session").is_none(), "{record}");
        assert!(record.get("warnings").is_none(), "{record}");
        Ok(())
    }
}

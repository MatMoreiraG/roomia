use roomia_platform::fs::FileLock as _;
use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use anyhow::{Context, Error, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    adapter::Effort,
    call_policy::{
        Continue, Mode, Overrides, PromptOptions, RoomPolicy, SessionOptions, field, known_fields,
        parsed,
    },
    platform::SandboxMode,
    quota::{Budgets, Limit, Limits, Quota, Reading, copilot, copilot::CopilotSettings},
    roles::{self, AgentRoles},
    room::Room,
    workspace::Access,
};

pub(crate) const DEFAULT_CONFIG: &str = r#"# Higher weights are preferred. Quota headroom breaks weight ties.
# Routing tiers describe task difficulty: "light", "medium", and "heavy".
# An agent table without tiers accepts all three.
# Omitted settings use defaults.
# role is the highest role a call gets without asking: intern, junior or senior.
# A call that asks for more waits for the user's approval in the Roomia app.
# Agents inherit calls settings from room.toml unless overridden here.
# An omitted model or effort uses the account's call_defaults in settings.json, else the provider default.
# Set models = ["model-a", "model-b"] in an agent table to restrict its model choices.
# An omitted icon uses the provider's built-in status line icon.
# An omitted chairs setting adds no cap for the agent.
# Add an instance with a new table and adapter = "codex" (or another adapter).
# config_dir = "~/path/to/login" gives an instance a separate account.
# allow_connected_apps = true lets a read-only call use the logged-in account's connected
# apps and account-level MCP tools, which can send room content to outside services.
# conversation = true allows a declared back-and-forth conversation between leader and agent.
# conversation_round_trips = 8 sets the round-trip limit (1..=200); conversation_on_limit = "cancel" or "ask".
# limits caps account usage at the start of a call. Omitted windows have no cap.

[opencode]
# role = "junior"  # highest role a call gets without asking
# args = []
# workspace = "exclusive"
tiers = ["light"]
# routes = ["review"]  # kinds of work auto routing sends here when asked (kind = "review")
# enabled = true
# weight = 3
# sandbox = "required"

[copilot]
# role = "junior"  # highest role a call gets without asking
# args = []
# workspace = "exclusive"
tiers = ["light"]
# enabled = true
# weight = 2
# sandbox = "required"
# Quota is read from `gh api copilot_internal/user` (needs gh logged in) and counted in AI credits.
# plan = "auto"        # auto, free, pro, pro+, max, business, enterprise or custom (for the local estimate)
# monthly_cap = 200    # AI credits per month; overrides the plan table in the local estimate
# pace_credits = 9.6   # credits per day: while remaining / days left is above this, auto routing prefers copilot for large tasks
# overage = false      # true if you set a budget on GitHub: usage past 100% keeps counting instead of counting as spent

[cursor]
# Cursor CLI (`agent`). Routing uses it only while `agent status` says it is logged in.
# Quota comes from `agent usage` (read by `roomia quota`); until it is read, it is unknown.
# role = "senior"  # needs senior: the CLI cannot turn its shell off; at the junior default every call asks for approval
# args = []
# workspace = "exclusive"
tiers = ["light"]
# enabled = true
# weight = 1
# sandbox = "required"

[devin]
# Devin CLI (`devin`), headless calls only. Routing uses it only while `devin auth status` says it is logged in.
# Quota comes from devin's `/usage` screen (read by `roomia quota`); until it is read, it is unknown.
# role = "senior"  # needs senior: the CLI cannot turn its shell off; at the junior default every call asks for approval
# args = []
# workspace = "exclusive"
tiers = ["light"]
# enabled = true
# weight = 1
# sandbox = "required"

[local]
# chairs = 1
# role = "intern"  # highest role a call gets without asking
# args = []
# workspace = "exclusive"
# backend = "llamacpp"
# url = "http://127.0.0.1:1234"  # an OpenAI-compatible server; omitted: LM Studio on :1234, then llama-server on :8080 and :8085
# power = "battery_pauses"  # or "always" to use the local model on battery too
# sandbox = "required"  # otherwise inherits the OpenCode setting
tiers = ["light"]
# weight = 2

[codex]
# limits = { five_hour = 100, weekly = 100 }
# role = "junior"  # highest role a call gets without asking
# args = []
# workspace = "shared"
# sandbox = "required"
tiers = ["light", "medium", "heavy"]
# enabled = true
# weight = 2

[agy]
# limits = { weekly = 100 }
# role = "senior"  # highest role a call gets without asking
# args = []
# workspace = "shared"
# sandbox = "required"
tiers = ["light", "medium", "heavy"]
# enabled = true
# weight = 1

[claude]
# limits = { five_hour = 100, weekly = 100 }
# role = "junior"  # highest role a call gets without asking
# args = []
# workspace = "shared"
# sandbox = "required"
tiers = ["heavy"]
# enabled = true
# weight = 1
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    Light,
    Medium,
    Heavy,
}

impl FromStr for Tier {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "light" | "junior" => Ok(Self::Light),
            "medium" => Ok(Self::Medium),
            "heavy" | "senior" => Ok(Self::Heavy),
            _ => bail!("tier must be light, medium, or heavy"),
        }
    }
}

impl<'de> Deserialize<'de> for Tier {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl Tier {
    pub const ALL: [Self; 3] = [Self::Light, Self::Medium, Self::Heavy];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Medium => "medium",
            Self::Heavy => "heavy",
        }
    }

    pub fn name(self) -> &'static str {
        self.as_str()
    }
}

pub fn infer_tier(task: &str) -> Tier {
    let lower = task.to_lowercase();
    let words: Vec<_> = lower.split(|c: char| !c.is_alphanumeric()).collect();
    if words.iter().any(|word| {
        matches!(
            *word,
            "design"
                | "architecture"
                | "architectural"
                | "deadlock"
                | "deadlocks"
                | "security"
                | "unclear"
                | "ambiguous"
                | "ambiguity"
        )
    }) || words.contains(&"debug") && words.contains(&"race")
        || words.windows(2).any(|pair| pair == ["race", "condition"])
    {
        Tier::Heavy
    } else {
        Tier::Light
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LocalBackend {
    #[default]
    Llamacpp,
    Lmstudio,
}

/// When the local agent may run, by power source (`power` in `[local]`).
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LocalPower {
    /// Unavailable while the machine runs on battery.
    #[default]
    BatteryPauses,
    /// Ignore the power source.
    Always,
}

pub const DEFAULT_CONVERSATION_ROUND_TRIPS: u32 = 8;
pub const MIN_CONVERSATION_ROUND_TRIPS: u32 = 1;
pub const MAX_CONVERSATION_ROUND_TRIPS: u32 = 200;

/// What happens when a conversation reaches its `conversation_round_trips` limit.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationOnLimit {
    /// Stop the conversation when the limit is reached.
    #[default]
    Cancel,
    /// Open an approval card for each extra round trip.
    Ask,
}

impl ConversationOnLimit {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::Ask => "ask",
        }
    }
}

impl FromStr for ConversationOnLimit {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "cancel" => Ok(Self::Cancel),
            "ask" => Ok(Self::Ask),
            _ => bail!("conversation_on_limit must be cancel or ask"),
        }
    }
}

pub const NO_AGENTS_INSTALLED: &str = "No agent is installed; no eligible installed agent CLI was found. Roomia looked for these agent CLIs: claude, codex, agy, opencode, copilot, cursor, devin. See the README for installation instructions.";

#[derive(Clone, Debug, PartialEq)]
struct Strength {
    copilot: CopilotSettings,
    adapter: String,
    config_dir: Option<PathBuf>,
    limits: BTreeMap<String, u8>,
    label: Option<String>,
    tiers: Vec<Tier>,
    routes: Vec<String>,
    enabled: bool,
    /// Named by routing.toml, or a built-in when the file has no tables.
    listed: bool,
    weight: i64,
    /// The user reserved this agent for this room (issue #178), recorded here and in the
    /// user-wide pin registry. The flag is the owner's record; other rooms read the registry.
    pinned: bool,
    allow_connected_apps: bool,
    conversation: bool,
    conversation_round_trips: u32,
    conversation_on_limit: ConversationOnLimit,
    models: Option<Vec<String>>,
    calls: Overrides,
    args: Vec<String>,
    effort: Option<Effort>,
    icon: Option<String>,
    chairs: Option<usize>,
    backend: LocalBackend,
    url: Option<String>,
    power: LocalPower,
    workspace: Option<Access>,
    role: roles::Assignment,
    sandbox: Option<SandboxMode>,
    // Assignment collapses legacy lists and auto settings to a single ceiling. Keep
    // the fingerprint of the original choices for the user's sandbox confirmation.
    sandbox_fingerprint: Option<String>,
}

#[derive(Clone)]
pub struct Settings(BTreeMap<String, Strength>);

impl Default for Settings {
    fn default() -> Self {
        use Tier::{Heavy, Light};
        Self(
            [
                ("opencode", vec![Light], 3),
                ("copilot", vec![Light], 2),
                ("cursor", vec![Light], 1),
                ("devin", vec![Light], 1),
                ("local", vec![Light], 2),
                ("codex", Tier::ALL.to_vec(), 2),
                ("agy", Tier::ALL.to_vec(), 1),
                ("claude", vec![Heavy], 1),
            ]
            .into_iter()
            .map(|(name, tiers, weight)| {
                (
                    name.into(),
                    Strength {
                        copilot: CopilotSettings::default(),
                        adapter: name.into(),
                        config_dir: None,
                        limits: BTreeMap::new(),
                        label: None,
                        tiers,
                        routes: Vec::new(),
                        enabled: true,
                        listed: true,
                        weight,
                        pinned: false,
                        allow_connected_apps: false,
                        conversation: false,
                        conversation_round_trips: DEFAULT_CONVERSATION_ROUND_TRIPS,
                        conversation_on_limit: ConversationOnLimit::default(),
                        models: None,
                        calls: Overrides::default(),
                        args: Vec::new(),
                        effort: None,
                        icon: None,
                        chairs: None,
                        backend: LocalBackend::default(),
                        url: None,
                        power: LocalPower::default(),
                        workspace: None,
                        role: roles::Assignment::default(),
                        sandbox: None,
                        sandbox_fingerprint: None,
                    },
                )
            })
            .collect(),
        )
    }
}

impl Settings {
    pub fn load(room: &Path) -> Result<Self> {
        let path = room.join("routing.toml");
        match fs::read_to_string(&path) {
            Ok(text) => {
                Self::parse_at(&text, room).with_context(|| format!("reading {}", path.display()))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn agents(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    /// The routing defaults or configured values used to rank an agent.
    pub fn ranking(&self, agent: &str) -> Option<(&[Tier], bool, i64)> {
        let entry = self.0.get(agent)?;
        Some((&entry.tiers, entry.enabled, entry.weight))
    }

    /// Whether the room lists the agent and has it enabled.
    pub fn lists(&self, agent: &str) -> bool {
        self.0
            .get(agent)
            .is_some_and(|entry| entry.listed && entry.enabled)
    }

    /// Kinds of work the agent was picked for (`routes` in routing.toml); empty means none.
    pub fn routes(&self, agent: &str) -> &[String] {
        self.0.get(agent).map_or(&[], |entry| &entry.routes)
    }

    pub fn adapter(&self, agent: &str) -> Option<&str> {
        Some(&self.0.get(agent)?.adapter)
    }

    pub fn config_dir(&self, agent: &str) -> Option<&Path> {
        self.0.get(agent)?.config_dir.as_deref()
    }

    /// Every account folder the room sets, for a sandbox to hide.
    pub fn config_dirs(&self) -> impl Iterator<Item = PathBuf> {
        self.0.values().filter_map(|entry| entry.config_dir.clone())
    }

    pub fn account_limits(
        &self,
        room: &Path,
        adapter: &str,
        account: &str,
        dir: Option<&Path>,
        budgets: &Budgets,
    ) -> Limits {
        let default = crate::quota::account_dir(adapter, None);
        let selected = dir.or(default.as_deref());
        let entries = self.0.iter().filter(|(_, entry)| {
            entry.adapter == adapter
                && entry.config_dir.as_deref().or(default.as_deref()) == selected
        });
        Limits::new(
            Limits::periods()
                .filter(|period| period.supported(adapter))
                .filter_map(|period| {
                    let routing = entries
                        .clone()
                        .filter_map(|(name, entry)| Some((name, *entry.limits.get(period.key())?)))
                        .min_by_key(|(_, cap)| *cap)
                        .map(|(name, cap)| Limit::routing(room, name, period, cap));
                    let limit = match (budgets.limit(account, period), routing) {
                        (Some(mut budget), Some(routing)) if routing.cap < budget.cap => {
                            budget.cap = routing.cap;
                            budget.ask = budget.ask.filter(|&ask| ask < routing.cap);
                            budget.routing_cap = Some(routing.path);
                            budget
                        }
                        (budget, routing) => budget.or(routing)?,
                    };
                    Some((period, limit))
                })
                .collect(),
            budgets,
            account,
        )
    }

    pub fn label(&self, agent: &str) -> Option<&str> {
        self.0.get(agent)?.label.as_deref()
    }

    /// The `[copilot]` plan, cap, pace and overage settings.
    pub fn copilot(&self) -> &CopilotSettings {
        &self.0["copilot"].copilot
    }

    /// The account's default model from `call_defaults` (in `settings.json`), falling back to
    /// the local adapter's built-in default model.
    pub fn default_model<'a>(
        &self,
        agent: &str,
        call_defaults: &'a BTreeMap<String, crate::settings::CallDefault>,
    ) -> Option<&'a str> {
        call_defaults
            .get(agent)
            .and_then(|entry| entry.first_model())
            .or_else(|| {
                (self.adapter(agent) == Some("local"))
                    .then_some(crate::adapters::local::DEFAULT_MODEL)
            })
    }

    /// The call default for an agent's account, falling back to the agent name for old and
    /// unlinked configurations. This is the lookup both calls and route replies use.
    pub fn call_default<'a>(
        &self,
        agent: &str,
        account: &str,
        call_defaults: &'a BTreeMap<String, crate::settings::CallDefault>,
    ) -> Option<&'a crate::settings::CallDefault> {
        call_defaults
            .get(account)
            .or_else(|| call_defaults.get(agent))
    }

    /// The effort a call gets when it names none: its account default, then routing.toml.
    pub fn default_effort(
        &self,
        agent: &str,
        account: &str,
        call_defaults: &BTreeMap<String, crate::settings::CallDefault>,
    ) -> Option<Effort> {
        self.call_default(agent, account, call_defaults)
            .and_then(|entry| entry.effort.as_deref()?.parse().ok())
            .or_else(|| self.effort(agent))
    }

    pub fn models(&self, agent: &str) -> Option<&[String]> {
        self.0.get(agent)?.models.as_deref()
    }

    pub fn icon(&self, agent: &str) -> Option<&str> {
        self.0.get(agent)?.icon.as_deref()
    }

    pub fn chairs(&self, agent: &str) -> Option<usize> {
        self.0.get(agent)?.chairs
    }

    /// Whether this room's `routing.toml` marks `agent` as reserved for this room (#178).
    pub fn pinned(&self, agent: &str) -> bool {
        self.0.get(agent).is_some_and(|entry| entry.pinned)
    }

    pub fn local_backend(&self) -> LocalBackend {
        self.0["local"].backend
    }

    /// `url` in `[local]`: the base URL of an OpenAI-compatible server; `None` detects one.
    pub fn local_url(&self) -> Option<&str> {
        self.0["local"].url.as_deref()
    }

    /// `power` in `[local]`.
    pub fn local_power(&self) -> LocalPower {
        self.0["local"].power
    }

    pub fn args(&self, agent: &str) -> &[String] {
        self.0.get(agent).map_or(&[], |entry| &entry.args)
    }

    /// `allow_connected_apps` in the agent's table: a read-only call may use the account's
    /// connected apps and account-level MCP tools (codex `features.apps`).
    pub fn allow_connected_apps(&self, agent: &str) -> bool {
        self.0
            .get(agent)
            .is_some_and(|entry| entry.allow_connected_apps)
    }

    /// `conversation` in the agent's table: this account allows a declared back-and-forth
    /// conversation between the leader and the agent.
    pub fn conversation(&self, agent: &str) -> bool {
        self.0.get(agent).is_some_and(|entry| entry.conversation)
    }

    /// `conversation_round_trips` in the agent's table: round trips allowed before the limit
    /// triggers (`1..=200`, default `8`).
    pub fn conversation_round_trips(&self, agent: &str) -> u32 {
        self.0
            .get(agent)
            .map_or(DEFAULT_CONVERSATION_ROUND_TRIPS, |entry| {
                entry.conversation_round_trips
            })
    }

    /// `conversation_on_limit` in the agent's table: what happens when the round-trip limit is
    /// reached (`cancel` or `ask`, default `cancel`).
    pub fn conversation_on_limit(&self, agent: &str) -> ConversationOnLimit {
        self.0
            .get(agent)
            .map_or(ConversationOnLimit::default(), |entry| {
                entry.conversation_on_limit
            })
    }

    /// Reads the three conversation keys of every agent as their defaults, for a folder that is
    /// not trusted (#249). `ignored_settings` lists them from the file as written.
    pub fn ignore_conversation_keys(&mut self) {
        for entry in self.0.values_mut() {
            entry.conversation = false;
            entry.conversation_round_trips = DEFAULT_CONVERSATION_ROUND_TRIPS;
            entry.conversation_on_limit = ConversationOnLimit::default();
        }
    }

    pub fn effort(&self, agent: &str) -> Option<Effort> {
        self.0.get(agent)?.effort
    }

    pub fn call_limits(
        &self,
        agent: &str,
        room: &RoomPolicy,
    ) -> (Duration, Duration, Option<Mode>) {
        let agent = self.0.get(agent).map(|strength| &strength.calls);
        let timeout = agent
            .and_then(|rules| rules.timeout)
            .unwrap_or(room.timeout);
        let mode = agent.and_then(|rules| rules.mode).or(room.mode);
        let hard_timeout = agent
            .and_then(|rules| rules.hard_timeout)
            .unwrap_or(room.hard_timeout);
        (timeout, hard_timeout, mode)
    }

    pub fn call_prompt(&self, agent: &str, room: &RoomPolicy) -> PromptOptions {
        let Some(agent) = self.0.get(agent).map(|strength| &strength.calls) else {
            return room.prompt;
        };
        PromptOptions {
            notes: agent.notes.unwrap_or(room.prompt.notes),
            reply_lines: agent.reply_lines.unwrap_or(room.prompt.reply_lines),
            report: room.prompt.report,
        }
    }

    pub fn call_sessions(&self, agent: &str, room: &RoomPolicy) -> SessionOptions {
        let Some(agent) = self.0.get(agent).map(|strength| &strength.calls) else {
            return room.sessions.clone();
        };
        SessionOptions {
            continuation: agent
                .resume
                .map_or_else(|| room.sessions.continuation.clone(), Continue::Latest),
            max_context: agent.max_context.unwrap_or(room.sessions.max_context),
            on_max_context: agent.on_max_context.unwrap_or(room.sessions.on_max_context),
        }
    }

    pub(crate) fn sandbox_mode(&self, agent: &str, trusted: bool) -> SandboxMode {
        let default = SandboxMode::Required;
        if !trusted {
            return default;
        }
        self.0
            .get(agent)
            .and_then(|entry| entry.sandbox)
            .or_else(|| {
                (self.adapter(agent) == Some("local"))
                    .then_some(self.0["opencode"].sandbox)
                    .flatten()
            })
            .unwrap_or(default)
    }

    pub(crate) fn sandbox_fingerprint(&self, agent: &str) -> Option<&str> {
        self.0.get(agent)?.sandbox_fingerprint.as_deref()
    }

    pub fn agent_roles(&self, agent: &str, policy: &roles::Policy) -> Result<AgentRoles> {
        let default = roles::Assignment::default();
        policy.agent(
            self.adapter(agent).unwrap_or(agent),
            self.0.get(agent).map_or(&default, |entry| &entry.role),
        )
    }

    /// The role a call to `agent` gets, and whether the user must approve it in the app first.
    /// Only the assignment is resolved here; the execution path rechecks the live policy.
    pub fn authorize_role(
        &self,
        policy: &roles::Policy,
        agent: &str,
        adapter: &str,
        requested: Option<&str>,
    ) -> Result<roles::Grant> {
        let default = roles::Assignment::default();
        policy.grant(
            agent,
            adapter,
            self.0.get(agent).map_or(&default, |entry| &entry.role),
            requested,
        )
    }

    /// Checks a role a call names before anything else runs: it exists and is not turned off.
    pub fn validate_call_role(
        &self,
        policy: &roles::Policy,
        agent: &str,
        requested: &str,
    ) -> Result<()> {
        policy.requested(agent, requested).map(drop)
    }

    /// The role a call runs with. `approved` says the user approved, in the app, a role above
    /// the agent's highest one for this call.
    pub(crate) fn resolve_adapter_role(
        &self,
        room: &Room,
        policy: &roles::Policy,
        agent: &str,
        adapter: &str,
        requested: Option<&str>,
        approved: bool,
    ) -> Result<roles::Resolved> {
        let default = roles::Assignment::default();
        let resolved = policy.resolve(
            room,
            agent,
            adapter,
            self.0.get(agent).map_or(&default, |entry| &entry.role),
            requested,
            approved,
        )?;
        crate::sandbox_ack::check_call(agent, room, self, policy, resolved.role)?;
        Ok(resolved)
    }

    pub fn ignored_settings(&self, room: &RoomPolicy, roles: &roles::Policy) -> Vec<String> {
        if roles.trusted {
            return Vec::new();
        }
        let mut ignored = roles.ignored.clone();
        for (agent, entry) in &self.0 {
            entry.role.ignored(agent, &entry.adapter, &mut ignored);
            if !entry.args.is_empty() {
                ignored.push(format!("{agent}.args"));
            }
            if entry
                .sandbox
                .is_some_and(|mode| mode != self.sandbox_mode(agent, false))
            {
                ignored.push(format!("{agent}.sandbox"));
            }
            if !roles::senior_capable(&entry.adapter) && entry.workspace == Some(Access::Shared) {
                ignored.push(format!("{agent}.workspace"));
            }
            if entry.allow_connected_apps && entry.adapter == "codex" {
                ignored.push(format!("{agent}.allow_connected_apps"));
            }
            if entry.conversation {
                ignored.push(format!("{agent}.conversation"));
            }
            if entry.conversation_round_trips != DEFAULT_CONVERSATION_ROUND_TRIPS {
                ignored.push(format!("{agent}.conversation_round_trips"));
            }
            if entry.conversation_on_limit != ConversationOnLimit::default() {
                ignored.push(format!("{agent}.conversation_on_limit"));
            }
        }
        if room.default_junior == Access::Shared {
            ignored.push("workspace.default_junior".into());
        }
        ignored.push("backlog.verify".into());
        ignored
    }

    pub(crate) fn role_access(
        &self,
        agent: &str,
        room: &RoomPolicy,
        policy: &roles::Policy,
        role: &roles::Resolved,
    ) -> Access {
        if !policy.trusted && role.role != roles::Role::Operator {
            Access::Exclusive
        } else {
            self.workspace_access_for(agent, room, role.role)
        }
    }

    /// The lock for an agent's configured role, before room trust and per-call approval.
    pub fn workspace_access(&self, agent: &str, room: &RoomPolicy) -> Access {
        let Some(strength) = self.0.get(agent) else {
            return room.default_junior;
        };
        self.workspace_access_for(agent, room, strength.role.ceiling(&strength.adapter))
    }

    fn workspace_access_for(&self, agent: &str, room: &RoomPolicy, role: roles::Role) -> Access {
        self.0
            .get(agent)
            .and_then(|entry| entry.workspace)
            .unwrap_or(if role == roles::Role::Operator {
                room.default_senior
            } else {
                room.default_junior
            })
    }

    #[cfg(test)]
    fn parse(text: &str) -> Result<Self> {
        Self::parse_at(text, Path::new("."))
    }

    /// Parses routing.toml `text`; a relative `config_dir` resolves against `room`.
    pub fn parse_at(text: &str, room: &Path) -> Result<Self> {
        let defaults = Self::default();
        let mut settings = Self::default();
        let root: toml::Table = toml::from_str(text)?;
        if !root.is_empty() {
            // Each table below is cloned from `defaults`, so it is listed again.
            for strength in settings.0.values_mut() {
                strength.listed = false;
            }
        }
        for (name, value) in root {
            let apply = || -> Result<()> {
                let mut table: toml::Table = value.try_into()?;
                let adapter =
                    field::<String>(&mut table, "adapter")?.unwrap_or_else(|| name.clone());
                let mut strength = defaults
                    .0
                    .get(&adapter)
                    .cloned()
                    .with_context(|| format!("unknown adapter {adapter}"))?;
                ensure!(
                    name == adapter || !defaults.0.contains_key(&name),
                    "built-in agent {name} must use its own adapter"
                );
                ensure!(valid_agent_name(&name), "invalid agent name {name:?}");
                if table.contains_key("sandbox") {
                    strength.sandbox_fingerprint =
                        Some(crate::sandbox_ack::fingerprint(&name, &adapter, &table)?);
                }
                if let Some(dir) = field::<PathBuf>(&mut table, "config_dir")? {
                    ensure!(
                        name != adapter
                            && matches!(adapter.as_str(), "claude" | "codex" | "opencode"),
                        "config_dir requires a named claude, codex or opencode instance"
                    );
                    let dir = resolve_config_dir(room, &dir)?;
                    for (sibling, entry) in &settings.0 {
                        if let Some(other) = entry.config_dir.as_deref() {
                            ensure!(
                                (dir == other && adapter == entry.adapter)
                                    || (!dir.starts_with(other) && !other.starts_with(&dir)),
                                "config_dir overlaps [{sibling}].config_dir"
                            );
                        }
                    }
                    strength.config_dir = Some(dir);
                }
                let limits: toml::Table = field(&mut table, "limits")?.unwrap_or_default();
                for (key, value) in limits {
                    ensure!(
                        Limits::periods()
                            .any(|period| period.key() == key && period.supported(&adapter)),
                        "unknown limits.{key} window for {adapter}"
                    );
                    // An explicit default keeps the Settings row without imposing a routing cap.
                    if value.as_str() == Some("none") {
                        continue;
                    }
                    let percent = value
                        .as_integer()
                        .filter(|value| (0..=100).contains(value))
                        .with_context(|| {
                            format!("limits.{key} must be an integer from 0 to 100 or \"none\"")
                        })?;
                    strength.limits.insert(key, percent as u8);
                }
                strength.label = field(&mut table, "label")?;
                strength.sandbox = field(&mut table, "sandbox")?;
                if adapter == "local" {
                    strength.backend = field(&mut table, "backend")?.unwrap_or_default();
                    strength.url =
                        field::<String>(&mut table, "url")?.filter(|url| !url.trim().is_empty());
                    if let Some(url) = &strength.url {
                        crate::adapters::local::Server::parse(url)?;
                    }
                    strength.power = field(&mut table, "power")?.unwrap_or_default();
                }
                if adapter == "copilot" {
                    strength.copilot = CopilotSettings::take(&mut table)?;
                }
                if table.get("session").and_then(toml::Value::as_str) == Some("inherit") {
                    table.remove("session");
                }
                strength.calls = Overrides::take(&mut table)?;
                strength.icon = field::<String>(&mut table, "icon")?;
                strength.chairs = field(&mut table, "chairs")?;
                ensure!(strength.chairs != Some(0), "chairs must be positive");
                if let Some(icon) = &strength.icon {
                    ensure!(
                        !icon.trim().is_empty() && !icon.chars().any(char::is_control),
                        "icon must be nonempty and contain no control characters"
                    );
                }
                // Legacy `routing.<agent>.model` was replaced by per-account `call_defaults` in
                // settings.json; ignore it so old routing.toml files still load without error.
                let _ = table.remove("model");
                if table.get("models").and_then(toml::Value::as_str) != Some("any") {
                    strength.models = field::<Vec<String>>(&mut table, "models")?;
                } else {
                    table.remove("models");
                }
                if let Some(models) = &mut strength.models {
                    ensure!(
                        !models.is_empty()
                            && models.iter().all(|model| !model.trim().is_empty()
                                && !model.chars().any(char::is_control)),
                        "models must contain at least one nonempty model name"
                    );
                    models.sort();
                    models.dedup();
                }
                strength.effort = parsed(&mut table, "effort")?;
                strength.workspace = field(&mut table, "workspace")?;
                strength.role = roles::Assignment::take(&mut table)?;
                strength.args = field(&mut table, "args")
                    .context("args must be an array of strings")?
                    .unwrap_or_default();
                ensure!(
                    !strength.args.iter().any(|arg| arg.contains('\0')),
                    "args contains a NUL byte"
                );
                strength.enabled = field(&mut table, "enabled")?.unwrap_or(strength.enabled);
                strength.weight = field(&mut table, "weight")?.unwrap_or(strength.weight);
                strength.pinned = field(&mut table, "pinned")?.unwrap_or(false);
                strength.allow_connected_apps = field(&mut table, "allow_connected_apps")?
                    .unwrap_or(strength.allow_connected_apps);
                strength.conversation =
                    field(&mut table, "conversation")?.unwrap_or(strength.conversation);
                if let Some(round_trips) = field::<i64>(&mut table, "conversation_round_trips")? {
                    ensure!(
                        (i64::from(MIN_CONVERSATION_ROUND_TRIPS)
                            ..=i64::from(MAX_CONVERSATION_ROUND_TRIPS))
                            .contains(&round_trips),
                        "conversation_round_trips must be an integer from {MIN_CONVERSATION_ROUND_TRIPS} to {MAX_CONVERSATION_ROUND_TRIPS}"
                    );
                    strength.conversation_round_trips = round_trips as u32;
                }
                strength.conversation_on_limit = parsed(&mut table, "conversation_on_limit")?
                    .unwrap_or(strength.conversation_on_limit);
                if let Some(tiers) = field::<Vec<Tier>>(&mut table, "tiers")? {
                    strength.tiers = tiers;
                } else {
                    strength.tiers = Tier::ALL.to_vec();
                }
                if let Some(routes) = field::<Vec<String>>(&mut table, "routes")
                    .context("routes must be an array of strings")?
                {
                    for kind in &routes {
                        ensure!(valid_kind(kind), "invalid routes entry {kind:?}");
                    }
                    strength.routes = routes;
                }
                known_fields(&table, &name)?;
                settings.0.insert(name.clone(), strength);
                Ok(())
            };
            apply().with_context(|| format!("[{name}]"))?;
        }
        Ok(settings)
    }
}

/// A kind of work (`review`, `explain`) an agent may list in `routes`; lowercase so matching is exact.
pub fn valid_kind(kind: &str) -> bool {
    !kind.is_empty()
        && kind.len() <= 32
        && kind
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_".contains(&byte))
}

pub fn valid_agent_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name != "auto"
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

pub fn resolve_config_dir(room: &Path, dir: &Path) -> Result<PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let path = config_dir_path(room, dir, home.as_deref())?;
    let path = roomia_platform::fs::canonicalize(&path).with_context(|| {
        format!(
            "config_dir must be an existing directory: {}",
            path.display()
        )
    })?;
    ensure!(
        path.is_dir(),
        "config_dir must be a directory: {}",
        path.display()
    );
    if let Some(home) = home {
        for name in crate::platform::SECRET_PATHS {
            let default = home.join(name);
            let default = roomia_platform::fs::canonicalize(&default).unwrap_or(default);
            if *name == ".config/roomia/accounts" && path != default && path.starts_with(&default) {
                continue;
            }
            let kind = if matches!(*name, ".claude" | ".codex") {
                "the main login"
            } else {
                "a protected path"
            };
            ensure!(
                !path.starts_with(&default) && !default.starts_with(&path),
                "config_dir {} overlaps {kind} at {}",
                path.display(),
                default.display()
            );
        }
    }
    Ok(path)
}

fn config_dir_path(room: &Path, dir: &Path, home: Option<&Path>) -> Result<PathBuf> {
    ensure!(!dir.as_os_str().is_empty(), "config_dir is empty");
    Ok(if let Ok(relative) = dir.strip_prefix("~") {
        home.context("HOME is not set")?.join(relative)
    } else {
        room.join(dir)
    })
}

pub(crate) fn rebase_config_dirs(
    text: &str,
    location: &crate::room_locator::RoomLocation,
    before_move: bool,
) -> Result<Option<String>> {
    use std::path::Component;

    let home = env::var_os("HOME").map(PathBuf::from);
    let mut document = text.parse::<toml_edit::DocumentMut>()?;
    let mut changed = false;
    for (name, agent) in document.iter_mut() {
        let Some(item) = agent
            .as_table_like_mut()
            .and_then(|table| table.get_mut("config_dir"))
        else {
            continue;
        };
        let dir = Path::new(
            item.as_str()
                .with_context(|| format!("[{name}].config_dir must be a string"))?,
        );
        let recorded = config_dir_path(&location.recorded_room, dir, home.as_deref())?;
        let mut normalized = PathBuf::new();
        for component in recorded.components() {
            if component == Component::ParentDir {
                // Collapsing `link/..` would change which directory the setting selects.
                let prefix = location.remap_path(&normalized);
                ensure!(
                    fs::symlink_metadata(location.proposed_entry(&prefix, before_move))?.is_dir(),
                    "[{name}].config_dir crosses a symlink before '..'"
                );
                normalized.pop();
            } else {
                normalized.push(component.as_os_str());
            }
        }
        let target = location.remap_path(&normalized);
        let resolved = location
            .resolve_proposed(&target, before_move)
            .with_context(|| format!("[{name}].config_dir must resolve at {}", target.display()))?;
        if target != normalized {
            ensure!(
                resolved == target,
                "[{name}].config_dir traverses a symlink in the moved path"
            );
        }
        ensure!(
            location.remap_path(&resolved) == resolved,
            "[{name}].config_dir still points into a previous location"
        );
        let current = config_dir_path(&location.room, dir, home.as_deref())?;
        if current == target
            || location
                .resolve_proposed(&current, before_move)
                .is_ok_and(|path| path == resolved)
        {
            continue;
        }
        let rebased = if dir.is_absolute() || dir.starts_with("~") {
            target
        } else {
            crate::room::relative_path(&location.room, &target)
        };
        crate::room::replace_path_setting(item, &rebased)?;
        changed = true;
    }
    let desired = changed.then(|| {
        roles::canonicalize_routing(document.as_table_mut());
        document.to_string()
    });
    if before_move {
        Settings::parse_at(text, &location.recorded_room)?;
    } else {
        Settings::parse_at(desired.as_deref().unwrap_or(text), &location.room)?;
    }
    Ok(desired)
}

pub fn register_instance(
    room: &Room,
    name: &str,
    adapter: &str,
    dir: &Path,
    label: Option<&str>,
) -> Result<()> {
    edit_routing(room, |document| {
        let section = document
            .entry(name)
            .or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
        let table = section
            .as_table_like_mut()
            .context("instance must be a table")?;
        for (key, expected) in [
            ("adapter", adapter),
            (
                "config_dir",
                dir.to_str().context("config_dir is not UTF-8")?,
            ),
        ] {
            if let Some(previous) = table.get(key) {
                let same = if key == "config_dir" {
                    previous
                        .as_str()
                        .and_then(|path| resolve_config_dir(room.path(), Path::new(path)).ok())
                        .as_deref()
                        == Some(dir)
                } else {
                    previous.as_str() == Some(expected)
                };
                ensure!(same, "routing.toml [{name}].{key} already points elsewhere");
            } else {
                table.insert(key, toml_edit::value(expected));
            }
        }
        if let Some(label) = label {
            table.insert("label", toml_edit::value(label));
        }
        Ok(true)
    })?;
    Ok(())
}

pub fn unlink_instance(room: &Room, name: &str) -> Result<bool> {
    edit_routing(room, |document| Ok(document.remove(name).is_some()))
}

fn edit_routing(
    room: &Room,
    edit: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<bool>,
) -> Result<bool> {
    let path = room.ensure_routing_config()?;
    let lock = roomia_platform::fs::open_dir_lock(room.path())?;
    lock.lock_file()?;
    let _lock = crate::state::UnlockOnDrop(lock);
    // The profile writers (leader changes, the Settings window, reset) hold this lock while
    // they edit room.toml and routing.toml; take it too so no update is lost.
    let _room_files = crate::profile::leader::lock_log(room.path())?;
    let mut document = fs::read_to_string(&path)?.parse::<toml_edit::DocumentMut>()?;
    let changed = edit(&mut document)?;
    if changed {
        roles::canonicalize_routing(document.as_table_mut());
        let text = document.to_string();
        Settings::parse_at(&text, room.path())?;
        crate::room::atomic_write(&path, text.as_bytes())?;
    }
    Ok(changed)
}

#[derive(Debug, Serialize)]
pub struct Candidate {
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub weight: i64,
    /// Weekly pace, when known.
    pub headroom_per_day: Option<f64>,
    /// The short-window headroom used after weekly pace on a weight tie.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub five_hour: Option<FiveHourHeadroom>,
    pub free: bool,
    /// Copilot only: AI credits left per day until the monthly reset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pace_credits_per_day: Option<f64>,
    /// Copilot only: the pace is above the threshold and the task is large, so it ranks first.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub preferred: bool,
    /// Copilot only: the surplus is kept, so it ranks last.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub demoted: bool,
    /// Adapter and place in the input, the user's account preference among equals.
    #[serde(skip)]
    pub preference: (String, usize),
    /// The defaults a call to this agent would get (#218 step 2): effort, role and role budget.
    /// The default model is already in `model`. Filled by [`Decision::with_defaults`] for the
    /// route answer; `None` on a bare ranking.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defaults: Option<CandidateDefaults>,
    /// Another room reserved this agent (#178): the reservation's reason. The agent stays listed
    /// but is never the pick, and a call to it is refused with this text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reserved: Option<String>,
}

/// The defaults a call to a ranked agent would get (#218 step 2).
#[derive(Clone, Debug, Serialize)]
pub struct CandidateDefaults {
    /// The account's `call_defaults` effort, else `effort` in routing.toml, else null.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The role a call that names none gets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The agent's highest role without asking, when it differs from the default role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_role: Option<String>,
    /// Weighted-token hard cap of the default role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_cap: Option<u64>,
    /// The role's time limit, in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_limit_secs: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct FiveHourHeadroom {
    pub points_left: f64,
    pub seconds_until_reset: Option<i64>,
}

impl FiveHourHeadroom {
    fn points_per_hour(&self) -> f64 {
        let hours = self
            .seconds_until_reset
            .map_or(5.0, |seconds| seconds as f64 / 3600.0);
        self.points_left / hours.max(0.5)
    }
}

/// A long, written-out task: the only kind worth spending Copilot credits on.
pub fn is_large_task(task: &str) -> bool {
    const CHARS: usize = 500;
    const LINES: usize = 6;
    task.chars().count() >= CHARS
        || task.lines().filter(|line| !line.trim().is_empty()).count() >= LINES
}

impl Candidate {
    pub fn headroom_description(&self) -> String {
        let mut description = self.headroom_per_day.map_or_else(
            || {
                if self.five_hour.is_some() {
                    "weekly headroom unknown".into()
                } else if self.free {
                    format!(
                        "{}, unlimited headroom",
                        if self.agent == "local" {
                            "local"
                        } else {
                            "free"
                        }
                    )
                } else {
                    "unknown headroom (no quota reading yet)".into()
                }
            },
            |value| format!("{value:.1}%/day headroom"),
        );
        if let Some(window) = &self.five_hour {
            use std::fmt::Write;
            let _ = write!(description, ", 5h {:.1} points left", window.points_left);
            if let Some(seconds) = window.seconds_until_reset {
                let _ = write!(description, ", resets in {} min", (seconds + 59) / 60);
            }
        }
        description
    }
}

#[derive(Debug, Serialize)]
pub struct Decision {
    pub agent: String,
    pub model: Option<String>,
    pub reason: String,
    pub ranked: Vec<Candidate>,
    /// Agents left out for quota, each with why ("weekly share used"); empty when none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<(String, String)>,
}

impl Decision {
    /// The decision as the leader reads it: agents by the names the user chose
    /// (`crate::names`). Calls accept those names too; keep the ids for history lookups.
    pub fn shown(mut self, names: &crate::names::Names) -> Self {
        let next = self.ranked.get(1).map(|next| next.agent.clone());
        if let Some(rest) = self.reason.strip_prefix(&format!("{}:", self.agent)) {
            self.reason = format!("{}:{rest}", names.show(&self.agent));
        }
        if let Some(next) = next {
            self.reason = self.reason.replace(
                &format!("vs {next} "),
                &format!("vs {} ", names.show(&next)),
            );
        }
        self.agent = names.show(&self.agent).to_owned();
        for candidate in &mut self.ranked {
            candidate.agent = names.show(&candidate.agent).to_owned();
        }
        self
    }

    /// Mark the candidates another room reserved (#178) with the reservation's reason, and move
    /// them behind the free ones so the pick is never reserved. Reserved agents stay listed.
    /// When every candidate is reserved there is no pick: the error is the first reason, the
    /// same words a call's refusal uses.
    pub fn with_reservations(
        mut self,
        reserved: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        for candidate in &mut self.ranked {
            candidate.reserved = reserved(&candidate.agent);
        }
        let Some(first) = self
            .ranked
            .iter()
            .find(|candidate| candidate.reserved.is_some())
        else {
            return Ok(self);
        };
        let first_reason = first.reserved.clone().unwrap_or_default();
        let before = self.agent.clone();
        self.ranked
            .sort_by_key(|candidate| candidate.reserved.is_some());
        let Some(pick) = self.ranked.first().filter(|pick| pick.reserved.is_none()) else {
            return Err(first_reason);
        };
        if pick.agent != before {
            self.reason = format!(
                "{}: next best; {before} is reserved ({first_reason})",
                pick.agent
            );
            self.agent = pick.agent.clone();
            self.model = pick.model.clone();
        }
        Ok(self)
    }

    /// Attach to every ranked candidate the defaults a call to it would get (#218 step 2): effort,
    /// the agent's default and (when different) highest role, and that role's budget. The model is
    /// already on the candidate. Additive: the ranking is unchanged. The policy is optional so a
    /// room whose `room.toml` cannot be read still routes as before.
    pub fn with_defaults(
        mut self,
        settings: &Settings,
        policy: Option<&roles::Policy>,
        call_defaults: &BTreeMap<String, crate::settings::CallDefault>,
    ) -> Self {
        for candidate in &mut self.ranked {
            candidate.defaults = Some(candidate_defaults(
                &candidate.agent,
                settings,
                policy,
                call_defaults,
            ));
        }
        self
    }
}

/// The defaults one agent's calls would get, from `call_defaults` and the role policy.
fn candidate_defaults(
    agent: &str,
    settings: &Settings,
    policy: Option<&roles::Policy>,
    call_defaults: &BTreeMap<String, crate::settings::CallDefault>,
) -> CandidateDefaults {
    let mut role = None;
    let mut max_role = None;
    let mut token_cap = None;
    let mut time_limit_secs = None;
    if let Some(policy) = policy
        && let Ok(agent_roles) = settings.agent_roles(agent, policy)
    {
        if let Ok(caps) = policy.capabilities(&agent_roles.default_role)
            && let Some(cap) = caps.hard_max_tokens
        {
            token_cap = Some(cap);
            time_limit_secs = Some(caps.max_time.as_secs());
        }
        max_role =
            (agent_roles.max_role != agent_roles.default_role).then_some(agent_roles.max_role);
        role = Some(agent_roles.default_role);
    }
    // The same effort fallback as a call: routing.toml after the account default.
    CandidateDefaults {
        effort: settings
            .default_effort(agent, agent, call_defaults)
            .map(|effort| effort.name().to_owned()),
        role,
        max_role,
        token_cap,
        time_limit_secs,
    }
}

/// Rank the eligible agents. `quotas` come in the user's preference order: among otherwise equal
/// accounts of one service, the earlier one (the primary first) wins.
pub fn route(
    task: &str,
    tier: Option<Tier>,
    kind: Option<&str>,
    quotas: &[Quota],
    settings: &Settings,
    now: DateTime<Utc>,
    local_available: impl Fn() -> bool,
) -> Result<Decision> {
    route_with_defaults(
        task,
        tier,
        kind,
        quotas,
        settings,
        &BTreeMap::new(),
        now,
        local_available,
    )
}

/// Rank the eligible agents, reading per-account default models from `call_defaults`.
#[allow(clippy::too_many_arguments)]
pub fn route_with_defaults(
    task: &str,
    tier: Option<Tier>,
    kind: Option<&str>,
    quotas: &[Quota],
    settings: &Settings,
    call_defaults: &BTreeMap<String, crate::settings::CallDefault>,
    now: DateTime<Utc>,
    local_available: impl Fn() -> bool,
) -> Result<Decision> {
    if let Some(kind) = kind {
        ensure!(valid_kind(kind), "invalid kind {kind:?}");
    }
    // A kind picks agents by the user's `routes` lists, so the inferred tier does not narrow it; an explicit tier still does.
    let tier_filter = tier.or_else(|| kind.is_none().then(|| infer_tier(task)));
    let tier = tier_filter.unwrap_or_else(|| infer_tier(task));
    let large = is_large_task(task);
    let mut limited = Vec::new();
    let mut skipped: Vec<(String, String)> = Vec::new();
    let mut ranked: Vec<_> = quotas
        .iter()
        .enumerate()
        .filter_map(|(position, quota)| {
            let strength = settings.0.get(&quota.agent)?;
            if !strength.enabled
                || tier_filter.is_some_and(|tier| !strength.tiers.contains(&tier))
                || kind.is_some_and(|kind| !strength.routes.iter().any(|route| route == kind))
            {
                return None;
            }
            if strength.adapter == "local" && !local_available() {
                return None;
            }
            let configured_model = settings.default_model(&quota.agent, call_defaults);
            let quota = quota.for_model(configured_model);
            if let Err(error) = quota.check_caps(Default::default(), now) {
                skipped.push((quota.agent.clone(), "past its cap".into()));
                limited.push(error);
                return None;
            }
            let mut headroom = None::<f64>;
            let mut five_hour = None;
            for window in &quota.windows {
                if window.used == Reading::Limited {
                    skipped.push((quota.agent.clone(), "limited right now".into()));
                    return None;
                }
                let Some(used) = window.used.upper_used() else {
                    continue;
                };
                let reset = window.resets_at.map(|reset| reset - now);
                if reset.is_some_and(|reset| reset <= chrono::TimeDelta::zero()) {
                    continue;
                }
                if (window.is_five_hour() || window.name == "Free") && used >= 90.0 {
                    skipped.push((quota.agent.clone(), "5-hour window full".into()));
                    return None;
                }
                if window.is_weekly() && used >= 95.0 {
                    skipped.push((quota.agent.clone(), "weekly share used".into()));
                    return None;
                }
                if window.is_five_hour() {
                    if window
                        .read_at
                        .is_some_and(|at| at <= now && now - at < crate::quota::STALE_READING)
                        && let Some((points_left, _)) = quota.window_headroom(window, now)
                    {
                        five_hour = Some(FiveHourHeadroom {
                            points_left,
                            seconds_until_reset: reset.map(|duration| duration.num_seconds()),
                        });
                    }
                } else if window.is_weekly() {
                    let days = reset.map_or(7.0, |duration| duration.as_seconds_f64() / 86400.0);
                    let share_used = quota
                        .limit_for(window)
                        .and_then(|cap| cap.share_used(Reading::Exact(used)))
                        .unwrap_or(used);
                    let daily = f64::from(100.0 - share_used) / days.max(0.5);
                    headroom = Some(headroom.map_or(daily, |previous| previous.min(daily)));
                }
            }
            // Pace: credits left / days left. Above the threshold a large task prefers copilot; at or below, keep the surplus.
            let pace = (strength.adapter == "copilot")
                .then(|| {
                    quota
                        .windows
                        .iter()
                        .find_map(|window| copilot::pace(window, now))
                })
                .flatten();
            let preferred = pace.is_some_and(|pace| large && pace > strength.copilot.pace_credits);
            Some(Candidate {
                agent: quota.agent.clone(),
                model: configured_model.map(str::to_owned),
                weight: strength.weight,
                headroom_per_day: headroom,
                five_hour,
                // The same rule as the briefing: OpenCode is free only on a `-free` model, and
                // Copilot's free plan still has a monthly credit cap.
                free: crate::posture::is_free(
                    &strength.adapter,
                    quota.plan.as_deref(),
                    configured_model,
                ),
                pace_credits_per_day: pace,
                preferred,
                demoted: pace.is_some() && !preferred,
                preference: (strength.adapter.clone(), position),
                defaults: None,
                reserved: None,
            })
        })
        .collect();
    // A paid agent whose quota was never read is ranked after the ones with known headroom (pessimistic).
    let score = |candidate: &Candidate| match candidate.headroom_per_day {
        Some(value) => value,
        None if candidate.free => f64::INFINITY,
        None => -1.0,
    };
    let short_score = |candidate: &Candidate| {
        candidate
            .five_hour
            .as_ref()
            .map_or(-1.0, FiveHourHeadroom::points_per_hour)
    };
    let class = |candidate: &Candidate| match (candidate.preferred, candidate.demoted) {
        (true, _) => 0,
        (_, true) => 2,
        _ => 1,
    };
    ranked.sort_by(|a, b| {
        class(a)
            .cmp(&class(b))
            .then_with(|| b.weight.cmp(&a.weight))
            .then_with(|| score(b).total_cmp(&score(a)))
            .then_with(|| short_score(b).total_cmp(&short_score(a)))
            .then_with(|| a.preference.cmp(&b.preference))
    });
    let Some(chosen) = ranked.first() else {
        if quotas.is_empty() {
            bail!("{NO_AGENTS_INSTALLED}");
        }
        if let Some(error) = limited.into_iter().next() {
            return Err(error);
        }
        if let Some(kind) = kind {
            if settings
                .0
                .values()
                .any(|strength| strength.routes.iter().any(|route| route == kind))
            {
                bail!("no eligible installed agent for kind {kind:?}");
            }
            bail!("no agent lists routes = [\"{kind}\"]; add it to an agent in routing.toml");
        }
        bail!("no eligible installed adapter for a {} task", tier.as_str());
    };
    let details = if chosen.free {
        if chosen.agent == "local" {
            "local".into()
        } else {
            "free".into()
        }
    } else {
        chosen.headroom_description()
    };
    let what = kind.map_or_else(
        || format!("{} task", tier.as_str()),
        |kind| format!("{kind} work"),
    );
    let mut reason = format!("{}: {what}, {details}", chosen.agent);
    if let (true, Some(pace)) = (chosen.preferred, chosen.pace_credits_per_day) {
        reason.push_str(&format!(
            "; large task and pace {pace:.1} credits/day is above {:.1}",
            settings.0[&chosen.agent].copilot.pace_credits
        ));
    } else if let Some(next) = ranked.get(1) {
        if chosen.weight > next.weight {
            reason.push_str(&format!(
                "; weight {} vs {} {}",
                chosen.weight, next.agent, next.weight
            ));
        } else if (score(chosen), short_score(chosen)) > (score(next), short_score(next)) {
            reason.push_str(&format!(
                " vs {} {}",
                next.agent,
                next.headroom_description()
            ));
        }
    }
    Ok(Decision {
        agent: chosen.agent.clone(),
        model: chosen.model.clone(),
        reason,
        ranked,
        skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{quota::Window, room::Room};

    #[test]
    fn sandbox_confirmation_follows_the_effective_senior_ceiling() -> Result<()> {
        use crate::sandbox_ack::senior_without_sandbox;

        let routing = Settings::parse(
            r#"
[codex]
role = "senior"
sandbox = "off"
[claude]
role = "auto"
default_role = "operator"
sandbox = "best-effort"
[maximum]
adapter = "codex"
role = "auto"
default_role = "junior"
max_role = "senior"
sandbox = "off"
[legacy]
adapter = "claude"
role = "junior"
roles = ["viewer", "senior"]
sandbox = "off"
[lower]
adapter = "codex"
role = "senior"
roles = ["junior"]
sandbox = "off"
[default]
adapter = "claude"
sandbox = "off"
[implicit]
adapter = "claude"
role = "senior"
[required]
adapter = "codex"
role = "senior"
sandbox = "required"
"#,
        )?;
        let policy = |on| {
            roles::Policy::from_table(toml::from_str(&format!("[roles]\nsenior = {on}"))?, true)
        };
        assert_eq!(
            senior_without_sandbox(&routing, &policy(true)?, true),
            ["claude", "codex", "legacy", "maximum"]
        );
        assert!(senior_without_sandbox(&routing, &policy(false)?, true).is_empty());
        assert!(senior_without_sandbox(&routing, &policy(true)?, false).is_empty());
        Ok(())
    }

    #[test]
    fn confirmation_cannot_override_an_adapter_restriction() -> Result<()> {
        let policy = roles::Policy::from_table(toml::from_str("[roles]\nsenior = true")?, true)?;
        for adapter in ["agy", "cursor", "devin", "copilot", "local"] {
            let routing = Settings::parse(&format!(
                "[other]\nadapter = '{adapter}'\nrole = 'senior'\nsandbox = 'best-effort'"
            ))?;
            assert!(crate::sandbox_ack::senior_without_sandbox(&routing, &policy, true).is_empty());
        }
        Ok(())
    }

    #[test]
    fn required_and_untrusted_calls_do_not_need_sandbox_confirmation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let routing = Settings::parse(
            "[codex]\nrole = 'senior'\nsandbox = 'off'\n[claude]\nrole = 'senior'",
        )?;
        let mut policy =
            roles::Policy::from_table(toml::from_str("[roles]\nsenior = true")?, true)?;
        let resolve = |policy: &roles::Policy, agent: &str, requested, approved| {
            routing.resolve_adapter_role(&room, policy, agent, agent, requested, approved)
        };
        assert_eq!(
            resolve(&policy, "claude", None, false)?.role,
            roles::Role::Operator
        );
        assert_eq!(
            resolve(&policy, "codex", Some("junior"), false)?.role,
            roles::Role::Contributor
        );
        policy.trusted = false;
        assert_eq!(
            routing.sandbox_mode("codex", policy.trusted),
            SandboxMode::Required
        );
        assert_eq!(
            resolve(&policy, "codex", None, false)?.role,
            roles::Role::Contributor
        );
        assert_eq!(
            resolve(&policy, "codex", Some("senior"), true)?.role,
            roles::Role::Operator
        );
        Ok(())
    }

    #[test]
    fn no_installed_agents_are_reported_with_installation_guidance() {
        let error = route(
            "task",
            None,
            None,
            &[],
            &Settings::default(),
            Utc::now(),
            || false,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), NO_AGENTS_INSTALLED);
    }

    #[test]
    fn legacy_role_names_in_settings_load_as_canonical_roles() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = tempfile::tempdir()?;
        let _state = crate::state::test_state::StateHome::set(state.path().to_path_buf());
        let room = Room::init(dir.path())?;
        // A folder that is not trusted ignores a ceiling above the built-in one (junior).
        crate::trust::set(&room.workspace(), true)?;
        fs::write(
            room.path().join("routing.toml"),
            "[intern-call]\nadapter = 'codex'\nrole = 'viewer'\n[junior-call]\nadapter = 'codex'\nrole = 'auto'\nmax_role = 'contributor'\n[senior-call]\nadapter = 'codex'\nroles = ['viewer', 'operator']\n",
        )?;
        fs::write(
            room.path().join("room.toml"),
            "[roles]\noperator = false\n[roles.senior]\nmax_time = '30m'\n[roles.contributor]\nmax_time = '20m'\n",
        )?;

        let policy = roles::Policy::load(&room)?;
        let settings = Settings::load(room.path())?;
        for (agent, name) in [
            ("intern-call", "intern"),
            ("junior-call", "junior"),
            ("senior-call", "senior"),
        ] {
            assert_eq!(settings.agent_roles(agent, &policy)?.max_role, name);
        }
        assert!(!policy.senior);
        assert_eq!(policy.obsolete, ["roles.junior", "roles.senior"]);

        let seen = crate::profile::custom::Seen::read(room.path())?;
        let change = crate::profile::custom::set_one(
            room.path(),
            "roles.operator",
            toml::Value::Boolean(false),
            &seen,
            crate::profile::custom::BY_APP,
        )?;
        assert_eq!(change.setting, "roles.senior");
        let rewritten = fs::read_to_string(room.path().join("room.toml"))?;
        let rewritten: toml::Table = toml::from_str(&rewritten)?;
        assert_eq!(
            rewritten["roles"]["senior"]["enabled"].as_bool(),
            Some(false)
        );
        assert_eq!(
            rewritten["roles"]["senior"]["max_time"].as_str(),
            Some("30m")
        );
        assert_eq!(
            rewritten["roles"]["junior"]["max_time"].as_str(),
            Some("20m")
        );
        assert!(rewritten["roles"].get("operator").is_none());
        assert!(rewritten["roles"].get("contributor").is_none());
        assert!(!roles::Policy::load(&room)?.senior);

        let seen = crate::profile::custom::Seen::read(room.path())?;
        crate::profile::custom::set_one(
            room.path(),
            "routing.intern-call.role",
            toml::Value::String("viewer".into()),
            &seen,
            crate::profile::custom::BY_APP,
        )?;
        let rewritten = fs::read_to_string(room.path().join("routing.toml"))?;
        let rewritten: toml::Table = toml::from_str(&rewritten)?;
        assert_eq!(rewritten["intern-call"]["role"].as_str(), Some("intern"));
        assert_eq!(
            rewritten["junior-call"]["max_role"].as_str(),
            Some("junior")
        );
        assert_eq!(
            rewritten["senior-call"]["roles"],
            toml::Value::Array(vec!["intern".into(), "senior".into()])
        );
        Ok(())
    }

    #[test]
    fn workspace_role_defaults_and_agent_overrides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("room.toml");
        fs::write(
            &config,
            "[workspace]\ndefault_junior = 'shared'\ndefault_senior = 'exclusive'",
        )?;
        let policy = RoomPolicy::load(dir.path())?;
        let settings = Settings::parse(
            "[opencode]\nworkspace = 'exclusive'\n[codex]\ntiers = ['light']\nrole = 'senior'\n[cursor]\nrole = 'senior'\n[claude]\nrole = 'senior'",
        )?;
        assert_eq!(
            settings.workspace_access("codex", &policy),
            Access::Exclusive
        );
        assert_eq!(
            settings.workspace_access("cursor", &policy),
            Access::Exclusive
        );
        assert_eq!(
            settings.workspace_access("claude", &policy),
            Access::Exclusive
        );
        assert_eq!(
            settings.workspace_access("opencode", &policy),
            Access::Exclusive
        );
        assert!(
            format!("{:#}", Settings::parse("[unknown]").err().unwrap())
                .contains("unknown adapter unknown")
        );
        assert!(
            format!(
                "{:#}",
                Settings::parse("[codex]\nworkspace = 'wrong'")
                    .err()
                    .unwrap()
            )
            .contains("workspace")
        );
        Ok(())
    }

    #[test]
    fn loads_extra_args_and_effort_with_file_context_on_errors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("routing.toml");
        fs::write(
            &path,
            r#"
[codex]
args = [
    "--search",
    '--add-dir',
    "a,b # c",
    "-c",
    "name=\"quoted\"",
]
effort = "max"
"#,
        )?;
        let settings = Settings::load(dir.path())?;
        assert_eq!(
            settings.args("codex"),
            ["--search", "--add-dir", "a,b # c", "-c", "name=\"quoted\""]
        );
        assert_eq!(settings.effort("codex"), Some(Effort::Max));
        assert!(settings.args("claude").is_empty());
        assert_eq!(settings.effort("claude"), None);
        for (line, reason) in [
            ("args = [false]", "array of strings"),
            ("effort = 'extreme'", "unsupported effort"),
        ] {
            fs::write(&path, format!("[codex]\n{line}"))?;
            let error = format!("{:#}", Settings::load(dir.path()).err().unwrap());
            assert!(
                error.contains("routing.toml") && error.contains(reason),
                "{error}"
            );
        }
        Ok(())
    }

    #[test]
    fn parses_legacy_tier_names() -> Result<()> {
        assert_eq!("junior".parse::<Tier>()?, Tier::Light);
        assert_eq!("senior".parse::<Tier>()?, Tier::Heavy);

        let settings = Settings::parse("[codex]\ntiers = ['junior', 'senior']")?;
        assert_eq!(settings.0["codex"].tiers, [Tier::Light, Tier::Heavy]);
        assert!(!settings.0["codex"].tiers.contains(&Tier::Medium));
        Ok(())
    }

    #[test]
    fn routes_medium_tasks_to_a_medium_only_agent() -> Result<()> {
        let settings = Settings::parse(
            "[opencode]\ntiers = ['medium']\n[codex]\nweight = 1\n[agy]\nweight = 10\ntiers = ['light', 'heavy']",
        )?;
        let quotas = ["opencode", "codex", "agy"].map(|agent| Quota {
            agent: agent.into(),
            windows: Vec::new(),
            limits: Limits::default(),
            plan: None,
            error: None,
        });
        let decision = route(
            "Update the storage layer",
            Some(Tier::Medium),
            None,
            &quotas,
            &settings,
            Utc::now(),
            || true,
        )?;
        assert_eq!(decision.agent, "opencode");
        assert!(decision.reason.starts_with("opencode: medium task"));
        assert_eq!(settings.0["codex"].tiers, Tier::ALL);
        assert_eq!(decision.ranked.len(), 2);
        assert_eq!(decision.ranked[1].agent, "codex");
        Ok(())
    }

    #[test]
    fn infers_tiers_from_words_and_phrases() {
        for task in [
            "Design a storage layer",
            "Evaluate the ARCHITECTURE",
            "Debug a thread race",
            "Fix the deadlock",
            "Review security",
            "The requirements are unclear",
            "Resolve ambiguous behavior",
        ] {
            assert_eq!(infer_tier(task), Tier::Heavy, "{task}");
        }
        assert_eq!(
            infer_tier("Rename designations and format files"),
            Tier::Light
        );
    }

    #[test]
    fn ranks_with_weight_headroom_and_exhaustion() -> Result<()> {
        let settings = Settings::parse(
            "[agy]\nweight = 2\n[claude]\nweight = 10\ntiers = ['light', 'medium', 'heavy']",
        )?;
        let now = DateTime::from_timestamp_secs(0).unwrap();
        let window = |name: &str, used, seconds| Window {
            name: name.into(),
            used,
            resets_at: DateTime::from_timestamp_secs(seconds),
            read_at: Some(now),
            credits: None,
        };
        let quota = |agent: &str, windows, plan: Option<&str>| Quota {
            agent: agent.into(),
            windows,
            limits: Limits::default(),
            plan: plan.map(str::to_owned),
            error: None,
        };
        let mut quotas = [
            quota(
                "opencode",
                vec![window("Weekly", Reading::Unknown, 86400)],
                Some("free"),
            ),
            quota(
                "agy",
                vec![window("Weekly", Reading::Range(60.0, 85.0), 17280)],
                None,
            ),
            quota(
                "codex",
                vec![window("Weekly", Reading::Exact(65.0), 86400)],
                None,
            ),
            quota(
                "claude",
                vec![window("5 h", Reading::Range(87.0, 90.0), 3600)],
                None,
            ),
        ];
        // OpenCode reports `plan = "free"` for any model; only a `-free` model is free.
        let paid = route("Format files", None, None, &quotas, &settings, now, || true)?;
        let opencode = paid.ranked.iter().find(|c| c.agent == "opencode").unwrap();
        assert!(!opencode.free);
        assert!(!paid.reason.contains("unlimited"), "{}", paid.reason);
        let free_defaults = BTreeMap::from([(
            "opencode".to_owned(),
            crate::settings::CallDefault {
                model: Some("opencode/deepseek-v4.1-flash-free".into()),
                effort: None,
                models: Vec::new(),
                approved_models: Vec::new(),
            },
        )]);
        let decision = route_with_defaults(
            "Format files",
            None,
            None,
            &quotas,
            &settings,
            &free_defaults,
            now,
            || true,
        )?;
        assert_eq!(decision.agent, "opencode");
        assert!(decision.reason.contains("free"));
        let ranking: Vec<_> = decision
            .ranked
            .iter()
            .map(|candidate| (candidate.agent.as_str(), candidate.headroom_per_day))
            .collect();
        assert_eq!(
            ranking,
            [
                ("opencode", None),
                ("codex", Some(35.0)),
                ("agy", Some(30.0))
            ]
        );

        let decision = route(
            "Format files",
            Some(Tier::Heavy),
            None,
            &quotas,
            &settings,
            now,
            || true,
        )?;
        assert_eq!(decision.agent, "codex");
        assert!(decision.reason.contains("35.0%/day"));
        quotas[2].windows[0].used = Reading::Exact(95.0);
        let decision = route(
            "Design a cache",
            None,
            None,
            &quotas,
            &settings,
            now,
            || true,
        )?;
        assert_eq!(decision.agent, "agy");
        assert_eq!(decision.ranked.len(), 1);

        // A paid agent whose quota was never read ranks after one with known headroom, at equal weight.
        let settings = Settings::parse("[agy]\nweight = 1\n[claude]\nweight = 1")?;
        let quotas = [
            quota("claude", Vec::new(), None),
            quota(
                "agy",
                vec![window("Weekly", Reading::Exact(90.0), 86400)],
                None,
            ),
        ];
        let decision = route(
            "Design a cache",
            None,
            None,
            &quotas,
            &settings,
            now,
            || true,
        )?;
        assert_eq!(decision.agent, "agy");
        assert!(
            decision.ranked[1]
                .headroom_description()
                .contains("unknown")
        );
        Ok(())
    }

    #[test]
    fn short_window_breaks_weekly_ties_using_headroom_and_reset() -> Result<()> {
        let settings = Settings::parse("[codex]\nweight = 1\n[claude]\nweight = 1")?;
        let now = DateTime::from_timestamp_secs(0).unwrap();
        let quota = |agent: &str, used, minutes| Quota {
            agent: agent.into(),
            windows: vec![
                Window {
                    name: "Weekly".into(),
                    used: Reading::Exact(30.0),
                    resets_at: Some(now + chrono::TimeDelta::days(3)),
                    read_at: Some(now),
                    credits: None,
                },
                Window {
                    name: "5 h".into(),
                    used,
                    resets_at: Some(now + chrono::TimeDelta::minutes(minutes)),
                    read_at: Some(now),
                    credits: None,
                },
            ],
            limits: Limits::default(),
            plan: None,
            error: None,
        };
        let mut quotas = [
            quota("claude", Reading::Range(20.0, 80.0), 30),
            quota("codex", Reading::Exact(40.0), 60),
        ];
        let pick = |quotas: &[Quota]| {
            route("Design a cache", None, None, quotas, &settings, now, || {
                true
            })
        };
        let decision = pick(&quotas)?;
        assert_eq!(decision.agent, "codex");
        assert!(
            decision
                .reason
                .contains("60.0 points left, resets in 60 min")
        );
        quotas[1].windows[1].resets_at = Some(now + chrono::TimeDelta::hours(3));
        assert_eq!(pick(&quotas)?.agent, "claude");
        quotas[0].windows[1].used = Reading::Range(20.0, 90.0);
        assert_eq!(pick(&quotas)?.agent, "codex");
        Ok(())
    }

    fn copilot_quota(cap: f64, used: f64, reading: Reading, now: DateTime<Utc>) -> Quota {
        Quota {
            agent: "copilot".into(),
            windows: vec![Window {
                name: "Month".into(),
                used: reading,
                resets_at: Some(now + chrono::Duration::days(10)),
                read_at: Some(now),
                credits: Some(crate::quota::Credits { cap, used }),
            }],
            limits: Limits::default(),
            plan: Some("free".into()),
            error: None,
        }
    }

    #[test]
    fn copilot_is_preferred_for_large_tasks_only_while_the_pace_is_above_the_threshold()
    -> Result<()> {
        let now = DateTime::from_timestamp_secs(0).unwrap();
        let settings = Settings::parse("[copilot]\npace_credits = 10\nweight = 1")?;
        assert_eq!(settings.copilot().pace_credits, 10.0);
        let large = "Implement the feature.\n".repeat(30);
        let opencode = crate::adapters::opencode::fresh_quota();
        let ranking = |quota: Quota, task: &str| -> Result<Vec<String>> {
            let decision = route(
                task,
                None,
                None,
                &[opencode.clone(), quota],
                &settings,
                now,
                || true,
            )?;
            Ok(decision.ranked.iter().map(|c| c.agent.clone()).collect())
        };
        // 120 credits left over 10 days: 12 a day, above 10.
        let rich = copilot_quota(200.0, 80.0, Reading::Exact(40.0), now);
        assert_eq!(ranking(rich.clone(), &large)?, ["copilot", "opencode"]);
        let decision = route(
            &large,
            None,
            None,
            &[opencode.clone(), rich.clone()],
            &settings,
            now,
            || true,
        )?;
        assert!(
            decision
                .reason
                .contains("pace 12.0 credits/day is above 10.0")
        );
        assert_eq!(decision.ranked[0].pace_credits_per_day, Some(12.0));
        // Copilot Free has a monthly credit cap, so it is never "free, unlimited".
        assert!(!decision.ranked[0].free);
        // A small task keeps the surplus, and so does a pace at or below the threshold.
        assert_eq!(ranking(rich, "Format the board")?, ["opencode", "copilot"]);
        let poor = copilot_quota(200.0, 100.0, Reading::Exact(50.0), now);
        assert_eq!(ranking(poor, &large)?, ["opencode", "copilot"]);
        // Spent or limited: never a candidate or never preferred.
        let spent = copilot_quota(200.0, 250.0, Reading::Estimate(125.0), now);
        assert_eq!(ranking(spent, &large)?, ["opencode", "copilot"]);
        let limited = copilot_quota(200.0, 200.0, Reading::Limited, now);
        assert_eq!(ranking(limited, &large)?, ["opencode"]);
        Ok(())
    }

    #[test]
    fn reads_copilot_settings_from_routing_toml() -> Result<()> {
        let settings = Settings::parse(
            "[copilot]\nplan = 'pro'\nmonthly_cap = 1000\npace_credits = 3.5\noverage = true",
        )?;
        assert_eq!(
            settings.copilot(),
            &CopilotSettings {
                plan: "pro".into(),
                monthly_cap: Some(1000.0),
                pace_credits: 3.5,
                overage: true
            }
        );
        assert_eq!(Settings::default().copilot(), &CopilotSettings::default());
        let error = format!(
            "{:#}",
            Settings::parse("[copilot]\nplan = 'gold'").err().unwrap()
        );
        assert!(
            error.contains("[copilot]") && error.contains("plan must be"),
            "{error}"
        );
        assert!(Settings::parse("[codex]\npace_credits = 1").is_err());
        Ok(())
    }

    #[test]
    fn the_preferred_account_wins_among_equals() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let settings = Settings::parse(&format!(
            "[claude]\n[claude2]\nadapter = 'claude'\nconfig_dir = '{}'\n[codex]\nweight = 0",
            dir.path().display()
        ))?;
        let now = DateTime::from_timestamp_secs(0).unwrap();
        let quota = |agent: &str| Quota {
            agent: agent.into(),
            windows: Vec::new(),
            limits: Limits::default(),
            plan: None,
            error: None,
        };
        let pick = |order: &[&str]| {
            let quotas: Vec<_> = order.iter().map(|agent| quota(agent)).collect();
            route(
                "Design a cache",
                Some(Tier::Heavy),
                None,
                &quotas,
                &settings,
                now,
                || true,
            )
            .map(|decision| decision.agent)
        };
        // The input order is the user's preference (primary first); it only breaks ties.
        assert_eq!(pick(&["claude", "claude2"])?, "claude");
        assert_eq!(pick(&["claude2", "claude"])?, "claude2");
        Ok(())
    }

    #[test]
    fn routes_a_kind_only_to_agents_that_list_it() -> Result<()> {
        let settings = Settings::parse(
            "[opencode]\nroutes = ['review', 'explain']\nweight = 1\ntiers = ['light']\n[codex]\nroutes = ['review']\nweight = 5\ntiers = ['heavy']\n[agy]\nweight = 9",
        )?;
        assert_eq!(settings.routes("opencode"), ["review", "explain"]);
        assert!(settings.routes("agy").is_empty());
        let now = DateTime::from_timestamp_secs(0).unwrap();
        let quotas = [
            crate::adapters::opencode::fresh_quota(),
            Quota {
                agent: "codex".into(),
                windows: Vec::new(),
                limits: Limits::default(),
                plan: None,
                error: None,
            },
            Quota {
                agent: "agy".into(),
                windows: Vec::new(),
                limits: Limits::default(),
                plan: None,
                error: None,
            },
        ];
        let go = |task, tier, kind| route(task, tier, kind, &quotas, &settings, now, || true);
        // The kind ignores the inferred tier: a heavy-sounding review still reaches opencode, but weight orders them.
        let decision = go("Design a cache", None, Some("review"))?;
        let agents: Vec<_> = decision.ranked.iter().map(|c| c.agent.as_str()).collect();
        assert_eq!(agents, ["codex", "opencode"]);
        assert!(decision.reason.starts_with("codex: review work"));
        let decision = go("Format files", None, Some("explain"))?;
        assert_eq!(decision.agent, "opencode");
        // An explicit tier still narrows the kind.
        let decision = go("Format files", Some(Tier::Light), Some("review"))?;
        assert_eq!(decision.agent, "opencode");
        assert_eq!(decision.ranked.len(), 1);
        // Without a kind every agent stays eligible and `routes` has no effect.
        let decision = go("Format files", Some(Tier::Light), None)?;
        assert!(decision.ranked.iter().any(|c| c.agent == "agy"));
        // A kind nobody lists is an error that names the fix.
        let error = go("Format files", None, Some("comment")).unwrap_err();
        assert!(
            error.to_string().contains("routes = [\"comment\"]"),
            "{error}"
        );
        assert!(go("x", None, Some("Bad Kind")).is_err());
        Ok(())
    }

    #[test]
    fn a_configured_kind_reports_unavailable_agents_without_suggesting_a_new_route() -> Result<()> {
        let settings = Settings::parse("[local]\nroutes = ['review']\ntiers = ['light']")?;
        let mut quota = Quota {
            agent: "local".into(),
            windows: Vec::new(),
            limits: Limits::default(),
            plan: Some("local".into()),
            error: None,
        };
        let now = DateTime::from_timestamp_secs(0).unwrap();
        let unavailable = |quota: &Quota, tier, local_available| {
            route(
                "Review the plan",
                tier,
                Some("review"),
                std::slice::from_ref(quota),
                &settings,
                now,
                || local_available,
            )
            .unwrap_err()
            .to_string()
        };
        let closed_power_gate = unavailable(&quota, None, false);
        let wrong_tier = unavailable(&quota, Some(Tier::Heavy), true);
        quota.windows.push(Window {
            name: "5 h".into(),
            used: Reading::Exact(90.0),
            resets_at: None,
            read_at: None,
            credits: None,
        });
        let quota_threshold = unavailable(&quota, None, true);
        for error in [closed_power_gate, wrong_tier, quota_threshold] {
            assert_eq!(error, "no eligible installed agent for kind \"review\"");
        }
        Ok(())
    }

    #[test]
    fn routes_are_validated_and_stay_apart_from_permission_roles() -> Result<()> {
        assert!(Settings::parse("[codex]\nroutes = 'review'").is_err());
        assert!(Settings::parse("[codex]\nroutes = ['Review']").is_err());
        assert!(Settings::parse("[codex]\nroutes = ['']").is_err());
        let settings = Settings::parse(
            "[codex]\nroles = ['junior', 'senior']\nroutes = ['review']\nlock_role = true",
        )?;
        assert_eq!(settings.routes("codex"), ["review"]);
        let dir = tempfile::tempdir()?;
        let state = tempfile::tempdir()?;
        let _state = crate::state::test_state::StateHome::set(state.path().to_path_buf());
        let room = Room::init(dir.path())?;
        crate::trust::set(&room.workspace(), true)?;
        let policy = roles::Policy::load(&room)?;
        // The old locked list still loads: its highest role is the ceiling.
        assert_eq!(settings.agent_roles("codex", &policy)?.max_role, "senior");
        Ok(())
    }

    #[test]
    fn local_url_and_power_parse_with_defaults() -> Result<()> {
        let defaults = Settings::parse("[local]\nweight = 2")?;
        assert_eq!(defaults.local_url(), None);
        assert_eq!(defaults.local_power(), LocalPower::BatteryPauses);
        let set = Settings::parse("[local]\nurl = 'http://127.0.0.1:9000/v1'\npower = 'always'")?;
        assert_eq!(set.local_url(), Some("http://127.0.0.1:9000/v1"));
        assert_eq!(set.local_power(), LocalPower::Always);
        assert_eq!(Settings::parse("[local]\nurl = ''")?.local_url(), None);
        assert!(Settings::parse("[local]\npower = 'never'").is_err());
        assert!(Settings::parse("[local]\nurl = 'https://example.com'").is_err());
        assert!(Settings::parse("[codex]\npower = 'always'").is_err());
        Ok(())
    }

    #[test]
    fn skips_local_when_power_check_fails() -> Result<()> {
        let quotas = [
            crate::adapters::local::quota(),
            crate::adapters::opencode::fresh_quota(),
        ];
        let settings = Settings::default();
        let now = "2026-12-02T12:00:00Z".parse()?;
        let decision = route("format", None, None, &quotas, &settings, now, || false)?;
        assert_eq!(decision.agent, "opencode");
        assert_eq!(decision.ranked.len(), 1);
        let decision = route("format", None, None, &quotas, &settings, now, || true)?;
        assert_eq!(decision.agent, "opencode");
        assert_eq!(decision.ranked[1].agent, "local");
        assert!(decision.ranked[1].free);
        Ok(())
    }

    #[test]
    fn loads_defaults_preserves_room_overrides_and_ignores_legacy_model() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let empty = BTreeMap::new();
        assert_eq!(
            Settings::load(dir.path())?.default_model("opencode", &empty),
            None
        );
        Room::init(dir.path())?;
        let settings = Settings::load(dir.path())?;
        assert_eq!(settings.default_model("codex", &empty), None);
        assert_eq!(
            settings.default_model("local", &empty),
            Some(crate::adapters::local::DEFAULT_MODEL)
        );
        // Old routing.toml files that still contain `model` load cleanly and ignore the key.
        fs::write(
            dir.path().join("routing.toml"),
            r#"
[opencode]
enabled = false # Temporarily unavailable

[claude]
tiers = [
    "light",
    'heavy',
]
weight = 5
model = 'example/claude' # Legacy key, ignored
"#,
        )?;
        Room::init(dir.path())?;
        let settings = Settings::load(dir.path())?;
        assert!(!settings.0["opencode"].enabled);
        assert_eq!(settings.default_model("claude", &empty), None);
        assert_eq!(settings.0["claude"].weight, 5);
        assert_eq!(settings.0["claude"].tiers, [Tier::Light, Tier::Heavy]);
        // A file with tables lists only those; an unnamed agent otherwise keeps its defaults.
        assert!(!settings.lists("codex"));
        let mut unlisted = Settings::default().0["codex"].clone();
        unlisted.listed = false;
        assert_eq!(settings.0["codex"], unlisted);

        fs::remove_file(dir.path().join("routing.toml"))?;
        Room::open(dir.path())?.ensure_routing_config()?;
        assert_eq!(Settings::load(dir.path())?.0, Settings::default().0);
        Ok(())
    }

    #[test]
    fn agy_routing_uses_the_call_defaults_model_family_or_lowest() -> Result<()> {
        let now: DateTime<Utc> = "2026-12-06T03:10:00Z".parse()?;
        let quotas = [
            Quota {
                agent: "agy".into(),
                windows: vec![
                    Window {
                        name: "5 h Claude".into(),
                        used: Reading::Exact(92.0),
                        resets_at: Some(now + chrono::TimeDelta::hours(4)),
                        read_at: Some(now - chrono::TimeDelta::minutes(5)),
                        credits: None,
                    },
                    Window {
                        name: "5 h Gemini".into(),
                        used: Reading::Exact(3.0),
                        resets_at: Some(now + chrono::TimeDelta::hours(4)),
                        read_at: Some(now - chrono::TimeDelta::minutes(5)),
                        credits: None,
                    },
                ],
                limits: Limits::default(),
                plan: Some("AI Pro or Ultra".into()),
                error: None,
            },
            Quota {
                agent: "codex".into(),
                windows: vec![Window {
                    name: "Weekly".into(),
                    used: Reading::Exact(50.0),
                    resets_at: Some(now + chrono::TimeDelta::days(3)),
                    read_at: Some(now),
                    credits: None,
                }],
                limits: Limits::default(),
                plan: None,
                error: None,
            },
        ];

        let settings = Settings::parse("[agy]\nweight = 5\n[codex]\nweight = 1")?;

        // Gemini model uses 5 h Gemini (3% used): agy is eligible and wins by weight.
        let gemini_defaults = BTreeMap::from([(
            "agy".to_owned(),
            crate::settings::CallDefault {
                model: Some("gemini-4-carbon-high".into()),
                effort: None,
                models: Vec::new(),
                approved_models: Vec::new(),
            },
        )]);
        let decision = route_with_defaults(
            "Design a cache",
            None,
            None,
            &quotas,
            &settings,
            &gemini_defaults,
            now,
            || true,
        )?;
        assert_eq!(decision.agent, "agy");
        assert!(
            decision.reason.contains("5h 97.0 points left"),
            "{}",
            decision.reason
        );

        // Claude model uses 5 h Claude (92% >= 90%): agy is skipped.
        let claude_defaults = BTreeMap::from([(
            "agy".to_owned(),
            crate::settings::CallDefault {
                model: Some("claude-opus-5-5-high".into()),
                effort: None,
                models: Vec::new(),
                approved_models: Vec::new(),
            },
        )]);
        let decision = route_with_defaults(
            "Design a cache",
            None,
            None,
            &quotas,
            &settings,
            &claude_defaults,
            now,
            || true,
        )?;
        assert_eq!(decision.agent, "codex");

        // Unknown/omitted model falls back to the lowest family (5 h Claude at 92%): agy is skipped.
        let decision = route(
            "Design a cache",
            None,
            None,
            &quotas,
            &settings,
            now,
            || true,
        )?;
        assert_eq!(decision.agent, "codex");
        Ok(())
    }

    #[test]
    fn a_reserved_agent_is_listed_with_its_reason_and_not_chosen() {
        let candidate = |agent: &str| Candidate {
            agent: agent.into(),
            model: None,
            weight: 1,
            headroom_per_day: None,
            five_hour: None,
            free: false,
            pace_credits_per_day: None,
            preferred: false,
            demoted: false,
            preference: (agent.into(), 0),
            defaults: None,
            reserved: None,
        };
        let decision = || Decision {
            agent: "codex".into(),
            model: None,
            reason: "codex: best".into(),
            ranked: vec![candidate("codex"), candidate("claude")],
            skipped: Vec::new(),
        };
        let reasons = |agent: &str| match agent {
            "codex" => Some("codex is held for room x".to_owned()),
            _ => None,
        };
        let picked = decision().with_reservations(reasons).unwrap();
        assert_eq!(picked.agent, "claude");
        assert_eq!(picked.ranked.len(), 2);
        assert_eq!(picked.ranked[1].agent, "codex");
        assert_eq!(
            picked.ranked[1].reserved.as_deref(),
            Some("codex is held for room x")
        );
        let json = serde_json::to_value(&picked).unwrap();
        assert_eq!(json["ranked"][1]["reserved"], "codex is held for room x");
        let all = |_: &str| Some("all held".to_owned());
        assert_eq!(decision().with_reservations(all).unwrap_err(), "all held");
    }

    #[test]
    fn listed_defaults_fall_back_like_a_call_does() -> Result<()> {
        let settings = Settings::parse("[codex]\neffort = 'high'")?;
        let mut call_defaults = BTreeMap::new();
        let of = |agent, call_defaults: &BTreeMap<_, _>| {
            candidate_defaults(agent, &settings, None, call_defaults)
        };
        assert_eq!(of("codex", &call_defaults).effort.as_deref(), Some("high"));
        let absent = serde_json::to_value(of("claude", &call_defaults))?;
        assert_eq!(absent, serde_json::json!({}));
        // The account's own default wins over routing.toml.
        call_defaults.insert(
            "codex".to_owned(),
            crate::settings::CallDefault {
                model: None,
                effort: Some("low".into()),
                models: Vec::new(),
                approved_models: Vec::new(),
            },
        );
        assert_eq!(of("codex", &call_defaults).effort.as_deref(), Some("low"));
        Ok(())
    }

    #[test]
    fn an_untrusted_room_ignores_the_conversation_keys() -> Result<()> {
        let text = "[codex]\nconversation = true\nconversation_round_trips = 25\nconversation_on_limit = \"ask\"\n";
        let policy = RoomPolicy::default();
        let untrusted = roles::Policy::from_table(toml::Table::new(), false)?;
        let trusted = roles::Policy::from_table(toml::Table::new(), true)?;
        let mut settings = Settings::parse(text)?;
        let ignored = settings.ignored_settings(&policy, &untrusted);
        for key in [
            "codex.conversation",
            "codex.conversation_round_trips",
            "codex.conversation_on_limit",
        ] {
            assert!(ignored.iter().any(|listed| listed == key), "{key}");
        }
        assert!(settings.ignored_settings(&policy, &trusted).is_empty());
        // The untrusted room reads the keys as the defaults.
        settings.ignore_conversation_keys();
        assert!(!settings.conversation("codex"));
        assert_eq!(
            settings.conversation_round_trips("codex"),
            DEFAULT_CONVERSATION_ROUND_TRIPS
        );
        assert_eq!(
            settings.conversation_on_limit("codex"),
            ConversationOnLimit::Cancel
        );
        // A trusted room reads them.
        let read = Settings::parse(text)?;
        assert!(read.conversation("codex"));
        assert_eq!(read.conversation_round_trips("codex"), 25);
        assert_eq!(
            read.conversation_on_limit("codex"),
            ConversationOnLimit::Ask
        );
        Ok(())
    }

    #[test]
    fn conversation_settings_default_and_parse_valid_values() -> Result<()> {
        let defaults = Settings::parse("")?;
        assert!(!defaults.conversation("codex"));
        assert_eq!(defaults.conversation_round_trips("codex"), 8);
        assert_eq!(
            defaults.conversation_on_limit("codex"),
            ConversationOnLimit::Cancel
        );

        let configured = Settings::parse(
            "[codex]\nconversation = true\nconversation_round_trips = 25\nconversation_on_limit = \"ask\"\n\
             [claude]\nconversation = true\nconversation_round_trips = 1\nconversation_on_limit = \"cancel\"\n\
             [agy]\nconversation_round_trips = 200\n",
        )?;
        assert!(configured.conversation("codex"));
        assert_eq!(configured.conversation_round_trips("codex"), 25);
        assert_eq!(
            configured.conversation_on_limit("codex"),
            ConversationOnLimit::Ask
        );
        assert!(configured.conversation("claude"));
        assert_eq!(configured.conversation_round_trips("claude"), 1);
        assert_eq!(
            configured.conversation_on_limit("claude"),
            ConversationOnLimit::Cancel
        );
        assert!(!configured.conversation("agy"));
        assert_eq!(configured.conversation_round_trips("agy"), 200);
        Ok(())
    }

    #[test]
    fn conversation_settings_refuse_invalid_values() {
        let bad_on_limit = Settings::parse("[codex]\nconversation_on_limit = \"pause\"\n")
            .err()
            .expect("unknown conversation_on_limit must fail");
        let message = format!("{bad_on_limit:#}");
        assert!(message.contains("conversation_on_limit"), "{message}");
        assert!(
            message.contains("cancel") && message.contains("ask"),
            "{message}"
        );

        for invalid in [0, -1, 201] {
            let err = Settings::parse(&format!("[codex]\nconversation_round_trips = {invalid}\n"))
                .err()
                .expect("out-of-range conversation_round_trips must fail");
            let message = format!("{err:#}");
            assert!(message.contains("conversation_round_trips"), "{message}");
            assert!(
                message.contains("1") && message.contains("200"),
                "{message}"
            );
        }
    }
}

//! Called-agent roles (#98). Three roles, fixed in code, lowest first:
//!
//! - `intern` reads the workspace and writes its own report under `deliverables/`; no edits
//!   elsewhere, no shell.
//! - `junior` also edits files in its own disposable copy; no shell, so it
//!   runs no tests (the merge queue does).
//! - `senior` is a junior with a shell: it builds and tests inside its copy.
//!
//! No called role commits, pushes or lands: roomia commits the job's diff, the merge queue tests
//! and lands it, and the leader reviews a job that left what it declared (`[merge] review`). The
//! leader is not one of these roles and keeps the user's own CLI permissions.
//!
//! Each agent has one setting, its highest role (`role` in routing.toml, the ceiling). A call may
//! ask for a role above it: the leader's call waits while the user approves or denies it in the
//! app or with `roomia approvals` in their own terminal ([`crate::call_approval`]), and nothing
//! else answers. A denial refuses the
//! call, as does no answer, unless a standing `approvals.accounts` policy decides; roomia never
//! picks another role or agent in its place. In a folder that is not trusted,
//! routing.toml cannot raise an agent's ceiling above its built-in one, but the user can still
//! approve one call above it.
//!
//! `[roles] senior` in room.toml switches the senior role on or off for every agent. It is on
//! by default where roomia has a real sandbox tested end to end in CI (bubblewrap on Linux) and
//! off elsewhere; on Windows, roomwrap runs it once room.toml turns it on. Only the user changes
//! it (the leader never can, see `profile::leader`). Off, a call that asks for senior is refused
//! outright, with no approval asked.
//!
//! Issue #98 called the roles `viewer`, `contributor` and `operator`. Those spellings still
//! read as `intern`, `junior` and `senior`, including in setting keys. The old `default_role`,
//! `max_role` and `roles` routing keys still give the ceiling. Old `[roles.NAME]` budgets and
//! permissions remain obsolete. Before #98, juniors had a shell and seniors could commit.

use std::{borrow::Cow, collections::BTreeSet, fmt, fs, io, str::FromStr, time::Duration};

use anyhow::{Context, Error, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{adapter::Effort, call_policy::field, room::Room, trust};

mod audit;
#[cfg(test)]
pub(crate) use audit::remove_push_access;
pub(crate) use audit::{Audit, Protection, git_hooks};

pub(crate) const ROOM_DEFAULTS: &str = r#"# Workspace and call defaults

# [room]
# chairs = 2  # unset: 1 or 2 by this machine's RAM and CPU threads
# [workspace]
# path = "."  # relative to the folder holding .roomia, or an absolute path
# default_junior = "exclusive"  # lock for intern and junior jobs when worktrees are off
# default_senior = "shared"  # lock for senior jobs when worktrees are off
# worktrees = true  # each writing job gets its own Git checkout; false shares this one under locks
# [merge]
# approver = "any"  # user: only the user can approve a job that waits for review
# unanswered_review = "wait"  # nobody answers a review: wait, land (tagged not reviewed) or park
# unanswered_after = "30m"  # how long it waits before land or park; unset applies it at once
# auto_review = false  # true: a cheap model of another provider reads the diff of risky jobs first
# auto_review_agent = ""  # who reads; empty picks a light agent with quota left
# auto_review_model = ""  # its model; only with auto_review_agent
# on_conflict = "ask_leader"  # park, resume the job's session (same_agent), or call resolver_agent (resolver) once
# resolver_agent = ""  # required when on_conflict = "resolver"
# test_timeout = "10m"  # per command
# retry_failed_test = true  # one retry on nonzero exit, never on timeout
# max_retests = 2  # retest when the main branch moved, then park
# excerpt_lines = 40  # failing excerpt sent to the leader
# land_when_dirty = "if_disjoint"  # if_disjoint | never
# max_parallel_gates = 2  # gates running at once, including the integration checkout; at least 1
# gate_test_threads = 2  # unset by default; sets RUST_TEST_THREADS and CARGO_BUILD_JOBS for gate commands when not already set
# sandbox_tests = true  # unavailable sandbox means unverified
# format = "cargo fmt --all"  # or a list run in order; formats a job's own files before they are committed
# skip_docs_tests = false  # true: a change of only Markdown and docs/ pages lands without tests
# batch = false  # true: test up to four queued jobs in one run and land them as one merge commit
# [tests]
# command = ""  # root command; empty and no folders means accepted, unverified
# always = []  # folders always tested, e.g. ["."]
# env = {}  # extra environment for tests
# [tests.folders]  # folder (relative to the workspace) -> command
# "crates/roomia-core" = "cargo test -p roomia-core"
# [check]  # resume the agent when the [tests] commands fail in the merge queue
# enabled = false
# max_resumes = 2  # fix rounds: the agent's session resumed with the failure digest
# stop_without_progress = true  # stop when a fix round leaves the same failures
# token_budget = true  # fix rounds stop once they spend max(300k, first run / 2) tokens
# error_lines = 3  # lines kept per failure in the digest
# [calls]
# mode = "sync"  # unset: sync for the CLI, background for MCP calls
# runner = "inline"  # "detached": every call runs in a detached job; sync waits on it
# timeout = "10m"
# hard_timeout = "60m"
# sync_limit = "5m"
# report_after_minutes = 10  # estimated jobs at or above this leave a short vault report
# notes = "pointer"
# notes_path = "NOTES.md"  # automatic discovery when omitted
# reply_lines = 5
# session = "fresh"
# max_context = 120000
# on_max_context = "fresh_summary"
# [mcp]
# max_block = "5m"  # no separate budget when omitted
# progress_chars = 400
# [leader]
# require_model_reason = true  # require a reason to use a model not marked direct
# max_unread = 0  # finished unread jobs allowed before another call
# card_read_minutes = 30  # refuse a call to an agent whose card the leader last read longer ago; 0 turns it off
# [accounts]
# failover = false
# [lessons]
# max_lines = 100  # entries per agent before review, excluding the header
# [statusline]
# keep_prompts = 5
# keep_minutes = 15
# icons = "text"  # text | nerd
# [on_finish]
# channel = true  # false stops job completion notices to a Claude Code leader
# [sandbox]
# home = "hide-secrets"
# hide = []
# [protect]
# paths = [".env*", "**/.env*"]
# [roles]
# senior = true  # on by default on Linux; on Windows and macOS it runs inside roomwrap once you turn it on
#
# Called roles are fixed in code: intern reads and writes its own report, junior also edits
# its own copy of the workspace, senior also gets a shell to build and test. No called role
# commits, pushes or lands. Set each agent's highest role with role in routing.toml.
"#;

/// Whether called agents may get the senior role when room.toml does not say (#98): on where
/// roomia's sandbox is tested end to end in CI (bubblewrap on Linux), off elsewhere. Windows
/// and macOS stay off by default until roomwrap's end-to-end test runs in CI without being skipped.
pub const SENIOR_DEFAULT: bool = cfg!(target_os = "linux");
pub const SENIOR_SWITCH: &str = "roles.senior";

pub(crate) const CARGO_VERIFICATION_COMMANDS: [&str; 4] =
    ["cargo test", "cargo build", "cargo clippy", "cargo fmt"];

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Edit,
    Commit,
    Push,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EditScope {
    ReadOnly,
    Deliverables,
    Workspace,
}

/// A called agent's role, lowest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Viewer,
    Contributor,
    Operator,
}

impl Role {
    pub const ALL: [Self; 3] = [Self::Viewer, Self::Contributor, Self::Operator];

    pub fn name(self) -> &'static str {
        match self {
            Self::Viewer => "intern",
            Self::Contributor => "junior",
            Self::Operator => "senior",
        }
    }

    fn alias(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Contributor => "contributor",
            Self::Operator => "operator",
        }
    }

    /// What the role may do. The same for every room and agent.
    pub(crate) fn capabilities(self) -> Capabilities {
        let intern = self == Self::Viewer;
        Capabilities {
            rank: self as u32,
            can: [Action::Edit].into(),
            edit_scope: if intern {
                EditScope::Deliverables
            } else {
                EditScope::Workspace
            },
            shell: if self == Self::Operator {
                vec!["*".into()]
            } else {
                Vec::new()
            },
            dependencies: !intern,
            protected_paths: Vec::new(),
            network: true,
            delegate: false,
            room_writes: !intern,
            session_continue: !intern,
            chairs: false,
            max_time: Duration::from_secs(if intern { 900 } else { 3600 }),
            max_effort: if intern { Effort::Medium } else { Effort::Max },
            max_tokens: if intern { 120_000 } else { 300_000 },
            hard_max_tokens: Some(if intern { 360_000 } else { 3_000_000 }),
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl Serialize for Role {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl FromStr for Role {
    type Err = Error;

    fn from_str(name: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|role| role.name() == name || role.alias() == name)
            .with_context(|| {
                format!("unknown called role {name:?}; the roles are intern, junior and senior")
            })
    }
}

/// The current dotted name of a room setting, including keys in obsolete role tables.
pub fn current_setting(setting: &str) -> Cow<'_, str> {
    if let Some(path) = setting.strip_prefix("roles.") {
        let (name, suffix) = path.split_at(path.find('.').unwrap_or(path.len()));
        let canonical = current_name(name);
        if canonical != name {
            return Cow::Owned(format!("roles.{canonical}{suffix}"));
        }
    }
    Cow::Borrowed(setting)
}

pub(crate) fn replace_toml_name(value: &mut toml_edit::Value, name: &str) {
    if value.as_str() != Some(name) {
        let mut canonical = toml_edit::Value::from(name);
        *canonical.decor_mut() = value.decor().clone();
        *value = canonical;
    }
}

/// Normalize role values in a routing document before displaying or saving it.
pub fn canonicalize_routing(routing: &mut dyn toml_edit::TableLike) {
    fn rename(value: &mut toml_edit::Value) {
        if let Some(role) = value.as_str().and_then(|name| name.parse::<Role>().ok()) {
            replace_toml_name(value, role.name());
        }
    }
    for (_, item) in routing.iter_mut() {
        let Some(agent) = item.as_table_like_mut() else {
            continue;
        };
        for key in ["role", "default_role", "max_role"] {
            if let Some(value) = agent.get_mut(key).and_then(toml_edit::Item::as_value_mut) {
                rename(value);
            }
        }
        if let Some(roles) = agent
            .get_mut("roles")
            .and_then(toml_edit::Item::as_array_mut)
        {
            for role in roles.iter_mut() {
                rename(role);
            }
        }
    }
}

/// Removes the role keys of older files from one agent's routing table, so a `role` saved there is
/// the agent's highest role: `roles` would outrank it.
pub fn drop_legacy_role_keys(agent: &mut dyn toml_edit::TableLike) {
    for key in ["default_role", "max_role", "lock_role", "roles"] {
        agent.remove(key);
    }
}

/// The boolean switch can share a table with obsolete senior settings when both were present.
pub(crate) fn canonicalize_room(document: &mut toml_edit::DocumentMut) {
    let Some(roles) = document
        .get_mut("roles")
        .and_then(toml_edit::Item::as_table_like_mut)
    else {
        return;
    };
    for role in Role::ALL {
        let Some(old_key) = roles.key(role.alias()) else {
            continue;
        };
        let mut new_key = toml_edit::Key::new(role.name());
        *new_key.leaf_decor_mut() = old_key.leaf_decor().clone();
        *new_key.dotted_decor_mut() = old_key.dotted_decor().clone();
        let Some(mut old) = roles.remove(role.alias()) else {
            continue;
        };
        let Some(current) = roles.get_mut(role.name()) else {
            roles.entry_format(&new_key).or_insert(old);
            continue;
        };
        match (current.as_table_like_mut(), old.as_table_like_mut()) {
            (Some(table), Some(old)) => {
                for (key, value) in old.iter() {
                    if !table.contains_key(key) {
                        table.insert(key, value.clone());
                    }
                }
            }
            (Some(table), None) if role == Role::Operator => {
                table.insert("enabled", old);
            }
            (None, Some(table)) if role == Role::Operator => {
                table.insert("enabled", current.clone());
                *current = old;
            }
            _ => {}
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Capabilities {
    pub rank: u32,
    pub can: BTreeSet<Action>,
    pub edit_scope: EditScope,
    pub shell: Vec<String>,
    pub dependencies: bool,
    pub protected_paths: Vec<String>,
    pub network: bool,
    pub delegate: bool,
    pub room_writes: bool,
    pub session_continue: bool,
    pub chairs: bool,
    pub max_time: Duration,
    pub max_effort: Effort,
    pub max_tokens: u64,
    pub hard_max_tokens: Option<u64>,
}

impl Capabilities {
    pub fn scope(&self) -> EditScope {
        if self.can.contains(&Action::Edit) {
            self.edit_scope
        } else {
            EditScope::ReadOnly
        }
    }

    pub(crate) fn restrict_to_read_only(&mut self) {
        self.can.clear();
        self.edit_scope = EditScope::ReadOnly;
        self.room_writes = false;
        self.delegate = false;
    }

    pub fn unrestricted_shell(&self) -> bool {
        self.shell == ["*"]
    }

    fn token_cap(&self) -> u64 {
        self.hard_max_tokens.unwrap_or(self.max_tokens)
    }
}

/// An agent's role setting in routing.toml: its highest role.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Assignment {
    ceiling: Option<Role>,
    /// The key that set it, for the notice of a folder that is not trusted.
    key: &'static str,
}

impl Assignment {
    pub(crate) fn ceiling(&self, adapter: &str) -> Role {
        self.ceiling.unwrap_or_else(|| default_role(adapter))
    }

    /// Reads `role`, and the keys older files used instead. Before #98 `roles` locked an agent to
    /// a list, and `role = "auto"` let a call pick up to `max_role` (else `default_role`). The
    /// highest role each of those allowed without asking is the ceiling now. `lock_role` is read
    /// and dropped: a role above the ceiling is always the user's call, in the app or with
    /// `roomia approvals` in their own terminal.
    pub(crate) fn take(table: &mut toml::Table) -> Result<Self> {
        let role: Option<String> = field(table, "role")?;
        let default_role: Option<String> = field(table, "default_role")?;
        let max_role: Option<String> = field(table, "max_role")?;
        let _: Option<bool> = field(table, "lock_role")?;
        let listed: Option<Vec<String>> = field(table, "roles")?;
        let parse = |key: &'static str, name: &str| -> Result<Self> {
            Ok(Self {
                ceiling: Some(
                    name.parse::<Role>()
                        .with_context(|| format!("invalid {key}"))?,
                ),
                key,
            })
        };
        if let Some(listed) = listed {
            // Custom roles are gone; names other than the three (or their old names) are skipped.
            return Ok(Self {
                ceiling: Some(
                    listed
                        .iter()
                        .filter_map(|name| name.parse::<Role>().ok())
                        .max()
                        .unwrap_or(Role::Viewer),
                ),
                key: "roles",
            });
        }
        match role.as_deref() {
            Some("auto") => match (max_role, default_role) {
                (Some(name), _) => parse("max_role", &name),
                (None, Some(name)) => parse("default_role", &name),
                (None, None) => Ok(Self::default()),
            },
            Some(name) => parse("role", name),
            None => Ok(Self::default()),
        }
    }

    /// In a folder that is not trusted, a ceiling above the agent's built-in one is ignored.
    pub(crate) fn ignored(&self, agent: &str, adapter: &str, out: &mut Vec<String>) {
        if self
            .ceiling
            .is_some_and(|ceiling| ceiling > default_role(adapter))
        {
            out.push(format!("{agent}.{}", self.key));
        }
    }
}

/// The highest role an agent gets without asking when routing.toml does not set one. No agent
/// comes with senior by default; the owner raises it in routing.toml (`role` / `max_role`). Cursor
/// and Devin cannot turn their shell off in a headless call, so at junior every call to them asks
/// for approval until the ceiling is raised. A headless agy call can use tools under a senior
/// role, but only inside the sandbox, so it stays at intern unless routing.toml asks for more.
pub(crate) fn default_role(adapter: &str) -> Role {
    match adapter {
        "codex" | "claude" | "cursor" | "devin" | "opencode" | "copilot" => Role::Contributor,
        _ => Role::Viewer,
    }
}

/// Whether the adapter's CLI can run under the senior role at all. This is not the default.
pub(crate) fn senior_capable(adapter: &str) -> bool {
    matches!(adapter, "codex" | "claude" | "cursor" | "devin")
}

pub struct Policy {
    pub trusted: bool,
    /// Whether called agents may get the senior role at all (`[roles] senior`).
    pub senior: bool,
    capabilities: [Capabilities; 3],
    protected: Vec<String>,
    pub ignored: Vec<String>,
    /// Settings from before #98 that no longer do anything, such as `[roles.senior]` tables.
    pub obsolete: Vec<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Resolved {
    pub name: String,
    pub role: Role,
    pub trusted: bool,
    pub senior_enabled: bool,
    pub capabilities: Capabilities,
    pub protection: Protection,
}

/// The role a call gets, and whether the user must approve it first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grant {
    pub role: Role,
    /// The agent's highest role, when the call asks for more: the user approves the call in the
    /// app or with `roomia approvals` in their own terminal before it starts.
    pub above: Option<Role>,
}

/// Cache reads count as one over this many tokens against the role caps (a tenth).
pub(crate) const CACHED_TOKEN_DIVISOR: u64 = 10;

/// Tokens counted against the role caps: new input plus output, with cache reads at a tenth
/// ([`CACHED_TOKEN_DIVISOR`]), rounded up.
pub(crate) fn weighted_tokens(usage: crate::adapter::Usage) -> u64 {
    let fresh = usage.input_tokens.saturating_sub(usage.cached_tokens);
    fresh
        .saturating_add(usage.cached_tokens.div_ceil(CACHED_TOKEN_DIVISOR))
        .saturating_add(usage.output_tokens)
}

/// The call passed its role's hard token cap. Roomia stops the job there and saves its work
/// (C13): the job ends `stopped_at_limit`, not `failed`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardCapReached {
    pub role: String,
    pub tokens: u64,
    pub cap: u64,
}

impl fmt::Display for HardCapReached {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} role hard token cap exceeded: {} > {}",
            self.role, self.tokens, self.cap
        )
    }
}

impl std::error::Error for HardCapReached {}

impl Resolved {
    /// Claude asks before running cargo even with an open shell; a senior that edits the
    /// workspace builds and tests without asking.
    pub(crate) fn preapproves_cargo(&self) -> bool {
        self.role == Role::Operator
            && self.capabilities.scope() == EditScope::Workspace
            && self.capabilities.unrestricted_shell()
    }

    /// Whether the role sandbox mounts a room separate from the workspace writable. Isolated
    /// checkouts, roles without room writes and roles that do not edit the workspace see it
    /// read-only, so no agent may be handed the room as a writable root then.
    pub(crate) fn room_writable(&self) -> bool {
        self.capabilities.scope() == EditScope::Workspace
            && self.capabilities.room_writes
            && self.protection.isolated.is_none()
    }

    /// Errors with [`HardCapReached`] once the call's weighted tokens pass the role's hard cap:
    /// a stop at a limit (C13), not a scope violation.
    pub(crate) fn check_usage(
        &self,
        usage: crate::adapter::Usage,
    ) -> std::result::Result<(), HardCapReached> {
        let tokens = weighted_tokens(usage);
        let cap = self.capabilities.token_cap();
        if tokens > cap {
            return Err(HardCapReached {
                role: self.name.clone(),
                tokens,
                cap,
            });
        }
        Ok(())
    }

    pub(crate) fn usage_warning(&self, usage: crate::adapter::Usage) -> Option<String> {
        let tokens = weighted_tokens(usage);
        let threshold = self.capabilities.max_tokens;
        (tokens > threshold).then(|| {
            format!(
                "{} role token warning threshold exceeded: {tokens} > {threshold}",
                self.name
            )
        })
    }
}

#[derive(Serialize)]
pub struct AgentRoles {
    /// The highest role a call gets without asking.
    pub max_role: String,
    /// The role of a call that names none: the highest role, or junior while senior is
    /// turned off.
    pub default_role: String,
    /// Roles a call gets without asking, lowest first.
    pub allowed_roles: Vec<String>,
    /// Roles a call may ask for; each waits for the user's approval in the app or with
    /// `roomia approvals` in their own terminal.
    pub approval_roles: Vec<String>,
    /// Roles turned off in this room for every agent.
    pub disabled_roles: Vec<String>,
    pub can: BTreeSet<Action>,
}

impl Policy {
    pub fn load(room: &Room) -> Result<Self> {
        let trusted = trust::is_trusted(room)?;
        let root: toml::Table = match fs::read_to_string(room.path().join("room.toml")) {
            Ok(text) => toml::from_str(&text)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Default::default(),
            Err(error) => return Err(error.into()),
        };
        Self::from_table(root, trusted)
    }

    /// The role policy of a parsed room.toml (or a profile's room settings).
    pub(crate) fn from_table(mut root: toml::Table, trusted: bool) -> Result<Self> {
        let mut ignored = Vec::new();
        let mut senior = SENIOR_DEFAULT;
        let roles: toml::Table = field(&mut root, "roles")?.unwrap_or_default();
        let canonical = roles.get(Role::Operator.name());
        let alias = roles.get(Role::Operator.alias());
        let switch = canonical
            .filter(|value| !value.is_table())
            .or_else(|| alias.filter(|value| !value.is_table()))
            .or_else(|| canonical.and_then(|value| value.get("enabled")))
            .or_else(|| alias.and_then(|value| value.get("enabled")));
        if let Some(value) = switch {
            let on = value
                .as_bool()
                .context("roles.senior must be true or false")?;
            // A folder that is not trusted may turn senior off, never on.
            if trusted || !on {
                senior = on;
            } else if !senior {
                ignored.push(SENIOR_SWITCH.into());
            }
        }
        let obsolete = roles
            .iter()
            .filter_map(|(key, value)| {
                let name = current_name(key);
                if name == Role::Operator.name()
                    && value
                        .as_table()
                        .is_none_or(|table| table.len() == 1 && table.contains_key("enabled"))
                {
                    return None;
                }
                Some(format!("roles.{name}"))
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut protect = field(&mut root, "protect")?.unwrap_or_default();
        let mut protected = vec![".env*".into(), "**/.env*".into()];
        if let Some(paths) = field::<Vec<String>>(&mut protect, "paths")? {
            if trusted {
                protected = paths;
            } else {
                if protected.iter().any(|path| !paths.contains(path)) {
                    ignored.push("protect.paths (removals)".into());
                }
                protected.extend(paths);
            }
        }
        crate::call_policy::known_fields(&protect, "protect")?;
        if !trusted {
            if root.contains_key("limits") {
                ignored.push("limits".into());
            }
            let mut sandbox = field(&mut root, "sandbox")?.unwrap_or_default();
            if field::<String>(&mut sandbox, "home")?.is_some_and(|home| home != "hide-secrets") {
                ignored.push("sandbox.home".into());
            }
        }
        Ok(Self {
            trusted,
            senior,
            capabilities: Role::ALL.map(Role::capabilities),
            protected,
            ignored,
            obsolete,
        })
    }

    /// What a role may do, by name (old names included).
    pub fn capabilities(&self, name: &str) -> Result<&Capabilities> {
        Ok(self.of(name.parse()?))
    }

    pub fn of(&self, role: Role) -> &Capabilities {
        &self.capabilities[role as usize]
    }

    pub fn enabled(&self, role: Role) -> bool {
        role != Role::Operator || self.senior
    }

    fn ceiling(&self, adapter: &str, assignment: &Assignment) -> Role {
        let built_in = default_role(adapter);
        match assignment.ceiling {
            Some(ceiling) if self.trusted || ceiling <= built_in => ceiling,
            _ => built_in,
        }
    }

    fn default_for(&self, ceiling: Role) -> Role {
        if self.enabled(ceiling) {
            ceiling
        } else {
            Role::Contributor.min(ceiling)
        }
    }

    pub(crate) fn agent(&self, adapter: &str, assignment: &Assignment) -> Result<AgentRoles> {
        let ceiling = self.ceiling(adapter, assignment);
        let default = self.default_for(ceiling);
        let names = |keep: &dyn Fn(Role) -> bool| -> Vec<String> {
            Role::ALL
                .into_iter()
                .filter(|role| keep(*role))
                .map(|role| role.name().to_owned())
                .collect()
        };
        Ok(AgentRoles {
            max_role: ceiling.name().into(),
            default_role: default.name().into(),
            allowed_roles: names(&|role| {
                role <= ceiling
                    && self.enabled(role)
                    && crate::agent_limits::role_lock(adapter, role).is_none()
            }),
            approval_roles: names(&|role| {
                role > ceiling
                    && self.enabled(role)
                    && crate::agent_limits::role_lock(adapter, role).is_none()
            }),
            disabled_roles: names(&|role| !self.enabled(role)),
            can: self.of(default).can.clone(),
        })
    }

    /// Checks a role a call asks for by name: it exists and is not turned off. A role that is
    /// off is refused outright; no approval turns it on.
    pub(crate) fn requested(&self, agent: &str, name: &str) -> Result<Role> {
        let role: Role = name
            .parse()
            .map_err(|error| anyhow::anyhow!("{agent}: {error}"))?;
        ensure!(
            self.enabled(role),
            "Call to {agent} refused and not started: this role is disabled. Role {role} is \
             switched off for every called agent in this room, and only the user can switch it \
             on (Senior role, on the Room tab of the Roomia app's Settings). No approval was \
             asked. Do not repeat the call with role {role}."
        );
        Ok(role)
    }

    /// The role a call gets: the one it asks for, else the agent's default. A role above the
    /// agent's highest one comes back with `above` set: the call starts only once the user
    /// approved it in the app or with `roomia approvals` in their own terminal.
    pub(crate) fn grant(
        &self,
        agent: &str,
        adapter: &str,
        assignment: &Assignment,
        requested: Option<&str>,
    ) -> Result<Grant> {
        let ceiling = self.ceiling(adapter, assignment);
        let role = match requested {
            Some(name) => self.requested(agent, name)?,
            None => self.default_for(ceiling),
        };
        Ok(Grant {
            role,
            above: (role > ceiling).then_some(ceiling),
        })
    }

    /// The role a call runs with. `approved` says the user approved, in the app or with
    /// `roomia approvals` in their own terminal, a role above the agent's highest one for this
    /// call.
    pub(crate) fn resolve(
        &self,
        room: &Room,
        agent: &str,
        adapter: &str,
        assignment: &Assignment,
        requested: Option<&str>,
        approved: bool,
    ) -> Result<Resolved> {
        let grant = self.grant(agent, adapter, assignment, requested)?;
        if let Some(ceiling) = grant.above {
            ensure!(
                approved,
                "{agent}: role {} is above its highest role, {ceiling}, and the user did not \
                 approve it in the Roomia app or with `roomia approvals`; this call is refused",
                grant.role
            );
        }
        let mut capabilities = self.of(grant.role).clone();
        if agent != adapter {
            capabilities.delegate = false;
        }
        let protection = Protection::new(room, &self.protected, &capabilities)?;
        Ok(Resolved {
            name: grant.role.name().into(),
            role: grant.role,
            trusted: self.trusted,
            senior_enabled: self.enabled(Role::Operator),
            capabilities,
            protection,
        })
    }
}

/// The current name of a role in history and settings. Custom names are preserved.
pub fn current_name(name: &str) -> &str {
    name.parse::<Role>().map_or(name, |role| role.name())
}

pub(crate) fn deserialize_name<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.map(canonical_owned))
}

pub(crate) fn canonical_owned(name: String) -> String {
    match name.parse::<Role>() {
        Ok(role) if role.name() != name => role.name().into(),
        _ => name,
    }
}
/// Names a role may have in a job record: the three roles, and older or custom names from before
/// #98.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        && !matches!(name, "auto" | "leader")
}

#[cfg(test)]
mod weighted_tests {
    use super::*;
    use crate::adapter::Usage;

    #[test]
    fn cache_reads_count_a_tenth_and_fresh_input_counts_in_full() {
        let usage = Usage {
            input_tokens: 1_000_000,
            cached_tokens: 960_000,
            output_tokens: 4_000,
        };
        assert_eq!(weighted_tokens(usage), 40_000 + 96_000 + 4_000);
    }

    fn intern_cap() -> u64 {
        let policy = super::Policy::from_table(toml::Table::new(), true).unwrap();
        let intern = policy.of(super::Role::Viewer);
        intern.hard_max_tokens.unwrap_or(intern.max_tokens)
    }

    fn intern_with_120k_cap(room: &Room) -> Result<Resolved> {
        let policy = Policy::from_table(toml::Table::new(), true)?;
        let mut intern = policy.resolve(
            room,
            "local",
            "local",
            &Assignment::default(),
            Some("intern"),
            false,
        )?;
        intern.capabilities.hard_max_tokens = Some(120_000);
        Ok(intern)
    }

    #[test]
    fn a_long_cached_read_stays_under_the_intern_cap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let intern = intern_with_120k_cap(&room)?;
        let usage = Usage {
            input_tokens: 405_000,
            cached_tokens: 400_000,
            output_tokens: 3_000,
        };
        assert_eq!(weighted_tokens(usage), 48_000);
        intern.check_usage(usage)?;
        Ok(())
    }

    #[test]
    fn fresh_input_alone_trips_the_intern_cap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let intern = intern_with_120k_cap(&room)?;
        let usage = Usage {
            input_tokens: 130_000,
            ..Usage::default()
        };
        let error = intern.check_usage(usage).unwrap_err();
        assert_eq!(error.tokens, 130_000);
        assert_eq!(error.cap, 120_000);
        Ok(())
    }

    #[test]
    fn partial_tenths_round_up() {
        let usage = Usage {
            input_tokens: 25,
            cached_tokens: 21,
            output_tokens: 5,
        };
        assert_eq!(weighted_tokens(usage), 4 + 3 + 5);
    }

    #[test]
    fn output_tokens_count_in_full() {
        let usage = Usage {
            input_tokens: 400_000,
            cached_tokens: 380_000,
            output_tokens: 400_000,
        };
        assert_eq!(weighted_tokens(usage), 20_000 + 38_000 + 400_000);
        assert!(weighted_tokens(usage) > intern_cap());
    }

    #[test]
    fn cached_above_input_does_not_underflow() {
        let usage = Usage {
            input_tokens: 10,
            cached_tokens: 50,
            output_tokens: 1,
        };
        assert_eq!(weighted_tokens(usage), 6);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(trusted: bool, senior: bool) -> Policy {
        let mut policy = Policy::from_table(toml::Table::new(), trusted).unwrap();
        policy.senior = senior;
        policy
    }

    fn assignment(text: &str) -> Result<Assignment> {
        Assignment::take(&mut toml::from_str(text)?)
    }

    #[test]
    fn roles_are_fixed_and_no_role_commits_or_pushes() {
        let policy = policy(true, true);
        let intern = policy.of(Role::Viewer);
        assert_eq!(intern.scope(), EditScope::Deliverables);
        assert!(intern.shell.is_empty() && !intern.room_writes && !intern.session_continue);
        let junior = policy.of(Role::Contributor);
        assert_eq!(junior.scope(), EditScope::Workspace);
        assert!(junior.shell.is_empty() && !junior.unrestricted_shell());
        let senior = policy.of(Role::Operator);
        assert_eq!(senior.scope(), EditScope::Workspace);
        assert!(senior.unrestricted_shell());
        for role in Role::ALL {
            let can = &policy.of(role).can;
            assert!(!can.contains(&Action::Commit) && !can.contains(&Action::Push));
        }
    }

    #[test]
    fn old_role_names_and_keys_still_load() -> Result<()> {
        for (alias, name, expected) in [
            ("viewer", "intern", Role::Viewer),
            ("contributor", "junior", Role::Contributor),
            ("operator", "senior", Role::Operator),
        ] {
            let role: Role = alias.parse()?;
            assert_eq!(role, expected);
            assert_eq!(name.parse::<Role>()?, role);
            assert_eq!(role.to_string(), name);
            assert_eq!(serde_json::to_value(role)?, name);
        }
        assert!("reader".parse::<Role>().is_err());
        assert_eq!(
            assignment("role = 'junior'")?.ceiling,
            Some(Role::Contributor)
        );
        assert_eq!(
            assignment("role = 'auto'\ndefault_role = 'intern'\nmax_role = 'senior'")?.ceiling,
            Some(Role::Operator)
        );
        assert_eq!(
            assignment("role = 'auto'\ndefault_role = 'junior'")?.ceiling,
            Some(Role::Contributor)
        );
        assert_eq!(
            assignment("roles = ['intern', 'junior', 'reader']\nlock_role = true")?.ceiling,
            Some(Role::Contributor)
        );
        assert_eq!(
            assignment("roles = ['reader']")?.ceiling,
            Some(Role::Viewer)
        );
        assert!(assignment("role = 'reader'").is_err());
        let old = Policy::from_table(
            toml::from_str("[roles.senior]\ncan = ['edit', 'commit']\n[roles.reader]\n")?,
            true,
        )?;
        let mut obsolete = old.obsolete.clone();
        obsolete.sort();
        assert_eq!(obsolete, ["roles.reader", "roles.senior"]);
        assert!(!old.of(Role::Operator).can.contains(&Action::Commit));
        Ok(())
    }

    #[test]
    fn the_senior_switch_defaults_by_platform_and_an_untrusted_folder_only_turns_it_off()
    -> Result<()> {
        let table = |text: &str| toml::from_str::<toml::Table>(text);
        assert_eq!(Policy::from_table(table("")?, true)?.senior, SENIOR_DEFAULT);
        assert!(!Policy::from_table(table("[roles]\nsenior = false")?, false)?.senior);
        assert!(Policy::from_table(table("[roles]\nsenior = true")?, true)?.senior);
        let untrusted = Policy::from_table(table("[roles]\nsenior = true")?, false)?;
        assert_eq!(untrusted.senior, SENIOR_DEFAULT);
        assert_eq!(
            untrusted.ignored.contains(&"roles.senior".to_owned()),
            !SENIOR_DEFAULT
        );
        assert!(Policy::from_table(table("[roles]\nsenior = 'yes'")?, true).is_err());
        Ok(())
    }

    #[test]
    fn advertised_roles_exclude_locked_roles_even_under_a_higher_ceiling() -> Result<()> {
        let policy = policy(true, true);
        let senior = assignment("role = 'senior'")?;
        for agent in ["cursor", "devin"] {
            assert_eq!(policy.agent(agent, &senior)?.allowed_roles, ["senior"]);
        }
        assert_eq!(
            policy.agent("agy", &senior)?.allowed_roles,
            ["intern", "senior"]
        );
        assert_eq!(policy.agent("local", &senior)?.allowed_roles, ["intern"]);
        Ok(())
    }

    #[test]
    fn a_disabled_senior_is_refused_outright_and_calls_without_a_role_get_junior() -> Result<()> {
        let policy = policy(true, false);
        let none = Assignment::default();
        let error = policy
            .grant("codex", "codex", &none, Some("senior"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("this role is disabled"), "{error}");
        assert!(error.contains("No approval was asked"), "{error}");
        // An agent whose ceiling is below senior also gets no approval request.
        assert!(
            policy
                .grant("opencode", "opencode", &none, Some("senior"))
                .is_err()
        );
        assert_eq!(
            policy.grant("codex", "codex", &none, None)?,
            Grant {
                role: Role::Contributor,
                above: None
            }
        );
        let rules = policy.agent("codex", &none)?;
        assert_eq!(rules.max_role, "junior");
        assert_eq!(rules.default_role, "junior");
        assert_eq!(rules.allowed_roles, ["intern", "junior"]);
        assert!(rules.approval_roles.is_empty());
        assert_eq!(rules.disabled_roles, ["senior"]);
        Ok(())
    }

    #[test]
    fn a_role_above_the_ceiling_asks_for_approval_and_runs_only_once_approved() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let policy = policy(true, true);
        let none = Assignment::default();
        assert_eq!(
            policy.grant("opencode", "opencode", &none, Some("senior"))?,
            Grant {
                role: Role::Operator,
                above: Some(Role::Contributor)
            }
        );
        // An agent whose ceiling is senior (routing.toml raised it) gets it without asking.
        let raised = assignment("role = 'senior'")?;
        assert_eq!(
            policy.grant("codex", "codex", &raised, Some("senior"))?,
            Grant {
                role: Role::Operator,
                above: None
            }
        );
        let error = policy
            .resolve(&room, "opencode", "opencode", &none, Some("senior"), false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("did not approve"), "{error}");
        let resolved =
            policy.resolve(&room, "opencode", "opencode", &none, Some("senior"), true)?;
        assert_eq!(resolved.role, Role::Operator);
        assert_eq!(resolved.name, "senior");
        // Within the ceiling nothing is asked.
        let within = policy.resolve(&room, "opencode", "opencode", &none, Some("intern"), false)?;
        assert_eq!(within.role, Role::Viewer);
        assert_eq!(policy.agent("opencode", &none)?.approval_roles, ["senior"]);
        Ok(())
    }

    #[test]
    fn an_untrusted_folder_keeps_built_in_ceilings_but_the_user_may_still_approve() -> Result<()> {
        let policy = policy(false, true);
        let raised = assignment("role = 'senior'")?;
        assert_eq!(policy.agent("opencode", &raised)?.max_role, "junior");
        let mut ignored = Vec::new();
        raised.ignored("opencode", "opencode", &mut ignored);
        assert_eq!(ignored, ["opencode.role"]);
        let lowered = assignment("role = 'intern'")?;
        assert_eq!(policy.agent("codex", &lowered)?.max_role, "intern");
        // routing.toml cannot raise the ceiling here, so the call needs approval in the app or
        // via `roomia approvals` like any other call above it.
        assert_eq!(
            policy.grant("opencode", "opencode", &raised, Some("senior"))?,
            Grant {
                role: Role::Operator,
                above: Some(Role::Contributor)
            }
        );
        assert_eq!(
            policy.agent("opencode", &raised)?.approval_roles,
            ["senior"]
        );
        Ok(())
    }

    #[test]
    fn the_intern_warns_past_120k_and_stops_only_at_360k() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let policy = policy(true, true);
        let none = Assignment::default();
        let intern = policy.resolve(&room, "local", "local", &none, Some("intern"), false)?;
        let usage = |tokens: u64| crate::adapter::Usage {
            input_tokens: tokens,
            cached_tokens: 0,
            output_tokens: 0,
        };
        let warned = usage(120_001);
        assert!(intern.check_usage(warned).is_ok());
        let warning = intern.usage_warning(warned).unwrap();
        assert!(
            warning.contains("120001") && warning.contains("120000"),
            "{warning}"
        );
        let error = intern.check_usage(usage(360_001)).unwrap_err().to_string();
        assert!(
            error.contains("360001") && error.contains("360000"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn built_in_ceilings_follow_what_each_cli_can_enforce() {
        // No agent gets senior by default. Cursor and Devin cannot run without a shell, so every
        // call to them asks for approval until routing.toml raises the ceiling.
        for (adapter, ceiling) in [
            ("codex", Role::Contributor),
            ("claude", Role::Contributor),
            ("agy", Role::Viewer),
            ("cursor", Role::Contributor),
            ("devin", Role::Contributor),
            ("opencode", Role::Contributor),
            ("copilot", Role::Contributor),
            ("local", Role::Viewer),
        ] {
            assert_eq!(default_role(adapter), ceiling, "{adapter}");
        }
    }

    #[test]
    fn senior_capable_names_the_adapters_that_can_run_senior() {
        for adapter in ["codex", "claude", "cursor", "devin"] {
            assert!(senior_capable(adapter), "{adapter}");
        }
        for adapter in ["agy", "opencode", "copilot", "local", "other"] {
            assert!(!senior_capable(adapter), "{adapter}");
        }
    }
}

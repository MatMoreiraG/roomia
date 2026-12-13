//! Called-agent roles (#98). Three roles, fixed in code, lowest first:
//!
//! - `viewer` reads the workspace and writes its own report under `deliverables/`; no edits
//!   elsewhere, no shell.
//! - `contributor` is a viewer that also edits files in its own disposable copy; no shell, so it
//!   runs no tests (the check gate and the merge queue do).
//! - `operator` is a contributor with a shell: it builds and tests inside its copy.
//!
//! No called role commits, pushes or lands: roomia commits the job's diff, the merge queue tests
//! and lands it, and the leader reviews. The leader is not one of these roles and keeps the
//! user's own CLI permissions.
//!
//! Each agent has one setting, its highest role (`role` in routing.toml, the ceiling). A call may
//! ask for a role above it: the leader's call waits while the user approves or denies it in the
//! app ([`crate::call_approval`]), and nothing else answers. A denial or no answer refuses the
//! call; roomia never picks another role or agent in its place. In a folder that is not trusted,
//! routing.toml cannot raise an agent's ceiling above its built-in one, but the user can still
//! approve one call above it.
//!
//! `[roles] operator` in room.toml switches the operator role on or off for every agent. It is on
//! by default where roomia has a real sandbox (Linux) and off elsewhere. Only the user changes
//! it (the leader never can, see `profile::leader`). Off, a call that asks for operator is refused
//! outright, with no approval asked.
//!
//! Files from before #98 still load: `intern`, `junior` and `senior` read as viewer, contributor
//! and operator, the old `default_role`, `max_role` and `roles` keys give the ceiling, and old
//! `[roles.NAME]` tables are ignored. The names map by what each role was trusted with, never
//! upward: an intern only wrote reports (viewer), a junior edited the workspace (contributor; it
//! also had a shell, which contributors no longer get because the check gate runs the tests), and
//! a senior also committed (operator, without the commit: roomia commits the job's diff now).

use std::{collections::BTreeSet, fmt, fs, io, str::FromStr, time::Duration};

use anyhow::{Context, Error, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::{adapter::Effort, call_policy::field, room::Room, trust};

mod audit;
pub(crate) use audit::{Audit, Protection, git_hooks};

pub(crate) const ROOM_DEFAULTS: &str = r#"# Workspace and call defaults

# [room]
# chairs = 4
# [workspace]
# path = "."  # relative to the folder holding .roomia, or an absolute path
# default_junior = "exclusive"  # lock for viewer and contributor jobs when worktrees are off
# default_senior = "shared"  # lock for operator jobs when worktrees are off
# worktrees = true  # each writing job gets its own Git checkout; false shares this one under locks
# [merge]
# on_conflict = "ask_leader"  # ask_leader | same_agent | resolver
# resolver_agent = ""  # required when on_conflict = "resolver"
# test_timeout = "10m"  # per command
# retry_failed_test = true  # one retry on nonzero exit, never on timeout
# max_retests = 2  # retest when the main branch moved, then park
# excerpt_lines = 40  # failing excerpt sent to the leader
# land_when_dirty = "if_disjoint"  # if_disjoint | never
# sandbox_tests = true  # unavailable sandbox means unverified
# [tests]
# command = ""  # root command; empty and no folders means accepted, unverified
# always = []  # folders always tested, e.g. ["."]
# env = {}  # extra environment for tests
# [tests.folders]  # folder (relative to the workspace) -> command
# "crates/roomia-core" = "cargo test -p roomia-core"
# [check]  # run the [tests] commands in each job checkout before the job finishes
# enabled = false
# max_resumes = 2  # fix rounds: the agent's session resumed with the failure digest
# stop_without_progress = true  # stop when a fix round leaves the same failures
# token_budget = true  # fix rounds stop once they spend max(300k, first run / 2) tokens
# error_lines = 3  # lines kept per failure in the digest
# [calls]
# mode = "sync"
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
# require_model_reason = true  # require a reason to use a model other than the routing default
# max_unread = 0  # finished unread jobs allowed before another call
# [accounts]
# failover = false
# [lessons]
# max_lines = 100  # entries per agent before review, excluding the header
# [statusline]
# keep_prompts = 5
# keep_minutes = 15
# icons = "nerd"
# [on_finish]
# channel = true  # send job completion notices to a Claude Code leader
# [sandbox]
# home = "hide-secrets"
# hide = []
# [protect]
# paths = [".env*", "**/.env*"]
# [roles]
# operator = true  # on by default on Linux, where a real sandbox exists; off elsewhere
#
# Called roles are fixed in code: viewer reads and writes its own report, contributor also edits
# its own copy of the workspace, operator also gets a shell to build and test. No called role
# commits, pushes or lands. Set each agent's highest role with role in routing.toml.
"#;

/// Whether called agents may get the operator role when room.toml does not say (#98): on where
/// roomia has a real sandbox (bubblewrap on Linux), off elsewhere.
pub const OPERATOR_DEFAULT: bool = cfg!(target_os = "linux");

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
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Viewer,
    Contributor,
    Operator,
}

impl Role {
    pub const ALL: [Self; 3] = [Self::Viewer, Self::Contributor, Self::Operator];

    pub fn name(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Contributor => "contributor",
            Self::Operator => "operator",
        }
    }

    /// What the role may do. The same for every room and agent.
    pub(crate) fn capabilities(self) -> Capabilities {
        let viewer = self == Self::Viewer;
        Capabilities {
            rank: self as u32,
            can: [Action::Edit].into(),
            edit_scope: if viewer {
                EditScope::Deliverables
            } else {
                EditScope::Workspace
            },
            shell: if self == Self::Operator {
                vec!["*".into()]
            } else {
                Vec::new()
            },
            dependencies: !viewer,
            protected_paths: Vec::new(),
            network: true,
            delegate: false,
            room_writes: !viewer,
            session_continue: !viewer,
            chairs: false,
            max_time: Duration::from_secs(if viewer { 900 } else { 3600 }),
            max_effort: if viewer { Effort::Medium } else { Effort::Max },
            max_tokens: if viewer { 120_000 } else { 300_000 },
            hard_max_tokens: Some(if viewer { 360_000 } else { 3_000_000 }),
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for Role {
    type Err = Error;

    /// A role by name. The names before #98 still read: an intern is a viewer, a junior a
    /// contributor and a senior an operator.
    fn from_str(name: &str) -> Result<Self> {
        match name {
            "viewer" | "intern" => Ok(Self::Viewer),
            "contributor" | "junior" => Ok(Self::Contributor),
            "operator" | "senior" => Ok(Self::Operator),
            _ => bail!(
                "unknown called role {name:?}; the roles are viewer, contributor and operator"
            ),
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
    /// Reads `role`, and the keys older files used instead. Before #98 `roles` locked an agent to
    /// a list, and `role = "auto"` let a call pick up to `max_role` (else `default_role`). The
    /// highest role each of those allowed without asking is the ceiling now. `lock_role` is read
    /// and dropped: a role above the ceiling is always the user's call, in the app.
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

/// The highest role an agent gets without asking when routing.toml does not set one. Cursor and
/// Devin cannot turn their shell off in a headless call, so they need operator to run at all.
pub(crate) fn default_role(adapter: &str) -> Role {
    match adapter {
        "codex" | "claude" | "agy" | "cursor" | "devin" => Role::Operator,
        "opencode" | "copilot" => Role::Contributor,
        _ => Role::Viewer,
    }
}

pub struct Policy {
    pub trusted: bool,
    /// Whether called agents may get the operator role at all (`[roles] operator`).
    pub operator: bool,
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
    pub capabilities: Capabilities,
    pub protection: Protection,
}

/// The role a call gets, and whether the user must approve it first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grant {
    pub role: Role,
    /// The agent's highest role, when the call asks for more: the user approves the call in the
    /// app before it starts.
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
    /// Claude asks before running cargo even with an open shell; an operator that edits the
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
    /// The role of a call that names none: the highest role, or contributor while operator is
    /// turned off.
    pub default_role: String,
    /// Roles a call gets without asking, lowest first.
    pub allowed_roles: Vec<String>,
    /// Roles a call may ask for; each waits for the user's approval in the app.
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
        let mut obsolete = Vec::new();
        let mut operator = OPERATOR_DEFAULT;
        let roles: toml::Table = field(&mut root, "roles")?.unwrap_or_default();
        for (key, value) in roles {
            if key != "operator" {
                obsolete.push(format!("roles.{key}"));
                continue;
            }
            let on = value
                .as_bool()
                .context("roles.operator must be true or false")?;
            // A folder that is not trusted may turn operator off, never on.
            if trusted || !on {
                operator = on;
            } else if !operator {
                ignored.push("roles.operator".into());
            }
        }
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
            operator,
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
        role != Role::Operator || self.operator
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
            allowed_roles: names(&|role| role <= ceiling && self.enabled(role)),
            approval_roles: names(&|role| role > ceiling && self.enabled(role)),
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
             on (Operator role, on the Room tab of the Roomia app's Settings). No approval was \
             asked. Do not repeat the call with role {role}."
        );
        Ok(role)
    }

    /// The role a call gets: the one it asks for, else the agent's default. A role above the
    /// agent's highest one comes back with `above` set: the call starts only once the user
    /// approved it in the app.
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

    /// The role a call runs with. `approved` says the user approved, in the app, a role above
    /// the agent's highest one for this call.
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
                 approve it in the Roomia app; this call is refused",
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
            capabilities,
            protection,
        })
    }
}

/// The name a role has now. Job records keep the name a job ran with, so history read back (the
/// status line, duration estimates, cost totals) counts an old `senior` job as `operator`. Other
/// names stay.
pub fn current_name(name: &str) -> &str {
    name.parse::<Role>().map_or(name, |role| role.name())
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

    fn viewer_cap() -> u64 {
        let policy = super::Policy::from_table(toml::Table::new(), true).unwrap();
        let viewer = policy.of(super::Role::Viewer);
        viewer.hard_max_tokens.unwrap_or(viewer.max_tokens)
    }

    fn viewer_with_120k_cap(room: &Room) -> Result<Resolved> {
        let policy = Policy::from_table(toml::Table::new(), true)?;
        let mut viewer = policy.resolve(
            room,
            "local",
            "local",
            &Assignment::default(),
            Some("viewer"),
            false,
        )?;
        viewer.capabilities.hard_max_tokens = Some(120_000);
        Ok(viewer)
    }

    #[test]
    fn a_long_cached_read_stays_under_the_viewer_cap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let viewer = viewer_with_120k_cap(&room)?;
        let usage = Usage {
            input_tokens: 405_000,
            cached_tokens: 400_000,
            output_tokens: 3_000,
        };
        assert_eq!(weighted_tokens(usage), 48_000);
        viewer.check_usage(usage)?;
        Ok(())
    }

    #[test]
    fn fresh_input_alone_trips_the_viewer_cap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let viewer = viewer_with_120k_cap(&room)?;
        let usage = Usage {
            input_tokens: 130_000,
            ..Usage::default()
        };
        let error = viewer.check_usage(usage).unwrap_err();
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
        assert!(weighted_tokens(usage) > viewer_cap());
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

    fn policy(trusted: bool, operator: bool) -> Policy {
        let mut policy = Policy::from_table(toml::Table::new(), trusted).unwrap();
        policy.operator = operator;
        policy
    }

    fn assignment(text: &str) -> Result<Assignment> {
        Assignment::take(&mut toml::from_str(text)?)
    }

    #[test]
    fn roles_are_fixed_and_no_role_commits_or_pushes() {
        let policy = policy(true, true);
        let viewer = policy.of(Role::Viewer);
        assert_eq!(viewer.scope(), EditScope::Deliverables);
        assert!(viewer.shell.is_empty() && !viewer.room_writes && !viewer.session_continue);
        let contributor = policy.of(Role::Contributor);
        assert_eq!(contributor.scope(), EditScope::Workspace);
        assert!(contributor.shell.is_empty() && !contributor.unrestricted_shell());
        let operator = policy.of(Role::Operator);
        assert_eq!(operator.scope(), EditScope::Workspace);
        assert!(operator.unrestricted_shell());
        for role in Role::ALL {
            let can = &policy.of(role).can;
            assert!(!can.contains(&Action::Commit) && !can.contains(&Action::Push));
        }
    }

    #[test]
    fn old_role_names_and_keys_still_load() -> Result<()> {
        assert_eq!("intern".parse::<Role>()?, Role::Viewer);
        assert_eq!("junior".parse::<Role>()?, Role::Contributor);
        assert_eq!("senior".parse::<Role>()?, Role::Operator);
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
    fn the_operator_switch_defaults_by_platform_and_an_untrusted_folder_only_turns_it_off()
    -> Result<()> {
        let table = |text: &str| toml::from_str::<toml::Table>(text);
        assert_eq!(
            Policy::from_table(table("")?, true)?.operator,
            OPERATOR_DEFAULT
        );
        assert!(!Policy::from_table(table("[roles]\noperator = false")?, false)?.operator);
        assert!(Policy::from_table(table("[roles]\noperator = true")?, true)?.operator);
        let untrusted = Policy::from_table(table("[roles]\noperator = true")?, false)?;
        assert_eq!(untrusted.operator, OPERATOR_DEFAULT);
        assert_eq!(
            untrusted.ignored.contains(&"roles.operator".to_owned()),
            !OPERATOR_DEFAULT
        );
        assert!(Policy::from_table(table("[roles]\noperator = 'yes'")?, true).is_err());
        Ok(())
    }

    #[test]
    fn a_disabled_operator_is_refused_outright_and_calls_without_a_role_get_contributor()
    -> Result<()> {
        let policy = policy(true, false);
        let none = Assignment::default();
        let error = policy
            .grant("codex", "codex", &none, Some("operator"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("this role is disabled"), "{error}");
        assert!(error.contains("No approval was asked"), "{error}");
        // The old name of the same role is refused the same way, and so is an agent whose
        // ceiling is below operator: nothing is filed for the app.
        assert!(
            policy
                .grant("codex", "codex", &none, Some("senior"))
                .is_err()
        );
        assert!(
            policy
                .grant("opencode", "opencode", &none, Some("operator"))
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
        assert_eq!(rules.max_role, "operator");
        assert_eq!(rules.default_role, "contributor");
        assert_eq!(rules.allowed_roles, ["viewer", "contributor"]);
        assert!(rules.approval_roles.is_empty());
        assert_eq!(rules.disabled_roles, ["operator"]);
        Ok(())
    }

    #[test]
    fn a_role_above_the_ceiling_asks_for_approval_and_runs_only_once_approved() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let policy = policy(true, true);
        let none = Assignment::default();
        assert_eq!(
            policy.grant("opencode", "opencode", &none, Some("operator"))?,
            Grant {
                role: Role::Operator,
                above: Some(Role::Contributor)
            }
        );
        // An agent whose ceiling is operator gets it without asking.
        assert_eq!(
            policy.grant("codex", "codex", &none, Some("operator"))?,
            Grant {
                role: Role::Operator,
                above: None
            }
        );
        let error = policy
            .resolve(
                &room,
                "opencode",
                "opencode",
                &none,
                Some("operator"),
                false,
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("did not approve"), "{error}");
        let resolved =
            policy.resolve(&room, "opencode", "opencode", &none, Some("operator"), true)?;
        assert_eq!(resolved.role, Role::Operator);
        assert_eq!(resolved.name, "operator");
        // Within the ceiling nothing is asked.
        let within = policy.resolve(&room, "opencode", "opencode", &none, Some("viewer"), false)?;
        assert_eq!(within.role, Role::Viewer);
        assert_eq!(
            policy.agent("opencode", &none)?.approval_roles,
            ["operator"]
        );
        Ok(())
    }

    #[test]
    fn an_untrusted_folder_keeps_built_in_ceilings_but_the_user_may_still_approve() -> Result<()> {
        let policy = policy(false, true);
        let raised = assignment("role = 'operator'")?;
        assert_eq!(policy.agent("opencode", &raised)?.max_role, "contributor");
        let mut ignored = Vec::new();
        raised.ignored("opencode", "opencode", &mut ignored);
        assert_eq!(ignored, ["opencode.role"]);
        let lowered = assignment("role = 'viewer'")?;
        assert_eq!(policy.agent("codex", &lowered)?.max_role, "viewer");
        // routing.toml cannot raise the ceiling here, so the call goes to the app like any other
        // call above it.
        assert_eq!(
            policy.grant("opencode", "opencode", &raised, Some("operator"))?,
            Grant {
                role: Role::Operator,
                above: Some(Role::Contributor)
            }
        );
        assert_eq!(
            policy.agent("opencode", &raised)?.approval_roles,
            ["operator"]
        );
        Ok(())
    }

    #[test]
    fn the_viewer_warns_past_120k_and_stops_only_at_360k() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let policy = policy(true, true);
        let none = Assignment::default();
        let viewer = policy.resolve(&room, "local", "local", &none, Some("viewer"), false)?;
        let usage = |tokens: u64| crate::adapter::Usage {
            input_tokens: tokens,
            cached_tokens: 0,
            output_tokens: 0,
        };
        let warned = usage(120_001);
        assert!(viewer.check_usage(warned).is_ok());
        let warning = viewer.usage_warning(warned).unwrap();
        assert!(
            warning.contains("120001") && warning.contains("120000"),
            "{warning}"
        );
        let error = viewer.check_usage(usage(360_001)).unwrap_err().to_string();
        assert!(
            error.contains("360001") && error.contains("360000"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn built_in_ceilings_follow_what_each_cli_can_enforce() {
        // Cursor and Devin cannot run without a shell, so their built-in ceiling is operator.
        for (adapter, ceiling) in [
            ("codex", Role::Operator),
            ("claude", Role::Operator),
            ("agy", Role::Operator),
            ("cursor", Role::Operator),
            ("devin", Role::Operator),
            ("opencode", Role::Contributor),
            ("copilot", Role::Contributor),
            ("local", Role::Viewer),
        ] {
            assert_eq!(default_role(adapter), ceiling, "{adapter}");
        }
    }
}

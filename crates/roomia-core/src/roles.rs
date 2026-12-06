use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    adapter::Effort,
    call_policy::{field, known_fields, parse_duration},
    room::Room,
    state, trust,
};

mod audit;
pub(crate) use audit::{Audit, Protection, git_hooks};

pub(crate) const ROOM_DEFAULTS: &str = r#"# Workspace and call defaults

# [room]
# chairs = 4
# [workspace]
# path = "."  # relative to the folder holding .roomia, or an absolute path
# default_junior = "exclusive"
# default_senior = "shared"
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
# token_budget = true  # fix rounds stop at median job tokens times the overrun factor
# error_lines = 3  # lines kept per failure in the digest
# [calls]
# mode = "sync"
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
#
# leader is implicit and cannot be assigned to a called agent.
# Set enabled = false to remove a preset. New roles start with intern permissions.
# [roles.senior]
# enabled = true
# rank = 2
# can = ["edit", "commit"]
# edit_scope = "workspace"
# shell = ["*"]
# dependencies = true
# protected_paths = []
# network = true
# delegate = false
# room_writes = true
# session_continue = true
# chairs = false
# max_time = "60m"
# max_effort = "max"
# max_tokens = 300000  # warning threshold shown when a job fails, in new input + output + a tenth of cache reads
# hard_max_tokens = 3000000
# [roles.junior]
# enabled = true
# rank = 1
# can = ["edit"]
# edit_scope = "workspace"
# shell = ["*"]
# dependencies = true
# protected_paths = []
# network = true
# delegate = false
# room_writes = true
# session_continue = true
# chairs = false
# max_time = "60m"
# max_effort = "max"
# max_tokens = 300000
# [roles.intern]
# enabled = true
# rank = 0
# can = ["edit"]
# edit_scope = "deliverables"
# shell = ["git --no-pager show --no-ext-diff --no-textconv", "git --no-pager diff --no-ext-diff --no-textconv", "git --no-pager log --no-ext-diff --no-textconv", "git --no-pager status"]
# dependencies = false
# protected_paths = []
# network = true
# delegate = false
# room_writes = false
# session_continue = false
# chairs = false
# max_time = "15m"
# max_effort = "medium"
# max_tokens = 120000
"#;

/// The intern's Git policy uses literal commands. Each adapter must enforce the allowlist
/// or disable its shell tool.
const READ_ONLY_GIT: [&str; 4] = [
    "git --no-pager show --no-ext-diff --no-textconv",
    "git --no-pager diff --no-ext-diff --no-textconv",
    "git --no-pager log --no-ext-diff --no-textconv",
    "git --no-pager status",
];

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
    fn preset(rank: u32) -> Self {
        Self {
            rank,
            can: if rank == 2 {
                [Action::Edit, Action::Commit].into()
            } else {
                [Action::Edit].into()
            },
            edit_scope: if rank == 0 {
                EditScope::Deliverables
            } else {
                EditScope::Workspace
            },
            shell: if rank == 0 {
                READ_ONLY_GIT.iter().map(|item| item.to_string()).collect()
            } else {
                vec!["*".into()]
            },
            dependencies: rank != 0,
            protected_paths: vec![],
            network: true,
            delegate: false,
            room_writes: rank != 0,
            session_continue: rank != 0,
            chairs: false,
            max_time: Duration::from_secs(if rank == 0 { 900 } else { 3600 }),
            max_effort: if rank == 0 {
                Effort::Medium
            } else {
                Effort::Max
            },
            max_tokens: if rank == 0 { 120_000 } else { 300_000 },
            hard_max_tokens: (rank >= 1).then_some(3_000_000),
        }
    }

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

    pub(crate) fn unrestricted_shell(&self) -> bool {
        self.shell == ["*"]
    }

    fn token_cap(&self) -> u64 {
        self.hard_max_tokens.unwrap_or(self.max_tokens)
    }

    fn within(&self, ceiling: &Self) -> bool {
        self.rank <= ceiling.rank
            && self.can.is_subset(&ceiling.can)
            && self.edit_scope <= ceiling.edit_scope
            && (ceiling.shell.iter().any(|item| item == "*")
                || self.shell.iter().all(|item| ceiling.shell.contains(item)))
            && self.dependencies <= ceiling.dependencies
            && self.network <= ceiling.network
            && self.delegate <= ceiling.delegate
            && self.room_writes <= ceiling.room_writes
            && self.session_continue <= ceiling.session_continue
            && self.chairs <= ceiling.chairs
            && ceiling
                .protected_paths
                .iter()
                .all(|item| self.protected_paths.contains(item))
            && self.max_time <= ceiling.max_time
            && self.max_effort <= ceiling.max_effort
            && self.token_cap() <= ceiling.token_cap()
    }

    fn apply(
        &mut self,
        mut table: toml::Table,
        name: &str,
        trusted: bool,
        ignored: &mut Vec<String>,
    ) -> Result<bool> {
        let enabled = field(&mut table, "enabled")?.unwrap_or(true);
        macro_rules! apply {
            ($key:ident, $narrower:expr) => {
                if let Some(value) = field(&mut table, stringify!($key))? {
                    if trusted || ($narrower)(&value, &self.$key) {
                        self.$key = value;
                    } else {
                        ignored.push(format!("roles.{name}.{}", stringify!($key)));
                    }
                }
            };
        }
        let less = |new: &bool, old: &bool| new <= old;
        apply!(rank, |new, old| new == old);
        apply!(can, |new: &BTreeSet<Action>, old| new.is_subset(old));
        apply!(edit_scope, |new, old| new <= old);
        apply!(shell, |new: &Vec<String>, old: &Vec<String>| old
            .iter()
            .any(|item| item == "*")
            || new.iter().all(|item| old.contains(item)));
        apply!(dependencies, less);
        apply!(protected_paths, |new: &Vec<String>, old: &Vec<String>| old
            .iter()
            .all(|item| new.contains(item)));
        apply!(network, less);
        apply!(delegate, less);
        apply!(room_writes, less);
        apply!(session_continue, less);
        apply!(chairs, less);
        if let Some(cap) = field::<u64>(&mut table, "hard_max_tokens")? {
            if trusted || cap <= self.token_cap() {
                self.hard_max_tokens = Some(cap);
            } else {
                ignored.push(format!("roles.{name}.hard_max_tokens"));
            }
        }
        apply!(max_tokens, |new, old| new <= old);
        apply!(max_effort, |new, old| new <= old);
        if let Some(limit) = field::<String>(&mut table, "max_time")? {
            let limit = parse_duration(&limit)?;
            if trusted || limit <= self.max_time {
                self.max_time = limit;
            } else {
                ignored.push(format!("roles.{name}.max_time"));
            }
        }
        known_fields(&table, &format!("roles.{name}"))?;
        Ok(enabled)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Assignment {
    role: Option<String>,
    default_role: Option<String>,
    max_role: Option<String>,
    lock_role: bool,
    roles: Option<Vec<String>>,
}

impl Assignment {
    pub(crate) fn take(table: &mut toml::Table) -> Result<Self> {
        Ok(Self {
            role: field(table, "role")?,
            default_role: field(table, "default_role")?,
            max_role: field(table, "max_role")?,
            lock_role: field(table, "lock_role")?.unwrap_or_default(),
            roles: field(table, "roles")?,
        })
    }

    pub(crate) fn ignored(&self, agent: &str, adapter: &str, out: &mut Vec<String>) {
        for (key, set) in [
            (
                "role",
                self.role
                    .as_deref()
                    .is_some_and(|role| role != default_role(adapter)),
            ),
            (
                "default_role",
                self.default_role
                    .as_deref()
                    .is_some_and(|role| role != default_role(adapter)),
            ),
            (
                "max_role",
                self.max_role
                    .as_deref()
                    .is_some_and(|role| role != default_role(adapter)),
            ),
        ] {
            if set {
                out.push(format!("{agent}.{key}"));
            }
        }
    }
}

pub(crate) fn default_role(agent: &str) -> &'static str {
    match agent {
        "codex" | "claude" | "agy" => "senior",
        "opencode" | "copilot" | "cursor" | "devin" => "junior",
        _ => "intern",
    }
}

pub struct Policy {
    pub trusted: bool,
    roles: BTreeMap<String, Capabilities>,
    protected: Vec<String>,
    pub ignored: Vec<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Resolved {
    pub name: String,
    pub trusted: bool,
    pub capabilities: Capabilities,
    pub protection: Protection,
}

/// Tokens counted against the role caps: new input plus output, with cache reads at a tenth.
/// Cache reads are about 97% of what agents report and cost little, so counting them in full
/// stopped good jobs that had done little new work.
pub(crate) fn weighted_tokens(usage: crate::adapter::Usage) -> u64 {
    let fresh = usage.input_tokens.saturating_sub(usage.cached_tokens);
    fresh
        .saturating_add(usage.cached_tokens / 10)
        .saturating_add(usage.output_tokens)
}

impl Resolved {
    pub(crate) fn preapproves_cargo(&self) -> bool {
        self.name == "senior"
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

    pub(crate) fn check_usage(&self, usage: crate::adapter::Usage) -> Result<()> {
        let tokens = weighted_tokens(usage);
        let cap = self.capabilities.token_cap();
        ensure!(
            tokens <= cap,
            "{} role hard token cap exceeded: {tokens} > {cap}",
            self.name,
        );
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
    pub role: String,
    pub default_role: String,
    pub max_role: String,
    pub locked: bool,
    pub allowed_roles: Vec<String>,
    pub approval_roles: Vec<String>,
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
        let mut roles: BTreeMap<_, _> = ["intern", "junior", "senior"]
            .into_iter()
            .enumerate()
            .map(|(rank, name)| (name.to_owned(), Capabilities::preset(rank as u32)))
            .collect();
        let overrides: toml::Table = field(&mut root, "roles")?.unwrap_or_default();
        for (name, table) in overrides {
            ensure!(valid_name(&name), "invalid called role {name:?}");
            if !trusted && !roles.contains_key(&name) {
                ignored.push(format!("roles.{name}"));
                continue;
            }
            let rule = roles
                .entry(name.clone())
                .or_insert_with(|| Capabilities::preset(0));
            if !rule.apply(table.try_into()?, &name, trusted, &mut ignored)? {
                roles.remove(&name);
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
        known_fields(&protect, "protect")?;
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
            roles,
            protected,
            ignored,
        })
    }

    pub fn capabilities(&self, name: &str) -> Result<&Capabilities> {
        self.roles.get(name).with_context(|| {
            format!(
                "unknown or disabled called role {name:?}; enabled roles: {}",
                self.roles.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        })
    }

    pub(crate) fn agent(&self, agent: &str, assignment: &Assignment) -> Result<AgentRoles> {
        let fallback = default_role(agent);
        let locked = assignment.lock_role || assignment.roles.is_some();
        let requested_default = if assignment.role.as_deref() == Some("auto") {
            assignment.default_role.as_deref()
        } else {
            assignment.role.as_deref()
        };
        let configured = if self.trusted {
            assignment.role.as_deref().unwrap_or(fallback)
        } else if locked {
            requested_default
                .filter(|name| {
                    self.roles
                        .get(*name)
                        .zip(self.roles.get(fallback))
                        .is_some_and(|(requested, fallback)| requested.within(fallback))
                })
                .unwrap_or(fallback)
        } else {
            fallback
        };
        let automatic = configured == "auto";
        let default = if automatic {
            assignment.default_role.as_deref().unwrap_or(fallback)
        } else {
            configured
        };
        let max = if automatic && !locked {
            assignment.max_role.as_deref().unwrap_or(default)
        } else {
            default
        };
        let default_capabilities = self.capabilities(default)?;
        let max_capabilities = self.capabilities(max)?;
        ensure!(
            default_capabilities.within(max_capabilities),
            "{agent}.max_role is below its default role"
        );
        let mut allowed = if let Some(roles) = &assignment.roles {
            if self.trusted {
                for role in roles {
                    self.capabilities(role)?;
                }
            }
            roles
                .iter()
                .filter(|role| {
                    self.roles.get(*role).is_some_and(|capabilities| {
                        self.trusted || capabilities.within(default_capabilities)
                    })
                })
                .cloned()
                .collect()
        } else if locked {
            vec![default.into()]
        } else {
            self.roles
                .iter()
                .filter(|(name, capabilities)| {
                    **name == max || **name == default || capabilities.within(max_capabilities)
                })
                .map(|(name, _)| name.clone())
                .collect()
        };
        allowed.sort_by_key(|name| self.roles[name].rank);
        allowed.dedup();
        let (role, default, max, default_capabilities) = if assignment.roles.is_some()
            && !allowed.iter().any(|role| role == default)
            && let Some(best) = allowed.last()
        {
            let caps = self.capabilities(best)?;
            let role = if automatic { configured } else { best.as_str() };
            (role, best.as_str(), best.as_str(), caps)
        } else {
            (configured, default, max, default_capabilities)
        };
        let approval_roles = if self.trusted && !locked {
            self.roles
                .keys()
                .filter(|name| !allowed.contains(name))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        Ok(AgentRoles {
            role: role.into(),
            default_role: default.into(),
            max_role: max.into(),
            locked,
            allowed_roles: allowed,
            approval_roles,
            can: default_capabilities.can.clone(),
        })
    }

    pub(crate) fn call_rules(
        &self,
        agent: &str,
        adapter: &str,
        assignment: &Assignment,
        requested: Option<&str>,
    ) -> Result<AgentRoles> {
        let rules = self.agent(adapter, assignment)?;
        if let Some(name) = requested {
            let allowed = || {
                if rules.allowed_roles.is_empty() {
                    "none".into()
                } else {
                    rules.allowed_roles.join(", ")
                }
            };
            ensure!(
                self.roles.contains_key(name),
                "{agent}: unknown or disabled called role {name:?} (allowed: {})",
                allowed()
            );
            ensure!(
                !rules.locked || rules.allowed_roles.iter().any(|role| role == name),
                "{agent} role is locked; {name:?} is disallowed (allowed: {})",
                allowed()
            );
        }
        Ok(rules)
    }

    pub(crate) fn resolve(
        &self,
        room: &Room,
        agent: &str,
        adapter: &str,
        assignment: &Assignment,
        requested: Option<&str>,
        ask: impl FnOnce(&str) -> Result<Option<bool>>,
    ) -> Result<Resolved> {
        let rules = self.call_rules(agent, adapter, assignment, requested)?;
        let name = requested.unwrap_or(&rules.default_role);
        if !rules.allowed_roles.iter().any(|role| role == name) {
            ensure!(
                !rules.locked,
                "{agent} role is locked (allowed: {})",
                rules.allowed_roles.join(", ")
            );
            self.capabilities(name)?;
            ensure!(
                self.trusted,
                "{agent}: role {name:?} exceeds the untrusted default (allowed: {}). {}",
                rules.allowed_roles.join(", "),
                trust::notice(room)
            );
            self.approve_elevation(room, agent, name, &rules, ask)?;
        }
        let mut capabilities = self.capabilities(name)?.clone();
        if agent != adapter {
            capabilities.delegate = false;
        }
        let protection = Protection::new(room, &self.protected, &capabilities)?;
        Ok(Resolved {
            name: name.into(),
            trusted: self.trusted,
            capabilities,
            protection,
        })
    }

    fn approve_elevation(
        &self,
        room: &Room,
        agent: &str,
        role: &str,
        rules: &AgentRoles,
        ask: impl FnOnce(&str) -> Result<Option<bool>>,
    ) -> Result<()> {
        let workspace = room.workspace().canonicalize()?;
        let id = state::digest(&serde_json::to_vec(&(
            &workspace,
            room.path(),
            agent,
            role,
        ))?);
        let path = approval_path(&id)?;
        state::external(path.parent().expect("approval directory"), room)?;
        let decision = Decision {
            room: room.path().into(),
            workspace,
            agent: agent.into(),
            role: role.into(),
            answer: None,
        };
        let record = |answer| {
            state::edit_json(&path, |current: &mut Option<Decision>| {
                let current = current.get_or_insert_with(|| decision.clone());
                current.answer = current.answer.or(answer);
                Ok(current.answer)
            })
        };
        let mut answer =
            state::read_json::<Option<Decision>>(&path)?.and_then(|decision| decision.answer);
        if answer.is_none() {
            let lock = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path.with_extension("lock"))?;
            lock.lock()?;
            let _guard = state::UnlockOnDrop(lock);
            answer = record(None)?;
            if answer.is_none() {
                let caps = self.capabilities(role)?;
                let actions = serde_json::to_string(&caps.can)?;
                let question = format!(
                    "Allow {agent} to use the {role} role in {} above its configured ceiling? Git and edit actions: {actions}. The answer is saved for this agent and role.",
                    decision.workspace.display()
                );
                if let Some(response) = ask(&question)? {
                    answer = record(Some(response))?;
                }
            }
        }
        match answer {
            Some(true) => Ok(()),
            Some(false) => {
                let allowed = if rules.allowed_roles.is_empty() {
                    "none".into()
                } else {
                    rules.allowed_roles.join(", ")
                };
                let approval = if rules.approval_roles.iter().any(|name| name == role) {
                    format!(
                        " Approval for {role} is given in the call's approval prompt or with `roomia approve-role {id}`;"
                    )
                } else {
                    String::new()
                };
                bail!(
                    "role approval declined for {agent} ({role}): allowed roles {allowed}; max role {}. Use one of those.{approval} this call is refused (no one can approve it from a session).",
                    rules.max_role
                )
            }
            None => bail!("needs approval: run roomia approve-role {id}"),
        }
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        && !matches!(name, "auto" | "leader")
}

#[derive(Clone, Deserialize, Serialize)]
struct Decision {
    room: PathBuf,
    workspace: PathBuf,
    agent: String,
    role: String,
    answer: Option<bool>,
}

fn approval_path(id: &str) -> Result<PathBuf> {
    ensure!(
        id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid role approval ID"
    );
    Ok(state::directory("approved")?.join(format!("role-{id}.json")))
}

pub fn approve(room_path: Option<&Path>, id: &str) -> Result<Value> {
    let path = approval_path(id)?;
    let decision =
        state::read_json::<Option<Decision>>(&path)?.context("unknown role approval ID")?;
    let room = Room::open(room_path.unwrap_or(&decision.room))?;
    ensure!(
        room.path() == decision.room && room.workspace().canonicalize()? == decision.workspace,
        "role approval belongs to a different room or workspace"
    );
    state::external(path.parent().expect("approval directory"), &room)?;
    ensure!(trust::is_trusted(&room)?, "{}", trust::notice(&room));
    state::edit_json(&path, |current: &mut Option<Decision>| {
        let decision = current.as_mut().context("unknown role approval ID")?;
        ensure!(
            decision.answer != Some(false),
            "role approval was already declined by the user"
        );
        decision.answer = Some(true);
        Ok(json!({"agent": decision.agent, "role": decision.role, "approved": true}))
    })
}

#[cfg(test)]
mod weighted_tests {
    use super::weighted_tokens;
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

    #[test]
    fn cached_above_input_does_not_underflow() {
        let usage = Usage {
            input_tokens: 10,
            cached_tokens: 50,
            output_tokens: 1,
        };
        assert_eq!(weighted_tokens(usage), 6);
    }

    #[test]
    fn roles_lock_without_explicit_role_defaults_within_allowed_roles() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = crate::room::Room::init(dir.path())?;
        let assignment = super::Assignment {
            roles: Some(vec!["intern".into()]),
            ..Default::default()
        };
        for trusted in [true, false] {
            let mut policy = super::Policy::load(&room)?;
            policy.trusted = trusted;
            let rules = policy.agent("codex", &assignment)?;
            assert_eq!(rules.default_role, "intern");
            assert_eq!(rules.max_role, "intern");
            assert_eq!(rules.allowed_roles, vec!["intern"]);
            assert!(rules.locked);
            let resolved =
                policy.resolve(&room, "codex", "codex", &assignment, None, |_| Ok(None))?;
            assert_eq!(resolved.name, "intern");
        }
        Ok(())
    }

    #[test]
    fn declined_role_approval_lists_allowed_roles_max_role_and_refusal() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = crate::room::Room::init(dir.path())?;
        let mut policy = super::Policy::load(&room)?;
        policy.trusted = true;
        let error = policy
            .resolve(
                &room,
                "opencode",
                "opencode",
                &super::Assignment::default(),
                Some("senior"),
                |_| Ok(Some(false)),
            )
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(
                "role approval declined for opencode (senior): allowed roles intern, junior; max role junior."
            ),
            "{error}"
        );
        assert!(error.contains("roomia approve-role"), "{error}");
        assert!(error.contains("this call is refused"), "{error}");
        Ok(())
    }
}

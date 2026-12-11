//! Room instances: how an agent name resolves to an adapter, a config directory and the account
//! behind it, which agents are installed, and which quota and leader a room reads.
use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, ensure};
use chrono::{DateTime, Utc};

use crate::{
    accounts::{self, Account},
    adapter::{Adapter, Config},
    adapters::{Agy, Claude, Codex, Copilot, Cursor, Devin, Local, OpenCode, cursor, devin},
    names::Names,
    quota::{self, Budgets, Quota},
    room::Room,
    route::{Settings, resolve_config_dir},
    view::Mode,
};

/// A built-in agent program, named by the adapter it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    Codex,
    Claude,
    Agy,
    /// Free models through OpenCode (configure the model in OpenCode or pass --model).
    Opencode,
    /// GitHub Copilot CLI.
    Copilot,
    /// Cursor CLI (`agent`), headless calls only.
    Cursor,
    /// Devin CLI (`devin`), headless calls only.
    Devin,
    Local,
}

impl Agent {
    /// Every built-in agent, in the order the CLI and MCP output lists them.
    pub const ALL: [Self; 8] = [
        Self::Codex,
        Self::Claude,
        Self::Agy,
        Self::Opencode,
        Self::Copilot,
        Self::Cursor,
        Self::Devin,
        Self::Local,
    ];

    /// Turns an agent name such as "codex" into its variant.
    pub fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "codex" => Self::Codex,
            "claude" => Self::Claude,
            "agy" => Self::Agy,
            "opencode" => Self::Opencode,
            "copilot" => Self::Copilot,
            "cursor" => Self::Cursor,
            "devin" => Self::Devin,
            "local" => Self::Local,
            _ => return Err(anyhow!("invalid variant: {name}")),
        })
    }

    /// The stable name used in routing, jobs and cost records.
    pub fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::Opencode => "opencode",
            Self::Copilot => "copilot",
            Self::Cursor => "cursor",
            Self::Devin => "devin",
            Self::Local => "local",
        }
    }

    /// Builds the adapter this agent runs with the given configuration.
    pub fn adapter(self, config: Config) -> Box<dyn Adapter> {
        match self {
            Self::Codex => Box::new(Codex(config)),
            Self::Claude => Box::new(Claude(config)),
            Self::Agy => Box::new(Agy(config)),
            Self::Opencode => Box::new(OpenCode(config)),
            Self::Copilot => Box::new(Copilot(config)),
            Self::Cursor => Box::new(Cursor(config)),
            Self::Devin => Box::new(Devin(config)),
            Self::Local => Box::new(Local(config)),
        }
    }
}

/// Whether `name` resolves to an executable file, as a path under `room` or through PATH.
pub fn executable(room: &Path, name: &OsStr) -> bool {
    let is_executable = |path: &Path| {
        fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    if name.as_encoded_bytes().contains(&b'/') {
        return is_executable(&room.join(name));
    }
    env::var_os("PATH").is_some_and(|path| {
        env::split_paths(&path).any(|dir| is_executable(&room.join(dir).join(name)))
    })
}

/// One agent as a room may call it: adapter, optional config directory and the account behind it.
pub struct Instance {
    pub(crate) name: String,
    pub(crate) adapter: Agent,
    pub(crate) dir: Option<PathBuf>,
    pub(crate) login: Option<String>,
    pub(crate) account: String,
}

impl Instance {
    /// The instance name the room uses to call it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The built-in agent program this instance runs.
    pub fn adapter(&self) -> Agent {
        self.adapter
    }

    /// The configuration directory the instance uses, when it has its own.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// The registered account name this instance signs in as, when it is linked.
    pub fn login(&self) -> Option<&str> {
        self.login.as_deref()
    }

    fn primary(adapter: Agent) -> Self {
        let name = adapter.name();
        let login = quota::primary_dir(name).and_then(|dir| registered_name(name, &dir));
        Self {
            name: name.into(),
            adapter,
            dir: None,
            account: login.as_deref().unwrap_or(name).to_owned(),
            login,
        }
    }

    /// Resolves an agent name for the given room and routing settings.
    pub fn resolve(room: &Room, settings: &Settings, name: &str) -> Result<Self> {
        Self::resolve_at(room.path(), settings, name)
    }

    /// Like [`Self::resolve`], but reads relative account paths from `path`.
    pub fn resolve_at(path: &Path, settings: &Settings, name: &str) -> Result<Self> {
        let names = Names::load();
        let name = id(settings, &names, name);
        if settings.adapter(name) == Some(name) {
            return Ok(Self::primary(Agent::parse(name)?));
        }
        let registered = accounts::find(name)?;
        let adapter = if let Some(adapter) = settings.adapter(name) {
            Agent::parse(adapter)?
        } else if let Some(account) = registered.as_ref().filter(|account| !account.scoped) {
            Agent::parse(&account.service)?
        } else {
            let service = registered
                .as_ref()
                .map(|account| account.service.as_str())
                .or_else(|| {
                    ["claude", "codex"]
                        .into_iter()
                        .find(|service| name.starts_with(service))
                });
            if let Some(service) = service {
                if registered.is_some() {
                    anyhow::bail!(
                        "agent {name} is not linked to this room. Run `roomia account link {name}` in a terminal."
                    );
                }
                anyhow::bail!(
                    "unknown agent {name}. Run `roomia account add {service}` in a terminal."
                );
            }
            anyhow::bail!("unknown agent {name}");
        };
        let dir = if settings.adapter(name).is_some() {
            settings.config_dir(name).map(PathBuf::from)
        } else {
            registered
                .as_ref()
                .map(|account| resolve_config_dir(path, &account.dir))
                .transpose()?
        };
        if let Some(account) = &registered {
            ensure!(
                account.service == adapter.name()
                    && dir.as_ref() == Some(&resolve_config_dir(path, &account.dir)?),
                "routing.toml [{name}] does not match the registered account"
            );
        }
        let login = if let Some(account) = registered {
            Some(account.name)
        } else {
            let selected = quota::account_dir(adapter.name(), dir.as_deref());
            selected
                .as_deref()
                .and_then(|dir| registered_name(adapter.name(), dir))
        };
        let account = login
            .as_deref()
            .unwrap_or_else(|| {
                if let Some(dir) = dir.as_deref() {
                    settings
                        .agents()
                        .find(|alias| {
                            settings.adapter(alias) == Some(adapter.name())
                                && settings.config_dir(alias) == Some(dir)
                        })
                        .unwrap_or(name)
                } else {
                    adapter.name()
                }
            })
            .to_owned();
        Ok(Self {
            name: name.into(),
            adapter,
            dir,
            login,
            account,
        })
    }

    /// Fills a call configuration with this instance's name, directory and account.
    pub fn configure(&self, config: &mut Config) {
        config.instance = (self.name != self.adapter.name()).then(|| self.name.clone());
        config.config_dir.clone_from(&self.dir);
        config.account = (config.instance.is_some() || self.login.is_some())
            .then(|| self.account_name().to_owned());
    }

    /// Whether the agent's commands are found from the room workspace and it is logged in.
    pub fn installed(&self, room: &Room) -> bool {
        self.installed_in(&room.workspace())
    }

    /// Whether every command the agent runs is found from `workspace` (see [`Self::commands`])
    /// and, for Cursor and Devin, the CLI is logged in.
    pub fn installed_in(&self, workspace: &Path) -> bool {
        self.installed_in_mode(workspace, Mode::Refresh)
    }

    /// Like [`Self::installed_in`], with the mode deciding whether a login is checked.
    pub fn installed_in_mode(&self, workspace: &Path, mode: Mode) -> bool {
        if !self.commands_found(workspace) {
            return false;
        }
        match (mode, self.adapter) {
            (Mode::Refresh, _) => !self.logged_out(workspace),
            (Mode::ReadOnly, Agent::Cursor) => {
                cursor::logged_in_cached(&Config::default().home).unwrap_or(true)
            }
            (Mode::ReadOnly, Agent::Devin) => {
                devin::logged_in_cached(&Config::default().home).unwrap_or(true)
            }
            (Mode::ReadOnly, _) => true,
        }
    }

    /// Whether every command the agent runs is found from `workspace`.
    pub fn commands_found(&self, workspace: &Path) -> bool {
        self.commands()
            .iter()
            .all(|command| executable(workspace, command.as_ref()))
    }

    /// Cursor and Devin only: the CLI is installed but its status command does not say it is
    /// logged in. Only the exit status is read, never the login itself.
    pub fn logged_out(&self, workspace: &Path) -> bool {
        // Unit tests never run the real CLI the user's PATH may hold.
        if !matches!(self.adapter, Agent::Cursor | Agent::Devin)
            || !self.commands_found(workspace)
            || cfg!(test)
        {
            return false;
        }
        match self.adapter {
            Agent::Cursor => !cursor::logged_in(&Config::default().home),
            Agent::Devin => !devin::logged_in(&Config::default().home),
            _ => false,
        }
    }

    /// Like [`Self::logged_out`], but runs the status command every time and never writes the
    /// status cache or any other file, for checks that must leave the machine untouched.
    pub fn logged_out_readonly(&self, workspace: &Path) -> bool {
        if !matches!(self.adapter, Agent::Cursor | Agent::Devin)
            || !self.commands_found(workspace)
            || cfg!(test)
        {
            return false;
        }
        match self.adapter {
            Agent::Cursor => !cursor::probe(),
            Agent::Devin => !devin::probe(),
            _ => false,
        }
    }

    /// The commands the agent needs on PATH.
    pub fn commands(&self) -> Vec<std::ffi::OsString> {
        match self.adapter {
            Agent::Local => vec![
                "opencode".into(),
                Config::default().local_ctl.into_os_string(),
            ],
            Agent::Cursor => vec![cursor::CLI.into()],
            Agent::Devin => vec![devin::CLI.into()],
            adapter => vec![adapter.name().into()],
        }
    }

    /// The account name jobs and costs record for this instance.
    pub fn account_name(&self) -> &str {
        &self.account
    }

    /// Reads the current quota for this instance's account.
    pub fn quota(&self, path: &Path, settings: &Settings, budgets: &Budgets) -> Quota {
        self.quota_in(path, settings, budgets, Mode::Refresh)
    }

    /// Reads quota, either cached or refreshed according to `mode`.
    pub fn quota_in(
        &self,
        path: &Path,
        settings: &Settings,
        budgets: &Budgets,
        mode: Mode,
    ) -> Quota {
        self.quota_at(path, settings, budgets, mode, Utc::now())
    }

    pub(crate) fn quota_at(
        &self,
        path: &Path,
        settings: &Settings,
        budgets: &Budgets,
        mode: Mode,
        now: DateTime<Utc>,
    ) -> Quota {
        let mut config = Config::default();
        self.configure(&mut config);
        let mut quota = match self.adapter {
            Agent::Codex => quota::read_codex_account(&config.home, self.dir.as_deref(), now),
            Agent::Claude => {
                quota::read_claude_account(&config.home, path, self.dir.as_deref(), now)
            }
            Agent::Agy => quota::read_agy(&config.home, path, now),
            Agent::Copilot => match mode {
                Mode::ReadOnly => {
                    quota::copilot::read_cached(settings.copilot(), &config.home, now)
                }
                Mode::Refresh => quota::copilot::read(settings.copilot(), &config.home, now),
            },
            Agent::Cursor => quota::read_cursor(&config.home, now),
            Agent::Devin => quota::read_devin(&config.home, now),
            Agent::Local => crate::adapters::local::quota(),
            Agent::Opencode => match mode {
                Mode::ReadOnly => quota::read_opencode_cached(&config, now),
                Mode::Refresh => quota::read_opencode(&config, now),
            },
        };
        quota.agent = self.account_name().to_owned();
        quota.with_limits(settings.account_limits(
            path,
            self.adapter.name(),
            self.account_name(),
            self.dir.as_deref(),
            budgets,
        ))
    }

    fn free_allowance(&self, now: DateTime<Utc>) -> quota::FreeAllowance {
        let mut config = Config::default();
        self.configure(&mut config);
        quota::free_allowance(&config, now)
    }

    /// The adapter and directory that identify this instance's quota.
    pub fn quota_key(&self) -> (&'static str, Option<PathBuf>) {
        let adapter = self.adapter.name();
        (adapter, quota::account_dir(adapter, self.dir.as_deref()))
    }

    fn registered(path: &Path, account: Account) -> Result<Self> {
        Ok(Self {
            adapter: Agent::parse(&account.service)?,
            dir: Some(resolve_config_dir(path, &account.dir)?),
            login: Some(account.name.clone()),
            account: account.name.clone(),
            name: account.name,
        })
    }
}

/// The registered account a config directory signs in to: its own directory, an alias or the
/// conventional `~/.SERVICE-NAME`.
pub fn registered_name(adapter: &str, dir: &Path) -> Option<String> {
    accounts::owner(adapter, dir).map(|account| account.name)
}

/// The id behind an agent or account `name` the user typed: a room instance by that name wins,
/// else the account the user named so (`roomia account rename`), else `name` itself.
pub fn id<'a>(settings: &Settings, names: &'a Names, name: &'a str) -> &'a str {
    if settings.adapter(name).is_some() {
        name
    } else {
        names.id(name)
    }
}

/// Set by `roomia lead`: the account the leader session runs on.
pub const LEADER_VAR: &str = "ROOMIA_LEADER";

/// Resolve a leader for quota and posture without requiring a routable room instance.
pub fn leader(
    path: &Path,
    settings: &Settings,
    rules: &crate::posture::Rules,
    client_adapter: Option<&str>,
) -> Result<Option<Instance>> {
    let explicit = std::env::var(LEADER_VAR)
        .ok()
        .filter(|name| !name.is_empty());
    if let Some(name) = explicit.as_deref() {
        let names = Names::load();
        let id = id(settings, &names, name);
        if let Some(dir) = std::env::var_os("ROOMIA_LEADER_DIR").filter(|dir| !dir.is_empty()) {
            let adapter = Agent::parse(id)
                .context("ROOMIA_LEADER_DIR needs a built-in adapter in ROOMIA_LEADER")?;
            ensure!(
                matches!(adapter, Agent::Claude | Agent::Codex | Agent::Opencode),
                "ROOMIA_LEADER_DIR is unavailable for {id}"
            );
            let dir = PathBuf::from(dir);
            ensure!(
                dir.is_absolute() && dir.is_dir(),
                "ROOMIA_LEADER_DIR must be an existing absolute directory"
            );
            return session_instance(path, settings, adapter, quota::account_dir(id, Some(&dir)))
                .map(Some);
        }
        return named_leader(path, settings, name, id).map(Some);
    }
    if let Some(instance) = configured_leader(path, settings, rules)? {
        return Ok(Some(instance));
    }
    client_adapter
        .map(|name| {
            let adapter = Agent::parse(name)?;
            session_instance(path, settings, adapter, quota::session_dir(name))
        })
        .transpose()
}

/// Resolve the leader configured in the room, without session or MCP client overrides.
pub fn configured_leader(
    path: &Path,
    settings: &Settings,
    rules: &crate::posture::Rules,
) -> Result<Option<Instance>> {
    let Some(name) = rules.leader.as_deref() else {
        return Ok(None);
    };
    let names = Names::load();
    named_leader(path, settings, name, id(settings, &names, name)).map(Some)
}

fn named_leader(path: &Path, settings: &Settings, name: &str, id: &str) -> Result<Instance> {
    Ok(if let Ok(adapter) = Agent::parse(id) {
        Instance::primary(adapter)
    } else if settings.adapter(id).is_some() {
        Instance::resolve_at(path, settings, id)?
    } else if let Some(account) = accounts::find(id)? {
        Instance::registered(path, account)?
    } else {
        anyhow::bail!("unknown leader account {name:?}");
    })
}

fn session_instance(
    path: &Path,
    settings: &Settings,
    adapter: Agent,
    dir: Option<PathBuf>,
) -> Result<Instance> {
    let service = adapter.name();
    let Some(dir) = dir.filter(|dir| Some(dir) != quota::primary_dir(service).as_ref()) else {
        return Ok(Instance::primary(adapter));
    };
    if let Some(account) = accounts::owner(service, &dir) {
        return Instance::registered(path, account);
    }
    if let Some(name) = settings.agents().find(|name| {
        settings.adapter(name) == Some(service) && settings.config_dir(name) == Some(&dir)
    }) {
        return Instance::resolve_at(path, settings, name);
    }
    let name = format!("{service} ({})", dir.display());
    Ok(Instance {
        adapter,
        dir: Some(dir),
        name: name.clone(),
        account: name,
        login: None,
    })
}

/// The account the session that started roomia (the leader's MCP client or status line) runs on,
/// as the account name and the directory that keys its quota. `ROOMIA_LEADER` decides when it
/// names an account of `adapter`; otherwise the session's config dir is matched against the
/// primary, each account's directory, its aliases and `~/.SERVICE-NAME`. Credentials are never
/// read. An unknown directory gives no name and the directory itself.
pub fn session_account(adapter: &str) -> (Option<String>, Option<PathBuf>) {
    if let Ok(name) = std::env::var(LEADER_VAR) {
        let name = Names::load().id(&name).to_owned();
        if name == adapter {
            return (Some(name), quota::primary_dir(adapter));
        }
        if let Ok(Some(account)) = accounts::find(&name)
            && account.service == adapter
        {
            return (Some(name), quota::account_dir(adapter, Some(&account.dir)));
        }
    }
    let Some(dir) = quota::session_dir(adapter) else {
        return (None, None);
    };
    if Some(&dir) == quota::primary_dir(adapter).as_ref() {
        return (Some(adapter.to_owned()), Some(dir));
    }
    match accounts::owner(adapter, &dir) {
        Some(account) => (
            Some(account.name),
            quota::account_dir(adapter, Some(&account.dir)),
        ),
        None => (None, Some(dir)),
    }
}

/// Place of the instance's account in the user's preference for its service (primary first).
pub fn preference_rank(instance: &Instance) -> usize {
    accounts::preference(instance.adapter.name())
        .iter()
        .position(|name| name == instance.account_name())
        .unwrap_or(usize::MAX)
}

/// The agent names a room can call, built-in agents first in their fixed order.
// Keep the established order for built-in agents in CLI and MCP output.
pub fn names(settings: &Settings) -> impl Iterator<Item = &str> {
    Agent::ALL
        .into_iter()
        .filter_map(|agent| settings.adapter(agent.name()))
        .chain(
            settings
                .agents()
                .filter(|name| settings.adapter(name) != Some(name)),
        )
}

/// Every configured agent resolved as an instance for `room`.
pub fn all(room: &Room, settings: &Settings) -> Result<Vec<Instance>> {
    names(settings)
        .map(|name| Instance::resolve(room, settings, name))
        .collect()
}

/// An instance or account a read-only view left out because it could not be resolved, for
/// example because its config folder is gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    /// The instance or account id.
    pub name: String,
    pub error: String,
}

fn skip(skipped: &mut Vec<Skipped>, name: &str, error: &anyhow::Error) {
    if !skipped.iter().any(|entry| entry.name == name) {
        skipped.push(Skipped {
            name: name.to_owned(),
            error: format!("{error:#}"),
        });
    }
}

/// Like [`all`], but an instance that cannot be resolved is left out and added to `skipped`
/// instead of failing the whole list.
pub fn all_or_skip(room: &Room, settings: &Settings, skipped: &mut Vec<Skipped>) -> Vec<Instance> {
    names(settings)
        .filter_map(|name| match Instance::resolve(room, settings, name) {
            Ok(instance) => Some(instance),
            Err(error) => {
                skip(skipped, name, &error);
                None
            }
        })
        .collect()
}

/// Like [`quota_instances`] without a name, but an instance or registered account that cannot
/// be resolved is left out and added to `skipped` instead of failing the whole list.
pub fn quota_instances_or_skip(
    path: &Path,
    settings: &Settings,
    skipped: &mut Vec<Skipped>,
) -> Vec<Instance> {
    let mut instances = Vec::new();
    for name in names(settings) {
        match Instance::resolve_at(path, settings, name) {
            Ok(instance) => instances.push(instance),
            Err(error) => skip(skipped, name, &error),
        }
    }
    for account in accounts::all() {
        let name = account.name.clone();
        if instances.iter().any(|instance| instance.name == name)
            || skipped.iter().any(|entry| entry.name == name)
        {
            continue;
        }
        match Instance::registered(path, account) {
            Ok(instance) => instances.push(instance),
            Err(error) => skip(skipped, &name, &error),
        }
    }
    instances
}

/// One account's quota together with the agents that share it.
pub struct AccountQuota {
    pub adapter: Agent,
    pub quota: Quota,
    pub agents: Vec<String>,
    /// OpenCode only: what the free plan allows now. Filled by the room view; `None` elsewhere.
    pub free_allowance: Option<quota::FreeAllowance>,
}

/// The instances whose quota to show, optionally narrowed to one name.
pub fn quota_instances(
    path: &Path,
    settings: &Settings,
    name: Option<&str>,
) -> Result<Vec<Instance>> {
    let mut instances = names(settings)
        .map(|name| Instance::resolve_at(path, settings, name))
        .collect::<Result<Vec<_>>>()?;
    let names = Names::load();
    if let Some(name) = name.map(|name| id(settings, &names, name)) {
        let key = if let Some(selected) = instances.iter().find(|instance| instance.name == name) {
            selected.quota_key()
        } else {
            let account = accounts::find(name)?.with_context(|| format!("unknown agent {name}"))?;
            let selected = Instance::registered(path, account)?;
            let key = selected.quota_key();
            instances.push(selected);
            key
        };
        instances.retain(|instance| instance.quota_key() == key);
    } else {
        for account in accounts::all() {
            if !instances
                .iter()
                .any(|instance| instance.name == account.name)
            {
                instances.push(Instance::registered(path, account)?);
            }
        }
    }
    Ok(instances)
}

/// Reads quota for each instance's account, grouped by account.
pub fn quotas(
    path: &Path,
    settings: &Settings,
    instances: &[Instance],
) -> Result<Vec<AccountQuota>> {
    let budgets = Budgets::load(Some(path));
    Ok(group_quotas(instances, |instance| {
        instance.quota(path, settings, &budgets)
    }))
}

pub(crate) fn quotas_at(
    path: &Path,
    settings: &Settings,
    instances: &[Instance],
    mode: Mode,
    now: DateTime<Utc>,
) -> Vec<AccountQuota> {
    let budgets = Budgets::load(Some(path));
    let mut groups = group_quotas(instances, |instance| {
        instance.quota_at(path, settings, &budgets, mode, now)
    });
    for group in &mut groups {
        if group.adapter == Agent::Opencode
            && let Some(instance) = instances
                .iter()
                .find(|instance| group.agents.first() == Some(&instance.name))
        {
            group.free_allowance = Some(instance.free_allowance(now));
        }
    }
    groups
}

fn group_quotas(
    instances: &[Instance],
    read_quota: impl Fn(&Instance) -> Quota,
) -> Vec<AccountQuota> {
    let mut groups = Vec::<AccountQuota>::new();
    let mut indexes = BTreeMap::new();
    for instance in instances {
        let key = instance.quota_key();
        let index = *indexes.entry(key).or_insert_with(|| {
            groups.push(AccountQuota {
                adapter: instance.adapter(),
                quota: read_quota(instance),
                agents: Vec::new(),
                free_allowance: None,
            });
            groups.len() - 1
        });
        groups[index].agents.push(instance.name.clone());
    }
    groups
}

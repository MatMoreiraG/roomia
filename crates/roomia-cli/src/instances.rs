use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use chrono::Utc;
use roomia_core::{
    adapter::{Config, SecretEnv},
    adapters::{cursor, devin},
    names::Names,
    quota::{self, Budgets, Quota},
    room::Room,
    route::{Settings, resolve_config_dir},
};

use crate::{
    Agent,
    account::{self, Account},
    executable,
};

pub struct Instance {
    pub name: String,
    pub adapter: Agent,
    pub dir: Option<PathBuf>,
    login: Option<String>,
    account: String,
}

impl Instance {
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

    pub fn resolve(room: &Room, settings: &Settings, name: &str) -> Result<Self> {
        Self::resolve_at(room.path(), settings, name)
    }

    pub fn resolve_at(path: &Path, settings: &Settings, name: &str) -> Result<Self> {
        let names = Names::load();
        let name = id(settings, &names, name);
        if settings.adapter(name) == Some(name) {
            return Ok(Self::primary(Agent::parse(name)?));
        }
        let registered = account::find(name)?;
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

    pub fn configure(&self, config: &mut Config) {
        config.instance = (self.name != self.adapter.name()).then(|| self.name.clone());
        config.config_dir.clone_from(&self.dir);
        config.account = (config.instance.is_some() || self.login.is_some())
            .then(|| self.account_name().to_owned());
    }

    pub fn bind_login(&self, config: &mut Config) -> Result<()> {
        if let Some(name) = self.login.as_ref().filter(|_| self.dir.is_some()) {
            let mut account =
                account::find(name)?.with_context(|| format!("account {name} no longer exists"))?;
            ensure!(
                account.service == self.adapter.name()
                    && account.dir.canonicalize().as_ref().ok() == self.dir.as_ref(),
                "account {name} changed; retry the call"
            );
            account.dir = self
                .dir
                .clone()
                .context("registered account has no config_dir")?;
            config.env = SecretEnv(account::env(&account)?);
        }
        if self.dir.is_some() {
            config.env_remove = account::AUTH_VARS
                .iter()
                .map(|name| (*name).to_owned())
                .collect();
        }
        for account in account::all() {
            if let Some(dir) = &self.dir
                && let Ok(other) = account.dir.canonicalize()
            {
                ensure!(
                    (dir == &other && self.adapter.name() == account.service)
                        || (!dir.starts_with(&other) && !other.starts_with(dir)),
                    "config_dir overlaps registered account {}",
                    account.name
                );
            }
            // Aliases and `~/.SERVICE-NAME` hold logins too.
            config.hidden_account_dirs.extend(account.session_dirs());
        }
        Ok(())
    }

    pub fn login(&self, yes: bool) -> Result<()> {
        if let Some(login) = &self.login {
            return account::login(login);
        }
        account::login_manual(
            &Account {
                name: self.name.clone(),
                service: self.adapter.name().into(),
                dir: self
                    .dir
                    .clone()
                    .context("login needs an isolated config_dir")?,
                auth: "login".into(),
                scoped: false,
                aliases: Vec::new(),
                order: None,
            },
            yes,
        )
    }

    pub fn installed(&self, room: &Room) -> bool {
        self.installed_in(&room.workspace())
    }

    /// Whether every command the agent runs is found from `workspace` (see [`Self::commands`])
    /// and, for Cursor and Devin, the CLI is logged in.
    pub fn installed_in(&self, workspace: &Path) -> bool {
        self.commands_found(workspace) && !self.logged_out(workspace)
    }

    fn commands_found(&self, workspace: &Path) -> bool {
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

    pub fn account_name(&self) -> &str {
        &self.account
    }

    pub fn quota(&self, path: &Path, settings: &Settings, budgets: &Budgets) -> Quota {
        let mut config = Config::default();
        self.configure(&mut config);
        let now = Utc::now();
        let mut quota = match self.adapter {
            Agent::Codex => quota::read_codex_account(&config.home, self.dir.as_deref(), now),
            Agent::Claude => {
                quota::read_claude_account(&config.home, path, self.dir.as_deref(), now)
            }
            Agent::Agy => quota::read_agy(&config.home, path, now),
            Agent::Copilot => quota::copilot::read(settings.copilot(), &config.home, now),
            Agent::Cursor => cursor::quota(),
            Agent::Devin => devin::quota(),
            Agent::Local => roomia_core::adapters::local::quota(),
            Agent::Opencode => quota::read_opencode(&config, now),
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
    account::owner(adapter, dir).map(|account| account.name)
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
    rules: &roomia_core::posture::Rules,
    client_adapter: Option<&str>,
) -> Result<Option<Instance>> {
    let explicit = std::env::var(LEADER_VAR)
        .ok()
        .filter(|name| !name.is_empty());
    if let Some(name) = explicit.as_deref().or(rules.leader.as_deref()) {
        let names = Names::load();
        let id = id(settings, &names, name);
        if explicit.is_some()
            && let Some(dir) = std::env::var_os("ROOMIA_LEADER_DIR").filter(|dir| !dir.is_empty())
        {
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
        let instance = if let Ok(adapter) = Agent::parse(id) {
            Instance::primary(adapter)
        } else if settings.adapter(id).is_some() {
            Instance::resolve_at(path, settings, id)?
        } else if let Some(account) = account::find(id)? {
            Instance::registered(path, account)?
        } else {
            anyhow::bail!("unknown leader account {name:?}");
        };
        return Ok(Some(instance));
    }
    client_adapter
        .map(|name| {
            let adapter = Agent::parse(name)?;
            session_instance(path, settings, adapter, quota::session_dir(name))
        })
        .transpose()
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
    if let Some(account) = account::owner(service, &dir) {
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
        if let Ok(Some(account)) = account::find(&name)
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
    match account::owner(adapter, &dir) {
        Some(account) => (
            Some(account.name),
            quota::account_dir(adapter, Some(&account.dir)),
        ),
        None => (None, Some(dir)),
    }
}

/// Place of the instance's account in the user's preference for its service (primary first).
pub fn preference_rank(instance: &Instance) -> usize {
    account::preference(instance.adapter.name())
        .iter()
        .position(|name| name == instance.account_name())
        .unwrap_or(usize::MAX)
}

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

pub fn all(room: &Room, settings: &Settings) -> Result<Vec<Instance>> {
    names(settings)
        .map(|name| Instance::resolve(room, settings, name))
        .collect()
}

pub struct AccountQuota {
    pub quota: Quota,
    pub agents: Vec<String>,
}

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
            let account = account::find(name)?.with_context(|| format!("unknown agent {name}"))?;
            let selected = Instance::registered(path, account)?;
            let key = selected.quota_key();
            instances.push(selected);
            key
        };
        instances.retain(|instance| instance.quota_key() == key);
    } else {
        for account in account::all() {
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

pub fn refresh_quotas(
    room: &Path,
    workspace: &Path,
    settings: &Settings,
    instances: &[Instance],
) -> Result<()> {
    if let Some(agy) = instances
        .iter()
        .find(|instance| instance.adapter == Agent::Agy)
        && executable(workspace, "agy".as_ref())
        && agy
            .quota(room, settings, &Budgets::load(Some(room)))
            .check_reported_caps(Default::default(), Utc::now())
            .is_ok()
    {
        quota::refresh_agy(&Config::default().home, room);
    }
    Ok(())
}

/// A reading older than this, or none at all, counts as stale (the same hour `quota` flags).
const STALE_AFTER: chrono::TimeDelta = chrono::TimeDelta::hours(1);

fn is_stale(quota: &Quota, now: chrono::DateTime<Utc>) -> bool {
    quota.windows.is_empty()
        || quota
            .windows
            .iter()
            .any(|window| window.read_at.is_none_or(|read| now - read > STALE_AFTER))
}

/// Instances of one adapter with a stale reading, one per underlying account.
fn stale_accounts(
    adapter: Agent,
    instances: &[Instance],
    quota: impl Fn(&Instance) -> Quota,
    now: chrono::DateTime<Utc>,
) -> Vec<&Instance> {
    let mut seen = Vec::new();
    instances
        .iter()
        .filter(|instance| instance.adapter == adapter)
        .filter(|instance| {
            let key = instance.quota_key();
            let fresh = seen.contains(&key);
            seen.push(key);
            !fresh && is_stale(&quota(instance), now)
        })
        .collect()
}

/// Refresh each stale Claude account (a minimal paid call) and Codex account (its app-server, no
/// model call). Returns one line per Claude or Codex account (and per other adapter when `named`); one failure never
/// stops the rest.
pub fn refresh_accounts(
    path: &Path,
    settings: &Settings,
    instances: &[Instance],
    named: bool,
) -> Vec<String> {
    let budgets = Budgets::load(Some(path));
    let now = Utc::now();
    let quota = |i: &Instance| i.quota(path, settings, &budgets);
    let stale: Vec<_> = [Agent::Claude, Agent::Codex]
        .into_iter()
        .flat_map(|adapter| stale_accounts(adapter, instances, quota, now))
        .collect();
    let mut lines = Vec::new();
    for instance in instances {
        let name = instance.account_name();
        if instance.adapter == Agent::Agy {
            continue;
        } else if !matches!(instance.adapter, Agent::Claude | Agent::Codex) {
            if named {
                lines.push(format!("{name}: refresh is not supported for this agent"));
            }
        } else if !stale.iter().any(|s| s.quota_key() == instance.quota_key()) {
            lines.push(format!("{name}: reading is fresh, not refreshed"));
        } else if !stale.iter().any(|s| s.name == instance.name) {
            lines.push(format!("{name}: shares an account refreshed above"));
        } else {
            let mut config = Config::default();
            instance.configure(&mut config);
            let result = instance.bind_login(&mut config).and_then(|()| {
                if instance.adapter == Agent::Codex {
                    roomia_core::adapters::codex::refresh_quota(&config)
                } else {
                    roomia_core::adapters::claude::refresh_quota(&config)
                }
            });
            lines.push(match result {
                Ok(()) => format!("{name}: refreshed"),
                Err(error) => format!("{name}: not refreshed: {error:#}"),
            });
        }
    }
    lines
}

pub fn quotas(
    path: &Path,
    settings: &Settings,
    instances: &[Instance],
) -> Result<Vec<AccountQuota>> {
    let budgets = Budgets::load(Some(path));
    let mut groups = Vec::<AccountQuota>::new();
    let mut indexes = BTreeMap::new();
    for instance in instances {
        let key = instance.quota_key();
        let index = *indexes.entry(key).or_insert_with(|| {
            groups.push(AccountQuota {
                quota: instance.quota(path, settings, &budgets),
                agents: Vec::new(),
            });
            groups.len() - 1
        });
        groups[index].agents.push(instance.name.clone());
    }
    Ok(groups)
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use roomia_core::quota::{Limits, Reading, Window};

    use super::*;

    fn instance(name: &str, adapter: Agent, dir: &str) -> Instance {
        Instance {
            name: name.into(),
            adapter,
            dir: Some(PathBuf::from(dir)),
            login: None,
            account: name.into(),
        }
    }

    #[test]
    fn selects_only_stale_claude_instances() {
        let now = Utc::now();
        let quota = |name: &str, age: Option<TimeDelta>| Quota {
            agent: name.into(),
            windows: vec![Window {
                name: "5 h".into(),
                used: Reading::Exact(10.0),
                resets_at: None,
                read_at: age.map(|age| now - age),
                credits: None,
            }],
            limits: Limits::default(),
            plan: None,
            error: None,
        };
        let all = [
            instance("claude", Agent::Claude, "/tmp/roomia-a"),
            instance("claude2", Agent::Claude, "/tmp/roomia-b"),
            instance("claude3", Agent::Claude, "/tmp/roomia-c"),
            instance("codex", Agent::Codex, "/tmp/roomia-d"),
        ];
        let picked = stale_accounts(
            Agent::Claude,
            &all,
            |instance| match instance.name.as_str() {
                "claude" => quota("claude", Some(TimeDelta::minutes(59))),
                "claude2" => quota("claude2", Some(TimeDelta::minutes(61))),
                "claude3" => quota("claude3", None),
                _ => quota("codex", Some(TimeDelta::hours(9))),
            },
            now,
        );
        let names: Vec<_> = picked.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["claude2", "claude3"]);
    }
}

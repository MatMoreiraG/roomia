use std::{collections::BTreeMap, env, path::PathBuf};

use anyhow::{Context, Result, ensure};
use roomia_core::{
    adapter::{Config, SecretEnv},
    quota::Quota,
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
}

impl Instance {
    pub fn resolve(room: &Room, settings: &Settings, name: &str) -> Result<Self> {
        if settings.adapter(name) == Some(name) {
            return Ok(Self {
                name: name.into(),
                adapter: Agent::parse(name)?,
                dir: None,
                login: None,
            });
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
                .map(|account| resolve_config_dir(room.path(), &account.dir))
                .transpose()?
        };
        if let Some(account) = &registered {
            ensure!(
                account.service == adapter.name()
                    && dir.as_ref() == Some(&resolve_config_dir(room.path(), &account.dir)?),
                "routing.toml [{name}] does not match the registered account"
            );
        }
        let login = if let Some(account) = registered {
            Some(account.name)
        } else if let Some(dir) = &dir {
            account::all()
                .into_iter()
                .find(|account| {
                    account.service == adapter.name()
                        && account.dir.canonicalize().as_ref().ok() == Some(dir)
                })
                .map(|account| account.name)
        } else {
            None
        };
        Ok(Self {
            name: name.into(),
            adapter,
            dir,
            login,
        })
    }

    pub fn configure(&self, config: &mut Config) {
        config.instance = (self.name != self.adapter.name()).then(|| self.name.clone());
        config.config_dir.clone_from(&self.dir);
        config.account = if self.dir.is_some() {
            Some(self.login.clone().unwrap_or_else(|| self.name.clone()))
        } else {
            config
                .instance
                .as_ref()
                .map(|_| self.adapter.name().to_owned())
        };
    }

    pub fn bind_login(&self, config: &mut Config) -> Result<()> {
        if let Some(name) = &self.login {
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
            config.env = SecretEnv(account.env()?);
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
            config.hidden_account_dirs.push(account.dir);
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
            },
            yes,
        )
    }

    pub fn installed(&self, room: &Room) -> bool {
        let workspace = room.workspace();
        if self.adapter == Agent::Local {
            executable(&workspace, "opencode".as_ref())
                && executable(&workspace, Config::default().local_ctl.as_os_str())
        } else {
            executable(&workspace, self.adapter.name().as_ref())
        }
    }

    pub fn quota(&self, room: &Room) -> Quota {
        let mut config = Config::default();
        self.configure(&mut config);
        let mut quota = self.adapter.adapter(config).quota(room);
        quota.agent.clone_from(&self.name);
        quota
    }

    pub fn quota_key(&self) -> (&'static str, Option<PathBuf>) {
        let adapter = self.adapter.name();
        let dir = self.dir.clone().or_else(|| {
            let (variable, default) = match self.adapter {
                Agent::Codex => ("CODEX_HOME", ".codex"),
                Agent::Claude => ("CLAUDE_CONFIG_DIR", ".claude"),
                _ => return None,
            };
            let dir = env::var_os(variable)
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(default)))?;
            Some(dir.canonicalize().unwrap_or(dir))
        });
        (adapter, dir)
    }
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

pub fn refresh_quotas(room: &Room, instances: &[Instance]) {
    if instances
        .iter()
        .any(|instance| instance.adapter == Agent::Agy)
        && executable(&room.workspace(), "agy".as_ref())
    {
        roomia_core::quota::refresh_agy(&Config::default().home, room.path());
    }
}

pub fn quotas(room: &Room, instances: &[Instance]) -> Vec<AccountQuota> {
    let mut groups = Vec::<AccountQuota>::new();
    let mut indexes = BTreeMap::new();
    for instance in instances {
        let key = instance.quota_key();
        let index = *indexes.entry(key).or_insert_with(|| {
            let mut quota = instance.quota(room);
            quota.agent = if instance.dir.is_some() {
                instance.login.as_deref().unwrap_or(&instance.name)
            } else {
                instance.adapter.name()
            }
            .to_owned();
            groups.push(AccountQuota {
                quota,
                agents: Vec::new(),
            });
            groups.len() - 1
        });
        groups[index].agents.push(instance.name.clone());
    }
    groups
}

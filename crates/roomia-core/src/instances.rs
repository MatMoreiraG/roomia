//! Room instances: how an agent name resolves to an adapter, a config directory and the account
//! behind it, which agents are installed, and which quota and leader a room reads.
use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    accounts::{self, Account},
    adapter::{Adapter, Config, login_check_command, quiet_exit_code},
    adapters::{Agy, Claude, Codex, Copilot, Cursor, Devin, Local, OpenCode, cursor, devin},
    names::Names,
    quota::{self, Budgets, Quota},
    room::Room,
    route::{Settings, resolve_config_dir},
    view::Mode,
    worker_folders::WorkerCall,
};

/// A built-in agent program, named by the adapter it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    Codex,
    Claude,
    Agy,
    /// Models through OpenCode (pass --model).
    Opencode,
    /// GitHub Copilot CLI.
    Copilot,
    /// Cursor CLI (`agent`), headless calls only.
    Cursor,
    /// Devin CLI (`devin`), headless calls only.
    Devin,
    Local,
}

/// What roomia can establish about a CLI's own login.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub enum LoginState {
    LoggedIn,
    LoggedOut,
    #[default]
    Unknown,
}

/// Whether to reuse or refresh an account's 60-second login cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginCheck {
    /// Read the cache without running a CLI.
    CachedOnly,
    /// Use a fresh cached result or run a check and cache the result.
    UseCache,
    /// Run a check now and replace the cached result.
    ForceRefresh,
    /// Run a check now without reading or writing the cache.
    Uncached,
}

const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);
const LOGIN_TTL: TimeDelta = TimeDelta::seconds(60);

#[derive(Deserialize, Serialize)]
struct LoginReading {
    checked_at: DateTime<Utc>,
    state: LoginState,
}

fn login_cache(home: &Path, agent: Agent, dir: Option<&Path>) -> PathBuf {
    let account = dir.map_or_else(|| "default".into(), crate::state::path_digest);
    quota::cache_dir(home)
        .join("login-status")
        .join(agent.name())
        .join(format!("{account}.json"))
}

fn read_login(path: &Path, now: DateTime<Utc>) -> Option<LoginState> {
    let reading: LoginReading = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let age = now - reading.checked_at;
    (age >= TimeDelta::zero() && age < LOGIN_TTL).then_some(reading.state)
}

fn check_login(path: &Path, check: LoginCheck, probe: impl FnOnce() -> LoginState) -> LoginState {
    if matches!(check, LoginCheck::UseCache | LoginCheck::CachedOnly)
        && let Some(state) = read_login(path, Utc::now())
    {
        return state;
    }
    if check == LoginCheck::CachedOnly {
        return LoginState::Unknown;
    }
    let state = probe();
    if check != LoginCheck::Uncached
        && let Some(parent) = path.parent()
        && fs::create_dir_all(parent).is_ok()
        && let Ok(bytes) = serde_json::to_vec(&LoginReading {
            checked_at: Utc::now(),
            state,
        })
    {
        let _ = crate::room::atomic_write(path, &bytes);
    }
    state
}

// The CLI preflight still consumes an optional boolean for these two providers.
pub(crate) fn cached_default_login(home: &Path, agent: Agent) -> Option<bool> {
    match read_login(&login_cache(home, agent, None), Utc::now())? {
        LoginState::LoggedIn => Some(true),
        LoginState::LoggedOut => Some(false),
        LoginState::Unknown => None,
    }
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

    fn status_command(self) -> Option<(&'static str, &'static [&'static str])> {
        match self {
            Self::Claude => Some(("claude", &["auth", "status"])),
            Self::Codex => Some(("codex", &["login", "status"])),
            Self::Cursor => Some((cursor::CLI, &["status"])),
            Self::Devin => Some((devin::CLI, &["auth", "status"])),
            _ => None,
        }
    }

    fn probe_status(
        self,
        program: &OsStr,
        args: &[&str],
        workspace: &Path,
        dir: Option<&Path>,
        timeout: Duration,
    ) -> LoginState {
        let config = Config {
            config_dir: dir.map(Path::to_owned),
            ..Config::default()
        };
        self.probe_status_with(&config, program, args, workspace, timeout)
    }

    fn probe_status_with(
        self,
        config: &Config,
        program: &OsStr,
        args: &[&str],
        workspace: &Path,
        timeout: Duration,
    ) -> LoginState {
        let mut cmd = login_check_command(program);
        cmd.args(args).current_dir(workspace);
        config.env_args(&mut cmd, self.name());
        let _probe = if matches!(self, Self::Claude | Self::Codex) {
            let Ok(dir) = crate::adapter::probe_directory(&mut cmd) else {
                return LoginState::Unknown;
            };
            Some(dir)
        } else {
            None
        };
        match quiet_exit_code(cmd, timeout) {
            Some(0) => LoginState::LoggedIn,
            Some(1) => LoginState::LoggedOut,
            _ => LoginState::Unknown,
        }
    }

    /// Whether the CLI's own status command says the worker login folder `dir` is signed in. A
    /// missing folder is signed out, and no CLI runs for it. An `Unknown` result refuses a call,
    /// so it is not kept: the next check asks the CLI again.
    pub fn login_state_in(self, dir: &Path, workspace: &Path, check: LoginCheck) -> LoginState {
        if !dir.is_dir() {
            return LoginState::LoggedOut;
        }
        let Some((program, args)) = self.status_command() else {
            return LoginState::Unknown;
        };
        let Some(program) = executable_path(workspace, program.as_ref())
            .and_then(|path| std::path::absolute(path).ok())
        else {
            return LoginState::Unknown;
        };
        let config = Config {
            worker: Some(WorkerCall::login_only(dir.to_owned())),
            ..Config::default()
        };
        let path = login_cache(&config.home, self, Some(dir));
        let state = check_login(&path, check, || {
            self.probe_status_with(&config, program.as_os_str(), args, workspace, LOGIN_TIMEOUT)
        });
        if state == LoginState::Unknown
            && matches!(check, LoginCheck::UseCache | LoginCheck::ForceRefresh)
        {
            let _ = fs::remove_file(&path);
        }
        state
    }

    /// Publish the files written by a successful login without opening them. The CLI keeps
    /// its file login at the top level. Leave existing settings and session trees alone, and
    /// never descend into a directory or follow a link supplied by the old account.
    pub fn install_login(self, fresh: &Path, dir: &Path) -> Result<()> {
        ensure!(
            matches!(self, Self::Claude | Self::Codex),
            "unsupported login"
        );
        ensure!(
            fs::symlink_metadata(dir)?.is_dir(),
            "unsafe login directory"
        );
        let (inputs, _) = crate::platform::cli_inputs(Some(self.name()));
        let mut moves = Vec::new();
        for entry in fs::read_dir(fresh)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                continue;
            }
            ensure!(
                kind.is_file(),
                "unexpected link or special file in CLI login"
            );
            let name = entry.file_name();
            let target = dir.join(&name);
            // Claude writes the identity of the signed-in account here. Keeping the old
            // file would pair a new login with the previous account. Never parse either.
            let identity = self == Self::Claude && name == ".claude.json";
            match fs::symlink_metadata(&target) {
                Ok(_) if !identity && inputs.iter().any(|input| name == *input) => continue,
                Ok(meta) => ensure!(meta.is_file(), "unsafe login destination"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            moves.push((entry.path(), target));
        }
        for (source, target) in moves {
            fs::rename(source, target).context("could not install the CLI login")?;
        }
        // The worker check ran against the clean directory. Do not probe the old settings
        // to refresh the cache, or keep a cached logout for the newly signed-in account.
        let _ = fs::remove_file(login_cache(&Config::default().home, self, Some(dir)));
        Ok(())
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
    executable_path(room, name).is_some()
}

fn executable_path(room: &Path, name: &OsStr) -> Option<PathBuf> {
    let is_executable = |path: &Path| {
        fs::metadata(path).is_ok_and(|meta| roomia_platform::fs::is_executable(path, &meta))
    };
    if name.as_encoded_bytes().contains(&b'/') {
        let path = room.join(name);
        return is_executable(&path).then_some(path);
    }
    env::split_paths(&env::var_os("PATH")?)
        .find_map(|dir| roomia_platform::fs::program_in(&room.join(dir), name))
}

/// One agent as a room may call it: adapter, optional config directory and the account behind it.
pub struct Instance {
    pub(crate) name: String,
    pub(crate) adapter: Agent,
    pub(crate) dir: Option<PathBuf>,
    pub(crate) login: Option<String>,
    pub(crate) account: String,
    /// The account, when it signs in with a token or key saved earlier, not with its CLI's own
    /// login.
    saved_login: Option<Account>,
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

    /// Whether [`crate::clean_call`] takes this instance: only claude and codex can be isolated,
    /// and only with the CLI's own file login.
    pub fn runs_clean_sessions(&self) -> bool {
        matches!(self.adapter, Agent::Claude | Agent::Codex) && self.saved_login.is_none()
    }

    /// A saved key or token cannot be supplied by a read-only CLI login mount.
    #[cfg(target_os = "linux")]
    pub(crate) fn has_saved_login(&self) -> bool {
        self.saved_login.is_some()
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
            saved_login: None,
        }
    }

    /// Resolves an agent name for the given room and routing settings.
    pub fn resolve(room: &Room, settings: &Settings, name: &str) -> Result<Self> {
        let instance = Self::resolve_at(room.path(), settings, name)?;
        // Reject an untrusted directory before even running a CLI status probe.
        if let Some(dir) = instance.dir()
            && !crate::trust::is_trusted(room)?
        {
            require_account_dir(instance.adapter.name(), instance.account_name(), dir)?;
        }
        Ok(instance)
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
        let registered = registered.or_else(|| {
            let selected = quota::account_dir(adapter.name(), dir.as_deref());
            selected
                .as_deref()
                .and_then(|dir| accounts::owner(adapter.name(), dir))
        });
        let login = registered.as_ref().map(|account| account.name.clone());
        let saved_login = registered.filter(Account::has_saved_login);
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
            saved_login,
        })
    }

    /// Fills a call configuration with this instance's name, directory and account.
    pub fn configure(&self, config: &mut Config) {
        config.instance = (self.name != self.adapter.name()).then(|| self.name.clone());
        config.config_dir.clone_from(&self.dir);
        config.account = (config.instance.is_some() || self.login.is_some())
            .then(|| self.account_name().to_owned());
    }

    /// Whether the agent's commands are found and its CLI status permits a call.
    pub fn installed(&self, room: &Room) -> bool {
        self.installed_in(&room.workspace())
    }

    /// Whether every command the agent runs is found from `workspace` (see [`Self::commands`])
    /// and its status command, when available, has not reported a logout.
    pub fn installed_in(&self, workspace: &Path) -> bool {
        self.installed_in_mode(workspace, Mode::Refresh)
    }

    /// Like [`Self::installed_in`], with the mode deciding whether a login is checked.
    pub fn installed_in_mode(&self, workspace: &Path, mode: Mode) -> bool {
        let check = match mode {
            Mode::Refresh => LoginCheck::UseCache,
            Mode::ReadOnly => LoginCheck::CachedOnly,
        };
        self.commands_found(workspace) && !self.status_logged_out(workspace, check)
    }

    /// Whether every command the agent runs is found from `workspace`.
    pub fn commands_found(&self, workspace: &Path) -> bool {
        self.commands()
            .iter()
            .all(|command| executable(workspace, command.as_ref()))
    }

    /// Checks this account's own login. Status commands expose only their exit code to roomia.
    /// Copilot and agy use live quota readings. OpenCode always returns [`LoginState::Unknown`]
    /// because its auth listing prints credentials. Local has no login and also returns Unknown.
    /// An account set up earlier with a saved token or key is logged in when that one is usable
    /// and logged out when it is not: its CLI gets it at each call, so its status command, run
    /// without it, would say otherwise.
    pub fn login_state(&self, workspace: &Path, check: LoginCheck) -> LoginState {
        if self.dir.as_ref().is_some_and(|dir| !dir.is_dir()) {
            return LoginState::Unknown;
        }
        if let Some(account) = &self.saved_login {
            return if accounts::saved_secret_usable(account) {
                LoginState::LoggedIn
            } else {
                LoginState::LoggedOut
            };
        }

        let status = self.adapter.status_command();
        let program = match (status, self.adapter) {
            (Some((program, _)), _) => program,
            (None, Agent::Copilot) => "gh",
            (None, Agent::Agy) => "agy",
            _ => return LoginState::Unknown,
        };
        // Copilot's check runs `gh`, a system helper, which never comes from PATH.
        let found = if status.is_none() && self.adapter == Agent::Copilot {
            Some(PathBuf::from(
                roomia_platform::programs::command("gh").get_program(),
            ))
            .filter(|path| path.is_file())
        } else {
            executable_path(workspace, program.as_ref())
        };
        let Some(program) = found.and_then(|path| std::path::absolute(path).ok()) else {
            return LoginState::Unknown;
        };
        let dir = if self.adapter == Agent::Copilot {
            env::var_os("GH_CONFIG_DIR")
                .filter(|dir| !dir.is_empty())
                .and_then(|dir| std::path::absolute(workspace.join(dir)).ok())
        } else {
            quota::account_dir(self.adapter.name(), self.dir.as_deref())
        };
        let path = login_cache(&Config::default().home, self.adapter, dir.as_deref());
        check_login(&path, check, || {
            if let Some((_, args)) = status {
                return self.adapter.probe_status(
                    program.as_os_str(),
                    args,
                    workspace,
                    dir.as_deref(),
                    LOGIN_TIMEOUT,
                );
            }
            match self.adapter {
                Agent::Copilot => {
                    quota::copilot::login_state(&program, workspace, dir.as_deref(), LOGIN_TIMEOUT)
                }
                Agent::Agy if quota::agy_usage_succeeds(&program, LOGIN_TIMEOUT) => {
                    LoginState::LoggedIn
                }
                _ => LoginState::Unknown,
            }
        })
    }

    /// Whether the installed CLI's status command reports that this account is logged out.
    pub fn logged_out(&self, workspace: &Path) -> bool {
        self.status_logged_out(workspace, LoginCheck::UseCache)
    }

    pub(crate) fn status_logged_out(&self, workspace: &Path, check: LoginCheck) -> bool {
        // Implicit checks do not fetch quota or run the user's installed CLI during unit tests.
        // Routing and preflight use them only for the agents that always had a status gate;
        // `login_state` serves the others to the login screen without changing routing.
        !cfg!(test)
            && matches!(self.adapter, Agent::Cursor | Agent::Devin)
            && self.login_state(workspace, check) == LoginState::LoggedOut
    }

    pub(crate) fn login_hint(&self) -> String {
        if let Some(name) = self.login().filter(|_| self.dir.is_some()) {
            return format!("roomia login {name}");
        }
        if self.dir.is_some() {
            return format!("roomia login {}", self.name());
        }
        match self.adapter {
            Agent::Claude => "claude auth login".into(),
            Agent::Codex => "codex login".into(),
            Agent::Cursor => "agent login".into(),
            Agent::Devin => "devin auth login".into(),
            _ => unreachable!("only CLI status checks use a login hint"),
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
        self.quota_at(path, settings, budgets, mode, None, Utc::now())
    }

    /// [`Self::quota_in`] for a call on `model`. OpenCode's quota is its provider's, so a call
    /// naming a model is held only by that provider's limit.
    pub fn quota_for_call(
        &self,
        path: &Path,
        settings: &Settings,
        budgets: &Budgets,
        mode: Mode,
        model: Option<&str>,
    ) -> Quota {
        self.quota_at(path, settings, budgets, mode, model, Utc::now())
    }

    pub(crate) fn quota_at(
        &self,
        path: &Path,
        settings: &Settings,
        budgets: &Budgets,
        mode: Mode,
        model: Option<&str>,
        now: DateTime<Utc>,
    ) -> Quota {
        let mut config = Config {
            hidden_account_dirs: settings.config_dirs().collect(),
            ..Config::default()
        };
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
            Agent::Opencode => model
                .and_then(|model| quota::ProviderStatus::quota_for_model(&config, model, now))
                .unwrap_or_else(|| match mode {
                    Mode::ReadOnly => quota::read_opencode_cached(&config, now),
                    Mode::Refresh => quota::read_opencode(&config, now),
                }),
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
            name: account.name.clone(),
            saved_login: Some(account).filter(Account::has_saved_login),
        })
    }
}

/// An interactive alias or a conventional login path can identify an account for quota
/// purposes. Only its registered job directory authorizes a call from an untrusted room.
pub(crate) fn require_account_dir(adapter: &str, account: &str, dir: &Path) -> Result<()> {
    ensure!(
        accounts::find(account)?.is_some_and(|entry| {
            entry.service == adapter
                && entry.dir.is_absolute()
                && roomia_platform::fs::canonicalize(&entry.dir).is_ok_and(|path| path == dir)
        }),
        "untrusted room: routing.toml config_dir must match a linked Roomia {adapter} account"
    );
    Ok(())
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
        saved_login: None,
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
    /// OpenCode only: class, cooldown and learned capacity per provider.
    pub providers: Vec<quota::ProviderStatus>,
}

/// The windows to show for an account: OpenCode has one per provider row (a limit marks only
/// that provider), every other account its own. Shared by the CLI, `quota` and `room_status`.
pub fn account_windows(
    quota: &quota::Quota,
    providers: &[quota::ProviderStatus],
    now: DateTime<Utc>,
) -> Vec<quota::Window> {
    if providers.is_empty() {
        quota.windows.clone()
    } else {
        providers
            .iter()
            .map(|provider| provider.window(now))
            .collect()
    }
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
    learn_opencode_providers(settings, instances, false);
    let budgets = Budgets::load(Some(path));
    let mut groups = group_quotas(instances, |instance| {
        instance.quota(path, settings, &budgets)
    });
    fill_providers(&mut groups, instances, path, Utc::now(), Mode::Refresh);
    Ok(groups)
}

/// Clears `provider`'s limit mark on each OpenCode account among `instances` (once per quota
/// key). Returns the number of accounts where the provider was limited.
pub fn clear_opencode_provider(instances: &[Instance], provider: &str) -> usize {
    let mut seen = Vec::new();
    let mut cleared = 0;
    for instance in instances {
        if instance.adapter != Agent::Opencode || seen.contains(&instance.quota_key()) {
            continue;
        }
        seen.push(instance.quota_key());
        let mut config = Config::default();
        instance.configure(&mut config);
        cleared +=
            usize::from(quota::clear_provider(&config, provider, Utc::now()).unwrap_or(false));
    }
    cleared
}

/// Refreshes the OpenCode catalog for each selected account. Agents the room does not list are
/// skipped, unless the user `named` the account.
pub fn learn_opencode_providers(settings: &Settings, instances: &[Instance], named: bool) {
    let mut seen = Vec::new();
    for instance in instances {
        if instance.adapter != Agent::Opencode
            || (!named && !settings.lists(&instance.name))
            || seen.contains(&instance.quota_key())
        {
            continue;
        }
        seen.push(instance.quota_key());
        let mut config = Config {
            hidden_account_dirs: settings.config_dirs().collect(),
            ..Config::default()
        };
        instance.configure(&mut config);
        quota::learn_opencode_providers(&config);
    }
}

fn fill_providers(
    groups: &mut [AccountQuota],
    instances: &[Instance],
    path: &Path,
    now: DateTime<Utc>,
    mode: Mode,
) {
    let mut noted = Vec::new();
    for group in groups {
        if group.adapter == Agent::Opencode
            && let Some(instance) = instances
                .iter()
                .find(|instance| group.agents.first() == Some(&instance.name))
        {
            let mut config = Config::default();
            instance.configure(&mut config);
            group.providers = quota::opencode_providers(&config, path, now);
            if mode == Mode::Refresh {
                noted.extend(
                    group
                        .providers
                        .iter()
                        .filter(|provider| provider.samples != 0)
                        .cloned(),
                );
            }
        }
    }
    if mode == Mode::Refresh {
        noted.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| b.samples.cmp(&a.samples)));
        noted.dedup_by(|a, b| a.name == b.name);
        let _ = quota::ProviderStatus::update_notes(path, &noted);
    }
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
        instance.quota_at(path, settings, &budgets, mode, None, now)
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
    fill_providers(&mut groups, instances, path, now, mode);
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
                providers: Vec::new(),
            });
            groups.len() - 1
        });
        groups[index].agents.push(instance.name.clone());
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARKER: &str = "fake-provider-identity-marker";

    fn check_status_commands(agent: Agent, variable: &str, expected_args: &str) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let workspace = roomia_platform::fs::canonicalize(temp.path())?;
        let config_dir = workspace.join("account");
        fs::create_dir(&config_dir)?;
        let (program, args) = agent.status_command().unwrap();
        let timeout = Duration::from_millis(if cfg!(windows) { 1000 } else { 300 });
        let check = |program: &Path, args: &[&str]| {
            agent.probe_status(
                program.as_os_str(),
                args,
                &workspace,
                Some(&config_dir),
                timeout,
            )
        };
        let program_path = workspace.join(program);
        // Before the extension: cmd.exe exits 1 for a missing batch file, which reads as
        // logged out.
        assert_eq!(
            check(&program_path, args),
            LoginState::Unknown,
            "missing executable"
        );
        #[cfg(windows)]
        let program_path = program_path.with_extension("cmd");
        #[cfg(unix)]
        let shell = roomia_platform::shell::posix();
        #[cfg(unix)]
        let script = program_path.to_string_lossy();
        #[cfg(unix)]
        let shell_args: Vec<_> = std::iter::once(script.as_ref())
            .chain(args.iter().copied())
            .collect();
        #[cfg(unix)]
        let cases = [
            ("exit 0", LoginState::LoggedIn),
            ("exit 1", LoginState::LoggedOut),
            ("exit 7", LoginState::Unknown),
            ("kill -TERM \"$$\"", LoginState::Unknown),
            ("exec /bin/sleep 5", LoginState::Unknown),
        ];
        // Git's sh uses POSIX paths for $PWD. A batch file sees the native paths passed
        // to the CLI and exercises the same launch path as a non-npm .cmd wrapper.
        #[cfg(windows)]
        let cases = [
            ("exit /b 0", LoginState::LoggedIn),
            ("exit /b 1", LoginState::LoggedOut),
            ("exit /b 7", LoginState::Unknown),
            (":wait\r\ngoto wait", LoginState::Unknown),
        ];
        for (body, expected) in cases {
            #[cfg(unix)]
            fs::write(
                &program_path,
                format!(
                    "printf '%s\\n' '{MARKER}'\n\
                     printf '%s\\n' '{MARKER}' >&2\n\
                     test \"$*\" = '{expected_args}' || exit 8\n\
                     test \"${variable}\" = '{account}' || exit 8\n\
                     test \"$PWD\" = \"$(pwd)\" || exit 8\n\
                     test \"$PWD\" != '{workspace}' || exit 8\n\
                     test \"$PWD\" != '{account}' || exit 8\n\
                     test -z \"$(ls -A)\" || exit 8\n\
                     printf '%s' \"$PWD\" > '{account}/cwd' || exit 8\n\
                     {body}\n",
                    account = config_dir.display(),
                    workspace = workspace.display()
                ),
            )?;
            #[cfg(windows)]
            fs::write(
                &program_path,
                format!(
                    "@echo off\r\n\
                     echo {MARKER}\r\n\
                     echo {MARKER} 1>&2\r\n\
                     if not \"%*\"==\"{expected_args}\" exit /b 8\r\n\
                     if /i not \"%{variable}%\"==\"%~dp0account\" exit /b 8\r\n\
                     if /i not \"%PWD%\"==\"%CD%\" exit /b 8\r\n\
                     if /i \"%CD%\\\"==\"%~dp0\" exit /b 8\r\n\
                     if /i \"%CD%\"==\"%~dp0account\" exit /b 8\r\n\
                     for /f \"delims=\" %%F in ('dir /a /b 2^>nul') do exit /b 8\r\n\
                     >\"%~dp0account\\cwd\" echo %CD%\r\n\
                     {body}\r\n"
                ),
            )?;
            let started = std::time::Instant::now();
            // On Unix, running the installed shell avoids ETXTBSY if a concurrent fork
            // inherited a writable descriptor to the fixture.
            #[cfg(unix)]
            let state = check(Path::new(shell.get_program()), &shell_args);
            #[cfg(windows)]
            let state = check(&program_path, args);
            assert_eq!(state, expected, "{body}");
            let cwd = fs::read_to_string(config_dir.join("cwd"))?;
            assert!(!Path::new(cwd.trim_end()).exists());
            fs::remove_file(config_dir.join("cwd"))?;
            assert!(!format!("{state:?}").contains(MARKER));
            assert!(!serde_json::to_string(&state)?.contains(MARKER));
            if body == cases.last().unwrap().0 {
                assert!(started.elapsed() >= timeout);
                assert!(started.elapsed() < Duration::from_secs(4));
            }
        }
        Ok(())
    }

    #[test]
    fn status_is_quiet_and_checks_the_selected_account() -> Result<()> {
        for (agent, variable, args) in [
            (Agent::Claude, "CLAUDE_CONFIG_DIR", "auth status"),
            (Agent::Codex, "CODEX_HOME", "login status"),
        ] {
            check_status_commands(agent, variable, args)?;
        }
        Ok(())
    }

    /// #340: no status command runs for an account with a saved token or key; a login account in
    /// the same folder still depends on its CLI's answer.
    #[test]
    fn an_account_with_a_saved_token_or_key_reads_as_logged_in() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = roomia_platform::fs::canonicalize(temp.path())?;
        let file = dir.join(".roomia-secret");
        fs::write(&file, "not-a-real-token\n")?;
        roomia_platform::fs::set_mode(&file, 0o600)?;
        for (service, auth, expected) in [
            ("claude", "token", LoginState::LoggedIn),
            ("claude", "key", LoginState::LoggedIn),
            ("codex", "key", LoginState::LoggedIn),
            ("claude", "login", LoginState::Unknown),
            ("codex", "login", LoginState::Unknown),
        ] {
            let account = Account {
                name: "work".into(),
                service: service.into(),
                dir: dir.clone(),
                auth: auth.into(),
                scoped: false,
                aliases: Vec::new(),
                order: None,
            };
            let instance = Instance::registered(&dir, account)?;
            let state = instance.login_state(&dir, LoginCheck::CachedOnly);
            assert_eq!(state, expected, "{service} {auth}");
        }
        Ok(())
    }

    /// #359: a saved token or key that a call would refuse reads as logged out.
    #[test]
    fn an_unusable_saved_token_or_key_reads_as_logged_out() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = roomia_platform::fs::canonicalize(temp.path())?;
        let state = |dir: &Path| -> Result<LoginState> {
            let account = Account {
                name: "work".into(),
                service: "claude".into(),
                dir: dir.to_owned(),
                auth: "token".into(),
                scoped: false,
                aliases: Vec::new(),
                order: None,
            };
            let instance = Instance::registered(&root, account)?;
            Ok(instance.login_state(&root, LoginCheck::CachedOnly))
        };
        let dir = root.join("account");
        fs::create_dir(&dir)?;
        let file = dir.join(".roomia-secret");
        assert_eq!(state(&dir)?, LoginState::LoggedOut, "missing");
        fs::write(&file, "\n")?;
        roomia_platform::fs::set_mode(&file, 0o600)?;
        assert_eq!(state(&dir)?, LoginState::LoggedOut, "empty");
        fs::remove_file(&file)?;
        fs::create_dir(&file)?;
        assert_eq!(state(&dir)?, LoginState::LoggedOut, "not a regular file");
        #[cfg(unix)]
        {
            fs::remove_dir(&file)?;
            let target = root.join("target");
            fs::write(&target, "not-a-real-token")?;
            roomia_platform::fs::set_mode(&target, 0o600)?;
            std::os::unix::fs::symlink(&target, &file)?;
            assert_eq!(state(&dir)?, LoginState::LoggedOut, "symlink");
            fs::remove_file(&file)?;
            fs::rename(&target, &file)?;
            assert_eq!(state(&dir)?, LoginState::LoggedIn);
            roomia_platform::fs::set_mode(&file, 0o644)?;
            assert_eq!(state(&dir)?, LoginState::LoggedOut, "readable by others");
        }
        Ok(())
    }

    #[test]
    fn login_results_are_cached_per_config_dir_and_can_be_refreshed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let first = temp.path().join("first.json");
        let second = temp.path().join("second.json");
        let not_called = || panic!("login cache should be used");
        assert_eq!(
            check_login(&first, LoginCheck::UseCache, || LoginState::LoggedOut),
            LoginState::LoggedOut
        );
        assert_eq!(
            check_login(&second, LoginCheck::CachedOnly, not_called),
            LoginState::Unknown
        );
        assert_eq!(
            check_login(&first, LoginCheck::UseCache, not_called),
            LoginState::LoggedOut
        );
        assert_eq!(
            check_login(&first, LoginCheck::Uncached, || LoginState::LoggedIn),
            LoginState::LoggedIn
        );
        assert_eq!(
            check_login(&first, LoginCheck::CachedOnly, not_called),
            LoginState::LoggedOut
        );
        assert_eq!(
            check_login(&first, LoginCheck::ForceRefresh, || LoginState::LoggedIn),
            LoginState::LoggedIn
        );
        let reading: LoginReading = serde_json::from_slice(&fs::read(&first)?)?;
        assert_eq!(
            read_login(&first, reading.checked_at + TimeDelta::seconds(59)),
            Some(LoginState::LoggedIn)
        );
        assert_eq!(read_login(&first, reading.checked_at + LOGIN_TTL), None);
        Ok(())
    }
}

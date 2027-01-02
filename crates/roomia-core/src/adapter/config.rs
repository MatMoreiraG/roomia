use super::{
    Effort, ProcessLimits, RESULT_EXIT_GRACE, ROOMIA_VARS, STOP_HOOK_GRACE, adapter_env_allow,
    check_routing_args, primary_env, require_sandbox, restrict_env,
};
use crate::call_policy::Continue;
use crate::call_policy::DEFAULT_HARD_TIMEOUT;
use crate::call_policy::DEFAULT_TIMEOUT;
use crate::call_policy::PromptOptions;
use crate::call_policy::SessionOptions;
use crate::jobs;
use crate::platform::SandboxMode;
use crate::quota;
use crate::roles;
use crate::room::CostEntry;
use crate::room::Room;
use crate::route::Settings;
use crate::worker_folders::WorkerCall;
use anyhow::Result;
use std::env;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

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
    /// Meeting guests get no room writes. Only readers that need a shell get one.
    pub meeting_guest: bool,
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
            meeting_guest: false,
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
            let home = crate::call_policy::trusted_sandbox_home(room.path(), policy.trusted)?;
            crate::adapters::agy::check_tool_role(role, mode, home)?;
        }
        // Read-only, meeting guest and deliverables calls force Required in effective_sandbox_mode.
        let cap = policy.of(role);
        let effective = if self.read_only
            || self.meeting_guest
            || cap.scope() != roles::EditScope::Workspace
            || !cap.network
        {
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
                let home = crate::call_policy::trusted_sandbox_home(room.path(), policy.trusted)?;
                crate::adapters::devin::check_sandbox(effective, home)
            }
            _ => Ok(()),
        }
    }

    /// Takes from the resolved role what this call may not do. Every path that resolves the role
    /// of a call uses it, so a resumed attempt is as restricted as the first one.
    pub(super) fn restrict_role(&self, adapter: &str, role: &mut roles::Resolved) -> Result<()> {
        if self.meeting_guest {
            crate::meeting::permissions::restrict(
                self.agent(adapter),
                crate::instances::Agent::parse(adapter)?,
                role.role,
                self.read_only,
                &mut role.capabilities,
            )?;
        } else if self.read_only {
            role.capabilities.restrict_to_read_only();
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::test_support::*;
    use std::ffi::OsStr;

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
        for adapter in ["devin", "cursor", "local", "copilot", "opencode"] {
            assert_eq!(intern_effort(adapter, None, None)?, None, "{adapter}");
        }
        let default = crate::adapters::opencode::DEFAULT_FREE_MODEL;
        assert_eq!(intern_effort("opencode", Some(default), None)?, None);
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
}

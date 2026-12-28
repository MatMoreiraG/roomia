//! The Sign in screen: which AI provider CLIs have an account signed in, what a click on a
//! provider runs, and when the screen may close. No GPUI types.
//!
//! Login detection is core's [`Instance::login_state`]: the status command's exit code only,
//! cached for 60 seconds. Nothing here reads, stores or prints a credential, and the login
//! programs' output stays in the embedded terminal.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use roomia_core::{
    adapters::{cursor, devin},
    instances::{self, Agent, Instance, LoginCheck, LoginState},
    names::Names,
    room::Room,
    route::Settings,
    worker_folders,
};
use roomia_term::Program;

/// The providers the screen lists, in this order. Local models are set up in Settings.
pub const PROVIDERS: [Agent; 7] = [
    Agent::Claude,
    Agent::Codex,
    Agent::Cursor,
    Agent::Devin,
    Agent::Copilot,
    Agent::Agy,
    Agent::Opencode,
];

pub const TITLE: &str = "Sign in";
pub const LOCAL_NOTE: &str = "Local models are set up in Settings";
pub const NO_AGENT_NOTE: &str = "No agent can run yet: sign in to at least one provider.";
pub const WAITING_TITLE: &str = "Waiting for you to sign in";
pub const SIGNED_IN_TITLE: &str = "Signed in";

/// How often the open waiting view checks the login again.
pub const POLL_EVERY: Duration = Duration::from_secs(2);

/// What the login states of one provider's accounts add up to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Count {
    pub signed_in: usize,
    pub signed_out: usize,
    /// Accounts whose state roomia cannot establish (no status command, CLI missing, timeout).
    pub unknown: usize,
}

/// One button of the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Provider {
    pub agent: Agent,
    pub count: Count,
}

/// What a click on a provider runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    /// The provider's own login for its default account.
    Primary,
    /// A new isolated account, created first, then its login.
    Additional,
}

/// The account the waiting view watches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// The provider's default account (no config directory of its own).
    Primary,
    /// A registered account, by name.
    Account(String),
    /// The worker login of an account, by id: its worker folder, not the normal login.
    Worker(String),
}

/// The worker login of one Claude or Codex account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerLogin {
    /// The account's id, as `roomia worker login` takes it.
    pub account: String,
    /// The name the user gave the account.
    pub shown: String,
    pub agent: Agent,
    pub state: LoginState,
}

impl WorkerLogin {
    /// Whether the row has a sign-in button. A signed-in one has none: the waiting view could not
    /// tell a second login from the first, and would report success at once.
    pub fn offers_login(&self) -> bool {
        self.state != LoginState::LoggedIn
    }
}

/// The state of `account`'s worker login, from the CLI's status command run in its worker folder.
fn worker_state(account: &str, agent: Agent, workspace: &Path, check: LoginCheck) -> LoginState {
    worker_folders::login_dir(account).map_or(LoginState::Unknown, |dir| {
        agent.login_state_in(&dir, workspace, check)
    })
}

/// The waiting view's phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Waiting,
    SignedIn,
}

/// Counts the states of `agent`'s accounts in `states`.
pub fn count(agent: Agent, states: &[(Agent, LoginState)]) -> Count {
    let mut count = Count::default();
    for (_, state) in states.iter().filter(|(each, _)| *each == agent) {
        match state {
            LoginState::LoggedIn => count.signed_in += 1,
            LoginState::LoggedOut => count.signed_out += 1,
            LoginState::Unknown => count.unknown += 1,
        }
    }
    count
}

/// Every listed provider with its count, in [`PROVIDERS`] order.
pub fn providers(states: &[(Agent, LoginState)]) -> Vec<Provider> {
    PROVIDERS
        .into_iter()
        .map(|agent| Provider {
            agent,
            count: count(agent, states),
        })
        .collect()
}

/// Whether `agent` may add another account once `signed_in` is true. agy keeps one login per
/// system user, so only its first account works; every other provider can add accounts.
pub fn can_add_another(agent: Agent, signed_in: bool) -> bool {
    agent != Agent::Agy || !signed_in
}

impl Provider {
    pub fn name(&self) -> &'static str {
        self.agent.name()
    }

    /// The line under the name: "2 accounts signed in", "Not signed in" or "Cannot tell".
    /// OpenCode never tells (its auth listing prints credentials, so core does not run it).
    pub fn count_line(&self) -> String {
        let Count {
            signed_in, unknown, ..
        } = self.count;
        if self.agent == Agent::Opencode {
            return "Cannot tell".to_owned();
        }
        let signed = match signed_in {
            0 => None,
            1 => Some("1 account signed in".to_owned()),
            n => Some(format!("{n} accounts signed in")),
        };
        match (signed, unknown) {
            (Some(signed), 0) => signed,
            (Some(signed), unknown) => format!("{signed}, {unknown} cannot tell"),
            (None, 0) => "Not signed in".to_owned(),
            (None, _) => "Cannot tell".to_owned(),
        }
    }

    /// The button's action, or `None` when the row has none. It stays after a login, so more
    /// accounts can be added, except for agy, which keeps one login per system user.
    pub fn action(&self) -> Option<&'static str> {
        can_add_another(self.agent, self.count.signed_in > 0).then_some(match self.flow() {
            Flow::Primary => "Sign in",
            Flow::Additional => "Add another account",
        })
    }

    /// The first account runs the provider's own login; once one is signed in, a click adds
    /// another account, except for agy (see [`can_add_another`]).
    pub fn flow(&self) -> Flow {
        if self.count.signed_in == 0 {
            Flow::Primary
        } else {
            Flow::Additional
        }
    }
}

/// "Continue" is enabled once any provider has a signed-in account.
pub fn can_continue(providers: &[Provider]) -> bool {
    providers
        .iter()
        .any(|provider| provider.count.signed_in > 0)
}

/// The screen opens by itself at start on a first run, or when no account is signed in.
pub fn opens_on_start(first_run: bool, states: &[(Agent, LoginState)]) -> bool {
    first_run
        || !states
            .iter()
            .any(|(_, state)| *state == LoginState::LoggedIn)
}

/// The waiting view moves to "Signed in" once the watched account reads logged in, and stays.
pub fn poll_step(phase: Phase, state: LoginState) -> Phase {
    match (phase, state) {
        (Phase::Waiting, LoginState::LoggedIn) | (Phase::SignedIn, _) => Phase::SignedIn,
        (Phase::Waiting, _) => Phase::Waiting,
    }
}

/// The name for a new account of `service`: `SERVICE2`, `SERVICE3`... the first one `taken`
/// does not hold, as `roomia account add` picks it.
pub fn next_account_name(service: &str, taken: &[String]) -> String {
    (2..)
        .map(|number| format!("{service}{number}"))
        .find(|name| !taken.iter().any(|taken| taken == name))
        .expect("an unused name exists")
}

/// The provider's own login command for its default account: the program and its arguments.
/// These are the commands `roomia login` and core's hints use; Copilot signs in through `gh`,
/// whose login core reads, and agy signs in from its own first start.
pub fn primary_login(agent: Agent) -> (&'static str, &'static [&'static str]) {
    match agent {
        Agent::Claude => ("claude", &["auth", "login"]),
        Agent::Codex => ("codex", &["login"]),
        Agent::Cursor => (cursor::CLI, &["login"]),
        Agent::Devin => (devin::CLI, &["auth", "login"]),
        Agent::Copilot => ("gh", &["auth", "login"]),
        Agent::Agy => ("agy", &[]),
        Agent::Opencode | Agent::Local => ("opencode", &["auth", "login"]),
    }
}

/// What a click on a provider starts in the embedded terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginLaunch {
    pub agent: Agent,
    pub target: Target,
    pub program: Program,
    /// The command as the user would type it, for display.
    pub display: String,
}

/// The launch for `flow`. An additional account is created and signed in with `roomia account
/// add SERVICE --name NAME --method login --yes`, which runs the CLI's own login once the account
/// exists.
pub fn launch(agent: Agent, flow: Flow, roomia: &Path, taken: &[String]) -> LoginLaunch {
    let (target, program, args): (_, OsString, Vec<OsString>) = match flow {
        Flow::Primary => {
            let (program, args) = primary_login(agent);
            (
                Target::Primary,
                program.into(),
                args.iter().map(OsString::from).collect(),
            )
        }
        Flow::Additional => {
            let service = agent.name();
            let name = next_account_name(service, taken);
            let args = ["account", "add", service, "--name", &name]
                .into_iter()
                .chain(["--method", "login", "--yes"])
                .map(OsString::from)
                .collect();
            (Target::Account(name), roomia.into(), args)
        }
    };
    let mut display = match flow {
        Flow::Primary => program.to_string_lossy().into_owned(),
        Flow::Additional => "roomia".to_owned(),
    };
    for arg in &args {
        display.push(' ');
        display.push_str(&arg.to_string_lossy());
    }
    LoginLaunch {
        agent,
        target,
        program: exec(program, args),
        display,
    }
}

/// `roomia worker login ACCOUNT`, watched in the account's worker folder.
pub fn worker_launch(agent: Agent, account: &str, roomia: &Path) -> LoginLaunch {
    let args = ["worker", "login", account].map(OsString::from);
    LoginLaunch {
        agent,
        target: Target::Worker(account.to_owned()),
        program: exec(roomia.into(), args.into()),
        display: format!("roomia worker login {account}"),
    }
}

/// `program ARGS` in the terminal. On Unix a shell that ignores Ctrl-C stays session leader, so
/// the program sees a user terminal and the pane shows how it ended; every value goes in as an
/// argument, never into the script. Windows has no such shell, and the program starts directly.
fn exec(program: OsString, args: Vec<OsString>) -> Program {
    if cfg!(windows) {
        return Program::Exec { program, args };
    }
    Program::Exec {
        program: "/bin/sh".into(),
        args: [
            OsString::from("-c"),
            Program::shell_script(r#""$0" "$@""#).into(),
            program,
        ]
        .into_iter()
        .chain(args)
        .collect(),
    }
}

/// Where the accounts are read: the selected room (its routing and workspace) when it opens,
/// else the home folder with the built-in routing.
pub struct Scope {
    pub path: PathBuf,
    pub workspace: PathBuf,
    settings: Settings,
}

impl Scope {
    pub fn new(room: Option<&Path>) -> Self {
        if let Some(room) = room.and_then(|room| Room::open(room).ok()) {
            return Self {
                path: room.path().to_owned(),
                workspace: room.workspace(),
                settings: Settings::load(room.path()).unwrap_or_default(),
            };
        }
        let home = roomia_platform::dirs::home().unwrap_or_else(|| PathBuf::from("/"));
        Self {
            path: home.clone(),
            workspace: home,
            settings: Settings::default(),
        }
    }

    /// The listed providers' accounts: the room's instances and every registered account, one
    /// per login (two instances on one config folder count once).
    pub fn instances(&self) -> Vec<Instance> {
        let mut skipped = Vec::new();
        let mut seen = Vec::new();
        instances::quota_instances_or_skip(&self.path, &self.settings, &mut skipped)
            .into_iter()
            .filter(|instance| PROVIDERS.contains(&instance.adapter()))
            .filter(|instance| {
                let key = instance.quota_key();
                let new = !seen.contains(&key);
                seen.push(key);
                new
            })
            .collect()
    }

    /// Each account's state, with `check` for the cache.
    pub fn states(&self, check: LoginCheck) -> Vec<(Agent, LoginState)> {
        self.instances()
            .iter()
            .map(|instance| {
                (
                    instance.adapter(),
                    instance.login_state(&self.workspace, check),
                )
            })
            .collect()
    }

    /// Account and instance names in use, for [`next_account_name`].
    pub fn taken_names(&self) -> Vec<String> {
        roomia_core::accounts::all()
            .into_iter()
            .map(|account| account.name)
            .chain(self.settings.agents().map(str::to_owned))
            .collect()
    }

    /// The worker login of every Claude and Codex account, or why the accounts cannot be read.
    pub fn workers(&self, check: LoginCheck) -> Result<Vec<WorkerLogin>, String> {
        let names = Names::load();
        let accounts = worker_folders::worker_accounts().map_err(|error| format!("{error:#}"))?;
        Ok(accounts
            .into_iter()
            .map(|(account, agent)| WorkerLogin {
                shown: names.show(&account).to_owned(),
                state: worker_state(&account, agent, &self.workspace, check),
                account,
                agent,
            })
            .collect())
    }

    /// One poll of the waiting view: the watched account's state, checked now. An account not
    /// created yet reads [`LoginState::Unknown`].
    pub fn target_state(&self, agent: Agent, target: &Target) -> LoginState {
        if let Target::Worker(account) = target {
            return worker_state(account, agent, &self.workspace, LoginCheck::ForceRefresh);
        }
        self.instances()
            .into_iter()
            .find(|instance| match target {
                Target::Primary => instance.adapter() == agent && instance.dir().is_none(),
                Target::Account(name) => instance.name() == name,
                Target::Worker(_) => false,
            })
            .map_or(LoginState::Unknown, |instance| {
                instance.login_state(&self.workspace, LoginCheck::ForceRefresh)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use LoginState::{LoggedIn, LoggedOut, Unknown};

    fn provider(agent: Agent, states: &[(Agent, LoginState)]) -> Provider {
        providers(states)
            .into_iter()
            .find(|provider| provider.agent == agent)
            .unwrap()
    }

    #[test]
    fn lists_the_seven_providers_without_local() {
        let names: Vec<_> = providers(&[]).iter().map(Provider::name).collect();
        assert_eq!(
            names,
            [
                "claude", "codex", "cursor", "devin", "copilot", "agy", "opencode"
            ]
        );
    }

    #[test]
    fn counts_signed_in_accounts_per_provider() {
        let states = [
            (Agent::Claude, LoggedIn),
            (Agent::Claude, LoggedIn),
            (Agent::Claude, LoggedOut),
            (Agent::Codex, LoggedIn),
            (Agent::Cursor, LoggedOut),
        ];
        assert_eq!(
            provider(Agent::Claude, &states).count_line(),
            "2 accounts signed in"
        );
        assert_eq!(
            provider(Agent::Codex, &states).count_line(),
            "1 account signed in"
        );
        assert_eq!(
            provider(Agent::Cursor, &states).count_line(),
            "Not signed in"
        );
        assert_eq!(
            provider(Agent::Devin, &states).count_line(),
            "Not signed in"
        );
    }

    #[test]
    fn unknown_states_and_opencode_cannot_tell() {
        let states = [
            (Agent::Agy, Unknown),
            (Agent::Copilot, LoggedOut),
            (Agent::Copilot, Unknown),
            (Agent::Claude, LoggedIn),
            (Agent::Claude, Unknown),
            (Agent::Opencode, LoggedIn),
        ];
        assert_eq!(provider(Agent::Agy, &states).count_line(), "Cannot tell");
        assert_eq!(
            provider(Agent::Copilot, &states).count_line(),
            "Cannot tell"
        );
        assert_eq!(
            provider(Agent::Claude, &states).count_line(),
            "1 account signed in, 1 cannot tell"
        );
        assert_eq!(
            provider(Agent::Opencode, &states).count_line(),
            "Cannot tell"
        );
        assert_eq!(provider(Agent::Opencode, &[]).count_line(), "Cannot tell");
    }

    #[test]
    fn a_signed_in_provider_offers_another_account() {
        let before = provider(Agent::Codex, &[(Agent::Codex, LoggedOut)]);
        assert_eq!(before.action(), Some("Sign in"));
        assert_eq!(before.flow(), Flow::Primary);
        let after = provider(Agent::Codex, &[(Agent::Codex, LoggedIn)]);
        assert_eq!(after.action(), Some("Add another account"));
        assert_eq!(after.flow(), Flow::Additional);
        let unknown = provider(Agent::Agy, &[(Agent::Agy, Unknown)]);
        assert_eq!(unknown.action(), Some("Sign in"));
    }

    #[test]
    fn agy_offers_no_another_account_once_signed_in() {
        let signed_in = provider(Agent::Agy, &[(Agent::Agy, LoggedIn)]);
        assert_eq!(signed_in.action(), None);
        assert!(!can_add_another(Agent::Agy, true));
        let signed_out = provider(Agent::Agy, &[(Agent::Agy, LoggedOut)]);
        assert_eq!(signed_out.action(), Some("Sign in"));
        assert!(can_add_another(Agent::Agy, false));
        // Other providers still offer their second account.
        let codex = provider(Agent::Codex, &[(Agent::Codex, LoggedIn)]);
        assert_eq!(codex.action(), Some("Add another account"));
    }

    #[test]
    fn continue_needs_one_signed_in_account() {
        assert!(!can_continue(&providers(&[])));
        assert!(!can_continue(&providers(&[
            (Agent::Claude, LoggedOut),
            (Agent::Agy, Unknown),
            (Agent::Opencode, Unknown),
        ])));
        assert!(can_continue(&providers(&[
            (Agent::Claude, LoggedOut),
            (Agent::Devin, LoggedIn),
        ])));
        // Local is not listed, so it never enables Continue.
        assert!(!can_continue(&providers(&[(Agent::Local, LoggedIn)])));
    }

    #[test]
    fn opens_on_first_run_or_with_nobody_signed_in() {
        assert!(opens_on_start(true, &[(Agent::Claude, LoggedIn)]));
        assert!(opens_on_start(false, &[]));
        assert!(opens_on_start(
            false,
            &[(Agent::Claude, LoggedOut), (Agent::Agy, Unknown)]
        ));
        assert!(!opens_on_start(
            false,
            &[(Agent::Claude, LoggedOut), (Agent::Codex, LoggedIn)]
        ));
    }

    #[test]
    fn poll_moves_to_signed_in_once() {
        assert_eq!(poll_step(Phase::Waiting, LoggedOut), Phase::Waiting);
        assert_eq!(poll_step(Phase::Waiting, Unknown), Phase::Waiting);
        assert_eq!(poll_step(Phase::Waiting, LoggedIn), Phase::SignedIn);
        assert_eq!(poll_step(Phase::SignedIn, LoggedOut), Phase::SignedIn);
    }

    #[test]
    fn new_account_names_skip_taken_ones() {
        assert_eq!(next_account_name("claude", &[]), "claude2");
        let taken = [
            "claude2".to_owned(),
            "claude3".to_owned(),
            "codex2".to_owned(),
        ];
        assert_eq!(next_account_name("claude", &taken), "claude4");
        assert_eq!(next_account_name("codex", &taken), "codex3");
    }

    #[test]
    fn a_worker_login_offers_sign_in_unless_signed_in() {
        let login = |state| WorkerLogin {
            account: "claude2".to_owned(),
            shown: "work".to_owned(),
            agent: Agent::Claude,
            state,
        };
        assert!(!login(LoggedIn).offers_login());
        assert!(login(LoggedOut).offers_login());
        assert!(login(Unknown).offers_login());
    }

    #[test]
    fn a_worker_launch_runs_roomia_worker_login_and_watches_the_worker_folder() {
        let launch = worker_launch(Agent::Codex, "codex2", Path::new("/opt/roomia"));
        assert_eq!(launch.target, Target::Worker("codex2".into()));
        assert_eq!(launch.display, "roomia worker login codex2");
        let Program::Exec { args, .. } = launch.program else {
            panic!("an exec launch");
        };
        assert!(args.ends_with(&["worker".into(), "login".into(), "codex2".into()]));
    }

    #[test]
    fn launches_run_the_provider_login_or_create_and_sign_in_an_account() {
        let roomia = Path::new("/opt/roomia");
        // The program and its arguments, past the shell that wraps them on Unix.
        let command = |program: &Program| {
            let Program::Exec { program, args } = program else {
                panic!("an exec launch");
            };
            if cfg!(windows) {
                return [program.clone()]
                    .into_iter()
                    .chain(args.clone())
                    .collect::<Vec<_>>();
            }
            assert_eq!(program, "/bin/sh");
            assert_eq!(args[0], "-c");
            assert!(args[1].to_str().unwrap().starts_with("trap : INT\n"));
            args[2..].to_vec()
        };

        let first = launch(Agent::Claude, Flow::Primary, roomia, &[]);
        assert_eq!(first.target, Target::Primary);
        assert_eq!(first.display, "claude auth login");
        assert_eq!(command(&first.program), ["claude", "auth", "login"]);

        let extra = launch(Agent::Codex, Flow::Additional, roomia, &["codex2".into()]);
        assert_eq!(extra.target, Target::Account("codex3".into()));
        assert_eq!(
            command(&extra.program),
            [
                "/opt/roomia",
                "account",
                "add",
                "codex",
                "--name",
                "codex3",
                "--method",
                "login",
                "--yes"
            ]
        );
        assert_eq!(
            extra.display,
            "roomia account add codex --name codex3 --method login --yes"
        );
    }
}

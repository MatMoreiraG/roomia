use std::{
    env,
    ffi::OsStr,
    fs,
    io::{self, IsTerminal},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::Utc;
use clap::{Parser, Subcommand, ValueEnum};
use roomia_core::{
    adapter::{Adapter, Config, Effort},
    adapters::{Agy, Claude, Codex, Copilot, Local, OpenCode},
    call_policy::{Continue, RoomPolicy, parse_duration},
    jobs::Jobs,
    quota::{read_agy, read_claude, read_codex},
    roles,
    room::Room,
    route::{Decision, Settings, Tier, route},
    trust, worker,
};

mod account;
mod calls;
mod cost;
mod handoff;
mod mcp;
mod statusline;

#[derive(Parser)]
#[command(about = "Run AI agents in a shared room")]
struct Cli {
    #[arg(long, global = true)]
    room: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Prepare a task for the user to paste into Gemini.
    Handoff {
        #[command(subcommand)]
        command: HandoffAction,
    },
    /// Show room jobs in a Claude Code status line.
    Statusline {
        #[arg(long)]
        no_color: bool,
    },
    Init {
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Show agent roles and allowed actions.
    Agents,
    /// Add and manage extra accounts of a service (claude2, codex2, ...).
    Account {
        #[command(subcommand)]
        action: AccountAction,
    },
    /// Trust a workspace or list trusted workspaces.
    Trust {
        #[arg(conflicts_with = "list")]
        path: Option<PathBuf>,
        #[arg(long)]
        list: bool,
    },
    /// Remove a workspace from the trust list.
    Untrust {
        path: Option<PathBuf>,
    },
    /// Approve a pending role request.
    ApproveRole {
        id: String,
    },
    Call {
        #[arg(value_parser = parse_agent_name)]
        agent: String,
        #[arg(allow_hyphen_values = true)]
        task: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        role: Option<String>,
        #[arg(long)]
        effort: Option<Effort>,
        #[arg(long, value_name = "MINUTES")]
        estimate: Option<f64>,
        /// Stop the call after this long without CLI output.
        #[arg(long, value_name = "DURATION", value_parser = parse_cli_timeout)]
        timeout: Option<Duration>,
        #[arg(long)]
        background: bool,
        /// Resume the latest session or the session of a specific job.
        #[arg(long = "continue", num_args = 0..=1, default_missing_value = "true", value_name = "JOB|true|false")]
        continuation: Option<Continue>,
    },
    /// Show recorded model usage in this room.
    Cost {
        #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
        since: Option<Duration>,
        #[arg(long, value_enum, default_value = "job")]
        by: cost::By,
    },
    Route {
        #[arg(allow_hyphen_values = true)]
        task: String,
        #[arg(long)]
        tier: Option<Tier>,
    },
    #[cfg(target_os = "linux")]
    Worker {
        #[arg(long)]
        once: bool,
        #[arg(long, value_name = "H")]
        max_hours: Option<f64>,
    },
    Backlog {
        #[command(subcommand)]
        command: BacklogAction,
    },
    Jobs,
    /// Inspect a job, cancel it, or wait for its result.
    Job {
        #[arg(value_name = "ID|cancel|wait")]
        id: String,
        #[arg(value_name = "ID", required_if_eq_any([("id", "cancel"), ("id", "wait")]))]
        target: Option<String>,
        /// Limit how long to wait for a job.
        #[arg(long, value_name = "DURATION", value_parser = parse_cli_timeout)]
        timeout: Option<Duration>,
    },
    #[command(hide = true)]
    JobRun {
        id: String,
    },
    Quota,
    Mcp,
    Open {
        agent: Agent,
    },
}

#[derive(Subcommand)]
enum HandoffAction {
    Gemini { task: String },
}

#[derive(Subcommand)]
enum BacklogAction {
    List,
    Approve {
        file: String,
    },
    Add {
        #[arg(allow_hyphen_values = true)]
        task: String,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        verify: Option<String>,
        #[arg(long)]
        repeat: bool,
    },
}

#[derive(Subcommand)]
enum AccountAction {
    /// Create an isolated config directory for a new account and log in.
    Add {
        service: String,
        #[arg(long)]
        name: Option<String>,
        /// Confirm that the account is yours (needed when not in a terminal).
        #[arg(long)]
        yes: bool,
        /// How to sign in: login, token (claude subscription) or key (API key). Asked when omitted.
        #[arg(long)]
        method: Option<String>,
        /// Create the account without running the login.
        #[arg(long)]
        no_login: bool,
    },
    /// List extra accounts.
    List,
    /// Run the login again for an account.
    Login { name: String },
    /// Remove an account and its config directory.
    Remove { name: String },
    /// Use an existing config directory as an account.
    Link {
        name: String,
        service: String,
        dir: PathBuf,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Agent {
    Codex,
    Claude,
    Agy,
    /// Free models through OpenCode (configure the model in OpenCode or pass --model).
    Opencode,
    /// GitHub Copilot CLI.
    Copilot,
    Local,
}

impl Agent {
    const ALL: [Self; 6] = [
        Self::Codex,
        Self::Claude,
        Self::Agy,
        Self::Opencode,
        Self::Copilot,
        Self::Local,
    ];

    fn parse(name: &str) -> Result<Self> {
        Self::from_str(name, false).map_err(anyhow::Error::msg)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::Opencode => "opencode",
            Self::Copilot => "copilot",
            Self::Local => "local",
        }
    }

    fn adapter(self, config: Config) -> Box<dyn Adapter> {
        match self {
            Self::Codex => Box::new(Codex(config)),
            Self::Claude => Box::new(Claude(config)),
            Self::Agy => Box::new(Agy(config)),
            Self::Opencode => Box::new(OpenCode(config)),
            Self::Copilot => Box::new(Copilot(config)),
            Self::Local => Box::new(Local(config)),
        }
    }
}

fn parse_agent_name(name: &str) -> Result<String, String> {
    if name == "auto" || Agent::parse(name).is_ok() || account::resolve(name).is_some() {
        Ok(name.to_owned())
    } else {
        Err(format!(
            "unknown agent {name}; use auto, a built-in agent or a name from `roomia account list`"
        ))
    }
}

fn installed_agents(room: &Path) -> impl Iterator<Item = Agent> + '_ {
    let config = Config::default();
    Agent::ALL.into_iter().filter(move |agent| {
        if matches!(agent, Agent::Local) {
            executable(room, OsStr::new("opencode"))
                && executable(room, config.local_ctl.as_os_str())
        } else {
            executable(room, OsStr::new(agent.name()))
        }
    })
}

fn executable(room: &Path, name: &OsStr) -> bool {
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

fn route_task(
    room: &Room,
    task: &str,
    tier: Option<Tier>,
    settings: &Settings,
) -> Result<Decision> {
    let quotas: Vec<_> = installed_agents(room.path())
        .map(|agent| agent.adapter(Config::default()).quota(room))
        .collect();
    route(task, tier, &quotas, settings, Utc::now(), || {
        Local::default().available(room)
    })
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-./".contains(&byte))
    {
        arg.into()
    } else {
        format!("'{}'", arg.replace('\'', "'\"'\"'"))
    }
}

fn parse_cli_timeout(value: &str) -> Result<Duration> {
    if let Ok(seconds) = value.parse::<u64>() {
        anyhow::ensure!(seconds > 0, "timeout must be positive");
        return Ok(Duration::from_secs(seconds));
    }
    parse_duration(value)
}

fn trust_path(path: Option<PathBuf>, room_path: Option<&Path>) -> Result<PathBuf> {
    match (path, room_path) {
        (Some(path), _) => Ok(path),
        (None, Some(room)) => Ok(Room::open(room)?.workspace()),
        (None, None) => Ok(env::current_dir()?),
    }
}

fn human_command() -> Result<()> {
    anyhow::ensure!(
        env::var_os("ROOMIA_ROLE").is_none(),
        "this command requires the room leader or user"
    );
    Ok(())
}

fn can_delegate() -> Result<()> {
    anyhow::ensure!(
        env::var_os("ROOMIA_ROLE").is_none() || env::var("ROOMIA_DELEGATE").as_deref() == Ok("1"),
        "the current role does not allow delegation"
    );
    Ok(())
}

fn agent_roles(room: &Room) -> Result<serde_json::Value> {
    let settings = Settings::load(room.path())?;
    let policy = RoomPolicy::load(room.path())?;
    let roles = roles::Policy::load(room)?;
    let agents = Agent::ALL
        .into_iter()
        .map(|agent| {
            let name = agent.name();
            let mut value = match settings.agent_roles(name, &roles) {
                Ok(rules) => serde_json::to_value(rules)?,
                Err(error) => serde_json::json!({"permission_error": error.to_string()}),
            };
            value["agent"] = name.into();
            Ok(value)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(serde_json::json!({
        "agents": agents,
        "trusted": roles.trusted,
        "trust_notice": (!roles.trusted).then(|| trust::notice(room)),
        "ignored_settings": settings.ignored_settings(&policy, &roles),
    }))
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let room_path = cli.room.as_deref().unwrap_or_else(|| Path::new("./room"));
    match cli.command {
        Action::Handoff {
            command: HandoffAction::Gemini { task },
        } => {
            can_delegate()?;
            println!("{}", handoff::gemini(&Room::open(room_path)?, &task)?);
        }
        Action::Statusline { no_color } => statusline::run(cli.room.as_deref(), no_color),
        Action::Init { workspace } => {
            human_command()?;
            let existing = room_path.join("sessions.json").try_exists()?;
            let room = Room::init_with_workspace(room_path, workspace.as_deref())?;
            if !trust::is_trusted(&room)? {
                if !existing && env::var_os("ROOMIA_ROLE").is_none() && io::stdin().is_terminal() {
                    use io::Write;
                    eprint!("{} [y/N] ", trust::question(&room.workspace()));
                    io::stderr().flush()?;
                    let mut answer = String::new();
                    io::stdin().read_line(&mut answer)?;
                    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                        trust::set(&room.workspace(), true)?;
                    }
                }
                if !trust::is_trusted(&room)? {
                    eprintln!("{}", trust::notice(&room));
                }
            }
        }
        Action::Account { action } => {
            human_command()?;
            match action {
                AccountAction::Add {
                    service,
                    name,
                    method,
                    yes,
                    no_login,
                } => {
                    let name =
                        account::add(&service, name.as_deref(), method.as_deref(), yes, no_login)?;
                    println!("done. Use it with: roomia call {name} \"task\"");
                }
                AccountAction::List => account::list()?,
                AccountAction::Login { name } => account::login(&name)?,
                AccountAction::Remove { name } => account::remove(&name)?,
                AccountAction::Link {
                    name,
                    service,
                    dir,
                    yes,
                } => {
                    account::link(&name, &service, &dir, yes)?;
                }
            }
        }
        Action::Agents => println!(
            "{}",
            serde_json::to_string_pretty(&agent_roles(&Room::open(room_path)?)?)?
        ),
        Action::Trust { path, list: false } => {
            human_command()?;
            println!(
                "trusted {}",
                trust::set(&trust_path(path, cli.room.as_deref())?, true)?.display()
            );
        }
        Action::Trust { list: true, .. } => {
            for path in trust::entries()? {
                println!("{}", path.display());
            }
        }
        Action::Untrust { path } => {
            human_command()?;
            println!(
                "untrusted {}",
                trust::set(&trust_path(path, cli.room.as_deref())?, false)?.display()
            );
        }
        Action::ApproveRole { id } => {
            human_command()?;
            println!("{}", roles::approve(cli.room.as_deref(), &id)?);
        }
        Action::Call {
            agent,
            task,
            model,
            role,
            effort,
            estimate,
            timeout,
            background,
            continuation,
        } => {
            can_delegate()?;
            let room = Room::open(room_path)?;
            let permissions = agent_roles(&room)?;
            if let Some(notice) = permissions["trust_notice"].as_str() {
                eprintln!(
                    "{notice}; ignored settings: {}",
                    permissions["ignored_settings"]
                );
            }
            let result = calls::call(
                &room,
                &agent,
                &task,
                calls::Options {
                    model,
                    role,
                    effort,
                    estimate: estimate.map(calls::validate_estimate).transpose()?,
                    timeout,
                    background: background.then_some(true),
                    continuation,
                    ..Default::default()
                },
                |_| Ok(None),
            )?;
            if let Some(text) = result["text"].as_str() {
                if let Some(role) = result["role"].as_str() {
                    eprintln!("Role: {role}");
                }
                if let Some(warning) = result["warning"].as_str() {
                    eprintln!("Warning: {warning}");
                }
                println!("{text}");
            } else {
                println!("{result}");
            }
        }
        Action::Cost { since, by } => {
            print!("{}", cost::table(&Room::open(room_path)?, since, by)?);
        }
        Action::Jobs => {
            println!("{}", Jobs::new(&Room::open(room_path)?).status(None)?);
        }
        Action::Job {
            id,
            target,
            timeout,
        } => {
            let room = Room::open(room_path)?;
            let jobs = Jobs::new(&room);
            anyhow::ensure!(
                timeout.is_none() || id == "wait",
                "--timeout requires job wait"
            );
            match id.as_str() {
                "cancel" => println!(
                    "{}",
                    jobs.cancel(target.as_deref().context("missing job id to cancel")?)?
                ),
                "wait" => println!(
                    "{}",
                    jobs.wait(
                        target.as_deref().context("missing job id to wait for")?,
                        timeout
                    )?
                ),
                _ => {
                    anyhow::ensure!(target.is_none(), "unexpected second job id");
                    let mut status = jobs.status(Some(&id))?;
                    if status["status"] == "done" {
                        let id = status["id"].as_str().context("missing job id")?;
                        status["result"] = jobs.result(id)?;
                    }
                    println!("{status}");
                }
            }
        }
        Action::JobRun { id } => calls::run_job(&Room::open(room_path)?, &id)?,
        Action::Route { task, tier } => {
            let room = Room::open(room_path)?;
            let decision = route_task(&room, &task, tier, &Settings::load(room.path())?)?;
            println!("{}", decision.reason);
            for candidate in decision.ranked {
                println!(
                    "{} (model {}, weight {}, {})",
                    candidate.agent,
                    candidate.model.as_deref().unwrap_or("CLI default"),
                    candidate.weight,
                    candidate.headroom_description()
                );
            }
        }
        #[cfg(target_os = "linux")]
        Action::Worker { once, max_hours } => {
            human_command()?;
            let room = Room::open(room_path)?;
            let max_duration = max_hours
                .map(|hours| Duration::try_from_secs_f64(hours * 3600.0))
                .transpose()
                .context("--max-hours must be finite and nonnegative")?;
            use roomia_core::platform::linux::{install_worker_shutdown, worker_stop_requested};
            install_worker_shutdown()?;
            worker::run(
                &room,
                once,
                max_duration,
                worker_stop_requested,
                |agent, prompt| {
                    let settings = Settings::load(room.path())?;
                    let agent = if agent == "auto" {
                        Agent::parse(&route_task(&room, prompt, None, &settings)?.agent)?
                    } else {
                        Agent::parse(agent)?
                    };
                    let policy = RoomPolicy::load(room.path())?;
                    let (config, _) = calls::config(agent, &Default::default(), &settings, &policy);
                    Ok(agent.adapter(config))
                },
            )?;
        }
        Action::Backlog {
            command:
                BacklogAction::Add {
                    task,
                    agent,
                    verify,
                    repeat,
                },
        } => {
            human_command()?;
            let room = Room::open(room_path)?;
            if let Some(agent) = agent.as_deref().filter(|agent| *agent != "auto") {
                Agent::parse(agent)?;
            }
            let path = worker::add(&room, &task, agent.as_deref(), verify.as_deref(), repeat)?;
            println!("{}", path.display());
        }
        Action::Backlog {
            command: BacklogAction::List,
        } => {
            for (path, approved) in worker::list(&Room::open(room_path)?)? {
                let status = if approved {
                    "approved"
                } else {
                    "pending approval"
                };
                println!(
                    "{} — {status}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                );
            }
        }
        Action::Backlog {
            command: BacklogAction::Approve { file },
        } => {
            human_command()?;
            worker::approve(&Room::open(room_path)?, &file, io::stdout().lock())?;
        }
        Action::Quota => {
            let home = Config::default().home;
            let now = std::time::SystemTime::now().into();
            println!(
                "{:<8} {:<8} {:<14} {:<16} Details",
                "Agent", "Window", "Used", "Age"
            );
            for quota in [
                read_codex(&home, now),
                read_claude(&home, room_path, now),
                read_agy(&home, room_path, now),
                roomia_core::adapters::opencode::quota(),
                roomia_core::adapters::copilot::quota_path(room_path),
                roomia_core::adapters::local::quota(),
            ] {
                if quota.windows.is_empty() {
                    println!(
                        "{:<8} {:<8} {:<14} {:<16} {}",
                        quota.agent,
                        "—",
                        "—",
                        "—",
                        quota.error.as_deref().unwrap_or_default()
                    );
                }
                for window in quota.windows {
                    let details = window
                        .note(&quota.agent, now)
                        .or(quota.error.as_deref())
                        .unwrap_or_default();
                    println!(
                        "{:<8} {:<8} {:<14} {:<16} {}",
                        quota.agent,
                        window.name,
                        window.used.to_string(),
                        window.age(now),
                        details
                    );
                }
            }
        }
        Action::Open { agent } => {
            let room = Room::open(room_path)?;
            let command = open_command(agent, &room)?;
            eprintln!("Interactive sessions do not take workspace locks.");
            println!("{command}");
        }
        Action::Mcp => {
            let room = Room::open(room_path)?;
            mcp::serve(&room, io::stdin().lock(), io::stdout())?;
        }
    }
    Ok(())
}

fn open_command(agent: Agent, room: &Room) -> Result<String> {
    let settings = Settings::load(room.path())?;
    let adapter = agent.adapter(Config {
        args: if trust::is_trusted(room)? {
            settings.args(agent.name()).to_vec()
        } else {
            Vec::new()
        },
        ..Config::default()
    });
    let cmd = adapter
        .interactive_cmd(room)
        .with_context(|| format!("no stored {} session", adapter.name()))?;
    let mut parts = Vec::new();
    for (key, value) in cmd.get_envs() {
        if value.is_none() {
            if parts.is_empty() {
                parts.push("env".into());
            }
            parts.extend(["-u".into(), shell_quote(&key.to_string_lossy())]);
        }
    }
    parts.extend(
        std::iter::once(cmd.get_program())
            .chain(cmd.get_args())
            .map(|arg| shell_quote(&arg.to_string_lossy())),
    );
    let command = parts.join(" ");
    if let Some(dir) = cmd.get_current_dir().filter(|dir| *dir != room.path()) {
        return Ok(format!(
            "cd {} && {command}",
            shell_quote(&dir.to_string_lossy())
        ));
    }
    Ok(command)
}

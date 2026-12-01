use std::{
    env, fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::Utc;
use clap::{Parser, Subcommand, ValueEnum};
use roomia_core::{
    adapter::{Adapter, Config},
    adapters::{Agy, Claude, Codex, OpenCode},
    quota::{read_agy, read_claude, read_codex},
    room::Room,
    route::{Decision, Settings, Tier, route},
};

mod mcp;

#[derive(Parser)]
#[command(about = "Run AI agents in a shared room")]
struct Cli {
    #[arg(long, global = true, default_value = "./room")]
    room: PathBuf,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    Init,
    Call {
        #[arg(value_parser = ["auto", "codex", "claude", "agy", "opencode"])]
        agent: String,
        #[arg(allow_hyphen_values = true)]
        task: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long = "timeout", value_name = "SECONDS", default_value_t = 600)]
        timeout: u64,
    },
    Route {
        #[arg(allow_hyphen_values = true)]
        task: String,
        #[arg(long)]
        tier: Option<Tier>,
    },
    Quota,
    Mcp,
    Open {
        agent: Agent,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Agent {
    Codex,
    Claude,
    Agy,
    /// Free models through OpenCode (configure the model in OpenCode or pass --model).
    Opencode,
}

impl Agent {
    const ALL: [Self; 4] = [Self::Codex, Self::Claude, Self::Agy, Self::Opencode];

    fn parse(name: &str) -> Result<Self> {
        Self::from_str(name, false).map_err(anyhow::Error::msg)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::Opencode => "opencode",
        }
    }

    fn adapter(self, config: Config) -> Box<dyn Adapter> {
        match self {
            Self::Codex => Box::new(Codex(config)),
            Self::Claude => Box::new(Claude(config)),
            Self::Agy => Box::new(Agy(config)),
            Self::Opencode => Box::new(OpenCode(config)),
        }
    }
}

fn installed_agents(room: &Path) -> impl Iterator<Item = Agent> + '_ {
    Agent::ALL.into_iter().filter(|agent| {
        env::var_os("PATH").is_some_and(|path| {
            env::split_paths(&path).any(|dir| {
                fs::metadata(room.join(dir).join(agent.name()))
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })
        })
    })
}

fn route_task(room: &Room, task: &str, tier: Option<Tier>) -> Result<Decision> {
    let settings = Settings::load(room.path())?;
    let quotas: Vec<_> = installed_agents(room.path())
        .map(|agent| agent.adapter(Config::default()).quota(room))
        .collect();
    route(task, tier, &quotas, &settings, Utc::now())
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

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Action::Init => {
            Room::init(cli.room)?;
        }
        Action::Call {
            agent,
            task,
            model,
            timeout,
        } => {
            let room = Room::open(cli.room)?;
            let config = Config {
                model,
                timeout: Duration::from_secs(timeout),
                ..Config::default()
            };
            let agent = if agent == "auto" {
                route_task(&room, &task, None)?.agent
            } else {
                agent
            };
            let turn = Agent::parse(&agent)?.adapter(config).call(&room, &task)?;
            println!("{}", turn.text);
        }
        Action::Route { task, tier } => {
            let room = Room::open(cli.room)?;
            let decision = route_task(&room, &task, tier)?;
            println!("{}", decision.reason);
            for candidate in decision.ranked {
                println!(
                    "{} (weight {}, {})",
                    candidate.agent,
                    candidate.weight,
                    candidate.headroom_description()
                );
            }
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
                read_claude(&home, &cli.room, now),
                read_agy(&home, &cli.room, now),
                roomia_core::adapters::opencode::quota(),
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
            let room = Room::open(cli.room)?;
            println!("{}", open_command(agent, &room)?);
        }
        Action::Mcp => {
            let room = Room::open(cli.room)?;
            mcp::serve(&room, io::stdin().lock(), io::stdout().lock())?;
        }
    }
    Ok(())
}

fn open_command(agent: Agent, room: &Room) -> Result<String> {
    let adapter = agent.adapter(Config::default());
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
    Ok(parts.join(" "))
}

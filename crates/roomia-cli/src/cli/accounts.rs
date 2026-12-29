use std::{env, io, path::Path};

use anyhow::{Context, Result};
use chrono::Utc;
use roomia_core::{
    adapter::Config,
    instances as core_instances,
    quota::Budgets,
    room::Room,
    route::{Settings, register_instance, unlink_instance},
    trust,
};

use super::{
    args::AccountAction,
    common::{human_command, shell_quote, user_command, user_terminal},
};
#[cfg(test)]
use super::{
    args::{Action, Cli},
    test_support::with_test_home,
};
use crate::{
    account, app_parity, briefing, desktop, instances, instances::InstanceLogin, lead, mcp,
    profiles, providers,
};
#[cfg(test)]
use clap::Parser;
#[cfg(test)]
use std::fs;

pub(crate) fn account_command(action: AccountAction, room_path: &Path) -> Result<()> {
    human_command()?;
    match action {
        AccountAction::Add {
            service,
            name,
            label,
            method,
            yes,
            no_login,
        } => {
            let room = room_path
                .join("sessions.json")
                .is_file()
                .then(|| Room::open(room_path))
                .transpose()?;
            let name = account::add(
                &service,
                name.as_deref(),
                method.as_deref(),
                yes,
                no_login,
                room.as_ref().map(|room| (room, label.as_deref())),
            )?;
            println!(
                "done. Use it with: roomia call {name} \"task\" --read . --plan none --reason \"standalone: Standalone task\""
            );
        }
        AccountAction::List { json } => account::list(json)?,
        AccountAction::Login { name } => account::login(&name)?,
        AccountAction::Remove { name } => {
            let registered =
                account::find(&name)?.with_context(|| format!("no account named {name}"))?;
            // `name` may be the name the user chose; the room and the registry use the id.
            let id = registered.name.as_str();
            if room_path.join("sessions.json").is_file() {
                let room = Room::open(room_path)?;
                if unlink_instance(&room, id)? {
                    println!("unlinked {name} from this room");
                } else if !registered.scoped {
                    account::remove(id)?;
                } else {
                    anyhow::bail!("account {name} is not linked to this room");
                }
            } else if registered.scoped {
                anyhow::bail!("open the room to remove its link to {name}");
            } else {
                account::remove(id)?;
            }
        }
        AccountAction::Link {
            name,
            service,
            dir,
            yes,
        } => {
            if let (Some(service), Some(dir)) = (&service, dir) {
                account::link(&name, service, &dir, yes)?;
                if room_path.join("sessions.json").is_file() {
                    link_account(&Room::open(room_path)?, &name, None)?;
                    account::scope(&name)?;
                }
            } else {
                link_account(&Room::open(room_path)?, &name, None)?;
            }
        }
        AccountAction::Alias { name, dir, remove } => {
            account::alias(&name, &dir, remove)?;
        }
        AccountAction::Order { names } => {
            account::order(&names)?;
            account::list(false)?;
        }
        AccountAction::Rename { name, new } => account::rename(&name, &new)?,
    }
    Ok(())
}

pub(crate) fn lead_command(
    account: String,
    no_job_notifications: bool,
    resume: Option<String>,
    fork: bool,
    take_over: bool,
    args: Vec<String>,
    room_path: &Path,
) -> Result<()> {
    if take_over {
        user_command()?;
    }
    user_terminal()?;
    // Absolute: a take-over starts the leader in the other leader's folder.
    let room = Room::open(
        roomia_core::platform::os::fs::canonicalize(room_path)
            .unwrap_or_else(|_| room_path.to_owned()),
    )?;
    profiles::ensure_room_valid(&room)?;
    let resume = if take_over {
        Some(desktop::take_over(&room, &account, &args)?)
    } else {
        resume.map(|session| lead::Resume {
            session: Some(session).filter(|session| !session.is_empty()),
            fork,
        })
    };
    lead::run(
        &room,
        &account,
        &args,
        no_job_notifications,
        resume.as_ref(),
    )?;
    Ok(())
}

pub(crate) fn login_command(agent: String, yes: bool, room_path: &Path) -> Result<()> {
    human_command()?;
    if account::find(&agent)?.is_some() {
        account::login(&agent)?;
    } else {
        let room = Room::open(room_path)?;
        let instance =
            core_instances::Instance::resolve(&room, &Settings::load(room.path())?, &agent)?;
        InstanceLogin::login(&instance, yes)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn limits_set(
    account: String,
    five_hour: u8,
    weekly: u8,
    five_hour_ask: Option<u8>,
    weekly_ask: Option<u8>,
    room: bool,
    until: Option<String>,
    room_path: &Path,
) -> Result<()> {
    user_terminal()?;
    if five_hour_ask.is_some() || weekly_ask.is_some() {
        set_with_asks(&account, (five_hour_ask, five_hour), (weekly_ask, weekly))?;
    } else {
        let scope = room.then(|| Room::open(room_path)).transpose()?;
        Budgets::set(
            &account,
            five_hour,
            weekly,
            scope.as_ref().map(|room| (room.path(), until.as_deref())),
        )?;
    }
    Ok(())
}

pub(crate) fn limits_clear(account: String, room: bool, room_path: &Path) -> Result<()> {
    user_terminal()?;
    if room {
        Budgets::clear_room(Room::open(room_path)?.path(), &account)?;
    } else {
        app_parity::clear_general_budget(&account)?;
    }
    Ok(())
}

pub(crate) fn limits_show(room_path: &Path, explicit_room: Option<&Path>) -> Result<()> {
    let scope = (explicit_room.is_some() || room_path.join("sessions.json").is_file())
        .then(|| Room::open(room_path))
        .transpose()?;
    print_limits(scope.as_ref())?;
    Ok(())
}

/// `roomia limits set` with an ask level: each window's ask and cap are written together to the
/// general budgets.toml, keeping a window's current ask when only the other one is given.
fn set_with_asks(
    account: &str,
    five_hour: (Option<u8>, u8),
    weekly: (Option<u8>, u8),
) -> Result<()> {
    use roomia_core::quota::{BudgetsFile, Period};
    let mut file = BudgetsFile::load_default()?;
    for (period, (ask, cap)) in [(Period::FiveHour, five_hour), (Period::Weekly, weekly)] {
        let ask = ask.or_else(|| file.budgets().ask(account, period));
        file.set_budget(account, period, ask, cap)?;
    }
    Ok(())
}

fn print_limits(room: Option<&Room>) -> Result<()> {
    let path = room.map(Room::path);
    let budgets = Budgets::load(path);
    let mut accounts = std::collections::BTreeMap::new();
    if let Some(path) = path {
        let settings = Settings::load(path)?;
        for instance in core_instances::quota_instances(path, &settings, None)? {
            accounts
                .entry(instance.account_name().to_owned())
                .or_insert_with(|| {
                    Some(settings.account_limits(
                        path,
                        instance.adapter().name(),
                        instance.account_name(),
                        instance.dir(),
                        &budgets,
                    ))
                });
        }
    }
    let registered = if room.is_none() {
        account::all()
    } else {
        Vec::new()
    };
    let defaults = Settings::default();
    for name in budgets.accounts() {
        accounts.entry(name.to_owned()).or_insert_with(|| {
            if room.is_some() {
                return None;
            }
            let adapter = registered
                .iter()
                .find(|account| account.name == name)
                .map(|account| account.service.as_str())
                .or_else(|| defaults.adapter(name))?;
            Some(budgets.effective(name, adapter))
        });
    }
    if accounts.is_empty() {
        if let Some(error) = budgets.error("") {
            anyhow::bail!("{error}");
        }
        println!("No quota limits configured.");
    }
    let mut invalid = false;
    for (account, limits) in accounts {
        if let Some(warning) = budgets.warning(&account) {
            eprintln!("Warning: {warning}");
        }
        if let Some(error) = budgets.error(&account) {
            eprintln!("{account}: {error}");
            invalid = true;
        }
        let Some(limits) = limits else {
            println!("{account} matches no account");
            continue;
        };
        if limits.error().is_some() {
            continue;
        }
        let levels: Vec<_> = limits.descriptions().collect();
        let display = if levels.is_empty() {
            "no limits".into()
        } else {
            levels.join(" · ")
        };
        println!("{account} {display}");
    }
    anyhow::ensure!(!invalid, "invalid quota limits");
    Ok(())
}

fn link_account(room: &Room, name: &str, label: Option<&str>) -> Result<()> {
    let account = account::find(name)?.with_context(|| format!("no account named {name}"))?;
    let dir = roomia_core::route::resolve_config_dir(room.path(), &account.dir)?;
    // `name` may be the name the user chose; routing.toml keys the instance by the account id.
    register_instance(room, &account.name, &account.service, &dir, label)
}

pub(crate) fn quota_command(
    agent: Option<String>,
    refresh: bool,
    force: bool,
    clear_provider: Option<String>,
    room_path: &Path,
) -> Result<()> {
    let room = room_path
        .join("sessions.json")
        .is_file()
        .then(|| Room::open(room_path))
        .transpose()?;
    let path = room.as_ref().map_or(room_path, Room::path);
    let settings = Settings::load(path)?;
    let selected = core_instances::quota_instances(path, &settings, agent.as_deref())?;
    if let Some(provider) = clear_provider {
        let cleared = core_instances::clear_opencode_provider(&selected, &provider);
        match cleared {
            0 => println!("OpenCode provider {provider} was not limited."),
            1 => println!("Cleared the limit on OpenCode provider {provider}."),
            n => println!("Cleared the limit on OpenCode provider {provider} on {n} accounts."),
        }
        return Ok(());
    }
    let workspace = room
        .as_ref()
        .map_or_else(env::current_dir, |room| Ok(room.workspace()))?;
    instances::refresh_quotas(path, &workspace, &settings, &selected)?;
    // A named account is read even when the room does not list it.
    core_instances::learn_opencode_providers(agent.is_none().then_some(&settings), &selected);
    if refresh {
        for line in instances::refresh_accounts(
            path,
            &workspace,
            &settings,
            &selected,
            agent.is_some(),
            force,
        ) {
            println!("{line}");
        }
    }
    let quotas = core_instances::quotas(path, &settings, &selected)?;
    let now = Utc::now();
    println!("{:<16} Quota", "Account");
    let names = roomia_core::names::Names::load();
    for core_instances::AccountQuota {
        quota,
        agents,
        providers,
        ..
    } in quotas
    {
        let aliases = agents
            .iter()
            .filter(|name| **name != quota.agent)
            .map(|name| names.show(name))
            .collect::<Vec<_>>();
        let shown = names.show(&quota.agent);
        let name = if aliases.is_empty() {
            shown.to_owned()
        } else {
            format!("{shown} ({})", aliases.join(", "))
        };
        let windows = core_instances::account_windows(&quota, &providers, now);
        let mut details = windows
            .iter()
            .map(|window| {
                let mut display = quota.display(window, now);
                if quota.limit_for(window).is_none() {
                    display = format!("{} {display}", window.name);
                }
                if let Some(age) = window.short_age(now) {
                    let stale = if window.display_stale(now) {
                        ", stale"
                    } else {
                        ""
                    };
                    display.push_str(&format!(" ({age}{stale})"));
                }
                if let Some(note) = window.note(&quota.agent, now) {
                    display.push_str(&format!(" ({note})"));
                }
                display
            })
            .collect::<Vec<_>>();
        if let Some(error) = &quota.error {
            details.push(error.clone());
        }
        println!("{name:<16} {}", details.join(" · "));
        for provider in &providers {
            println!("  {:<14} {}", provider.name, provider_line(provider, now));
        }
    }
    Ok(())
}

pub(crate) fn briefing_command(leader: Option<String>, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    let leader = leader.or_else(|| providers::claude_code::running_leader().map(Into::into));
    println!("{}", briefing::brief(&room, leader.as_deref())?.1);
    Ok(())
}

pub(crate) fn open_command_run(agent: String, run: bool, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    if run {
        user_terminal()?;
        let (instance, mut config) = interactive_instance(&agent, &room)?;
        instance.bind_login(&mut config)?;
        let mut command = interactive_command(&instance, &config, &room)?;
        config.env_args(&mut command, instance.adapter().name());
        command.env(core_instances::LEADER_VAR, instance.account_name());
        return Err(roomia_core::platform::exec(command).into());
    }
    let command = open_command(&agent, &room)?;
    eprintln!("Interactive sessions do not take workspace locks.");
    println!("{command}");
    Ok(())
}

pub(crate) fn mcp_command(
    channel: providers::claude_code::job_channel::Flags,
    print_instructions: bool,
    room_path: &Path,
) -> Result<()> {
    let room = Room::open(room_path)?;
    if print_instructions {
        human_command()?;
        println!("{}", mcp::startup_sections(&room).concat());
        return Ok(());
    }
    profiles::ensure_room_valid(&room)?;
    mcp::serve(
        &room,
        io::stdin().lock(),
        io::stdout(),
        channel.claude_channel,
    )?;
    Ok(())
}

fn interactive_instance(agent: &str, room: &Room) -> Result<(core_instances::Instance, Config)> {
    let settings = Settings::load(room.path())?;
    let instance = core_instances::Instance::resolve(room, &settings, agent)?;
    // Claude and Codex agents can write to their session folders. An interactive launch
    // could run commands they left there outside the sandbox.
    anyhow::ensure!(
        !roomia_core::worker_folders::supports(instance.adapter().name()),
        "{}: an agent's session runs only in the sandbox, so it does not open interactively; \
         continue it with `roomia call {} \"...\" --continue JOB`",
        instance.name(),
        shell_quote(instance.name())
    );
    let mut config = Config {
        args: if trust::is_trusted(room)? {
            settings.args(agent).to_vec()
        } else {
            Vec::new()
        },
        ..Config::default()
    };
    instance.configure(&mut config);
    Ok((instance, config))
}

/// One OpenCode provider under the OpenCode row: `Available · 1200 tokens today`.
fn provider_line(
    provider: &roomia_core::quota::ProviderStatus,
    now: chrono::DateTime<Utc>,
) -> String {
    format!(
        "{} · {}",
        provider.availability(now).1,
        provider.tokens_text()
    )
}

fn interactive_command(
    instance: &core_instances::Instance,
    config: &Config,
    room: &Room,
) -> Result<std::process::Command> {
    instance
        .adapter()
        .adapter(config.clone())
        .interactive_cmd(room)
        .with_context(|| format!("no stored {} session", instance.name()))
}

pub(crate) fn open_command(agent: &str, room: &Room) -> Result<String> {
    let (instance, config) = interactive_instance(agent, room)?;
    interactive_command(&instance, &config, room)?;
    let program =
        roomia_core::jobs::runner_path(env::current_exe().ok().as_deref(), env::var_os("PATH"))
            .context("could not find the roomia program")?;
    Ok(format!(
        "{} --room {} open {} --run",
        shell_quote(&program.to_string_lossy()),
        shell_quote(&room.path().to_string_lossy()),
        shell_quote(instance.name()),
    ))
}

#[cfg(test)]
#[test]
fn account_label_is_account_rename() -> Result<()> {
    let Action::Account {
        action: AccountAction::Rename { name, new },
    } = Cli::try_parse_from(["roomia", "account", "label", "claude2", "work"])?.command
    else {
        unreachable!()
    };
    assert_eq!((name.as_str(), new.as_str()), ("claude2", "work"));
    Ok(())
}

#[cfg(test)]
#[test]
fn set_budget_writes_toml_and_migrates_legacy() {
    with_test_home(
        "cli::accounts::set_budget_writes_toml_and_migrates_legacy",
        |home| {
            let config = home.join(".config/roomia");
            fs::create_dir_all(&config).unwrap();
            let legacy = config.join("budgets");
            fs::write(&legacy, "claude 80 60\n").unwrap();

            roomia_core::quota::set_budget(
                "codex",
                roomia_core::quota::Period::FiveHour,
                Some(35),
                55,
            )
            .unwrap();
            assert!(!legacy.exists());
            assert_eq!(
                fs::read_to_string(config.join("budgets.bak")).unwrap(),
                "claude 80 60\n"
            );
            let budgets = Budgets::load(None);
            assert_eq!(
                budgets.cap("claude", roomia_core::quota::Period::Weekly),
                Some(80)
            );
            assert_eq!(
                budgets.ask("codex", roomia_core::quota::Period::FiveHour),
                Some(35)
            );
            assert_eq!(
                budgets.cap("codex", roomia_core::quota::Period::FiveHour),
                Some(55)
            );
            assert!(
                roomia_core::quota::set_budget(
                    "codex",
                    roomia_core::quota::Period::FiveHour,
                    Some(55),
                    55
                )
                .is_err()
            );
        },
    );
}

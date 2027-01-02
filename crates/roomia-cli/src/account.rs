//! Extra accounts for the same service: `claude2`, `codex2`, ...
//!
//! An account is a name, a service and a config directory. roomia only points the child at
//! that directory (CLAUDE_CONFIG_DIR / CODEX_HOME); it never opens the CLI's credential files
//! inside it. An account earlier set up with a saved token or key keeps it: core reads that
//! file per call (`roomia_core::accounts`), and nothing here adds, changes or deletes one.
//! Per-CLI differences live in `providers/claude_code/account.rs` and
//! `providers/codex/account.rs`.
use anyhow::{Context, Result, bail, ensure};
pub use roomia_core::accounts::{
    AUTH_VARS, Account, all, canonical, conventional_dir, find, preference, raw, store,
};
use roomia_core::{
    adapter::Config,
    instances::{Agent, LoginCheck, LoginState},
    names::Names,
    room::Room,
    route::{Settings, register_instance, resolve_config_dir},
    worker_folders::{self, WorkerCall},
};
use serde_json::{Map, Value, json};
use std::{
    env, fs,
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
    process::Command,
};

use roomia_core::platform::os;

use crate::providers::{claude_code, codex};

const NOTICE: &str = "Use an account you own. roomia does not share or pool logins between people; \
each instance is one of your own subscriptions or API accounts.";

const NO_NEW_SECRET: &str = "roomia takes no token or API key: a new account signs in only with \
its CLI's own login (your subscription). For Anthropic's API, use OpenCode.";

/// Environment for the child process only: the account's config directory, where its CLI keeps
/// its own login, and the token or key of an account set up earlier with a saved one.
pub fn env(account: &Account) -> Result<Vec<(String, String)>> {
    let dir = match account.service.as_str() {
        "codex" => codex::account::DIR_VAR,
        _ => claude_code::account::DIR_VAR,
    };
    let mut env = vec![(dir.to_owned(), account.dir.display().to_string())];
    env.extend(roomia_core::accounts::saved_login_env(account)?);
    Ok(env)
}

fn home() -> Result<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

fn config_root() -> Result<PathBuf> {
    roomia_core::quota::config_root().context("HOME is not set")
}

fn save(map: &Map<String, Value>) -> Result<()> {
    let path = store()?;
    let parent = path.parent().context("no config directory")?;
    os::fs::create_private_dir(parent)?;
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, serde_json::to_string_pretty(map)? + "\n")?;
    fs::rename(temp, path)?;
    Ok(())
}

/// Recognise `dir` as another config directory of account `name` (for example the one an
/// interactive session uses), or forget it with `remove`.
pub fn alias(name: &str, dir: &Path, remove: bool) -> Result<()> {
    let account = find(name)?.with_context(|| format!("no account named {name}"))?;
    let name = account.name.as_str();
    let dir = canonical(&std::path::absolute(dir)?);
    let mut map = raw()?;
    let entry = map.get_mut(name).context("account vanished")?;
    let mut aliases: Vec<PathBuf> = account
        .aliases
        .iter()
        .map(|alias| canonical(alias))
        .collect();
    if remove {
        let before = aliases.len();
        aliases.retain(|alias| alias != &dir);
        ensure!(
            aliases.len() < before,
            "{} is not an alias of {name}",
            dir.display()
        );
    } else {
        check_dir(&dir)?;
        ensure!(
            dir != canonical(&account.dir),
            "{} is already the directory of {name}",
            dir.display()
        );
        if let Some(other) = all().into_iter().find(|other| {
            other.name != name
                && (canonical(&other.dir) == dir
                    || other.aliases.iter().any(|alias| canonical(alias) == dir))
        }) {
            bail!(
                "{} already belongs to account {}",
                dir.display(),
                other.name
            );
        }
        if !aliases.contains(&dir) {
            aliases.push(dir);
        }
    }
    entry["aliases"] = aliases
        .iter()
        .map(|alias| Value::from(alias.display().to_string()))
        .collect();
    if aliases.is_empty() {
        entry.as_object_mut().map(|entry| entry.remove("aliases"));
    }
    save(&map)
}

/// Set the preference order of extra accounts: `names` come first, in that order, right after the
/// primary; accounts not named follow by name.
pub fn order(names: &[String]) -> Result<()> {
    let shown = Names::load();
    let names: Vec<String> = names.iter().map(|name| shown.id(name).to_owned()).collect();
    let mut map = raw()?;
    for (index, name) in names.iter().enumerate() {
        ensure!(
            find(name)?.is_some(),
            "no account named {name}; the primary (the built-in agent) always comes first"
        );
        ensure!(!names[..index].contains(name), "{name} is listed twice");
    }
    for (name, entry) in map.iter_mut() {
        let Some(entry) = entry.as_object_mut() else {
            continue;
        };
        match names.iter().position(|listed| listed == name) {
            Some(index) => {
                entry.insert("order".into(), (index as u64 + 1).into());
            }
            None => {
                entry.remove("order");
            }
        }
    }
    save(&map)
}

const BUILT_IN: [&str; 8] = [
    "claude", "codex", "agy", "opencode", "copilot", "cursor", "devin", "local",
];

/// Every account id: the built-in agents (the primary accounts of claude and codex among them)
/// and the registered accounts.
pub fn ids() -> Vec<String> {
    BUILT_IN
        .iter()
        .map(|&id| id.to_owned())
        .chain(all().into_iter().map(|account| account.name))
        .collect()
}

/// Show account `name` (its id or current name) as `new` in every room. Jobs, costs and room
/// settings keep the id, so their history stays with the account.
pub fn rename(name: &str, new: &str) -> Result<()> {
    let id = Names::load().id(name).to_owned();
    roomia_core::names::rename(&id, new, &ids())?;
    if new == id {
        println!("{id} is shown by its id again");
    } else {
        println!("{id} is now shown as {new} in every room; its history stays under {id}");
    }
    Ok(())
}

#[cfg(test)]
fn resolve(name: &str) -> Option<Account> {
    all().into_iter().find(|account| account.name == name)
}

fn check_service(service: &str) -> Result<()> {
    match service {
        "claude" | "codex" => Ok(()),
        other => bail!("accounts are supported for claude and codex, not {other}"),
    }
}

fn check_dir(dir: &Path) -> Result<()> {
    let home = home()?;
    let real = |path: PathBuf| roomia_core::platform::os::fs::canonicalize(&path).unwrap_or(path);
    let absolute = std::path::absolute(dir)?;
    let dir = absolute
        .ancestors()
        .find_map(|parent| {
            roomia_core::platform::os::fs::canonicalize(parent)
                .ok()
                .map(|real| real.join(absolute.strip_prefix(parent).expect("ancestor")))
        })
        .unwrap_or(absolute);
    for own in [".claude", ".codex"] {
        let default = real(home.join(own));
        ensure!(
            !dir.starts_with(&default) && !default.starts_with(&dir),
            "{} is your main login; give the new account its own directory",
            home.join(own).display()
        );
    }
    Ok(())
}

fn valid_name(name: &str) -> bool {
    roomia_core::route::valid_agent_name(name)
        && !BUILT_IN.contains(&name)
        && !Names::load().taken(name)
}

fn confirm(yes: bool) -> Result<()> {
    if yes {
        return Ok(());
    }
    ensure!(
        std::io::stdin().is_terminal(),
        "not a terminal: pass --yes to confirm that this account is yours"
    );
    print!("{NOTICE}\nContinue? [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    ensure!(matches!(line.trim(), "y" | "Y" | "yes"), "cancelled");
    Ok(())
}

/// The login of `service`'s own CLI, in the folder `config` names.
fn cli_login(service: &str, mut config: Config) -> Command {
    let program = env::var(format!("ROOMIA_ACCOUNT_CLI_{}", service.to_uppercase()))
        .unwrap_or_else(|_| service.to_owned());
    let mut cmd = roomia_platform::cli::command(program);
    match service {
        "codex" => cmd.args(codex::account::LOGIN_ARGS),
        // Claude Code and OpenCode.
        _ => cmd.args(["auth", "login"]),
    };
    // Login runs with the directory only; never with a stored secret.
    config.env_remove = AUTH_VARS.iter().map(|key| (*key).into()).collect();
    config.env_args(&mut cmd, service);
    cmd
}

/// Both login stores need an empty private working folder. Only a file login can
/// use a different config path: Claude on macOS names its Keychain entry after it.
fn isolated_login(agent: Agent, dir: &Path, worker: bool, retry: &str) -> Result<()> {
    let keychain = cfg!(target_os = "macos") && agent == Agent::Claude;
    login_with_store(agent, dir, worker, retry, keychain)
}

fn login_with_store(
    agent: Agent,
    dir: &Path,
    worker: bool,
    retry: &str,
    keychain: bool,
) -> Result<()> {
    let service = agent.name();
    ensure!(
        fs::symlink_metadata(dir)?.is_dir(),
        "unsafe login directory"
    );
    // Keep simultaneous logins from setting aside each other's inputs or restoring
    // them while another CLI is running.
    let _lock = keychain.then(|| os::fs::lock_dir(dir)).transpose()?;
    let destination = os::fs::path_key(dir, false)?;
    let stage = worker_folders::stage_login()?;
    // Publishing uses rename only. Refuse before the browser flow if this would need a copy.
    ensure!(
        destination.device() == os::fs::path_key(stage.path(), false)?.device(),
        "the login directory and roomia's config folder must be on the same filesystem"
    );
    let cwd = stage.path().join("work");
    let fresh = stage.path().join("config");
    os::fs::create_private_dir(&cwd)?;
    os::fs::create_private_dir(&fresh)?;
    let run = |config_dir: &Path| -> Result<()> {
        let config = Config {
            worker: worker.then(|| WorkerCall::login_only(config_dir.to_owned())),
            config_dir: (!worker).then(|| config_dir.to_owned()),
            ..Default::default()
        };
        let mut command = cli_login(service, config);
        command.current_dir(&cwd).env("PWD", &cwd);
        let mut child = command
            .spawn()
            .with_context(|| format!("could not start the {service} CLI"))?;
        if keychain {
            os::process::forward_stop_to(child.id())?;
        }
        let status = child.wait();
        if keychain {
            os::process::forward_stop_to(0)?;
        }
        ensure!(
            status?.success(),
            "login did not finish; run `{retry}` to retry"
        );
        if worker {
            ensure!(
                agent.login_state_in(config_dir, &cwd, LoginCheck::Uncached)
                    == LoginState::LoggedIn,
                "the {service} CLI does not report a login in this folder; run `{retry}` to retry"
            );
        }
        Ok(())
    };
    if keychain {
        // The foreground CLI gets Ctrl-C. Keep roomia alive to restore the inputs.
        os::process::install_forwarding()?;
        worker_folders::with_claude_keychain(dir, &fresh, || run(dir))?;
    } else {
        run(&fresh)?;
    }
    ensure!(
        os::fs::path_key(dir, false)? == destination,
        "the account directory changed during login"
    );
    agent.install_login(&fresh, dir)
}

fn worker_state(account: &str, agent: Agent) -> Result<LoginState> {
    let dir = worker_folders::login_dir(account)?;
    Ok(agent.login_state_in(&dir, &env::current_dir()?, LoginCheck::ForceRefresh))
}

/// Sign in for the called agents of account `name` (#330).
pub fn worker_login(name: &str) -> Result<()> {
    let (account, agent) = worker_folders::worker_account(name)?;
    let dir = worker_folders::login_dir(&account)?;
    os::fs::create_private_dir(&dir)?;
    let folders = worker_folders::ensure_role_folders()?;
    println!(
        "Sign in with account {name}: its called agents will use this login. If the browser is \
         signed in to another account, copy the URL into a private window."
    );
    isolated_login(agent, &dir, true, &format!("roomia worker login {name}"))?;
    println!(
        "Called agents of {name} now use this login and the worker folder of their role in {}.",
        folders.display()
    );
    Ok(())
}

/// Put roomia's built-in instructions back into the global worker folder `name` (#384).
pub fn worker_reset(name: &str) -> Result<()> {
    let reset = worker_folders::reset(name)?;
    println!(
        "{} holds the built-in instructions.",
        reset.instructions.display()
    );
    if let Some(previous) = reset.previous {
        println!("The ones it replaced are in {}.", previous.display());
    }
    Ok(())
}

/// List the Claude and Codex accounts and whether their worker login is signed in.
pub fn worker_logins() -> Result<()> {
    let names = Names::load();
    for (account, agent) in worker_folders::worker_accounts()? {
        let state = match worker_state(&account, agent)? {
            LoginState::LoggedIn => "signed in".to_owned(),
            LoginState::LoggedOut => {
                format!("not signed in, run `roomia worker login {account}`")
            }
            LoginState::Unknown => format!("could not ask the {} CLI", agent.name()),
        };
        println!("{}: {state}", names.show(&account));
    }
    Ok(())
}

pub fn login(name: &str) -> Result<()> {
    let account = find(name)?.with_context(|| format!("no account named {name}"))?;
    login_account(&account)
}

pub fn login_account(account: &Account) -> Result<()> {
    sign_in(account)
}

/// Run the CLI's own login for the account. One set up with a saved token or key becomes a login
/// account once that login succeeds, so a cancelled one leaves it working as before. The saved
/// file stays where it is and is not read after the switch.
fn sign_in(account: &Account) -> Result<()> {
    let name = &account.name;
    let dir = resolve_config_dir(Path::new("."), &account.dir)?;
    if account.service != "opencode" {
        check_service(&account.service)?;
    }
    println!(
        "The login opens your default browser, which may be signed in to another account. If it \
         is the wrong one, copy the URL printed below into a private window (or another browser \
         profile) and sign in with the account you want."
    );
    let retry = format!("roomia account login {name}");
    if account.service == "opencode" {
        let config = Config {
            config_dir: Some(dir),
            ..Default::default()
        };
        let status = cli_login("opencode", config)
            .status()
            .context("could not start the opencode CLI")?;
        ensure!(
            status.success(),
            "login did not finish; run `{retry}` to retry"
        );
    } else {
        isolated_login(Agent::parse(&account.service)?, &dir, false, &retry)?;
    }
    if account.auth != "login" {
        // Read again: the registry may have changed while the login ran.
        let mut map = raw()?;
        let entry = map
            .get_mut(name.as_str())
            .with_context(|| format!("no account named {name}"))?;
        entry["auth"] = "login".into();
        save(&map)?;
        println!(
            "{name} now signs in with its CLI's own login. Its saved {} stays in {} and is no \
             longer read.",
            account.auth,
            account.dir.display()
        );
    }
    Ok(())
}

pub fn login_manual(account: &Account, yes: bool) -> Result<()> {
    let path = config_root()?.join("confirmed-logins").join(&account.name);
    let identity = account.dir.display().to_string();
    if fs::read_to_string(&path).ok().as_deref() != Some(&identity) {
        confirm(yes)?;
        fs::create_dir_all(path.parent().expect("confirmation directory"))?;
        fs::write(path, identity)?;
    }
    sign_in(account)
}

pub fn scope(name: &str) -> Result<()> {
    let mut map = raw()?;
    let entry = map
        .get_mut(name)
        .with_context(|| format!("no account named {name}"))?;
    entry["scoped"] = true.into();
    save(&map)
}

pub fn add(
    service: &str,
    name: Option<&str>,
    method: Option<&str>,
    yes: bool,
    skip_login: bool,
    room: Option<(&Room, Option<&str>)>,
) -> Result<String> {
    check_service(service)?;
    let settings = room
        .map(|(room, _)| Settings::load(room.path()))
        .transpose()?;
    let mut map = raw()?;
    let taken = |name: &str| {
        map.contains_key(name)
            || settings
                .as_ref()
                .is_some_and(|settings| settings.adapter(name).is_some())
    };
    let name = match name {
        Some(name) => name.to_owned(),
        None => (2..)
            .map(|number| format!("{service}{number}"))
            .find(|name| !taken(name))
            .expect("an unused name exists"),
    };
    ensure!(
        valid_name(&name),
        "invalid account name {name}: use lowercase letters, digits and -"
    );
    ensure!(!taken(&name), "account or instance {name} already exists");
    let dir = config_root()?.join("accounts").join(&name);
    check_dir(&dir)?;
    let auth = match method {
        None | Some("login") => "login",
        Some("token" | "key") => bail!("{NO_NEW_SECRET}"),
        Some(other) => bail!("unknown method {other}: the only one is login"),
    };
    confirm(yes)?;
    os::fs::create_private_dir(&dir)?;
    if service == "claude" {
        claude_code::account::write_settings(&dir)?;
    }
    map.insert(
        name.clone(),
        json!({"service": service, "dir": dir, "auth": auth, "scoped": room.is_some()}),
    );
    save(&map)?;
    if let Some((room, label)) = room {
        let dir = resolve_config_dir(room.path(), &dir)?;
        register_instance(room, &name, service, &dir, label)?;
    }
    println!("created {name} ({service}) in {}", dir.display());
    if !skip_login {
        let account = find(&name)?.with_context(|| format!("no account named {name}"))?;
        sign_in(&account)?;
    }
    Ok(name)
}

pub fn link(name: &str, service: &str, dir: &Path, yes: bool) -> Result<()> {
    check_service(service)?;
    ensure!(valid_name(name), "invalid account name {name}");
    ensure!(dir.is_dir(), "{} is not a directory", dir.display());
    check_dir(dir)?;
    let mut map = raw()?;
    ensure!(!map.contains_key(name), "account {name} already exists");
    confirm(yes)?;
    map.insert(
        name.into(),
        json!({"service": service, "dir": roomia_core::platform::os::fs::canonicalize(dir)?, "auth": "login"}),
    );
    save(&map)
}

pub fn remove(name: &str) -> Result<()> {
    let mut map = raw()?;
    let entry = map
        .remove(name)
        .with_context(|| format!("no account named {name}"))?;
    save(&map)?;
    let own = config_root()?.join("accounts");
    if let Some(dir) = entry["dir"].as_str().map(PathBuf::from)
        && let (Ok(dir), Ok(own)) = (
            roomia_core::platform::os::fs::canonicalize(&dir),
            roomia_core::platform::os::fs::canonicalize(&own),
        )
        && dir.starts_with(&own)
        && dir != own
    {
        fs::remove_dir_all(&dir)?;
    }
    // A later account of the same name must not find this one's worker login.
    if let Ok(dir) = worker_folders::login_dir(name)
        && dir.is_dir()
    {
        fs::remove_dir_all(&dir)?;
    }
    println!("removed {name}");
    Ok(())
}

pub fn list(json_output: bool) -> Result<()> {
    let accounts = all();
    if json_output {
        println!("{}", json_list(&accounts, &Names::load())?);
        return Ok(());
    }
    if accounts.is_empty() {
        println!("no extra accounts. Add one with: roomia account add claude");
    }
    let shown = Names::load();
    for service in ["claude", "codex"] {
        let names = preference(service);
        if names.len() < 2 && shown.show(service) == service {
            continue;
        }
        for (rank, name) in names.iter().enumerate() {
            let place = if rank == 0 {
                "primary".to_owned()
            } else {
                format!("#{}", rank + 1)
            };
            // The name the user gave, with the id that history keeps when they differ.
            let label = match shown.show(name) {
                same if same == name => name.clone(),
                other => format!("{other} ({name})"),
            };
            let Some(account) = accounts.iter().find(|account| &account.name == name) else {
                let dir = roomia_core::quota::primary_dir(service).unwrap_or_default();
                println!(
                    "{label:<12} {service:<8} {place:<8} {:<6} {}",
                    "login",
                    dir.display()
                );
                continue;
            };
            println!(
                "{:<12} {:<8} {:<8} {:<6} {}",
                label,
                account.service,
                place,
                account.auth,
                account.dir.display()
            );
            for alias in &account.aliases {
                println!("{:<36} also {}", "", alias.display());
            }
            if let Some(dir) = conventional_dir(service, name).filter(|dir| dir.is_dir())
                && !account.aliases.contains(&canonical(&dir))
            {
                println!("{:<36} also {} (by its name)", "", dir.display());
            }
        }
    }
    Ok(())
}

fn json_list(accounts: &[Account], names: &Names) -> Result<String> {
    let entries = accounts
        .iter()
        .map(|account| {
            json!({
                "name": names.show(&account.name),
                "id": account.name,
                "service": account.service,
                "auth": account.auth,
                "dir": account.dir.display().to_string(),
            })
        })
        .collect::<Vec<_>>();
    Ok(serde_json::to_string_pretty(&entries)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomia_core::accounts::owner;
    fn with_home(test: &str, run: impl FnOnce(&Path)) {
        crate::with_test_home(&format!("account::tests::{test}"), run);
    }

    #[cfg(unix)]
    #[test]
    fn add_creates_private_dir_and_runs_login_with_isolated_env() {
        with_home(
            "add_creates_private_dir_and_runs_login_with_isolated_env",
            |home| {
                let out = home.join("login.txt");
                let fake = home.join("claude");
                fs::write(
                    &fake,
                    r#"#!/bin/sh
printf '%s\n%s\n' "$CLAUDE_CONFIG_DIR" "$*" > "$HOME/login.txt"
"#,
                )
                .unwrap();
                fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                    .unwrap();
                let inherited = env::var_os("CLAUDE_CONFIG_DIR");
                let name = add("claude", None, Some("login"), true, false, None).unwrap();
                assert_eq!(name, "claude2");
                let account = resolve("claude2").unwrap();
                let mode = fs::metadata(&account.dir).unwrap().permissions();
                assert_eq!(
                    std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
                    0o700
                );
                let line = fs::read_to_string(out).unwrap();
                let (config, args) = line.trim_end().split_once('\n').unwrap();
                if cfg!(target_os = "macos") {
                    assert_eq!(Path::new(config), account.dir.as_path());
                } else {
                    assert_ne!(Path::new(config), account.dir.as_path());
                    assert!(!Path::new(config).exists());
                }
                assert_eq!(args, "auth login");
                assert_eq!(env(&account).unwrap()[0].0, "CLAUDE_CONFIG_DIR");
                assert_eq!(
                    add("claude", None, Some("login"), true, true, None).unwrap(),
                    "claude3"
                );
                remove("claude2").unwrap();
                assert!(resolve("claude2").is_none() && !account.dir.exists());
                assert_eq!(env::var_os("CLAUDE_CONFIG_DIR"), inherited);
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn repeated_file_logins_never_run_in_the_live_account_or_project() {
        with_home(
            "repeated_file_logins_never_run_in_the_live_account_or_project",
            |home| {
                fs::write(home.join(".env"), "project").unwrap();
                for service in ["claude", "codex"] {
                    if service == "claude" && cfg!(target_os = "macos") {
                        continue; // Covered by the Keychain test below.
                    }
                    let fake = home.join(service);
                    fs::write(
                        &fake,
                        r#"#!/bin/sh
set -eu
dir=${CLAUDE_CONFIG_DIR:-${CODEX_HOME:?}}
test "$PWD" -ef .
test ! "$dir" -ef .
for file in .env settings.json config.toml hooks.json .mcp.json; do
    test ! -e "./$file" && test ! -e "$dir/$file" || exit 2
done
case "$*" in
    "auth login"|login)
        test ! -e "$dir/signed-in"
        test ! -e "$dir/.claude.json"
        if [ "$1" = auth ]; then printf new-identity > "$dir/.claude.json"; fi
        printf '%s\n' "$PWD" "$dir" > "$HOME/paths"
        printf new > "$dir/signed-in"
        test ! -e "$HOME/cancel" ;;
    "auth status"|"login status")
        test -f "$dir/signed-in" || exit 1
        test ! -e "$HOME/fail-status" ;;
    *) exit 3 ;;
esac
"#,
                    )
                    .unwrap();
                    os::fs::set_mode(&fake, 0o755).unwrap();
                    let name = add(service, None, None, true, true, None).unwrap();
                    for worker in [false, true] {
                        let dir = if worker {
                            worker_folders::login_dir(&name).unwrap()
                        } else {
                            resolve(&name).unwrap().dir
                        };
                        let run = || {
                            if worker {
                                worker_login(&name)
                            } else {
                                login(&name)
                            }
                        };
                        let agent = Agent::parse(service).unwrap();
                        if worker {
                            os::fs::create_private_dir(&dir).unwrap();
                            assert_eq!(
                                agent.login_state_in(&dir, home, LoginCheck::ForceRefresh),
                                LoginState::LoggedOut
                            );
                        }
                        run().unwrap();
                        if worker {
                            assert_ne!(
                                agent.login_state_in(&dir, home, LoginCheck::CachedOnly),
                                LoginState::LoggedOut
                            );
                        }
                        let previous = fs::read_to_string(home.join("paths")).unwrap();
                        for path in previous.lines() {
                            assert!(!Path::new(path).exists(), "{path}");
                        }
                        let state = dir.join("signed-in");
                        assert_eq!(fs::read_to_string(&state).unwrap(), "new");
                        fs::write(&state, "old").unwrap();
                        for file in [
                            ".env",
                            "settings.json",
                            ".claude.json",
                            "config.toml",
                            "hooks.json",
                            ".mcp.json",
                        ] {
                            fs::write(dir.join(file), "untrusted").unwrap();
                        }
                        fs::create_dir(dir.join("sessions")).unwrap();
                        fs::write(dir.join("sessions/keep"), "session").unwrap();
                        for fail in ["cancel", "fail-status"] {
                            if !worker && fail == "fail-status" {
                                continue;
                            }
                            fs::write(home.join(fail), "").unwrap();
                            assert!(run().is_err());
                            fs::remove_file(home.join(fail)).unwrap();
                            assert_eq!(fs::read_to_string(&state).unwrap(), "old");
                            assert_eq!(
                                fs::read_to_string(dir.join(".claude.json")).unwrap(),
                                "untrusted"
                            );
                        }
                        run().unwrap();
                        if service == "claude" {
                            assert_eq!(
                                fs::read_to_string(dir.join(".claude.json")).unwrap(),
                                "new-identity"
                            );
                        }
                        assert_ne!(fs::read_to_string(home.join("paths")).unwrap(), previous);
                        assert_eq!(fs::read_to_string(&state).unwrap(), "new");
                        assert_eq!(
                            fs::read_to_string(dir.join("sessions/keep")).unwrap(),
                            "session"
                        );
                        assert_eq!(
                            fs::read_to_string(dir.join("settings.json")).unwrap(),
                            "untrusted"
                        );

                        let outside = home.join("outside");
                        fs::write(&outside, "keep").unwrap();
                        fs::remove_file(&state).unwrap();
                        std::os::unix::fs::symlink(&outside, &state).unwrap();
                        assert!(run().is_err());
                        assert_eq!(fs::read_to_string(outside).unwrap(), "keep");
                    }
                }
            },
        );
    }

    // Exercise the path-bound login on every Unix runner, without using a real Keychain.
    #[cfg(unix)]
    #[test]
    fn claude_keychain_login_uses_the_real_path_and_restores_inputs() {
        with_home(
            "claude_keychain_login_uses_the_real_path_and_restores_inputs",
            |home| {
                let fake = home.join("claude");
                fs::write(
                    &fake,
                    r#"#!/bin/sh
set -eu
dir=$CLAUDE_CONFIG_DIR
test "$dir" = "$HOME/account"
test "$PWD" -ef .
test ! "$PWD" -ef "$HOME"
test ! "$PWD" -ef "$dir"
test ! -e .env
test ! -e "$dir/.env"
test ! -e "$dir/.config.json"
test ! -e "$dir/hooks"
test ! -e "$dir/plugins"
test ! -e "$dir/.mcp.json"
case "$*" in
    "auth login")
        test ! -e "$dir/.claude.json"
        test ! -e "$dir/settings.json"
        printf new-identity > "$dir/.claude.json"
        printf generated > "$dir/settings.json"
        test ! -e "$HOME/cancel" ;;
    "auth status")
        test -f "$dir/.claude.json"
        : > "$HOME/checked"
        test ! -e "$HOME/fail-status" ;;
    *) exit 2 ;;
esac
"#,
                )
                .unwrap();
                os::fs::set_mode(&fake, 0o755).unwrap();
                fs::write(home.join(".env"), "project").unwrap();
                let dir = home.join("account");
                fs::create_dir(&dir).unwrap();
                for name in ["hooks", "plugins", "sessions"] {
                    fs::create_dir(dir.join(name)).unwrap();
                }
                let inputs = [
                    ".env",
                    ".config.json",
                    ".mcp.json",
                    "settings.json",
                    "hooks/keep",
                    "plugins/keep",
                    "sessions/keep",
                ];
                for name in inputs {
                    fs::write(dir.join(name), "original").unwrap();
                }
                let identity = dir.join(".claude.json");
                fs::write(&identity, "previous").unwrap();
                for failure in [Some("cancel"), Some("fail-status"), None] {
                    if let Some(marker) = failure {
                        fs::write(home.join(marker), "").unwrap();
                    }
                    let result = login_with_store(Agent::Claude, &dir, true, "retry", true);
                    if let Some(marker) = failure {
                        assert!(result.is_err());
                        fs::remove_file(home.join(marker)).unwrap();
                        assert_eq!(fs::read_to_string(&identity).unwrap(), "previous");
                    } else {
                        result.unwrap();
                        assert_eq!(fs::read_to_string(&identity).unwrap(), "new-identity");
                    }
                    assert_eq!(home.join("checked").exists(), failure != Some("cancel"));
                    if failure != Some("cancel") {
                        fs::remove_file(home.join("checked")).unwrap();
                    }
                    for name in inputs {
                        assert_eq!(
                            fs::read_to_string(dir.join(name)).unwrap(),
                            "original",
                            "{name}"
                        );
                    }
                }
                let outside = home.join("outside");
                fs::rename(&identity, &outside).unwrap();
                std::os::unix::fs::symlink(&outside, &identity).unwrap();
                assert!(login_with_store(Agent::Claude, &dir, true, "retry", true).is_err());
                assert!(!home.join("checked").exists());
                assert!(identity.is_symlink());
                assert_eq!(fs::read_to_string(outside).unwrap(), "new-identity");
            },
        );
    }

    /// Account `name` as an older version set it up, with a fake `value` saved in its folder.
    fn saved_account(name: &str, service: &str, auth: &str, value: &str) -> Account {
        add(service, Some(name), None, true, true, None).unwrap();
        let mut map = raw().unwrap();
        map.get_mut(name).unwrap()["auth"] = auth.into();
        save(&map).unwrap();
        let account = resolve(name).unwrap();
        os::fs::write_private(&account.dir.join(".roomia-secret"), value.as_bytes()).unwrap();
        account
    }

    #[test]
    fn a_new_account_takes_no_token_or_key() {
        with_home("a_new_account_takes_no_token_or_key", |_| {
            for service in ["claude", "codex"] {
                for method in ["token", "key"] {
                    let error = add(service, None, Some(method), true, true, None)
                        .unwrap_err()
                        .to_string();
                    assert!(error.contains("takes no token or API key"), "{error}");
                }
            }
            assert!(all().is_empty());
            let name = add("claude", None, None, true, true, None).unwrap();
            let account = resolve(&name).unwrap();
            assert_eq!(account.auth, "login");
            assert!(!account.dir.join(".roomia-secret").exists());
        });
    }

    #[test]
    fn saved_tokens_and_keys_keep_working() {
        with_home("saved_tokens_and_keys_keep_working", |_| {
            let value = "sk-fake-saved";
            let cases: [(&str, &str, &str, &[&str]); 3] = [
                ("claude2", "claude", "token", &["CLAUDE_CODE_OAUTH_TOKEN"]),
                ("claude3", "claude", "key", &["ANTHROPIC_API_KEY"]),
                (
                    "codex2",
                    "codex",
                    "key",
                    &["OPENAI_API_KEY", "CODEX_API_KEY"],
                ),
            ];
            for (name, service, auth, variables) in cases {
                let account = saved_account(name, service, auth, "sk-fake-saved\n");
                let secrets: Vec<_> = variables
                    .iter()
                    .map(|&variable| (variable.to_owned(), value.to_owned()))
                    .collect();
                let env = env(&account).unwrap();
                assert_eq!(env[0].1, account.dir.display().to_string());
                assert_eq!(env[1..], secrets, "{name}");
                // `roomia lead` hands it on too, without the jobs' folder.
                let lead = crate::lead::resolve(name).unwrap();
                assert_eq!(lead.env.0, secrets, "{name}");
                let file = account.dir.join(".roomia-secret");
                assert_eq!(fs::read_to_string(file).unwrap(), "sk-fake-saved\n");
                assert_eq!(resolve(name).unwrap().auth, auth);
            }
        });
    }

    /// The switch happens once the login succeeds, and the saved file is kept, unread after it.
    #[cfg(unix)]
    #[test]
    fn login_switches_a_saved_account() {
        with_home("login_switches_a_saved_account", |home| {
            let fake = home.join("claude");
            fs::write(
                &fake,
                r#"#!/bin/sh
test -e "$HOME/cancel" && exit 1
printf '%s %s' "${ANTHROPIC_API_KEY-none}" "$*" > "$HOME/login.txt"
"#,
            )
            .unwrap();
            os::fs::set_mode(&fake, 0o755).unwrap();
            let account = saved_account("claude2", "claude", "key", "sk-fake-saved");
            let file = account.dir.join(".roomia-secret");

            // A login that does not finish leaves the account working with its key.
            fs::write(home.join("cancel"), "").unwrap();
            let error = login("claude2").unwrap_err().to_string();
            assert!(!error.contains("sk-fake-saved"), "{error}");
            let account = resolve("claude2").unwrap();
            assert_eq!(account.auth, "key");
            assert_eq!(env(&account).unwrap().len(), 2);

            fs::remove_file(home.join("cancel")).unwrap();
            login("claude2").unwrap();
            let ran = fs::read_to_string(home.join("login.txt")).unwrap();
            assert_eq!(ran, "none auth login");
            assert_eq!(fs::read_to_string(&file).unwrap(), "sk-fake-saved");
            // The file is still there, but the account no longer reads it.
            let account = resolve("claude2").unwrap();
            assert_eq!(account.auth, "login");
            let env = env(&account).unwrap();
            assert_eq!(env.len(), 1);
            assert_eq!(env[0].0, "CLAUDE_CONFIG_DIR");
            assert!(crate::lead::resolve("claude2").unwrap().env.0.is_empty());
            // Signing in again keeps it too.
            login("claude2").unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), "sk-fake-saved");
        });
    }

    #[test]
    fn refuses_agy_and_main_logins() {
        with_home("refuses_agy_and_main_logins", |home| {
            let error = add("agy", None, None, true, true, None)
                .unwrap_err()
                .to_string();
            assert!(error.contains("not agy"));
            fs::create_dir_all(home.join(".claude")).unwrap();
            assert!(link("main2", "claude", &home.join(".claude"), true).is_err());
            assert!(add("claude", Some("auto"), Some("login"), true, true, None).is_err());
        });
    }

    #[test]
    fn identifies_accounts_by_dir_alias_or_name_and_keeps_the_preference() {
        with_home(
            "identifies_accounts_by_dir_alias_or_name_and_keeps_the_preference",
            |home| {
                for name in ["claude2", "claude3"] {
                    add("claude", Some(name), Some("login"), true, true, None).unwrap();
                }
                let jobs = resolve("claude2").unwrap().dir;
                assert_eq!(owner("claude", &jobs).unwrap().name, "claude2");
                // `~/.claude-claude3` is claude3's by its name, even before it exists.
                assert_eq!(
                    owner("claude", &home.join(".claude-claude3")).unwrap().name,
                    "claude3"
                );
                assert!(owner("codex", &home.join(".codex-claude3")).is_none());
                let other = home.join("work-claude");
                fs::create_dir(&other).unwrap();
                assert!(owner("claude", &other).is_none());
                alias("claude2", &other, false).unwrap();
                assert_eq!(owner("claude", &other).unwrap().name, "claude2");
                assert_eq!(
                    resolve("claude2").unwrap().interactive_dir(),
                    Some(roomia_core::platform::os::fs::canonicalize(&other).unwrap())
                );
                let taken = alias("claude3", &other, false).unwrap_err().to_string();
                assert!(
                    taken.contains("already belongs to account claude2"),
                    "{taken}"
                );
                assert!(alias("claude3", &home.join(".claude"), false).is_err());
                alias("claude2", &other, true).unwrap();
                assert!(owner("claude", &other).is_none());
                assert!(alias("claude2", &other, true).is_err());

                assert_eq!(preference("claude"), ["claude", "claude2", "claude3"]);
                order(&["claude3".into()]).unwrap();
                assert_eq!(preference("claude"), ["claude", "claude3", "claude2"]);
                assert!(order(&["claude".into()]).is_err());
                assert!(order(&["claude3".into(), "claude3".into()]).is_err());
                assert_eq!(preference("codex"), ["codex"]);
            },
        );
    }

    #[test]
    fn renaming_keeps_the_id_and_takes_the_name_everywhere() {
        with_home(
            "renaming_keeps_the_id_and_takes_the_name_everywhere",
            |home| {
                add("claude", Some("claude2"), Some("login"), true, true, None).unwrap();
                rename("claude2", "work").unwrap();
                rename("claude", "mat").unwrap();
                // The id stays the key; the name finds it, as does `~/.claude-work`.
                assert_eq!(find("work").unwrap().unwrap().name, "claude2");
                assert_eq!(find("claude2").unwrap().unwrap().name, "claude2");
                assert_eq!(
                    owner("claude", &home.join(".claude-work")).unwrap().name,
                    "claude2"
                );
                assert_eq!(preference("claude"), ["claude", "claude2"]);
                order(&["work".into()]).unwrap();
                // Names may not hide another id or name, nor be reused by a new account.
                assert!(rename("work", "claude").is_err());
                assert!(rename("work", "mat").is_err());
                assert!(add("claude", Some("work"), Some("login"), true, true, None).is_err());
                rename("work", "job").unwrap();
                assert_eq!(find("job").unwrap().unwrap().name, "claude2");
                assert!(find("work").unwrap().is_none());
                rename("job", "claude2").unwrap();
                assert_eq!(Names::load().show("claude2"), "claude2");
                assert_eq!(Names::load().show("claude"), "mat");
            },
        );
    }

    #[test]
    fn json_list_contains_public_fields_only() {
        let dir = tempfile::tempdir().unwrap();
        let account_dir = dir.path().join("account");
        fs::create_dir(&account_dir).unwrap();
        fs::write(
            account_dir.join(".roomia-secret"),
            "never-print-this-secret",
        )
        .unwrap();
        let account = Account {
            name: "claude2".into(),
            service: "claude".into(),
            dir: account_dir.clone(),
            auth: "key".into(),
            scoped: false,
            aliases: Vec::new(),
            order: None,
        };

        let output = json_list(&[account], &Names::from_pairs([("claude2", "work")])).unwrap();
        let value: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(
            value,
            json!([{
                "name": "work",
                "id": "claude2",
                "service": "claude",
                "auth": "key",
                "dir": account_dir.display().to_string(),
            }])
        );
        assert!(!output.contains("never-print-this-secret"));
    }
}

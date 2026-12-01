//! Extra accounts for the same service: `claude2`, `codex2`, ...
//!
//! An account is a name, a service and a config directory. roomia only points the child process at that
//! directory (CLAUDE_CONFIG_DIR / CODEX_HOME); it never opens the credential files inside it.
use anyhow::{Context, Result, bail, ensure};
use roomia_core::{
    room::Room,
    route::{Settings, register_instance, resolve_config_dir},
};
use serde_json::{Map, Value, json};
use std::{
    env, fs,
    io::{IsTerminal, Read, Write},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::Command,
};

const NOTICE: &str = "Use an account you own. roomia does not share or pool logins between people; \
each instance is one of your own subscriptions or API accounts.";

pub struct Account {
    pub name: String,
    pub service: String,
    pub dir: PathBuf,
    /// "login" (the CLI's own login), "token" (subscription token) or "key" (API key).
    pub auth: String,
    pub scoped: bool,
}

/// Permissions written into a new claude account so headless calls can edit and run dev tools without
/// prompts. No sudo, no push, no network tools, no credential folders.
const CLAUDE_SETTINGS: &str = include_str!("claude-account-settings.json");

const SECRET: &str = ".roomia-secret";
pub const AUTH_VARS: &[&str] = &[
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
];

impl Account {
    /// Environment for the child process only. A token or key is read from the account's private
    /// file at call time; it is never written to jobs, logs or accounts.json.
    pub fn env(&self) -> Result<Vec<(String, String)>> {
        let dir = match self.service.as_str() {
            "codex" => "CODEX_HOME",
            _ => "CLAUDE_CONFIG_DIR",
        };
        let mut env = vec![(dir.to_owned(), self.dir.display().to_string())];
        let names: &[&str] = match (self.service.as_str(), self.auth.as_str()) {
            ("claude", "token") => &["CLAUDE_CODE_OAUTH_TOKEN"],
            ("claude", "key") => &["ANTHROPIC_API_KEY"],
            ("codex", "key") => &["OPENAI_API_KEY", "CODEX_API_KEY"],
            _ => &[],
        };
        if !names.is_empty() {
            let secret = read_saved_secret(&self.dir.join(SECRET))
                .with_context(|| format!("account {} has no saved {}", self.name, self.auth))?;
            for name in names {
                env.push(((*name).to_owned(), secret.trim().to_owned()));
            }
        }
        Ok(env)
    }
}

fn read_secret(prompt: &str) -> Result<String> {
    ensure!(
        std::io::stdin().is_terminal(),
        "a token or key must be typed in a terminal"
    );
    print!("{prompt}");
    std::io::stdout().flush()?;
    let hide = |on: bool| {
        let _ = Command::new("stty")
            .arg(if on { "-echo" } else { "echo" })
            .status();
    };
    hide(true);
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    hide(false);
    println!();
    read?;
    let secret = line.trim().to_owned();
    ensure!(!secret.is_empty(), "nothing was entered");
    Ok(secret)
}

fn libc_nofollow() -> i32 {
    libc::O_NOFOLLOW
}

fn read_saved_secret(path: &Path) -> Result<String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc_nofollow())
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.mode() & 0o077 == 0,
        "{} must be a regular file readable only by you (chmod 600)",
        path.display()
    );
    let mut secret = String::new();
    file.read_to_string(&mut secret)?;
    Ok(secret)
}

fn save_secret(dir: &Path, secret: &str) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc_nofollow())
        .open(dir.join(SECRET))?;
    // `mode` only applies on creation; an older file may have looser permissions.
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    file.write_all(secret.as_bytes())?;
    Ok(())
}

fn choose_method(service: &str) -> Result<&'static str> {
    ensure!(
        std::io::stdin().is_terminal(),
        "not a terminal: pass --method login|token|key"
    );
    println!("How should {service} sign in?");
    println!("  1) Browser login (the CLI's own login)");
    if service == "claude" {
        println!("  2) Subscription token (claude setup-token, long-lived, no browser later)");
    }
    println!("  3) API key (pay per use)");
    print!("Choice [1]: ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(match line.trim() {
        "" | "1" => "login",
        "2" if service == "claude" => "token",
        "3" => "key",
        other => bail!("invalid choice {other:?}"),
    })
}

fn home() -> Result<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

fn config_root() -> Result<PathBuf> {
    roomia_core::quota::config_root().context("HOME is not set")
}

fn store() -> Result<PathBuf> {
    Ok(config_root()?.join("accounts.json"))
}

fn load() -> Result<Map<String, Value>> {
    match fs::read_to_string(store()?) {
        Ok(text) => match serde_json::from_str(&text).context("accounts.json is not valid JSON")? {
            Value::Object(map) => Ok(map),
            _ => bail!("accounts.json must be an object"),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(error) => Err(error.into()),
    }
}

fn save(map: &Map<String, Value>) -> Result<()> {
    let path = store()?;
    let parent = path.parent().context("no config directory")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, serde_json::to_string_pretty(map)? + "\n")?;
    fs::rename(temp, path)?;
    Ok(())
}

pub fn all() -> Vec<Account> {
    load()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(name, value)| decode(name, &value))
        .collect()
}

fn decode(name: String, value: &Value) -> Option<Account> {
    Some(Account {
        name,
        service: value["service"].as_str()?.to_owned(),
        dir: PathBuf::from(value["dir"].as_str()?),
        auth: value["auth"].as_str().unwrap_or("login").to_owned(),
        scoped: value["scoped"].as_bool().unwrap_or(false),
    })
}

/// Like `resolve`, but a corrupt accounts file is an error instead of "no such account".
pub fn find(name: &str) -> Result<Option<Account>> {
    load()?
        .get(name)
        .map(|value| decode(name.into(), value).with_context(|| format!("invalid account {name}")))
        .transpose()
}

/// Variables inherited from the parent that could override this account's sign-in.
#[cfg(test)]
pub fn env_remove(account: &Account) -> Vec<String> {
    let set = account.env().unwrap_or_default();
    AUTH_VARS
        .iter()
        .copied()
        .filter(|name| !set.iter().any(|(key, _)| key == name))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
fn resolve(name: &str) -> Option<Account> {
    all().into_iter().find(|account| account.name == name)
}

fn check_service(service: &str) -> Result<()> {
    match service {
        "claude" | "codex" => Ok(()),
        "agy" => bail!("{}", roomia_core::route::AGY_INSTANCE_NOTICE),
        other => bail!("accounts are supported for claude and codex, not {other}"),
    }
}

fn check_dir(dir: &Path) -> Result<()> {
    let home = home()?;
    let real = |path: PathBuf| fs::canonicalize(&path).unwrap_or(path);
    let absolute = std::path::absolute(dir)?;
    let dir = absolute
        .ancestors()
        .find_map(|parent| {
            parent
                .canonicalize()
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
        && !matches!(
            name,
            "claude" | "codex" | "agy" | "opencode" | "copilot" | "local"
        )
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

fn have_token() -> Result<bool> {
    ensure!(
        std::io::stdin().is_terminal(),
        "a token must be typed in a terminal"
    );
    print!("Do you already have a token (sk-ant-oat...)? [Y/n] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(!matches!(line.trim(), "n" | "N" | "no"))
}

fn login_cmd_token(dir: &Path) -> Command {
    let program = env::var("ROOMIA_ACCOUNT_CLI_CLAUDE").unwrap_or_else(|_| "claude".into());
    let mut cmd = Command::new(program);
    cmd.arg("setup-token").env("CLAUDE_CONFIG_DIR", dir);
    for variable in AUTH_VARS {
        cmd.env_remove(variable);
    }
    cmd
}

fn login_command(account: &Account, dir: PathBuf) -> Command {
    let service = account.service.to_uppercase();
    let program = env::var(format!("ROOMIA_ACCOUNT_CLI_{service}"))
        .unwrap_or_else(|_| account.service.clone());
    let mut cmd = Command::new(program);
    match account.service.as_str() {
        "codex" => cmd.arg("login"),
        _ => cmd.args(["auth", "login"]),
    };
    // Login runs with the directory only; never with a stored secret.
    roomia_core::adapter::Config {
        config_dir: Some(dir),
        env_remove: AUTH_VARS.iter().map(|key| (*key).into()).collect(),
        ..Default::default()
    }
    .env_args(&mut cmd, &account.service);
    cmd
}

pub fn login(name: &str) -> Result<()> {
    let account = find(name)?.with_context(|| format!("no account named {name}"))?;
    login_account(&account)
}

pub fn login_account(account: &Account) -> Result<()> {
    let name = &account.name;
    let dir = resolve_config_dir(Path::new("."), &account.dir)?;
    if account.service != "opencode" {
        check_service(&account.service)?;
    }
    match account.auth.as_str() {
        "login" => {}
        "token" => {
            if account.service == "claude" && !have_token()? {
                println!(
                    "Generate a token (copy it from the output), then paste it below. If the \
                     browser opens on the wrong account, open the printed URL in a private window."
                );
                let _ = login_cmd_token(&dir).status();
            }
            save_secret(&dir, &read_secret("Paste the token (hidden): ")?)?;
            return Ok(());
        }
        _ => {
            save_secret(&dir, &read_secret("Paste the API key (hidden): ")?)?;
            return Ok(());
        }
    }
    println!(
        "The login opens your default browser, which may be signed in to another account. If it \
         is the wrong one, copy the URL printed below into a private window (or another browser \
         profile) and sign in with the account you want."
    );
    let status = login_command(account, dir)
        .status()
        .with_context(|| format!("could not start the {} CLI", account.service))?;
    ensure!(
        status.success(),
        "login did not finish; run `roomia account login {name}` to retry"
    );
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
    login_account(account)
}

pub fn scope(name: &str) -> Result<()> {
    let mut map = load()?;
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
    let mut map = load()?;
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
        Some(m @ ("login" | "token" | "key")) => m,
        Some(other) => bail!("unknown method {other}: use login, token or key"),
        None if skip_login => "login",
        None => choose_method(service)?,
    };
    ensure!(
        auth != "token" || service == "claude",
        "subscription tokens exist only for claude; use login or key"
    );
    confirm(yes)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    if service == "claude" && !dir.join("settings.json").exists() {
        fs::write(dir.join("settings.json"), CLAUDE_SETTINGS)?;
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
        login(&name)?;
    }
    Ok(name)
}

pub fn link(name: &str, service: &str, dir: &Path, yes: bool) -> Result<()> {
    check_service(service)?;
    ensure!(valid_name(name), "invalid account name {name}");
    ensure!(dir.is_dir(), "{} is not a directory", dir.display());
    check_dir(dir)?;
    let mut map = load()?;
    ensure!(!map.contains_key(name), "account {name} already exists");
    confirm(yes)?;
    map.insert(
        name.into(),
        json!({"service": service, "dir": fs::canonicalize(dir)?, "auth": "login"}),
    );
    save(&map)
}

pub fn remove(name: &str) -> Result<()> {
    let mut map = load()?;
    let entry = map
        .remove(name)
        .with_context(|| format!("no account named {name}"))?;
    save(&map)?;
    let own = config_root()?.join("accounts");
    if let Some(dir) = entry["dir"].as_str().map(PathBuf::from)
        && let (Ok(dir), Ok(own)) = (fs::canonicalize(&dir), fs::canonicalize(&own))
        && dir.starts_with(&own)
        && dir != own
    {
        fs::remove_dir_all(&dir)?;
    }
    println!("removed {name}");
    Ok(())
}

pub fn list(json_output: bool) -> Result<()> {
    let accounts = all();
    if json_output {
        println!("{}", json_list(&accounts)?);
        return Ok(());
    }
    if accounts.is_empty() {
        println!("no extra accounts. Add one with: roomia account add claude");
    }
    for account in accounts {
        println!(
            "{:<12} {:<8} {:<6} {}",
            account.name,
            account.service,
            account.auth,
            account.dir.display()
        );
    }
    Ok(())
}

fn json_list(accounts: &[Account]) -> Result<String> {
    let entries = accounts
        .iter()
        .map(|account| {
            json!({
                "name": account.name,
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
    use std::sync::Mutex;

    static ENV: Mutex<()> = Mutex::new(());

    fn with_home(test: impl FnOnce(&Path)) {
        let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        // SAFETY: the mutex serialises every test that touches the environment.
        unsafe {
            env::set_var("HOME", home.path());
            env::set_var("XDG_CONFIG_HOME", home.path().join(".config"));
        }
        test(home.path());
    }

    #[test]
    fn add_creates_private_dir_and_runs_login_with_isolated_env() {
        with_home(|home| {
            let out = home.join("login.txt");
            let fake = home.join("fake-claude");
            fs::write(
                &fake,
                format!(
                    "#!/bin/sh\necho \"$CLAUDE_CONFIG_DIR $@\" > {}\n",
                    out.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            unsafe { env::set_var("ROOMIA_ACCOUNT_CLI_CLAUDE", &fake) };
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
            assert!(line.starts_with(&account.dir.display().to_string()));
            assert!(line.contains("auth login"));
            assert_eq!(account.env().unwrap()[0].0, "CLAUDE_CONFIG_DIR");
            assert_eq!(
                add("claude", None, Some("login"), true, true, None).unwrap(),
                "claude3"
            );
            remove("claude2").unwrap();
            assert!(resolve("claude2").is_none() && !account.dir.exists());
            assert_eq!(env::var_os("CLAUDE_CONFIG_DIR"), inherited);
        });
    }

    #[test]
    fn token_account_passes_secret_only_in_env() {
        with_home(|_| {
            let name = add("claude", None, Some("token"), true, true, None).unwrap();
            let account = resolve(&name).unwrap();
            assert!(account.env().is_err(), "no secret saved yet");
            save_secret(&account.dir, "tok-123\n").unwrap();
            let env = account.env().unwrap();
            assert!(env.contains(&("CLAUDE_CODE_OAUTH_TOKEN".into(), "tok-123".into())));
            let mode = fs::metadata(account.dir.join(SECRET))
                .unwrap()
                .permissions();
            assert_eq!(
                std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
                0o600
            );
            assert!(
                !fs::read_to_string(store().unwrap())
                    .unwrap()
                    .contains("tok-123")
            );
            assert!(add("codex", None, Some("token"), true, true, None).is_err());
        });
    }

    #[test]
    fn rejects_loose_or_linked_secret_and_clears_inherited_keys() {
        with_home(|home| {
            let name = add("claude", None, Some("key"), true, true, None).unwrap();
            let account = resolve(&name).unwrap();
            save_secret(&account.dir, "k").unwrap();
            let path = account.dir.join(SECRET);
            fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644))
                .unwrap();
            assert!(
                account.env().is_err(),
                "world-readable secret must be refused"
            );
            save_secret(&account.dir, "k").unwrap();
            assert!(account.env().is_ok(), "saving repairs the mode");
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(home.join("elsewhere"), &path).unwrap();
            assert!(
                save_secret(&account.dir, "k").is_err(),
                "symlink is not followed"
            );
            let login = add("claude", None, Some("login"), true, true, None).unwrap();
            let removed = env_remove(&resolve(&login).unwrap());
            assert!(removed.contains(&"ANTHROPIC_API_KEY".to_string()));
            fs::remove_file(&path).unwrap();
            save_secret(&account.dir, "k").unwrap();
            let keyed = env_remove(&account);
            assert!(!keyed.contains(&"ANTHROPIC_API_KEY".to_string()));
        });
    }

    #[test]
    fn refuses_agy_and_main_logins() {
        with_home(|home| {
            let error = add("agy", None, None, true, true, None)
                .unwrap_err()
                .to_string();
            assert!(error.contains("Only one agy instance is allowed"));
            fs::create_dir_all(home.join(".claude")).unwrap();
            assert!(link("main2", "claude", &home.join(".claude"), true).is_err());
            assert!(add("claude", Some("auto"), Some("login"), true, true, None).is_err());
        });
    }

    #[test]
    fn json_list_contains_public_fields_only() {
        let dir = tempfile::tempdir().unwrap();
        let account_dir = dir.path().join("account");
        fs::create_dir(&account_dir).unwrap();
        fs::write(account_dir.join(SECRET), "never-print-this-secret").unwrap();
        let account = Account {
            name: "claude2".into(),
            service: "claude".into(),
            dir: account_dir.clone(),
            auth: "key".into(),
            scoped: false,
        };

        let output = json_list(&[account]).unwrap();
        let value: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(
            value,
            json!([{
                "name": "claude2",
                "service": "claude",
                "auth": "key",
                "dir": account_dir.display().to_string(),
            }])
        );
        assert!(!output.contains("never-print-this-secret"));
    }
}

//! Extra accounts for the same service: `claude2`, `codex2`, ...
//!
//! An account is a name, a service and a config directory. roomia only points the child process at that
//! directory (CLAUDE_CONFIG_DIR / CODEX_HOME); it never opens the credential files inside it.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};
use std::{
    env, fs,
    io::{IsTerminal, Write},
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
}

impl Account {
    pub fn env(&self) -> Vec<(String, String)> {
        let key = match self.service.as_str() {
            "codex" => "CODEX_HOME",
            _ => "CLAUDE_CONFIG_DIR",
        };
        vec![(key.into(), self.dir.display().to_string())]
    }
}

fn home() -> Result<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

fn config_root() -> Result<PathBuf> {
    Ok(match env::var_os("XDG_CONFIG_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => home()?.join(".config"),
    }
    .join("roomia"))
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
        .filter_map(|(name, value)| {
            Some(Account {
                name,
                service: value["service"].as_str()?.to_owned(),
                dir: PathBuf::from(value["dir"].as_str()?),
            })
        })
        .collect()
}

pub fn resolve(name: &str) -> Option<Account> {
    all().into_iter().find(|account| account.name == name)
}

fn check_service(service: &str) -> Result<()> {
    match service {
        "claude" | "codex" => Ok(()),
        "agy" => bail!(
            "Only one agy instance is allowed: Google's Antigravity terms prohibit pooling \
             accounts or quota, so roomia does not create a second one."
        ),
        other => bail!("accounts are supported for claude and codex, not {other}"),
    }
}

fn check_dir(dir: &Path) -> Result<()> {
    let home = home()?;
    let real = |path: PathBuf| fs::canonicalize(&path).unwrap_or(path);
    let dir = real(dir.to_path_buf());
    for own in [".claude", ".codex"] {
        ensure!(
            dir != real(home.join(own)),
            "{} is your main login; give the new account its own directory",
            home.join(own).display()
        );
    }
    Ok(())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !matches!(
            name,
            "auto" | "claude" | "codex" | "agy" | "opencode" | "local"
        )
}

fn next_name(service: &str, taken: &Map<String, Value>) -> String {
    (2..)
        .map(|n| format!("{service}{n}"))
        .find(|name| !taken.contains_key(name))
        .expect("an unused name exists")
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

fn login_command(account: &Account) -> Command {
    let service = account.service.to_uppercase();
    let program = env::var(format!("ROOMIA_ACCOUNT_CLI_{service}"))
        .unwrap_or_else(|_| account.service.clone());
    let mut cmd = Command::new(program);
    match account.service.as_str() {
        "codex" => cmd.arg("login"),
        _ => cmd.args(["auth", "login"]),
    };
    for (key, value) in account.env() {
        cmd.env(key, value);
    }
    cmd
}

pub fn login(name: &str) -> Result<()> {
    let account = resolve(name).with_context(|| format!("no account named {name}"))?;
    let status = login_command(&account)
        .status()
        .with_context(|| format!("could not start the {} CLI", account.service))?;
    ensure!(
        status.success(),
        "login did not finish; run `roomia account login {name}` to retry"
    );
    Ok(())
}

pub fn add(service: &str, name: Option<&str>, yes: bool, skip_login: bool) -> Result<String> {
    check_service(service)?;
    let mut map = load()?;
    let name = name.map_or_else(|| next_name(service, &map), str::to_owned);
    ensure!(
        valid_name(&name),
        "invalid account name {name}: use lowercase letters, digits and -"
    );
    ensure!(!map.contains_key(&name), "account {name} already exists");
    let dir = config_root()?.join("accounts").join(&name);
    check_dir(&dir)?;
    confirm(yes)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    map.insert(name.clone(), json!({"service": service, "dir": dir}));
    save(&map)?;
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
        json!({"service": service, "dir": fs::canonicalize(dir)?}),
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
        && dir.starts_with(&own)
    {
        fs::remove_dir_all(&dir)?;
    }
    println!("removed {name}");
    Ok(())
}

pub fn list() -> Result<()> {
    let accounts = all();
    if accounts.is_empty() {
        println!("no extra accounts. Add one with: roomia account add claude");
    }
    for account in accounts {
        println!(
            "{:<12} {:<8} {}",
            account.name,
            account.service,
            account.dir.display()
        );
    }
    Ok(())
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
            let name = add("claude", None, true, false).unwrap();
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
            assert_eq!(account.env()[0].0, "CLAUDE_CONFIG_DIR");
            assert_eq!(add("claude", None, true, true).unwrap(), "claude3");
            remove("claude2").unwrap();
            assert!(resolve("claude2").is_none() && !account.dir.exists());
            assert!(std::env::var_os("CLAUDE_CONFIG_DIR").is_none());
        });
    }

    #[test]
    fn refuses_agy_and_main_logins() {
        with_home(|home| {
            let error = add("agy", None, true, true).unwrap_err().to_string();
            assert!(error.contains("Only one agy instance is allowed"));
            fs::create_dir_all(home.join(".claude")).unwrap();
            assert!(link("main2", "claude", &home.join(".claude"), true).is_err());
            assert!(add("claude", Some("auto"), true, true).is_err());
        });
    }
}

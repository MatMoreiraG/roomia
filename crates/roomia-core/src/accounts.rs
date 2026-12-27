//! Read the account registry and identify accounts by their configured directories.

use anyhow::{Context, Result, bail, ensure};
use roomia_platform::fs::open_nofollow;
use serde_json::{Map, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
};

use crate::{names::Names, profile::AccountDir};

/// One registered account: its service, config directory, how it signs in, its aliases and its
/// preference order.
pub struct Account {
    pub name: String,
    pub service: String,
    pub dir: PathBuf,
    /// "login" (the CLI's own login), the only one a new account gets. Older entries may say
    /// "token" or "key": those accounts keep signing in with the one saved in their folder.
    pub auth: String,
    pub scoped: bool,
    /// Other config directories signed in to the same subscription, such as the one an
    /// interactive session uses (`roomia account alias`).
    pub aliases: Vec<PathBuf>,
    /// The user's preference among accounts of the service, after the primary (lower first).
    pub order: Option<u64>,
}

/// The CLIs `roomia lead` can start, by their built-in agent name. A built-in name leads as that
/// CLI's primary; a registered account of one of these services leads in its own directory.
pub const LEAD_SERVICES: [&str; 6] = ["claude", "codex", "opencode", "copilot", "agy", "devin"];

/// Provider sign-in variables (subscription tokens, API keys, and the gateway and headers they go
/// to) that roomia removes where a session of another account must not hand on its sign-in: the
/// leader it starts and an account's login.
pub const AUTH_VARS: &[&str] = &[
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    // Where a session sends its requests and with which headers: another account's gateway.
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_BASE_URL",
    "OPENAI_BASE_URL",
];

fn config_root() -> Result<PathBuf> {
    crate::quota::config_root().context("HOME is not set")
}

/// The path of the account registry, accounts.json in the roomia config folder.
pub fn store() -> Result<PathBuf> {
    Ok(config_root()?.join("accounts.json"))
}

/// The registry as a JSON object keyed by account id, empty when the file does not exist yet.
pub fn raw() -> Result<Map<String, Value>> {
    raw_in(&store()?)
}

fn raw_in(path: &Path) -> Result<Map<String, Value>> {
    match fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str(&text).context("accounts.json is not valid JSON")? {
            Value::Object(map) => Ok(map),
            _ => bail!("accounts.json must be an object"),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(error) => Err(error.into()),
    }
}

/// The file in an account's folder where older roomia versions saved a pasted token or API key.
/// roomia only ever reads it: nothing here creates, changes or deletes it.
const SAVED_SECRET: &str = ".roomia-secret";

/// Opens the saved file in the account folder `dir` for reading only, refusing a symlink.
fn open_saved_login(dir: &Path) -> std::io::Result<File> {
    open_nofollow(&dir.join(SAVED_SECRET), OpenOptions::new().read(true))
}

/// The sign-in variables, for the child process only, of an account set up earlier with a saved
/// token or key. Any other account gives none, and its folder is not looked at. The value goes
/// nowhere else: no error names it.
pub fn saved_login_env(account: &Account) -> Result<Vec<(String, String)>> {
    let variables = account.saved_login_vars();
    if variables.is_empty() {
        return Ok(Vec::new());
    }
    let secret = read_saved_secret(account)?;
    Ok(variables
        .iter()
        .map(|&variable| (variable.to_owned(), secret.clone()))
        .collect())
}

/// Whether the account's saved token or key passes the checks a call makes of it. The value is
/// dropped here.
pub(crate) fn saved_secret_usable(account: &Account) -> bool {
    read_saved_secret(account).is_ok()
}

/// The account's saved token or key, from a regular private file that is not empty.
fn read_saved_secret(account: &Account) -> Result<String> {
    let (name, auth) = (&account.name, &account.auth);
    let mut file = open_saved_login(&account.dir).with_context(|| {
        format!(
            "could not open the saved {auth} of account {name}; run `roomia account login {name}` \
             to sign it in with its CLI's own login"
        )
    })?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && roomia_platform::fs::is_private(&meta),
        "the saved {auth} of account {name} must be a regular file readable only by you (chmod 600)"
    );
    let mut secret = String::new();
    file.read_to_string(&mut secret)
        .with_context(|| format!("could not read the saved {auth} of account {name}"))?;
    let secret = secret.trim();
    ensure!(
        !secret.is_empty(),
        "the saved {auth} of account {name} is empty"
    );
    Ok(secret.to_owned())
}

/// Every registered account. A corrupt or unreadable accounts.json gives none, with a warning
/// on stderr (once per run) naming the file, so a broken registry is never silent; [`find`]
/// returns the error itself.
pub fn all() -> Vec<Account> {
    let path = match store() {
        Ok(path) => path,
        Err(_) => return Vec::new(),
    };
    all_in(&path)
}

fn all_in(path: &Path) -> Vec<Account> {
    match raw_in(path) {
        Ok(map) => map
            .into_iter()
            .filter_map(|(name, value)| decode(name, &value))
            .collect(),
        Err(error) => {
            crate::room::warn_corrupt(
                path,
                None,
                &format!("{error:#}; every registered account is left out until it is fixed"),
            );
            Vec::new()
        }
    }
}

/// Builds an account from one registry entry, or None when its service or directory is missing.
pub fn decode(name: String, value: &Value) -> Option<Account> {
    Some(Account {
        name,
        service: value["service"].as_str()?.to_owned(),
        dir: PathBuf::from(value["dir"].as_str()?),
        auth: value["auth"].as_str().unwrap_or("login").to_owned(),
        scoped: value["scoped"].as_bool().unwrap_or(false),
        aliases: value["aliases"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(PathBuf::from)
            .collect(),
        order: value["order"].as_u64(),
    })
}

/// Like `resolve`, but a corrupt accounts file is an error instead of "no such account". `name` is
/// the account's id or the name the user gave it (`roomia account rename`).
pub fn find(name: &str) -> Result<Option<Account>> {
    let names = Names::load();
    let id = names.id(name);
    raw()?
        .get(id)
        .map(|value| decode(id.into(), value).with_context(|| format!("invalid account {name}")))
        .transpose()
}

/// The resolved path, or the path as given when it cannot be resolved.
pub fn canonical(path: &Path) -> PathBuf {
    roomia_platform::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// `~/.claude-NAME` or `~/.codex-NAME`: by convention, the interactive config directory of account
/// NAME (the one a `claude2` launcher script uses), kept apart from the directory jobs use.
pub fn conventional_dir(service: &str, name: &str) -> Option<PathBuf> {
    roomia_platform::dirs::home().map(|home| home.join(format!(".{service}-{name}")))
}

impl Account {
    /// The variables its CLI takes the account's saved token or key from; none for an account
    /// that signs in with the CLI's own login.
    fn saved_login_vars(&self) -> &'static [&'static str] {
        match (self.service.as_str(), self.auth.as_str()) {
            ("claude", "token") => &["CLAUDE_CODE_OAUTH_TOKEN"],
            ("claude", "key") => &["ANTHROPIC_API_KEY"],
            ("codex", "key") => &["OPENAI_API_KEY", "CODEX_API_KEY"],
            _ => &[],
        }
    }

    /// Whether the account was set up earlier with a saved token or key and still signs in with it.
    pub fn has_saved_login(&self) -> bool {
        !self.saved_login_vars().is_empty()
    }

    /// Every config directory that signs in to this account: its own, its aliases and the
    /// conventional `~/.SERVICE-NAME`. Identity comes from where a session runs, never from
    /// the credentials inside.
    pub fn session_dirs(&self) -> Vec<PathBuf> {
        let names = Names::load();
        let shown = names.show(&self.name);
        std::iter::once(self.dir.clone())
            .chain(self.aliases.iter().cloned())
            .chain(conventional_dir(&self.service, &self.name))
            .chain(
                (shown != self.name)
                    .then(|| conventional_dir(&self.service, shown))
                    .flatten(),
            )
            .map(|dir| canonical(&dir))
            .collect()
    }

    /// The directory `roomia lead` runs an interactive session in: the first alias, else the
    /// conventional one. Never the directory jobs use.
    pub fn interactive_dir(&self) -> Option<PathBuf> {
        self.aliases
            .first()
            .cloned()
            .or_else(|| conventional_dir(&self.service, &self.name))
    }
}

/// The registered account of `service` that a session running from `dir` signs in to: an exact
/// match of the account's own directory first, then an alias or the conventional directory.
pub fn owner(service: &str, dir: &Path) -> Option<Account> {
    let dir = canonical(dir);
    let accounts: Vec<_> = all()
        .into_iter()
        .filter(|account| account.service == service)
        .collect();
    let exact = accounts
        .iter()
        .position(|account| canonical(&account.dir) == dir);
    let index = exact.or_else(|| {
        accounts
            .iter()
            .position(|account| account.session_dirs().contains(&dir))
    })?;
    accounts.into_iter().nth(index)
}

/// Account names of `service` in the user's preference order: the primary (the built-in agent,
/// named after the service) first, then registered accounts by `order`, then by name.
pub fn preference(service: &str) -> Vec<String> {
    let mut accounts: Vec<_> = all()
        .into_iter()
        .filter(|account| account.service == service)
        .collect();
    accounts.sort_by(|a, b| {
        (a.order.unwrap_or(u64::MAX), &a.name).cmp(&(b.order.unwrap_or(u64::MAX), &b.name))
    });
    std::iter::once(service.to_owned())
        .chain(accounts.into_iter().map(|account| account.name))
        .collect()
}

/// The registered account `agent` names, by its id.
pub fn account_dir(agent: &str) -> Result<Option<AccountDir>> {
    Ok(find(agent)?
        .filter(|account| account.name == agent)
        .map(|account| AccountDir {
            service: account.service,
            dir: account.dir,
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// W7: a corrupt registry is an error for `raw_in` and a warned, empty list for `all_in`,
    /// while a valid one still lists its accounts.
    #[test]
    fn a_corrupt_registry_is_reported_not_read_as_empty() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("accounts.json");
        assert!(all_in(&path).is_empty());
        fs::write(&path, "{ not json")?;
        let error = raw_in(&path).err().context("corrupt file must fail")?;
        assert!(format!("{error:#}").contains("not valid JSON"), "{error:#}");
        assert!(all_in(&path).is_empty());
        fs::write(&path, r#"{"claude2": {"service": "claude", "dir": "/x"}}"#)?;
        let accounts = all_in(&path);
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].name, "claude2");
        Ok(())
    }

    const VALUE: &str = "sk-fake-saved-value";

    fn account(dir: &Path, service: &str, auth: &str) -> Account {
        Account {
            name: "work".into(),
            service: service.into(),
            dir: dir.to_owned(),
            auth: auth.into(),
            scoped: false,
            aliases: Vec::new(),
            order: None,
        }
    }

    /// #340: an account set up earlier keeps its saved token or key, and the file stays; a login
    /// account never reads one, even when it is there.
    #[test]
    fn only_an_account_with_a_saved_token_or_key_reads_the_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join(SAVED_SECRET);
        roomia_platform::fs::write_private(&file, format!("{VALUE}\n").as_bytes())?;
        let cases: [(&str, &str, &[&str]); 5] = [
            ("claude", "token", &["CLAUDE_CODE_OAUTH_TOKEN"]),
            ("claude", "key", &["ANTHROPIC_API_KEY"]),
            ("codex", "key", &["OPENAI_API_KEY", "CODEX_API_KEY"]),
            ("claude", "login", &[]),
            ("codex", "login", &[]),
        ];
        for (service, auth, variables) in cases {
            let account = account(dir.path(), service, auth);
            let expected: Vec<_> = variables
                .iter()
                .map(|&variable| (variable.to_owned(), VALUE.to_owned()))
                .collect();
            assert_eq!(saved_login_env(&account)?, expected, "{service} {auth}");
            assert_eq!(account.has_saved_login(), !variables.is_empty());
        }
        assert_eq!(fs::read_to_string(&file)?, format!("{VALUE}\n"));
        // A login account does not even look: a file that cannot be read is no error.
        fs::remove_file(&file)?;
        fs::create_dir(&file)?;
        assert!(saved_login_env(&account(dir.path(), "claude", "login"))?.is_empty());
        assert!(saved_login_env(&account(dir.path(), "claude", "key")).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_or_shared_saved_file_is_refused_without_its_value() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join(SAVED_SECRET);
        let account = account(dir.path(), "claude", "key");
        let refused = || {
            let error = format!("{:#}", saved_login_env(&account).unwrap_err());
            assert!(error.contains("account work"), "{error}");
            assert!(!error.contains(VALUE), "{error}");
        };
        refused(); // no file
        let other = dir.path().join("other");
        roomia_platform::fs::write_private(&other, VALUE.as_bytes())?;
        std::os::unix::fs::symlink(&other, &file)?;
        refused();
        assert_eq!(fs::read_to_string(&other)?, VALUE);
        fs::remove_file(&file)?;
        roomia_platform::fs::write_private(&file, VALUE.as_bytes())?;
        roomia_platform::fs::set_mode(&file, 0o644)?;
        refused();
        roomia_platform::fs::write_private(&file, b" \n")?;
        refused();
        Ok(())
    }
}

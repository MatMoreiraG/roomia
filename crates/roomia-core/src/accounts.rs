//! Read the account registry and identify accounts by their configured directories.

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{names::Names, profile::AccountDir};

/// One registered account: its service, config directory, how it signs in, its aliases and its
/// preference order.
pub struct Account {
    pub name: String,
    pub service: String,
    pub dir: PathBuf,
    /// "login" (the CLI's own login). Older entries may say "token" or "key": those accounts
    /// must sign in again, since roomia no longer reads or keeps a pasted token or key.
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

/// Every registered account. A corrupt or unreadable accounts.json gives none, with a warning
/// on stderr (once per run) naming the file, so a broken registry is never silent; [`find`]
/// returns the error itself.
/// Delete, unread, the file where older roomia versions kept a pasted token or API key in an
/// account's folder. roomia no longer reads or keeps one; a symlink there is removed, not
/// followed.
pub fn drop_old_secret(dir: &Path) -> std::io::Result<()> {
    const OLD_SECRET: &str = ".roomia-secret";
    match fs::remove_file(dir.join(OLD_SECRET)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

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
}

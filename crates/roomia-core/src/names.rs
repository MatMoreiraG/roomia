//! Account names the user chose, once for every room (`~/.config/roomia/names.json`).
//!
//! Every account keeps a stable id: the built-in agent's name for the primary (`claude`, `codex`)
//! and the registered name for the others (`claude2`). Jobs, `costs.log`, session maps and room
//! settings record that id. A name is only what roomia shows and what it accepts in place of the
//! id, so renaming never touches history. A name does not change with the role: the leader keeps
//! its own name and only gets a mark.

use std::{collections::BTreeMap, fs, path::PathBuf};

use anyhow::{Context, Result, ensure};

use crate::{quota::config_root, route::valid_agent_name};

/// Id to name, for the ids that were renamed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Names(BTreeMap<String, String>);

fn store() -> Option<PathBuf> {
    config_root().map(|root| root.join("names.json"))
}

/// Where the names are stored, when a config folder exists.
pub fn path() -> Option<PathBuf> {
    store()
}

impl Names {
    /// The user's names; an unreadable file counts as no names, so output never fails on it.
    pub fn load() -> Self {
        store()
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .map(Self)
            .unwrap_or_default()
    }

    pub fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        Self(
            pairs
                .into_iter()
                .map(|(id, name)| (id.to_owned(), name.to_owned()))
                .collect(),
        )
    }

    /// The name to show for account or agent `id`.
    pub fn show<'a>(&'a self, id: &'a str) -> &'a str {
        self.0.get(id).map_or(id, String::as_str)
    }

    /// The id behind `name`, which may already be an id.
    pub fn id<'a>(&'a self, name: &'a str) -> &'a str {
        self.0
            .iter()
            .find(|(_, shown)| *shown == name)
            .map_or(name, |(id, _)| id.as_str())
    }

    /// Whether `name` is shown for some other account.
    pub fn taken(&self, name: &str) -> bool {
        self.0.values().any(|shown| shown == name)
    }
}

/// Show account `id` as `name` in every room. `ids` are every known id; `name` may not be one of
/// them (other than `id` itself) nor another account's name. Naming an account by its own id
/// removes the entry.
pub fn rename(id: &str, name: &str, ids: &[String]) -> Result<()> {
    ensure!(
        valid_agent_name(name),
        "{name:?} is not a valid name: use lowercase letters, digits and -, at most 32"
    );
    ensure!(
        ids.iter().any(|known| known == id),
        "no account {id}; see roomia account list"
    );
    ensure!(
        name == id || !ids.iter().any(|known| known == name),
        "{name} is already an account id"
    );
    let path = store().context("HOME is not set")?;
    let mut names = Names::load();
    ensure!(
        names.0.get(id).is_some_and(|shown| shown == name) || !names.taken(name),
        "{name} is already the name of account {}",
        names.id(name)
    );
    if name == id {
        names.0.remove(id);
    } else {
        names.0.insert(id.to_owned(), name.to_owned());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::room::atomic_write(
        &path,
        (serde_json::to_string_pretty(&names.0)? + "\n").as_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_names_and_maps_them_back_to_ids() {
        let names = Names::from_pairs([("claude", "mat"), ("claude2", "work")]);
        assert_eq!(names.show("claude"), "mat");
        assert_eq!(names.show("codex"), "codex");
        assert_eq!(names.id("work"), "claude2");
        assert_eq!(names.id("claude2"), "claude2");
        assert_eq!(names.id("other"), "other");
        assert!(names.taken("mat") && !names.taken("claude"));
    }
}

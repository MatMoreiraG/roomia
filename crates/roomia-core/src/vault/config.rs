//! The [vault] settings read from room.toml.

use super::Vault;
use anyhow::{Context, Result, ensure};

const MIN_COVERAGE: &str = "min_coverage";
const REPORT: &str = "report";
const GARDEN_DAILY_TOKENS: &str = "garden_daily_tokens";
const CRITICAL_PATHS: &str = "critical_paths";
const WIKI: &str = "wiki";
const WIKI_AUTO_UPDATE: &str = "wiki_auto_update";
const WIKI_AGENT: &str = "wiki_agent";

impl Vault {
    pub(crate) const SETTINGS_TABLE: &str = "vault";

    /// Checks the vault keys when validating a profile's room settings.
    pub(crate) fn validate_settings(root: &toml::Table) -> Result<()> {
        if let Some(value) = root.get(Self::SETTINGS_TABLE) {
            let vault = value.as_table().context("vault must be a table")?;
            for key in vault.keys() {
                ensure!(
                    matches!(
                        key.as_str(),
                        MIN_COVERAGE
                            | REPORT
                            | GARDEN_DAILY_TOKENS
                            | CRITICAL_PATHS
                            | WIKI
                            | WIKI_AUTO_UPDATE
                            | WIKI_AGENT
                    ),
                    "unknown setting vault.{key}"
                );
            }
        }
        Ok(())
    }

    /// The `[vault]` table of `<room>/room.toml`; `None` when the file or table is missing or
    /// unreadable.
    fn settings(&self) -> Option<toml::Table> {
        let room = self.root.parent().unwrap_or(&self.root);
        let text = std::fs::read_to_string(room.join("room.toml")).ok()?;
        let mut table = toml::from_str::<toml::Table>(&text).ok()?;
        match table.remove(Self::SETTINGS_TABLE)? {
            toml::Value::Table(vault) => Some(vault),
            _ => None,
        }
    }

    /// The covered share `roomia vault coverage --strict` demands: `[vault] min_coverage` in
    /// `<room>/room.toml`, 0.95 when unset, unreadable or outside 0.0 to 1.0.
    pub fn min_coverage(&self) -> f64 {
        self.settings()
            .and_then(|vault| vault.get(MIN_COVERAGE)?.as_float())
            .filter(|min| (0.0..=1.0).contains(min))
            .unwrap_or(0.95)
    }

    /// `[vault] report` in `<room>/room.toml`: whether a job's final reply is its report (the
    /// report suffix replaces the reply footer). True when unset, unreadable or not a boolean.
    pub fn report(&self) -> bool {
        self.settings()
            .and_then(|vault| vault.get(REPORT)?.as_bool())
            .unwrap_or(true)
    }

    /// `[vault] wiki` in `<room>/room.toml`: whether the room has the wiki, the pages written
    /// for its user. Memory (notes, claims, facts given to agents) does not depend on it. True
    /// when unset, unreadable or not a boolean.
    pub fn wiki(&self) -> bool {
        self.settings()
            .and_then(|vault| vault.get(WIKI)?.as_bool())
            .unwrap_or(true)
    }

    /// `[vault] wiki_auto_update` in `<room>/room.toml`: whether each landed job refreshes the
    /// wiki pages of the parts it changed. False when unset, unreadable or not a boolean, because
    /// it spends quota.
    pub fn wiki_auto_update(&self) -> bool {
        self.settings()
            .and_then(|vault| vault.get(WIKI_AUTO_UPDATE)?.as_bool())
            .unwrap_or(false)
    }

    /// `[vault] wiki_agent` in `<room>/room.toml`: the agent chosen for the room's wiki. `None`
    /// when unset, unreadable, not a string or blank.
    pub fn wiki_agent(&self) -> Option<String> {
        self.settings().and_then(|vault| {
            let name = vault.get(WIKI_AGENT)?.as_str()?.trim();
            (!name.is_empty()).then(|| name.to_owned())
        })
    }

    /// `[vault] garden_daily_tokens` in `<room>/room.toml`: the tokens garden jobs may spend in
    /// one local day ([`super::garden::DEFAULT_DAILY_TOKENS`] when unset, unreadable or not a
    /// whole number of at least 0; 0 stops gardening).
    pub fn garden_daily_tokens(&self) -> u64 {
        self.settings()
            .and_then(|vault| vault.get(GARDEN_DAILY_TOKENS)?.as_integer())
            .and_then(|tokens| u64::try_from(tokens).ok())
            .unwrap_or(super::garden::DEFAULT_DAILY_TOKENS)
    }

    /// `[vault] critical_paths` in `<room>/room.toml`: path prefixes whose notes a garden batch
    /// always has reviewed. Empty when unset, unreadable or not a list; entries that are not
    /// strings are skipped.
    pub fn critical_paths(&self) -> Vec<String> {
        self.settings()
            .and_then(|vault| match vault.get(CRITICAL_PATHS)? {
                toml::Value::Array(list) => Some(
                    list.iter()
                        .filter_map(|path| path.as_str().map(str::to_owned))
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_defaults_on_and_reads_the_vault_table() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let room = temp.path().join("room");
        std::fs::create_dir_all(&room)?;
        let vault = Vault::at(&room, temp.path());
        assert!(vault.report());
        std::fs::write(room.join("room.toml"), "[vault]\nmin_coverage = 0.5\n")?;
        assert!(vault.report());
        assert_eq!(vault.min_coverage(), 0.5);
        std::fs::write(room.join("room.toml"), "[vault]\nreport = false\n")?;
        assert!(!vault.report());
        assert_eq!(vault.min_coverage(), 0.95);
        std::fs::write(room.join("room.toml"), "[vault]\nreport = \"no\"\n")?;
        assert!(vault.report());
        Ok(())
    }

    #[test]
    fn wiki_is_on_unless_the_vault_table_turns_it_off() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let room = temp.path().join("room");
        std::fs::create_dir_all(&room)?;
        let vault = Vault::at(&room, temp.path());
        assert!(vault.wiki());
        std::fs::write(room.join("room.toml"), "[vault]\nwiki = false\n")?;
        assert!(!vault.wiki());
        std::fs::write(room.join("room.toml"), "[vault]\nwiki = \"off\"\n")?;
        assert!(vault.wiki());
        Ok(())
    }

    #[test]
    fn wiki_auto_update_defaults_off_and_wiki_agent_reads_the_vault_table() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let room = temp.path().join("room");
        std::fs::create_dir_all(&room)?;
        let vault = Vault::at(&room, temp.path());
        assert!(!vault.wiki_auto_update());
        assert_eq!(vault.wiki_agent(), None);

        let valid = "[vault]\nwiki = true\nwiki_auto_update = true\nwiki_agent = \"codex\"\n";
        std::fs::write(room.join("room.toml"), valid)?;
        Vault::validate_settings(&toml::from_str(valid)?)?;
        assert!(vault.wiki_auto_update());
        assert_eq!(vault.wiki_agent().as_deref(), Some("codex"));

        std::fs::write(
            room.join("room.toml"),
            "[vault]\nwiki_auto_update = \"yes\"\nwiki_agent = \"   \"\n",
        )?;
        assert!(!vault.wiki_auto_update());
        assert_eq!(vault.wiki_agent(), None);

        std::fs::write(
            room.join("room.toml"),
            "[vault]\nwiki_auto_update = false\nwiki_agent = 7\n",
        )?;
        assert!(!vault.wiki_auto_update());
        assert_eq!(vault.wiki_agent(), None);
        assert!(
            Vault::validate_settings(&toml::from_str("[vault]\nunknown_key = true\n")?).is_err()
        );
        Ok(())
    }

    #[test]
    fn garden_daily_tokens_defaults_and_reads_the_vault_table() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let room = temp.path().join("room");
        std::fs::create_dir_all(&room)?;
        let vault = Vault::at(&room, temp.path());
        let default = crate::vault::garden::DEFAULT_DAILY_TOKENS;
        assert_eq!(default, 0);
        assert_eq!(vault.garden_daily_tokens(), default);
        std::fs::write(
            room.join("room.toml"),
            "[vault]\ngarden_daily_tokens = 50000\n",
        )?;
        assert_eq!(vault.garden_daily_tokens(), 50_000);
        std::fs::write(room.join("room.toml"), "[vault]\ngarden_daily_tokens = 0\n")?;
        assert_eq!(vault.garden_daily_tokens(), 0);
        std::fs::write(
            room.join("room.toml"),
            "[vault]\ngarden_daily_tokens = -5\n",
        )?;
        assert_eq!(vault.garden_daily_tokens(), default);
        std::fs::write(
            room.join("room.toml"),
            "[vault]\ngarden_daily_tokens = \"lots\"\n",
        )?;
        assert_eq!(vault.garden_daily_tokens(), default);
        Ok(())
    }

    #[test]
    fn critical_paths_default_empty_and_read_the_vault_table() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let room = temp.path().join("room");
        std::fs::create_dir_all(&room)?;
        let vault = Vault::at(&room, temp.path());
        assert!(vault.critical_paths().is_empty());
        std::fs::write(
            room.join("room.toml"),
            "[vault]\ncritical_paths = [\"files/core\", 3, \"concepts/\"]\n",
        )?;
        assert_eq!(vault.critical_paths(), ["files/core", "concepts/"]);
        std::fs::write(room.join("room.toml"), "[vault]\ncritical_paths = \"x\"\n")?;
        assert!(vault.critical_paths().is_empty());
        Ok(())
    }
}

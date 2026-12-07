//! The [vault] settings read from room.toml.

use super::Vault;

impl Vault {
    /// The `[vault]` table of `<room>/room.toml`; `None` when the file or table is missing or
    /// unreadable.
    fn settings(&self) -> Option<toml::Table> {
        let room = self.root.parent().unwrap_or(&self.root);
        let text = std::fs::read_to_string(room.join("room.toml")).ok()?;
        let mut table = toml::from_str::<toml::Table>(&text).ok()?;
        match table.remove("vault")? {
            toml::Value::Table(vault) => Some(vault),
            _ => None,
        }
    }

    /// The covered share `roomia vault coverage --strict` demands: `[vault] min_coverage` in
    /// `<room>/room.toml`, 0.95 when unset, unreadable or outside 0.0 to 1.0.
    pub fn min_coverage(&self) -> f64 {
        self.settings()
            .and_then(|vault| vault.get("min_coverage")?.as_float())
            .filter(|min| (0.0..=1.0).contains(min))
            .unwrap_or(0.95)
    }

    /// `[vault] report` in `<room>/room.toml`: whether a job's final reply is its report (the
    /// report suffix replaces the reply footer). True when unset, unreadable or not a boolean.
    pub fn report(&self) -> bool {
        self.settings()
            .and_then(|vault| vault.get("report")?.as_bool())
            .unwrap_or(true)
    }

    /// `[vault] garden_daily_tokens` in `<room>/room.toml`: the tokens garden jobs may spend in
    /// one local day ([`super::garden::DEFAULT_DAILY_TOKENS`] when unset, unreadable or not a
    /// whole number of at least 0; 0 stops gardening).
    pub fn garden_daily_tokens(&self) -> u64 {
        self.settings()
            .and_then(|vault| vault.get("garden_daily_tokens")?.as_integer())
            .and_then(|tokens| u64::try_from(tokens).ok())
            .unwrap_or(super::garden::DEFAULT_DAILY_TOKENS)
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
    fn garden_daily_tokens_defaults_and_reads_the_vault_table() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let room = temp.path().join("room");
        std::fs::create_dir_all(&room)?;
        let vault = Vault::at(&room, temp.path());
        let default = crate::vault::garden::DEFAULT_DAILY_TOKENS;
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
}

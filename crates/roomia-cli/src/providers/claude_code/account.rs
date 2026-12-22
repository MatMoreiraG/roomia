//! Extra Claude Code accounts: the settings a new account starts with.

use std::{fs, path::Path};

use anyhow::Result;

/// The variable Claude Code reads its config directory from.
pub(crate) const DIR_VAR: &str = "CLAUDE_CONFIG_DIR";

/// Permissions written into a new claude account so headless calls can edit and run dev tools without
/// prompts. No sudo, no push, no network tools, no credential folders.
const SETTINGS: &str = include_str!("claude-account-settings.json");

/// Give a new account's `dir` roomia's settings, unless it already has its own.
pub(crate) fn write_settings(dir: &Path) -> Result<()> {
    if !dir.join("settings.json").exists() {
        fs::write(dir.join("settings.json"), SETTINGS)?;
    }
    Ok(())
}

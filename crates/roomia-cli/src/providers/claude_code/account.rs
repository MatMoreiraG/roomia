//! Extra Claude Code accounts: their sign-in variables, the subscription token and the settings a
//! new account starts with.

use std::{
    env, fs,
    io::{IsTerminal, Write},
    path::Path,
    process::Command,
};

use anyhow::{Result, ensure};

use crate::account::AUTH_VARS;

/// The variable Claude Code reads its config directory from.
pub(crate) const DIR_VAR: &str = "CLAUDE_CONFIG_DIR";

/// The sign-in choice only Claude Code offers.
pub(crate) const TOKEN_CHOICE: &str =
    "  2) Subscription token (claude setup-token, long-lived, no browser later)";

/// Shown before a pasted token is stored or a token account is added.
pub(crate) const TOKEN_NOTICE: &str = "Anthropic's Claude Code legal page says developers may not \
collect, store or intermediate Claude.ai credentials or session tokens. This option keeps a token \
that you paste in a private file of the account folder, on your machine only, and passes it to the \
unmodified claude CLI at call time. It is your own token. The normal login of the claude CLI inside \
this account's folder avoids storing anything; prefer it.";

/// Permissions written into a new claude account so headless calls can edit and run dev tools without
/// prompts. No sudo, no push, no network tools, no credential folders.
const SETTINGS: &str = include_str!("claude-account-settings.json");

/// The variables that carry a saved token or key of this sign-in method.
pub(crate) fn secret_vars(auth: &str) -> &'static [&'static str] {
    match auth {
        "token" => &["CLAUDE_CODE_OAUTH_TOKEN"],
        "key" => &["ANTHROPIC_API_KEY"],
        _ => &[],
    }
}

/// Give a new account's `dir` roomia's settings, unless it already has its own.
pub(crate) fn write_settings(dir: &Path) -> Result<()> {
    if !dir.join("settings.json").exists() {
        fs::write(dir.join("settings.json"), SETTINGS)?;
    }
    Ok(())
}

/// Before a token is pasted, offer to generate one with `claude setup-token`.
pub(crate) fn offer_token(dir: &Path) -> Result<()> {
    if !have_token()? {
        println!(
            "Generate a token (copy it from the output), then paste it below. If the \
             browser opens on the wrong account, open the printed URL in a private window."
        );
        let _ = token_command(dir).status();
    }
    Ok(())
}

fn have_token() -> Result<bool> {
    ensure!(
        std::io::stdin().is_terminal(),
        "a token must be typed in a terminal"
    );
    print!("Do you already have a token (sk-ant-example...)? [Y/n] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(!matches!(line.trim(), "n" | "N" | "no"))
}

fn token_command(dir: &Path) -> Command {
    let program = env::var("ROOMIA_ACCOUNT_CLI_CLAUDE").unwrap_or_else(|_| "claude".into());
    let mut cmd = Command::new(program);
    cmd.arg("setup-token").env(DIR_VAR, dir);
    for variable in AUTH_VARS {
        cmd.env_remove(variable);
    }
    cmd
}

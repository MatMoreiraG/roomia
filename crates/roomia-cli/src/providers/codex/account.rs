//! Extra Codex accounts: their sign-in variables and login command.

/// The variable Codex reads its config directory from.
pub(crate) const DIR_VAR: &str = "CODEX_HOME";

/// `codex login`.
pub(crate) const LOGIN_ARGS: &[&str] = &["login"];

/// The variables that carry a saved key of this sign-in method.
pub(crate) fn secret_vars(auth: &str) -> &'static [&'static str] {
    match auth {
        "key" => &["OPENAI_API_KEY", "CODEX_API_KEY"],
        _ => &[],
    }
}

//! Extra Codex accounts: their login command.

/// The variable Codex reads its config directory from.
pub(crate) const DIR_VAR: &str = "CODEX_HOME";

/// `codex login`. On Windows with a code, since the browser can't call back a program in the
/// sandbox there.
pub(crate) const LOGIN_ARGS: &[&str] = if cfg!(windows) {
    &["login", "--device-auth"]
} else {
    &["login"]
};

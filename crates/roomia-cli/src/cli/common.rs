use std::env;

use anyhow::Result;
use roomia_core::{call_approval, jobs::Reviewer};

pub(crate) fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-./".contains(&byte))
    {
        arg.into()
    } else {
        format!("'{}'", arg.replace('\'', "'\"'\"'"))
    }
}

pub(crate) fn human_command() -> Result<()> {
    anyhow::ensure!(
        env::var_os("ROOMIA_ROLE").is_none(),
        "this command requires the room leader or user"
    );
    Ok(())
}

/// Refuses a command that speaks for the user anywhere but their own terminal.
pub(crate) fn user_command() -> Result<()> {
    anyhow::ensure!(
        reviewer() == Reviewer::User,
        "only the user can run this, from their own terminal"
    );
    Ok(())
}

/// [`user_command`] for a command that may read its text from a pipe or a redirected file.
pub(crate) fn user_command_piped() -> Result<()> {
    anyhow::ensure!(
        call_approval::ensure_user(|key| env::var_os(key).is_some()).is_ok()
            && roomia_core::platform::user_terminal_piped().is_ok(),
        "only the user can run this, from their own terminal"
    );
    Ok(())
}

/// The party a review command runs as: the user only from their own terminal, outside called
/// jobs and leader sessions, as for approval requests; else the leader.
pub(crate) fn reviewer() -> Reviewer {
    let user = call_approval::ensure_user(|key| env::var_os(key).is_some()).is_ok()
        && roomia_core::platform::user_terminal().is_ok();
    if user {
        Reviewer::User
    } else {
        Reviewer::Leader
    }
}

pub(crate) fn user_terminal() -> Result<()> {
    human_command()?;
    roomia_core::platform::user_terminal()?;
    Ok(())
}

/// The reason and the task are an agent's words: without control and text direction characters
/// they cannot redraw the terminal and show the user another request than the one answered.
pub(crate) fn plain_line(text: &str) -> String {
    text.replace(redraws_terminal, " ")
}

/// Whether `c` is a control, line separator or text direction character.
pub(crate) fn redraws_terminal(c: char) -> bool {
    matches!(
        c,
        '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    ) || c.is_control()
}

pub(crate) fn can_delegate() -> Result<()> {
    anyhow::ensure!(
        env::var_os("ROOMIA_ROLE").is_none() || env::var("ROOMIA_DELEGATE").as_deref() == Ok("1"),
        "the current role does not allow delegation"
    );
    Ok(())
}

//! The manual quota command and the state of its button.

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use roomia_core::adapter::capture;

#[derive(Default)]
pub enum Refresh {
    #[default]
    Idle,
    Running,
    Failed {
        message: String,
        until: Instant,
    },
}

impl Refresh {
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }

    pub fn start(&mut self, selected: Option<&Path>) -> Option<PathBuf> {
        let room = selected.filter(|_| !self.is_running())?;
        *self = Self::Running;
        Some(room.to_owned())
    }

    /// A failure stays visible for `visible_for` (`quota.error_visible_s`).
    pub fn finish(&mut self, result: Result<(), String>, now: Instant, visible_for: Duration) {
        *self = match result {
            Ok(()) => Self::Idle,
            Err(message) => Self::Failed {
                message,
                until: now + visible_for,
            },
        };
    }

    pub fn error(&self, now: Instant) -> Option<&str> {
        match self {
            Self::Failed { message, until } if now < *until => Some(message),
            _ => None,
        }
    }
}

fn command(binary: &Path, room: &Path) -> Command {
    let mut command = Command::new(binary);
    command
        .args(["quota", "--refresh", "--force", "--room"])
        .arg(room);
    command
}

/// Blocks until the child exits or `timeout` (`quota.refresh_timeout_s`) runs out. The view calls
/// this on a background thread.
pub fn run(binary: Result<PathBuf, String>, room: &Path, timeout: Duration) -> Result<(), String> {
    let binary = binary.map_err(|error| format!("No roomia binary\n{error}"))?;
    let binary = std::path::absolute(binary).map_err(|error| error.to_string())?;
    let output = capture(command(&binary, room), timeout).map_err(|error| format!("{error:#}"))?;
    output
        .ensure_success("roomia")
        .map_err(|error| error.to_string())?;
    // The CLI reports per-account failures in stdout while still checking the remaining accounts.
    let stdout = String::from_utf8_lossy(&output.stdout);
    if let Some(line) = stdout
        .lines()
        .find(|line| line.contains(": not refreshed: "))
    {
        return Err(line.to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    const ERROR_VISIBLE_FOR: Duration = Duration::from_secs(6);

    #[test]
    fn builds_an_explicit_command_and_passes_the_room_as_one_argument() {
        let binary = Path::new("/opt/roomia app/roomia");
        let room = Path::new("/work/room $(foo); 'quoted'");
        let command = command(binary, room);
        assert_eq!(command.get_program(), binary.as_os_str());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "quota",
                "--refresh",
                "--force",
                "--room",
                room.to_str().unwrap()
            ]
            .map(OsStr::new),
        );
    }

    #[test]
    fn refresh_ignores_clicks_while_running_and_is_ready_after_success() {
        let now = Instant::now();
        let mut refresh = Refresh::default();
        let first = Path::new("/first");
        let next = Path::new("/next");
        assert_eq!(refresh.start(None), None);
        assert!(!refresh.is_running());
        assert_eq!(refresh.start(Some(first)).as_deref(), Some(first));
        assert!(refresh.is_running());
        assert_eq!(refresh.start(Some(next)), None);

        refresh.finish(Ok(()), now, ERROR_VISIBLE_FOR);
        assert!(!refresh.is_running());
        assert_eq!(refresh.error(now), None);
        assert_eq!(refresh.start(Some(next)).as_deref(), Some(next));
    }

    #[test]
    fn a_failed_refresh_releases_the_button_and_its_warning_expires() {
        let now = Instant::now();
        let mut refresh = Refresh::default();
        let room = Path::new("/room");
        assert!(refresh.start(Some(room)).is_some());
        refresh.finish(Err("roomia was not found".into()), now, ERROR_VISIBLE_FOR);
        assert!(!refresh.is_running());
        assert_eq!(refresh.error(now), Some("roomia was not found"));
        assert_eq!(refresh.error(now + ERROR_VISIBLE_FOR), None);
        assert!(refresh.start(Some(room)).is_some());
        assert_eq!(refresh.error(now), None);
    }
}

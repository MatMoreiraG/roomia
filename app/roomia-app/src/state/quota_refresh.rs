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
    Running(PathBuf),
    Failed {
        room: PathBuf,
        failure: Failure,
        until: Instant,
    },
}

impl Refresh {
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running(_))
    }

    pub fn start(&mut self, selected: Option<&Path>) -> Option<PathBuf> {
        let room = selected.filter(|_| !self.is_running())?;
        *self = Self::Running(room.to_owned());
        Some(room.to_owned())
    }

    /// Only the header warning expires. Details keep the last failure until another refresh.
    pub fn finish(&mut self, result: Result<(), Failure>, now: Instant, visible_for: Duration) {
        let Self::Running(room) = self else {
            return;
        };
        *self = match result {
            Ok(()) => Self::Idle,
            Err(failure) => Self::Failed {
                room: room.clone(),
                failure,
                until: now + visible_for,
            },
        };
    }

    pub fn error(&self, selected: Option<&Path>, now: Instant) -> Option<&str> {
        match self {
            Self::Failed {
                room,
                failure,
                until,
            } if selected == Some(room) && now < *until => match failure {
                Failure::Command(message) => Some(message),
                Failure::Accounts(errors) => errors.first().map(|(_, message)| message.as_str()),
            },
            _ => None,
        }
    }

    pub fn detail(&self, selected: Option<&Path>, account_id: &str) -> Option<&str> {
        let Self::Failed { room, failure, .. } = self else {
            return None;
        };
        if selected != Some(room) {
            return None;
        }
        match failure {
            Failure::Command(message) => Some(message),
            Failure::Accounts(errors) => errors
                .iter()
                .find(|(account, _)| account == account_id)
                .map(|(_, message)| message.as_str()),
        }
    }
}

pub enum Failure {
    Command(String),
    Accounts(Vec<(String, String)>),
}

fn refresh_result(stdout: &str) -> Result<(), Failure> {
    let errors: Vec<_> = stdout
        .lines()
        .filter_map(|line| line.split_once(": not refreshed: "))
        .map(|(account, reason)| (account.to_owned(), reason.to_owned()))
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(Failure::Accounts(errors))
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
pub fn run(binary: Result<PathBuf, String>, room: &Path, timeout: Duration) -> Result<(), Failure> {
    let binary = binary.map_err(|error| {
        Failure::Command(format!(
            "{}\n{error}",
            roomia_i18n::t("quota.no_binary", "No roomia binary")
        ))
    })?;
    let binary =
        std::path::absolute(binary).map_err(|error| Failure::Command(error.to_string()))?;
    let output = capture(command(&binary, room), timeout)
        .map_err(|error| Failure::Command(format!("{error:#}")))?;
    output
        .ensure_success("roomia")
        .map_err(|error| Failure::Command(error.to_string()))?;
    // The CLI reports per-account failures in stdout while still checking the remaining accounts.
    refresh_result(&String::from_utf8_lossy(&output.stdout))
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
        assert_eq!(refresh.error(Some(first), now), None);
        assert_eq!(refresh.start(Some(next)).as_deref(), Some(next));
    }

    #[test]
    fn a_failed_refresh_releases_the_button_and_its_warning_expires() {
        let now = Instant::now();
        let mut refresh = Refresh::default();
        let room = Path::new("/room");
        assert!(refresh.start(Some(room)).is_some());
        refresh.finish(
            Err(Failure::Command("roomia was not found".into())),
            now,
            ERROR_VISIBLE_FOR,
        );
        assert!(!refresh.is_running());
        assert_eq!(refresh.error(Some(room), now), Some("roomia was not found"));
        assert_eq!(refresh.error(Some(room), now + ERROR_VISIBLE_FOR), None);
        assert!(refresh.start(Some(room)).is_some());
        assert_eq!(refresh.error(Some(room), now), None);
    }

    #[test]
    fn failures_follow_the_exact_account_and_room_after_the_header_expires() {
        let now = Instant::now();
        let mut refresh = Refresh::default();
        let room = Path::new("/room");
        refresh.start(Some(room));
        refresh.finish(
            refresh_result("claude: not refreshed: offline\nclaude2: refreshed\nclaude3: not refreshed: timeout"),
            now,
            ERROR_VISIBLE_FOR,
        );
        assert_eq!(refresh.error(Some(room), now + ERROR_VISIBLE_FOR), None);
        assert_eq!(refresh.detail(Some(room), "claude"), Some("offline"));
        assert_eq!(refresh.detail(Some(room), "claude2"), None);
        assert_eq!(refresh.detail(Some(room), "claude3"), Some("timeout"));
        assert_eq!(refresh.detail(Some(Path::new("/other")), "claude"), None);
        refresh.start(Some(room));
        assert_eq!(refresh.detail(Some(room), "claude"), None);
    }
}

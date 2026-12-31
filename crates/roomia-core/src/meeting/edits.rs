//! Check the actual job checkout after worktree setup and before launching a guest.

use std::path::Path;

use anyhow::{Context, Result, ensure};

use super::Guest;
use crate::{room::Room, workspace::Worktree};

impl Guest {
    /// A request for a worktree can fall back to the shared checkout. For an editor,
    /// require the launch directory to match the verified worktree of this very job.
    pub fn check_checkout(&self, room: &Room, job: &str, checkout: &Path) -> Result<()> {
        if !self.can_edit {
            return Ok(());
        }
        let required = || {
            format!(
                "guest {} needs an isolated checkout for job {job} to edit files",
                self.seat
            )
        };
        let own = Worktree::load(room, job).with_context(required)?;
        ensure!(
            checkout == own.path,
            "{}: refusing to run in {}",
            required(),
            checkout.display()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::Seat;

    fn editor() -> Guest {
        Guest {
            seat: 1,
            runs_on: Seat {
                account: "codex".into(),
                model: None,
                effort: None,
            },
            role: "Editor".into(),
            instructions: "Fix the typo.".into(),
            can_edit: true,
        }
    }

    #[test]
    fn missing_worktree_refuses_only_editors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let mut guest = editor();
        let error = guest
            .check_checkout(&room, "abcde", &room.workspace())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("guest 1 needs an isolated checkout")
        );
        guest.can_edit = false;
        guest.check_checkout(&room, "abcde", &room.workspace())
    }

    #[test]
    fn editor_cannot_use_shared_or_another_jobs_checkout() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = dir.path();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["commit", "--allow-empty", "-qm", "base"],
        ] {
            assert!(
                crate::test_git(project)
                    .args([
                        "-c",
                        "user.name=Guest",
                        "-c",
                        "user.email=guest@example.org"
                    ])
                    .args(args)
                    .status()?
                    .success()
            );
        }
        let room = Room::init(project)?;
        let own = Worktree::create(&room, "abcde")?;
        let other = Worktree::create(&room, "fghij")?;
        let guest = editor();
        guest.check_checkout(&room, "abcde", &own.path)?;
        for checkout in [project, other.path.as_path()] {
            let error = guest.check_checkout(&room, "abcde", checkout).unwrap_err();
            assert!(error.to_string().contains("refusing to run"));
        }
        assert_eq!(other.cleanup(), None);
        assert_eq!(own.cleanup(), None);
        Ok(())
    }
}

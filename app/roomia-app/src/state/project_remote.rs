//! Background GitHub requests for the Project tabs. The caller selects an
//! owner/repository explicitly. Only the core client handles gh authentication.

#![allow(dead_code)]

use roomia_core::github::Github;

use super::project_repo::{ProjectRepoState, RepoBinding, RepoStatus};

/// Capture on the UI thread before dispatching a single operation.
pub struct RemoteRequest {
    binding: RepoBinding,
    github: Github,
}

/// Keep both data and failures private until the current selection is checked.
pub struct RemoteResult<T> {
    binding: RepoBinding,
    repository: String,
    result: Result<T, String>,
}

impl RemoteRequest {
    pub fn new(repo: &ProjectRepoState, repository: &str) -> Result<Self, &'static str> {
        let binding = repo.binding().ok_or_else(|| match repo.status() {
            RepoStatus::Idle => "Select a workspace with a Git repository.",
            RepoStatus::Loading => "Wait for the repository to finish loading.",
            RepoStatus::Unavailable(_) | RepoStatus::Ready(_) => {
                "Check the workspace and Git installation, then refresh the repository."
            }
        })?;
        let github = Github::new(repository)
            .map_err(|_| "Select a GitHub repository in owner/repository format.")?;
        Ok(Self { binding, github })
    }

    /// Blocking. Pass a core client operation, e.g. |gh| gh.view_issue(number).
    pub fn run<T>(self, operation: impl FnOnce(&Github) -> anyhow::Result<T>) -> RemoteResult<T> {
        let result = operation(&self.github).map_err(|error| {
            if error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                return "Install GitHub CLI (gh) on PATH and run gh auth login.".to_owned();
            }
            format!("{error}. Check gh auth status and repository access. Refresh before retrying a write.")
        });
        RemoteResult {
            binding: self.binding,
            repository: self.github.repository().to_owned(),
            result,
        }
    }
}

impl<T> RemoteResult<T> {
    /// A stale completion must leave the current tab's data and error untouched.
    pub fn into_current(
        self,
        repo: &ProjectRepoState,
        repository: &str,
    ) -> Option<Result<T, String>> {
        (repo.is_current_binding(&self.binding) && self.repository == repository)
            .then_some(self.result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomia_core::project_git::{HeadState, RepoState};

    const TARGET: &str = "example/project";

    fn refresh(repo: &mut ProjectRepoState) {
        let request = repo.begin_refresh().unwrap();
        repo.apply_result(
            &request,
            Ok(RepoState {
                root: "/work".into(),
                head: HeadState::Branch {
                    name: "main".into(),
                },
                head_oid: None,
                upstream: None,
                empty: true,
            }),
        );
    }

    fn ready() -> ProjectRepoState {
        let mut repo = ProjectRepoState::new();
        repo.set_workspace(Some("/work/subdir".into()));
        refresh(&mut repo);
        repo
    }

    #[test]
    fn requires_ready_repository_and_explicit_target() {
        let mut repo = ProjectRepoState::new();
        assert!(RemoteRequest::new(&repo, TARGET).is_err());
        repo.set_workspace(Some("/work".into()));
        assert!(RemoteRequest::new(&repo, TARGET).is_err());
        refresh(&mut repo);
        for invalid in ["", "https://github.com/example/project", "../project"] {
            assert!(
                RemoteRequest::new(&repo, invalid)
                    .err()
                    .unwrap()
                    .contains("owner/repository")
            );
        }
    }

    #[test]
    fn same_identity_refresh_preserves_selected_target() {
        let mut repo = ready();
        let request = RemoteRequest::new(&repo, TARGET).unwrap();
        refresh(&mut repo);
        let result = request.run(|gh| Ok(gh.repository().to_owned()));
        assert_eq!(
            result.into_current(&repo, TARGET),
            Some(Ok(TARGET.to_owned()))
        );
    }

    #[test]
    fn drops_success_after_remote_or_workspace_change() {
        let mut repo = ready();
        let load = || RemoteRequest::new(&repo, TARGET).unwrap().run(|_| Ok(()));
        assert_eq!(load().into_current(&repo, "example/fork"), None);
        let result = load();
        repo.set_workspace(Some("/work/other".into()));
        refresh(&mut repo);
        assert_eq!(result.into_current(&repo, TARGET), None);
    }

    #[test]
    fn shows_login_guidance_only_for_current_failure() {
        let mut repo = ready();
        let fail = || {
            RemoteRequest::new(&repo, TARGET)
                .unwrap()
                .run::<()>(|_| anyhow::bail!("Authentication expired. Run gh auth login"))
        };
        let message = fail().into_current(&repo, TARGET).unwrap().unwrap_err();
        assert!(message.contains("gh auth login"));
        assert!(message.contains("Refresh before retrying"));
        let late = fail();
        let request = repo.begin_refresh().unwrap();
        repo.apply_result(&request, Err("unavailable".into()));
        assert!(RemoteRequest::new(&repo, TARGET).is_err());
        refresh(&mut repo);
        assert_eq!(late.into_current(&repo, TARGET), None);
    }
}

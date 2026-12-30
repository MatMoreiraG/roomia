//! Background GitHub requests for the Project tabs. The caller selects an
//! owner/repository explicitly. Only the core client handles gh authentication.

#![allow(dead_code)]

use std::{collections::HashSet, path::Path};

use roomia_core::github::Github;

use super::project_issues::{RemoteTarget, remote_name, remote_target};
use super::project_repo::{ProjectRepoState, RepoBinding, RepoStatus};

/// Capture the tracking remote together with the repository it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteResolver {
    binding: RepoBinding,
    preferred_remote: Option<String>,
}

impl RemoteResolver {
    pub fn new(repo: &ProjectRepoState) -> Option<Self> {
        Some(Self {
            binding: repo.binding()?,
            preferred_remote: repo
                .upstream()
                .and_then(|upstream| remote_name(&upstream.name))
                .map(str::to_owned),
        })
    }

    pub fn root(&self) -> &Path {
        self.binding.root()
    }

    pub fn is_current(&self, repo: &ProjectRepoState) -> bool {
        Self::new(repo).as_ref() == Some(self)
    }

    /// Blocking. Use gh for SSH aliases, custom hosts, or a failed Git read.
    pub fn resolve(
        &self,
        git: impl FnOnce(&Path, &[&str]) -> Result<Vec<u8>, String>,
    ) -> Result<Option<String>, String> {
        let Ok(remotes) = git(self.root(), &["remote", "-v"]) else {
            return self.resolve_with_gh();
        };
        match remote_target(
            &String::from_utf8_lossy(&remotes),
            self.preferred_remote.as_deref(),
        ) {
            RemoteTarget::Repository(repo) => Ok(Some(repo)),
            RemoteTarget::SshAlias => self.resolve_with_gh(),
            RemoteTarget::CheckHosts(candidates) => {
                let mut checked = HashSet::new();
                for candidate in candidates {
                    if checked.insert(candidate.host.clone())
                        && Github::auth_status_host(&candidate.host)
                    {
                        return Ok(Some(candidate.repository));
                    }
                }
                Err(
                    "No GitHub remote found. For GitHub Enterprise, check gh auth status."
                        .to_owned(),
                )
            }
            RemoteTarget::NotOnGithub => Ok(None),
        }
    }

    fn resolve_with_gh(&self) -> Result<Option<String>, String> {
        Github::resolve_repository(self.root())
            .map(Some)
            .map_err(|error| {
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    return "Install GitHub CLI (gh) on PATH and run gh auth login.".to_owned();
                }
                format!("{error}. Check gh auth status and repository access.")
            })
    }
}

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
    use roomia_core::project_git::{HeadState, RepoState, Upstream};

    const TARGET: &str = "example/project";

    fn refresh(repo: &mut ProjectRepoState, upstream: Option<&str>) {
        let request = repo.begin_refresh().unwrap();
        repo.apply_result(
            &request,
            Ok(RepoState {
                root: "/work".into(),
                head: HeadState::Branch {
                    name: "main".into(),
                },
                head_oid: None,
                upstream: upstream.map(|name| Upstream {
                    name: name.to_owned(),
                    ahead: 0,
                    behind: 0,
                    gone: false,
                }),
                empty: true,
            }),
        );
    }

    fn ready() -> ProjectRepoState {
        let mut repo = ProjectRepoState::new();
        repo.set_workspace(Some("/work/subdir".into()));
        refresh(&mut repo, None);
        repo
    }

    #[test]
    fn resolves_tracking_remote_at_bound_root_and_rejects_changed_upstream() {
        let mut repo = ready();
        refresh(&mut repo, Some("team/main"));
        let resolver = RemoteResolver::new(&repo).unwrap();
        let read = |root: &Path, args: &[&str]| {
            assert_eq!(root, Path::new("/work"));
            assert_eq!(args, ["remote", "-v"]);
            Ok(b"origin git@github.com:me/fork.git (fetch)\n\
                 team git@github.com:org/push.git (push)\n\
                 team https://github.com/org/project.git (fetch)"
                .to_vec())
        };
        assert_eq!(
            resolver.resolve(read).unwrap().as_deref(),
            Some("org/project")
        );
        assert!(resolver.is_current(&repo));
        refresh(&mut repo, Some("origin/main"));
        assert!(!resolver.is_current(&repo));
        let current = RemoteResolver::new(&repo).unwrap();
        assert_eq!(current.resolve(read).unwrap().as_deref(), Some("me/fork"));
        repo.set_workspace(Some("/other".into()));
        assert!(!current.is_current(&repo));
    }

    #[test]
    fn resolves_enterprise_without_origin_and_reports_missing_remote() {
        let resolver = RemoteResolver::new(&ready()).unwrap();
        let target = resolver
            .resolve(|_, _| Ok(b"team https://acme.ghe.com/org/project.git (fetch)".to_vec()));
        assert_eq!(target.unwrap().as_deref(), Some("acme.ghe.com/org/project"));
        assert_eq!(resolver.resolve(|_, _| Ok(Vec::new())), Ok(None));
    }

    #[test]
    fn requires_ready_repository_and_explicit_target() {
        let mut repo = ProjectRepoState::new();
        assert!(RemoteRequest::new(&repo, TARGET).is_err());
        repo.set_workspace(Some("/work".into()));
        assert!(RemoteRequest::new(&repo, TARGET).is_err());
        refresh(&mut repo, None);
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
        refresh(&mut repo, None);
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
        refresh(&mut repo, None);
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
        refresh(&mut repo, None);
        assert_eq!(late.into_current(&repo, TARGET), None);
    }
}

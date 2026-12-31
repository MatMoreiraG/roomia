//! Repository identity, branch, upstream, HEAD and request-generation state for the Project pane.
//!
//! Pure state with no GPUI and no I/O, built on [`roomia_core::project_git`]. It lives
//! independently of the selected Project sub-tab so switching between Files, Changes, Issues, PRs,
//! CI and Commits never resets repository metadata or invalidates in-flight requests.
//!
//! **Request generations:** every workspace change, clear, refresh start or cancellation bumps
//! `request_gen`, and every result carries the [`RepoRequest`] token returned when its read
//! started. Any result whose token no longer matches is rejected as [`ApplyOutcome::Stale`].
//!
//! **Identity generations:** downstream features (such as GitHub or per-tab Git queries) can take
//! a [`RepoBinding`] snapshot and later check [`ProjectRepoState::is_current_binding`] so late
//! results from a previous repository or before an unavailable transition are rejected.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use roomia_core::project_git::{HeadState, RepoState, Upstream};

/// Stable identity of the local Git repository currently tracked by the Project pane.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RepoIdentity {
    /// Workspace path requested by the active room.
    pub workspace: PathBuf,
    /// Top-level Git working tree root reported by `roomia_core::project_git::repo_state`.
    pub root: PathBuf,
}

impl RepoIdentity {
    pub fn new(workspace: PathBuf, root: PathBuf) -> Self {
        Self { workspace, root }
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

/// Snapshot of the current repository identity and identity generation.
///
/// Downstream consumers (for example GitHub or per-tab Git loaders) bind in-flight requests to a
/// `RepoBinding` and validate it with [`ProjectRepoState::is_current_binding`] before applying
/// results.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RepoBinding {
    pub identity: RepoIdentity,
    pub identity_gen: u64,
}

impl RepoBinding {
    pub fn identity(&self) -> &RepoIdentity {
        &self.identity
    }

    pub fn workspace(&self) -> &Path {
        self.identity.workspace()
    }

    pub fn root(&self) -> &Path {
        self.identity.root()
    }

    pub fn identity_generation(&self) -> u64 {
        self.identity_gen
    }
}

/// Token tagging one in-flight repository inspection request.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RepoRequest {
    generation: u64,
    identity_gen: u64,
    workspace: PathBuf,
}

impl RepoRequest {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn identity_generation(&self) -> u64 {
        self.identity_gen
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }
}

/// Availability and latest snapshot of the tracked repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RepoStatus {
    /// No workspace is currently selected.
    #[default]
    Idle,
    /// A workspace is selected and its first repository read has not finished yet.
    Loading,
    /// A valid Git repository state was read.
    Ready(RepoState),
    /// The workspace is not a Git repository or Git inspection failed.
    Unavailable(String),
}

/// Outcome of applying an asynchronous repository inspection result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// The result belonged to a superseded workspace or request generation and was dropped.
    Stale,
    /// The result was current and the visible repository state did not change.
    Unchanged,
    /// The result was current and changed the stored repository state.
    Updated {
        /// True when the resolved repository identity (root or availability) changed.
        identity_changed: bool,
        /// True when `HEAD` (branch, detached state, commit OID, or empty-repo flag) changed.
        head_changed: bool,
    },
}

impl ApplyOutcome {
    pub fn is_stale(self) -> bool {
        matches!(self, Self::Stale)
    }

    pub fn changed(self) -> bool {
        matches!(self, Self::Updated { .. })
    }

    pub fn identity_changed(self) -> bool {
        matches!(
            self,
            Self::Updated {
                identity_changed: true,
                ..
            }
        )
    }

    pub fn head_changed(self) -> bool {
        matches!(
            self,
            Self::Updated {
                head_changed: true,
                ..
            }
        )
    }
}

/// Pure repository state shared across all Project sub-tabs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectRepoState {
    workspace: Option<PathBuf>,
    identity: Option<RepoIdentity>,
    status: RepoStatus,
    identity_gen: u64,
    request_gen: u64,
    refreshing: bool,
}

impl ProjectRepoState {
    pub fn new() -> Self {
        Self::default()
    }

    // ---- workspace & identity ----

    /// Selects the active room's workspace, or `None` when no workspace is available.
    ///
    /// Returns `false` without changing state or generations when `workspace` is already active.
    /// Changing the workspace bumps both `identity_gen` and `request_gen`, clears any previous
    /// repository identity, and rejects all prior in-flight requests.
    pub fn set_workspace(&mut self, workspace: Option<PathBuf>) -> bool {
        if self.workspace == workspace {
            return false;
        }
        self.workspace = workspace;
        self.identity = None;
        self.identity_gen += 1;
        self.request_gen += 1;
        self.refreshing = false;
        self.status = if self.workspace.is_some() {
            RepoStatus::Loading
        } else {
            RepoStatus::Idle
        };
        true
    }

    /// Clears the active workspace and invalidates all in-flight requests.
    pub fn clear(&mut self) -> bool {
        self.set_workspace(None)
    }

    pub fn workspace(&self) -> Option<&Path> {
        self.workspace.as_deref()
    }

    pub fn identity(&self) -> Option<&RepoIdentity> {
        self.identity.as_ref()
    }

    pub fn repo_root(&self) -> Option<&Path> {
        self.identity.as_ref().map(RepoIdentity::root)
    }

    /// Returns a binding for downstream requests when the repository identity is known.
    pub fn binding(&self) -> Option<RepoBinding> {
        self.identity.as_ref().map(|identity| RepoBinding {
            identity: identity.clone(),
            identity_gen: self.identity_gen,
        })
    }

    /// Checks whether `binding` still matches the active repository identity and generation.
    pub fn is_current_binding(&self, binding: &RepoBinding) -> bool {
        self.identity_gen == binding.identity_gen
            && self.identity.as_ref() == Some(&binding.identity)
    }

    // ---- request generations ----

    pub fn identity_generation(&self) -> u64 {
        self.identity_gen
    }

    pub fn request_generation(&self) -> u64 {
        self.request_gen
    }

    pub fn is_refreshing(&self) -> bool {
        self.refreshing
    }

    /// Starts a repository inspection for the active workspace and returns its request token.
    ///
    /// Returns `None` when no workspace is selected. Any earlier in-flight request is superseded
    /// and its late result will be rejected.
    pub fn begin_refresh(&mut self) -> Option<RepoRequest> {
        let workspace = self.workspace.clone()?;
        self.request_gen += 1;
        self.refreshing = true;
        if matches!(self.status, RepoStatus::Idle) {
            self.status = RepoStatus::Loading;
        }
        Some(RepoRequest {
            generation: self.request_gen,
            identity_gen: self.identity_gen,
            workspace,
        })
    }

    /// Cancels any in-flight repository inspection so its late result is rejected.
    pub fn cancel_refresh(&mut self) {
        if self.refreshing {
            self.request_gen += 1;
            self.refreshing = false;
        }
    }

    /// Checks whether `request` still matches the active workspace and request generation.
    pub fn is_current_request(&self, request: &RepoRequest) -> bool {
        self.request_gen == request.generation
            && self.workspace.as_deref() == Some(request.workspace.as_path())
    }

    /// Applies the result of a repository inspection tagged with `request`.
    ///
    /// Stale results are dropped without modifying `status`, `identity`, or `refreshing`.
    pub fn apply_result(
        &mut self,
        request: &RepoRequest,
        result: Result<RepoState, String>,
    ) -> ApplyOutcome {
        if !self.is_current_request(request) {
            return ApplyOutcome::Stale;
        }
        self.refreshing = false;
        match result {
            Ok(new_state) => self.apply_ready(&request.workspace, new_state),
            Err(reason) => self.apply_unavailable(reason),
        }
    }

    fn apply_ready(&mut self, workspace: &Path, new_state: RepoState) -> ApplyOutcome {
        let new_identity = RepoIdentity::new(workspace.to_owned(), new_state.root.clone());
        let identity_changed = self.identity.as_ref() != Some(&new_identity);
        let head_changed = match &self.status {
            RepoStatus::Ready(old) => {
                old.head != new_state.head
                    || old.head_oid != new_state.head_oid
                    || old.empty != new_state.empty
            }
            _ => true,
        };
        let changed = identity_changed
            || !matches!(&self.status, RepoStatus::Ready(old) if old == &new_state);

        if identity_changed {
            self.identity_gen += 1;
            self.identity = Some(new_identity);
        }
        self.status = RepoStatus::Ready(new_state);

        if changed {
            ApplyOutcome::Updated {
                identity_changed,
                head_changed,
            }
        } else {
            ApplyOutcome::Unchanged
        }
    }

    fn apply_unavailable(&mut self, reason: String) -> ApplyOutcome {
        let identity_changed = self.identity.take().is_some();
        if identity_changed {
            self.identity_gen += 1;
        }
        let head_changed = matches!(self.status, RepoStatus::Ready(_));
        let changed = identity_changed
            || !matches!(&self.status, RepoStatus::Unavailable(old) if old == &reason);
        self.status = RepoStatus::Unavailable(reason);

        if changed {
            ApplyOutcome::Updated {
                identity_changed,
                head_changed,
            }
        } else {
            ApplyOutcome::Unchanged
        }
    }

    // ---- status, branch, upstream, HEAD ----

    pub fn status(&self) -> &RepoStatus {
        &self.status
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.status, RepoStatus::Loading)
    }

    pub fn unavailable_reason(&self) -> Option<&str> {
        match &self.status {
            RepoStatus::Unavailable(reason) => Some(reason.as_str()),
            _ => None,
        }
    }

    pub fn state(&self) -> Option<&RepoState> {
        match &self.status {
            RepoStatus::Ready(state) => Some(state),
            _ => None,
        }
    }

    pub fn head(&self) -> Option<&HeadState> {
        self.state().map(|state| &state.head)
    }

    /// Current branch name when `HEAD` is attached.
    pub fn branch(&self) -> Option<&str> {
        self.state().and_then(RepoState::branch)
    }

    pub fn is_detached(&self) -> bool {
        self.state().is_some_and(RepoState::is_detached)
    }

    /// Full object ID of `HEAD`, or `None` when unavailable or on an unborn branch.
    pub fn head_oid(&self) -> Option<&str> {
        self.state().and_then(|state| state.head_oid.as_deref())
    }

    /// Abbreviated 7-character object ID of `HEAD`, when present.
    pub fn short_oid(&self) -> Option<&str> {
        self.state().and_then(RepoState::short_oid)
    }

    pub fn is_empty_repo(&self) -> bool {
        self.state().is_some_and(|state| state.empty)
    }

    pub fn upstream(&self) -> Option<&Upstream> {
        self.state().and_then(|state| state.upstream.as_ref())
    }

    pub fn ahead(&self) -> u64 {
        self.state().map_or(0, RepoState::ahead)
    }

    pub fn behind(&self) -> u64 {
        self.state().map_or(0, RepoState::behind)
    }

    pub fn upstream_gone(&self) -> bool {
        self.upstream().is_some_and(|upstream| upstream.gone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state(root: &str, branch: &str, oid: &str) -> RepoState {
        RepoState {
            root: PathBuf::from(root),
            head: HeadState::Branch {
                name: branch.to_owned(),
            },
            head_oid: Some(oid.to_owned()),
            upstream: Some(Upstream {
                name: format!("origin/{branch}"),
                ahead: 2,
                behind: 1,
                gone: false,
            }),
            empty: false,
        }
    }

    #[test]
    fn starts_idle_and_ignores_refresh_without_workspace() {
        let mut repo = ProjectRepoState::new();
        assert_eq!(repo.status(), &RepoStatus::Idle);
        assert_eq!(repo.workspace(), None);
        assert_eq!(repo.identity(), None);
        assert_eq!(repo.binding(), None);
        assert_eq!(repo.request_generation(), 0);
        assert_eq!(repo.identity_generation(), 0);
        assert!(!repo.is_refreshing());
        assert_eq!(repo.begin_refresh(), None);
        assert!(!repo.clear());
        assert_eq!(repo.request_generation(), 0);
        assert_eq!(repo.identity_generation(), 0);
    }

    #[test]
    fn tracks_branch_upstream_head_and_detects_changes() {
        let mut repo = ProjectRepoState::new();
        assert!(repo.set_workspace(Some(PathBuf::from("/work/app"))));
        assert!(repo.is_loading());
        // Selecting the same workspace again is a no-op.
        assert!(!repo.set_workspace(Some(PathBuf::from("/work/app"))));

        let req1 = repo.begin_refresh().expect("refresh token");
        assert!(repo.is_refreshing());
        assert!(repo.is_current_request(&req1));

        let initial = sample_state("/work", "main", "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(
            repo.apply_result(&req1, Ok(initial.clone())),
            ApplyOutcome::Updated {
                identity_changed: true,
                head_changed: true,
            }
        );
        assert!(!repo.is_refreshing());
        assert_eq!(
            repo.identity(),
            Some(&RepoIdentity::new(
                PathBuf::from("/work/app"),
                PathBuf::from("/work"),
            ))
        );
        assert_eq!(repo.repo_root(), Some(Path::new("/work")));
        assert_eq!(repo.branch(), Some("main"));
        assert!(!repo.is_detached());
        assert_eq!(
            repo.head_oid(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(repo.short_oid(), Some("0123456"));
        assert!(!repo.is_empty_repo());
        assert_eq!(
            repo.upstream().map(|u| u.name.as_str()),
            Some("origin/main")
        );
        assert_eq!((repo.ahead(), repo.behind()), (2, 1));
        assert!(!repo.upstream_gone());

        // Identical refresh reports Unchanged and keeps the identity generation.
        let binding = repo.binding().expect("binding");
        let req2 = repo.begin_refresh().expect("refresh token");
        assert_eq!(
            repo.apply_result(&req2, Ok(initial.clone())),
            ApplyOutcome::Unchanged
        );
        assert!(repo.is_current_binding(&binding));

        // Upstream-only change updates state without flagging head_changed or identity_changed.
        let mut upstream_moved = initial.clone();
        upstream_moved.upstream = Some(Upstream {
            name: "origin/main".to_owned(),
            ahead: 0,
            behind: 3,
            gone: false,
        });
        let req3 = repo.begin_refresh().expect("refresh token");
        assert_eq!(
            repo.apply_result(&req3, Ok(upstream_moved)),
            ApplyOutcome::Updated {
                identity_changed: false,
                head_changed: false,
            }
        );
        assert_eq!((repo.ahead(), repo.behind()), (0, 3));
        assert!(repo.is_current_binding(&binding));

        // HEAD move flags head_changed while keeping the same repository identity.
        let moved_head = sample_state(
            "/work",
            "feature/p02",
            "fedcba9876543210fedcba9876543210fedcba98",
        );
        let req4 = repo.begin_refresh().expect("refresh token");
        assert_eq!(
            repo.apply_result(&req4, Ok(moved_head)),
            ApplyOutcome::Updated {
                identity_changed: false,
                head_changed: true,
            }
        );
        assert_eq!(repo.branch(), Some("feature/p02"));
        assert_eq!(repo.short_oid(), Some("fedcba9"));
        assert!(repo.is_current_binding(&binding));
    }

    #[test]
    fn rejects_stale_results_across_generations_cancellations_and_workspace_switches() {
        let mut repo = ProjectRepoState::new();
        repo.set_workspace(Some(PathBuf::from("/repo-a")));
        let req_a1 = repo.begin_refresh().unwrap();
        let req_a2 = repo.begin_refresh().unwrap();
        assert!(!repo.is_current_request(&req_a1));
        assert!(repo.is_current_request(&req_a2));

        // Late result from superseded refresh is dropped and leaves the newer refresh in flight.
        assert_eq!(
            repo.apply_result(&req_a1, Ok(sample_state("/repo-a", "old", "1111111"))),
            ApplyOutcome::Stale
        );
        assert!(repo.is_refreshing());
        assert!(repo.is_loading());

        // Switching to another workspace and back invalidates earlier tokens for the same path.
        assert!(repo.set_workspace(Some(PathBuf::from("/repo-b"))));
        assert_eq!(
            repo.apply_result(&req_a2, Ok(sample_state("/repo-a", "main", "2222222"))),
            ApplyOutcome::Stale
        );
        assert!(repo.set_workspace(Some(PathBuf::from("/repo-a"))));
        assert_eq!(
            repo.apply_result(&req_a2, Ok(sample_state("/repo-a", "main", "2222222"))),
            ApplyOutcome::Stale
        );

        // Cancelling a refresh rejects its late result.
        let req_cancelled = repo.begin_refresh().unwrap();
        repo.cancel_refresh();
        assert!(!repo.is_refreshing());
        assert_eq!(
            repo.apply_result(
                &req_cancelled,
                Ok(sample_state("/repo-a", "main", "3333333")),
            ),
            ApplyOutcome::Stale
        );

        // Clearing the workspace rejects in-flight results and returns to Idle.
        let req_cleared = repo.begin_refresh().unwrap();
        assert!(repo.clear());
        assert_eq!(repo.status(), &RepoStatus::Idle);
        assert_eq!(
            repo.apply_result(&req_cleared, Err("not a git repository".into())),
            ApplyOutcome::Stale
        );
        assert_eq!(repo.status(), &RepoStatus::Idle);
    }

    #[test]
    fn tracks_detached_head_empty_repo_and_gone_upstream() {
        let mut repo = ProjectRepoState::new();
        repo.set_workspace(Some(PathBuf::from("/repo")));

        let req1 = repo.begin_refresh().unwrap();
        let empty = RepoState {
            root: PathBuf::from("/repo"),
            head: HeadState::Branch {
                name: "main".to_owned(),
            },
            head_oid: None,
            upstream: None,
            empty: true,
        };
        assert!(repo.apply_result(&req1, Ok(empty)).changed());
        assert_eq!(repo.branch(), Some("main"));
        assert!(!repo.is_detached());
        assert_eq!(repo.head_oid(), None);
        assert_eq!(repo.short_oid(), None);
        assert!(repo.is_empty_repo());
        assert_eq!(repo.upstream(), None);

        let req2 = repo.begin_refresh().unwrap();
        let detached = RepoState {
            root: PathBuf::from("/repo"),
            head: HeadState::Detached,
            head_oid: Some("abcdef1234567890".to_owned()),
            upstream: Some(Upstream {
                name: "origin/deleted".to_owned(),
                ahead: 0,
                behind: 0,
                gone: true,
            }),
            empty: false,
        };
        assert_eq!(
            repo.apply_result(&req2, Ok(detached)),
            ApplyOutcome::Updated {
                identity_changed: false,
                head_changed: true,
            }
        );
        assert_eq!(repo.branch(), None);
        assert!(repo.is_detached());
        assert_eq!(repo.short_oid(), Some("abcdef1"));
        assert!(!repo.is_empty_repo());
        assert!(repo.upstream_gone());
        assert_eq!((repo.ahead(), repo.behind()), (0, 0));
    }

    #[test]
    fn unavailable_and_root_changes_bump_identity_generation_and_invalidate_bindings() {
        let mut repo = ProjectRepoState::new();
        repo.set_workspace(Some(PathBuf::from("/work/sub")));

        // First read fails: Unavailable without prior identity.
        let req1 = repo.begin_refresh().unwrap();
        assert_eq!(
            repo.apply_result(&req1, Err("not inside a git working tree".into())),
            ApplyOutcome::Updated {
                identity_changed: false,
                head_changed: false,
            }
        );
        assert_eq!(
            repo.unavailable_reason(),
            Some("not inside a git working tree")
        );
        assert_eq!(repo.binding(), None);

        // Same error again is Unchanged.
        let req2 = repo.begin_refresh().unwrap();
        assert_eq!(
            repo.apply_result(&req2, Err("not inside a git working tree".into())),
            ApplyOutcome::Unchanged
        );

        // Becomes a valid repo under /work.
        let req3 = repo.begin_refresh().unwrap();
        assert_eq!(
            repo.apply_result(&req3, Ok(sample_state("/work", "main", "aaaaaaa"))),
            ApplyOutcome::Updated {
                identity_changed: true,
                head_changed: true,
            }
        );
        let binding_parent = repo.binding().expect("binding for /work");
        assert!(repo.is_current_binding(&binding_parent));

        // Nested git init changes the resolved root to /work/sub -> new identity generation.
        let req4 = repo.begin_refresh().unwrap();
        assert_eq!(
            repo.apply_result(&req4, Ok(sample_state("/work/sub", "main", "aaaaaaa"))),
            ApplyOutcome::Updated {
                identity_changed: true,
                head_changed: false,
            }
        );
        assert!(!repo.is_current_binding(&binding_parent));
        let binding_nested = repo.binding().expect("binding for /work/sub");
        assert!(repo.is_current_binding(&binding_nested));

        // Becoming unavailable invalidates the binding, and recovering produces a fresh one.
        let req5 = repo.begin_refresh().unwrap();
        assert_eq!(
            repo.apply_result(&req5, Err("git failed".into())),
            ApplyOutcome::Updated {
                identity_changed: true,
                head_changed: true,
            }
        );
        assert!(!repo.is_current_binding(&binding_nested));
        assert_eq!(repo.binding(), None);

        let req6 = repo.begin_refresh().unwrap();
        assert_eq!(
            repo.apply_result(&req6, Ok(sample_state("/work/sub", "main", "aaaaaaa"))),
            ApplyOutcome::Updated {
                identity_changed: true,
                head_changed: true,
            }
        );
        assert!(!repo.is_current_binding(&binding_nested));
        assert!(repo.is_current_binding(&repo.binding().unwrap()));
    }
}

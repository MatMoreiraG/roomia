//! State of the Project tab's Issues sub-tab, pure: typed GitHub issues, the work state read
//! from commit messages, the filters and GitHub remote extraction. The view runs git and
//! [`super::project_remote`] off-thread; nothing here does I/O and nothing is written to GitHub.

use std::{
    collections::{BTreeSet, HashSet},
    path::Path,
    time::Duration,
};

use roomia_core::github;

use super::{
    project_remote::{RemoteResolver, RemoteResult},
    project_repo::ProjectRepoState,
};

/// How many issues one refresh asks GitHub for.
pub const LIMIT: usize = 300;

/// Data older than this is read again when the sub-tab is opened.
pub const MAX_AGE: Duration = Duration::from_secs(2 * 60);

/// The Project tab's six sub-tabs, in the order of the approved mockup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProjectSub {
    #[default]
    Files,
    Changes,
    Issues,
    Prs,
    Ci,
    Commits,
}

impl ProjectSub {
    pub const ALL: [ProjectSub; 6] = [
        ProjectSub::Files,
        ProjectSub::Changes,
        ProjectSub::Issues,
        ProjectSub::Prs,
        ProjectSub::Ci,
        ProjectSub::Commits,
    ];
}

/// Whether opening the sub-tab reads again. `age` is `None` when nothing was read yet.
pub fn stale(age: Option<Duration>) -> bool {
    age.is_none_or(|age| age > MAX_AGE)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueState {
    Open,
    Closed,
}

impl IssueState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub state: IssueState,
    pub labels: Vec<String>,
    /// RFC 3339 in UTC, as GitHub prints it, so text order is time order.
    pub created_at: String,
    pub closed_at: Option<String>,
    pub url: String,
}

/// Converts typed GitHub issues from [`roomia_core::github`], newest first.
pub fn from_github_issues(raw: Vec<github::Issue>) -> Vec<Issue> {
    let mut issues: Vec<Issue> = raw
        .into_iter()
        .map(|raw| Issue {
            number: raw.number,
            title: raw.title,
            state: if raw.state.eq_ignore_ascii_case("closed") {
                IssueState::Closed
            } else {
                IssueState::Open
            },
            labels: raw.labels.into_iter().map(|label| label.name).collect(),
            created_at: raw.created_at,
            closed_at: raw.closed_at,
            url: raw.url,
        })
        .collect();
    issues.sort_by(|a, b| (&b.created_at, b.number).cmp(&(&a.created_at, a.number)));
    issues
}

/// The day of an RFC 3339 time.
pub fn day(time: &str) -> &str {
    time.get(..10).unwrap_or(time)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comment {
    pub author: String,
    pub created_at: String,
    pub body: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Detail {
    pub body: String,
    pub comments: Vec<Comment>,
}

/// Converts a typed GitHub issue detail from [`roomia_core::github`]. Carriage returns are dropped.
pub fn from_github_detail(raw: github::IssueDetail) -> Detail {
    let clean = |text: String| text.replace('\r', "").trim_end().to_owned();
    Detail {
        body: clean(raw.body),
        comments: raw
            .comments
            .into_iter()
            .map(|comment| Comment {
                author: comment
                    .author
                    .map(|author| author.login)
                    .filter(|login| !login.is_empty())
                    .unwrap_or_else(|| "unknown".to_owned()),
                created_at: comment.created_at,
                body: clean(comment.body),
            })
            .collect(),
    }
}

/// The issue numbers a commit message cites as `#N`. A `#N` glued to a word or a path
/// (`project#1`, `owner/repo#2`) names something else, and so does `#12ab`.
pub fn cited(message: &str) -> Vec<u64> {
    let glued = |ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '/' | '#' | '&');
    message
        .match_indices('#')
        .filter(|(at, _)| !message[..*at].chars().next_back().is_some_and(glued))
        .filter_map(|(at, _)| {
            let rest = &message[at + 1..];
            let end = rest
                .find(|ch: char| !ch.is_ascii_digit())
                .unwrap_or(rest.len());
            let after = rest[end..].chars().next();
            if after.is_some_and(|ch| ch.is_alphanumeric() || ch == '_') {
                return None;
            }
            rest[..end].parse().ok()
        })
        .collect()
}

/// The issues cited by commits of the current branch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cited {
    branch: HashSet<u64>,
    /// Cited by a commit that main reaches too.
    main: HashSet<u64>,
}

impl Cited {
    /// `log` is `git log -z --format=%H%x09%B` of the current branch: one NUL-ended
    /// `sha<TAB>message` record per commit. `on_main` holds the hashes main reaches.
    pub fn read(log: &str, on_main: &HashSet<&str>) -> Self {
        let mut out = Self::default();
        for record in log.split('\0') {
            let Some((sha, message)) = record.split_once('\t') else {
                continue;
            };
            let numbers = cited(message);
            if on_main.contains(sha.trim()) {
                out.main.extend(&numbers);
            }
            out.branch.extend(numbers);
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Work {
    NoCommit,
    /// Open, cited on the current branch, not on main yet.
    Committed,
    /// Open, cited by a commit that main reaches.
    Landed,
    Closed,
}

impl Work {
    pub const ALL: [Work; 4] = [Self::NoCommit, Self::Committed, Self::Landed, Self::Closed];

    pub fn of(issue: &Issue, cited: &Cited) -> Self {
        if issue.state == IssueState::Closed {
            Self::Closed
        } else if cited.main.contains(&issue.number) {
            Self::Landed
        } else if cited.branch.contains(&issue.number) {
            Self::Committed
        } else {
            Self::NoCommit
        }
    }

    /// The word on an issue's row.
    pub fn label(self) -> &'static str {
        match self {
            Self::NoCommit => "no commit",
            Self::Committed => "committed",
            Self::Landed => "on main",
            Self::Closed => "closed",
        }
    }

    /// The choice in the Work filter.
    pub fn choice(self) -> &'static str {
        match self {
            Self::NoCommit => "Open, no commit yet",
            Self::Committed => "Open, committed",
            Self::Landed => "Landed on main",
            Self::Closed => "Closed",
        }
    }
}

/// The filter row. `None` means "all".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filters {
    pub state: Option<IssueState>,
    pub category: Option<String>,
    pub work: Option<Work>,
    /// Part of the title, in any case.
    pub text: String,
}

impl Filters {
    /// The positions of the issues that pass every filter, in the list's order.
    pub fn apply(&self, issues: &[Issue], cited: &Cited) -> Vec<usize> {
        let text = self.text.trim().to_lowercase();
        issues
            .iter()
            .enumerate()
            .filter(|(_, issue)| {
                self.state.is_none_or(|state| issue.state == state)
                    && self
                        .category
                        .as_ref()
                        .is_none_or(|wanted| issue.labels.contains(wanted))
                    && self.work.is_none_or(|work| Work::of(issue, cited) == work)
                    && (text.is_empty() || issue.title.to_lowercase().contains(&text))
            })
            .map(|(at, _)| at)
            .collect()
    }
}

/// Every label found, once each, in name order.
pub fn categories(issues: &[Issue]) -> Vec<String> {
    let set: BTreeSet<&String> = issues.iter().flat_map(|issue| &issue.labels).collect();
    set.into_iter().cloned().collect()
}

/// What to say when the repository has no remote on GitHub.
pub const NOT_ON_GITHUB: &str = "This project is not on GitHub: it has no GitHub remote.";

/// Generation-tagged GitHub repository target bound to one [`RemoteResolver`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundTarget {
    resolver: RemoteResolver,
    repository: String,
    target_gen: u64,
}

impl BoundTarget {
    pub fn root(&self) -> &Path {
        self.resolver.root()
    }

    pub fn repository(&self) -> &str {
        &self.repository
    }

    #[cfg(test)]
    pub fn target_generation(&self) -> u64 {
        self.target_gen
    }
}

/// Generation token for one in-flight [`RemoteResolver::resolve`] call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolveToken {
    resolver: RemoteResolver,
    resolve_gen: u64,
    target_gen: u64,
}

impl ResolveToken {
    pub fn resolver(&self) -> &RemoteResolver {
        &self.resolver
    }
}

/// Result of applying a resolved GitHub remote to [`RemoteSession`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveOutcome {
    /// Superseded by a room/binding switch or a newer resolve call.
    Stale,
    /// Resolved to the same repository already bound in this session.
    Same(BoundTarget),
    /// Bound to a repository for the first time or after a remote change.
    Changed(BoundTarget),
    /// No GitHub remote is available or remote resolution failed.
    Unavailable(String),
}

/// Result of re-verifying the live Git remote right before mutating GitHub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteTargetCheck {
    /// The live Git remote still resolves to the bound repository.
    Matches,
    /// The live Git remote now points at a different GitHub repository.
    Changed { expected: String, actual: String },
    /// The repository no longer has a GitHub remote.
    NoGithubRemote,
    /// Reading or resolving the remote failed.
    ResolveFailed(String),
}

/// Re-resolves `target`'s Git remote before executing a GitHub write so a remote change on
/// disk can never mutate an earlier repository.
pub fn verify_write_target(
    target: &BoundTarget,
    git: impl FnOnce(&Path, &[&str]) -> Result<Vec<u8>, String>,
) -> WriteTargetCheck {
    match target.resolver.resolve(git) {
        Ok(Some(actual)) if actual == target.repository => WriteTargetCheck::Matches,
        Ok(Some(actual)) => WriteTargetCheck::Changed {
            expected: target.repository.clone(),
            actual,
        },
        Ok(None) => WriteTargetCheck::NoGithubRemote,
        Err(error) => WriteTargetCheck::ResolveFailed(error),
    }
}

/// Unified repository-binding and remote-resolution session shared by Project GitHub tabs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteSession {
    resolver: Option<RemoteResolver>,
    repository: Option<String>,
    remote_error: Option<String>,
    /// Bumped whenever the resolver changes, resets, or resolves to a different or unavailable
    /// repository so ABA switches (`A -> B -> A`) still reject earlier replies.
    target_gen: u64,
    /// Bumped on every resolve start, cancellation, or reset.
    resolve_gen: u64,
}

impl RemoteSession {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn has_binding(&self) -> bool {
        self.resolver.is_some()
    }

    pub fn repository(&self) -> Option<&str> {
        self.repository.as_deref()
    }

    pub fn remote_error(&self) -> Option<&str> {
        self.remote_error.as_deref()
    }

    #[cfg(feature = "snapshots")]
    pub fn set_remote_error(&mut self, error: Option<String>) {
        self.remote_error = error;
    }

    /// Synchronizes with `repo`'s current [`RemoteResolver`]. Returns `true` when the
    /// repository identity or tracking remote changed, clearing the resolved target and
    /// invalidating all earlier tokens.
    pub fn sync(&mut self, repo: &ProjectRepoState) -> bool {
        let next = RemoteResolver::new(repo);
        if self.resolver == next {
            return false;
        }
        self.resolver = next;
        self.repository = None;
        self.remote_error = None;
        self.target_gen = self.target_gen.wrapping_add(1);
        self.resolve_gen = self.resolve_gen.wrapping_add(1);
        true
    }

    /// Clears resolver, repository, and error, invalidating every earlier token.
    pub fn reset(&mut self) {
        self.resolver = None;
        self.repository = None;
        self.remote_error = None;
        self.target_gen = self.target_gen.wrapping_add(1);
        self.resolve_gen = self.resolve_gen.wrapping_add(1);
    }

    /// Drops the resolved repository after detecting a remote change while keeping the binding.
    pub fn invalidate_repository(&mut self, error: Option<String>) {
        self.repository = None;
        self.remote_error = error;
        self.target_gen = self.target_gen.wrapping_add(1);
        self.resolve_gen = self.resolve_gen.wrapping_add(1);
    }

    /// Invalidates any in-flight remote resolution without discarding an already bound target.
    pub fn cancel_resolve(&mut self) {
        self.resolve_gen = self.resolve_gen.wrapping_add(1);
    }

    /// Starts resolving the GitHub remote for `repo`'s current [`RemoteResolver`].
    pub fn begin_resolve(&mut self, repo: &ProjectRepoState) -> Option<ResolveToken> {
        let resolver = RemoteResolver::new(repo)?;
        if self.resolver.as_ref() != Some(&resolver) {
            self.resolver = Some(resolver.clone());
            self.repository = None;
            self.target_gen = self.target_gen.wrapping_add(1);
        }
        self.remote_error = None;
        self.resolve_gen = self.resolve_gen.wrapping_add(1);
        Some(ResolveToken {
            resolver,
            resolve_gen: self.resolve_gen,
            target_gen: self.target_gen,
        })
    }

    /// Applies a resolved remote result. Stale replies (room switch, upstream change, or
    /// superseded resolve) are dropped without modifying state.
    pub fn apply_resolve(
        &mut self,
        repo: &ProjectRepoState,
        token: &ResolveToken,
        resolved: Result<Option<String>, String>,
        no_github_message: &str,
    ) -> ResolveOutcome {
        if token.resolve_gen != self.resolve_gen
            || token.target_gen != self.target_gen
            || !token.resolver.is_current(repo)
            || self.resolver.as_ref() != Some(&token.resolver)
        {
            return ResolveOutcome::Stale;
        }
        match resolved {
            Ok(Some(repository)) => {
                self.remote_error = None;
                if self.repository.as_deref() == Some(repository.as_str()) {
                    ResolveOutcome::Same(BoundTarget {
                        resolver: token.resolver.clone(),
                        repository,
                        target_gen: self.target_gen,
                    })
                } else {
                    self.target_gen = self.target_gen.wrapping_add(1);
                    self.repository = Some(repository.clone());
                    ResolveOutcome::Changed(BoundTarget {
                        resolver: token.resolver.clone(),
                        repository,
                        target_gen: self.target_gen,
                    })
                }
            }
            Ok(None) => {
                self.target_gen = self.target_gen.wrapping_add(1);
                self.repository = None;
                self.remote_error = Some(no_github_message.to_owned());
                ResolveOutcome::Unavailable(no_github_message.to_owned())
            }
            Err(error) => {
                self.target_gen = self.target_gen.wrapping_add(1);
                self.repository = None;
                self.remote_error = Some(error.clone());
                ResolveOutcome::Unavailable(error)
            }
        }
    }

    /// Returns the currently bound target only when it still matches `repo`.
    pub fn current_target(&self, repo: &ProjectRepoState) -> Option<BoundTarget> {
        let resolver = self.resolver.as_ref()?;
        if !resolver.is_current(repo) {
            return None;
        }
        let repository = self.repository.as_ref()?.clone();
        Some(BoundTarget {
            resolver: resolver.clone(),
            repository,
            target_gen: self.target_gen,
        })
    }

    /// Checks that `target` is still the active repository target for `repo`.
    pub fn is_current_target(&self, repo: &ProjectRepoState, target: &BoundTarget) -> bool {
        self.target_gen == target.target_gen
            && self.resolver.as_ref() == Some(&target.resolver)
            && self.repository.as_deref() == Some(target.repository.as_str())
            && target.resolver.is_current(repo)
    }

    /// Unwraps `result` only when both `target` and `repo` are still current.
    pub fn accept_result<T>(
        &self,
        repo: &ProjectRepoState,
        target: &BoundTarget,
        result: RemoteResult<T>,
    ) -> Option<Result<T, String>> {
        if !self.is_current_target(repo, target) {
            return None;
        }
        result.into_current(repo, &target.repository)
    }
}

/// Snapshot of one issues list refresh for the active repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssuesSnapshot {
    pub issues: Vec<Issue>,
    pub cited: Cited,
    pub categories: Vec<String>,
    pub git_error: Option<String>,
}

/// Generation-guarded pure state for the Project tab's Issues sub-tab.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectIssuesState {
    remote: RemoteSession,
    data: Option<IssuesSnapshot>,
    list_error: Option<String>,
    list_gen: u64,
    filters: Filters,
    visible: Vec<usize>,
    selected: Option<u64>,
    detail: Option<Result<Detail, String>>,
    detail_gen: u64,
}

impl ProjectIssuesState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Synchronizes with `repo`'s current [`RemoteResolver`]. Clears loaded issues, selection,
    /// detail, and errors whenever the repository identity or tracking remote changes.
    pub fn sync_repo(&mut self, repo: &ProjectRepoState) -> bool {
        if !self.remote.sync(repo) {
            return false;
        }
        self.clear_repository_data();
        true
    }

    /// Cancels in-flight remote, list, and detail replies (e.g. when hiding the sub-tab).
    pub fn cancel_in_flight(&mut self) {
        self.remote.cancel_resolve();
        self.list_gen = self.list_gen.wrapping_add(1);
        self.detail_gen = self.detail_gen.wrapping_add(1);
    }

    /// Clears repository data and invalidates the bound target after detecting a remote change.
    pub fn invalidate_for_remote_change(&mut self, error: String) {
        self.remote.invalidate_repository(Some(error));
        self.clear_repository_data();
    }

    fn clear_repository_data(&mut self) {
        self.list_gen = self.list_gen.wrapping_add(1);
        self.detail_gen = self.detail_gen.wrapping_add(1);
        self.data = None;
        self.list_error = None;
        self.visible.clear();
        self.selected = None;
        self.detail = None;
    }

    pub fn repository(&self) -> Option<&str> {
        self.remote.repository()
    }

    pub fn error(&self) -> Option<&str> {
        self.remote.remote_error().or(self.list_error.as_deref())
    }

    pub fn set_error(&mut self, error: Option<String>) {
        self.list_error = error;
    }

    pub fn data(&self) -> Option<&IssuesSnapshot> {
        self.data.as_ref()
    }

    pub fn visible(&self) -> &[usize] {
        &self.visible
    }

    pub fn filters(&self) -> &Filters {
        &self.filters
    }

    pub fn filters_mut(&mut self) -> &mut Filters {
        &mut self.filters
    }

    pub fn apply_filters(&mut self) {
        self.visible = self.data.as_ref().map_or_else(Vec::new, |data| {
            self.filters.apply(&data.issues, &data.cited)
        });
    }

    pub fn selected(&self) -> Option<u64> {
        self.selected
    }

    pub fn detail(&self) -> Option<&Result<Detail, String>> {
        self.detail.as_ref()
    }

    pub fn set_detail_error(&mut self, error: String) {
        self.detail = Some(Err(error));
    }

    pub fn current_target(&self, repo: &ProjectRepoState) -> Option<BoundTarget> {
        self.remote.current_target(repo)
    }

    pub fn is_current_target(&self, repo: &ProjectRepoState, target: &BoundTarget) -> bool {
        self.remote.is_current_target(repo, target)
    }

    pub fn accept_result<T>(
        &self,
        repo: &ProjectRepoState,
        target: &BoundTarget,
        result: RemoteResult<T>,
    ) -> Option<Result<T, String>> {
        self.remote.accept_result(repo, target, result)
    }

    pub fn begin_resolve(&mut self, repo: &ProjectRepoState) -> Option<ResolveToken> {
        self.sync_repo(repo);
        self.list_error = None;
        self.remote.begin_resolve(repo)
    }

    pub fn apply_resolve(
        &mut self,
        repo: &ProjectRepoState,
        token: &ResolveToken,
        resolved: Result<Option<String>, String>,
    ) -> ResolveOutcome {
        let outcome = self
            .remote
            .apply_resolve(repo, token, resolved, NOT_ON_GITHUB);
        if matches!(
            outcome,
            ResolveOutcome::Changed(_) | ResolveOutcome::Unavailable(_)
        ) {
            self.clear_repository_data();
        }
        outcome
    }

    pub fn begin_list_load(
        &mut self,
        repo: &ProjectRepoState,
        target: &BoundTarget,
    ) -> Option<u64> {
        if !self.remote.is_current_target(repo, target) {
            return None;
        }
        self.list_gen = self.list_gen.wrapping_add(1);
        Some(self.list_gen)
    }

    /// Applies an issues list reply if both `generation` and `target` are still current.
    /// Returns `None` when stale, `Some(true)` on success, and `Some(false)` on failure.
    pub fn apply_list(
        &mut self,
        repo: &ProjectRepoState,
        target: &BoundTarget,
        generation: u64,
        result: RemoteResult<Vec<github::Issue>>,
        cited: Result<Cited, String>,
    ) -> Option<bool> {
        if generation != self.list_gen {
            return None;
        }
        let result = self.remote.accept_result(repo, target, result)?;
        match result {
            Ok(raw_issues) => {
                let issues = from_github_issues(raw_issues);
                let (cited, git_error) = match cited {
                    Ok(cited) => (cited, None),
                    Err(error) => (Cited::default(), error.lines().next().map(str::to_owned)),
                };
                let data = IssuesSnapshot {
                    categories: categories(&issues),
                    issues,
                    cited,
                    git_error,
                };
                if self
                    .filters
                    .category
                    .as_ref()
                    .is_some_and(|label| !data.categories.contains(label))
                {
                    self.filters.category = None;
                }
                self.selected = self
                    .selected
                    .filter(|number| data.issues.iter().any(|issue| issue.number == *number));
                self.data = Some(data);
                self.list_error = None;
                self.apply_filters();
                Some(true)
            }
            Err(error) => {
                self.list_error = Some(error);
                Some(false)
            }
        }
    }

    pub fn select_issue(&mut self, number: u64) -> bool {
        if self.selected == Some(number) && !matches!(self.detail, Some(Err(_))) {
            return false;
        }
        self.selected = Some(number);
        self.detail = None;
        self.detail_gen = self.detail_gen.wrapping_add(1);
        true
    }

    pub fn preselect_created(&mut self, number: u64) {
        self.selected = Some(number);
        self.detail = None;
        self.detail_gen = self.detail_gen.wrapping_add(1);
    }

    pub fn close_detail(&mut self) {
        self.selected = None;
        self.detail = None;
        self.detail_gen = self.detail_gen.wrapping_add(1);
    }

    pub fn begin_detail_load(
        &mut self,
        repo: &ProjectRepoState,
    ) -> Option<(BoundTarget, u64, u64)> {
        let number = self.selected?;
        let target = self.remote.current_target(repo)?;
        self.detail_gen = self.detail_gen.wrapping_add(1);
        Some((target, number, self.detail_gen))
    }

    /// Applies an issue detail reply if `generation`, `number`, and `target` are still current.
    /// Returns `None` when stale, `Some(true)` on success, and `Some(false)` on failure.
    pub fn apply_detail(
        &mut self,
        repo: &ProjectRepoState,
        target: &BoundTarget,
        generation: u64,
        number: u64,
        result: RemoteResult<github::IssueDetail>,
    ) -> Option<bool> {
        if generation != self.detail_gen || self.selected != Some(number) {
            return None;
        }
        let result = self.remote.accept_result(repo, target, result)?;
        let ok = result.is_ok();
        self.detail = Some(result.map(from_github_detail));
        Some(ok)
    }
}

/// The remote name of an upstream tracking ref like `origin/main`.
pub fn remote_name(upstream: &str) -> Option<&str> {
    upstream
        .split_once('/')
        .map(|(remote, _)| remote)
        .filter(|remote| !remote.is_empty())
}

/// A remote on a custom host that `gh auth status --hostname` may know as GitHub Enterprise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostCandidate {
    pub host: String,
    /// `HOST/OWNER/REPO` target to pass to the remote service when `gh` knows `host`.
    pub repository: String,
}

/// How to target GitHub for a repository's configured remotes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteTarget {
    /// A known GitHub (`OWNER/REPO`) or GitHub Enterprise (`HOST/OWNER/REPO`) repository.
    Repository(String),
    /// A dotless SSH host alias (e.g. `git@work:owner/repo.git`) that only `gh` resolves.
    SshAlias,
    /// Non-GitHub-named remotes whose host `gh auth status --hostname` may still know as GHE.
    CheckHosts(Vec<HostCandidate>),
    /// No remote that could be on GitHub.
    NotOnGithub,
}

enum ParsedRemote {
    Direct(String),
    SshAlias,
    OtherHost(HostCandidate),
}

fn split_remote_url(url: &str) -> Option<(&str, &str, bool)> {
    if let Some((scheme, rest)) = url.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        if scheme == "file" {
            return None;
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        Some((authority, path, scheme.contains("ssh")))
    } else {
        // `user@host:path` is ssh; anything else, a drive letter included, is a local path.
        let (host, path) = url.split_once(':')?;
        if host.len() > 1 && !host.contains(['/', '\\']) {
            Some((host, path, true))
        } else {
            None
        }
    }
}

fn parse_remote_url(url: &str) -> Option<ParsedRemote> {
    let (authority, path, ssh) = split_remote_url(url)?;
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    // A dotless ssh host is an alias from the ssh config, which only `gh` resolves.
    if ssh && !host.contains('.') {
        return Some(ParsedRemote::SshAlias);
    }
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    if repo.contains('/') {
        return None;
    }
    let valid = |part: &str| {
        !part.is_empty()
            && !matches!(part, "." | "..")
            && !part.starts_with('-')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    if !valid(owner) || !valid(repo) {
        return None;
    }
    if matches!(
        host.as_str(),
        "github.com" | "ssh.github.com" | "www.github.com"
    ) {
        Some(ParsedRemote::Direct(format!("{owner}/{repo}")))
    } else if host.contains("github") || host.ends_with(".ghe.com") {
        Some(ParsedRemote::Direct(format!("{host}/{owner}/{repo}")))
    } else {
        Some(ParsedRemote::OtherHost(HostCandidate {
            repository: format!("{host}/{owner}/{repo}"),
            host,
        }))
    }
}

/// Reads `git remote -v`. `None` when some remote is, or may be, on GitHub; otherwise the
/// hosts of the other remotes, which `gh` may still know as GitHub Enterprise.
pub fn other_hosts(remotes: &str) -> Option<Vec<String>> {
    let mut hosts = BTreeSet::new();
    for url in remotes
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
    {
        let Some((authority, _, ssh)) = split_remote_url(url) else {
            continue;
        };
        let host = authority.rsplit('@').next().unwrap_or(authority);
        let host = host.split(':').next().unwrap_or(host).to_lowercase();
        // A dotless ssh host is an alias from the ssh config, which only `gh` resolves.
        if host.contains("github") || host.ends_with(".ghe.com") || (ssh && !host.contains('.')) {
            return None;
        }
        hosts.insert(host);
    }
    Some(hosts.into_iter().collect())
}

/// Reads `git remote -v` and determines how to target GitHub for this repository.
/// Prefers `preferred_remote` (when given), then `origin`, then any other remote,
/// preferring `(fetch)` entries over `(push)`.
pub fn remote_target(remotes: &str, preferred_remote: Option<&str>) -> RemoteTarget {
    if let Some(hosts) = other_hosts(remotes) {
        if hosts.is_empty() {
            return RemoteTarget::NotOnGithub;
        }
        let mut other: Vec<(u8, HostCandidate)> = Vec::new();
        for line in remotes.lines() {
            let mut parts = line.split_whitespace();
            let (Some(name), Some(url)) = (parts.next(), parts.next()) else {
                continue;
            };
            let Some(ParsedRemote::OtherHost(candidate)) = parse_remote_url(url) else {
                continue;
            };
            let push_penalty = u8::from(parts.next() == Some("(push)"));
            let name_rank = if preferred_remote.is_some_and(|preferred| name == preferred) {
                0
            } else if name == "origin" {
                2
            } else {
                4
            };
            other.push((name_rank + push_penalty, candidate));
        }
        if other.is_empty() {
            return RemoteTarget::NotOnGithub;
        }
        other.sort_by_key(|(rank, _)| *rank);
        let mut candidates = Vec::new();
        for (_, candidate) in other {
            if !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
        return RemoteTarget::CheckHosts(candidates);
    }

    let mut best_direct: Option<(u8, RemoteTarget)> = None;
    for line in remotes.lines() {
        let mut parts = line.split_whitespace();
        let (Some(name), Some(url)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Some(parsed) = parse_remote_url(url) else {
            continue;
        };
        let push_penalty = u8::from(parts.next() == Some("(push)"));
        let name_rank = if preferred_remote.is_some_and(|preferred| name == preferred) {
            0
        } else if name == "origin" {
            2
        } else {
            4
        };
        let rank = name_rank + push_penalty;
        let target = match parsed {
            ParsedRemote::Direct(repo) => RemoteTarget::Repository(repo),
            ParsedRemote::SshAlias => RemoteTarget::SshAlias,
            ParsedRemote::OtherHost(_) => continue,
        };
        if best_direct
            .as_ref()
            .is_none_or(|(best_rank, _)| rank < *best_rank)
        {
            best_direct = Some((rank, target));
        }
    }
    best_direct.map_or(RemoteTarget::NotOnGithub, |(_, target)| target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_issue(
        number: u64,
        title: &str,
        state: &str,
        created_at: &str,
        closed_at: Option<&str>,
        labels: &[&str],
    ) -> github::Issue {
        github::Issue {
            number,
            title: title.to_owned(),
            state: state.to_owned(),
            labels: labels
                .iter()
                .map(|name| github::Label {
                    name: (*name).to_owned(),
                })
                .collect(),
            author: None,
            created_at: created_at.to_owned(),
            closed_at: closed_at.map(str::to_owned),
            url: format!("https://github.com/example/repo/issues/{number}"),
        }
    }

    fn issues() -> Vec<Issue> {
        from_github_issues(vec![
            raw_issue(
                3,
                "Older open bug",
                "OPEN",
                "2026-01-01T10:00:00Z",
                None,
                &["bug"],
            ),
            raw_issue(
                9,
                "Newest feature",
                "OPEN",
                "2026-03-01T10:00:00Z",
                None,
                &["ui", "bug"],
            ),
            raw_issue(
                5,
                "Done thing",
                "CLOSED",
                "2026-02-01T10:00:00Z",
                Some("2026-02-02T10:00:00Z"),
                &[],
            ),
            raw_issue(7, "Half done", "OPEN", "2026-02-15T10:00:00Z", None, &[]),
        ])
    }

    /// Commit `a1` is on main; `b2` and `c3` are only on the branch.
    fn sample_cited() -> Cited {
        let log = "c3\tWork on the older bug (#3)\n\0\
                   b2\tPolish\n\nRefs #5.\n\0\
                   a1\tMerge the half done thing\n\nFixes #7\n\0";
        Cited::read(log, &HashSet::from(["a1", "zz"]))
    }

    fn numbers(issues: &[Issue], filters: &Filters) -> Vec<u64> {
        filters
            .apply(issues, &sample_cited())
            .into_iter()
            .map(|at| issues[at].number)
            .collect()
    }

    #[test]
    fn converts_the_list_newest_first() {
        let issues = issues();
        let order: Vec<_> = issues.iter().map(|issue| issue.number).collect();
        assert_eq!(order, [9, 7, 5, 3]);
        assert_eq!(issues[0].labels, ["ui", "bug"]);
        assert_eq!(issues[2].state, IssueState::Closed);
        assert_eq!(issues[2].closed_at.as_deref(), Some("2026-02-02T10:00:00Z"));
        assert_eq!(issues[3].closed_at, None);
        assert_eq!(day(&issues[3].created_at), "2026-01-01");
        assert_eq!(categories(&issues), ["bug", "ui"]);
        assert_eq!(from_github_issues(Vec::new()), Vec::new());
    }

    #[test]
    fn converts_the_body_and_comments_of_one_issue() {
        let detail = from_github_detail(github::IssueDetail {
            issue: raw_issue(3, "Bug", "OPEN", "2026-01-01T10:00:00Z", None, &[]),
            body: "Line one\r\nLine two\r\n".to_owned(),
            comments: vec![
                github::Comment {
                    author: Some(github::Author {
                        login: "someone".to_owned(),
                    }),
                    body: "Seen".to_owned(),
                    created_at: "2026-01-02T00:00:00Z".to_owned(),
                    url: String::new(),
                },
                github::Comment {
                    author: None,
                    body: "Gone".to_owned(),
                    created_at: "2026-01-03T00:00:00Z".to_owned(),
                    url: String::new(),
                },
            ],
        });
        assert_eq!(detail.body, "Line one\nLine two");
        assert_eq!(detail.comments[0].author, "someone");
        assert_eq!(detail.comments[1].author, "unknown");
        assert_eq!(
            from_github_detail(github::IssueDetail {
                issue: raw_issue(3, "Bug", "OPEN", "2026-01-01T10:00:00Z", None, &[]),
                body: String::new(),
                comments: Vec::new(),
            }),
            Detail::default()
        );
    }

    #[test]
    fn a_commit_cites_only_whole_issue_numbers() {
        assert_eq!(cited("Fix (#92), refs #7.\n\nCloses #3"), [92, 7, 3]);
        assert_eq!(cited("#1 first"), [1]);
        assert_eq!(cited("é #4: ok"), [4]);
        assert!(cited("project#1 owner/repo#2 &#39; ##5 #12ab #6_x # 8 #").is_empty());
    }

    #[test]
    fn work_state_follows_the_branch_and_main() {
        let cited = sample_cited();
        let works: Vec<_> = issues()
            .iter()
            .map(|issue| (issue.number, Work::of(issue, &cited)))
            .collect();
        assert_eq!(
            works,
            [
                (9, Work::NoCommit),
                (7, Work::Landed),
                // A closed issue stays closed whatever cites it.
                (5, Work::Closed),
                (3, Work::Committed),
            ]
        );
        // Without a main branch nothing has landed.
        let log = "a1\tFixes #7\0";
        let unlanded = Cited::read(log, &HashSet::new());
        assert_eq!(Work::of(&issues()[1], &unlanded), Work::Committed);
    }

    #[test]
    fn filters_combine_and_keep_the_order() {
        let issues = issues();
        let all = Filters::default();
        assert_eq!(numbers(&issues, &all), [9, 7, 5, 3]);
        let open = Filters {
            state: Some(IssueState::Open),
            ..all.clone()
        };
        assert_eq!(numbers(&issues, &open), [9, 7, 3]);
        let closed = Filters {
            state: Some(IssueState::Closed),
            ..all.clone()
        };
        assert_eq!(numbers(&issues, &closed), [5]);
        let bug = Filters {
            category: Some("bug".into()),
            ..all.clone()
        };
        assert_eq!(numbers(&issues, &bug), [9, 3]);
        for (work, expected) in Work::ALL.into_iter().zip([9, 3, 7, 5]) {
            let filters = Filters {
                work: Some(work),
                ..all.clone()
            };
            assert_eq!(numbers(&issues, &filters), [expected], "{work:?}");
        }
        let text = Filters {
            text: " DONE ".into(),
            ..all.clone()
        };
        assert_eq!(numbers(&issues, &text), [7, 5]);
        let both = Filters {
            text: "done".into(),
            ..open
        };
        assert_eq!(numbers(&issues, &both), [7]);
    }

    #[test]
    fn opening_reads_again_after_two_minutes() {
        assert!(stale(None));
        assert!(!stale(Some(Duration::from_secs(120))));
        assert!(stale(Some(Duration::from_secs(121))));
    }

    #[test]
    fn only_remotes_off_github_are_named() {
        for url in [
            "https://github.com/example/repo.git",
            "git@github.com:example/repo.git",
            "ssh://git@ssh.github.com:443/example/repo.git",
            "git@work:example/repo.git",
            "https://acme.ghe.com/example/repo",
        ] {
            let remotes = format!("origin\t{url} (fetch)\n");
            assert_eq!(other_hosts(&remotes), None, "{url}");
        }
        assert_eq!(other_hosts(""), Some(Vec::new()));
        let remotes = "a\t/srv/repo.git (fetch)\n\
                       b\tfile:///srv/repo.git (fetch)\n\
                       c\tC:\\repo (fetch)\n\
                       d\thttps://user@GitLab.com:8443/example/repo (fetch)\n\
                       d\thttps://user@GitLab.com:8443/example/repo (push)\n";
        assert_eq!(other_hosts(remotes), Some(vec!["gitlab.com".to_owned()]));
    }

    #[test]
    fn resolves_github_enterprise_and_ssh_alias_targets() {
        for url in [
            "https://github.com/example/repo.git",
            "https://token@github.com/example/repo.git",
            "git@github.com:example/repo.git",
            "ssh://git@ssh.github.com:443/example/repo.git",
            "https://www.github.com/example/repo/",
        ] {
            let remotes = format!("origin\t{url} (fetch)\n");
            assert_eq!(
                remote_target(&remotes, None),
                RemoteTarget::Repository("example/repo".to_owned()),
                "{url}"
            );
        }
        assert_eq!(
            remote_target("origin\thttps://acme.ghe.com/example/repo (fetch)\n", None),
            RemoteTarget::Repository("acme.ghe.com/example/repo".to_owned())
        );
        assert_eq!(
            remote_target(
                "origin\thttps://github.corp.example/example/repo.git (fetch)\n",
                None
            ),
            RemoteTarget::Repository("github.corp.example/example/repo".to_owned())
        );
        assert_eq!(
            remote_target("origin\tgit@work:example/repo.git (fetch)\n", None),
            RemoteTarget::SshAlias
        );
        let multi = "upstream\thttps://github.com/org/main.git (fetch)\n\
                     origin\thttps://github.com/me/fork.git (fetch)\n";
        assert_eq!(
            remote_target(multi, Some("upstream")),
            RemoteTarget::Repository("org/main".to_owned())
        );
        assert_eq!(
            remote_target(multi, None),
            RemoteTarget::Repository("me/fork".to_owned())
        );
        assert_eq!(remote_name("upstream/main"), Some("upstream"));
        assert_eq!(remote_name("main"), None);

        let custom_host = "a\t/srv/repo.git (fetch)\n\
                           b\tfile:///srv/repo.git (fetch)\n\
                           c\tC:\\repo (fetch)\n\
                           d\thttps://user@GitLab.com:8443/example/repo (fetch)\n\
                           d\thttps://user@GitLab.com:8443/example/repo (push)\n";
        assert_eq!(
            remote_target(custom_host, None),
            RemoteTarget::CheckHosts(vec![HostCandidate {
                host: "gitlab.com".to_owned(),
                repository: "gitlab.com/example/repo".to_owned(),
            }])
        );
        assert_eq!(
            remote_target("e\thttps://github.com/../repo.git (fetch)\n", None),
            RemoteTarget::NotOnGithub
        );
        assert_eq!(remote_target("", None), RemoteTarget::NotOnGithub);
    }

    fn refresh_repo(repo: &mut ProjectRepoState, root: &str, upstream: Option<&str>) {
        let req = repo.begin_refresh().unwrap();
        repo.apply_result(
            &req,
            Ok(roomia_core::project_git::RepoState {
                root: root.into(),
                head: roomia_core::project_git::HeadState::Branch {
                    name: "main".into(),
                },
                head_oid: None,
                upstream: upstream.map(|name| roomia_core::project_git::Upstream {
                    name: name.to_owned(),
                    ahead: 0,
                    behind: 0,
                    gone: false,
                }),
                empty: false,
            }),
        );
    }

    fn ready_repo(workspace: &str, root: &str, upstream: Option<&str>) -> ProjectRepoState {
        let mut repo = ProjectRepoState::new();
        repo.set_workspace(Some(workspace.into()));
        refresh_repo(&mut repo, root, upstream);
        repo
    }

    #[test]
    fn remote_session_drops_stale_resolve_and_results_across_room_and_remote_changes() {
        let mut repo = ready_repo("/room-a", "/room-a", Some("origin/main"));
        let mut session = RemoteSession::new();
        let token_old = session.begin_resolve(&repo).unwrap();
        let token_current = session.begin_resolve(&repo).unwrap();

        // Superseded resolve token is rejected.
        assert_eq!(
            session.apply_resolve(
                &repo,
                &token_old,
                Ok(Some("me/stale".to_owned())),
                NOT_ON_GITHUB
            ),
            ResolveOutcome::Stale
        );

        let ResolveOutcome::Changed(target_a) = session.apply_resolve(
            &repo,
            &token_current,
            Ok(Some("me/fork".to_owned())),
            NOT_ON_GITHUB,
        ) else {
            panic!("expected Changed");
        };
        assert_eq!(target_a.repository(), "me/fork");
        let stale_reply = super::super::project_remote::RemoteRequest::new(&repo, "me/fork")
            .unwrap()
            .run(|_| Ok("from-fork"));

        // Switching upstream remote and back (ABA) invalidates the earlier target generation.
        refresh_repo(&mut repo, "/room-a", Some("upstream/main"));
        assert!(session.sync(&repo));
        assert_eq!(session.current_target(&repo), None);
        assert_eq!(session.accept_result(&repo, &target_a, stale_reply), None);

        let late_after_aba = super::super::project_remote::RemoteRequest::new(&repo, "me/fork")
            .unwrap()
            .run(|_| Ok("late-aba"));
        refresh_repo(&mut repo, "/room-a", Some("origin/main"));
        assert!(session.sync(&repo));
        let token_back = session.begin_resolve(&repo).unwrap();
        let ResolveOutcome::Changed(target_back) = session.apply_resolve(
            &repo,
            &token_back,
            Ok(Some("me/fork".to_owned())),
            NOT_ON_GITHUB,
        ) else {
            panic!("expected Changed after ABA");
        };
        assert_ne!(
            target_back.target_generation(),
            target_a.target_generation()
        );
        assert_eq!(
            session.accept_result(&repo, &target_a, late_after_aba),
            None
        );

        // Switching rooms invalidates an in-flight resolve for the previous room.
        let token_room_a = session.begin_resolve(&repo).unwrap();
        repo.set_workspace(Some("/room-b".into()));
        refresh_repo(&mut repo, "/room-b", Some("origin/main"));
        assert_eq!(
            session.apply_resolve(
                &repo,
                &token_room_a,
                Ok(Some("me/fork".to_owned())),
                NOT_ON_GITHUB
            ),
            ResolveOutcome::Stale
        );
    }

    #[test]
    fn issues_state_clears_data_and_drops_stale_replies_on_remote_change() {
        let mut repo = ready_repo("/work", "/work", Some("origin/main"));
        let mut state = ProjectIssuesState::new();

        // Bind to me/fork and load one issue plus its detail.
        let token1 = state.begin_resolve(&repo).unwrap();
        let ResolveOutcome::Changed(target_fork) =
            state.apply_resolve(&repo, &token1, Ok(Some("me/fork".to_owned())))
        else {
            panic!("expected Changed");
        };
        let list_gen_fork = state.begin_list_load(&repo, &target_fork).unwrap();
        let fork_list = super::super::project_remote::RemoteRequest::new(&repo, "me/fork")
            .unwrap()
            .run(|_| {
                Ok(vec![raw_issue(
                    7,
                    "Fork issue",
                    "OPEN",
                    "2026-03-01T10:00:00Z",
                    None,
                    &[],
                )])
            });
        assert_eq!(
            state.apply_list(
                &repo,
                &target_fork,
                list_gen_fork,
                fork_list,
                Ok(Cited::default())
            ),
            Some(true)
        );
        assert!(state.select_issue(7));
        let (detail_target, detail_num, detail_gen_fork) = state.begin_detail_load(&repo).unwrap();
        assert_eq!(detail_num, 7);

        // Prepare a late list and detail reply from me/fork.
        let late_fork_list = super::super::project_remote::RemoteRequest::new(&repo, "me/fork")
            .unwrap()
            .run(|_| {
                Ok(vec![raw_issue(
                    99,
                    "Stale fork issue",
                    "OPEN",
                    "2026-03-02T10:00:00Z",
                    None,
                    &[],
                )])
            });
        let late_fork_detail = super::super::project_remote::RemoteRequest::new(&repo, "me/fork")
            .unwrap()
            .run(|_| {
                Ok(github::IssueDetail {
                    issue: raw_issue(7, "Fork issue", "OPEN", "2026-03-01T10:00:00Z", None, &[]),
                    body: "Stale body".to_owned(),
                    comments: Vec::new(),
                })
            });

        // Remote URL changes on disk (same upstream name origin/main) to org/project.
        let token2 = state.begin_resolve(&repo).unwrap();
        let ResolveOutcome::Changed(target_org) =
            state.apply_resolve(&repo, &token2, Ok(Some("org/project".to_owned())))
        else {
            panic!("expected Changed on remote URL switch");
        };
        assert_eq!(state.repository(), Some("org/project"));
        assert!(state.data().is_none());
        assert_eq!(state.selected(), None);
        assert!(state.detail().is_none());

        // Late replies from me/fork are dropped.
        assert_eq!(
            state.apply_list(
                &repo,
                &target_fork,
                list_gen_fork,
                late_fork_list,
                Ok(Cited::default())
            ),
            None
        );
        assert_eq!(
            state.apply_detail(&repo, &detail_target, detail_gen_fork, 7, late_fork_detail),
            None
        );
        assert!(state.data().is_none());

        // Load org/project, then remove GitHub remote: old issues must disappear.
        let list_gen_org = state.begin_list_load(&repo, &target_org).unwrap();
        let org_list = super::super::project_remote::RemoteRequest::new(&repo, "org/project")
            .unwrap()
            .run(|_| {
                Ok(vec![raw_issue(
                    1,
                    "Org issue",
                    "OPEN",
                    "2026-03-03T10:00:00Z",
                    None,
                    &[],
                )])
            });
        assert_eq!(
            state.apply_list(
                &repo,
                &target_org,
                list_gen_org,
                org_list,
                Ok(Cited::default())
            ),
            Some(true)
        );
        assert_eq!(state.data().unwrap().issues[0].title, "Org issue");

        let token3 = state.begin_resolve(&repo).unwrap();
        assert_eq!(
            state.apply_resolve(&repo, &token3, Ok(None)),
            ResolveOutcome::Unavailable(NOT_ON_GITHUB.to_owned())
        );
        assert!(state.data().is_none());
        assert_eq!(state.repository(), None);
        assert_eq!(state.error(), Some(NOT_ON_GITHUB));

        // Upstream remote change also clears everything cleanly.
        refresh_repo(&mut repo, "/work", Some("upstream/main"));
        assert!(state.sync_repo(&repo));
        assert_eq!(state.error(), None);
    }

    #[test]
    fn verify_write_target_blocks_mutation_when_remote_changed_or_removed() {
        let repo = ready_repo("/work", "/work", Some("origin/main"));
        let mut state = ProjectIssuesState::new();
        let token = state.begin_resolve(&repo).unwrap();
        let ResolveOutcome::Changed(target) =
            state.apply_resolve(&repo, &token, Ok(Some("me/fork".to_owned())))
        else {
            panic!("expected Changed");
        };

        assert_eq!(
            verify_write_target(&target, |_, _| {
                Ok(b"origin https://github.com/me/fork.git (fetch)\n".to_vec())
            }),
            WriteTargetCheck::Matches
        );
        assert_eq!(
            verify_write_target(&target, |_, _| {
                Ok(b"origin https://github.com/org/other.git (fetch)\n".to_vec())
            }),
            WriteTargetCheck::Changed {
                expected: "me/fork".to_owned(),
                actual: "org/other".to_owned(),
            }
        );
        assert_eq!(
            verify_write_target(&target, |_, _| Ok(Vec::new())),
            WriteTargetCheck::NoGithubRemote
        );

        state.invalidate_for_remote_change("Remote changed".to_owned());
        assert_eq!(state.repository(), None);
        assert_eq!(state.error(), Some("Remote changed"));
        assert!(!state.is_current_target(&repo, &target));
    }
}

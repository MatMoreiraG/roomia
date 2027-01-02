//! State of the Project tab's PRs sub-tab, pure: paginated pull request list, selected pull
//! request detail (checks, changed files, comments, reviews), selected file bounded diff, and
//! independent loading/error states with generation-based stale-reply rejection.
//!
//! No GPUI types and no I/O: the view runs GitHub reads off-thread through
//! [`super::project_remote`] and feeds results back here.

use std::collections::HashMap;

use roomia_core::{
    github,
    project_git::{DEFAULT_MAX_DIFF_BYTES, DiffText},
};

use super::{
    project_issues::{BoundTarget, RemoteSession, ResolveOutcome, ResolveToken},
    project_remote::RemoteResult,
    project_repo::ProjectRepoState,
};

/// Default number of pull requests revealed per page in the list.
pub const DEFAULT_PAGE_SIZE: usize = 30;

/// Filter for which pull request states to list from GitHub.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PullFilterState {
    #[default]
    Open,
    Closed,
    All,
}

impl PullFilterState {
    pub const ALL: [PullFilterState; 3] = [Self::Open, Self::Closed, Self::All];

    pub fn to_github(self) -> github::State {
        match self {
            Self::Open => github::State::Open,
            Self::Closed => github::State::Closed,
            Self::All => github::State::All,
        }
    }
}

/// Lifecycle state of one pull request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullState {
    Open,
    Draft,
    Merged,
    Closed,
}

impl PullState {
    fn from_github(state: &str, is_draft: bool) -> Self {
        if state.eq_ignore_ascii_case("merged") {
            Self::Merged
        } else if state.eq_ignore_ascii_case("closed") {
            Self::Closed
        } else if is_draft {
            Self::Draft
        } else {
            Self::Open
        }
    }
}

/// Rollup outcome of one status check or check run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    Passed,
    Failed,
    Pending,
    Neutral,
}

/// One check entry in a pull request's status check rollup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckItem {
    pub name: String,
    pub workflow: Option<String>,
    pub outcome: CheckOutcome,
    pub detail: String,
}

impl CheckItem {
    fn from_github(check: github::Check) -> Self {
        match check {
            github::Check::CheckRun {
                name,
                status,
                conclusion,
                workflow_name,
                ..
            } => {
                let (outcome, detail) = if !status.eq_ignore_ascii_case("completed") {
                    (CheckOutcome::Pending, status.to_ascii_lowercase())
                } else {
                    match conclusion.as_deref() {
                        Some(c) if c.eq_ignore_ascii_case("success") => {
                            (CheckOutcome::Passed, c.to_ascii_lowercase())
                        }
                        Some(c)
                            if c.eq_ignore_ascii_case("failure")
                                || c.eq_ignore_ascii_case("timed_out")
                                || c.eq_ignore_ascii_case("startup_failure")
                                || c.eq_ignore_ascii_case("action_required")
                                || c.eq_ignore_ascii_case("cancelled") =>
                        {
                            (CheckOutcome::Failed, c.to_ascii_lowercase())
                        }
                        Some(c) => (CheckOutcome::Neutral, c.to_ascii_lowercase()),
                        None => (CheckOutcome::Pending, status.to_ascii_lowercase()),
                    }
                };
                Self {
                    name,
                    workflow: workflow_name.filter(|w| !w.is_empty()),
                    outcome,
                    detail,
                }
            }
            github::Check::StatusContext { context, state, .. } => {
                let outcome = if state.eq_ignore_ascii_case("success") {
                    CheckOutcome::Passed
                } else if state.eq_ignore_ascii_case("failure")
                    || state.eq_ignore_ascii_case("error")
                {
                    CheckOutcome::Failed
                } else if state.eq_ignore_ascii_case("pending")
                    || state.eq_ignore_ascii_case("expected")
                {
                    CheckOutcome::Pending
                } else {
                    CheckOutcome::Neutral
                };
                Self {
                    name: context,
                    workflow: None,
                    outcome,
                    detail: state.to_ascii_lowercase(),
                }
            }
        }
    }
}

/// Counts of checks for one pull request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CheckSummary {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub pending: usize,
    pub neutral: usize,
}

impl CheckSummary {
    pub fn from_checks(checks: &[CheckItem]) -> Self {
        let mut summary = Self::default();
        for check in checks {
            summary.total += 1;
            match check.outcome {
                CheckOutcome::Passed => summary.passed += 1,
                CheckOutcome::Failed => summary.failed += 1,
                CheckOutcome::Pending => summary.pending += 1,
                CheckOutcome::Neutral => summary.neutral += 1,
            }
        }
        summary
    }

    pub fn overall(self) -> Option<CheckOutcome> {
        if self.total == 0 {
            None
        } else if self.failed > 0 {
            Some(CheckOutcome::Failed)
        } else if self.pending > 0 {
            Some(CheckOutcome::Pending)
        } else if self.passed > 0 {
            Some(CheckOutcome::Passed)
        } else {
            Some(CheckOutcome::Neutral)
        }
    }
}

/// Summary row of one pull request in the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullSummary {
    pub number: u64,
    pub title: String,
    pub state: PullState,
    pub url: String,
    pub author: Option<String>,
    pub base_ref: String,
    pub head_ref: String,
    pub head_oid: String,
    pub updated_at: String,
    pub checks: Option<CheckSummary>,
}

impl PullSummary {
    fn from_github(raw: github::Pull, checks: Option<CheckSummary>) -> Self {
        Self {
            number: raw.number,
            title: raw.title,
            state: PullState::from_github(&raw.state, raw.is_draft),
            url: raw.url,
            author: raw.author.map(|a| a.login).filter(|s| !s.is_empty()),
            base_ref: raw.base_ref_name,
            head_ref: raw.head_ref_name,
            head_oid: raw.head_ref_oid,
            updated_at: raw.updated_at,
            checks,
        }
    }
}

/// One changed file in a pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullFile {
    pub path: String,
    pub additions: u64,
    pub deletions: u64,
}

/// One general conversation comment on a pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullComment {
    pub author: Option<String>,
    pub body: String,
    pub created_at: String,
}

/// One submitted review on a pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullReview {
    pub author: Option<String>,
    pub state: String,
    pub body: String,
    pub submitted_at: Option<String>,
}

/// Full read-only detail of one pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullDetailData {
    pub pull: PullSummary,
    pub body: String,
    pub mergeable: String,
    pub merge_state_status: String,
    pub review_decision: Option<String>,
    pub changed_files: u64,
    pub files: Vec<PullFile>,
    pub comments: Vec<PullComment>,
    pub reviews: Vec<PullReview>,
    pub checks: Vec<CheckItem>,
    pub check_summary: CheckSummary,
}

impl PullDetailData {
    fn from_github(raw: github::PullDetail) -> Self {
        let clean = |text: String| text.replace('\r', "").trim_end().to_owned();
        let checks: Vec<CheckItem> = raw
            .status_check_rollup
            .into_iter()
            .map(CheckItem::from_github)
            .collect();
        let check_summary = CheckSummary::from_checks(&checks);
        let pull = PullSummary::from_github(raw.pull, Some(check_summary));
        Self {
            pull,
            body: clean(raw.body),
            mergeable: raw.mergeable,
            merge_state_status: raw.merge_state_status,
            review_decision: raw.review_decision.filter(|s| !s.is_empty()),
            changed_files: raw.changed_files,
            files: raw
                .files
                .into_iter()
                .map(|file| PullFile {
                    path: file.path,
                    additions: file.additions,
                    deletions: file.deletions,
                })
                .collect(),
            comments: raw
                .comments
                .into_iter()
                .map(|comment| PullComment {
                    author: comment.author.map(|a| a.login).filter(|s| !s.is_empty()),
                    body: clean(comment.body),
                    created_at: comment.created_at,
                })
                .collect(),
            reviews: raw
                .reviews
                .into_iter()
                .map(|review| PullReview {
                    author: review.author.map(|a| a.login).filter(|s| !s.is_empty()),
                    state: review.state,
                    body: clean(review.body),
                    submitted_at: review.submitted_at,
                })
                .collect(),
            checks,
            check_summary,
        }
    }
}

/// Loading state of the pull requests list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ListStatus {
    #[default]
    Idle,
    Loading,
    Ready,
    Failed(String),
}

/// Independent loading state of the selected pull request's detail.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DetailState {
    #[default]
    Idle,
    Loading {
        number: u64,
    },
    Ready(Box<PullDetailData>),
    Failed {
        number: u64,
        error: String,
    },
}

impl DetailState {
    #[cfg(test)]
    pub fn detail(&self) -> Option<&PullDetailData> {
        match self {
            Self::Ready(detail) => Some(detail),
            Self::Idle | Self::Loading { .. } | Self::Failed { .. } => None,
        }
    }
}

/// Independent loading state of the selected pull request's unified diff.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DiffState {
    #[default]
    Idle,
    Loading {
        number: u64,
    },
    Ready {
        number: u64,
        raw: String,
    },
    Failed {
        number: u64,
        error: String,
    },
}

/// Pure state of the PRs sub-tab.
pub struct ProjectPullsState {
    remote: RemoteSession,
    filter: PullFilterState,
    page_size: usize,
    visible_count: usize,
    pulls: Vec<PullSummary>,
    check_cache: HashMap<u64, CheckSummary>,
    list_status: ListStatus,
    list_gen: u64,
    selected: Option<u64>,
    detail: DetailState,
    detail_gen: u64,
    selected_file: Option<String>,
    diff: DiffState,
    diff_gen: u64,
    max_diff_bytes: usize,
}

impl Default for ProjectPullsState {
    fn default() -> Self {
        Self::new(DEFAULT_PAGE_SIZE)
    }
}

impl ProjectPullsState {
    pub fn new(page_size: usize) -> Self {
        Self {
            remote: RemoteSession::new(),
            filter: PullFilterState::default(),
            page_size: page_size.max(1),
            visible_count: 0,
            pulls: Vec::new(),
            check_cache: HashMap::new(),
            list_status: ListStatus::Idle,
            list_gen: 0,
            selected: None,
            detail: DetailState::Idle,
            detail_gen: 0,
            selected_file: None,
            diff: DiffState::Idle,
            diff_gen: 0,
            max_diff_bytes: DEFAULT_MAX_DIFF_BYTES,
        }
    }

    /// Synchronizes with `repo`'s current repository identity and tracking remote.
    /// Returns `true` when the binding changed, clearing all loaded PR state.
    pub fn sync_repo(&mut self, repo: &ProjectRepoState) -> bool {
        if !self.remote.sync(repo) {
            return false;
        }
        self.reset_data();
        true
    }

    /// Drops all loaded data and remote binding and bumps every generation so in-flight replies
    /// are ignored.
    pub fn reset(&mut self) {
        self.remote.reset();
        self.reset_data();
    }

    fn reset_data(&mut self) {
        self.list_gen = self.list_gen.wrapping_add(1);
        self.detail_gen = self.detail_gen.wrapping_add(1);
        self.diff_gen = self.diff_gen.wrapping_add(1);
        self.pulls.clear();
        self.visible_count = 0;
        self.check_cache.clear();
        self.list_status = ListStatus::Idle;
        self.selected = None;
        self.detail = DetailState::Idle;
        self.selected_file = None;
        self.diff = DiffState::Idle;
    }

    /// Cancels in-flight remote, list, detail, and diff loads (e.g. when hiding the sub-tab)
    /// without discarding already loaded data, so returning never stalls in `Loading`.
    pub fn cancel_in_flight(&mut self) {
        self.remote.cancel_resolve();
        self.list_gen = self.list_gen.wrapping_add(1);
        self.detail_gen = self.detail_gen.wrapping_add(1);
        self.diff_gen = self.diff_gen.wrapping_add(1);
        if matches!(self.list_status, ListStatus::Loading) {
            self.list_status = if self.pulls.is_empty() {
                ListStatus::Idle
            } else {
                ListStatus::Ready
            };
        }
        if matches!(self.detail, DetailState::Loading { .. }) {
            self.detail = DetailState::Idle;
        }
        if matches!(self.diff, DiffState::Loading { .. }) {
            self.diff = DiffState::Idle;
        }
    }

    /// Clears PR data and invalidates the resolved repository after detecting a remote change.
    pub fn invalidate_for_remote_change(&mut self, error: String) {
        self.remote.invalidate_repository(Some(error));
        self.reset_data();
    }

    pub fn has_binding(&self) -> bool {
        self.remote.has_binding()
    }

    pub fn repository(&self) -> Option<&str> {
        self.remote.repository()
    }

    pub fn remote_error(&self) -> Option<&str> {
        self.remote.remote_error()
    }

    #[cfg(feature = "snapshots")]
    pub fn set_remote_error(&mut self, error: Option<String>) {
        self.remote.set_remote_error(error);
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
        self.remote.begin_resolve(repo)
    }

    pub fn apply_resolve(
        &mut self,
        repo: &ProjectRepoState,
        token: &ResolveToken,
        resolved: Result<Option<String>, String>,
        no_github_message: &str,
    ) -> ResolveOutcome {
        let outcome = self
            .remote
            .apply_resolve(repo, token, resolved, no_github_message);
        if matches!(
            outcome,
            ResolveOutcome::Changed(_) | ResolveOutcome::Unavailable(_)
        ) {
            self.reset_data();
        }
        outcome
    }

    /// Applies a repository-bound list reply only when both `generation` and `target` are current.
    pub fn apply_bound_list(
        &mut self,
        repo: &ProjectRepoState,
        target: &BoundTarget,
        generation: u64,
        result: RemoteResult<Vec<github::Pull>>,
    ) -> bool {
        if generation != self.list_gen {
            return false;
        }
        let Some(result) = self.remote.accept_result(repo, target, result) else {
            return false;
        };
        self.apply_list(generation, result)
    }

    /// Applies a repository-bound detail reply only when `generation`, `number`, and `target` match.
    pub fn apply_bound_detail(
        &mut self,
        repo: &ProjectRepoState,
        target: &BoundTarget,
        generation: u64,
        number: u64,
        result: RemoteResult<github::PullDetail>,
    ) -> bool {
        if generation != self.detail_gen || self.selected != Some(number) {
            return false;
        }
        let Some(result) = self.remote.accept_result(repo, target, result) else {
            return false;
        };
        self.apply_detail(generation, number, result)
    }

    /// Applies a repository-bound diff reply only when `generation`, `number`, and `target` match.
    pub fn apply_bound_diff(
        &mut self,
        repo: &ProjectRepoState,
        target: &BoundTarget,
        generation: u64,
        number: u64,
        result: RemoteResult<String>,
    ) -> bool {
        if generation != self.diff_gen || self.selected != Some(number) {
            return false;
        }
        let Some(result) = self.remote.accept_result(repo, target, result) else {
            return false;
        };
        self.apply_diff(generation, number, result)
    }

    pub fn filter(&self) -> PullFilterState {
        self.filter
    }

    /// Changes the GitHub state filter, clearing the current list and selection when changed.
    pub fn set_filter(&mut self, filter: PullFilterState) -> bool {
        if self.filter == filter {
            return false;
        }
        self.filter = filter;
        self.list_gen = self.list_gen.wrapping_add(1);
        self.detail_gen = self.detail_gen.wrapping_add(1);
        self.diff_gen = self.diff_gen.wrapping_add(1);
        self.pulls.clear();
        self.visible_count = 0;
        self.list_status = ListStatus::Idle;
        self.selected = None;
        self.detail = DetailState::Idle;
        self.selected_file = None;
        self.diff = DiffState::Idle;
        true
    }

    pub fn max_diff_bytes(&self) -> usize {
        self.max_diff_bytes
    }

    // ---- paginated list ----

    pub fn list_status(&self) -> &ListStatus {
        &self.list_status
    }

    pub fn visible_pulls(&self) -> &[PullSummary] {
        let end = self.visible_count.min(self.pulls.len());
        &self.pulls[..end]
    }

    pub fn total_count(&self) -> usize {
        self.pulls.len()
    }

    pub fn has_more(&self) -> bool {
        self.visible_count < self.pulls.len()
    }

    /// Reveals the next page of pull requests when more are available.
    pub fn load_more(&mut self) -> bool {
        if !self.has_more() {
            return false;
        }
        self.visible_count = self
            .visible_count
            .saturating_add(self.page_size)
            .min(self.pulls.len());
        true
    }

    /// Starts a list load and returns its generation token.
    pub fn begin_list_load(&mut self) -> u64 {
        self.list_gen = self.list_gen.wrapping_add(1);
        self.list_status = ListStatus::Loading;
        self.list_gen
    }

    /// Applies a list reply if `generation` is still current. Stale replies are dropped.
    pub fn apply_list(
        &mut self,
        generation: u64,
        result: Result<Vec<github::Pull>, String>,
    ) -> bool {
        if generation != self.list_gen {
            return false;
        }
        match result {
            Ok(raw) => {
                let mut pulls: Vec<PullSummary> = raw
                    .into_iter()
                    .map(|pr| {
                        let cached = self.check_cache.get(&pr.number).copied();
                        PullSummary::from_github(pr, cached)
                    })
                    .collect();
                pulls.sort_by(|a, b| (&b.updated_at, b.number).cmp(&(&a.updated_at, a.number)));
                self.pulls = pulls;
                self.visible_count = if self.visible_count == 0 {
                    self.page_size.min(self.pulls.len())
                } else {
                    self.visible_count.max(self.page_size).min(self.pulls.len())
                };
                self.list_status = ListStatus::Ready;
                self.reconcile_selection();
            }
            Err(error) => {
                // Independent list error: keep any existing pulls and selected detail intact.
                self.list_status = ListStatus::Failed(error);
            }
        }
        true
    }

    fn reconcile_selection(&mut self) {
        if let Some(selected) = self.selected {
            if let Some(pos) = self.pulls.iter().position(|pr| pr.number == selected) {
                if pos >= self.visible_count {
                    self.visible_count = (pos + 1).min(self.pulls.len());
                }
                return;
            }
            self.clear_selection();
        }
        if self.selected.is_none()
            && let Some(first) = self.pulls.first()
        {
            self.selected = Some(first.number);
            self.detail = DetailState::Idle;
            self.selected_file = None;
            self.diff = DiffState::Idle;
        }
    }

    fn clear_selection(&mut self) {
        self.selected = None;
        self.detail_gen = self.detail_gen.wrapping_add(1);
        self.diff_gen = self.diff_gen.wrapping_add(1);
        self.detail = DetailState::Idle;
        self.selected_file = None;
        self.diff = DiffState::Idle;
    }

    // ---- selection & navigation ----

    pub fn selected_number(&self) -> Option<u64> {
        self.selected
    }

    pub fn selected_index(&self) -> Option<usize> {
        let number = self.selected?;
        self.visible_pulls()
            .iter()
            .position(|pr| pr.number == number)
    }

    pub fn selected_pull(&self) -> Option<&PullSummary> {
        let number = self.selected?;
        self.pulls.iter().find(|pr| pr.number == number)
    }

    /// Selects the pull request at `index` in `visible_pulls`, returning `(number, detail_gen)`
    /// when its detail should be loaded.
    pub fn select_index(&mut self, index: usize) -> Option<(u64, u64)> {
        let number = self.visible_pulls().get(index)?.number;
        self.select_number(number)
    }

    /// Selects `number`, returning `(number, detail_gen)` when its detail should be loaded.
    pub fn select_number(&mut self, number: u64) -> Option<(u64, u64)> {
        if self.selected == Some(number) {
            return match &self.detail {
                DetailState::Idle | DetailState::Failed { .. } => {
                    Some((number, self.begin_detail_load(number)))
                }
                DetailState::Loading { .. } | DetailState::Ready(_) => None,
            };
        }
        self.selected = Some(number);
        self.selected_file = None;
        self.diff_gen = self.diff_gen.wrapping_add(1);
        self.diff = DiffState::Idle;
        let generation = self.begin_detail_load(number);
        Some((number, generation))
    }

    /// Moves selection forward by `step` rows, expanding pagination when reaching the end.
    pub fn select_step(&mut self, delta: isize) -> Option<(u64, u64)> {
        if self.pulls.is_empty() {
            return None;
        }
        let current = self.selected_index().unwrap_or(0) as isize;
        let target = (current + delta).max(0) as usize;
        if target >= self.visible_count && self.has_more() {
            while target >= self.visible_count && self.load_more() {}
        }
        let clamped = target.min(self.visible_pulls().len().saturating_sub(1));
        self.select_index(clamped)
    }

    pub fn select_next(&mut self) -> Option<(u64, u64)> {
        self.select_step(1)
    }

    pub fn select_prev(&mut self) -> Option<(u64, u64)> {
        self.select_step(-1)
    }

    /// Starts loading detail for the current selection when nothing is loaded or in flight yet.
    pub fn ensure_detail_load(&mut self) -> Option<(u64, u64)> {
        let number = self.selected?;
        if matches!(self.detail, DetailState::Idle) {
            Some((number, self.begin_detail_load(number)))
        } else {
            None
        }
    }

    /// Forces a fresh detail load for the currently selected pull request.
    pub fn reload_selected_detail(&mut self) -> Option<(u64, u64)> {
        let number = self.selected?;
        Some((number, self.begin_detail_load(number)))
    }

    // ---- detail ----

    pub fn detail(&self) -> &DetailState {
        &self.detail
    }

    pub fn begin_detail_load(&mut self, number: u64) -> u64 {
        self.detail_gen = self.detail_gen.wrapping_add(1);
        self.detail = DetailState::Loading { number };
        self.detail_gen
    }

    /// Applies a detail reply if `generation` and `number` still match the current selection.
    pub fn apply_detail(
        &mut self,
        generation: u64,
        number: u64,
        result: Result<github::PullDetail, String>,
    ) -> bool {
        if generation != self.detail_gen || self.selected != Some(number) {
            return false;
        }
        match result {
            Ok(raw) => {
                let data = PullDetailData::from_github(raw);
                let head_changed = match &self.detail {
                    DetailState::Ready(prev) if prev.pull.number == number => {
                        prev.pull.head_oid != data.pull.head_oid
                    }
                    _ => false,
                };
                if head_changed {
                    self.diff_gen = self.diff_gen.wrapping_add(1);
                    self.diff = DiffState::Idle;
                }
                self.check_cache.insert(number, data.check_summary);
                if let Some(row) = self.pulls.iter_mut().find(|pr| pr.number == number) {
                    row.checks = Some(data.check_summary);
                    row.state = data.pull.state;
                    row.title = data.pull.title.clone();
                    row.head_oid = data.pull.head_oid.clone();
                }
                let keep_file = self
                    .selected_file
                    .as_deref()
                    .is_some_and(|path| data.files.iter().any(|file| file.path == path));
                if !keep_file {
                    self.selected_file = data.files.first().map(|file| file.path.clone());
                }
                self.detail = DetailState::Ready(Box::new(data));
            }
            Err(error) => {
                self.detail = DetailState::Failed { number, error };
            }
        }
        true
    }

    // ---- selected file & bounded diff ----

    pub fn selected_file(&self) -> Option<&str> {
        self.selected_file.as_deref()
    }

    pub fn select_file(&mut self, path: Option<String>) -> bool {
        if self.selected_file == path {
            return false;
        }
        self.selected_file = path;
        true
    }

    pub fn diff_state(&self) -> &DiffState {
        &self.diff
    }

    /// Returns the selected PR number when its unified diff needs to be loaded.
    pub fn needs_diff_load(&self) -> Option<u64> {
        let number = self.selected?;
        self.selected_file.as_ref()?;
        match &self.diff {
            DiffState::Loading { number: n } | DiffState::Ready { number: n, .. }
                if *n == number =>
            {
                None
            }
            _ => Some(number),
        }
    }

    pub fn begin_diff_load(&mut self, number: u64) -> u64 {
        self.diff_gen = self.diff_gen.wrapping_add(1);
        self.diff = DiffState::Loading { number };
        self.diff_gen
    }

    /// Applies a unified diff reply if `generation` and `number` still match the selection.
    pub fn apply_diff(
        &mut self,
        generation: u64,
        number: u64,
        result: Result<String, String>,
    ) -> bool {
        if generation != self.diff_gen || self.selected != Some(number) {
            return false;
        }
        self.diff = match result {
            Ok(raw) => DiffState::Ready { number, raw },
            Err(error) => DiffState::Failed { number, error },
        };
        true
    }

    /// Extracts the bounded unified diff for the currently selected file, when ready.
    pub fn selected_file_diff(&self) -> Option<DiffText> {
        let number = self.selected?;
        let path = self.selected_file.as_deref()?;
        match &self.diff {
            DiffState::Ready { number: n, raw } if *n == number => {
                Some(extract_file_diff(raw, path, self.max_diff_bytes))
            }
            _ => None,
        }
    }
}

/// Extracts the unified diff section for `target_path` from a multi-file `git diff` output,
/// bounding the returned text to `max_bytes` bytes at a valid UTF-8 boundary.
pub fn extract_file_diff(full_diff: &str, target_path: &str, max_bytes: usize) -> DiffText {
    let target = normalize_diff_path(target_path);
    if target.is_empty() || full_diff.is_empty() {
        return DiffText {
            text: String::new(),
            truncated: false,
        };
    }

    let mut start = None;
    let mut sections: Vec<&str> = Vec::new();
    let mut offset = 0usize;
    for line in full_diff.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            if let Some(prev) = start {
                sections.push(&full_diff[prev..offset]);
            }
            start = Some(offset);
        }
        offset += line.len();
    }
    if let Some(prev) = start {
        sections.push(&full_diff[prev..]);
    }

    let Some(section) = sections
        .into_iter()
        .find(|section| section_matches_path(section, target))
    else {
        return DiffText {
            text: String::new(),
            truncated: false,
        };
    };

    bound_diff_text(section, max_bytes)
}

fn bound_diff_text(section: &str, max_bytes: usize) -> DiffText {
    if section.len() <= max_bytes {
        return DiffText {
            text: section.to_owned(),
            truncated: false,
        };
    }
    let mut end = max_bytes;
    while end > 0 && !section.is_char_boundary(end) {
        end -= 1;
    }
    DiffText {
        text: section[..end].to_owned(),
        truncated: true,
    }
}

/// Normalizes a real repository-relative file path without stripping leading `a/` or `b/`
/// directories that are part of the file path itself.
fn normalize_diff_path(path: &str) -> &str {
    let trimmed = path.trim();
    trimmed.strip_prefix("./").unwrap_or(trimmed)
}

/// Strips a single expected git diff prefix (`a/` or `b/`) from a diff header path, then
/// normalizes any leading `./`.
fn strip_diff_prefix<'a>(path: &'a str, prefix: &str) -> &'a str {
    let trimmed = path.trim();
    let stripped = trimmed.strip_prefix(prefix).unwrap_or(trimmed);
    normalize_diff_path(stripped)
}

fn unquote_git_path(raw: &str) -> String {
    let raw = raw.trim();
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('t') => out.push('\t'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => out.push(other),
                    None => break,
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        raw.to_owned()
    }
}

fn parse_diff_git_header(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("diff --git ")?.trim_end();
    if rest.starts_with('"') {
        let mut parts = Vec::new();
        let mut chars = rest.char_indices().peekable();
        while let Some((start, ch)) = chars.next() {
            if ch == ' ' {
                continue;
            }
            if ch == '"' {
                let mut escaped = false;
                let mut end = rest.len();
                for (ix, c) in chars.by_ref() {
                    if escaped {
                        escaped = false;
                    } else if c == '\\' {
                        escaped = true;
                    } else if c == '"' {
                        end = ix + 1;
                        break;
                    }
                }
                parts.push(unquote_git_path(&rest[start..end]));
            } else {
                let mut end = rest.len();
                for (ix, c) in chars.by_ref() {
                    if c == ' ' {
                        end = ix;
                        break;
                    }
                }
                parts.push(rest[start..end].to_owned());
            }
        }
        if parts.len() >= 2 {
            return Some((parts[0].clone(), parts[1].clone()));
        }
        return None;
    }
    let (left, right) = rest.split_once(" b/")?;
    Some((left.to_owned(), format!("b/{right}")))
}

fn section_matches_path(section: &str, target: &str) -> bool {
    let mut lines = section.lines();
    if let Some(first) = lines.next()
        && let Some((old_path, new_path)) = parse_diff_git_header(first)
        && (strip_diff_prefix(&new_path, "b/") == target
            || strip_diff_prefix(&old_path, "a/") == target)
    {
        return true;
    }
    for line in lines.take(12) {
        if line.starts_with("@@") {
            break;
        }
        for (prefix, diff_prefix) in [
            ("+++ ", Some("b/")),
            ("--- ", Some("a/")),
            ("rename to ", None),
            ("rename from ", None),
        ] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let cleaned = unquote_git_path(rest.split('\t').next().unwrap_or(rest));
                if cleaned != "/dev/null" {
                    let normalized = match diff_prefix {
                        Some(dp) => strip_diff_prefix(&cleaned, dp),
                        None => normalize_diff_path(&cleaned),
                    };
                    if normalized == target {
                        return true;
                    }
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_pull(
        number: u64,
        title: &str,
        state: &str,
        is_draft: bool,
        updated_at: &str,
    ) -> github::Pull {
        github::Pull {
            number,
            title: title.to_owned(),
            state: state.to_owned(),
            url: format!("https://github.com/example/repo/pull/{number}"),
            author: Some(github::Author {
                login: "alice".to_owned(),
            }),
            is_draft,
            base_ref_name: "main".to_owned(),
            head_ref_name: format!("feat/{number}"),
            head_ref_oid: format!("{number:040x}"),
            updated_at: updated_at.to_owned(),
        }
    }

    fn raw_detail(
        number: u64,
        files: &[(&str, u64, u64)],
        checks: Vec<github::Check>,
    ) -> github::PullDetail {
        github::PullDetail {
            pull: raw_pull(
                number,
                &format!("PR #{number}"),
                "OPEN",
                false,
                "2026-03-01T10:00:00Z",
            ),
            body: "Description\r\n".to_owned(),
            mergeable: "MERGEABLE".to_owned(),
            merge_state_status: "CLEAN".to_owned(),
            review_decision: Some("APPROVED".to_owned()),
            changed_files: files.len() as u64,
            files: files
                .iter()
                .map(|(path, add, del)| github::ChangedFile {
                    path: (*path).to_owned(),
                    additions: *add,
                    deletions: *del,
                })
                .collect(),
            comments: Vec::new(),
            reviews: Vec::new(),
            status_check_rollup: checks,
        }
    }

    #[test]
    fn list_sorts_newest_first_paginates_and_maps_states() {
        let mut state = ProjectPullsState::new(2);
        let generation = state.begin_list_load();
        assert!(state.apply_list(
            generation,
            Ok(vec![
                raw_pull(1, "Old closed", "CLOSED", false, "2026-01-01T00:00:00Z"),
                raw_pull(3, "Newest draft", "OPEN", true, "2026-03-01T00:00:00Z"),
                raw_pull(2, "Merged one", "MERGED", false, "2026-02-01T00:00:00Z"),
            ])
        ));

        assert_eq!(state.list_status(), &ListStatus::Ready);
        assert_eq!(state.total_count(), 3);
        assert_eq!(state.visible_pulls().len(), 2);
        assert!(state.has_more());
        assert_eq!(state.visible_pulls()[0].number, 3);
        assert_eq!(state.visible_pulls()[0].state, PullState::Draft);
        assert_eq!(state.visible_pulls()[1].number, 2);
        assert_eq!(state.visible_pulls()[1].state, PullState::Merged);
        assert_eq!(state.selected_number(), Some(3));

        assert!(state.load_more());
        assert_eq!(state.visible_pulls().len(), 3);
        assert!(!state.has_more());
        assert_eq!(state.visible_pulls()[2].state, PullState::Closed);
    }

    #[test]
    fn stale_replies_are_dropped_for_list_detail_and_diff() {
        let mut state = ProjectPullsState::new(10);
        let stale_list = state.begin_list_load();
        let current_list = state.begin_list_load();
        assert!(!state.apply_list(
            stale_list,
            Ok(vec![raw_pull(
                99,
                "Stale",
                "OPEN",
                false,
                "2026-01-01T00:00:00Z"
            )])
        ));
        assert!(state.apply_list(
            current_list,
            Ok(vec![
                raw_pull(10, "First", "OPEN", false, "2026-03-02T00:00:00Z"),
                raw_pull(11, "Second", "OPEN", false, "2026-03-01T00:00:00Z"),
            ])
        ));
        assert_eq!(state.total_count(), 2);

        let (_, stale_detail) = state.ensure_detail_load().unwrap();
        let (sel_num, current_detail) = state.select_index(1).unwrap();
        assert_eq!(sel_num, 11);
        assert!(!state.apply_detail(
            stale_detail,
            10,
            Ok(raw_detail(10, &[("a.rs", 1, 0)], vec![]))
        ));
        assert!(state.apply_detail(
            current_detail,
            11,
            Ok(raw_detail(11, &[("b.rs", 5, 2)], vec![]))
        ));
        assert_eq!(state.selected_file(), Some("b.rs"));

        let stale_diff = state.begin_diff_load(11);
        let current_diff = state.begin_diff_load(11);
        assert!(!state.apply_diff(stale_diff, 11, Ok("stale".into())));
        assert!(state.apply_diff(
            current_diff,
            11,
            Ok("diff --git a/b.rs b/b.rs\n@@ -1 +1 @@\n-old\n+new\n".into())
        ));
        let diff = state.selected_file_diff().unwrap();
        assert!(diff.text.contains("+new"));
        assert!(!diff.truncated);
    }

    #[test]
    fn list_detail_and_diff_errors_are_independent() {
        let mut state = ProjectPullsState::new(10);
        let list_gen = state.begin_list_load();
        assert!(state.apply_list(
            list_gen,
            Ok(vec![raw_pull(
                5,
                "Keep me",
                "OPEN",
                false,
                "2026-03-01T00:00:00Z"
            )])
        ));
        let (num, detail_gen) = state.ensure_detail_load().unwrap();
        assert!(state.apply_detail(
            detail_gen,
            num,
            Ok(raw_detail(
                5,
                &[("src/lib.rs", 3, 1)],
                vec![
                    github::Check::CheckRun {
                        name: "linux".into(),
                        status: "COMPLETED".into(),
                        conclusion: Some("SUCCESS".into()),
                        details_url: None,
                        workflow_name: Some("CI".into()),
                    },
                    github::Check::StatusContext {
                        context: "lint".into(),
                        state: "FAILURE".into(),
                        target_url: None,
                    },
                ],
            ))
        ));

        // Check summary is propagated to the list row.
        let checks = state.visible_pulls()[0].checks.unwrap();
        assert_eq!(checks.total, 2);
        assert_eq!(checks.passed, 1);
        assert_eq!(checks.failed, 1);
        assert_eq!(checks.overall(), Some(CheckOutcome::Failed));

        // Failing diff load keeps list and detail ready.
        let diff_gen = state.begin_diff_load(5);
        assert!(state.apply_diff(diff_gen, 5, Err("diff timed out".into())));
        assert_eq!(state.list_status(), &ListStatus::Ready);
        assert!(state.detail().detail().is_some());
        assert!(matches!(
            state.diff_state(),
            DiffState::Failed { number: 5, .. }
        ));

        // Failing list refresh keeps existing pulls and ready detail.
        let list_gen_2 = state.begin_list_load();
        assert!(state.apply_list(list_gen_2, Err("offline".into())));
        assert_eq!(state.list_status(), &ListStatus::Failed("offline".into()));
        assert_eq!(state.total_count(), 1);
        assert!(state.detail().detail().is_some());
    }

    #[test]
    fn extract_file_diff_splits_and_bounds_selected_file() {
        let full = concat!(
            "diff --git a/src/a.rs b/src/a.rs\n",
            "index 111..222 100644\n",
            "--- a/src/a.rs\n",
            "+++ b/src/a.rs\n",
            "@@ -1,2 +1,2 @@\n",
            "-old\n",
            "+new\n",
            "diff --git \"a/dir/with space.rs\" \"b/dir/with space.rs\"\n",
            "--- \"a/dir/with space.rs\"\n",
            "+++ \"b/dir/with space.rs\"\n",
            "@@ -1 +1 @@\n",
            "-x\n",
            "+y\n",
        );

        let a = extract_file_diff(full, "src/a.rs", 4096);
        assert!(!a.truncated);
        assert!(a.text.contains("+new"));
        assert!(!a.text.contains("+y"));

        let spaced = extract_file_diff(full, "dir/with space.rs", 4096);
        assert!(!spaced.truncated);
        assert!(spaced.text.contains("+y"));

        let capped = extract_file_diff(full, "src/a.rs", 25);
        assert!(capped.truncated);
        assert!(capped.text.len() <= 25);

        let missing = extract_file_diff(full, "nope.rs", 4096);
        assert!(!missing.truncated);
        assert!(missing.text.is_empty());
    }

    #[test]
    fn extract_file_diff_preserves_real_a_and_b_directory_prefixes() {
        let full = concat!(
            "diff --git a/foo.rs b/foo.rs\n",
            "--- a/foo.rs\n",
            "+++ b/foo.rs\n",
            "@@ -1 +1 @@\n",
            "-root\n",
            "+root2\n",
            "diff --git a/a/foo.rs b/a/foo.rs\n",
            "--- a/a/foo.rs\n",
            "+++ b/a/foo.rs\n",
            "@@ -1 +1 @@\n",
            "-in_a\n",
            "+in_a2\n",
            "diff --git a/b/bar.rs b/b/bar.rs\n",
            "--- a/b/bar.rs\n",
            "+++ b/b/bar.rs\n",
            "@@ -1 +1 @@\n",
            "-in_b\n",
            "+in_b2\n",
        );

        let root_foo = extract_file_diff(full, "foo.rs", 4096);
        assert!(root_foo.text.contains("+root2"));
        assert!(!root_foo.text.contains("+in_a2"));

        let in_a = extract_file_diff(full, "a/foo.rs", 4096);
        assert!(in_a.text.contains("+in_a2"));
        assert!(!in_a.text.contains("+root2"));

        let in_b = extract_file_diff(full, "b/bar.rs", 4096);
        assert!(in_b.text.contains("+in_b2"));
        assert!(!in_b.text.contains("+in_a2"));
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
    fn bound_pulls_drop_stale_responses_across_room_and_remote_changes() {
        let mut repo = ready_repo("/room-a", "/room-a", Some("origin/main"));
        let mut state = ProjectPullsState::new(10);

        let token = state.begin_resolve(&repo).unwrap();
        let ResolveOutcome::Changed(target_fork) = state.apply_resolve(
            &repo,
            &token,
            Ok(Some("me/fork".to_owned())),
            "no github remote",
        ) else {
            panic!("expected Changed");
        };

        let list_gen = state.begin_list_load();
        let list_res = super::super::project_remote::RemoteRequest::new(&repo, "me/fork")
            .unwrap()
            .run(|_| {
                Ok(vec![raw_pull(
                    12,
                    "Fork PR",
                    "OPEN",
                    false,
                    "2026-03-01T00:00:00Z",
                )])
            });
        assert!(state.apply_bound_list(&repo, &target_fork, list_gen, list_res));
        let (num, detail_gen) = state.ensure_detail_load().unwrap();
        assert_eq!(num, 12);
        let diff_gen = state.begin_diff_load(12);

        // Prepare in-flight responses for me/fork before switching rooms and upstream remotes.
        let stale_list = super::super::project_remote::RemoteRequest::new(&repo, "me/fork")
            .unwrap()
            .run(|_| {
                Ok(vec![raw_pull(
                    99,
                    "Stale PR",
                    "OPEN",
                    false,
                    "2026-03-02T00:00:00Z",
                )])
            });
        let stale_detail = super::super::project_remote::RemoteRequest::new(&repo, "me/fork")
            .unwrap()
            .run(|_| Ok(raw_detail(12, &[("a.rs", 1, 0)], vec![])));
        let stale_diff = super::super::project_remote::RemoteRequest::new(&repo, "me/fork")
            .unwrap()
            .run(|_| Ok("diff --git a/a.rs b/a.rs\n+old\n".to_owned()));
        let stale_write = super::super::project_remote::RemoteRequest::new(&repo, "me/fork")
            .unwrap()
            .run(|_| Ok(()));

        // Switch upstream remote from origin/main to team/main -> clears state and rejects stale replies.
        refresh_repo(&mut repo, "/room-a", Some("team/main"));
        assert!(state.sync_repo(&repo));
        assert_eq!(state.total_count(), 0);
        assert_eq!(state.selected_number(), None);
        assert_eq!(state.repository(), None);
        assert!(!state.apply_bound_list(&repo, &target_fork, list_gen, stale_list));
        assert!(!state.apply_bound_detail(&repo, &target_fork, detail_gen, 12, stale_detail));
        assert!(!state.apply_bound_diff(&repo, &target_fork, diff_gen, 12, stale_diff));
        assert_eq!(state.accept_result(&repo, &target_fork, stale_write), None);

        // Switching rooms and returning to /room-a still rejects an earlier target.
        let token_team = state.begin_resolve(&repo).unwrap();
        let ResolveOutcome::Changed(target_team) = state.apply_resolve(
            &repo,
            &token_team,
            Ok(Some("org/project".to_owned())),
            "no github remote",
        ) else {
            panic!("expected Changed");
        };
        let late_room_a = super::super::project_remote::RemoteRequest::new(&repo, "org/project")
            .unwrap()
            .run(|_| Ok(()));
        repo.set_workspace(Some("/room-b".into()));
        refresh_repo(&mut repo, "/room-b", Some("team/main"));
        assert!(state.sync_repo(&repo));
        repo.set_workspace(Some("/room-a".into()));
        refresh_repo(&mut repo, "/room-a", Some("team/main"));
        assert!(state.sync_repo(&repo));
        assert_eq!(state.accept_result(&repo, &target_team, late_room_a), None);
    }

    #[test]
    fn remote_url_change_and_removal_clear_pulls_and_reject_old_target() {
        let repo = ready_repo("/work", "/work", Some("origin/main"));
        let mut state = ProjectPullsState::new(10);

        let token1 = state.begin_resolve(&repo).unwrap();
        let ResolveOutcome::Changed(target_old) = state.apply_resolve(
            &repo,
            &token1,
            Ok(Some("me/fork".to_owned())),
            "no github remote",
        ) else {
            panic!("expected Changed");
        };
        let list_gen = state.begin_list_load();
        let list_old = super::super::project_remote::RemoteRequest::new(&repo, "me/fork")
            .unwrap()
            .run(|_| {
                Ok(vec![raw_pull(
                    7,
                    "Old PR",
                    "OPEN",
                    false,
                    "2026-03-01T00:00:00Z",
                )])
            });
        assert!(state.apply_bound_list(&repo, &target_old, list_gen, list_old));
        assert_eq!(state.selected_number(), Some(7));

        // Remote URL changes on disk to org/new -> old PRs cleared immediately.
        let token2 = state.begin_resolve(&repo).unwrap();
        let ResolveOutcome::Changed(target_new) = state.apply_resolve(
            &repo,
            &token2,
            Ok(Some("org/new".to_owned())),
            "no github remote",
        ) else {
            panic!("expected Changed on remote URL change");
        };
        assert_eq!(state.repository(), Some("org/new"));
        assert_eq!(state.total_count(), 0);
        assert_eq!(state.selected_number(), None);
        assert!(!state.is_current_target(&repo, &target_old));
        assert!(state.is_current_target(&repo, &target_new));

        // Cancelling in-flight loads resets Loading states so reopening reloads cleanly.
        let pending_list = state.begin_list_load();
        let late_new = super::super::project_remote::RemoteRequest::new(&repo, "org/new")
            .unwrap()
            .run(|_| {
                Ok(vec![raw_pull(
                    3,
                    "New PR",
                    "OPEN",
                    false,
                    "2026-03-02T00:00:00Z",
                )])
            });
        state.cancel_in_flight();
        assert_eq!(state.list_status(), &ListStatus::Idle);
        assert!(!state.apply_bound_list(&repo, &target_new, pending_list, late_new));

        // Removing the GitHub remote clears data and sets remote_error.
        let token3 = state.begin_resolve(&repo).unwrap();
        assert_eq!(
            state.apply_resolve(&repo, &token3, Ok(None), "no github remote"),
            ResolveOutcome::Unavailable("no github remote".to_owned())
        );
        assert_eq!(state.repository(), None);
        assert_eq!(state.remote_error(), Some("no github remote"));
        assert_eq!(state.current_target(&repo), None);
    }
}

//! State of the Project tab's Commits sub-tab, pure: paginated local history, selected commit
//! and its detail state, Roomia/AI attribution markers, and unpublished-commit markers. Built on
//! [`roomia_core::project_git`] and [`roomia_core::attribution`]. No GPUI types and no I/O: the
//! view runs git off-thread and feeds pages, details, and repository snapshots back here.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use roomia_core::{
    attribution::{self, Ancestry, CommitFacts, FactsSource, JobFacts, Origin},
    project_git::{CommitDetail, CommitPage, CommitSummary, DEFAULT_MAX_DIFF_BYTES, RepoState},
};

/// Default number of commits requested per page.
pub const DEFAULT_PAGE_SIZE: usize = 50;

/// Abbreviated 7-character commit SHA.
pub fn short_sha(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

/// Converts a [`CommitSummary`] into [`CommitFacts`] for pure attribution resolution.
pub fn commit_facts(summary: &CommitSummary) -> CommitFacts {
    CommitFacts {
        sha: summary.sha.clone(),
        parents: summary.parents.clone(),
        author: summary.author_name.clone(),
        subject: summary.subject.clone(),
        trailers: summary.trailers.clone(),
    }
}

/// Attribution attached to one commit row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitAttribution {
    pub origin: Origin,
    /// Resolved agent/account name (from `Roomia-Agent` trailer or room job facts).
    pub agent: Option<String>,
    /// Resolved model name (from `Roomia-Model` trailer or room job facts).
    pub model: Option<String>,
    /// Recorded task title from the room's job record or session note, when verified.
    pub task_title: Option<String>,
}

impl CommitAttribution {
    /// Resolves attribution purely from a commit's own metadata (trailers, subject, author),
    /// without merge ancestry or room job records.
    pub fn from_summary(summary: &CommitSummary) -> Self {
        Self::resolve_with_ancestry(summary, &Ancestry::default())
    }

    /// Resolves attribution from a commit's metadata plus precomputed merge [`Ancestry`].
    pub fn resolve_with_ancestry(summary: &CommitSummary, ancestry: &Ancestry) -> Self {
        let origin = attribution::resolve(&commit_facts(summary), ancestry);
        Self::from_origin(origin, None, None)
    }

    /// Builds attribution from a resolved [`Origin`] and optional room job facts (`agent`, `model`).
    /// Explicit values override trailer values when present.
    pub fn from_origin(origin: Origin, agent: Option<String>, model: Option<String>) -> Self {
        let (trailer_agent, trailer_model) = match &origin {
            Origin::Job { agent, model, .. } => (agent.clone(), model.clone()),
            _ => (None, None),
        };
        Self {
            origin,
            agent: agent.or(trailer_agent),
            model: model.or(trailer_model),
            task_title: None,
        }
    }

    /// Attaches a recorded task title (normalized to its first non-empty line, if any).
    pub fn with_task_title(mut self, task_title: Option<String>) -> Self {
        self.task_title = task_title.and_then(|text| {
            text.lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_owned)
        });
        self
    }

    /// Builds attribution from a resolved [`Origin`] and optional room [`JobFacts`]. Only
    /// non-missing facts whose job id matches `origin` are applied; otherwise trailer metadata
    /// is preserved and `task_title` stays `None`.
    pub fn from_job_facts(origin: Origin, facts: Option<&JobFacts>) -> Self {
        match &origin {
            Origin::Job { id, .. } => {
                let verified =
                    facts.filter(|facts| facts.source != FactsSource::Missing && facts.id == *id);
                let agent = verified
                    .and_then(|facts| facts.agent.clone().or_else(|| facts.account.clone()));
                let model = verified.and_then(|facts| facts.model.clone());
                let task_title = verified.and_then(|facts| facts.task.clone());
                Self::from_origin(origin, agent, model).with_task_title(task_title)
            }
            Origin::Leader { account } => {
                let agent = Some(account.clone());
                Self::from_origin(origin, agent, None)
            }
            Origin::OutsideAi { tool } => {
                let agent = Some(tool.clone());
                Self::from_origin(origin, agent, None)
            }
            Origin::Unmarked { .. } | Origin::NotCommitted => Self::from_origin(origin, None, None),
        }
    }

    /// True when the commit is attributed to a Roomia job or Roomia leader.
    #[cfg(test)]
    pub fn is_roomia(&self) -> bool {
        matches!(self.origin, Origin::Job { .. } | Origin::Leader { .. })
    }

    /// True when the commit is attributed to any AI source (Roomia or outside AI).
    #[cfg(test)]
    pub fn is_ai(&self) -> bool {
        matches!(
            self.origin,
            Origin::Job { .. } | Origin::Leader { .. } | Origin::OutsideAi { .. }
        )
    }

    /// The Roomia job id, when attributed to a job.
    #[cfg(test)]
    pub fn job_id(&self) -> Option<&str> {
        self.origin.job_id()
    }

    /// Compact badge text for a commit row, or `None` for unmarked / uncommitted commits.
    #[cfg(test)]
    pub fn badge(&self) -> Option<String> {
        match &self.origin {
            Origin::Job { id, .. } => match self.agent.as_deref() {
                Some(agent) if !agent.is_empty() => Some(format!("{agent} · {id}")),
                _ => Some(format!("job {id}")),
            },
            Origin::Leader { account } => Some(format!("leader ({account})")),
            Origin::OutsideAi { tool } => Some(tool.clone()),
            Origin::Unmarked { .. } | Origin::NotCommitted => None,
        }
    }

    /// Full human-readable attribution line for commit details.
    #[cfg(test)]
    pub fn label(&self) -> String {
        match &self.origin {
            Origin::Job {
                id, merge: true, ..
            } => match self.agent.as_deref() {
                Some(agent) if !agent.is_empty() => format!("Merge of Roomia job {id} ({agent})"),
                _ => format!("Merge of Roomia job {id}"),
            },
            Origin::Job { id, .. } => {
                let mut text = format!("Roomia job {id}");
                if let Some(agent) = self.agent.as_deref().filter(|s| !s.is_empty()) {
                    text.push_str(&format!(", {agent}"));
                }
                if let Some(model) = self.model.as_deref().filter(|s| !s.is_empty()) {
                    text.push_str(&format!(" ({model})"));
                }
                text
            }
            _ => self.origin.label(),
        }
    }
}

/// Whether a commit has been published to the branch's upstream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PublishStatus {
    /// Repository or upstream state is not known yet.
    #[default]
    Unknown,
    /// Commit is reachable from the configured upstream.
    Published,
    /// Commit is ahead of the configured upstream (not yet pushed).
    Unpublished,
    /// Current branch has no upstream (or upstream ref is gone), so commits are local-only.
    LocalOnly,
}

#[cfg(test)]
impl PublishStatus {
    /// True when the commit is not known to be on any upstream (`Unpublished` or `LocalOnly`).
    pub fn is_unpublished(self) -> bool {
        matches!(self, Self::Unpublished | Self::LocalOnly)
    }

    /// Short marker label for the commit row, when unpublished.
    pub fn badge(self) -> Option<&'static str> {
        match self {
            Self::Unpublished => Some("unpushed"),
            Self::LocalOnly => Some("local"),
            Self::Unknown | Self::Published => None,
        }
    }
}

/// One commit row in the paginated history list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitRow {
    pub summary: CommitSummary,
    pub attribution: CommitAttribution,
    pub publish: PublishStatus,
}

impl CommitRow {
    pub fn sha(&self) -> &str {
        &self.summary.sha
    }

    pub fn short_sha(&self) -> &str {
        short_sha(&self.summary.sha)
    }

    /// Subject presented for this commit: the recorded task title when the commit carries a
    /// verified queue-generated chair-job subject, otherwise the original Git subject.
    pub fn subject(&self) -> &str {
        attribution::display_subject(
            &self.summary.subject,
            &self.attribution.origin,
            self.attribution.task_title.as_deref(),
        )
    }

    /// The original Git commit subject as recorded in history.
    pub fn original_subject(&self) -> &str {
        &self.summary.subject
    }

    /// True when [`CommitRow::subject`] presents a resolved task title distinct from
    /// [`CommitRow::original_subject`].
    pub fn has_resolved_subject(&self) -> bool {
        self.subject() != self.summary.subject
    }

    pub fn author_name(&self) -> &str {
        &self.summary.author_name
    }

    pub fn author_email(&self) -> &str {
        &self.summary.author_email
    }

    pub fn author_time(&self) -> i64 {
        self.summary.author_time
    }

    pub fn is_merge(&self) -> bool {
        self.summary.parents.len() > 1
    }

    #[cfg(test)]
    pub fn is_unpublished(&self) -> bool {
        self.publish.is_unpublished()
    }
}

/// Loading state of the commit history list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ListStatus {
    #[default]
    Idle,
    Loading,
    Ready,
    Failed(String),
}

/// Loading state of the selected commit's full detail (files + bounded diff).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DetailState {
    #[default]
    Idle,
    Loading {
        sha: String,
    },
    Ready(Box<CommitDetail>),
    Failed {
        sha: String,
        error: String,
    },
}

impl DetailState {
    pub fn detail(&self) -> Option<&CommitDetail> {
        match self {
            Self::Ready(detail) => Some(detail),
            Self::Idle | Self::Loading { .. } | Self::Failed { .. } => None,
        }
    }

    #[cfg(test)]
    pub fn is_loading(&self) -> bool {
        matches!(self, Self::Loading { .. })
    }

    #[cfg(test)]
    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Failed { error, .. } => Some(error.as_str()),
            Self::Idle | Self::Loading { .. } | Self::Ready(_) => None,
        }
    }
}

/// Parameters for an off-thread `project_git::list_commits` request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageRequest {
    pub generation: u64,
    pub skip: usize,
    pub limit: usize,
}

/// Parameters for an off-thread `project_git::commit_detail` request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailRequest {
    pub generation: u64,
    pub sha: String,
    pub max_diff_bytes: usize,
}

/// Result of applying a new [`RepoState`] snapshot to [`ProjectCommitsState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepoSync {
    /// Nothing relevant changed.
    Unchanged,
    /// Repository state or unpublished markers updated in place; no history reload needed.
    Updated,
    /// Repository root or `HEAD` changed; caller should trigger [`ProjectCommitsState::begin_refresh`].
    ReloadRequired,
    /// Repository became unavailable; state was cleared.
    Cleared,
}

/// Pure state of the Project Commits sub-tab.
#[derive(Clone, Debug)]
pub struct ProjectCommitsState {
    repo_state: Option<RepoState>,
    page_size: usize,
    commits: Vec<CommitRow>,
    has_more: bool,
    list_status: ListStatus,
    loading_more: bool,
    /// Non-fatal error from a refresh or load-more while existing commits stay visible.
    list_error: Option<String>,
    list_gen: u64,

    /// Explicit set of unpublished SHAs (e.g. from `@{u}..HEAD`), overriding the linear `ahead`
    /// fallback when provided.
    unpublished_shas: Option<HashSet<String>>,

    selected_sha: Option<String>,
    /// The user activated the selected commit, so its detail is on screen. Never set without a
    /// selection.
    detail_open: bool,
    selected_file: Option<PathBuf>,
    detail: DetailState,
    detail_gen: u64,
    max_diff_bytes: usize,
}

impl Default for ProjectCommitsState {
    fn default() -> Self {
        Self::new(DEFAULT_PAGE_SIZE)
    }
}

impl ProjectCommitsState {
    pub fn new(page_size: usize) -> Self {
        Self {
            repo_state: None,
            page_size: page_size.max(1),
            commits: Vec::new(),
            has_more: false,
            list_status: ListStatus::Idle,
            loading_more: false,
            list_error: None,
            list_gen: 0,
            unpublished_shas: None,
            selected_sha: None,
            detail_open: false,
            selected_file: None,
            detail: DetailState::Idle,
            detail_gen: 0,
            max_diff_bytes: DEFAULT_MAX_DIFF_BYTES,
        }
    }

    // ---- reads ----

    pub fn repo_state(&self) -> Option<&RepoState> {
        self.repo_state.as_ref()
    }

    pub fn page_size(&self) -> usize {
        self.page_size
    }

    pub fn max_diff_bytes(&self) -> usize {
        self.max_diff_bytes
    }

    pub fn commits(&self) -> &[CommitRow] {
        &self.commits
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.commits.is_empty()
    }

    #[cfg(test)]
    pub fn has_more(&self) -> bool {
        self.has_more
    }

    pub fn list_status(&self) -> &ListStatus {
        &self.list_status
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.list_status, ListStatus::Loading)
    }

    pub fn is_loading_more(&self) -> bool {
        self.loading_more
    }

    pub fn list_error(&self) -> Option<&str> {
        match &self.list_status {
            ListStatus::Failed(error) => Some(error.as_str()),
            _ => self.list_error.as_deref(),
        }
    }

    pub fn list_gen(&self) -> u64 {
        self.list_gen
    }

    pub fn selected_sha(&self) -> Option<&str> {
        self.selected_sha.as_deref()
    }

    pub fn selected_index(&self) -> Option<usize> {
        let sha = self.selected_sha.as_deref()?;
        self.commits.iter().position(|row| row.sha() == sha)
    }

    pub fn selected_commit(&self) -> Option<&CommitRow> {
        self.selected_index().and_then(|idx| self.commits.get(idx))
    }

    /// True once the selected commit was activated and until the selection is cleared.
    pub fn detail_open(&self) -> bool {
        self.detail_open
    }

    pub fn selected_file(&self) -> Option<&PathBuf> {
        self.selected_file.as_ref()
    }

    pub fn detail(&self) -> &DetailState {
        &self.detail
    }

    /// Number of unpublished commits when known (`Some(ahead)` for a tracked branch or explicit
    /// unpublished set; `Some(len)` for a fully loaded local-only branch; `None` if unknown or
    /// still paginated on a local-only branch).
    #[cfg(test)]
    pub fn unpublished_count(&self) -> Option<usize> {
        if let Some(shas) = &self.unpublished_shas {
            return Some(shas.len());
        }
        let state = self.repo_state.as_ref()?;
        if state.empty {
            return Some(0);
        }
        match &state.upstream {
            Some(upstream) if !upstream.gone => Some(upstream.ahead as usize),
            _ => (!self.has_more && matches!(self.list_status, ListStatus::Ready))
                .then_some(self.commits.len()),
        }
    }

    // ---- repository sync & reset ----

    /// Clears all loaded history, selection, and detail state, bumping request generations so
    /// in-flight reads are dropped.
    pub fn reset(&mut self) {
        self.repo_state = None;
        self.commits.clear();
        self.has_more = false;
        self.list_status = ListStatus::Idle;
        self.loading_more = false;
        self.list_error = None;
        self.list_gen = self.list_gen.wrapping_add(1);
        self.unpublished_shas = None;
        self.selected_sha = None;
        self.detail_open = false;
        self.selected_file = None;
        self.detail = DetailState::Idle;
        self.detail_gen = self.detail_gen.wrapping_add(1);
    }

    /// Applies a new [`RepoState`] snapshot and reports whether the caller must reload history.
    pub fn sync_repo_state(&mut self, next: Option<RepoState>) -> RepoSync {
        let Some(next) = next else {
            if self.repo_state.is_none()
                && self.commits.is_empty()
                && matches!(self.list_status, ListStatus::Idle)
            {
                return RepoSync::Unchanged;
            }
            self.reset();
            return RepoSync::Cleared;
        };

        if self.repo_state.as_ref() == Some(&next) {
            return RepoSync::Unchanged;
        }

        let root_changed = self
            .repo_state
            .as_ref()
            .is_some_and(|prev| prev.root != next.root);
        let head_changed = self
            .repo_state
            .as_ref()
            .is_none_or(|prev| prev.head_oid != next.head_oid || prev.empty != next.empty);
        let upstream_changed = self
            .repo_state
            .as_ref()
            .is_none_or(|prev| prev.upstream != next.upstream || prev.head != next.head);

        if root_changed {
            self.reset();
        }
        if head_changed || upstream_changed {
            self.unpublished_shas = None;
        }

        let is_empty = next.empty;
        self.repo_state = Some(next);

        if is_empty {
            self.commits.clear();
            self.has_more = false;
            self.loading_more = false;
            self.list_error = None;
            self.list_status = ListStatus::Ready;
            self.list_gen = self.list_gen.wrapping_add(1);
            self.clear_selection();
            return RepoSync::Updated;
        }

        if root_changed || head_changed {
            self.recompute_publish_markers();
            return RepoSync::ReloadRequired;
        }

        self.recompute_publish_markers();
        RepoSync::Updated
    }

    // ---- pagination ----

    /// Starts loading the first page of commits (refresh). Bumps `list_gen` so older page
    /// responses are dropped.
    pub fn begin_refresh(&mut self) -> PageRequest {
        self.list_gen = self.list_gen.wrapping_add(1);
        self.loading_more = false;
        self.list_error = None;
        if self.commits.is_empty() {
            self.list_status = ListStatus::Loading;
        }
        PageRequest {
            generation: self.list_gen,
            skip: 0,
            limit: self.page_size,
        }
    }

    /// Starts loading the next page of commits when more are available and no page load is in
    /// flight.
    pub fn begin_load_more(&mut self) -> Option<PageRequest> {
        if !self.has_more || self.loading_more || self.is_loading() {
            return None;
        }
        self.loading_more = true;
        self.list_error = None;
        Some(PageRequest {
            generation: self.list_gen,
            skip: self.commits.len(),
            limit: self.page_size,
        })
    }

    /// Applies the result of a [`PageRequest`]. Returns `false` if `generation` is stale.
    pub fn apply_page(&mut self, generation: u64, result: Result<CommitPage, String>) -> bool {
        if generation != self.list_gen {
            return false;
        }
        self.loading_more = false;
        let page = match result {
            Ok(page) => page,
            Err(error) => {
                if self.commits.is_empty() {
                    self.list_status = ListStatus::Failed(error);
                } else {
                    self.list_error = Some(error);
                }
                return true;
            }
        };

        self.list_error = None;
        self.list_status = ListStatus::Ready;
        self.has_more = page.has_more;

        if page.skip == 0 {
            let mut existing_attributions: HashMap<String, CommitAttribution> = self
                .commits
                .drain(..)
                .map(|row| (row.summary.sha, row.attribution))
                .collect();
            let mut seen = HashSet::with_capacity(page.commits.len());
            for summary in page.commits {
                if !seen.insert(summary.sha.clone()) {
                    continue;
                }
                let attribution = existing_attributions
                    .remove(&summary.sha)
                    .unwrap_or_else(|| CommitAttribution::from_summary(&summary));
                self.commits.push(CommitRow {
                    summary,
                    attribution,
                    publish: PublishStatus::Unknown,
                });
            }
            self.recompute_publish_markers();
            self.reconcile_selection_after_refresh();
        } else {
            let mut seen: HashSet<String> = self
                .commits
                .iter()
                .map(|row| row.sha().to_owned())
                .collect();
            for summary in page.commits {
                if !seen.insert(summary.sha.clone()) {
                    continue;
                }
                let attribution = CommitAttribution::from_summary(&summary);
                self.commits.push(CommitRow {
                    summary,
                    attribution,
                    publish: PublishStatus::Unknown,
                });
            }
            self.recompute_publish_markers();
        }
        true
    }

    // ---- attribution & unpublished markers ----

    /// Updates attribution for matching loaded commits (for example after resolving merge ancestry
    /// and room job facts off-thread). Returns how many rows changed.
    pub fn apply_attributions(
        &mut self,
        generation: u64,
        attributions: HashMap<String, CommitAttribution>,
    ) -> usize {
        if generation != self.list_gen {
            return 0;
        }
        let mut changed = 0;
        for row in &mut self.commits {
            if let Some(attr) = attributions.get(row.sha())
                && &row.attribution != attr
            {
                row.attribution = attr.clone();
                changed += 1;
            }
        }
        changed
    }

    /// Sets or clears an explicit set of unpublished commit SHAs (such as `@{u}..HEAD`),
    /// overriding the linear `ahead` fallback from [`RepoState`].
    #[cfg(test)]
    pub fn set_unpublished_shas(&mut self, shas: Option<HashSet<String>>) {
        self.unpublished_shas = shas;
        self.recompute_publish_markers();
    }

    fn recompute_publish_markers(&mut self) {
        for (index, row) in self.commits.iter_mut().enumerate() {
            row.publish = publish_status_for(
                row.sha(),
                index,
                self.repo_state.as_ref(),
                self.unpublished_shas.as_ref(),
            );
        }
    }

    // ---- selection & navigation ----

    #[cfg(test)]
    pub fn select_sha(&mut self, sha: &str) -> bool {
        if self.selected_sha.as_deref() == Some(sha) {
            return false;
        }
        if !self.commits.iter().any(|row| row.sha() == sha) {
            return false;
        }
        self.set_selected_sha_inner(Some(sha.to_owned()))
    }

    pub fn select_index(&mut self, index: usize) -> bool {
        let Some(sha) = self.commits.get(index).map(|row| row.sha().to_owned()) else {
            return false;
        };
        self.set_selected_sha_inner(Some(sha))
    }

    pub fn select_next(&mut self) -> bool {
        if self.commits.is_empty() {
            return false;
        }
        let next = match self.selected_index() {
            Some(idx) => (idx + 1).min(self.commits.len() - 1),
            None => 0,
        };
        self.select_index(next)
    }

    pub fn select_prev(&mut self) -> bool {
        if self.commits.is_empty() {
            return false;
        }
        let prev = match self.selected_index() {
            Some(idx) => idx.saturating_sub(1),
            None => 0,
        };
        self.select_index(prev)
    }

    pub fn select_first(&mut self) -> bool {
        self.select_index(0)
    }

    pub fn select_last(&mut self) -> bool {
        if self.commits.is_empty() {
            return false;
        }
        self.select_index(self.commits.len() - 1)
    }

    pub fn select_page_down(&mut self, step: usize) -> bool {
        if self.commits.is_empty() {
            return false;
        }
        let step = step.max(1);
        let next = match self.selected_index() {
            Some(idx) => idx.saturating_add(step).min(self.commits.len() - 1),
            None => 0,
        };
        self.select_index(next)
    }

    pub fn select_page_up(&mut self, step: usize) -> bool {
        if self.commits.is_empty() {
            return false;
        }
        let step = step.max(1);
        let prev = match self.selected_index() {
            Some(idx) => idx.saturating_sub(step),
            None => 0,
        };
        self.select_index(prev)
    }

    /// Selects the commit at `index` and opens its detail. Returns whether anything changed.
    pub fn activate_index(&mut self, index: usize) -> bool {
        if index >= self.commits.len() {
            return false;
        }
        let selected = self.select_index(index);
        let opened = !self.detail_open;
        self.detail_open = true;
        selected || opened
    }

    /// Opens the detail of the selected commit, if there is one.
    pub fn activate_selected(&mut self) -> bool {
        self.selected_index()
            .is_some_and(|index| self.activate_index(index))
    }

    pub fn clear_selection(&mut self) -> bool {
        self.set_selected_sha_inner(None)
    }

    fn set_selected_sha_inner(&mut self, sha: Option<String>) -> bool {
        if self.selected_sha == sha {
            return false;
        }
        self.selected_sha = sha;
        self.detail_open &= self.selected_sha.is_some();
        self.selected_file = None;
        self.detail = DetailState::Idle;
        self.detail_gen = self.detail_gen.wrapping_add(1);
        true
    }

    fn reconcile_selection_after_refresh(&mut self) {
        if let Some(current) = &self.selected_sha
            && self.commits.iter().any(|row| row.sha() == current)
        {
            return;
        }
        self.set_selected_sha_inner(None);
    }

    // ---- selected commit detail ----

    /// Starts loading full detail for the currently selected commit. Returns `None` if no commit
    /// is selected.
    pub fn begin_load_detail(&mut self) -> Option<DetailRequest> {
        let sha = self.selected_sha.clone()?;
        self.detail_gen = self.detail_gen.wrapping_add(1);
        self.detail = DetailState::Loading { sha: sha.clone() };
        Some(DetailRequest {
            generation: self.detail_gen,
            sha,
            max_diff_bytes: self.max_diff_bytes,
        })
    }

    /// Applies the result of a [`DetailRequest`]. Drops stale results whose generation or SHA no
    /// longer matches the current selection.
    pub fn apply_detail(
        &mut self,
        generation: u64,
        sha: &str,
        result: Result<CommitDetail, String>,
    ) -> bool {
        if generation != self.detail_gen || self.selected_sha.as_deref() != Some(sha) {
            return false;
        }
        match result {
            Ok(detail) => {
                if let Some(selected) = &self.selected_file
                    && !detail.files.iter().any(|file| &file.path == selected)
                {
                    self.selected_file = None;
                }
                self.detail = DetailState::Ready(Box::new(detail));
            }
            Err(error) => {
                self.detail = DetailState::Failed {
                    sha: sha.to_owned(),
                    error,
                };
            }
        }
        true
    }

    /// Selects a changed file inside the currently loaded commit detail (or clears with `None`).
    pub fn select_file(&mut self, path: Option<PathBuf>) -> bool {
        if self.selected_file == path {
            return false;
        }
        if let Some(ref wanted) = path
            && let Some(detail) = self.detail.detail()
            && !detail.files.iter().any(|file| &file.path == wanted)
        {
            return false;
        }
        self.selected_file = path;
        true
    }
}

fn publish_status_for(
    sha: &str,
    index: usize,
    repo_state: Option<&RepoState>,
    unpublished_shas: Option<&HashSet<String>>,
) -> PublishStatus {
    if let Some(shas) = unpublished_shas {
        return if shas.contains(sha) {
            PublishStatus::Unpublished
        } else {
            PublishStatus::Published
        };
    }
    let Some(state) = repo_state else {
        return PublishStatus::Unknown;
    };
    match &state.upstream {
        Some(upstream) if !upstream.gone => {
            if (index as u64) < upstream.ahead {
                PublishStatus::Unpublished
            } else {
                PublishStatus::Published
            }
        }
        _ => PublishStatus::LocalOnly,
    }
}

#[cfg(test)]
mod tests {
    use roomia_core::{
        attribution::JobMark,
        project_git::{CommitFile, DiffText, FileStatus, HeadState, Upstream},
    };

    use super::*;

    fn summary(sha: &str, subject: &str, trailers: Vec<(&str, &str)>) -> CommitSummary {
        CommitSummary {
            sha: sha.to_owned(),
            parents: vec!["0000000000000000000000000000000000000000".to_owned()],
            author_name: "Alice".to_owned(),
            author_email: "alice@example.com".to_owned(),
            author_time: 1_700_000_000,
            subject: subject.to_owned(),
            trailers: trailers
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
        }
    }

    fn repo_state(root: &str, head_oid: Option<&str>, upstream: Option<Upstream>) -> RepoState {
        RepoState {
            root: PathBuf::from(root),
            head: HeadState::Branch {
                name: "main".to_owned(),
            },
            head_oid: head_oid.map(str::to_owned),
            upstream,
            empty: head_oid.is_none(),
        }
    }

    fn upstream(ahead: u64, behind: u64, gone: bool) -> Upstream {
        Upstream {
            name: "origin/main".to_owned(),
            ahead,
            behind,
            gone,
        }
    }

    fn page(commits: Vec<CommitSummary>, skip: usize, limit: usize, has_more: bool) -> CommitPage {
        CommitPage {
            commits,
            skip,
            limit,
            has_more,
        }
    }

    fn detail(commit: CommitSummary, files: &[&str]) -> CommitDetail {
        CommitDetail {
            commit,
            files: files
                .iter()
                .map(|path| CommitFile {
                    path: PathBuf::from(path),
                    old_path: None,
                    status: FileStatus::Modified,
                    added: Some(3),
                    removed: Some(1),
                })
                .collect(),
            diff: DiffText {
                text: "diff --git a/a b/a\n".to_owned(),
                truncated: false,
            },
        }
    }

    #[test]
    fn pagination_appends_deduplicates_and_drops_stale_generations() {
        let mut state = ProjectCommitsState::new(2);
        let req1 = state.begin_refresh();
        assert_eq!(req1.skip, 0);
        assert_eq!(req1.limit, 2);
        assert!(state.is_loading());
        assert!(state.begin_load_more().is_none());

        let c1 = summary("1111111aaa", "First", vec![]);
        let c2 = summary("2222222bbb", "Second", vec![]);
        assert!(state.apply_page(req1.generation, Ok(page(vec![c1, c2.clone()], 0, 2, true))));
        assert_eq!(state.commits().len(), 2);
        assert!(state.has_more());
        assert_eq!(state.selected_sha(), None);

        let req2 = state.begin_load_more().expect("next page request");
        assert_eq!(req2.generation, req1.generation);
        assert_eq!(req2.skip, 2);
        assert!(state.is_loading_more());
        assert!(state.begin_load_more().is_none());

        // Overlap on c2 is deduplicated cleanly.
        let c3 = summary("3333333ccc", "Third", vec![]);
        assert!(state.apply_page(req2.generation, Ok(page(vec![c2, c3], 2, 2, false))));
        let shas: Vec<_> = state.commits().iter().map(CommitRow::sha).collect();
        assert_eq!(shas, ["1111111aaa", "2222222bbb", "3333333ccc"]);
        assert!(!state.has_more());
        assert!(state.begin_load_more().is_none());

        // Starting a refresh invalidates older generations.
        let req3 = state.begin_refresh();
        assert!(!state.apply_page(req2.generation, Ok(page(vec![], 0, 2, false))));
        assert_eq!(state.commits().len(), 3);
        assert!(state.apply_page(
            req3.generation,
            Ok(page(
                vec![summary("4444444ddd", "New head", vec![])],
                0,
                2,
                false
            ))
        ));
        assert_eq!(state.commits().len(), 1);
        assert_eq!(state.selected_sha(), None);
    }

    #[test]
    fn errors_fail_empty_list_and_preserve_loaded_commits() {
        let mut state = ProjectCommitsState::new(10);
        let req1 = state.begin_refresh();
        assert!(state.apply_page(req1.generation, Err("git failed".to_owned())));
        assert_eq!(
            state.list_status(),
            &ListStatus::Failed("git failed".into())
        );
        assert_eq!(state.list_error(), Some("git failed"));

        let req2 = state.begin_refresh();
        assert!(state.apply_page(
            req2.generation,
            Ok(page(vec![summary("aaaaaaa1", "One", vec![])], 0, 10, true))
        ));
        assert_eq!(state.list_status(), &ListStatus::Ready);
        assert_eq!(state.list_error(), None);

        // A failing load-more keeps already loaded rows and exposes list_error.
        let more = state.begin_load_more().unwrap();
        assert!(state.apply_page(more.generation, Err("timeout".to_owned())));
        assert_eq!(state.commits().len(), 1);
        assert_eq!(state.list_status(), &ListStatus::Ready);
        assert_eq!(state.list_error(), Some("timeout"));
    }

    #[test]
    fn selection_navigation_and_refresh_preservation() {
        let mut state = ProjectCommitsState::new(10);
        let req = state.begin_refresh();
        let commits = vec![
            summary("a111111", "One", vec![]),
            summary("b222222", "Two", vec![]),
            summary("c333333", "Three", vec![]),
            summary("d444444", "Four", vec![]),
        ];
        state.apply_page(req.generation, Ok(page(commits, 0, 10, false)));
        assert_eq!(state.selected_index(), None);

        // The first move selects the top row; moving alone never opens the detail.
        assert!(state.select_next());
        assert_eq!(state.selected_sha(), Some("a111111"));
        assert!(!state.detail_open());

        assert!(state.select_next());
        assert_eq!(state.selected_sha(), Some("b222222"));
        assert!(state.select_page_down(2));
        assert_eq!(state.selected_sha(), Some("d444444"));
        assert!(!state.select_next());
        assert!(state.select_page_up(3));
        assert_eq!(state.selected_sha(), Some("a111111"));
        assert!(state.select_last());
        assert_eq!(state.selected_sha(), Some("d444444"));
        assert!(state.select_first());
        assert_eq!(state.selected_sha(), Some("a111111"));
        assert!(state.select_sha("c333333"));
        assert!(!state.select_sha("nonexistent"));

        // Refresh where a new commit lands at the top keeps `c333333` selected.
        let req = state.begin_refresh();
        state.apply_page(
            req.generation,
            Ok(page(
                vec![
                    summary("e555555", "Five", vec![]),
                    summary("c333333", "Three", vec![]),
                ],
                0,
                10,
                false,
            )),
        );
        assert_eq!(state.selected_sha(), Some("c333333"));
        assert_eq!(state.selected_index(), Some(1));

        // Refresh where the selected commit disappears clears the selection and closes the detail.
        assert!(state.activate_selected());
        assert!(state.detail_open());
        let req = state.begin_refresh();
        state.apply_page(
            req.generation,
            Ok(page(
                vec![summary("f666666", "Rebased", vec![])],
                0,
                10,
                false,
            )),
        );
        assert_eq!(state.selected_sha(), None);
        assert!(!state.detail_open());
    }

    #[test]
    fn detail_opens_only_on_activation_and_closes_with_the_selection() {
        let mut state = ProjectCommitsState::new(10);
        assert!(!state.activate_selected());
        let req = state.begin_refresh();
        let commits = vec![
            summary("a111111", "One", vec![]),
            summary("b222222", "Two", vec![]),
        ];
        state.apply_page(req.generation, Ok(page(commits, 0, 10, false)));
        assert!(!state.detail_open());
        assert!(!state.activate_selected());
        assert!(!state.activate_index(2));

        assert!(state.activate_index(1));
        assert!(state.detail_open());
        assert_eq!(state.selected_sha(), Some("b222222"));
        assert!(!state.activate_index(1));

        // An open detail follows the selection.
        assert!(state.select_prev());
        assert!(state.detail_open());

        assert!(state.clear_selection());
        assert!(!state.detail_open());
        assert!(state.select_first());
        assert!(!state.detail_open());
    }

    #[test]
    fn detail_loading_tracks_generation_and_selected_file() {
        let mut state = ProjectCommitsState::new(10);
        let c1 = summary("a111111", "One", vec![]);
        let c2 = summary("b222222", "Two", vec![]);
        let req = state.begin_refresh();
        state.apply_page(
            req.generation,
            Ok(page(vec![c1.clone(), c2.clone()], 0, 10, false)),
        );
        assert!(state.begin_load_detail().is_none());
        assert!(state.activate_index(0));

        let d1 = state.begin_load_detail().unwrap();
        assert_eq!(d1.sha, "a111111");
        assert!(state.detail().is_loading());

        assert!(state.apply_detail(
            d1.generation,
            "a111111",
            Ok(detail(c1.clone(), &["a.rs", "b.rs"]))
        ));
        assert!(state.detail().detail().is_some());
        assert!(state.select_file(Some(PathBuf::from("b.rs"))));
        assert!(!state.select_file(Some(PathBuf::from("missing.rs"))));

        // Switching commit resets detail and selected file, and drops stale detail responses.
        assert!(state.select_sha("b222222"));
        assert_eq!(state.detail(), &DetailState::Idle);
        assert_eq!(state.selected_file(), None);
        assert!(!state.apply_detail(d1.generation, "a111111", Ok(detail(c1, &["a.rs"]))));

        let d2 = state.begin_load_detail().unwrap();
        assert!(state.apply_detail(d2.generation, "b222222", Err("corrupt object".into())));
        assert_eq!(state.detail().error(), Some("corrupt object"));
    }

    #[test]
    fn attribution_resolves_roomia_leader_outside_ai_and_enrichment() {
        let mut state = ProjectCommitsState::new(10);
        let req = state.begin_refresh();
        let commits = vec![
            summary(
                "1111111",
                "Add feature",
                vec![
                    ("Roomia-Job", "ab12c"),
                    ("Roomia-Agent", "codex"),
                    ("Roomia-Model", "gpt-5"),
                ],
            ),
            summary("2222222", "Roomia chair job xy98z", vec![]),
            summary("3333333", "Land release", vec![("Roomia-Leader", "claude")]),
            summary(
                "4444444",
                "Fix typo",
                vec![("Co-Authored-By", "Claude Opus <noreply@anthropic.com>")],
            ),
            summary("5555555", "Plain commit", vec![]),
        ];
        state.apply_page(req.generation, Ok(page(commits, 0, 10, false)));

        let rows = state.commits();
        assert!(rows[0].attribution.is_roomia());
        assert_eq!(rows[0].attribution.job_id(), Some("ab12c"));
        assert_eq!(
            rows[0].attribution.badge().as_deref(),
            Some("codex · ab12c")
        );
        assert_eq!(
            rows[0].attribution.label(),
            "Roomia job ab12c, codex (gpt-5)"
        );

        assert!(rows[1].attribution.is_roomia());
        assert_eq!(rows[1].attribution.job_id(), Some("xy98z"));
        assert_eq!(rows[1].attribution.badge().as_deref(), Some("job xy98z"));

        assert!(rows[2].attribution.is_roomia());
        assert_eq!(
            rows[2].attribution.badge().as_deref(),
            Some("leader (claude)")
        );

        assert!(!rows[3].attribution.is_roomia());
        assert!(rows[3].attribution.is_ai());
        assert_eq!(rows[3].attribution.badge().as_deref(), Some("Claude"));

        assert!(!rows[4].attribution.is_ai());
        assert_eq!(rows[4].attribution.badge(), None);

        // Off-thread enrichment (e.g. ancestry + job facts) updates the row in place.
        let mut enriched = HashMap::new();
        enriched.insert(
            "5555555".to_owned(),
            CommitAttribution::from_origin(
                Origin::Job {
                    id: "m99k1".to_owned(),
                    mark: JobMark::Ancestry,
                    merge: false,
                    merged_by: Some("9999999".to_owned()),
                    agent: None,
                    model: None,
                },
                Some("agy".to_owned()),
                Some("gemini".to_owned()),
            ),
        );
        assert_eq!(state.apply_attributions(req.generation, enriched), 1);
        assert_eq!(
            state.commits()[4].attribution.badge().as_deref(),
            Some("agy · m99k1")
        );
        assert_eq!(
            state.commits()[4].attribution.label(),
            "Roomia job m99k1, agy (gemini)"
        );
    }

    #[test]
    fn unpublished_markers_follow_upstream_local_only_and_explicit_shas() {
        let mut state = ProjectCommitsState::new(10);
        let req = state.begin_refresh();
        state.apply_page(
            req.generation,
            Ok(page(
                vec![
                    summary("a1", "Top", vec![]),
                    summary("b2", "Mid", vec![]),
                    summary("c3", "Base", vec![]),
                ],
                0,
                10,
                false,
            )),
        );

        // Before repo state arrives: Unknown.
        assert!(
            state
                .commits()
                .iter()
                .all(|row| row.publish == PublishStatus::Unknown)
        );
        assert_eq!(state.unpublished_count(), None);

        // Upstream 2 ahead: first two are Unpublished, third is Published.
        assert_eq!(
            state.sync_repo_state(Some(repo_state(
                "/repo",
                Some("a1"),
                Some(upstream(2, 0, false))
            ))),
            RepoSync::ReloadRequired
        );
        let statuses: Vec<_> = state.commits().iter().map(|r| r.publish).collect();
        assert_eq!(
            statuses,
            [
                PublishStatus::Unpublished,
                PublishStatus::Unpublished,
                PublishStatus::Published
            ]
        );
        assert_eq!(state.unpublished_count(), Some(2));
        assert_eq!(state.commits()[0].publish.badge(), Some("unpushed"));
        assert_eq!(state.commits()[2].publish.badge(), None);

        // Explicit SHA set overrides linear ahead heuristic (e.g. non-linear history).
        state.set_unpublished_shas(Some(HashSet::from(["a1".to_owned(), "c3".to_owned()])));
        let statuses: Vec<_> = state.commits().iter().map(|r| r.publish).collect();
        assert_eq!(
            statuses,
            [
                PublishStatus::Unpublished,
                PublishStatus::Published,
                PublishStatus::Unpublished
            ]
        );
        assert_eq!(state.unpublished_count(), Some(2));

        // Upstream changes on same HEAD: updates in place without requiring reload.
        assert_eq!(
            state.sync_repo_state(Some(repo_state("/repo", Some("a1"), None))),
            RepoSync::Updated
        );
        assert!(
            state
                .commits()
                .iter()
                .all(|row| row.publish == PublishStatus::LocalOnly && row.is_unpublished())
        );
        assert_eq!(state.commits()[0].publish.badge(), Some("local"));
        assert_eq!(state.unpublished_count(), Some(3));

        // Gone upstream is also LocalOnly.
        assert_eq!(
            state.sync_repo_state(Some(repo_state(
                "/repo",
                Some("a1"),
                Some(upstream(0, 0, true))
            ))),
            RepoSync::Updated
        );
        assert!(
            state
                .commits()
                .iter()
                .all(|row| row.publish == PublishStatus::LocalOnly)
        );
    }

    #[test]
    fn sync_repo_state_handles_empty_root_change_and_clear() {
        let mut state = ProjectCommitsState::new(10);
        assert_eq!(state.sync_repo_state(None), RepoSync::Unchanged);

        assert_eq!(
            state.sync_repo_state(Some(repo_state("/repo-a", Some("a1"), None))),
            RepoSync::ReloadRequired
        );
        let req = state.begin_refresh();
        state.apply_page(
            req.generation,
            Ok(page(vec![summary("a1", "Init", vec![])], 0, 10, false)),
        );
        assert_eq!(state.commits().len(), 1);

        // Switching repo root clears old commits immediately.
        assert_eq!(
            state.sync_repo_state(Some(repo_state("/repo-b", Some("b1"), None))),
            RepoSync::ReloadRequired
        );
        assert!(state.is_empty());
        assert_eq!(state.selected_sha(), None);

        // Empty repo marks Ready with 0 commits and needs no reload.
        assert_eq!(
            state.sync_repo_state(Some(repo_state("/repo-b", None, None))),
            RepoSync::Updated
        );
        assert_eq!(state.list_status(), &ListStatus::Ready);
        assert_eq!(state.unpublished_count(), Some(0));

        // Clearing repo resets everything.
        assert_eq!(state.sync_repo_state(None), RepoSync::Cleared);
        assert_eq!(state.list_status(), &ListStatus::Idle);
    }

    #[test]
    fn queue_subjects_present_recorded_task_title_and_preserve_genuine_git_subjects() {
        let mut state = ProjectCommitsState::new(10);
        let req = state.begin_refresh();
        let commits = vec![
            summary("1111111", "Roomia chair job ab12c", vec![]),
            summary("2222222", "Roomia chair job ab12c (staged changes)", vec![]),
            summary("3333333", "Merge roomia chair job cd34e", vec![]),
            summary(
                "4444444",
                "Fix the lexer",
                vec![("Roomia-Job", "ab12c"), ("Roomia-Agent", "claude2")],
            ),
            summary("5555555", "Roomia chair job xy98z", vec![]),
            summary(
                "6666666",
                "Roomia chair job ab12c",
                vec![("Roomia-Job", "cd34e")],
            ),
        ];
        state.apply_page(req.generation, Ok(page(commits, 0, 10, false)));

        // Before job facts arrive, queue subjects fall back safely to the raw Git subject.
        assert_eq!(state.commits()[0].subject(), "Roomia chair job ab12c");
        assert!(!state.commits()[0].has_resolved_subject());

        let record_ab = JobFacts {
            id: "ab12c".into(),
            room: PathBuf::from("/room"),
            source: FactsSource::Record {
                path: PathBuf::from("/room/jobs/ab12c.json"),
            },
            agent: Some("claude2".into()),
            account: Some("claude2".into()),
            model: Some("opus".into()),
            effort: None,
            role: None,
            task: Some("Fix the parser.\nMore details".into()),
            status: Some("done".into()),
            started: None,
            finished: None,
        };
        let note_cd = JobFacts {
            id: "cd34e".into(),
            room: PathBuf::from("/room"),
            source: FactsSource::SessionNote {
                path: PathBuf::from("/room/vault/sessions/2026-12/Job cd34e (2026-12-30).md"),
            },
            agent: Some("codex1".into()),
            account: None,
            model: None,
            effort: None,
            role: None,
            task: Some("Add retry backoff.".into()),
            status: Some("merged".into()),
            started: None,
            finished: None,
        };
        let missing_xy = JobFacts {
            id: "xy98z".into(),
            room: PathBuf::from("/room"),
            source: FactsSource::Missing,
            agent: None,
            account: None,
            model: None,
            effort: None,
            role: None,
            task: Some("Should be ignored when missing".into()),
            status: None,
            started: None,
            finished: None,
        };

        let mut enriched = HashMap::new();
        enriched.insert(
            "1111111".into(),
            CommitAttribution::from_job_facts(
                state.commits()[0].attribution.origin.clone(),
                Some(&record_ab),
            ),
        );
        enriched.insert(
            "2222222".into(),
            CommitAttribution::from_job_facts(
                state.commits()[1].attribution.origin.clone(),
                Some(&record_ab),
            ),
        );
        enriched.insert(
            "3333333".into(),
            CommitAttribution::from_job_facts(
                state.commits()[2].attribution.origin.clone(),
                Some(&note_cd),
            ),
        );
        enriched.insert(
            "4444444".into(),
            CommitAttribution::from_job_facts(
                state.commits()[3].attribution.origin.clone(),
                Some(&record_ab),
            ),
        );
        enriched.insert(
            "5555555".into(),
            CommitAttribution::from_job_facts(
                state.commits()[4].attribution.origin.clone(),
                Some(&missing_xy),
            ),
        );
        enriched.insert(
            "6666666".into(),
            CommitAttribution::from_job_facts(
                state.commits()[5].attribution.origin.clone(),
                Some(&note_cd),
            ),
        );

        assert_eq!(state.apply_attributions(req.generation, enriched), 5);
        let rows = state.commits();

        // Verified chair, staged-chair, and merge-queue subjects show the task title while
        // preserving the original Git subject.
        assert_eq!(rows[0].subject(), "Fix the parser.");
        assert_eq!(rows[0].original_subject(), "Roomia chair job ab12c");
        assert!(rows[0].has_resolved_subject());

        assert_eq!(rows[1].subject(), "Fix the parser.");
        assert_eq!(
            rows[1].original_subject(),
            "Roomia chair job ab12c (staged changes)"
        );
        assert!(rows[1].has_resolved_subject());

        assert_eq!(rows[2].subject(), "Add retry backoff.");
        assert_eq!(rows[2].original_subject(), "Merge roomia chair job cd34e");
        assert!(rows[2].has_resolved_subject());

        // Genuine Git subject stays untouched even with verified job facts attached.
        assert_eq!(rows[3].subject(), "Fix the lexer");
        assert_eq!(rows[3].original_subject(), "Fix the lexer");
        assert!(!rows[3].has_resolved_subject());

        // Missing job facts fall back safely to the original subject.
        assert_eq!(rows[4].subject(), "Roomia chair job xy98z");
        assert_eq!(rows[4].attribution.task_title, None);
        assert!(!rows[4].has_resolved_subject());

        // Mismatched trailer vs subject refuses to substitute the other job's task title.
        assert_eq!(rows[5].subject(), "Roomia chair job ab12c");
        assert!(!rows[5].has_resolved_subject());

        // Mismatched JobFacts id is ignored by from_job_facts.
        let mismatched =
            CommitAttribution::from_job_facts(rows[0].attribution.origin.clone(), Some(&note_cd));
        assert_eq!(mismatched.task_title, None);
        assert_eq!(mismatched.agent, None);
    }
}

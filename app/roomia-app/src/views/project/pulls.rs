//! The Project tab's PRs sub-tab: split view with a paginated pull request list on the left
//! (state, source → base branches, author, and check summary) and the selected pull request's
//! detail on the right (checks, changed files, bounded file diff reusing [`commit_detail`], and
//! review threads from [`pull_threads`]). All GitHub reads run off the UI thread through
//! [`RemoteRequest`] and [`roomia_core::github::Github`]; stale replies are dropped.

use std::{
    collections::HashSet,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use gpui::{
    AnyElement, Context, Div, Entity, FontWeight, IntoElement, Keystroke,
    ListHorizontalSizingBehavior, ParentElement, ScrollHandle, ScrollStrategy, SharedString,
    Styled, Task, UniformListScrollHandle, Window, div, prelude::*, px, relative, uniform_list,
};
use roomia_core::github::{self, Github};

use super::{
    ProjectSource, ProjectView,
    commit_detail::{ParsedDiff, parse_diff, render_diff_rows, render_truncated_banner},
    commits::no_ligatures,
    file_view::Code,
    git,
    pull_actions::{
        NewPullForm, PullActionKind, PullActions, revalidate_pull_action, words as action_words,
    },
    pull_threads::PullThreads,
    words,
};
use crate::{
    state::{
        project_file,
        project_issues::{ProjectSub, RemoteTarget, remote_name, remote_target},
        project_pulls::{
            CheckOutcome, CheckSummary, DEFAULT_PAGE_SIZE, DetailState, DiffState, ListStatus,
            ProjectPullsState, PullDetailData, PullFile, PullFilterState, PullState, PullSummary,
        },
        project_remote::RemoteRequest,
        project_repo::{ProjectRepoState, RepoBinding, RepoStatus},
    },
    theme::{Color, Theme},
    views::widgets::{Icon, button, hsla, icon, pill, tint_dot},
};

/// Rows moved by Page Up and Page Down.
const PAGE_STEP: isize = 10;
/// Maximum height of the checks summary box inside the PR detail pane.
const CHECKS_MAX_HEIGHT: f32 = 110.0;
/// Maximum height of the changed-files list above the diff viewport.
const FILES_LIST_MAX_HEIGHT: f32 = 180.0;
/// Maximum height of the PR description/conversation box above review threads.
const CONVERSATION_MAX_HEIGHT: f32 = 200.0;

mod labels {
    use roomia_i18n::t;

    pub fn binary_notice() -> &'static str {
        t("pulls.binary_notice", "Binary file — diff not shown.")
    }
    pub fn checks_failed() -> &'static str {
        t("pulls.checks_failed", "Checks failed")
    }
    pub fn checks_heading() -> &'static str {
        t("pulls.checks_heading", "Checks")
    }
    pub fn checks_neutral() -> &'static str {
        t("pulls.checks_neutral", "Checks neutral")
    }
    pub fn checks_passed() -> &'static str {
        t("pulls.checks_passed", "Checks passed")
    }
    pub fn checks_pending() -> &'static str {
        t("pulls.checks_pending", "Checks running")
    }
    pub fn comments_heading() -> &'static str {
        t("pulls.comments_heading", "Conversation")
    }
    pub fn count_of(shown: usize, total: usize) -> String {
        t("pulls.count_of", "{shown} of {total}")
            .replace("{shown}", &shown.to_string())
            .replace("{total}", &total.to_string())
    }
    pub fn description_heading() -> &'static str {
        t("pulls.description_heading", "Description")
    }
    pub fn detail_loading() -> &'static str {
        t("pulls.detail_loading", "Loading pull request details…")
    }
    pub fn diff_empty() -> &'static str {
        t("pulls.diff_empty", "No text diff to display.")
    }
    pub fn diff_loading() -> &'static str {
        t("pulls.diff_loading", "Loading file diff…")
    }
    pub fn diff_truncated(limit: &str) -> String {
        t("pulls.diff_truncated", "Diff truncated at {limit}.").replace("{limit}", limit)
    }
    pub fn empty() -> &'static str {
        t("pulls.empty", "This repository has no pull requests.")
    }
    pub fn files_count(count: usize) -> String {
        if count == 1 {
            t("pulls.files_one", "1 changed file").to_owned()
        } else {
            t("pulls.files_many", "{count} changed files").replace("{count}", &count.to_string())
        }
    }
    pub fn filter_all() -> &'static str {
        t("pulls.filter_all", "All")
    }
    pub fn filter_closed() -> &'static str {
        t("pulls.filter_closed", "Closed")
    }
    pub fn filter_open() -> &'static str {
        t("pulls.filter_open", "Open")
    }
    pub fn load_more() -> &'static str {
        t("pulls.load_more", "Load more")
    }
    pub fn loading() -> &'static str {
        t("pulls.loading", "Loading pull requests…")
    }
    pub fn no_files() -> &'static str {
        t("pulls.no_files", "No changed files in this pull request.")
    }
    pub fn no_github_remote() -> &'static str {
        t(
            "pulls.no_github_remote",
            "This project is not on GitHub: it has no GitHub remote.",
        )
    }
    pub fn refresh() -> &'static str {
        t("pulls.refresh", "Refresh")
    }
    pub fn refreshing() -> &'static str {
        t("pulls.refreshing", "Refreshing…")
    }
    pub fn retry() -> &'static str {
        t("pulls.retry", "Retry")
    }
    pub fn reviews_heading() -> &'static str {
        t("pulls.reviews_heading", "Reviews")
    }
    pub fn select_pr() -> &'static str {
        t(
            "pulls.select_pr",
            "Select a pull request to see its details.",
        )
    }
    pub fn state_closed() -> &'static str {
        t("pulls.state_closed", "Closed")
    }
    pub fn state_draft() -> &'static str {
        t("pulls.state_draft", "Draft")
    }
    pub fn state_merged() -> &'static str {
        t("pulls.state_merged", "Merged")
    }
    pub fn state_open() -> &'static str {
        t("pulls.state_open", "Open")
    }
    pub fn tab_files() -> &'static str {
        t("pulls.tab_files", "Files")
    }
    pub fn tab_threads() -> &'static str {
        t("pulls.tab_threads", "Threads")
    }
    pub fn unknown_author() -> &'static str {
        t("pulls.unknown_author", "Unknown author")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DetailTab {
    #[default]
    Files,
    Threads,
}

fn filter_label(filter: PullFilterState) -> &'static str {
    match filter {
        PullFilterState::Open => labels::filter_open(),
        PullFilterState::Closed => labels::filter_closed(),
        PullFilterState::All => labels::filter_all(),
    }
}

fn state_label(state: PullState) -> &'static str {
    match state {
        PullState::Open => labels::state_open(),
        PullState::Draft => labels::state_draft(),
        PullState::Merged => labels::state_merged(),
        PullState::Closed => labels::state_closed(),
    }
}

fn state_color(theme: &Theme, state: PullState) -> Color {
    let c = &theme.colors;
    match state {
        PullState::Open => c.good,
        PullState::Draft => c.muted,
        PullState::Merged => c.accent,
        PullState::Closed => c.faint,
    }
}

fn check_outcome_color(theme: &Theme, outcome: CheckOutcome) -> Color {
    let c = &theme.colors;
    match outcome {
        CheckOutcome::Passed => c.good,
        CheckOutcome::Failed => c.bad,
        CheckOutcome::Pending => c.warn,
        CheckOutcome::Neutral => c.muted,
    }
}

fn check_summary_label(summary: CheckSummary) -> Option<(&'static str, CheckOutcome)> {
    let outcome = summary.overall()?;
    let label = match outcome {
        CheckOutcome::Passed => labels::checks_passed(),
        CheckOutcome::Failed => labels::checks_failed(),
        CheckOutcome::Pending => labels::checks_pending(),
        CheckOutcome::Neutral => labels::checks_neutral(),
    };
    Some((label, outcome))
}

fn pr_dot_color(theme: &Theme, pull: &PullSummary) -> Color {
    if pull.state == PullState::Open
        && let Some(outcome) = pull.checks.and_then(CheckSummary::overall)
    {
        return check_outcome_color(theme, outcome);
    }
    state_color(theme, pull.state)
}

fn resolve_with_gh(root: &Path) -> Result<Option<String>, String> {
    Github::resolve_repository(root).map(Some).map_err(|error| {
        if error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return "Install GitHub CLI (gh) on PATH and run gh auth login.".to_owned();
        }
        format!("{error}. Check gh auth status and repository access.")
    })
}

fn read_github_repository(
    root: &Path,
    preferred_remote: Option<&str>,
) -> Result<Option<String>, String> {
    let Ok(remotes) = git(root, &["remote", "-v"]) else {
        return resolve_with_gh(root);
    };
    match remote_target(&String::from_utf8_lossy(&remotes), preferred_remote) {
        RemoteTarget::Repository(repo) => Ok(Some(repo)),
        RemoteTarget::SshAlias => resolve_with_gh(root),
        RemoteTarget::CheckHosts(candidates) => {
            let mut checked = HashSet::new();
            for candidate in candidates {
                if checked.insert(candidate.host.clone())
                    && Github::auth_status_host(&candidate.host)
                {
                    return Ok(Some(candidate.repository));
                }
            }
            Ok(None)
        }
        RemoteTarget::NotOnGithub => Ok(None),
    }
}

/// Controller for the PRs sub-tab: repository binding, resolved GitHub target, pure PR state,
/// cached parsed diff, mounted [`PullThreads`] entity, scroll handles, and background tasks.
pub(super) struct ProjectPrs {
    root: Option<PathBuf>,
    binding: Option<RepoBinding>,
    shown: bool,
    repository: Option<String>,
    remote_error: Option<String>,
    remote_task: Option<Task<()>>,
    list_task: Option<Task<()>>,
    detail_task: Option<Task<()>>,
    diff_task: Option<Task<()>>,
    state: ProjectPullsState,
    detail_tab: DetailTab,
    parsed_diff: Option<(u64, String, ParsedDiff)>,
    threads: Option<(u64, Entity<PullThreads>)>,
    list_scroll: UniformListScrollHandle,
    checks_scroll: ScrollHandle,
    files_scroll: ScrollHandle,
    diff_scroll: UniformListScrollHandle,
    conversation_scroll: ScrollHandle,
    pub(super) new_form: NewPullForm,
    pub(super) actions: PullActions,
}

impl ProjectPrs {
    pub(super) fn new(cx: &mut Context<ProjectView>) -> Self {
        Self {
            root: None,
            binding: None,
            shown: false,
            repository: None,
            remote_error: None,
            remote_task: None,
            list_task: None,
            detail_task: None,
            diff_task: None,
            state: ProjectPullsState::new(DEFAULT_PAGE_SIZE),
            detail_tab: DetailTab::Files,
            parsed_diff: None,
            threads: None,
            list_scroll: UniformListScrollHandle::new(),
            checks_scroll: ScrollHandle::new(),
            files_scroll: ScrollHandle::new(),
            diff_scroll: UniformListScrollHandle::new(),
            conversation_scroll: ScrollHandle::new(),
            new_form: NewPullForm::new(cx),
            actions: PullActions::new(cx),
        }
    }

    #[cfg(feature = "snapshots")]
    pub(super) fn set_offline_notice(&mut self, notice: &str) {
        self.remote_task = None;
        self.list_task = None;
        self.detail_task = None;
        self.diff_task = None;
        self.remote_error = Some(notice.to_owned());
    }

    /// Synchronizes the PRs sub-tab with the active workspace, repository binding, and visibility.
    /// Changing workspace or repository binding drops stale state and tasks.
    pub(super) fn sync(
        &mut self,
        root: Option<&Path>,
        repo: &ProjectRepoState,
        shown: bool,
        cx: &mut Context<ProjectView>,
    ) {
        let current_binding = repo.binding();
        let binding_changed = self.binding != current_binding || self.root.as_deref() != root;
        if binding_changed {
            self.root = root.map(Path::to_owned);
            self.binding = current_binding;
            self.repository = None;
            self.remote_error = None;
            self.remote_task = None;
            self.list_task = None;
            self.detail_task = None;
            self.diff_task = None;
            self.state.reset();
            self.parsed_diff = None;
            self.threads = None;
            self.new_form.reset();
            self.actions.reset();
            self.list_scroll = UniformListScrollHandle::new();
            self.checks_scroll = ScrollHandle::new();
            self.files_scroll = ScrollHandle::new();
            self.diff_scroll = UniformListScrollHandle::new();
            self.conversation_scroll = ScrollHandle::new();
        }
        let on_screen = shown && self.binding.is_some();
        let opened = on_screen && (binding_changed || !self.shown);
        self.shown = on_screen;
        if !shown {
            self.remote_task = None;
            self.list_task = None;
            self.detail_task = None;
            self.diff_task = None;
            return;
        }
        if opened {
            if self.repository.is_some() {
                self.refresh_list(repo, cx);
            } else {
                self.resolve_remote(repo, cx);
            }
        }
    }

    fn resolve_remote(&mut self, repo: &ProjectRepoState, cx: &mut Context<ProjectView>) {
        let Some(binding) = self.binding.clone() else {
            return;
        };
        let root = binding.root().to_path_buf();
        let preferred_remote = repo
            .state()
            .and_then(|state| state.upstream.as_ref())
            .and_then(|upstream| remote_name(&upstream.name))
            .map(str::to_owned);
        self.remote_error = None;
        self.remote_task = Some(cx.spawn(async move |this, cx| {
            let resolved = cx
                .background_spawn(async move {
                    read_github_repository(&root, preferred_remote.as_deref())
                })
                .await;
            this.update(cx, |view, cx| {
                if !view.repo.is_current_binding(&binding) {
                    return;
                }
                view.prs.remote_task = None;
                match resolved {
                    Ok(Some(repository)) => {
                        view.prs.repository = Some(repository);
                        view.prs.remote_error = None;
                        if view.sub == ProjectSub::Prs {
                            view.prs.refresh_list(&view.repo, cx);
                        }
                    }
                    Ok(None) => {
                        view.prs.repository = None;
                        view.prs.remote_error = Some(labels::no_github_remote().to_owned());
                    }
                    Err(error) => {
                        view.prs.repository = None;
                        view.prs.remote_error = Some(error);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn refresh(&mut self, repo: &ProjectRepoState, cx: &mut Context<ProjectView>) {
        if self.repository.is_some() {
            self.refresh_list(repo, cx);
            if let Some((number, generation)) = self.state.reload_selected_detail() {
                self.load_detail(repo, number, generation, cx);
            }
        } else {
            self.resolve_remote(repo, cx);
        }
    }

    fn set_filter(
        &mut self,
        filter: PullFilterState,
        repo: &ProjectRepoState,
        cx: &mut Context<ProjectView>,
    ) {
        if !self.state.set_filter(filter) {
            return;
        }
        self.detail_task = None;
        self.diff_task = None;
        self.parsed_diff = None;
        self.threads = None;
        self.actions.blur_comment();
        self.list_scroll = UniformListScrollHandle::new();
        self.diff_scroll = UniformListScrollHandle::new();
        if self.repository.is_some() {
            self.refresh_list(repo, cx);
        }
        cx.notify();
    }

    fn refresh_list(&mut self, repo: &ProjectRepoState, cx: &mut Context<ProjectView>) {
        let Some(repository) = self.repository.clone() else {
            return;
        };
        let filter = self.state.filter().to_github();
        let generation = self.state.begin_list_load();
        let request = match RemoteRequest::new(repo, &repository) {
            Ok(request) => request,
            Err(error) => {
                self.state.apply_list(generation, Err(error.to_owned()));
                cx.notify();
                return;
            }
        };
        self.list_task = Some(cx.spawn(async move |this, cx| {
            let remote_result = cx
                .background_spawn(async move { request.run(|gh| gh.list_pulls(filter)) })
                .await;
            this.update(cx, |view, cx| {
                view.prs.list_task = None;
                let Some(current_repo) = view.prs.repository.as_deref() else {
                    return;
                };
                if let Some(result) = remote_result.into_current(&view.repo, current_repo)
                    && view.prs.state.apply_list(generation, result)
                {
                    if matches!(view.prs.state.list_status(), ListStatus::Ready) {
                        view.prs.new_form.refreshed();
                        view.prs.actions.refreshed_all();
                    }
                    if let Some((number, detail_gen)) = view.prs.state.ensure_detail_load() {
                        view.prs.load_detail(&view.repo, number, detail_gen, cx);
                    }
                    if view.prs.detail_tab == DetailTab::Threads {
                        let theme = view.theme.clone();
                        view.prs.ensure_threads(&theme, cx);
                    }
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn load_detail(
        &mut self,
        repo: &ProjectRepoState,
        number: u64,
        generation: u64,
        cx: &mut Context<ProjectView>,
    ) {
        let Some(repository) = self.repository.clone() else {
            return;
        };
        let request = match RemoteRequest::new(repo, &repository) {
            Ok(request) => request,
            Err(error) => {
                self.state
                    .apply_detail(generation, number, Err(error.to_owned()));
                cx.notify();
                return;
            }
        };
        self.files_scroll = ScrollHandle::new();
        self.checks_scroll = ScrollHandle::new();
        self.conversation_scroll = ScrollHandle::new();
        self.detail_task = Some(cx.spawn(async move |this, cx| {
            let remote_result = cx
                .background_spawn(async move { request.run(|gh| gh.view_pull(number)) })
                .await;
            this.update(cx, |view, cx| {
                view.prs.detail_task = None;
                let Some(current_repo) = view.prs.repository.as_deref() else {
                    return;
                };
                if let Some(result) = remote_result.into_current(&view.repo, current_repo)
                    && view.prs.state.apply_detail(generation, number, result)
                {
                    if let DetailState::Ready(detail) = view.prs.state.detail() {
                        let oid = detail.pull.head_oid.clone();
                        let is_open =
                            matches!(detail.pull.state, PullState::Open | PullState::Draft);
                        view.prs.actions.refreshed(number, Some(&oid), is_open);
                    }
                    view.prs.sync_selected_file_diff(&view.repo, cx);
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn sync_selected_file_diff(&mut self, repo: &ProjectRepoState, cx: &mut Context<ProjectView>) {
        if let Some(number) = self.state.needs_diff_load() {
            let generation = self.state.begin_diff_load(number);
            self.load_diff(repo, number, generation, cx);
            return;
        }
        self.refresh_parsed_diff();
    }

    fn load_diff(
        &mut self,
        repo: &ProjectRepoState,
        number: u64,
        generation: u64,
        cx: &mut Context<ProjectView>,
    ) {
        let Some(repository) = self.repository.clone() else {
            return;
        };
        let request = match RemoteRequest::new(repo, &repository) {
            Ok(request) => request,
            Err(error) => {
                self.state
                    .apply_diff(generation, number, Err(error.to_owned()));
                cx.notify();
                return;
            }
        };
        self.parsed_diff = None;
        self.diff_scroll = UniformListScrollHandle::new();
        self.diff_task = Some(cx.spawn(async move |this, cx| {
            let remote_result = cx
                .background_spawn(async move { request.run(|gh| gh.pull_diff(number)) })
                .await;
            this.update(cx, |view, cx| {
                view.prs.diff_task = None;
                let Some(current_repo) = view.prs.repository.as_deref() else {
                    return;
                };
                if let Some(result) = remote_result.into_current(&view.repo, current_repo)
                    && view.prs.state.apply_diff(generation, number, result)
                {
                    view.prs.refresh_parsed_diff();
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn refresh_parsed_diff(&mut self) {
        let Some(number) = self.state.selected_number() else {
            self.parsed_diff = None;
            return;
        };
        let Some(path) = self.state.selected_file().map(str::to_owned) else {
            self.parsed_diff = None;
            return;
        };
        if let Some((cached_num, cached_path, _)) = &self.parsed_diff
            && *cached_num == number
            && *cached_path == path
        {
            return;
        }
        self.parsed_diff = self
            .state
            .selected_file_diff()
            .map(|diff| (number, path, parse_diff(&diff)));
        self.diff_scroll = UniformListScrollHandle::new();
    }

    fn active_parsed_diff(&self) -> Option<&ParsedDiff> {
        let number = self.state.selected_number()?;
        let path = self.state.selected_file()?;
        match &self.parsed_diff {
            Some((n, p, parsed)) if *n == number && p == path => Some(parsed),
            _ => None,
        }
    }

    fn ensure_threads(&mut self, theme: &Arc<Theme>, cx: &mut Context<ProjectView>) {
        let Some(number) = self.state.selected_number() else {
            self.threads = None;
            return;
        };
        if self.threads.as_ref().is_some_and(|(n, _)| *n == number) {
            return;
        }
        let Some(repository) = self.repository.as_deref() else {
            self.threads = None;
            return;
        };
        let Ok(github) = Github::new(repository) else {
            self.threads = None;
            return;
        };
        let theme = theme.clone();
        let entity = cx.new(|cx| PullThreads::new(theme, github, number, cx));
        self.threads = Some((number, entity));
    }

    fn select_row(
        &mut self,
        index: usize,
        theme: &Arc<Theme>,
        repo: &ProjectRepoState,
        cx: &mut Context<ProjectView>,
    ) {
        self.actions.blur_comment();
        if let Some((number, generation)) = self.state.select_index(index) {
            self.diff_task = None;
            self.parsed_diff = None;
            self.load_detail(repo, number, generation, cx);
        }
        if self.detail_tab == DetailTab::Threads {
            self.ensure_threads(theme, cx);
        }
        if let Some(selected) = self.state.selected_index() {
            self.list_scroll
                .scroll_to_item(selected, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    fn select_file(
        &mut self,
        path: String,
        repo: &ProjectRepoState,
        cx: &mut Context<ProjectView>,
    ) {
        if !self.state.select_file(Some(path)) {
            return;
        }
        self.sync_selected_file_diff(repo, cx);
        cx.notify();
    }

    fn set_detail_tab(
        &mut self,
        tab: DetailTab,
        theme: &Arc<Theme>,
        repo: &ProjectRepoState,
        cx: &mut Context<ProjectView>,
    ) {
        if self.detail_tab == tab {
            return;
        }
        self.detail_tab = tab;
        match tab {
            DetailTab::Files => self.sync_selected_file_diff(repo, cx),
            DetailTab::Threads => self.ensure_threads(theme, cx),
        }
        cx.notify();
    }

    pub(super) fn open_new_form(
        &mut self,
        repo: &ProjectRepoState,
        window: &mut Window,
        cx: &mut Context<ProjectView>,
    ) {
        self.actions.blur_comment();
        let default_head = repo
            .state()
            .and_then(|state| state.branch())
            .map(str::to_owned);
        let default_base = self
            .state
            .visible_pulls()
            .first()
            .map(|pr| pr.base_ref.as_str())
            .filter(|base| !base.is_empty())
            .unwrap_or("main")
            .to_owned();
        self.new_form
            .open(default_head.as_deref(), &default_base, window, cx);
    }

    pub(super) fn submit_new_pull(
        &mut self,
        repo: &ProjectRepoState,
        cx: &mut Context<ProjectView>,
    ) {
        let Some(repository) = self.repository.clone() else {
            self.new_form
                .set_error(labels::no_github_remote().to_owned());
            cx.notify();
            return;
        };
        let request = match RemoteRequest::new(repo, &repository) {
            Ok(request) => request,
            Err(error) => {
                self.new_form.set_error(error.to_owned());
                cx.notify();
                return;
            }
        };
        let Some(params) = self.new_form.begin_create() else {
            return;
        };
        let task = cx.spawn(async move |this, cx| {
            let remote = cx
                .background_spawn(async move {
                    request.run(|gh| {
                        gh.create_pull(&params.base, &params.head, &params.title, &params.body)
                            .map(|created| created.number)
                    })
                })
                .await;
            this.update(cx, |view, cx| {
                let Some(current_repo) = view.prs.repository.as_deref() else {
                    return;
                };
                let Some(result) = remote.into_current(&view.repo, current_repo) else {
                    return;
                };
                if let Some(number) = view.prs.new_form.finish_create(result) {
                    if view.prs.state.filter() == PullFilterState::Closed {
                        view.prs.state.set_filter(PullFilterState::Open);
                    }
                    if let Some((num, detail_gen)) = view.prs.state.select_number(number) {
                        view.prs.load_detail(&view.repo, num, detail_gen, cx);
                    }
                }
                view.prs.refresh_list(&view.repo, cx);
                cx.notify();
            })
            .ok();
        });
        self.new_form.set_task(task);
        cx.notify();
    }

    pub(super) fn submit_comment(
        &mut self,
        number: u64,
        repo: &ProjectRepoState,
        cx: &mut Context<ProjectView>,
    ) {
        let Some(repository) = self.repository.clone() else {
            self.actions
                .set_comment_error(number, labels::no_github_remote().to_owned());
            cx.notify();
            return;
        };
        let request = match RemoteRequest::new(repo, &repository) {
            Ok(request) => request,
            Err(error) => {
                self.actions.set_comment_error(number, error.to_owned());
                cx.notify();
                return;
            }
        };
        let Some(body) = self.actions.begin_comment(number) else {
            return;
        };
        let task = cx.spawn(async move |this, cx| {
            let remote = cx
                .background_spawn(async move { request.run(|gh| gh.comment_pull(number, &body)) })
                .await;
            this.update(cx, |view, cx| {
                let Some(current_repo) = view.prs.repository.as_deref() else {
                    return;
                };
                let Some(result) = remote.into_current(&view.repo, current_repo) else {
                    return;
                };
                view.prs.actions.finish_comment(number, result);
                if view.prs.state.selected_number() == Some(number)
                    && let Some((num, detail_gen)) = view.prs.state.reload_selected_detail()
                {
                    view.prs.load_detail(&view.repo, num, detail_gen, cx);
                }
                cx.notify();
            })
            .ok();
        });
        self.actions.set_task(number, task);
        cx.notify();
    }

    pub(super) fn confirm_pull_action(
        &mut self,
        number: u64,
        repo: &ProjectRepoState,
        cx: &mut Context<ProjectView>,
    ) {
        let Some(repository) = self.repository.clone() else {
            if let Some((kind, _)) = self.actions.begin_confirmed_action(number) {
                self.actions
                    .finish_action(number, kind, Err(labels::no_github_remote().to_owned()));
            }
            cx.notify();
            return;
        };
        let Some((kind, expected_sha)) = self.actions.begin_confirmed_action(number) else {
            return;
        };
        let request = match RemoteRequest::new(repo, &repository) {
            Ok(request) => request,
            Err(error) => {
                self.actions
                    .finish_action(number, kind, Err(error.to_owned()));
                cx.notify();
                return;
            }
        };
        let task = cx.spawn(async move |this, cx| {
            let remote = cx
                .background_spawn(async move {
                    request.run(|gh| {
                        let fresh = gh.view_pull(number)?;
                        let options = match kind {
                            PullActionKind::Close => None,
                            PullActionKind::Merge | PullActionKind::Squash => {
                                Some(gh.merge_options()?)
                            }
                        };
                        if let Err(reason) =
                            revalidate_pull_action(&fresh, &expected_sha, kind, options.as_ref())
                        {
                            anyhow::bail!("{reason}");
                        }
                        match kind {
                            PullActionKind::Close => gh.close_pull(number),
                            PullActionKind::Merge => {
                                gh.merge_pull(number, &expected_sha, github::MergeMethod::Merge)?;
                                Ok(())
                            }
                            PullActionKind::Squash => {
                                gh.merge_pull(number, &expected_sha, github::MergeMethod::Squash)?;
                                Ok(())
                            }
                        }
                    })
                })
                .await;
            this.update(cx, |view, cx| {
                let Some(current_repo) = view.prs.repository.as_deref() else {
                    return;
                };
                let Some(result) = remote.into_current(&view.repo, current_repo) else {
                    return;
                };
                view.prs.actions.finish_action(number, kind, result);
                view.prs.refresh(&view.repo, cx);
                cx.notify();
            })
            .ok();
        });
        self.actions.set_task(number, task);
        cx.notify();
    }

    /// Escape closes the new-PR modal or active confirmation; Up, Down, Page Up, and Page Down
    /// move the PR selection and expand pagination at the end.
    pub(super) fn key(
        &mut self,
        stroke: &Keystroke,
        theme: &Arc<Theme>,
        repo: &ProjectRepoState,
        cx: &mut Context<ProjectView>,
    ) -> bool {
        if stroke.modifiers.modified() {
            return false;
        }
        if stroke.key == "escape" {
            if self.new_form.is_open() {
                if self.new_form.close() {
                    cx.notify();
                    return true;
                }
                return false;
            }
            if let Some(number) = self.state.selected_number()
                && self.actions.cancel_confirm(number)
            {
                cx.notify();
                return true;
            }
            return false;
        }
        if self.new_form.is_open() {
            return false;
        }
        let load = match stroke.key.as_str() {
            "up" => self.state.select_prev(),
            "down" => self.state.select_next(),
            "pageup" => self.state.select_step(-PAGE_STEP),
            "pagedown" => self.state.select_step(PAGE_STEP),
            _ => return false,
        };
        if let Some((number, generation)) = load {
            self.diff_task = None;
            self.parsed_diff = None;
            self.load_detail(repo, number, generation, cx);
        }
        if self.detail_tab == DetailTab::Threads {
            self.ensure_threads(theme, cx);
        }
        if let Some(selected) = self.state.selected_index() {
            self.list_scroll
                .scroll_to_item(selected, ScrollStrategy::Nearest);
        }
        cx.notify();
        true
    }

    // ---- rendering ----

    pub(super) fn render(&self, view: &ProjectView, cx: &mut Context<ProjectView>) -> Div {
        let theme = &view.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let message = |text: SharedString| {
            div()
                .flex_none()
                .px(px(s.pad))
                .py(px(s.pad_small))
                .text_color(hsla(c.faint))
                .child(text)
        };
        let warning = |text: String| message(text.into()).text_color(hsla(c.warn));
        let pane = div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col();

        match &view.source {
            ProjectSource::NoRoom => return pane.child(message(words::select_room().into())),
            ProjectSource::Loading => return pane.child(message(words::reading_room().into())),
            ProjectSource::Unavailable => {
                return pane.child(message(words::unavailable().into()));
            }
            ProjectSource::Workspace(_) => {}
        }

        match view.repo.status() {
            RepoStatus::Idle | RepoStatus::Loading => {
                return pane.child(message(labels::loading().into()));
            }
            RepoStatus::Unavailable(reason) => {
                return pane.child(warning(reason.clone()));
            }
            RepoStatus::Ready(_) => {}
        }

        let pane = pane.child(self.render_toolbar(theme, cx));

        if self.remote_task.is_some() {
            return pane.child(message(labels::loading().into()));
        }
        if let Some(error) = &self.remote_error {
            return pane.child(warning(error.clone()));
        }

        let modal = self.new_form.render(theme, self.repository.is_some(), cx);

        let visible = self.state.visible_pulls();
        if visible.is_empty() {
            let empty_pane = match self.state.list_status() {
                ListStatus::Idle | ListStatus::Loading => {
                    pane.child(message(labels::loading().into()))
                }
                ListStatus::Failed(error) => pane.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .px(px(s.pad))
                        .py(px(s.pad_small))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(hsla(c.warn))
                                .child(error.clone()),
                        )
                        .child(
                            button(theme, "pulls-list-retry", labels::retry(), false).on_click(
                                cx.listener(|view, _, window, cx| {
                                    view.focus(window, cx);
                                    view.prs.refresh_list(&view.repo, cx);
                                }),
                            ),
                        ),
                ),
                ListStatus::Ready => pane.child(message(labels::empty().into())),
            };
            return empty_pane.children(modal);
        }

        let inline_error = match self.state.list_status() {
            ListStatus::Failed(error) => Some(warning(error.clone())),
            _ => None,
        };

        let theme_for_rows = theme.clone();
        let list = uniform_list(
            "project-pulls-list",
            visible.len(),
            cx.processor(move |view, range, _, cx| view.prs.pull_rows(&theme_for_rows, range, cx)),
        )
        .track_scroll(&self.list_scroll)
        .flex_1()
        .min_h_0()
        .w_full()
        .px(px(s.pad_small))
        .py(px(s.tiny));

        let load_more_bar = self.state.has_more().then(|| {
            div()
                .flex_none()
                .px(px(s.pad))
                .py(px(s.pad_small))
                .border_t_1()
                .border_color(hsla(c.line_soft))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(s.pad_small))
                .text_size(px(s.text_small))
                .child(
                    div()
                        .text_color(hsla(c.faint))
                        .child(labels::count_of(visible.len(), self.state.total_count())),
                )
                .child(
                    button(theme, "pulls-load-more", labels::load_more(), false).on_click(
                        cx.listener(|view, _, window, cx| {
                            view.focus(window, cx);
                            if view.prs.state.load_more() {
                                cx.notify();
                            }
                        }),
                    ),
                )
        });

        let list_pane = div()
            .flex_none()
            .w(relative(0.36))
            .min_w(px(s.project_list_width * 0.85))
            .max_w(px(420.0))
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .children(inline_error)
            .child(list)
            .children(load_more_bar);

        let detail_pane = match self.state.selected_pull() {
            Some(pull) => self.render_detail_pane(theme, &view.code, pull, cx),
            None => div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .border_l_1()
                .border_color(hsla(c.line))
                .child(message(labels::select_pr().into())),
        };

        pane.child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(list_pane)
                .child(detail_pane),
        )
        .children(modal)
    }

    fn render_toolbar(&self, theme: &Theme, cx: &mut Context<ProjectView>) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let refreshing = self.remote_task.is_some() || self.list_task.is_some();
        let active_filter = self.state.filter();
        let filter_switch = div()
            .flex()
            .flex_none()
            .h(px(s.button))
            .rounded(px(theme.radii.button))
            .overflow_hidden()
            .border_1()
            .border_color(hsla(c.line))
            .text_size(px(s.text_small))
            .children(
                PullFilterState::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(ix, filter)| {
                        let active = active_filter == filter;
                        div()
                            .id(("pulls-filter", ix))
                            .flex()
                            .items_center()
                            .px(px(s.pad_small))
                            .cursor_pointer()
                            .text_color(hsla(if active { c.text } else { c.muted }))
                            .bg(hsla(if active { c.raised } else { c.bar }))
                            .when(ix > 0, |el| el.border_l_1().border_color(hsla(c.line)))
                            .hover(|el| el.bg(hsla(c.hover)))
                            .child(filter_label(filter))
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.focus(window, cx);
                                view.prs.set_filter(filter, &view.repo, cx);
                            }))
                    }),
            );

        div()
            .flex_none()
            .h(px(s.bar_height))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .border_b_1()
            .border_color(hsla(c.line))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.muted))
                            .children(self.repository.clone()),
                    )
                    .when(self.state.total_count() > 0, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(labels::count_of(
                                    self.state.visible_pulls().len(),
                                    self.state.total_count(),
                                )),
                        )
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(filter_switch)
                    .child(
                        button(
                            theme,
                            "pulls-refresh",
                            if refreshing {
                                labels::refreshing()
                            } else {
                                labels::refresh()
                            },
                            false,
                        )
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.focus(window, cx);
                            view.prs.refresh(&view.repo, cx);
                        })),
                    )
                    .child(
                        button(theme, "pulls-new", action_words::new_pull(), false)
                            .when(self.repository.is_none(), |el| {
                                el.cursor_default().opacity(theme.opacity.stopped)
                            })
                            .when(self.repository.is_some(), |el| {
                                el.on_click(cx.listener(|view, _, window, cx| {
                                    view.prs.open_new_form(&view.repo, window, cx);
                                }))
                            }),
                    ),
            )
    }

    fn pull_rows(
        &self,
        theme: &Arc<Theme>,
        range: Range<usize>,
        cx: &mut Context<ProjectView>,
    ) -> Vec<AnyElement> {
        let s = &theme.sizes;
        let c = &theme.colors;
        let visible = self.state.visible_pulls();
        let selected = self.state.selected_number();
        let features = no_ligatures();

        range
            .filter_map(|ix| visible.get(ix).map(|pr| (ix, pr)))
            .map(|(ix, pr)| {
                let is_selected = selected == Some(pr.number);
                let dot_color = pr_dot_color(theme, pr);
                let author = pr
                    .author
                    .as_deref()
                    .unwrap_or_else(|| labels::unknown_author());
                let mut meta = format!(
                    "#{} · {} → {} · {}",
                    pr.number, pr.head_ref, pr.base_ref, author
                );
                if let Some((check_text, _)) = pr.checks.and_then(check_summary_label) {
                    meta.push_str(" · ");
                    meta.push_str(check_text);
                }
                let state_fg = state_color(theme, pr.state);
                let theme_click = theme.clone();

                div()
                    .id(("project-pr-row", ix))
                    .w_full()
                    .px(px(s.pad_small))
                    .py(px(s.tiny))
                    .rounded(px(theme.radii.row))
                    .flex()
                    .items_start()
                    .gap(px(s.pad_small))
                    .cursor_pointer()
                    .font_features(features.clone())
                    .when(is_selected, |el| el.bg(hsla(c.raised)))
                    .hover(|el| el.bg(hsla(c.hover)))
                    .child(
                        div()
                            .flex_none()
                            .pt(px(5.0))
                            .child(tint_dot(theme, dot_color, true)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(s.tiny))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_size(px(s.text_label))
                                            .text_color(hsla(c.text))
                                            .child(pr.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_size(px(s.text_small))
                                            .text_color(hsla(state_fg))
                                            .child(state_label(pr.state)),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .truncate()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.faint))
                                    .child(meta),
                            ),
                    )
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.focus(window, cx);
                        view.prs.select_row(ix, &theme_click, &view.repo, cx);
                    }))
                    .into_any_element()
            })
            .collect()
    }

    fn render_detail_pane(
        &self,
        theme: &Arc<Theme>,
        code: &Code,
        pull: &PullSummary,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let features = no_ligatures();

        let header = self.render_detail_header(theme, pull, cx);
        let body = match self.state.detail() {
            DetailState::Idle | DetailState::Loading { .. } => div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .px(px(s.pad))
                .py(px(s.pad_small))
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(labels::detail_loading()),
            DetailState::Failed { error, .. } => div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .px(px(s.pad))
                .py(px(s.pad_small))
                .flex()
                .items_start()
                .gap(px(s.pad_small))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(error.clone()),
                )
                .child(
                    button(theme, "pulls-detail-retry", labels::retry(), false).on_click(
                        cx.listener(|view, _, window, cx| {
                            view.focus(window, cx);
                            if let Some((number, generation)) =
                                view.prs.state.reload_selected_detail()
                            {
                                view.prs.load_detail(&view.repo, number, generation, cx);
                            }
                        }),
                    ),
                ),
            DetailState::Ready(detail) => match self.detail_tab {
                DetailTab::Files => self.render_files_tab(theme, code, detail, cx),
                DetailTab::Threads => self.render_threads_tab(theme, detail),
            },
        };

        let actions_bar = match self.state.detail() {
            DetailState::Ready(detail) => {
                Some(self.actions.render(theme, detail, self.repository.is_some(), cx))
            }
            DetailState::Idle | DetailState::Loading { .. } | DetailState::Failed { .. } => None,
        };

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .border_l_1()
            .border_color(hsla(c.line))
            .font_features(features)
            .child(header)
            .child(body)
            .children(actions_bar)
    }

    fn render_detail_header(
        &self,
        theme: &Arc<Theme>,
        pull: &PullSummary,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let author = pull
            .author
            .as_deref()
            .unwrap_or_else(|| labels::unknown_author());
        let check_badge = pull.checks.and_then(check_summary_label);
        let theme_files = theme.clone();
        let theme_threads = theme.clone();

        let tab_button = |id: &'static str, label: &'static str, tab: DetailTab| {
            let active = self.detail_tab == tab;
            let theme_click = if tab == DetailTab::Files {
                theme_files.clone()
            } else {
                theme_threads.clone()
            };
            div()
                .id(id)
                .flex()
                .items_center()
                .px(px(s.pad_small))
                .cursor_pointer()
                .text_color(hsla(if active { c.text } else { c.muted }))
                .bg(hsla(if active { c.raised } else { c.bar }))
                .hover(|el| el.bg(hsla(c.hover)))
                .child(label)
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.focus(window, cx);
                    view.prs.set_detail_tab(tab, &theme_click, &view.repo, cx);
                }))
        };

        let tabs = div()
            .flex()
            .flex_none()
            .h(px(s.button))
            .rounded(px(theme.radii.button))
            .overflow_hidden()
            .border_1()
            .border_color(hsla(c.line))
            .text_size(px(s.text_small))
            .child(tab_button(
                "pulls-tab-files",
                labels::tab_files(),
                DetailTab::Files,
            ))
            .child(
                tab_button(
                    "pulls-tab-threads",
                    labels::tab_threads(),
                    DetailTab::Threads,
                )
                .border_l_1()
                .border_color(hsla(c.line)),
            );

        div()
            .flex_none()
            .px(px(s.pad))
            .py(px(s.pad_small))
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .border_b_1()
            .border_color(hsla(c.line_soft))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(s.pad_small))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(s.pad_small))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(s.text_label))
                                    .text_color(hsla(c.text))
                                    .child(pull.title.clone()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.faint))
                                    .child(format!("#{}", pull.number)),
                            )
                            .child(pill(
                                theme,
                                state_label(pull.state),
                                state_color(theme, pull.state),
                                c.raised,
                            )),
                    )
                    .child(tabs),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(s.pad_small))
                    .text_size(px(s.text_small))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(c.muted))
                            .child(format!("{author} · {} → {}", pull.head_ref, pull.base_ref)),
                    )
                    .children(check_badge.map(|(label, outcome)| {
                        div()
                            .flex_none()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(check_outcome_color(theme, outcome)))
                            .child(label)
                    })),
            )
    }

    fn render_files_tab(
        &self,
        theme: &Arc<Theme>,
        code: &Code,
        detail: &PullDetailData,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .children((!detail.checks.is_empty()).then(|| self.render_checks_box(theme, detail)))
            .child(self.render_changed_files(theme, detail, cx))
            .child(self.render_diff_section(theme, code, cx))
    }

    fn render_checks_box(&self, theme: &Theme, detail: &PullDetailData) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .flex_none()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(hsla(c.line_soft))
            .child(
                div()
                    .flex_none()
                    .px(px(s.pad))
                    .py(px(s.tiny))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(format!(
                        "{} ({}/{})",
                        labels::checks_heading(),
                        detail.check_summary.passed,
                        detail.check_summary.total
                    )),
            )
            .child(
                div()
                    .id("pulls-detail-checks")
                    .track_scroll(&self.checks_scroll)
                    .overflow_y_scroll()
                    .max_h(px(CHECKS_MAX_HEIGHT))
                    .px(px(s.pad))
                    .pb(px(s.tiny))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .children(detail.checks.iter().map(|check| {
                        let color = check_outcome_color(theme, check.outcome);
                        let label = match &check.workflow {
                            Some(wf) => format!("{wf} / {}", check.name),
                            None => check.name.clone(),
                        };
                        div()
                            .flex()
                            .items_center()
                            .gap(px(s.icon_gap))
                            .text_size(px(s.text_small))
                            .child(tint_dot(theme, color, true))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(hsla(c.text))
                                    .child(label),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(hsla(c.faint))
                                    .child(check.detail.clone()),
                            )
                    })),
            )
    }

    fn render_changed_files(
        &self,
        theme: &Theme,
        detail: &PullDetailData,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let selected_file = self.state.selected_file();

        let header = div()
            .flex_none()
            .px(px(s.pad))
            .py(px(s.tiny))
            .text_size(px(s.text_small))
            .text_color(hsla(c.muted))
            .child(labels::files_count(detail.files.len()));

        let list = if detail.files.is_empty() {
            div()
                .flex_none()
                .px(px(s.pad))
                .pb(px(s.pad_small))
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(labels::no_files())
                .into_any_element()
        } else {
            div()
                .id("pulls-detail-files")
                .track_scroll(&self.files_scroll)
                .overflow_y_scroll()
                .max_h(px(FILES_LIST_MAX_HEIGHT))
                .px(px(s.pad_small))
                .pb(px(s.tiny))
                .flex()
                .flex_col()
                .children(detail.files.iter().enumerate().map(|(ix, file)| {
                    self.render_file_row(theme, ix, file, selected_file == Some(&file.path), cx)
                }))
                .into_any_element()
        };

        div()
            .flex_none()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(hsla(c.line_soft))
            .child(header)
            .child(list)
    }

    fn render_file_row(
        &self,
        theme: &Theme,
        ix: usize,
        file: &PullFile,
        selected: bool,
        cx: &mut Context<ProjectView>,
    ) -> AnyElement {
        let s = &theme.sizes;
        let c = &theme.colors;
        let path = file.path.clone();

        div()
            .id(("pulls-detail-file", ix))
            .w_full()
            .flex()
            .items_center()
            .h(px(s.project_row_height))
            .px(px(s.pad_small))
            .gap(px(s.icon_gap))
            .whitespace_nowrap()
            .rounded(px(theme.radii.row))
            .text_size(px(s.text_small))
            .when(selected, |el| el.bg(hsla(c.raised)))
            .cursor_pointer()
            .hover(|style| style.bg(hsla(c.hover)))
            .child(icon(Icon::File, s.icon, c.muted))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(hsla(c.text))
                    .child(file.path.clone()),
            )
            .when(file.additions > 0, |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_color(hsla(c.diff_added))
                        .child(format!("+{}", file.additions)),
                )
            })
            .when(file.deletions > 0, |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_color(hsla(c.diff_removed))
                        .child(format!("-{}", file.deletions)),
                )
            })
            .on_click(cx.listener(move |view, _, window, cx| {
                view.focus(window, cx);
                view.prs.select_file(path.clone(), &view.repo, cx);
            }))
            .into_any_element()
    }

    fn render_diff_section(
        &self,
        theme: &Arc<Theme>,
        code: &Code,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let notice = |text: SharedString, color: Color| {
            div()
                .flex_none()
                .px(px(s.pad))
                .py(px(s.pad_small))
                .text_size(px(s.text_small))
                .text_color(hsla(color))
                .child(text)
        };
        let container = div().flex_1().min_w_0().min_h_0().flex().flex_col();

        if self.state.selected_file().is_none() {
            return container.child(notice(labels::diff_empty().into(), c.faint));
        }

        match self.state.diff_state() {
            DiffState::Idle | DiffState::Loading { .. } => {
                return container.child(notice(labels::diff_loading().into(), c.faint));
            }
            DiffState::Failed { error, .. } => {
                return container.child(
                    div()
                        .flex_none()
                        .px(px(s.pad))
                        .py(px(s.pad_small))
                        .flex()
                        .items_start()
                        .gap(px(s.pad_small))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.warn))
                                .child(error.clone()),
                        )
                        .child(
                            button(theme, "pulls-diff-retry", labels::retry(), false).on_click(
                                cx.listener(|view, _, window, cx| {
                                    view.focus(window, cx);
                                    if let Some(number) = view.prs.state.selected_number() {
                                        let generation = view.prs.state.begin_diff_load(number);
                                        view.prs.load_diff(&view.repo, number, generation, cx);
                                    }
                                }),
                            ),
                        ),
                );
            }
            DiffState::Ready { .. } => {}
        }

        let Some(parsed) = self.active_parsed_diff() else {
            return container.child(notice(labels::diff_empty().into(), c.faint));
        };

        let truncated_banner = parsed.truncated().then(|| {
            let limit = project_file::human_bytes(self.state.max_diff_bytes() as u64);
            render_truncated_banner(theme, labels::diff_truncated(&limit))
        });

        if parsed.is_binary_only() {
            return container
                .children(truncated_banner)
                .child(notice(labels::binary_notice().into(), c.warn));
        }
        if parsed.is_empty() {
            return container
                .children(truncated_banner)
                .child(notice(labels::diff_empty().into(), c.faint));
        }

        let mut font = code.font.clone();
        font.features = no_ligatures();
        let font_size = theme.terminal.font_size;
        let theme = theme.clone();
        let line_count = parsed.len();
        let list = uniform_list(
            "project-pull-diff",
            line_count,
            cx.processor(move |view, range, _, _| view.prs.diff_rows(&theme, &view.code, range)),
        )
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .track_scroll(&self.diff_scroll)
        .flex_1()
        .min_h_0()
        .w_full()
        .font(font)
        .text_size(px(font_size));

        container.children(truncated_banner).child(list)
    }

    fn diff_rows(&self, theme: &Theme, code: &Code, range: Range<usize>) -> Vec<AnyElement> {
        let Some(parsed) = self.active_parsed_diff() else {
            return Vec::new();
        };
        render_diff_rows(theme, code, parsed, range, "pull-diff-line")
    }

    fn render_threads_tab(&self, theme: &Theme, detail: &PullDetailData) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let has_conversation =
            !detail.body.is_empty() || !detail.reviews.is_empty() || !detail.comments.is_empty();

        let conversation = has_conversation.then(|| {
            div()
                .id("pulls-detail-conversation")
                .track_scroll(&self.conversation_scroll)
                .overflow_y_scroll()
                .flex_none()
                .max_h(px(CONVERSATION_MAX_HEIGHT))
                .px(px(s.pad))
                .py(px(s.pad_small))
                .border_b_1()
                .border_color(hsla(c.line_soft))
                .flex()
                .flex_col()
                .gap(px(s.pad_small))
                .text_size(px(s.text_small))
                .when(!detail.body.is_empty(), |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(s.tiny))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(hsla(c.muted))
                                    .child(labels::description_heading()),
                            )
                            .child(div().text_color(hsla(c.text)).child(detail.body.clone())),
                    )
                })
                .when(!detail.reviews.is_empty(), |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(s.tiny))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(hsla(c.muted))
                                    .child(labels::reviews_heading()),
                            )
                            .children(detail.reviews.iter().map(|review| {
                                let author = review
                                    .author
                                    .as_deref()
                                    .unwrap_or_else(|| labels::unknown_author());
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_color(hsla(c.faint))
                                            .child(format!("{author} · {}", review.state)),
                                    )
                                    .when(!review.body.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .text_color(hsla(c.text))
                                                .child(review.body.clone()),
                                        )
                                    })
                            })),
                    )
                })
                .when(!detail.comments.is_empty(), |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(s.tiny))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(hsla(c.muted))
                                    .child(labels::comments_heading()),
                            )
                            .children(detail.comments.iter().map(|comment| {
                                let author = comment
                                    .author
                                    .as_deref()
                                    .unwrap_or_else(|| labels::unknown_author());
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_color(hsla(c.faint))
                                            .child(format!("{author} · {}", comment.created_at)),
                                    )
                                    .child(
                                        div().text_color(hsla(c.text)).child(comment.body.clone()),
                                    )
                            })),
                    )
                })
        });

        let threads_view = self
            .threads
            .as_ref()
            .filter(|(number, _)| self.state.selected_number() == Some(*number))
            .map(|(_, entity)| entity.clone());

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .children(conversation)
            .children(threads_view)
    }
}

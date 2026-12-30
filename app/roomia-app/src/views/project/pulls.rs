//! The Project tab's PRs sub-tab: split view with a paginated pull request list on the left
//! (state, source → base branches, author, and check summary) and the selected pull request's
//! detail on the right (checks, changed files, bounded file diff reusing [`commit_detail`], and
//! review threads from [`pull_threads`]). All GitHub reads run off the UI thread through
//! [`RemoteRequest`] and [`roomia_core::github::Github`]; stale replies are dropped.

use std::{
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
        project_issues::{
            BoundTarget, ProjectSub, ResolveOutcome, WriteTargetCheck, verify_write_target,
        },
        project_pulls::{
            CheckOutcome, CheckSummary, DEFAULT_PAGE_SIZE, DetailState, DiffState, ListStatus,
            ProjectPullsState, PullDetailData, PullFile, PullFilterState, PullState, PullSummary,
        },
        project_remote::RemoteRequest,
        project_repo::{ProjectRepoState, RepoStatus},
    },
    theme::{Color, Theme},
    views::widgets::{Icon, button, hsla, icon, no_ligatures, pill, tint_dot},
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
    pub fn remote_changed(expected: &str, actual: &str) -> String {
        t(
            "pulls.remote_changed",
            "The selected GitHub remote changed from {expected} to {actual}. Refresh before retrying.",
        )
        .replace("{expected}", expected)
        .replace("{actual}", actual)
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

/// Controller for the PRs sub-tab: repository binding, resolved GitHub target, pure PR state,
/// cached parsed diff, mounted [`PullThreads`] entity, scroll handles, and background tasks.
pub(super) struct ProjectPrs {
    root: Option<PathBuf>,
    shown: bool,
    remote_task: Option<Task<()>>,
    list_task: Option<Task<()>>,
    detail_task: Option<Task<()>>,
    diff_task: Option<Task<()>>,
    state: ProjectPullsState,
    detail_tab: DetailTab,
    parsed_diff: Option<(u64, String, ParsedDiff)>,
    threads: Option<(BoundTarget, u64, Entity<PullThreads>)>,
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
            shown: false,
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
        self.state.set_remote_error(Some(notice.to_owned()));
    }

    fn reset_view_for_repository_change(&mut self) {
        self.remote_task = None;
        self.list_task = None;
        self.detail_task = None;
        self.diff_task = None;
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

    /// Synchronizes the PRs sub-tab with the active workspace, repository binding, and visibility.
    /// Changing workspace or repository binding drops stale state and tasks.
    pub(super) fn sync(
        &mut self,
        root: Option<&Path>,
        repo: &ProjectRepoState,
        shown: bool,
        cx: &mut Context<ProjectView>,
    ) {
        let root_changed = self.root.as_deref() != root;
        if root_changed {
            self.root = root.map(Path::to_owned);
            self.state.reset();
            self.reset_view_for_repository_change();
        }
        let binding_changed = self.state.sync_repo(repo);
        if binding_changed {
            self.reset_view_for_repository_change();
        }
        let changed = root_changed || binding_changed;
        let on_screen = shown && self.state.has_binding();
        let opened = on_screen && (changed || !self.shown);
        self.shown = on_screen;
        if !shown {
            self.remote_task = None;
            self.list_task = None;
            self.detail_task = None;
            self.diff_task = None;
            self.state.cancel_in_flight();
            return;
        }
        if opened {
            self.refresh(repo, cx);
        }
    }

    fn refresh(&mut self, repo: &ProjectRepoState, cx: &mut Context<ProjectView>) {
        let Some(token) = self.state.begin_resolve(repo) else {
            return;
        };
        self.list_task = None;
        self.detail_task = None;
        self.diff_task = None;
        self.remote_task = Some(cx.spawn(async move |this, cx| {
            let resolved = cx
                .background_spawn({
                    let resolver = token.resolver().clone();
                    async move { resolver.resolve(git) }
                })
                .await;
            this.update(cx, |view, cx| {
                let outcome = view.prs.state.apply_resolve(
                    &view.repo,
                    &token,
                    resolved,
                    labels::no_github_remote(),
                );
                match outcome {
                    ResolveOutcome::Stale => return,
                    ResolveOutcome::Unavailable(_) => {
                        view.prs.reset_view_for_repository_change();
                    }
                    ResolveOutcome::Changed(target) => {
                        view.prs.reset_view_for_repository_change();
                        if view.sub == ProjectSub::Prs {
                            view.prs.refresh_list_for(&view.repo, target, cx);
                        }
                    }
                    ResolveOutcome::Same(target) => {
                        view.prs.remote_task = None;
                        if view.sub == ProjectSub::Prs {
                            view.prs.refresh_list_for(&view.repo, target.clone(), cx);
                            if let Some((number, generation)) =
                                view.prs.state.reload_selected_detail()
                            {
                                view.prs
                                    .load_detail_for(&view.repo, target, number, generation, cx);
                            }
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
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
        if let Some(target) = self.state.current_target(repo) {
            self.refresh_list_for(repo, target, cx);
        }
        cx.notify();
    }

    fn refresh_list(&mut self, repo: &ProjectRepoState, cx: &mut Context<ProjectView>) {
        let Some(target) = self.state.current_target(repo) else {
            return;
        };
        self.refresh_list_for(repo, target, cx);
    }

    fn refresh_list_for(
        &mut self,
        repo: &ProjectRepoState,
        target: BoundTarget,
        cx: &mut Context<ProjectView>,
    ) {
        let filter = self.state.filter().to_github();
        let generation = self.state.begin_list_load();
        let request = match RemoteRequest::new(repo, target.repository()) {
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
                if view
                    .prs
                    .state
                    .apply_bound_list(&view.repo, &target, generation, remote_result)
                {
                    view.prs.list_task = None;
                    if matches!(view.prs.state.list_status(), ListStatus::Ready) {
                        view.prs.new_form.refreshed();
                    }
                    if let Some((number, detail_gen)) = view.prs.state.ensure_detail_load() {
                        view.prs.load_detail_for(
                            &view.repo,
                            target.clone(),
                            number,
                            detail_gen,
                            cx,
                        );
                    }
                    if view.prs.detail_tab == DetailTab::Threads {
                        let theme = view.theme.clone();
                        view.prs.ensure_threads(&theme, &view.repo, cx);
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
        let Some(target) = self.state.current_target(repo) else {
            return;
        };
        self.load_detail_for(repo, target, number, generation, cx);
    }

    fn load_detail_for(
        &mut self,
        repo: &ProjectRepoState,
        target: BoundTarget,
        number: u64,
        generation: u64,
        cx: &mut Context<ProjectView>,
    ) {
        let request = match RemoteRequest::new(repo, target.repository()) {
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
                if view.prs.state.apply_bound_detail(
                    &view.repo,
                    &target,
                    generation,
                    number,
                    remote_result,
                ) {
                    view.prs.detail_task = None;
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
        let Some(target) = self.state.current_target(repo) else {
            return;
        };
        let request = match RemoteRequest::new(repo, target.repository()) {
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
                if view.prs.state.apply_bound_diff(
                    &view.repo,
                    &target,
                    generation,
                    number,
                    remote_result,
                ) {
                    view.prs.diff_task = None;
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

    fn ensure_threads(
        &mut self,
        theme: &Arc<Theme>,
        repo: &ProjectRepoState,
        cx: &mut Context<ProjectView>,
    ) {
        let Some(number) = self.state.selected_number() else {
            self.threads = None;
            return;
        };
        let Some(target) = self.state.current_target(repo) else {
            self.threads = None;
            return;
        };
        if self
            .threads
            .as_ref()
            .is_some_and(|(t, n, _)| *t == target && *n == number)
        {
            return;
        }
        let Ok(github) = Github::new(target.repository()) else {
            self.threads = None;
            return;
        };
        let theme = theme.clone();
        let entity = cx.new(|cx| PullThreads::new(theme, github, number, cx));
        self.threads = Some((target, number, entity));
    }

    fn select_pull(
        &mut self,
        number: u64,
        theme: &Arc<Theme>,
        repo: &ProjectRepoState,
        cx: &mut Context<ProjectView>,
    ) {
        self.actions.blur_comment();
        if let Some((number, generation)) = self.state.select_number(number) {
            self.diff_task = None;
            self.parsed_diff = None;
            self.load_detail(repo, number, generation, cx);
        }
        if self.detail_tab == DetailTab::Threads {
            self.ensure_threads(theme, repo, cx);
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
            DetailTab::Threads => self.ensure_threads(theme, repo, cx),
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

    fn unavailable_write_error(repo: &ProjectRepoState) -> String {
        match RemoteRequest::new(repo, "") {
            Err(error) if repo.binding().is_none() => error.to_owned(),
            _ => labels::no_github_remote().to_owned(),
        }
    }

    fn handle_write_target_mismatch(
        &mut self,
        check: WriteTargetCheck,
        on_transient_error: impl FnOnce(&mut Self, String),
        cx: &mut Context<ProjectView>,
    ) {
        match check {
            WriteTargetCheck::Changed { expected, actual } => {
                self.state
                    .invalidate_for_remote_change(labels::remote_changed(&expected, &actual));
                self.reset_view_for_repository_change();
            }
            WriteTargetCheck::NoGithubRemote => {
                self.state
                    .invalidate_for_remote_change(labels::no_github_remote().to_owned());
                self.reset_view_for_repository_change();
            }
            WriteTargetCheck::ResolveFailed(error) => on_transient_error(self, error),
            WriteTargetCheck::Matches => {}
        }
        cx.notify();
    }

    pub(super) fn submit_new_pull(
        &mut self,
        repo: &ProjectRepoState,
        cx: &mut Context<ProjectView>,
    ) {
        let Some(target) = self.state.current_target(repo) else {
            self.new_form.set_error(Self::unavailable_write_error(repo));
            cx.notify();
            return;
        };
        let request = match RemoteRequest::new(repo, target.repository()) {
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
            let outcome = cx
                .background_spawn({
                    let target = target.clone();
                    async move {
                        match verify_write_target(&target, git) {
                            WriteTargetCheck::Matches => Ok(request.run(|gh| {
                                gh.create_pull(
                                    &params.base,
                                    &params.head,
                                    &params.title,
                                    &params.body,
                                )
                                .map(|created| created.number)
                            })),
                            other => Err(other),
                        }
                    }
                })
                .await;
            this.update(cx, |view, cx| {
                if !view.prs.state.is_current_target(&view.repo, &target) {
                    return;
                }
                match outcome {
                    Ok(remote) => {
                        let Some(result) =
                            view.prs.state.accept_result(&view.repo, &target, remote)
                        else {
                            return;
                        };
                        if let Some(number) = view.prs.new_form.finish_create(result) {
                            if view.prs.state.filter() == PullFilterState::Closed {
                                view.prs.state.set_filter(PullFilterState::Open);
                            }
                            if let Some((num, detail_gen)) = view.prs.state.select_number(number) {
                                view.prs.load_detail_for(
                                    &view.repo,
                                    target.clone(),
                                    num,
                                    detail_gen,
                                    cx,
                                );
                            }
                        }
                        view.prs.refresh_list(&view.repo, cx);
                        cx.notify();
                    }
                    Err(check) => view.prs.handle_write_target_mismatch(
                        check,
                        |prs, error| {
                            prs.new_form.finish_create(Err(error));
                        },
                        cx,
                    ),
                }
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
        let Some(target) = self.state.current_target(repo) else {
            self.actions
                .set_comment_error(number, Self::unavailable_write_error(repo));
            cx.notify();
            return;
        };
        let request = match RemoteRequest::new(repo, target.repository()) {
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
            let outcome = cx
                .background_spawn({
                    let target = target.clone();
                    async move {
                        match verify_write_target(&target, git) {
                            WriteTargetCheck::Matches => {
                                Ok(request.run(|gh| gh.comment_pull(number, &body)))
                            }
                            other => Err(other),
                        }
                    }
                })
                .await;
            this.update(cx, |view, cx| {
                if !view.prs.state.is_current_target(&view.repo, &target) {
                    return;
                }
                match outcome {
                    Ok(remote) => {
                        let Some(result) =
                            view.prs.state.accept_result(&view.repo, &target, remote)
                        else {
                            return;
                        };
                        view.prs.actions.finish_comment(number, result);
                        if view.prs.state.selected_number() == Some(number)
                            && let Some((num, detail_gen)) = view.prs.state.reload_selected_detail()
                        {
                            view.prs
                                .load_detail_for(&view.repo, target, num, detail_gen, cx);
                        }
                        cx.notify();
                    }
                    Err(check) => view.prs.handle_write_target_mismatch(
                        check,
                        |prs, error| {
                            prs.actions.finish_comment(number, Err(error));
                        },
                        cx,
                    ),
                }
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
        let Some(target) = self.state.current_target(repo) else {
            if let Some((kind, _)) = self.actions.begin_confirmed_action(number) {
                self.actions
                    .finish_action(number, kind, Err(Self::unavailable_write_error(repo)));
            }
            cx.notify();
            return;
        };
        let Some((kind, expected_sha)) = self.actions.begin_confirmed_action(number) else {
            return;
        };
        let request = match RemoteRequest::new(repo, target.repository()) {
            Ok(request) => request,
            Err(error) => {
                self.actions
                    .finish_action(number, kind, Err(error.to_owned()));
                cx.notify();
                return;
            }
        };
        let task = cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn({
                    let target = target.clone();
                    async move {
                        match verify_write_target(&target, git) {
                            WriteTargetCheck::Matches => Ok(request.run(|gh| {
                                let fresh = gh.view_pull(number)?;
                                let options = match kind {
                                    PullActionKind::Close => None,
                                    PullActionKind::Merge | PullActionKind::Squash => {
                                        Some(gh.merge_options()?)
                                    }
                                };
                                if let Err(reason) = revalidate_pull_action(
                                    &fresh,
                                    &expected_sha,
                                    kind,
                                    options.as_ref(),
                                ) {
                                    anyhow::bail!("{reason}");
                                }
                                match kind {
                                    PullActionKind::Close => gh.close_pull(number),
                                    PullActionKind::Merge => {
                                        gh.merge_pull(
                                            number,
                                            &expected_sha,
                                            github::MergeMethod::Merge,
                                        )?;
                                        Ok(())
                                    }
                                    PullActionKind::Squash => {
                                        gh.merge_pull(
                                            number,
                                            &expected_sha,
                                            github::MergeMethod::Squash,
                                        )?;
                                        Ok(())
                                    }
                                }
                            })),
                            other => Err(other),
                        }
                    }
                })
                .await;
            this.update(cx, |view, cx| {
                if !view.prs.state.is_current_target(&view.repo, &target) {
                    return;
                }
                match outcome {
                    Ok(remote) => {
                        let Some(result) =
                            view.prs.state.accept_result(&view.repo, &target, remote)
                        else {
                            return;
                        };
                        view.prs.actions.finish_action(number, kind, result);
                        view.prs.refresh(&view.repo, cx);
                        cx.notify();
                    }
                    Err(check) => view.prs.handle_write_target_mismatch(
                        check,
                        |prs, error| {
                            prs.actions.finish_action(number, kind, Err(error));
                        },
                        cx,
                    ),
                }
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
            self.ensure_threads(theme, repo, cx);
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

        if self.remote_task.is_some() && self.state.repository().is_none() {
            return pane.child(message(labels::loading().into()));
        }
        if let Some(error) = self.state.remote_error() {
            return pane.child(warning(error.to_owned()));
        }

        let modal = self
            .new_form
            .render(theme, self.state.repository().is_some(), cx);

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
                                    view.prs.refresh(&view.repo, cx);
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
        .w_full();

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
            .w(relative(0.32))
            .min_w(px(340.))
            .max_w(px(520.))
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .children(inline_error)
            .child(list)
            .children(load_more_bar);

        let detail_pane = match self.state.selected_pull() {
            Some(pull) => self.render_detail_pane(theme, &view.code, &view.repo, pull, cx),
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
                            .children(self.state.repository().map(str::to_owned)),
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
                            .when(self.state.repository().is_none(), |el| {
                                el.cursor_default().opacity(theme.opacity.stopped)
                            })
                            .when(self.state.repository().is_some(), |el| {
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
                let number = pr.number;
                let state_fg = state_color(theme, pr.state);
                let theme_click = theme.clone();

                crate::views::project::list_row(
                    div().id(("project-pr-row", ix)),
                    theme,
                    is_selected,
                )
                .items_start()
                .gap(px(s.pad))
                .font_features(features.clone())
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
                        .gap(px(s.icon_gap))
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
                                        .text_color(hsla(c.ink))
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
                                .text_color(hsla(c.muted))
                                .child(meta),
                        ),
                )
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.focus(window, cx);
                    view.prs.select_pull(number, &theme_click, &view.repo, cx);
                }))
                .into_any_element()
            })
            .collect()
    }

    fn render_detail_pane(
        &self,
        theme: &Arc<Theme>,
        code: &Code,
        repo: &ProjectRepoState,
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
                DetailTab::Threads => self.render_threads_tab(theme, repo, detail),
            },
        };

        let actions_bar = match self.state.detail() {
            DetailState::Ready(detail) => {
                Some(
                    self.actions
                        .render(theme, detail, self.state.repository().is_some(), cx),
                )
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
            .px(px(s.page_pad))
            .pt(px(s.page_pad))
            .flex()
            .flex_col()
            .gap(px(s.gap))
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
                                    .text_size(px(s.h1))
                                    .text_color(hsla(c.ink))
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
            .gap(px(theme.sizes.gap))
            .pt(px(theme.sizes.gap))
            .px(px(theme.sizes.page_pad))
            .children((!detail.checks.is_empty()).then(|| self.render_checks_box(theme, detail)))
            .child(self.render_changed_files(theme, detail, cx))
            .child(self.render_diff_section(theme, code, cx))
    }

    fn render_checks_box(&self, theme: &Theme, detail: &PullDetailData) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        super::detail_box(theme)
            .flex_none()
            .child(
                div()
                    .flex_none()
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
                    .flex()
                    .flex_col()
                    .gap(px(s.pad_small))
                    .children(detail.checks.iter().map(|check| {
                        let color = check_outcome_color(theme, check.outcome);
                        let label = match &check.workflow {
                            Some(wf) => format!("{wf} / {}", check.name),
                            None => check.name.clone(),
                        };
                        div()
                            .flex()
                            .items_center()
                            .gap(px(9.))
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
            .text_size(px(s.text_small))
            .text_color(hsla(c.muted))
            .child(labels::files_count(detail.files.len()));

        let list = if detail.files.is_empty() {
            div()
                .flex_none()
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
                .flex()
                .flex_col()
                .gap(px(s.pad_small))
                .children(detail.files.iter().enumerate().map(|(ix, file)| {
                    self.render_file_row(theme, ix, file, selected_file == Some(&file.path), cx)
                }))
                .into_any_element()
        };

        super::detail_box(theme)
            .flex_none()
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

        crate::views::widgets::pressable(div().id(("pulls-detail-file", ix)), theme, 0.)
            .w_full()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(9.))
            .whitespace_nowrap()
            .text_size(px(s.text))
            .when(selected, |el| super::selected_row(el, theme))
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

    fn render_threads_tab(
        &self,
        theme: &Theme,
        repo: &ProjectRepoState,
        detail: &PullDetailData,
    ) -> Div {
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
                .px(px(s.page_pad))
                .py(px(s.pad_small))
                .border_b_1()
                .border_color(hsla(c.line_soft))
                .flex()
                .flex_col()
                .gap(px(s.gap))
                .text_size(px(s.text))
                .when(!detail.body.is_empty(), |el| {
                    el.child(
                        super::detail_box(theme)
                            .flex_none()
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
                            .gap(px(s.gap))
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
                                super::detail_box(theme)
                                    .flex_none()
                                    .child(
                                        div()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(hsla(c.text))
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
                            .gap(px(s.gap))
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
                                super::detail_box(theme)
                                    .flex_none()
                                    .child(
                                        div()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(hsla(c.text))
                                            .child(format!("{author} · {}", comment.created_at)),
                                    )
                                    .child(
                                        div().text_color(hsla(c.text)).child(comment.body.clone()),
                                    )
                            })),
                    )
                })
        });

        let threads_view = self.state.current_target(repo).and_then(|target| {
            self.threads
                .as_ref()
                .filter(|(t, number, _)| {
                    *t == target && self.state.selected_number() == Some(*number)
                })
                .map(|(_, _, entity)| entity.clone())
        });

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

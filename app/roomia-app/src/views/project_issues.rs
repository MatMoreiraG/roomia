//! The Project tab's Issues sub-tab: the filter row, the list, the new-issue form, and the
//! selected issue with comment and close actions. GitHub reads and explicit user-triggered writes
//! go through [`crate::state::project_remote`] and [`roomia_core::github`] on background threads;
//! git runs on background threads for work-state detection.

use std::{
    collections::HashSet,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use gpui::{
    AnyElement, Context, Div, ElementId, FocusHandle, Font, FontWeight, IntoElement, KeyDownEvent,
    Keystroke, MouseButton, ParentElement, ScrollHandle, ScrollStrategy, SharedString, Styled,
    Task, UniformListScrollHandle, deferred, div, prelude::*, px, relative, uniform_list,
};
use roomia_core::github;

use super::{
    project::{
        ProjectSource, ProjectView, git,
        issue_form::{IssueActions, NewIssueForm, words as form_words},
        search_icon,
    },
    widgets::{button, disabled, hsla, menu_card, quiet_button, tip},
};
use crate::{
    state::{
        dropdown::Dropdown,
        line_input::{self, LineInput, Outcome},
        project_issues::{
            self, BoundTarget, Cited, Filters, IssueState, LIMIT, ProjectIssuesState,
            ResolveOutcome, Work, WriteTargetCheck, day, verify_write_target,
        },
        project_remote::RemoteRequest,
        project_repo::ProjectRepoState,
    },
    theme::Theme,
};

mod words {
    use roomia_i18n::t;

    pub fn choice_all() -> &'static str {
        t("project_issues.choice_all", "all")
    }
    pub fn select_room() -> &'static str {
        t(
            "project_issues.select_room",
            "Select a room to see its issues.",
        )
    }
    pub fn reading_room() -> &'static str {
        t("project_issues.reading_room", "Reading the room…")
    }
    pub fn unavailable() -> &'static str {
        t(
            "project_issues.unavailable",
            "Could not read the room's workspace.",
        )
    }
    pub fn git_failed(error: &str) -> String {
        t(
            "project_issues.git_failed",
            "Work state unknown, git failed: {error}",
        )
        .replace("{error}", error)
    }
    pub fn showing_newest(limit: usize) -> String {
        t(
            "project_issues.showing_newest",
            "Showing the newest {limit} issues.",
        )
        .replace("{limit}", &limit.to_string())
    }
    pub fn loading() -> &'static str {
        t("project_issues.loading", "Loading issues…")
    }
    pub fn empty() -> &'static str {
        t("project_issues.empty", "This repository has no issues.")
    }
    pub fn no_matches() -> &'static str {
        t("project_issues.no_matches", "No issue matches the filters.")
    }
    pub fn filter_placeholder() -> &'static str {
        t("project_issues.filter_placeholder", "Filter by title")
    }
    pub fn row_open() -> &'static str {
        t("project_issues.row_open", "Open")
    }
    pub fn row_closed() -> &'static str {
        t("project_issues.row_closed", "Closed")
    }
    pub fn count_of(shown: usize, total: usize) -> String {
        t("project_issues.count_of", "{shown} of {total}")
            .replace("{shown}", &shown.to_string())
            .replace("{total}", &total.to_string())
    }
    pub fn refreshing() -> &'static str {
        t("project_issues.refreshing", "Refreshing…")
    }
    pub fn refresh() -> &'static str {
        t("project_issues.refresh", "Refresh")
    }
    pub fn filter_state() -> &'static str {
        t("project_issues.filter_state", "State")
    }
    pub fn filter_category() -> &'static str {
        t("project_issues.filter_category", "Category")
    }
    pub fn filter_work() -> &'static str {
        t("project_issues.filter_work", "Work")
    }
    pub fn opened_date(date: &str) -> String {
        t("project_issues.opened_date", "opened {date}").replace("{date}", date)
    }
    pub fn closed_date(date: &str) -> String {
        t("project_issues.closed_date", "closed {date}").replace("{date}", date)
    }
    pub fn reading_detail() -> &'static str {
        t("project_issues.reading_detail", "Reading issue…")
    }
    pub fn no_description() -> &'static str {
        t("project_issues.no_description", "No description.")
    }
    pub fn open_in_browser() -> &'static str {
        t("project_issues.open_in_browser", "Open in browser")
    }
    pub fn close() -> &'static str {
        t("project_issues.close", "Close")
    }
    pub fn remote_changed(expected: &str, actual: &str) -> String {
        t(
            "project_issues.remote_changed",
            "The selected GitHub remote changed from {expected} to {actual}. Refresh before retrying.",
        )
        .replace("{expected}", expected)
        .replace("{actual}", actual)
    }
}

/// Where "landed on main" looks, first that exists.
const MAIN_REFS: [&str; 4] = [
    "refs/heads/main",
    "refs/remotes/origin/main",
    "refs/heads/master",
    "refs/remotes/origin/master",
];

/// What a row leaves to its tooltip: the work state and the labels.
fn row_detail(work: Work, labels: &[String]) -> String {
    if labels.is_empty() {
        work.label().to_owned()
    } else {
        format!("{} · {}", work.label(), labels.join(", "))
    }
}

/// The issues cited by the current branch, with two log reads however many issues there are.
fn read_cited(root: &Path) -> Result<Cited, String> {
    let log = git(
        root,
        &[
            "log",
            "-z",
            "--no-show-signature",
            "--format=%H%x09%B",
            "HEAD",
            "--",
        ],
    )?;
    let main = MAIN_REFS
        .into_iter()
        .find(|name| git(root, &["rev-parse", "--verify", "--quiet", name]).is_ok());
    let on_main = match main {
        Some(name) => git(root, &["rev-list", name, "--"])?,
        None => Vec::new(),
    };
    let on_main = String::from_utf8_lossy(&on_main);
    let on_main: HashSet<&str> = on_main.lines().collect();
    Ok(Cited::read(&String::from_utf8_lossy(&log), &on_main))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Menu {
    State,
    Category,
    Work,
}

/// One choice in a filter's list.
#[derive(Clone)]
enum Choice {
    State(Option<IssueState>),
    Category(Option<String>),
    Work(Option<Work>),
}

impl Choice {
    fn label(&self) -> String {
        match self {
            Self::State(state) => state
                .map_or_else(words::choice_all, IssueState::label)
                .to_owned(),
            Self::Category(label) => label
                .clone()
                .unwrap_or_else(|| words::choice_all().to_owned()),
            Self::Work(work) => work.map_or_else(words::choice_all, Work::choice).to_owned(),
        }
    }

    fn chosen(&self, filters: &Filters) -> bool {
        match self {
            Self::State(state) => filters.state == *state,
            Self::Category(label) => filters.category == *label,
            Self::Work(work) => filters.work == *work,
        }
    }
}

pub(super) struct ProjectIssues {
    root: Option<PathBuf>,
    state: ProjectIssuesState,
    /// True while the sub-tab is on screen and waiting for `ProjectRepoState` to finish loading.
    waiting_for_repo: bool,
    /// The sub-tab is on screen, so the next sync is not an opening.
    shown: bool,
    read_at: Option<Instant>,
    /// A remote resolution is running.
    remote_task: Option<Task<()>>,
    /// A list refresh is running.
    list_task: Option<Task<()>>,
    input: LineInput,
    input_focus: FocusHandle,
    dropdown: Dropdown<Menu>,
    menu_focus: FocusHandle,
    scroll: UniformListScrollHandle,
    detail_task: Option<Task<()>>,
    detail_scroll: ScrollHandle,
    pub(super) form: NewIssueForm,
    pub(super) actions: IssueActions,
}

impl ProjectIssues {
    #[cfg(feature = "snapshots")]
    pub(super) fn set_offline_notice(&mut self, notice: &str) {
        self.remote_task = None;
        self.list_task = None;
        self.detail_task = None;
        self.waiting_for_repo = false;
        self.state.set_error(Some(notice.to_owned()));
    }

    pub(super) fn new(cx: &mut Context<ProjectView>) -> Self {
        Self::empty(
            None,
            cx.focus_handle(),
            cx.focus_handle(),
            NewIssueForm::new(cx),
            IssueActions::new(cx),
        )
    }

    fn empty(
        root: Option<PathBuf>,
        input_focus: FocusHandle,
        menu_focus: FocusHandle,
        form: NewIssueForm,
        actions: IssueActions,
    ) -> Self {
        Self {
            root,
            state: ProjectIssuesState::new(),
            waiting_for_repo: false,
            shown: false,
            read_at: None,
            remote_task: None,
            list_task: None,
            input: LineInput::default(),
            input_focus,
            dropdown: Dropdown::default(),
            menu_focus,
            scroll: UniformListScrollHandle::new(),
            detail_task: None,
            detail_scroll: ScrollHandle::new(),
            form,
            actions,
        }
    }

    fn is_loading(&self) -> bool {
        self.remote_task.is_some() || self.list_task.is_some()
    }

    fn reset_for_repository_change(&mut self) {
        self.read_at = None;
        self.remote_task = None;
        self.list_task = None;
        self.detail_task = None;
        self.form.reset();
        self.actions.reset();
        self.dropdown.close();
        self.detail_scroll = ScrollHandle::new();
    }

    /// `root` is the room's workspace once known, `repo` the tracked repository state, `shown`
    /// whether the sub-tab is on screen. Opening it checks the active remote and reads again when
    /// the data is old or the remote changed; another workspace starts over.
    pub(super) fn sync(
        &mut self,
        root: Option<&Path>,
        repo: &ProjectRepoState,
        shown: bool,
        cx: &mut Context<ProjectView>,
    ) {
        let root_changed = self.root.as_deref() != root;
        if root_changed {
            self.form.reset();
            self.actions.reset();
            *self = Self::empty(
                root.map(Path::to_owned),
                self.input_focus.clone(),
                self.menu_focus.clone(),
                NewIssueForm::new(cx),
                IssueActions::new(cx),
            );
        }
        let binding_changed = self.state.sync_repo(repo);
        if binding_changed {
            self.reset_for_repository_change();
        }
        let on_screen = shown && root.is_some();
        let opened = on_screen && (root_changed || !self.shown);
        self.shown = on_screen;
        self.waiting_for_repo = on_screen && repo.is_loading();
        if !on_screen {
            self.dropdown.close();
            self.remote_task = None;
            self.list_task = None;
            self.detail_task = None;
            self.state.cancel_in_flight();
            return;
        }
        if repo.is_loading() {
            return;
        }
        let needs_error =
            repo.binding().is_none() && self.state.data().is_none() && self.state.error().is_none();
        let stale = project_issues::stale(self.read_at.map(|at| at.elapsed()));
        if ((opened || binding_changed) && stale) || needs_error {
            self.refresh(repo, cx);
        } else if opened {
            self.refresh_with(repo, false, cx);
        }
    }

    fn refresh(&mut self, repo: &ProjectRepoState, cx: &mut Context<ProjectView>) {
        self.refresh_with(repo, true, cx);
    }

    fn refresh_with(
        &mut self,
        repo: &ProjectRepoState,
        fetch_if_same: bool,
        cx: &mut Context<ProjectView>,
    ) {
        if !fetch_if_same && self.is_loading() {
            return;
        }
        let Some(token) = self.state.begin_resolve(repo) else {
            if let Err(error) = RemoteRequest::new(repo, "") {
                self.state.set_error(Some(error.to_owned()));
                cx.notify();
            }
            return;
        };
        if fetch_if_same {
            self.list_task = None;
        }
        self.remote_task = Some(cx.spawn(async move |this, cx| {
            let resolved = cx
                .background_spawn({
                    let resolver = token.resolver().clone();
                    async move { resolver.resolve(git) }
                })
                .await;
            this.update(cx, |view, cx| {
                let outcome = view
                    .issues
                    .state
                    .apply_resolve(&view.repo, &token, resolved);
                match outcome {
                    ResolveOutcome::Stale => return,
                    ResolveOutcome::Unavailable(_) => {
                        view.issues.reset_for_repository_change();
                    }
                    ResolveOutcome::Changed(target) => {
                        view.issues.reset_for_repository_change();
                        view.issues.load_list(&view.repo, target, cx);
                    }
                    ResolveOutcome::Same(target) => {
                        view.issues.remote_task = None;
                        if fetch_if_same {
                            view.issues.load_list(&view.repo, target, cx);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn load_list(
        &mut self,
        repo: &ProjectRepoState,
        target: BoundTarget,
        cx: &mut Context<ProjectView>,
    ) {
        let Some(generation) = self.state.begin_list_load(repo, &target) else {
            return;
        };
        let request = match RemoteRequest::new(repo, target.repository()) {
            Ok(request) => request,
            Err(error) => {
                self.state.set_error(Some(error.to_owned()));
                cx.notify();
                return;
            }
        };
        let root = target.root().to_path_buf();
        self.list_task = Some(cx.spawn(async move |this, cx| {
            let (remote, cited) = cx
                .background_spawn(async move {
                    let remote = request.run(|gh| gh.list_issues(github::State::All));
                    let cited = read_cited(&root);
                    (remote, cited)
                })
                .await;
            this.update(cx, |view, cx| {
                let Some(succeeded) = view
                    .issues
                    .state
                    .apply_list(&view.repo, &target, generation, remote, cited)
                else {
                    return;
                };
                view.issues.list_task = None;
                if succeeded {
                    view.issues.read_at = Some(Instant::now());
                    view.issues.form.refreshed();
                    view.issues.actions.refreshed_all();
                    if view.issues.state.selected().is_some() {
                        view.issues.load_detail(&view.repo, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn filtered(&mut self) {
        self.state.apply_filters();
        self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
    }

    fn select(&mut self, number: u64, repo: &ProjectRepoState, cx: &mut Context<ProjectView>) {
        if !self.state.select_issue(number) {
            return;
        }
        self.detail_scroll = ScrollHandle::new();
        self.actions.blur_comment();
        self.load_detail(repo, cx);
        cx.notify();
    }

    fn close_detail(&mut self) {
        self.state.close_detail();
        self.detail_task = None;
        self.actions.blur_comment();
    }

    fn load_detail(&mut self, repo: &ProjectRepoState, cx: &mut Context<ProjectView>) {
        let Some((target, number, generation)) = self.state.begin_detail_load(repo) else {
            if self.state.selected().is_some() {
                let error = match RemoteRequest::new(repo, "") {
                    Err(error) if repo.binding().is_none() => error.to_owned(),
                    _ => project_issues::NOT_ON_GITHUB.to_owned(),
                };
                self.state.set_detail_error(error);
            }
            self.detail_task = None;
            return;
        };
        let request = match RemoteRequest::new(repo, target.repository()) {
            Ok(request) => request,
            Err(error) => {
                self.state.set_detail_error(error.to_owned());
                self.detail_task = None;
                return;
            }
        };
        // Replacing the task drops the read of the row selected before.
        self.detail_task = Some(cx.spawn(async move |this, cx| {
            let remote = cx
                .background_spawn(async move { request.run(|gh| gh.view_issue(number)) })
                .await;
            this.update(cx, |view, cx| {
                let Some(succeeded) = view
                    .issues
                    .state
                    .apply_detail(&view.repo, &target, generation, number, remote)
                else {
                    return;
                };
                view.issues.detail_task = None;
                if succeeded {
                    view.issues.actions.refreshed(number);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn unavailable_write_error(repo: &ProjectRepoState) -> String {
        match RemoteRequest::new(repo, "") {
            Err(error) if repo.binding().is_none() => error.to_owned(),
            _ => project_issues::NOT_ON_GITHUB.to_owned(),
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
                    .invalidate_for_remote_change(words::remote_changed(&expected, &actual));
                self.reset_for_repository_change();
            }
            WriteTargetCheck::NoGithubRemote => {
                self.state
                    .invalidate_for_remote_change(project_issues::NOT_ON_GITHUB.to_owned());
                self.reset_for_repository_change();
            }
            WriteTargetCheck::ResolveFailed(error) => on_transient_error(self, error),
            WriteTargetCheck::Matches => {}
        }
        cx.notify();
    }

    pub(super) fn submit_new_issue(
        &mut self,
        repo: &ProjectRepoState,
        cx: &mut Context<ProjectView>,
    ) {
        let Some(target) = self.state.current_target(repo) else {
            self.form.set_error(Self::unavailable_write_error(repo));
            cx.notify();
            return;
        };
        let request = match RemoteRequest::new(repo, target.repository()) {
            Ok(request) => request,
            Err(error) => {
                self.form.set_error(error.to_owned());
                cx.notify();
                return;
            }
        };
        let Some((title, body)) = self.form.begin_create() else {
            return;
        };
        let task = cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn({
                    let target = target.clone();
                    async move {
                        match verify_write_target(&target, git) {
                            WriteTargetCheck::Matches => Ok(request.run(|gh| {
                                gh.create_issue(&title, &body).map(|created| created.number)
                            })),
                            other => Err(other),
                        }
                    }
                })
                .await;
            this.update(cx, |view, cx| {
                if !view.issues.state.is_current_target(&view.repo, &target) {
                    return;
                }
                match outcome {
                    Ok(remote) => {
                        let Some(result) =
                            view.issues.state.accept_result(&view.repo, &target, remote)
                        else {
                            return;
                        };
                        if let Some(number) = view.issues.form.finish_create(result) {
                            view.issues.state.preselect_created(number);
                            view.issues.detail_task = None;
                            view.issues.detail_scroll = ScrollHandle::new();
                        }
                        view.issues.remote_task = None;
                        view.issues.list_task = None;
                        view.issues.refresh(&view.repo, cx);
                        cx.notify();
                    }
                    Err(check) => view.issues.handle_write_target_mismatch(
                        check,
                        |issues, error| {
                            issues.form.finish_create(Err(error));
                        },
                        cx,
                    ),
                }
            })
            .ok();
        });
        self.form.set_task(task);
        cx.notify();
    }

    pub(super) fn confirm_comment(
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
                                Ok(request.run(|gh| gh.comment_issue(number, &body)))
                            }
                            other => Err(other),
                        }
                    }
                })
                .await;
            this.update(cx, |view, cx| {
                if !view.issues.state.is_current_target(&view.repo, &target) {
                    return;
                }
                match outcome {
                    Ok(remote) => {
                        let Some(result) =
                            view.issues.state.accept_result(&view.repo, &target, remote)
                        else {
                            return;
                        };
                        view.issues.actions.finish_comment(number, result);
                        if view.issues.state.selected() == Some(number) {
                            view.issues.load_detail(&view.repo, cx);
                        }
                        cx.notify();
                    }
                    Err(check) => view.issues.handle_write_target_mismatch(
                        check,
                        |issues, error| {
                            issues.actions.finish_comment(number, Err(error));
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

    pub(super) fn confirm_close(
        &mut self,
        number: u64,
        repo: &ProjectRepoState,
        cx: &mut Context<ProjectView>,
    ) {
        let Some(target) = self.state.current_target(repo) else {
            self.actions
                .set_close_error(number, Self::unavailable_write_error(repo));
            cx.notify();
            return;
        };
        let request = match RemoteRequest::new(repo, target.repository()) {
            Ok(request) => request,
            Err(error) => {
                self.actions.set_close_error(number, error.to_owned());
                cx.notify();
                return;
            }
        };
        if !self.actions.begin_close(number) {
            return;
        }
        let task = cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn({
                    let target = target.clone();
                    async move {
                        match verify_write_target(&target, git) {
                            WriteTargetCheck::Matches => {
                                Ok(request.run(|gh| gh.close_issue(number)))
                            }
                            other => Err(other),
                        }
                    }
                })
                .await;
            this.update(cx, |view, cx| {
                if !view.issues.state.is_current_target(&view.repo, &target) {
                    return;
                }
                match outcome {
                    Ok(remote) => {
                        let Some(result) =
                            view.issues.state.accept_result(&view.repo, &target, remote)
                        else {
                            return;
                        };
                        view.issues.actions.finish_close(number, result);
                        view.issues.remote_task = None;
                        view.issues.list_task = None;
                        view.issues.refresh(&view.repo, cx);
                        cx.notify();
                    }
                    Err(check) => view.issues.handle_write_target_mismatch(
                        check,
                        |issues, error| {
                            issues.actions.finish_close(number, Err(error));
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

    /// Escape closes the open list, new-issue modal, confirmation, or open issue.
    pub(super) fn key(&mut self, stroke: &Keystroke) -> bool {
        if stroke.key != "escape" || stroke.modifiers.modified() {
            return false;
        }
        if self.dropdown.close() {
            return true;
        }
        if self.form.is_open() {
            return self.form.close();
        }
        if let Some(number) = self.state.selected()
            && self.actions.cancel_confirm(number)
        {
            return true;
        }
        let open = self.state.selected().is_some();
        self.close_detail();
        open
    }

    /// A key in the title box. Returns whether to leave it: Enter keeps the text, Escape
    /// clears it.
    fn type_title(&mut self, stroke: &Keystroke, cx: &mut Context<ProjectView>) -> bool {
        let mods = stroke.modifiers;
        let typed = line_input::typed(stroke.key_char.as_deref(), mods.control, mods.platform);
        let leave = match self.input.key(&stroke.key, typed) {
            Outcome::Edited => false,
            Outcome::Submit => true,
            Outcome::Cancel => {
                self.input = LineInput::default();
                true
            }
        };
        let text = self.input.text();
        if self.state.filters().text != text {
            self.state.filters_mut().text = text;
            self.filtered();
        }
        cx.notify();
        leave
    }

    // ---- drawing ----

    pub(super) fn render(
        &self,
        theme: &Arc<Theme>,
        mono: &Font,
        source: &ProjectSource,
        cx: &mut Context<ProjectView>,
    ) -> Div {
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
        let pane = div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col();
        match source {
            ProjectSource::NoRoom => {
                return pane.child(message(words::select_room().into()));
            }
            ProjectSource::Loading => return pane.child(message(words::reading_room().into())),
            ProjectSource::Unavailable => {
                return pane.child(message(words::unavailable().into()));
            }
            ProjectSource::Workspace(_) => {}
        }
        let warning = |text: String| message(text.into()).text_color(hsla(c.warn));
        let data = self.state.data();
        // The toolbar belongs to the list's column, so the open issue runs the full height.
        // The column does not clip: the filters' lists open out of the toolbar.
        let column = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(self.filter_row(theme, cx))
            .children(self.state.error().map(|error| warning(error.to_owned())))
            .children(
                data.and_then(|data| data.git_error.as_ref())
                    .map(|error| warning(words::git_failed(error))),
            );
        let list = match data {
            None if self.is_loading() || self.waiting_for_repo => {
                message(words::loading().into()).into_any_element()
            }
            None => div().into_any_element(),
            Some(data) if data.issues.is_empty() => {
                message(words::empty().into()).into_any_element()
            }
            Some(_) if self.state.visible().is_empty() => {
                message(words::no_matches().into()).into_any_element()
            }
            Some(_) => {
                let theme = theme.clone();
                let mono = mono.clone();
                uniform_list(
                    "project-issues",
                    self.state.visible().len(),
                    cx.processor(move |view, range, _, cx| {
                        view.issues.rows(&theme, &mono, range, cx)
                    }),
                )
                .track_scroll(&self.scroll)
                .flex_1()
                .min_h_0()
                .w_full()
                .into_any_element()
            }
        };
        pane.child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(
                    column.child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .child(list),
                    ),
                )
                .children(self.detail_pane(theme, cx)),
        )
        .children(self.backdrop(cx))
        .children(
            self.form
                .render(theme, self.state.repository().is_some(), cx),
        )
    }

    fn filter_row(&self, theme: &Theme, cx: &mut Context<ProjectView>) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let total = self.state.data().map_or(0, |data| data.issues.len());
        let (before, after) = self.input.split();
        let empty = before.is_empty() && after.is_empty();
        let focus = self.input_focus.clone();
        let input = div()
            .id("issues-title-filter")
            .track_focus(&self.input_focus)
            .w(px(224.))
            .min_w(px(145.))
            .h(px(32.))
            .px(px(10.))
            .gap(px(7.))
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .bg(hsla(c.quiet))
            .rounded(px(theme.radii.input))
            .border_1()
            .border_color(hsla(c.line))
            .focus(|style| style.border_color(hsla(c.accent)))
            .cursor_text()
            .text_size(px(13.))
            .child(search_icon(hsla(c.muted)))
            .child(div().flex_1().min_w_0().flex().overflow_hidden().map(|el| {
                if empty {
                    el.text_color(hsla(c.faint))
                        .child(words::filter_placeholder())
                } else {
                    el.child(before)
                        .child(div().text_color(hsla(c.accent)).child("▏"))
                        .child(after)
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, window, cx| {
                    focus.focus(window, cx);
                    window.prevent_default();
                }),
            )
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                let mods = event.keystroke.modifiers;
                // Shortcuts go on to the app.
                if mods.control || mods.alt || mods.platform {
                    return;
                }
                if view.issues.type_title(&event.keystroke, cx) {
                    view.focus(window, cx);
                }
                cx.stop_propagation();
            }));
        div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .min_h(px(53.))
            .gap(px(7.))
            .px(px(s.page_pad))
            .py(px(10.))
            .border_b_1()
            .border_color(hsla(c.line))
            .child(input)
            .child(self.filter(theme, Menu::State, cx))
            .child(self.filter(theme, Menu::Category, cx))
            .child(self.filter(theme, Menu::Work, cx))
            .child(div().flex_1())
            // Only the newest issues are read; the notice shares the toolbar's line.
            .when(total >= LIMIT, |el| {
                el.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(words::showing_newest(LIMIT)),
                )
            })
            // The count says something only when a filter hides issues.
            .when(self.state.visible().len() < total, |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(words::count_of(self.state.visible().len(), total)),
                )
            })
            .child(
                quiet_button(
                    theme,
                    "issues-refresh",
                    if self.is_loading() {
                        words::refreshing()
                    } else {
                        words::refresh()
                    },
                )
                .on_click(cx.listener(|view, _, window, cx| {
                    view.focus(window, cx);
                    view.issues.refresh(&view.repo, cx);
                })),
            )
            .child(
                button(theme, "issues-new", form_words::new_issue(), false)
                    .when(self.state.repository().is_none(), |el| {
                        disabled(el, theme, false)
                    })
                    .when(self.state.repository().is_some(), |el| {
                        el.on_click(cx.listener(|view, _, window, cx| {
                            view.issues.dropdown.close();
                            view.issues.actions.blur_comment();
                            view.issues.form.open(window, cx);
                        }))
                    }),
            )
    }

    fn choices(&self, menu: Menu) -> Vec<Choice> {
        match menu {
            Menu::State => [None, Some(IssueState::Open), Some(IssueState::Closed)]
                .map(Choice::State)
                .into(),
            Menu::Category => std::iter::once(None)
                .chain(
                    self.state
                        .data()
                        .into_iter()
                        .flat_map(|data| data.categories.iter().cloned().map(Some)),
                )
                .map(Choice::Category)
                .collect(),
            Menu::Work => std::iter::once(None)
                .chain(Work::ALL.map(Some))
                .map(Choice::Work)
                .collect(),
        }
    }

    /// A filter's button and, while open, its list under it.
    fn filter(&self, theme: &Theme, menu: Menu, cx: &mut Context<ProjectView>) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let (name, id) = match menu {
            Menu::State => (words::filter_state(), "issues-state"),
            Menu::Category => (words::filter_category(), "issues-category"),
            Menu::Work => (words::filter_work(), "issues-work"),
        };
        let choices = self.choices(menu);
        // A filter that hides nothing shows its name alone.
        let value = choices
            .iter()
            .skip(1)
            .find(|choice| choice.chosen(self.state.filters()))
            .map(Choice::label);
        let open = self.dropdown.open() == Some(menu);
        let trigger = div()
            .id(id)
            .h(px(32.))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .gap(px(s.small))
            .whitespace_nowrap()
            .rounded(px(theme.radii.button))
            .when(open, |el| el.bg(hsla(c.hover)))
            .cursor_pointer()
            .hover(|style| style.bg(hsla(c.quiet)))
            .text_size(px(13.))
            .child(
                div()
                    .text_color(hsla(if value.is_some() { c.faint } else { c.muted }))
                    .child(name),
            )
            .children(value)
            .child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(if open { "▴" } else { "▾" }),
            )
            .on_click(cx.listener(move |view, _, window, cx| {
                view.issues.dropdown.toggle(menu, true);
                if view.issues.dropdown.open().is_some() {
                    // Escape reaches the list, not the pane under it.
                    view.issues.menu_focus.focus(window, cx);
                }
                cx.notify();
            }));
        div()
            .relative()
            .flex_none()
            .child(trigger)
            .when(open, |el| {
                let list = menu_card(theme, "issues-menu")
                    .right_auto()
                    .min_w_full()
                    .whitespace_nowrap()
                    .children(choices.into_iter().enumerate().map(|(index, choice)| {
                        let chosen = choice.chosen(self.state.filters());
                        div()
                            .id(ElementId::NamedInteger(id.into(), index as u64))
                            .flex_none()
                            .px(px(s.pad))
                            .py(px(s.tiny))
                            .text_size(px(s.text_label))
                            .cursor_pointer()
                            .when(chosen, |el| el.font_weight(FontWeight::SEMIBOLD))
                            .hover(|style| style.bg(hsla(c.hover)))
                            .child(choice.label())
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.issues.choose(choice.clone());
                                view.focus(window, cx);
                                cx.notify();
                            }))
                    }));
                el.child(deferred(list).with_priority(1))
            })
    }

    fn choose(&mut self, choice: Choice) {
        self.dropdown.close();
        match choice {
            Choice::State(state) => self.state.filters_mut().state = state,
            Choice::Category(label) => self.state.filters_mut().category = label,
            Choice::Work(work) => self.state.filters_mut().work = work,
        }
        self.filtered();
    }

    /// While a list is open: an invisible layer over the pane that closes it on a click outside
    /// the list or on Escape.
    fn backdrop(&self, cx: &mut Context<ProjectView>) -> Option<AnyElement> {
        self.dropdown.open()?;
        Some(
            div()
                .id("issues-menu-backdrop")
                .absolute()
                .inset_0()
                .track_focus(&self.menu_focus)
                .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" && view.issues.dropdown.close() {
                        view.focus(window, cx);
                        cx.notify();
                    }
                    cx.stop_propagation();
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|view, _, window, cx| {
                        view.issues.dropdown.close();
                        view.focus(window, cx);
                        window.prevent_default();
                        cx.notify();
                    }),
                )
                .occlude()
                .into_any_element(),
        )
    }

    fn rows(
        &self,
        theme: &Arc<Theme>,
        mono: &Font,
        range: Range<usize>,
        cx: &mut Context<ProjectView>,
    ) -> Vec<AnyElement> {
        let Some(data) = self.state.data() else {
            return Vec::new();
        };
        let s = &theme.sizes;
        let c = &theme.colors;
        range
            .filter_map(|ix| {
                self.state
                    .visible()
                    .get(ix)
                    .map(|at| (ix, &data.issues[*at]))
            })
            .map(|(ix, issue)| {
                let number = issue.number;
                let selected = self.state.selected() == Some(number);
                let work = Work::of(issue, &data.cited);
                let (state_word, mark_color) = match issue.state {
                    IssueState::Open => (words::row_open(), c.good),
                    IssueState::Closed => (words::row_closed(), c.muted),
                };
                let detail = row_detail(work, &issue.labels);
                crate::views::project::list_row(div().id(("project-issue", ix)), theme, selected)
                    .items_center()
                    .gap(px(15.))
                    .whitespace_nowrap()
                    .text_size(px(s.project_list_text))
                    .child(
                        div()
                            .flex_none()
                            .size(px(6.))
                            .rounded_full()
                            .bg(hsla(mark_color)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .font(mono.clone())
                            .text_size(px(s.time))
                            .text_color(hsla(c.faint))
                            .child(format!("#{number}")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.ink))
                            .child(issue.title.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.muted))
                            .child(state_word),
                    )
                    .tooltip(tip(detail.into(), theme.clone(), mono.clone()))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.focus(window, cx);
                        view.issues.select(number, &view.repo, cx);
                    }))
                    .into_any_element()
            })
            .collect()
    }

    fn detail_pane(&self, theme: &Theme, cx: &mut Context<ProjectView>) -> Option<Div> {
        let data = self.state.data()?;
        let number = self.state.selected()?;
        let issue = data.issues.iter().find(|issue| issue.number == number)?;
        let s = &theme.sizes;
        let c = &theme.colors;
        let mut facts = vec![
            issue.state.label().to_owned(),
            words::opened_date(day(&issue.created_at)),
        ];
        if let Some(closed) = &issue.closed_at {
            facts.push(words::closed_date(day(closed)));
        }
        if issue.state == IssueState::Open {
            facts.push(Work::of(issue, &data.cited).label().to_owned());
        }
        if !issue.labels.is_empty() {
            facts.push(issue.labels.join(", "));
        }
        let block = || div().flex_none().w_full();
        let small = |text: String| {
            block()
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(text)
        };
        let url = issue.url.clone();
        let body = div()
            .id("project-issue-detail")
            .track_scroll(&self.detail_scroll)
            .overflow_y_scroll()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .p(px(s.page_pad))
            .text_color(hsla(c.text))
            .child(
                block()
                    .text_size(px(s.h2))
                    .text_color(hsla(c.ink))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(issue.title.clone()),
            )
            .child(small(facts.join(" · ")));
        let body = match self.state.detail() {
            None => body.child(small(words::reading_detail().to_owned())),
            Some(Err(error)) => body.child(block().text_color(hsla(c.warn)).child(error.clone())),
            Some(Ok(detail)) => body
                .child(if detail.body.is_empty() {
                    small(words::no_description().to_owned())
                } else {
                    block().child(detail.body.clone())
                })
                .children(detail.comments.iter().map(|comment| {
                    block()
                        .flex()
                        .flex_col()
                        .pt(px(s.pad_small))
                        .border_t_1()
                        .border_color(hsla(c.line_soft))
                        .child(small(format!(
                            "{} · {}",
                            comment.author,
                            day(&comment.created_at)
                        )))
                        .child(block().child(comment.body.clone()))
                }))
                .child(self.actions.render(
                    theme,
                    number,
                    issue.state == IssueState::Open,
                    self.state.repository().is_some(),
                    cx,
                )),
        };
        Some(
            div()
                .flex_none()
                .w(relative(0.30))
                .min_w(px(300.))
                .max_w(px(510.))
                .min_h_0()
                .flex()
                .flex_col()
                .overflow_hidden()
                .bg(hsla(c.sidebar))
                .text_size(px(13.))
                .border_l_1()
                .border_color(hsla(c.line))
                .child(
                    div()
                        .flex_none()
                        .h(px(s.bar_height))
                        .px(px(s.page_pad))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(s.pad_small))
                        .border_b_1()
                        .border_color(hsla(c.line_soft))
                        .text_size(px(s.text_small))
                        .child(div().min_w_0().truncate().child(format!("#{number}")))
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .gap(px(s.pad_small))
                                .child(
                                    button(theme, "issue-browser", words::open_in_browser(), false)
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            if url.starts_with("https://") {
                                                cx.open_url(&url);
                                            }
                                        })),
                                )
                                .child(
                                    button(theme, "issue-close-detail", words::close(), false)
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            view.focus(window, cx);
                                            view.issues.close_detail();
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .child(body),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_detail_keeps_the_work_state_and_labels() {
        assert_eq!(row_detail(Work::Landed, &[]), "on main");
        assert_eq!(
            row_detail(Work::NoCommit, &["bug".to_owned(), "ui".to_owned()]),
            "no commit · bug, ui"
        );
    }

    #[test]
    fn work_state_reads_the_branch_and_main_of_a_repository() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        let commit = |message: &str| {
            git(
                root,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "--allow-empty",
                    "--no-verify",
                    "-m",
                    message,
                ],
            )
            .unwrap();
        };
        git(root, &["init", "--initial-branch=main"]).unwrap();
        commit("Start (#1)");
        git(root, &["switch", "-c", "work"]).unwrap();
        commit("More\n\nRefs #2.");

        let issue = |number| project_issues::Issue {
            number,
            title: String::new(),
            state: IssueState::Open,
            labels: Vec::new(),
            created_at: String::new(),
            closed_at: None,
            url: String::new(),
        };
        let cited = read_cited(root).unwrap();
        let works = [1, 2, 3].map(|number| Work::of(&issue(number), &cited));
        assert_eq!(works, [Work::Landed, Work::Committed, Work::NoCommit]);
    }
}

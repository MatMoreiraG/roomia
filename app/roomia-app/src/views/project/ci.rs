//! The Project tab's CI sub-tab: split view with workflow runs on the left and the selected
//! run's details (title, ref, status, checks/jobs, on-demand failing log, and rerun actions)
//! on the right. Network work runs off-thread through [`RemoteRequest`] and
//! [`roomia_core::github::Github`]; stale results are dropped.

use std::ops::Range;

use chrono::Utc;
use gpui::{FocusHandle, Font, Keystroke, Window};

use super::*;
use crate::{
    state::{
        line_input::LineInput,
        project_ci::{
            CiCheck, CiResult, CiRun, FixStatus, JobsStatus, LogStatus, ProjectCiState,
            RerunStatus, RunsStatus, format_duration, parse_github_repository,
        },
        project_remote::RemoteRequest,
        project_repo::{ProjectRepoState, RepoBinding, RepoStatus},
    },
    theme::{Color, Theme},
    views::widgets::tint_dot,
};

/// Maximum height of the checks list when the failing log panel is open beneath it.
const CHECKS_MAX_HEIGHT_WITH_LOG: f32 = 200.0;

mod labels {
    use roomia_i18n::t;

    pub fn loading() -> &'static str {
        t("ci.loading", "Loading CI runs…")
    }
    pub fn empty() -> &'static str {
        t("ci.empty", "This repository has no CI runs yet.")
    }
    pub fn no_github_remote() -> &'static str {
        t(
            "ci.no_github_remote",
            "This project has no github.com remote.",
        )
    }
    pub fn refresh() -> &'static str {
        t("ci.refresh", "Refresh")
    }
    pub fn refreshing() -> &'static str {
        t("ci.refreshing", "Refreshing…")
    }
    pub fn retry() -> &'static str {
        t("ci.retry", "Retry")
    }
    pub fn select_run() -> &'static str {
        t("ci.select_run", "Select a CI run to see its checks.")
    }
    pub fn checks_heading() -> &'static str {
        t("ci.checks_heading", "Checks")
    }
    pub fn checks_loading() -> &'static str {
        t("ci.checks_loading", "Loading checks…")
    }
    pub fn checks_empty() -> &'static str {
        t("ci.checks_empty", "This run has no checks yet.")
    }
    pub fn view_log() -> &'static str {
        t("ci.view_log", "View log")
    }
    pub fn run_number(number: u64) -> String {
        t("ci.run_number", "#{number}").replace("{number}", &number.to_string())
    }
    pub fn time_unknown() -> &'static str {
        t("ci.time_unknown", "—")
    }
    pub fn result_success() -> &'static str {
        t("ci.result.success", "passed")
    }
    pub fn result_failure() -> &'static str {
        t("ci.result.failure", "failed")
    }
    pub fn result_running() -> &'static str {
        t("ci.result.running", "running")
    }
    pub fn result_queued() -> &'static str {
        t("ci.result.queued", "queued")
    }
    pub fn result_cancelled() -> &'static str {
        t("ci.result.cancelled", "cancelled")
    }
    pub fn result_skipped() -> &'static str {
        t("ci.result.skipped", "skipped")
    }
    pub fn result_neutral() -> &'static str {
        t("ci.result.neutral", "neutral")
    }
    pub fn result_unknown() -> &'static str {
        t("ci.result.unknown", "unknown")
    }
}

fn result_label(result: CiResult) -> &'static str {
    match result {
        CiResult::Success => labels::result_success(),
        CiResult::Failure => labels::result_failure(),
        CiResult::Running => labels::result_running(),
        CiResult::Queued => labels::result_queued(),
        CiResult::Cancelled => labels::result_cancelled(),
        CiResult::Skipped => labels::result_skipped(),
        CiResult::Neutral => labels::result_neutral(),
        CiResult::Unknown => labels::result_unknown(),
    }
}

fn result_color(theme: &Theme, result: CiResult) -> Color {
    let c = &theme.colors;
    match result {
        CiResult::Success => c.good,
        CiResult::Failure => c.bad,
        CiResult::Running => c.accent,
        CiResult::Queued | CiResult::Cancelled => c.warn,
        CiResult::Skipped | CiResult::Neutral | CiResult::Unknown => c.muted,
    }
}

/// Controller for the CI sub-tab: repository binding, resolved GitHub target, pure CI state,
/// scroll handles, log search input, and in-flight background requests.
pub(super) struct ProjectCi {
    binding: Option<RepoBinding>,
    shown: bool,
    pub(super) repository: Option<String>,
    remote_error: Option<String>,
    remote_task: Option<Task<()>>,
    runs_task: Option<Task<()>>,
    jobs_task: Option<Task<()>>,
    pub(super) log_task: Option<Task<()>>,
    pub(super) rerun_task: Option<Task<()>>,
    pub(super) state: ProjectCiState,
    scroll: UniformListScrollHandle,
    jobs_scroll: UniformListScrollHandle,
    pub(super) log_scroll: UniformListScrollHandle,
    pub(super) log_search_focus: FocusHandle,
    pub(super) log_search_input: LineInput,
}

impl ProjectCi {
    #[cfg(feature = "snapshots")]
    pub(super) fn set_offline_notice(&mut self, notice: &str) {
        self.remote_task = None;
        self.runs_task = None;
        self.jobs_task = None;
        self.log_task = None;
        self.remote_error = Some(notice.to_owned());
    }

    pub(super) fn new(cx: &mut Context<ProjectView>) -> Self {
        Self {
            binding: None,
            shown: false,
            repository: None,
            remote_error: None,
            remote_task: None,
            runs_task: None,
            jobs_task: None,
            log_task: None,
            rerun_task: None,
            state: ProjectCiState::new(),
            scroll: UniformListScrollHandle::new(),
            jobs_scroll: UniformListScrollHandle::new(),
            log_scroll: UniformListScrollHandle::new(),
            log_search_focus: cx.focus_handle(),
            log_search_input: LineInput::default(),
        }
    }

    /// Synchronizes the CI sub-tab with the active repository binding and visibility.
    /// Changing the repository drops stale state and tasks; opening the sub-tab triggers a read.
    pub(super) fn sync(
        &mut self,
        repo: &ProjectRepoState,
        shown: bool,
        cx: &mut Context<ProjectView>,
    ) {
        let current_binding = repo.binding();
        let binding_changed = self.binding != current_binding;
        if binding_changed {
            self.binding = current_binding;
            self.repository = None;
            self.remote_error = None;
            self.remote_task = None;
            self.runs_task = None;
            self.jobs_task = None;
            self.log_task = None;
            self.rerun_task = None;
            self.state.reset();
            self.scroll = UniformListScrollHandle::new();
            self.jobs_scroll = UniformListScrollHandle::new();
            self.log_scroll = UniformListScrollHandle::new();
            self.log_search_input = LineInput::default();
        }
        let on_screen = shown && self.binding.is_some();
        let opened = on_screen && (binding_changed || !self.shown);
        self.shown = on_screen;
        if !shown {
            self.remote_task = None;
            self.runs_task = None;
            self.jobs_task = None;
            self.log_task = None;
            self.rerun_task = None;
            return;
        }
        if opened {
            if self.repository.is_some() {
                self.refresh_runs(repo, cx);
            } else {
                self.resolve_remote(cx);
            }
        }
    }

    fn resolve_remote(&mut self, cx: &mut Context<ProjectView>) {
        let Some(binding) = self.binding.clone() else {
            return;
        };
        let root = binding.root().to_path_buf();
        self.remote_error = None;
        self.remote_task = Some(cx.spawn(async move |this, cx| {
            let resolved = cx
                .background_spawn(async move {
                    let output = git(&root, &["remote", "-v"])?;
                    Ok::<_, String>(parse_github_repository(&String::from_utf8_lossy(&output)))
                })
                .await;
            this.update(cx, |view, cx| {
                if !view.repo.is_current_binding(&binding) {
                    return;
                }
                view.ci.remote_task = None;
                match resolved {
                    Ok(Some(repository)) => {
                        view.ci.repository = Some(repository);
                        view.ci.remote_error = None;
                        if view.sub == ProjectSub::Ci {
                            view.ci.refresh_runs(&view.repo, cx);
                        }
                    }
                    Ok(None) => {
                        view.ci.repository = None;
                        view.ci.remote_error = Some(labels::no_github_remote().to_owned());
                    }
                    Err(error) => {
                        view.ci.repository = None;
                        view.ci.remote_error = Some(error);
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
            self.refresh_runs(repo, cx);
            if let Some((run_id, generation)) = self.state.reload_selected_jobs() {
                self.load_jobs(repo, run_id, generation, cx);
            }
        } else {
            self.resolve_remote(cx);
        }
    }

    pub(super) fn refresh_runs(&mut self, repo: &ProjectRepoState, cx: &mut Context<ProjectView>) {
        let Some(repository) = self.repository.clone() else {
            return;
        };
        let generation = self.state.begin_runs_load();
        let request = match RemoteRequest::new(repo, &repository) {
            Ok(request) => request,
            Err(error) => {
                self.state.apply_runs(generation, Err(error.to_owned()));
                cx.notify();
                return;
            }
        };
        self.runs_task = Some(cx.spawn(async move |this, cx| {
            let remote_result = cx
                .background_spawn(async move { request.run(|gh| gh.list_runs()) })
                .await;
            this.update(cx, |view, cx| {
                view.ci.runs_task = None;
                let Some(current_repo) = view.ci.repository.as_deref() else {
                    return;
                };
                if let Some(result) = remote_result.into_current(&view.repo, current_repo)
                    && view.ci.state.apply_runs(generation, result)
                {
                    if let Some((run_id, jobs_gen)) = view.ci.state.ensure_selection() {
                        view.ci.load_jobs(&view.repo, run_id, jobs_gen, cx);
                    }
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    pub(super) fn load_jobs(
        &mut self,
        repo: &ProjectRepoState,
        run_id: u64,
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
                    .apply_jobs(generation, run_id, Err(error.to_owned()));
                cx.notify();
                return;
            }
        };
        self.jobs_scroll = UniformListScrollHandle::new();
        self.jobs_task = Some(cx.spawn(async move |this, cx| {
            let remote_result = cx
                .background_spawn(async move { request.run(|gh| gh.run_jobs(run_id)) })
                .await;
            this.update(cx, |view, cx| {
                view.ci.jobs_task = None;
                let Some(current_repo) = view.ci.repository.as_deref() else {
                    return;
                };
                if let Some(result) = remote_result.into_current(&view.repo, current_repo) {
                    view.ci.state.apply_jobs(generation, run_id, result);
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn select_row(&mut self, index: usize, repo: &ProjectRepoState, cx: &mut Context<ProjectView>) {
        if let Some((run_id, generation)) = self.state.select_index(index) {
            self.log_task = None;
            self.rerun_task = None;
            self.log_search_input = LineInput::default();
            self.load_jobs(repo, run_id, generation, cx);
        }
        if let Some(selected) = self.state.selected_index() {
            self.scroll
                .scroll_to_item(selected, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    /// Up and Down move the run selection; Escape cancels confirmation or closes the log panel.
    pub(super) fn key(
        &mut self,
        stroke: &Keystroke,
        repo: &ProjectRepoState,
        cx: &mut Context<ProjectView>,
    ) -> bool {
        if stroke.modifiers.modified() {
            return false;
        }
        let load = match stroke.key.as_str() {
            "up" => self.state.select_prev(),
            "down" => self.state.select_next(),
            "escape" => {
                if matches!(self.state.fix_status(), FixStatus::Confirming { .. }) {
                    self.cancel_fix(cx);
                    return true;
                }
                if matches!(self.state.rerun_status(), RerunStatus::Confirming { .. }) {
                    self.cancel_rerun(cx);
                    return true;
                }
                if !matches!(self.state.log_status(), LogStatus::Idle) {
                    self.close_log(cx);
                    return true;
                }
                return false;
            }
            _ => return false,
        };
        if let Some((run_id, generation)) = load {
            self.log_task = None;
            self.rerun_task = None;
            self.log_search_input = LineInput::default();
            self.load_jobs(repo, run_id, generation, cx);
        }
        if let Some(selected) = self.state.selected_index() {
            self.scroll
                .scroll_to_item(selected, ScrollStrategy::Nearest);
        }
        cx.notify();
        true
    }

    pub(super) fn render(
        &self,
        view: &ProjectView,
        window: &Window,
        cx: &mut Context<ProjectView>,
    ) -> Div {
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

        let refreshing = self.remote_task.is_some() || self.runs_task.is_some();
        let toolbar = div()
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
                    .truncate()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .children(self.repository.clone()),
            )
            .child(
                button(
                    theme,
                    "ci-refresh",
                    if refreshing {
                        labels::refreshing()
                    } else {
                        labels::refresh()
                    },
                    false,
                )
                .on_click(cx.listener(|view, _, window, cx| {
                    view.focus(window, cx);
                    view.ci.refresh(&view.repo, cx);
                })),
            );

        let pane = pane.child(toolbar);

        if self.remote_task.is_some() {
            return pane.child(message(labels::loading().into()));
        }
        if let Some(error) = &self.remote_error {
            return pane.child(warning(error.clone()));
        }

        let runs = self.state.runs();
        if runs.is_empty() {
            return match self.state.runs_status() {
                RunsStatus::Idle | RunsStatus::Loading => {
                    pane.child(message(labels::loading().into()))
                }
                RunsStatus::Failed(error) => pane.child(warning(error.clone())),
                RunsStatus::Ready => pane.child(message(labels::empty().into())),
            };
        }

        let inline_error = match self.state.runs_status() {
            RunsStatus::Failed(error) => Some(warning(error.clone())),
            _ => None,
        };

        let theme_for_rows = theme.clone();
        let list = uniform_list(
            "project-ci-runs",
            runs.len(),
            cx.processor(move |view, range, _, cx| {
                view.ci
                    .run_rows(&theme_for_rows, &view.code.font, range, cx)
            }),
        )
        .track_scroll(&self.scroll)
        .flex_1()
        .min_h_0()
        .w_full()
        .px(px(s.pad_small))
        .py(px(s.tiny));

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
            .child(list);

        let detail_pane = match self.state.selected_run() {
            Some(run) => self.render_detail_pane(theme, &view.code.font, run, window, cx),
            None => div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .border_l_1()
                .border_color(hsla(c.line))
                .child(message(labels::select_run().into())),
        };

        pane.child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(list_pane)
                .child(detail_pane),
        )
    }

    fn run_rows(
        &self,
        theme: &Arc<Theme>,
        font: &Font,
        range: Range<usize>,
        cx: &mut Context<ProjectView>,
    ) -> Vec<AnyElement> {
        let s = &theme.sizes;
        let c = &theme.colors;
        let now = Utc::now().timestamp();
        let selected_id = self.state.selected_run_id();
        let runs = self.state.runs();
        let row_height = (s.project_row_height * 1.85).ceil();

        range
            .filter_map(|ix| runs.get(ix).map(|run| (ix, run)))
            .map(|(ix, run)| {
                let is_selected = selected_id == Some(run.id);
                let age = run
                    .timestamp()
                    .map(|ts| relative_age((now - ts).max(0)))
                    .unwrap_or_else(|| labels::time_unknown().to_owned());
                div()
                    .id(("project-ci-run", ix))
                    .w_full()
                    .flex()
                    .items_center()
                    .h(px(row_height))
                    .px(px(s.pad_small))
                    .gap(px(s.pad_small))
                    .rounded(px(theme.radii.row))
                    .when(is_selected, |el| el.bg(hsla(c.raised)))
                    .cursor_pointer()
                    .hover(|style| style.bg(hsla(c.hover)))
                    .child(tint_dot(theme, result_color(theme, run.result), true))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(s.project_list_text))
                                    .font_weight(if is_selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(hsla(c.text))
                                    .child(run.subject.clone()),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(s.tiny))
                                    .whitespace_nowrap()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.muted))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .font(font.clone())
                                            .child(run.git_ref.clone()),
                                    )
                                    .child(div().flex_none().child("·"))
                                    .child(div().flex_none().child(labels::run_number(run.number)))
                                    .child(div().flex_none().child("·"))
                                    .child(div().flex_none().text_color(hsla(c.faint)).child(age)),
                            ),
                    )
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.focus(window, cx);
                        view.ci.select_row(ix, &view.repo, cx);
                    }))
                    .into_any_element()
            })
            .collect()
    }

    fn render_detail_pane(
        &self,
        theme: &Arc<Theme>,
        font: &Font,
        run: &CiRun,
        window: &Window,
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

        let header = div()
            .flex_none()
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line))
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .child(
                div()
                    .truncate()
                    .text_size(px(s.text))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.text))
                    .child(run.subject.clone()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(s.pad_small))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(s.icon_gap))
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.muted))
                            .child(
                                div()
                                    .truncate()
                                    .font(font.clone())
                                    .child(run.git_ref.clone()),
                            )
                            .child("·")
                            .child(labels::run_number(run.number)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(s.icon_gap))
                            .text_size(px(s.text_small))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(result_color(theme, run.result)))
                            .child(tint_dot(theme, result_color(theme, run.result), true))
                            .child(result_label(run.result)),
                    ),
            );

        let subheader = div()
            .flex_none()
            .px(px(s.pad))
            .py(px(s.tiny))
            .flex()
            .items_center()
            .justify_between()
            .text_size(px(s.text_small))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(hsla(c.muted))
            .child(labels::checks_heading())
            .when(
                matches!(self.state.jobs_status(), JobsStatus::Failed(_)),
                |el| {
                    el.child(
                        button(theme, "ci-retry-jobs", labels::retry(), false).on_click(
                            cx.listener(|view, _, window, cx| {
                                view.focus(window, cx);
                                if let Some((run_id, generation)) =
                                    view.ci.state.reload_selected_jobs()
                                {
                                    view.ci.load_jobs(&view.repo, run_id, generation, cx);
                                }
                            }),
                        ),
                    )
                },
            );

        let log_open = matches!(self.state.log_status(), LogStatus::Ready(_));
        let fix_open = matches!(
            self.state.fix_status(),
            FixStatus::Confirming { run_id } if *run_id == run.id
        );
        let jobs = self.state.jobs();
        let checks_body = match self.state.jobs_status() {
            JobsStatus::Idle | JobsStatus::Loading => {
                message(labels::checks_loading().into()).into_any_element()
            }
            JobsStatus::Failed(error) => message(error.clone().into())
                .text_color(hsla(c.warn))
                .into_any_element(),
            JobsStatus::Ready if jobs.is_empty() => {
                message(labels::checks_empty().into()).into_any_element()
            }
            JobsStatus::Ready => {
                let theme_for_checks = theme.clone();
                let list = uniform_list(
                    "project-ci-checks",
                    jobs.len(),
                    cx.processor(move |view, range, _, cx| {
                        view.ci
                            .check_rows(&theme_for_checks, &view.code.font, range, cx)
                    }),
                )
                .track_scroll(&self.jobs_scroll)
                .w_full()
                .px(px(s.pad_small))
                .py(px(s.tiny));
                let container = div()
                    .mx(px(s.pad))
                    .mb(px(s.pad_small))
                    .rounded(px(theme.radii.row))
                    .border_1()
                    .border_color(hsla(c.line))
                    .bg(hsla(c.bar))
                    .overflow_hidden()
                    .flex()
                    .flex_col();
                if log_open || fix_open {
                    let natural = (jobs.len() as f32 * s.project_row_height + s.tiny * 2.0)
                        .max(s.project_row_height);
                    container
                        .flex_none()
                        .h(px(natural.min(CHECKS_MAX_HEIGHT_WITH_LOG)))
                        .child(list.flex_1().min_h_0())
                        .into_any_element()
                } else {
                    container
                        .flex_1()
                        .min_h_0()
                        .child(list.flex_1().min_h_0())
                        .into_any_element()
                }
            }
        };

        let log_section = self.render_log_section(theme, font, window, cx);
        let fix_section = self.render_fix_section(theme, font, run, cx);
        let actions_bar = self.render_actions_bar(theme, run, cx);

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .border_l_1()
            .border_color(hsla(c.line))
            .child(header)
            .child(subheader)
            .child(checks_body)
            .children(log_section)
            .children(fix_section)
            .child(actions_bar)
    }

    fn check_rows(
        &self,
        theme: &Arc<Theme>,
        font: &Font,
        range: Range<usize>,
        cx: &mut Context<ProjectView>,
    ) -> Vec<AnyElement> {
        let s = &theme.sizes;
        let now = Utc::now().timestamp();
        let jobs = self.state.jobs();
        let active_log_job = self.state.log_job_id();
        range
            .filter_map(|ix| jobs.get(ix).map(|check| (ix, check)))
            .map(|(ix, check)| {
                check_row(
                    theme,
                    font,
                    ix,
                    check,
                    active_log_job == Some(check.id),
                    now,
                    s.project_row_height,
                    cx,
                )
            })
            .collect()
    }
}

#[allow(clippy::too_many_arguments)]
fn check_row(
    theme: &Theme,
    font: &Font,
    ix: usize,
    check: &CiCheck,
    log_selected: bool,
    now: i64,
    row_height: f32,
    cx: &mut Context<ProjectView>,
) -> AnyElement {
    let s = &theme.sizes;
    let c = &theme.colors;
    let time = check
        .duration_seconds(now)
        .map(format_duration)
        .unwrap_or_else(|| labels::time_unknown().to_owned());
    let is_failed = check.result == CiResult::Failure;
    let job_id = check.id;

    div()
        .id(("project-ci-check", ix))
        .w_full()
        .flex()
        .items_center()
        .h(px(row_height))
        .px(px(s.pad_small))
        .gap(px(s.icon_gap))
        .whitespace_nowrap()
        .rounded(px(theme.radii.row))
        .text_size(px(s.project_list_text))
        .when(log_selected, |el| el.bg(hsla(c.raised)))
        .when(is_failed, |el| {
            el.cursor_pointer()
                .hover(|style| style.bg(hsla(c.hover)))
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.focus(window, cx);
                    view.ci.load_failed_log(&view.repo, job_id, cx);
                }))
        })
        .child(tint_dot(theme, result_color(theme, check.result), true))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(hsla(c.text))
                .child(check.name.clone()),
        )
        .when(is_failed, |el| {
            el.child(
                div()
                    .flex_none()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.accent))
                    .child(labels::view_log()),
            )
        })
        .child(
            div()
                .flex_none()
                .font(font.clone())
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(time),
        )
        .into_any_element()
}

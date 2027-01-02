//! Commit detail pane for the Project tab's Commits sub-tab: shows the selected commit's
//! metadata, changed files list, and bounded diff (full commit or narrowed to a selected file),
//! handling binary files and truncated output. Git reads run off-thread and stale results are
//! dropped by generation and selection checks.

use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use chrono::Utc;
use gpui::{
    AnyElement, ClipboardItem, Context, Div, FontWeight, IntoElement, ListHorizontalSizingBehavior,
    ParentElement, ScrollHandle, SharedString, Styled, Task, UniformListScrollHandle, div,
    prelude::*, px, uniform_list,
};
use roomia_core::project_git::{self, CommitDetail, CommitFile, DiffText, FileStatus};

use super::{
    ProjectView,
    blame::relative_age,
    commits::{attribution_label, publish_label},
    file_view::Code,
    revert::revert_button,
};
use crate::{
    state::{
        project_commits::{CommitRow, DetailState, ProjectCommitsState},
        project_file,
    },
    theme::{Color, Theme},
    views::widgets::{button, hsla, no_ligatures, tip},
};

/// Cap on rendered characters per diff line so minified files do not stall text shaping.
const MAX_LINE_CHARS: usize = 2_000;
/// Maximum height of the changed-files list above the diff viewport.
const FILES_LIST_MAX_HEIGHT: f32 = 180.0;
/// Text size of the commit's diff.
const DIFF_TEXT_SIZE: f32 = 13.0;

mod labels {
    use roomia_i18n::t;

    pub fn all_files() -> &'static str {
        t("commits.detail_all_files", "All files")
    }
    pub fn binary() -> &'static str {
        t("commits.detail_binary", "binary")
    }
    pub fn binary_notice() -> &'static str {
        t(
            "commits.detail_binary_notice",
            "Binary file — diff not shown.",
        )
    }
    pub fn close() -> &'static str {
        t("commits.detail_close", "Close")
    }
    pub fn empty_diff() -> &'static str {
        t("commits.detail_empty_diff", "No text diff to display.")
    }
    pub fn files_count(count: usize) -> String {
        if count == 1 {
            t("commits.detail_files_one", "1 changed file").to_owned()
        } else {
            t("commits.detail_files_many", "{count} changed files")
                .replace("{count}", &count.to_string())
        }
    }
    pub fn loading() -> &'static str {
        t("commits.detail_loading", "Loading commit details…")
    }
    pub fn loading_file() -> &'static str {
        t("commits.detail_loading_file", "Loading file diff…")
    }
    pub fn merge() -> &'static str {
        t("commits.detail_merge", "merge")
    }
    pub fn no_files() -> &'static str {
        t(
            "commits.detail_no_files",
            "No changed files in this commit.",
        )
    }
    pub fn truncated(limit: &str) -> String {
        t("commits.detail_truncated", "Diff truncated at {limit}.").replace("{limit}", limit)
    }
}

/// Visual role of one line in a unified diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffLineKind {
    FileHeader,
    HunkHeader,
    Added,
    Removed,
    Binary,
    Context,
}

#[derive(Clone, Debug)]
struct DiffLine {
    kind: DiffLineKind,
    text: SharedString,
}

/// Pre-parsed diff lines cached for the virtualized diff list.
#[derive(Default)]
pub(super) struct ParsedDiff {
    lines: Vec<DiffLine>,
    max_cols: usize,
    truncated: bool,
}

impl ParsedDiff {
    pub(super) fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.lines.len()
    }

    pub(super) fn truncated(&self) -> bool {
        self.truncated
    }

    /// True when git emitted a binary-file marker and no text hunks.
    pub(super) fn is_binary_only(&self) -> bool {
        let mut saw_binary = false;
        for line in &self.lines {
            match line.kind {
                DiffLineKind::Binary => saw_binary = true,
                DiffLineKind::HunkHeader | DiffLineKind::Added | DiffLineKind::Removed => {
                    return false;
                }
                DiffLineKind::FileHeader | DiffLineKind::Context => {}
            }
        }
        saw_binary
    }
}

/// Loading state for a single-file diff narrowed from the commit detail's file list.
#[derive(Default)]
enum FileDiffState {
    #[default]
    Idle,
    Loading {
        sha: String,
        path: PathBuf,
    },
    Binary {
        sha: String,
        path: PathBuf,
    },
    Ready {
        sha: String,
        path: PathBuf,
        diff: ParsedDiff,
    },
    Failed {
        sha: String,
        path: PathBuf,
        error: String,
    },
}

/// Controller and cached render state for the selected commit's detail pane.
pub(super) struct CommitDetailPane {
    /// Off-thread `project_git::commit_detail` read. Dropping cancels application of stale data.
    detail_task: Option<Task<()>>,
    /// Off-thread `project_git::commit_diff` read for a selected file.
    file_diff_task: Option<Task<()>>,
    file_diff_gen: u64,
    file_diff: FileDiffState,
    /// Pre-parsed lines of the full commit diff when `DetailState::Ready`.
    commit_diff: Option<ParsedDiff>,
    files_scroll: ScrollHandle,
    diff_scroll: UniformListScrollHandle,
}

impl Default for CommitDetailPane {
    fn default() -> Self {
        Self {
            detail_task: None,
            file_diff_task: None,
            file_diff_gen: 0,
            file_diff: FileDiffState::Idle,
            commit_diff: None,
            files_scroll: ScrollHandle::new(),
            diff_scroll: UniformListScrollHandle::new(),
        }
    }
}

impl CommitDetailPane {
    /// Drops all in-flight reads and cached diff data (e.g. when switching workspaces).
    pub(super) fn reset(&mut self) {
        self.detail_task = None;
        self.file_diff_task = None;
        self.file_diff_gen = self.file_diff_gen.wrapping_add(1);
        self.file_diff = FileDiffState::Idle;
        self.commit_diff = None;
        self.files_scroll = ScrollHandle::new();
        self.diff_scroll = UniformListScrollHandle::new();
    }

    pub(super) fn has_detail_task(&self) -> bool {
        self.detail_task.is_some()
    }

    pub(super) fn needs_file_diff(&self, state: &ProjectCommitsState) -> bool {
        let Some(selected_path) = state.selected_file() else {
            return false;
        };
        let Some(selected_sha) = state.selected_sha() else {
            return false;
        };
        match &self.file_diff {
            FileDiffState::Loading { sha, path } if self.file_diff_task.is_some() => {
                sha != selected_sha || path != selected_path
            }
            FileDiffState::Binary { sha, path }
            | FileDiffState::Ready { sha, path, .. }
            | FileDiffState::Failed { sha, path, .. } => {
                sha != selected_sha || path != selected_path
            }
            _ => true,
        }
    }

    /// Cancels any in-flight reads when the Commits sub-tab leaves the screen.
    pub(super) fn cancel_tasks(&mut self) {
        self.detail_task = None;
        self.file_diff_task = None;
        self.file_diff_gen = self.file_diff_gen.wrapping_add(1);
        if matches!(self.file_diff, FileDiffState::Loading { .. }) {
            self.file_diff = FileDiffState::Idle;
        }
    }

    /// Starts loading the currently selected commit's detail off-thread.
    pub(super) fn load_selected(
        &mut self,
        root: Option<&Path>,
        state: &mut ProjectCommitsState,
        cx: &mut Context<ProjectView>,
    ) {
        self.clear_file_diff();
        self.commit_diff = None;
        self.files_scroll = ScrollHandle::new();
        self.diff_scroll = UniformListScrollHandle::new();

        let Some(root) = root.map(Path::to_owned) else {
            self.detail_task = None;
            return;
        };
        let Some(request) = state.begin_load_detail() else {
            self.detail_task = None;
            return;
        };
        let sha = request.sha.clone();
        let max_bytes = request.max_diff_bytes;
        let generation = request.generation;
        self.detail_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    project_git::commit_detail(&root, &sha, max_bytes)
                        .map_err(|error| format!("{error:#}"))
                })
                .await;
            this.update(cx, |view, cx| {
                view.commits.detail_loaded(generation, &request.sha, result);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Applies an off-thread `commit_detail` result if its generation and SHA are still current.
    pub(super) fn apply_loaded(
        &mut self,
        state: &mut ProjectCommitsState,
        generation: u64,
        sha: &str,
        result: Result<CommitDetail, String>,
    ) {
        self.detail_task = None;
        if !state.apply_detail(generation, sha, result) {
            return;
        }
        self.commit_diff = state
            .detail()
            .detail()
            .map(|detail| parse_diff(&detail.diff));
        self.diff_scroll = UniformListScrollHandle::new();
    }

    /// Selects a changed file inside the current commit (or clears selection when `None`) and
    /// loads its bounded diff off-thread.
    pub(super) fn select_file(
        &mut self,
        root: Option<&Path>,
        state: &mut ProjectCommitsState,
        path: Option<PathBuf>,
        cx: &mut Context<ProjectView>,
    ) {
        if !state.select_file(path.clone()) {
            return;
        }
        self.clear_file_diff();
        self.diff_scroll = UniformListScrollHandle::new();

        if let Some(path) = path {
            self.load_file_diff(root, state, path, cx);
        }
    }

    /// Loads the bounded diff for `path` in the currently selected commit off-thread.
    pub(super) fn load_file_diff(
        &mut self,
        root: Option<&Path>,
        state: &ProjectCommitsState,
        path: PathBuf,
        cx: &mut Context<ProjectView>,
    ) {
        let Some(sha) = state.selected_sha().map(str::to_owned) else {
            return;
        };
        let is_binary = state
            .detail()
            .detail()
            .and_then(|detail| detail.files.iter().find(|file| file.path == path))
            .is_some_and(is_binary_file);
        if is_binary {
            self.file_diff = FileDiffState::Binary { sha, path };
            return;
        }
        let Some(root) = root.map(Path::to_owned) else {
            return;
        };
        let max_bytes = state.max_diff_bytes();
        self.file_diff_gen = self.file_diff_gen.wrapping_add(1);
        let generation = self.file_diff_gen;
        self.file_diff = FileDiffState::Loading {
            sha: sha.clone(),
            path: path.clone(),
        };
        let req_sha = sha.clone();
        let req_path = path.clone();
        self.file_diff_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    project_git::commit_diff(&root, &req_sha, Some(&req_path), max_bytes)
                        .map_err(|error| format!("{error:#}"))
                })
                .await;
            this.update(cx, |view, cx| {
                view.commits
                    .file_diff_loaded(generation, &sha, &path, result);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Applies an off-thread file-scoped diff if its generation, SHA, and path are still current.
    pub(super) fn apply_file_diff(
        &mut self,
        state: &ProjectCommitsState,
        generation: u64,
        sha: &str,
        path: &Path,
        result: Result<DiffText, String>,
    ) {
        self.file_diff_task = None;
        if generation != self.file_diff_gen
            || state.selected_sha() != Some(sha)
            || state.selected_file().map(PathBuf::as_path) != Some(path)
        {
            return;
        }
        self.file_diff = match result {
            Ok(diff) => FileDiffState::Ready {
                sha: sha.to_owned(),
                path: path.to_path_buf(),
                diff: parse_diff(&diff),
            },
            Err(error) => FileDiffState::Failed {
                sha: sha.to_owned(),
                path: path.to_path_buf(),
                error,
            },
        };
        self.diff_scroll = UniformListScrollHandle::new();
    }

    fn clear_file_diff(&mut self) {
        self.file_diff_task = None;
        self.file_diff_gen = self.file_diff_gen.wrapping_add(1);
        self.file_diff = FileDiffState::Idle;
    }

    /// The parsed diff currently displayed: the selected file's diff if one is active, else the
    /// full commit diff.
    fn active_diff(&self, state: &ProjectCommitsState) -> Option<&ParsedDiff> {
        if let Some(selected_path) = state.selected_file() {
            match &self.file_diff {
                FileDiffState::Ready { sha, path, diff }
                    if state.selected_sha() == Some(sha.as_str()) && path == selected_path =>
                {
                    Some(diff)
                }
                _ => None,
            }
        } else {
            self.commit_diff.as_ref()
        }
    }

    // ---- drawing ----

    /// Renders the detail pane for the activated commit, or `None` when none is open.
    pub(super) fn render(
        &self,
        theme: &Arc<Theme>,
        code: &Code,
        state: &ProjectCommitsState,
        cx: &mut Context<ProjectView>,
    ) -> Option<Div> {
        let row = state.selected_commit().filter(|_| state.detail_open())?;
        let s = &theme.sizes;
        let c = &theme.colors;
        let features = no_ligatures();

        let top_bar = self.render_top_bar(theme, code, row, cx);
        let summary = self.render_summary(theme, code, row);
        let content = self.render_body(theme, code, state, cx);

        Some(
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
                .child(top_bar)
                .child(summary)
                .child(content)
                .text_size(px(s.text_label)),
        )
    }

    fn render_top_bar(
        &self,
        theme: &Arc<Theme>,
        code: &Code,
        row: &CommitRow,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let mut sha_font = code.font.clone();
        sha_font.features = no_ligatures();
        let full_sha = row.sha().to_owned();
        div()
            .flex_none()
            .h(px(s.bar_height))
            .px(px(s.pad))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line_soft))
            .text_size(px(s.text_small))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(
                        div()
                            .id("commit-detail-sha")
                            .flex_none()
                            .font(sha_font.clone())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .cursor_pointer()
                            .hover(|style| style.text_color(hsla(c.accent)))
                            .tooltip(tip(full_sha.clone().into(), theme.clone(), sha_font))
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.focus(window, cx);
                                cx.write_clipboard(
                                    gpui::ClipboardKind::Standard,
                                    ClipboardItem::new_string(full_sha.clone()),
                                );
                            }))
                            .child(row.short_sha().to_owned()),
                    )
                    .when(row.is_merge(), |el| {
                        el.child(
                            div()
                                .flex_none()
                                .px(px(s.tiny))
                                .rounded(px(theme.radii.row))
                                .bg(hsla(c.raised))
                                .text_color(hsla(c.muted))
                                .child(labels::merge()),
                        )
                    })
                    .children(
                        publish_label(row.publish)
                            .map(|label| div().flex_none().text_color(hsla(c.warn)).child(label)),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .gap(px(s.pad_small))
                    .child(revert_button(theme, "commit-detail-revert", row.sha(), cx))
                    .child(
                        button(theme, "commit-detail-close", labels::close(), false).on_click(
                            cx.listener(|view, _, window, cx| {
                                view.focus(window, cx);
                                view.commits.clear_selection(cx);
                            }),
                        ),
                    ),
            )
    }

    fn render_summary(&self, theme: &Theme, code: &Code, row: &CommitRow) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let now = Utc::now().timestamp();
        let age = relative_age((now - row.author_time()).max(0));

        let mut meta = Vec::new();
        if let Some(attr) = attribution_label(&row.attribution) {
            meta.push(attr);
        }
        let author = row.author_name().trim();
        let email = row.author_email().trim();
        match (author.is_empty(), email.is_empty()) {
            (false, false) => meta.push(format!("{author} <{email}>")),
            (false, true) => meta.push(author.to_owned()),
            (true, false) => meta.push(email.to_owned()),
            (true, true) => {}
        }
        meta.push(age);

        let mut mono_font = code.font.clone();
        mono_font.features = no_ligatures();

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
                    .w_full()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.text))
                    .child(row.subject().to_owned()),
            )
            .children(original_subject_line(row).map(|original| {
                div()
                    .w_full()
                    .font(mono_font)
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(original.to_owned())
            }))
            .child(
                div()
                    .w_full()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(meta.join(" · ")),
            )
    }

    fn render_body(
        &self,
        theme: &Arc<Theme>,
        code: &Code,
        state: &ProjectCommitsState,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let message = |text: SharedString, color: Color| {
            div()
                .flex_none()
                .px(px(s.pad))
                .py(px(s.pad_small))
                .text_size(px(s.text_small))
                .text_color(hsla(color))
                .child(text)
        };
        let body = div().flex_1().min_w_0().min_h_0().flex().flex_col();
        match state.detail() {
            DetailState::Idle | DetailState::Loading { .. } => {
                body.child(message(labels::loading().into(), c.faint))
            }
            DetailState::Failed { error, .. } => body.child(message(error.clone().into(), c.warn)),
            DetailState::Ready(detail) => body
                .child(self.render_files(theme, detail, state.selected_file(), cx))
                .child(self.render_diff_section(theme, code, state, cx)),
        }
    }

    fn render_files(
        &self,
        theme: &Theme,
        detail: &CommitDetail,
        selected_file: Option<&PathBuf>,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let header = div()
            .flex_none()
            .px(px(s.pad))
            .py(px(s.tiny))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .text_size(px(s.text_small))
            .child(
                div()
                    .text_color(hsla(c.muted))
                    .child(labels::files_count(detail.files.len())),
            )
            .when(selected_file.is_some(), |el| {
                el.child(
                    button(theme, "commit-detail-all-files", labels::all_files(), false).on_click(
                        cx.listener(|view, _, window, cx| {
                            view.focus(window, cx);
                            view.commits.select_file(None, cx);
                        }),
                    ),
                )
            });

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
                .id("commit-detail-files")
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
        file: &CommitFile,
        selected: bool,
        cx: &mut Context<ProjectView>,
    ) -> AnyElement {
        let s = &theme.sizes;
        let c = &theme.colors;
        let (code, status_color) = file_status_badge(file.status, theme);
        let display_path = match &file.old_path {
            Some(old) => format!(
                "{} → {}",
                old.to_string_lossy(),
                file.path.to_string_lossy()
            ),
            None => file.path.to_string_lossy().into_owned(),
        };
        let click_path = if selected {
            None
        } else {
            Some(file.path.clone())
        };
        let binary = is_binary_file(file);

        div()
            .id(("commit-detail-file", ix))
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
            .child(
                div()
                    .flex_none()
                    .w(px(s.icon))
                    .font_weight(FontWeight::BOLD)
                    .text_color(hsla(status_color))
                    .child(code),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(hsla(c.text))
                    .child(display_path),
            )
            .when(binary, |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_color(hsla(c.warn))
                        .child(labels::binary()),
                )
            })
            .when(!binary, |el| {
                el.children(file.added.filter(|&n| n > 0).map(|n| {
                    div()
                        .flex_none()
                        .text_color(hsla(c.diff_added))
                        .child(format!("+{n}"))
                }))
                .children(file.removed.filter(|&n| n > 0).map(|n| {
                    div()
                        .flex_none()
                        .text_color(hsla(c.diff_removed))
                        .child(format!("-{n}"))
                }))
            })
            .on_click(cx.listener(move |view, _, window, cx| {
                view.focus(window, cx);
                view.commits.select_file(click_path.clone(), cx);
            }))
            .into_any_element()
    }

    fn render_diff_section(
        &self,
        theme: &Arc<Theme>,
        code: &Code,
        state: &ProjectCommitsState,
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

        if let Some(selected_path) = state.selected_file() {
            match &self.file_diff {
                FileDiffState::Loading { sha, path }
                    if state.selected_sha() == Some(sha.as_str()) && path == selected_path =>
                {
                    return container.child(notice(labels::loading_file().into(), c.faint));
                }
                FileDiffState::Binary { sha, path }
                    if state.selected_sha() == Some(sha.as_str()) && path == selected_path =>
                {
                    return container.child(notice(labels::binary_notice().into(), c.warn));
                }
                FileDiffState::Failed { sha, path, error }
                    if state.selected_sha() == Some(sha.as_str()) && path == selected_path =>
                {
                    return container.child(notice(error.clone().into(), c.warn));
                }
                FileDiffState::Ready { sha, path, .. }
                    if state.selected_sha() == Some(sha.as_str()) && path == selected_path => {}
                _ => {
                    return container.child(notice(labels::loading_file().into(), c.faint));
                }
            }
        }

        let Some(parsed) = self.active_diff(state) else {
            return container.child(notice(labels::empty_diff().into(), c.faint));
        };

        let truncated_banner = parsed.truncated.then(|| {
            let limit = project_file::human_bytes(state.max_diff_bytes() as u64);
            render_truncated_banner(theme, labels::truncated(&limit))
        });

        if parsed.lines.is_empty() {
            return container
                .children(truncated_banner)
                .child(notice(labels::empty_diff().into(), c.faint));
        }

        let mut font = code.font.clone();
        font.features = no_ligatures();
        let theme = theme.clone();
        let line_count = parsed.lines.len();
        let list = uniform_list(
            "commit-detail-diff",
            line_count,
            cx.processor(move |view, range, _, _| {
                view.commits.diff_rows(&theme, &view.code, range)
            }),
        )
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .track_scroll(&self.diff_scroll)
        .flex_1()
        .min_h_0()
        .w_full()
        .font(font)
        .text_size(px(DIFF_TEXT_SIZE));

        container.children(truncated_banner).child(list)
    }

    /// Renders `range` of lines from the active parsed diff for the virtualized diff list.
    pub(super) fn diff_rows(
        &self,
        theme: &Theme,
        code: &Code,
        state: &ProjectCommitsState,
        range: Range<usize>,
    ) -> Vec<AnyElement> {
        let Some(parsed) = self.active_diff(state) else {
            return Vec::new();
        };
        render_diff_rows(theme, code, parsed, range, "commit-diff-line")
    }
}

/// Renders the warning banner shown when a diff was capped at its byte limit.
pub(super) fn render_truncated_banner(theme: &Theme, message: String) -> Div {
    let s = &theme.sizes;
    let c = &theme.colors;
    div()
        .flex_none()
        .px(px(s.pad))
        .py(px(s.tiny))
        .bg(hsla(c.warn.fade(0.12)))
        .border_b_1()
        .border_color(hsla(c.line_soft))
        .text_size(px(s.text_small))
        .text_color(hsla(c.warn))
        .child(message)
}

/// Renders `range` of lines from `parsed` for a virtualized unified-diff list.
pub(super) fn render_diff_rows(
    theme: &Theme,
    code: &Code,
    parsed: &ParsedDiff,
    range: Range<usize>,
    id_prefix: &'static str,
) -> Vec<AnyElement> {
    let c = &theme.colors;
    let cell = code.cell;
    let row_w = 46. + parsed.max_cols as f32 * cell.width;

    range
        .filter_map(|ix| parsed.lines.get(ix).map(|line| (ix, line)))
        .map(|(ix, line)| {
            let (fg, bg, bold) = match line.kind {
                DiffLineKind::Added => (c.diff_added, Some(c.diff_added.alpha(0.10)), false),
                DiffLineKind::Removed => (c.diff_removed, Some(c.diff_removed.alpha(0.10)), false),
                DiffLineKind::HunkHeader => (c.accent, Some(c.accent.fade(0.08)), false),
                DiffLineKind::FileHeader => (c.muted, None, true),
                DiffLineKind::Binary => (c.warn, Some(c.warn.fade(0.10)), false),
                DiffLineKind::Context => (c.text, None, false),
            };
            div()
                .id((id_prefix, ix))
                .flex()
                .flex_none()
                .items_center()
                .min_h(px(24.))
                .h(px(cell.height + 2.))
                .min_w_full()
                .w(px(row_w))
                .px(px(5.))
                .py(px(1.))
                .whitespace_nowrap()
                .text_color(hsla(fg))
                .when_some(bg, |el, bg| el.bg(hsla(bg)))
                .when(bold, |el| el.font_weight(FontWeight::SEMIBOLD))
                .child(crate::views::widgets::diff_number(theme, ix))
                .child(line.text.clone())
                .into_any_element()
        })
        .collect()
}

/// True when git reported no text line counts (`-\t-` in `--numstat`), which indicates a binary
/// file.
fn is_binary_file(file: &CommitFile) -> bool {
    file.added.is_none() && file.removed.is_none()
}

fn file_status_badge(status: FileStatus, theme: &Theme) -> (&'static str, Color) {
    let c = &theme.colors;
    match status {
        FileStatus::Added => ("A", c.diff_added),
        FileStatus::Modified => ("M", c.muted),
        FileStatus::Deleted => ("D", c.diff_removed),
        FileStatus::Renamed => ("R", c.accent),
        FileStatus::Copied => ("C", c.accent),
        FileStatus::TypeChanged => ("T", c.warn),
        FileStatus::Unmerged => ("U", c.warn),
        FileStatus::Untracked => ("?", c.faint),
        FileStatus::Unknown => ("?", c.faint),
    }
}

pub(super) fn parse_diff(diff: &DiffText) -> ParsedDiff {
    let mut lines = Vec::new();
    let mut max_cols = 0usize;
    for raw in diff.text.lines() {
        let kind = classify_diff_line(raw);
        let (display, cols) = format_diff_line(raw);
        max_cols = max_cols.max(cols);
        lines.push(DiffLine {
            kind,
            text: display.into(),
        });
    }
    ParsedDiff {
        lines,
        max_cols,
        truncated: diff.truncated,
    }
}

fn classify_diff_line(line: &str) -> DiffLineKind {
    if (line.starts_with("Binary files ") && line.ends_with(" differ"))
        || line == "GIT binary patch"
    {
        DiffLineKind::Binary
    } else if line.starts_with("diff --git ")
        || line.starts_with("diff --cc ")
        || line.starts_with("diff --combined ")
        || line.starts_with("index ")
        || line.starts_with("--- ")
        || line.starts_with("+++ ")
        || line.starts_with("new file mode ")
        || line.starts_with("deleted file mode ")
        || line.starts_with("old mode ")
        || line.starts_with("new mode ")
        || line.starts_with("rename from ")
        || line.starts_with("rename to ")
        || line.starts_with("copy from ")
        || line.starts_with("copy to ")
        || line.starts_with("similarity index ")
        || line.starts_with("dissimilarity index ")
    {
        DiffLineKind::FileHeader
    } else if line.starts_with("@@") {
        DiffLineKind::HunkHeader
    } else if line.starts_with('+') {
        DiffLineKind::Added
    } else if line.starts_with('-') {
        DiffLineKind::Removed
    } else {
        DiffLineKind::Context
    }
}

/// Expands tabs to 4 spaces and caps very long lines so GPUI text shaping stays bounded.
fn format_diff_line(raw: &str) -> (String, usize) {
    let mut out = String::with_capacity(raw.len().min(MAX_LINE_CHARS));
    let mut cols = 0usize;
    for ch in raw.chars() {
        if ch == '\r' {
            continue;
        }
        let step = if ch == '\t' { 4 } else { 1 };
        if cols + step > MAX_LINE_CHARS {
            out.push('…');
            cols += 1;
            break;
        }
        if ch == '\t' {
            out.push_str("    ");
        } else {
            out.push(ch);
        }
        cols += step;
    }
    (out, cols)
}

/// Secondary Git subject line shown under the commit title only when the title was resolved to a
/// different recorded task title.
fn original_subject_line(row: &CommitRow) -> Option<&str> {
    row.has_resolved_subject().then(|| row.original_subject())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::project_commits::{CommitAttribution, PublishStatus};
    use roomia_core::{
        attribution::{FactsSource, JobFacts, JobMark, Origin},
        project_git::CommitSummary,
    };

    fn make_row(subject: &str, origin: Origin, facts: Option<&JobFacts>) -> CommitRow {
        CommitRow {
            summary: CommitSummary {
                sha: "1234567890abcdef1234567890abcdef12345678".into(),
                parents: vec![],
                author_name: "Roomia".into(),
                author_email: "roomia@localhost".into(),
                author_time: 1_000,
                subject: subject.into(),
                trailers: vec![],
            },
            attribution: CommitAttribution::from_job_facts(origin, facts),
            publish: PublishStatus::Published,
        }
    }

    #[test]
    fn original_subject_line_only_appears_when_title_differs_from_git_subject() {
        let verified = JobFacts {
            id: "ab12c".into(),
            room: PathBuf::from("/room"),
            source: FactsSource::Record {
                path: PathBuf::from("/room/jobs/ab12c.json"),
            },
            agent: Some("claude2".into()),
            account: None,
            model: None,
            effort: None,
            role: None,
            task: Some("Fix the parser.".into()),
            status: Some("done".into()),
            started: None,
            finished: None,
        };
        let missing = JobFacts {
            id: "xy98z".into(),
            room: PathBuf::from("/room"),
            source: FactsSource::Missing,
            agent: None,
            account: None,
            model: None,
            effort: None,
            role: None,
            task: None,
            status: None,
            started: None,
            finished: None,
        };

        let resolved = make_row(
            "Merge roomia chair job ab12c",
            Origin::Job {
                id: "ab12c".into(),
                mark: JobMark::MergeSubject,
                merge: true,
                merged_by: None,
                agent: None,
                model: None,
            },
            Some(&verified),
        );
        assert_eq!(resolved.subject(), "Fix the parser.");
        assert_eq!(
            original_subject_line(&resolved),
            Some("Merge roomia chair job ab12c")
        );

        let genuine = make_row(
            "Fix the lexer",
            Origin::Job {
                id: "ab12c".into(),
                mark: JobMark::Trailer,
                merge: false,
                merged_by: None,
                agent: None,
                model: None,
            },
            Some(&verified),
        );
        assert_eq!(genuine.subject(), "Fix the lexer");
        assert_eq!(original_subject_line(&genuine), None);

        let unknown = make_row(
            "Roomia chair job xy98z",
            Origin::Job {
                id: "xy98z".into(),
                mark: JobMark::Subject,
                merge: false,
                merged_by: None,
                agent: None,
                model: None,
            },
            Some(&missing),
        );
        assert_eq!(unknown.subject(), "Roomia chair job xy98z");
        assert_eq!(original_subject_line(&unknown), None);

        let mismatched = make_row(
            "Roomia chair job cd34e",
            Origin::Job {
                id: "ab12c".into(),
                mark: JobMark::Trailer,
                merge: false,
                merged_by: None,
                agent: None,
                model: None,
            },
            Some(&verified),
        );
        assert_eq!(mismatched.subject(), "Roomia chair job cd34e");
        assert_eq!(original_subject_line(&mismatched), None);
    }
}

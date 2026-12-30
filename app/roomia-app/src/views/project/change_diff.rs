//! Diff pane for the Project tab's Changes sub-tab: shows the exact staged or working-copy diff
//! of the selected change. Git reads run off-thread with bounded output, stale results are dropped
//! when the selection changes, and diff parsing/rendering is shared with `commit_detail`.

use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use gpui::{
    AnyElement, Context, Div, FontWeight, ListHorizontalSizingBehavior, ParentElement,
    SharedString, Styled, Task, UniformListScrollHandle, div, prelude::*, px, uniform_list,
};
use roomia_core::project_git::{self, DEFAULT_MAX_DIFF_BYTES, DiffScope, DiffText};

use super::{
    ProjectView,
    changes::{display_path, section_meta, status_badge},
    commit_detail::{ParsedDiff, parse_diff, render_diff_rows, render_truncated_banner},
    commits::no_ligatures,
    file_view::Code,
    words,
};
use crate::{
    state::{
        project_changes::{ChangeKind, ChangeRow},
        project_file,
    },
    theme::{Color, Theme},
    views::widgets::{button, hsla, pill},
};

mod labels {
    use roomia_i18n::t;

    pub fn binary_notice() -> &'static str {
        t("changes.diff_binary", "Binary file — diff not shown.")
    }
    pub fn close() -> &'static str {
        t("changes.diff_close", "Close")
    }
    pub fn empty_diff() -> &'static str {
        t("changes.diff_empty", "No text diff to display.")
    }
    pub fn loading() -> &'static str {
        t("changes.diff_loading", "Loading diff…")
    }
    pub fn truncated(limit: &str) -> String {
        t("changes.diff_truncated", "Diff truncated at {limit}.").replace("{limit}", limit)
    }
}

/// Identity of a selected working-tree change, distinguishing staged vs unstaged entries of the
/// same path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ChangeKey {
    kind: ChangeKind,
    path: PathBuf,
    old_path: Option<PathBuf>,
}

impl ChangeKey {
    pub(super) fn from_row(row: &ChangeRow) -> Self {
        Self {
            kind: row.kind,
            path: row.change.path.clone(),
            old_path: row.change.old_path.clone(),
        }
    }
}

/// Maps a change row's kind to the exact git diff scope (staged index vs working copy).
fn diff_scope(kind: ChangeKind) -> DiffScope {
    match kind {
        ChangeKind::Staged
        | ChangeKind::Renamed(DiffScope::Staged)
        | ChangeKind::Deleted(DiffScope::Staged) => DiffScope::Staged,
        ChangeKind::Unstaged
        | ChangeKind::Renamed(DiffScope::Unstaged)
        | ChangeKind::Deleted(DiffScope::Unstaged)
        | ChangeKind::Untracked
        | ChangeKind::Conflicted => DiffScope::Unstaged,
    }
}

#[derive(Default)]
enum ChangeDiffState {
    #[default]
    Idle,
    Loading {
        key: ChangeKey,
    },
    Binary {
        key: ChangeKey,
    },
    Ready {
        key: ChangeKey,
        diff: ParsedDiff,
    },
    Failed {
        key: ChangeKey,
        error: String,
    },
}

/// Controller and cached render state for the selected change's diff pane.
pub(super) struct ChangeDiffPane {
    /// In-flight off-thread `project_git::working_diff` read. Dropping cancels it.
    task: Option<Task<()>>,
    generation: u64,
    max_diff_bytes: usize,
    state: ChangeDiffState,
    scroll: UniformListScrollHandle,
}

impl Default for ChangeDiffPane {
    fn default() -> Self {
        Self {
            task: None,
            generation: 0,
            max_diff_bytes: DEFAULT_MAX_DIFF_BYTES,
            state: ChangeDiffState::Idle,
            scroll: UniformListScrollHandle::new(),
        }
    }
}

impl ChangeDiffPane {
    /// Drops any in-flight read and cached diff data (e.g. when clearing selection or switching
    /// workspaces).
    pub(super) fn reset(&mut self) {
        self.task = None;
        self.generation = self.generation.wrapping_add(1);
        self.state = ChangeDiffState::Idle;
        self.scroll = UniformListScrollHandle::new();
    }

    /// Cancels any in-flight read when the Changes sub-tab leaves the screen.
    pub(super) fn cancel_tasks(&mut self) {
        self.task = None;
        self.generation = self.generation.wrapping_add(1);
        if matches!(self.state, ChangeDiffState::Loading { .. }) {
            self.state = ChangeDiffState::Idle;
        }
    }

    /// Starts loading the bounded diff for `selected` off-thread, superseding any earlier read.
    pub(super) fn load_selected(
        &mut self,
        root: Option<&Path>,
        selected: Option<&ChangeRow>,
        cx: &mut Context<ProjectView>,
    ) {
        let Some(row) = selected else {
            self.reset();
            return;
        };
        let Some(root) = root.map(Path::to_owned) else {
            self.reset();
            return;
        };
        let key = ChangeKey::from_row(row);
        let scope = diff_scope(row.kind);
        let path = row.change.path.clone();
        let max_bytes = self.max_diff_bytes;
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.state = ChangeDiffState::Loading { key: key.clone() };
        self.scroll = UniformListScrollHandle::new();

        self.task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    if !root.is_dir() {
                        return Err(words::workspace_unavailable().to_owned());
                    }
                    project_git::working_diff(&root, scope, Some(&path), max_bytes)
                        .map_err(|error| format!("{error:#}"))
                })
                .await;
            this.update(cx, |view, cx| {
                view.changes.diff_loaded(generation, &key, result);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Applies an off-thread `working_diff` result only if its generation and selection still
    /// match; stale results are dropped.
    pub(super) fn apply_loaded(
        &mut self,
        generation: u64,
        key: &ChangeKey,
        current: Option<&ChangeRow>,
        result: Result<DiffText, String>,
    ) -> bool {
        if generation != self.generation || current.map(ChangeKey::from_row).as_ref() != Some(key) {
            return false;
        }
        self.task = None;
        self.state = match result {
            Ok(diff) => {
                let parsed = parse_diff(&diff);
                if parsed.is_binary_only() {
                    ChangeDiffState::Binary { key: key.clone() }
                } else {
                    ChangeDiffState::Ready {
                        key: key.clone(),
                        diff: parsed,
                    }
                }
            }
            Err(error) => ChangeDiffState::Failed {
                key: key.clone(),
                error,
            },
        };
        self.scroll = UniformListScrollHandle::new();
        true
    }

    fn active_diff(&self, row: &ChangeRow) -> Option<&ParsedDiff> {
        let current = ChangeKey::from_row(row);
        match &self.state {
            ChangeDiffState::Ready { key, diff } if *key == current => Some(diff),
            _ => None,
        }
    }

    /// Renders `range` of lines from the active parsed diff for the virtualized diff list.
    pub(super) fn diff_rows(
        &self,
        theme: &Theme,
        code: &Code,
        selected: Option<&ChangeRow>,
        range: Range<usize>,
    ) -> Vec<AnyElement> {
        let Some(parsed) = selected.and_then(|row| self.active_diff(row)) else {
            return Vec::new();
        };
        render_diff_rows(theme, code, parsed, range, "change-diff-line")
    }

    // ---- drawing ----

    /// Renders the diff pane for the selected change, or `None` when no change is selected.
    pub(super) fn render(
        &self,
        theme: &Arc<Theme>,
        code: &Code,
        selected: Option<&ChangeRow>,
        cx: &mut Context<ProjectView>,
    ) -> Option<Div> {
        let row = selected?;
        let s = &theme.sizes;
        let c = &theme.colors;
        let features = no_ligatures();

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
                .text_size(px(s.text_label))
                .child(self.render_header(theme, row, cx))
                .child(self.render_body(theme, code, row, cx)),
        )
    }

    fn render_header(&self, theme: &Theme, row: &ChangeRow, cx: &mut Context<ProjectView>) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let (section_title, section_color) = section_meta(row.kind.section(), theme);
        let (badge_label, badge_color) = status_badge(row, theme);
        let path_text = display_path(row);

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
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .child(pill(theme, section_title, section_color, c.raised))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .child(path_text),
                    )
                    .child(pill(theme, badge_label, badge_color, c.raised))
                    .when_some(row.change.added, |el, count| {
                        el.child(
                            div()
                                .flex_none()
                                .text_color(hsla(c.diff_added))
                                .child(format!("+{count}")),
                        )
                    })
                    .when_some(row.change.removed, |el, count| {
                        el.child(
                            div()
                                .flex_none()
                                .text_color(hsla(c.diff_removed))
                                .child(format!("-{count}")),
                        )
                    }),
            )
            .child(
                button(theme, "change-diff-close", labels::close(), false).on_click(cx.listener(
                    |view, _, window, cx| {
                        view.focus(window, cx);
                        view.changes.clear_selection(cx);
                    },
                )),
            )
    }

    fn render_body(
        &self,
        theme: &Arc<Theme>,
        code: &Code,
        row: &ChangeRow,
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
        let current = ChangeKey::from_row(row);

        let parsed = match &self.state {
            ChangeDiffState::Loading { key } if *key == current => {
                return container.child(notice(labels::loading().into(), c.faint));
            }
            ChangeDiffState::Binary { key } if *key == current => {
                return container.child(notice(labels::binary_notice().into(), c.warn));
            }
            ChangeDiffState::Failed { key, error } if *key == current => {
                return container.child(notice(error.clone().into(), c.warn));
            }
            ChangeDiffState::Ready { key, diff } if *key == current => diff,
            _ => {
                return container.child(notice(labels::loading().into(), c.faint));
            }
        };

        let truncated_banner = parsed.truncated().then(|| {
            let limit = project_file::human_bytes(self.max_diff_bytes as u64);
            render_truncated_banner(theme, labels::truncated(&limit))
        });

        if parsed.is_empty() {
            return container
                .children(truncated_banner)
                .child(notice(labels::empty_diff().into(), c.faint));
        }

        let mut font = code.font.clone();
        font.features = no_ligatures();
        let font_size = theme.terminal.font_size;
        let theme = theme.clone();
        let list = uniform_list(
            "change-diff-lines",
            parsed.len(),
            cx.processor(move |view, range, _, _| {
                view.changes.diff_rows(&theme, &view.code, range)
            }),
        )
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .track_scroll(&self.scroll)
        .flex_1()
        .min_h_0()
        .w_full()
        .font(font)
        .text_size(px(font_size));

        container.children(truncated_banner).child(list)
    }
}

#[cfg(test)]
mod tests {
    use roomia_core::project_git::{FileStatus, WorkingChange};

    use super::*;

    fn row(kind: ChangeKind, path: &str, status: FileStatus) -> ChangeRow {
        ChangeRow {
            kind,
            change: WorkingChange {
                path: path.into(),
                old_path: None,
                status,
                added: Some(1),
                removed: Some(0),
            },
        }
    }

    #[test]
    fn maps_each_change_kind_to_exact_diff_scope() {
        assert_eq!(diff_scope(ChangeKind::Staged), DiffScope::Staged);
        assert_eq!(
            diff_scope(ChangeKind::Renamed(DiffScope::Staged)),
            DiffScope::Staged
        );
        assert_eq!(
            diff_scope(ChangeKind::Deleted(DiffScope::Staged)),
            DiffScope::Staged
        );
        assert_eq!(diff_scope(ChangeKind::Unstaged), DiffScope::Unstaged);
        assert_eq!(
            diff_scope(ChangeKind::Renamed(DiffScope::Unstaged)),
            DiffScope::Unstaged
        );
        assert_eq!(
            diff_scope(ChangeKind::Deleted(DiffScope::Unstaged)),
            DiffScope::Unstaged
        );
        assert_eq!(diff_scope(ChangeKind::Untracked), DiffScope::Unstaged);
        assert_eq!(diff_scope(ChangeKind::Conflicted), DiffScope::Unstaged);
    }

    #[test]
    fn drops_stale_results_when_selection_or_generation_changes() {
        let staged = row(ChangeKind::Staged, "a.rs", FileStatus::Modified);
        let unstaged = row(ChangeKind::Unstaged, "a.rs", FileStatus::Modified);
        let staged_key = ChangeKey::from_row(&staged);
        let unstaged_key = ChangeKey::from_row(&unstaged);

        let mut pane = ChangeDiffPane {
            generation: 2,
            ..Default::default()
        };

        // Wrong generation is dropped.
        assert!(!pane.apply_loaded(
            1,
            &staged_key,
            Some(&staged),
            Ok(DiffText {
                text: "+stale\n".into(),
                truncated: false,
            }),
        ));
        assert!(pane.active_diff(&staged).is_none());

        // Same path in a different scope is dropped.
        assert!(!pane.apply_loaded(
            2,
            &staged_key,
            Some(&unstaged),
            Ok(DiffText {
                text: "+wrong scope\n".into(),
                truncated: false,
            }),
        ));
        assert!(pane.active_diff(&unstaged).is_none());

        // Matching generation and key is applied, preserving truncation flag.
        assert!(pane.apply_loaded(
            2,
            &unstaged_key,
            Some(&unstaged),
            Ok(DiffText {
                text: "@@ -1 +1 @@\n+fresh\n".into(),
                truncated: true,
            }),
        ));
        let parsed = pane.active_diff(&unstaged).expect("diff applied");
        assert!(parsed.truncated());
        assert_eq!(parsed.len(), 2);
    }
}

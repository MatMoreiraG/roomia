//! The Project tab's Changes sub-tab: staged, unstaged, and conflicted working-tree changes
//! with per-file checkboxes and file/line totals. Git reads run off-thread and stale results
//! are dropped through `state::project_changes::ProjectChanges`.

use std::{
    ops::Range,
    path::{Path, PathBuf},
};

use gpui::Keystroke;
use roomia_core::project_git::{self, DiffText, FileStatus};

use super::{change_diff::ChangeDiffPane, commit_form::CommitForm, *};
use crate::{
    state::project_changes::{
        self as state, ChangeKey, ChangeKind, ChangeListItem, ChangeRow, ChangeSection,
    },
    theme::{Color, Theme},
    views::widgets::quiet_button,
};

/// Rows moved by Page Up and Page Down.
const PAGE_STEP: usize = 10;
/// Height of a section header or file row, the 8px between rows included.
const ROW_HEIGHT: f32 = 28.;

/// What the line above the changed-files card says.
#[derive(Debug, PartialEq, Eq)]
enum Heading {
    Changed(usize),
    Clean,
    Loading,
    /// Nothing is known yet, or the read failed and the error says so.
    Blank,
}

fn heading(files: usize, loaded: bool, reading: bool, failed: bool) -> Heading {
    if files > 0 {
        Heading::Changed(files)
    } else if failed {
        Heading::Blank
    } else if loaded {
        Heading::Clean
    } else if reading {
        Heading::Loading
    } else {
        Heading::Blank
    }
}

mod labels {
    use roomia_i18n::t;

    pub fn badge_added() -> &'static str {
        t("changes.badge_added", "added")
    }
    pub fn badge_conflicted() -> &'static str {
        t("changes.badge_conflicted", "conflicted")
    }
    pub fn badge_copied() -> &'static str {
        t("changes.badge_copied", "copied")
    }
    pub fn badge_deleted() -> &'static str {
        t("changes.badge_deleted", "deleted")
    }
    pub fn badge_modified() -> &'static str {
        t("changes.badge_modified", "modified")
    }
    pub fn badge_renamed() -> &'static str {
        t("changes.badge_renamed", "renamed")
    }
    pub fn badge_type_changed() -> &'static str {
        t("changes.badge_type_changed", "type changed")
    }
    pub fn badge_untracked() -> &'static str {
        t("changes.badge_untracked", "untracked")
    }
    pub fn empty() -> &'static str {
        t("changes.empty", "Nothing to commit")
    }
    pub fn files(count: usize) -> String {
        if count == 1 {
            t("changes.files_one", "1 file changed").to_owned()
        } else {
            t("changes.files_many", "{count} files changed").replace("{count}", &count.to_string())
        }
    }
    pub fn loading() -> &'static str {
        t("changes.loading", "Loading changes…")
    }
    pub fn refresh() -> &'static str {
        t("changes.refresh", "Refresh")
    }
    pub fn refreshing() -> &'static str {
        t("changes.refreshing", "Refreshing…")
    }
    pub fn section_conflicted() -> &'static str {
        t("changes.section_conflicted", "Conflicted")
    }
    pub fn section_staged() -> &'static str {
        t("changes.section_staged", "Staged")
    }
    pub fn section_unstaged() -> &'static str {
        t("changes.section_unstaged", "Unstaged")
    }
    pub fn select_all() -> &'static str {
        t("changes.select_all", "Select all")
    }
    pub fn selected(count: usize) -> String {
        if count == 1 {
            t("changes.selected_one", "1 selected").to_owned()
        } else {
            t("changes.selected_many", "{count} selected").replace("{count}", &count.to_string())
        }
    }
}

/// Controller of the Changes sub-tab: working-tree state, scroll handle, off-thread read, and
/// the selected change's diff pane.
pub(super) struct ProjectChanges {
    root: Option<PathBuf>,
    shown: bool,
    state: state::ProjectChanges,
    items: Vec<ChangeListItem>,
    error: Option<String>,
    scroll: UniformListScrollHandle,
    /// In-flight off-thread git read. Dropping the task cancels it.
    read_task: Option<Task<()>>,
    /// The selected change's staged or working-copy diff pane.
    diff: ChangeDiffPane,
    /// Commit message box, preview modal, and guarded commit flow.
    pub(super) commit: CommitForm,
}

impl ProjectChanges {
    #[cfg(feature = "snapshots")]
    pub(super) fn is_ready(&self) -> bool {
        self.read_task.is_none()
    }

    pub(super) fn new(cx: &mut Context<ProjectView>) -> Self {
        Self {
            root: None,
            shown: false,
            state: state::ProjectChanges::default(),
            items: Vec::new(),
            error: None,
            scroll: UniformListScrollHandle::new(),
            read_task: None,
            diff: ChangeDiffPane::default(),
            commit: CommitForm::new(cx),
        }
    }
    /// `root` is the room's workspace once known, `shown` whether the sub-tab is on screen.
    /// Opening the sub-tab refreshes changes; another workspace starts over.
    pub(super) fn sync(&mut self, root: Option<&Path>, shown: bool, cx: &mut Context<ProjectView>) {
        let changed = self.root.as_deref() != root;
        if changed {
            self.root = root.map(Path::to_owned);
            self.state.reset();
            self.items.clear();
            self.error = None;
            self.read_task = None;
            self.diff.reset();
            self.commit.reset();
            self.scroll = UniformListScrollHandle::new();
        }
        let on_screen = shown && root.is_some();
        let opened = on_screen && (changed || !self.shown);
        self.shown = on_screen;
        if !on_screen {
            self.read_task = None;
            self.diff.cancel_tasks();
            self.commit.on_hide();
        } else if opened {
            self.refresh(cx);
        }
    }

    /// Reads working-tree changes off-thread. Starting a new refresh supersedes any earlier read.
    pub(super) fn refresh(&mut self, cx: &mut Context<ProjectView>) {
        let Some(root) = self.root.clone() else {
            return;
        };
        let generation = self.state.begin_refresh();
        self.read_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    if !root.is_dir() {
                        return Err(words::workspace_unavailable().to_owned());
                    }
                    project_git::working_changes(&root).map_err(|error| format!("{error:#}"))
                })
                .await;
            this.update(cx, |view, cx| {
                if !view.changes.state.is_current(generation) {
                    return;
                }
                view.changes.read_task = None;
                match result {
                    Ok(changes) => {
                        view.changes.error = None;
                        if view.changes.state.apply_refresh(generation, changes) {
                            view.changes.items = view.changes.state.list_items();
                            view.changes.reveal_selection();
                            view.changes.reload_selected_diff(cx);
                        }
                    }
                    Err(error) => {
                        view.changes.error = Some(error);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn reload_selected_diff(&mut self, cx: &mut Context<ProjectView>) {
        self.diff
            .load_selected(self.root.as_deref(), self.state.selected(), cx);
    }

    pub(super) fn diff_loaded(
        &mut self,
        generation: u64,
        key: &ChangeKey,
        result: Result<DiffText, String>,
    ) {
        self.diff
            .apply_loaded(generation, key, self.state.selected(), result);
    }

    pub(super) fn diff_rows(
        &self,
        theme: &Theme,
        code: &Code,
        range: Range<usize>,
    ) -> Vec<AnyElement> {
        self.diff
            .diff_rows(theme, code, self.state.selected(), range)
    }

    fn select_row(&mut self, row_ix: usize, cx: &mut Context<ProjectView>) {
        let before = self.state.selected().map(ChangeRow::key);
        self.state.select(row_ix);
        let after = self.state.selected().map(ChangeRow::key);
        if before != after {
            self.reload_selected_diff(cx);
        }
        cx.notify();
    }

    pub(super) fn clear_selection(&mut self, cx: &mut Context<ProjectView>) {
        if self.state.selected().is_some() {
            self.state.clear_selection();
            self.diff.reset();
            cx.notify();
        }
    }

    pub(super) fn start_commit_preview(
        &mut self,
        room_dir: PathBuf,
        cx: &mut Context<ProjectView>,
    ) {
        self.commit.start_preview(&self.state, room_dir, cx);
    }

    pub(super) fn start_commit_message_draft(
        &mut self,
        room_dir: PathBuf,
        cx: &mut Context<ProjectView>,
    ) {
        self.commit.start_draft(&self.state, room_dir, cx);
    }

    pub(super) fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Up/Down/Home/End/PageUp/PageDown move the highlight; Space toggles the highlighted row's
    /// checkbox; Escape clears the highlight (or closes the commit preview modal).
    pub(super) fn key(&mut self, stroke: &Keystroke, cx: &mut Context<ProjectView>) -> bool {
        if self.commit.is_modal_open() {
            if !stroke.modifiers.modified() && stroke.key == "escape" {
                self.commit.close_modal(cx);
            }
            return true;
        }
        if stroke.modifiers.modified() {
            return false;
        }
        let before = self.state.selected().map(ChangeRow::key);
        match stroke.key.as_str() {
            "up" => self.state.select_prev(),
            "down" => self.state.select_next(),
            "home" => self.state.select_first(),
            "end" => self.state.select_last(),
            "pageup" => self.state.select_page_up(PAGE_STEP),
            "pagedown" => self.state.select_page_down(PAGE_STEP),
            "space" => {
                if let Some(index) = self.state.selected_index() {
                    self.state.toggle_checked(index);
                }
            }
            "escape" => self.state.clear_selection(),
            _ => return false,
        }
        let after = self.state.selected().map(ChangeRow::key);
        if before != after {
            self.reload_selected_diff(cx);
        }
        self.reveal_selection();
        cx.notify();
        true
    }

    fn reveal_selection(&self) {
        let Some(selected) = self.state.selected_index() else {
            return;
        };
        if let Some(item_ix) = self
            .items
            .iter()
            .position(|item| *item == ChangeListItem::Row(selected))
        {
            self.scroll.scroll_to_item(item_ix, ScrollStrategy::Nearest);
        }
    }

    // ---- drawing ----

    pub(super) fn render(
        &self,
        theme: &Arc<Theme>,
        code: &Code,
        source: &ProjectSource,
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
        let pane = div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col();
        match source {
            ProjectSource::NoRoom => return pane.child(message(words::select_room().into())),
            ProjectSource::Loading => return pane.child(message(words::reading_room().into())),
            ProjectSource::Unavailable => {
                return pane.child(message(words::unavailable().into()));
            }
            ProjectSource::Workspace(_) => {}
        }

        // The card is as tall as its rows, and shrinks and scrolls when the pane is shorter.
        let card = (!self.items.is_empty()).then(|| {
            let rows_theme = theme.clone();
            let list = uniform_list(
                "project-changes",
                self.items.len(),
                cx.processor(move |view, range, _, cx| view.changes.rows(&rows_theme, range, cx)),
            )
            .track_scroll(&self.scroll)
            .h(px(self.items.len() as f32 * ROW_HEIGHT))
            .min_h_0()
            .w_full();
            div()
                .min_h_0()
                .flex()
                .flex_col()
                .overflow_hidden()
                .px(px(14.))
                .py(px(8.))
                .border_1()
                .border_color(hsla(c.line))
                .rounded(px(theme.radii.card))
                .child(list)
        });

        let diff_pane = self.diff.render(theme, code, self.state.selected(), cx);
        let list_pane = div()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(s.gap))
            .p(px(s.page_pad))
            .overflow_hidden()
            .map(|el| {
                if diff_pane.is_some() {
                    el.flex_none()
                        .w(relative(0.42))
                        .min_w(px(s.project_list_width))
                        .max_w(px(720.0))
                } else {
                    el.flex_1().min_w_0()
                }
            })
            .child(self.heading_bar(theme, cx))
            .children(self.error.clone().map(|error| {
                div()
                    .flex_none()
                    .text_color(hsla(c.warn))
                    .child(SharedString::from(error))
            }))
            .children(card)
            .children(self.commit.render_form(theme, &self.state, window, cx));

        pane.child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(list_pane)
                .children(diff_pane),
        )
        .children(self.commit.render_modal(theme, code, cx))
    }

    fn heading_bar(&self, theme: &Theme, cx: &mut Context<ProjectView>) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let totals = self.state.totals();
        let checked = self.state.checked_count();
        let has_rows = !self.state.rows().is_empty();
        let title = match heading(
            totals.files,
            self.state.loaded(),
            self.read_task.is_some(),
            self.error.is_some(),
        ) {
            Heading::Changed(files) => Some(labels::files(files)),
            Heading::Clean => Some(labels::empty().to_owned()),
            Heading::Loading => Some(labels::loading().to_owned()),
            Heading::Blank => None,
        };

        let select_all = has_rows.then(|| {
            div()
                .id("changes-select-all")
                .flex()
                .flex_none()
                .items_center()
                .gap(px(s.icon_gap))
                .text_size(px(s.text_small))
                .text_color(hsla(c.muted))
                .cursor_pointer()
                .on_click(cx.listener(|view, _, window, cx| {
                    view.focus(window, cx);
                    view.changes.state.toggle_all_checked();
                    cx.notify();
                }))
                .child(change_check(theme, self.state.all_checked_state()))
                .child(labels::select_all())
        });

        div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s.pad_small))
            .children(title.map(|title| {
                div()
                    .min_w_0()
                    .text_size(px(s.h1))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .child(title)
            }))
            .when(has_rows, |el| {
                el.child(
                    div()
                        .flex()
                        .gap(px(s.icon_gap))
                        .text_size(px(s.text_small))
                        .child(
                            div()
                                .text_color(hsla(c.diff_added))
                                .child(format!("+{}", totals.added)),
                        )
                        .child(
                            div()
                                .text_color(hsla(c.diff_removed))
                                .child(format!("-{}", totals.removed)),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_end()
                    .gap(px(s.pad_small))
                    .ml_auto()
                    .when(checked > 0, |el| {
                        el.child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.accent_2))
                                .child(labels::selected(checked)),
                        )
                    })
                    .children(select_all)
                    .child(
                        quiet_button(
                            theme,
                            "changes-refresh",
                            if self.read_task.is_some() {
                                labels::refreshing()
                            } else {
                                labels::refresh()
                            },
                        )
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.focus(window, cx);
                            view.changes.refresh(cx);
                        })),
                    ),
            )
    }

    fn rows(
        &self,
        theme: &Arc<Theme>,
        range: Range<usize>,
        cx: &mut Context<ProjectView>,
    ) -> Vec<AnyElement> {
        range
            .filter_map(|ix| self.items.get(ix).copied().map(|item| (ix, item)))
            .filter_map(|(ix, item)| match item {
                ChangeListItem::Header { section, count } => {
                    Some(self.section_row(theme, ix, section, count, cx))
                }
                ChangeListItem::Row(row_ix) => self
                    .state
                    .rows()
                    .get(row_ix)
                    .map(|row| self.change_row(theme, row_ix, row, cx)),
            })
            .collect()
    }

    fn section_row(
        &self,
        theme: &Theme,
        item_ix: usize,
        section: ChangeSection,
        count: usize,
        cx: &mut Context<ProjectView>,
    ) -> AnyElement {
        let s = &theme.sizes;
        let c = &theme.colors;
        let (title, color) = section_meta(section, theme);
        let row = div().id(("project-changes-section", item_ix));
        crate::views::widgets::pressable(row, theme, theme.radii.row)
            .w_full()
            .h(px(ROW_HEIGHT))
            .px(px(s.small))
            .flex()
            .items_center()
            .gap(px(12.))
            .child(change_check(
                theme,
                self.state.section_checked_state(section),
            ))
            .child(
                div()
                    .text_size(px(s.text_small))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(color))
                    .child(title),
            )
            .child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(count.to_string()),
            )
            .on_click(cx.listener(move |view, _, window, cx| {
                view.focus(window, cx);
                view.changes.state.toggle_section_checked(section);
                cx.notify();
            }))
            .into_any_element()
    }

    fn change_row(
        &self,
        theme: &Theme,
        row_ix: usize,
        row: &ChangeRow,
        cx: &mut Context<ProjectView>,
    ) -> AnyElement {
        let s = &theme.sizes;
        let c = &theme.colors;
        let is_selected = self.state.selected_index() == Some(row_ix);
        let is_checked = self.state.is_checked(row_ix);
        let (badge_label, badge_color) = status_badge(row, theme);
        let path_text = display_path(row);
        let added = row.change.added;
        let removed = row.change.removed;

        let line = div().id(("project-change-row", row_ix));
        crate::views::widgets::pressable(line, theme, theme.radii.row)
            .w_full()
            .h(px(ROW_HEIGHT))
            .px(px(s.small))
            .rounded(px(theme.radii.row))
            .flex()
            .items_center()
            .gap(px(12.))
            .whitespace_nowrap()
            .text_size(px(s.project_list_text))
            .when(is_selected, |el| selected_row(el, theme))
            .child(
                div()
                    .id(("project-change-check", row_ix))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(change_check(theme, Some(is_checked)))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.focus(window, cx);
                        view.changes.state.toggle_checked(row_ix);
                        view.changes.select_row(row_ix, cx);
                        cx.stop_propagation();
                    })),
            )
            .child(icon(Icon::File, 14., c.muted))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(hsla(if is_selected || is_checked {
                        c.text
                    } else {
                        c.muted
                    }))
                    .child(path_text),
            )
            // A plain modification is what a row is taken to be; only other states are named.
            .when(!is_plain_change(row), |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_size(px(s.text_small))
                        .text_color(hsla(badge_color))
                        .child(badge_label),
                )
            })
            .when_some(added, |el, count| {
                el.child(
                    div()
                        .flex_none()
                        .font_weight(FontWeight::BOLD)
                        .text_color(hsla(c.diff_added))
                        .child(format!("+{count}")),
                )
            })
            .when_some(removed, |el, count| {
                el.child(
                    div()
                        .flex_none()
                        .font_weight(FontWeight::BOLD)
                        .text_color(hsla(c.diff_removed))
                        .child(format!("-{count}")),
                )
            })
            .on_click(cx.listener(move |view, _, window, cx| {
                view.focus(window, cx);
                view.changes.select_row(row_ix, cx);
            }))
            .into_any_element()
    }
}

/// The compact accent checkbox of the list; `None` is a partly ticked group.
fn change_check(theme: &Theme, state: Option<bool>) -> Div {
    let c = &theme.colors;
    let mark = theme.sizes.icon_small;
    let empty = state == Some(false);
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(mark + 2.))
        .rounded(px(theme.radii.input * 0.25))
        .border_1()
        .border_color(hsla(if empty { c.strong } else { c.accent_2 }))
        .bg(hsla(if state == Some(true) {
            c.accent_2
        } else {
            c.raised
        }))
        .when(state == Some(true), |el| {
            el.child(icon(Icon::Check, mark, c.base))
        })
        .when(state.is_none(), |el| {
            el.child(div().size(px(theme.sizes.tint_dot)).bg(hsla(c.accent_2)))
        })
}

/// A modified file with nothing else to say about it.
fn is_plain_change(row: &ChangeRow) -> bool {
    matches!(row.kind, ChangeKind::Staged | ChangeKind::Unstaged)
        && !matches!(
            row.change.status,
            FileStatus::Added | FileStatus::Copied | FileStatus::TypeChanged
        )
}

pub(super) fn section_meta(section: ChangeSection, theme: &Theme) -> (&'static str, Color) {
    let c = &theme.colors;
    match section {
        ChangeSection::Staged => (labels::section_staged(), c.good),
        ChangeSection::Unstaged => (labels::section_unstaged(), c.muted),
        ChangeSection::Conflicted => (labels::section_conflicted(), c.bad),
    }
}

pub(super) fn display_path(row: &ChangeRow) -> String {
    match &row.change.old_path {
        Some(old) => format!(
            "{} → {}",
            old.to_string_lossy(),
            row.change.path.to_string_lossy()
        ),
        None => row.change.path.to_string_lossy().into_owned(),
    }
}

pub(super) fn status_badge(row: &ChangeRow, theme: &Theme) -> (&'static str, Color) {
    let c = &theme.colors;
    match row.kind {
        ChangeKind::Renamed(_) => (labels::badge_renamed(), c.accent_2),
        ChangeKind::Deleted(_) => (labels::badge_deleted(), c.bad),
        ChangeKind::Conflicted => (labels::badge_conflicted(), c.bad),
        ChangeKind::Untracked => (labels::badge_untracked(), c.accent_3),
        ChangeKind::Staged | ChangeKind::Unstaged => match row.change.status {
            FileStatus::Added => (labels::badge_added(), c.good),
            FileStatus::Copied => (labels::badge_copied(), c.accent_2),
            FileStatus::TypeChanged => (labels::badge_type_changed(), c.warn),
            _ => (labels::badge_modified(), c.warn),
        },
    }
}

#[cfg(test)]
mod tests {
    use roomia_core::project_git::WorkingChange;

    use super::*;

    #[test]
    fn heading_counts_files_and_names_a_clean_tree_only_after_a_good_read() {
        assert_eq!(heading(3, true, true, true), Heading::Changed(3));
        assert_eq!(heading(0, true, false, false), Heading::Clean);
        assert_eq!(heading(0, true, true, false), Heading::Clean);
        assert_eq!(heading(0, false, true, false), Heading::Loading);
        assert_eq!(heading(0, true, false, true), Heading::Blank);
        assert_eq!(heading(0, false, false, false), Heading::Blank);
    }

    #[test]
    fn only_a_plain_modification_goes_without_a_status_word() {
        let row = |kind, status| ChangeRow {
            kind,
            change: WorkingChange {
                path: "a".into(),
                old_path: None,
                status,
                added: None,
                removed: None,
            },
        };
        assert!(is_plain_change(&row(
            ChangeKind::Staged,
            FileStatus::Modified
        )));
        assert!(!is_plain_change(&row(
            ChangeKind::Staged,
            FileStatus::Added
        )));
        assert!(!is_plain_change(&row(
            ChangeKind::Untracked,
            FileStatus::Untracked
        )));
        assert!(!is_plain_change(&row(
            ChangeKind::Conflicted,
            FileStatus::Unmerged
        )));
    }
}

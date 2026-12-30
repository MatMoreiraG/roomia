//! The Project tab's Changes sub-tab: staged, unstaged, and conflicted working-tree changes
//! with per-file checkboxes and file/line totals. Git reads run off-thread and stale results
//! are dropped through `state::project_changes::ProjectChanges`.

use std::{
    ops::Range,
    path::{Path, PathBuf},
};

use gpui::Keystroke;
use roomia_core::project_git::{self, DiffText, FileStatus};

use super::{
    change_diff::{ChangeDiffPane, ChangeKey},
    commit_form::CommitForm,
    *,
};
use crate::{
    state::project_changes::{self as state, ChangeKind, ChangeListItem, ChangeRow, ChangeSection},
    theme::{Color, Theme},
    views::room_menu::check_box,
};

/// Rows moved by Page Up and Page Down.
const PAGE_STEP: usize = 10;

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
        t("changes.empty", "Working tree is clean.")
    }
    pub fn files(count: usize) -> String {
        if count == 1 {
            t("changes.files_one", "1 file").to_owned()
        } else {
            t("changes.files_many", "{count} files").replace("{count}", &count.to_string())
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
        let selected = self.state.selected().cloned();
        self.diff
            .load_selected(self.root.as_deref(), selected.as_ref(), cx);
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
        let before = self.state.selected().map(ChangeKey::from_row);
        self.state.select(row_ix);
        let after = self.state.selected().map(ChangeKey::from_row);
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
        let before = self.state.selected().map(ChangeKey::from_row);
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
        let after = self.state.selected().map(ChangeKey::from_row);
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

        let body = if !self.items.is_empty() {
            let theme = theme.clone();
            uniform_list(
                "project-changes",
                self.items.len(),
                cx.processor(move |view, range, _, cx| view.changes.rows(&theme, range, cx)),
            )
            .track_scroll(&self.scroll)
            .flex_1()
            .min_h_0()
            .w_full()
            .px(px(s.pad_small))
            .py(px(s.tiny))
            .into_any_element()
        } else if self.read_task.is_some() {
            message(labels::loading().into()).into_any_element()
        } else if self.error.is_some() {
            div().into_any_element()
        } else if self.state.loaded() {
            message(labels::empty().into()).into_any_element()
        } else {
            div().into_any_element()
        };

        let diff_pane = self.diff.render(theme, code, self.state.selected(), cx);
        let list_pane = div()
            .min_h_0()
            .flex()
            .flex_col()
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
            .children(
                self.error
                    .clone()
                    .map(|error| message(error.into()).text_color(hsla(c.warn))),
            )
            .child(body)
            .children(self.commit.render_form(theme, &self.state, window, cx));

        pane.child(self.summary_bar(theme, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(list_pane)
                    .children(diff_pane),
            )
            .children(self.commit.render_modal(theme, code, cx))
    }

    fn summary_bar(&self, theme: &Theme, cx: &mut Context<ProjectView>) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let totals = self.state.totals();
        let checked = self.state.checked_count();
        let has_rows = !self.state.rows().is_empty();
        let sep = || div().flex_none().text_color(hsla(c.faint)).child("·");

        let select_all = div()
            .id("changes-select-all")
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .text_size(px(s.text_small))
            .text_color(hsla(if has_rows { c.text } else { c.faint }))
            .when(has_rows, |el| {
                el.cursor_pointer()
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.focus(window, cx);
                        view.changes.state.toggle_all_checked();
                        cx.notify();
                    }))
            })
            .child(check_box(theme, self.state.all_checked_state()))
            .child(labels::select_all());

        let stats = (self.state.loaded() || has_rows).then(|| {
            div()
                .flex()
                .items_center()
                .gap(px(s.icon_gap))
                .text_size(px(s.text_small))
                .child(
                    div()
                        .text_color(hsla(c.muted))
                        .child(labels::files(totals.files)),
                )
                .child(
                    div()
                        .text_color(hsla(c.diff_added))
                        .child(format!("+{}", totals.added)),
                )
                .child(
                    div()
                        .text_color(hsla(c.diff_removed))
                        .child(format!("-{}", totals.removed)),
                )
                .when(checked > 0, |el| {
                    el.child(sep()).child(
                        div()
                            .text_color(hsla(c.accent))
                            .child(labels::selected(checked)),
                    )
                })
        });

        div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line_soft))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .min_w_0()
                    .child(select_all)
                    .children(stats.map(|el| {
                        div()
                            .flex()
                            .items_center()
                            .gap(px(s.pad_small))
                            .child(sep())
                            .child(el)
                    })),
            )
            .child(
                button(
                    theme,
                    "changes-refresh",
                    if self.read_task.is_some() {
                        labels::refreshing()
                    } else {
                        labels::refresh()
                    },
                    false,
                )
                .on_click(cx.listener(|view, _, window, cx| {
                    view.focus(window, cx);
                    view.changes.refresh(cx);
                })),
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
        div()
            .id(("project-changes-section", item_ix))
            .w_full()
            .h(px(s.project_row_height))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .rounded(px(theme.radii.row))
            .cursor_pointer()
            .hover(|style| style.bg(hsla(c.hover)))
            .child(check_box(theme, self.state.section_checked_state(section)))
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

        div()
            .id(("project-change-row", row_ix))
            .w_full()
            .h(px(s.project_row_height))
            .px(px(s.pad_small))
            .pl(px(s.pad_small + s.icon))
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .whitespace_nowrap()
            .rounded(px(theme.radii.row))
            .text_size(px(s.project_list_text))
            .when(is_selected, |el| el.bg(hsla(c.raised)))
            .cursor_pointer()
            .hover(|style| style.bg(hsla(c.hover)))
            .child(
                div()
                    .id(("project-change-check", row_ix))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(check_box(theme, Some(is_checked)))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.focus(window, cx);
                        view.changes.state.toggle_checked(row_ix);
                        view.changes.select_row(row_ix, cx);
                        cx.stop_propagation();
                    })),
            )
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
            .child(pill(theme, badge_label, badge_color, c.raised))
            .when_some(added, |el, count| {
                el.child(
                    div()
                        .flex_none()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.diff_added))
                        .child(format!("+{count}")),
                )
            })
            .when_some(removed, |el, count| {
                el.child(
                    div()
                        .flex_none()
                        .text_size(px(s.text_small))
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

//! The Project pane owns its navigation and watcher. Only this entity is notified by a read.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fs,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use chrono::{DateTime, Utc};
use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, Div, Entity, EventEmitter, FocusHandle,
    Font, FontWeight, HighlightStyle, Hsla, ImageCache, ImageCacheError, ImageCacheItem,
    IntoElement, ListAlignment, ListHorizontalSizingBehavior, ListOffset, ListState, MouseButton,
    MouseDownEvent, MouseMoveEvent, ObjectFit, ParentElement, Render, RenderImage, Resource,
    ScrollStrategy, SharedString, Styled, StyledImage, StyledText, Task, UniformListScrollHandle,
    Window, canvas, div, img, list, point, prelude::*, px, relative, uniform_list,
};
use roomia_core::{
    attribution::{Attributor, JobFactsCache, Origin},
    blame::{
        BlameCancel, BlameCommit, BlameHunk, BlameMap, BlameOutcome, BlameRequest, GitBlame,
        blame_map,
    },
};
use roomia_term::element::{CellMetrics, terminal_font};

use super::{
    Presence,
    project_issues::ProjectIssues,
    project_preview::ProjectPreview,
    widgets::{Icon, button, hsla, icon, pill},
};

mod blame;
mod change_diff;
mod changes;
mod ci;
mod ci_actions;
mod ci_log;
mod claims;
mod commit_detail;
mod commit_form;
mod commit_message;
mod commits;
mod file_view;
mod header;
pub(super) mod issue_form;
mod keys;
mod listing;
pub(super) use listing::search_icon;
mod pull_actions;
mod pull_threads;
mod pulls;
mod remotes;
mod revert;
mod watch;
use blame::{BlameAttribution, BlameWork, blame_label, hunk_starts_at, relative_age};
pub(super) use claims::render_claims_panel;
use file_view::{Code, OpenImageCache, TokenWindow};
pub(super) use watch::git;
use watch::{ProjectRead, parent_dir};
pub(super) mod words;
use crate::{
    state::{
        editor,
        highlight::{Token, TokenClass, class_color},
        line_claims::{
            self, EvidenceStatus, LineClaim, LineClaimsLoad, LineClaimsState, LineEvidence,
        },
        line_input,
        open_external::{self, ProcessSpawner, Spawner},
        project::{Action, BlameState, Key, OpenFile, ProjectTab},
        project_file::{self, FileData, GoTo, GoToKey, ImageSlot, Limits, Loaded},
        project_issues::ProjectSub,
        project_repo::{ProjectRepoState, RepoStatus},
        project_tree::{self, Change, PathIndex},
    },
    theme::Theme,
};

pub(super) fn list_row(
    row: gpui::Stateful<Div>,
    theme: &Theme,
    selected: bool,
) -> gpui::Stateful<Div> {
    let c = &theme.colors;
    super::widgets::pressable(row, theme, 0.)
        .w_full()
        .flex()
        .px(px(theme.sizes.page_pad))
        .py(px(14.))
        .border_b_1()
        .border_color(hsla(c.line))
        .when(selected, |row| selected_row(row, theme))
}

fn selected_row(row: gpui::Stateful<Div>, theme: &Theme) -> gpui::Stateful<Div> {
    row.bg(hsla(theme.colors.wash)).shadow(vec![
        gpui::BoxShadow::new(px(theme.sizes.marker), px(0.), hsla(theme.colors.accent_2)).inset(),
    ])
}

fn detail_box(theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .border_1()
        .border_color(hsla(theme.colors.line))
        .rounded(px(theme.radii.card))
        .py(px(theme.sizes.pad))
        .px(px(theme.sizes.gap))
        .gap(px(theme.sizes.pad_small))
}

fn tree_list(theme: &Theme) -> ListState {
    // The height hint sizes the rows not measured yet.
    ListState::new(0, ListAlignment::Top, px(200.))
        .with_uniform_item_height(px(theme.sizes.project_row_height))
}

/// Where to scroll so row `ix` shows whole, from `top` (first row and the pixels of it above the
/// view) in a view `room` high. `None` when it already does, or before the first layout.
fn nearest_offset(
    heights: &[f32],
    top: (usize, f32),
    ix: usize,
    room: f32,
) -> Option<(usize, f32)> {
    if ix >= heights.len() || room <= 0. {
        return None;
    }
    if ix < top.0 || (ix == top.0 && top.1 > 0.) {
        return Some((ix, 0.));
    }
    let below: f32 = heights[top.0..=ix].iter().sum();
    if below - top.1 <= room {
        return None;
    }
    // The row's bottom goes to the view's bottom.
    let mut left = room;
    for row in (0..=ix).rev() {
        if heights[row] >= left {
            return Some((row, heights[row] - left));
        }
        left -= heights[row];
    }
    Some((0, 0.))
}

/// What the Project pane takes from the app's settings and hardware level.
pub(super) struct ProjectConfig {
    pub room: Option<PathBuf>,
    /// The room's name, as the sidebar shows it.
    pub title: String,
    pub every: Duration,
    pub file_cap: usize,
    /// `editor.command`, used when `project_editor` is empty.
    pub editor: String,
    /// `project_editor`; empty: `editor.command`, then [`editor::default_editor`].
    pub project_editor: String,
    pub limits: Limits,
}

/// Frame cost of this entity, for `ROOMIA_FRAME_STATS`: from the start of its render to the paint
/// of its last element (layout, row shaping and paint recording; not the GPU).
#[derive(Default)]
struct FrameLog {
    since: Option<Instant>,
    frames: u32,
    sum_ms: f32,
    worst_ms: f32,
}

impl FrameLog {
    /// One frame of `ms` ending at `now`. Returns a statistics line about once a second.
    fn record(&mut self, ms: f32, now: Instant, detail: &str) -> Option<String> {
        let since = *self.since.get_or_insert(now);
        self.frames += 1;
        self.sum_ms += ms;
        self.worst_ms = self.worst_ms.max(ms);
        if now.duration_since(since) < Duration::from_secs(1) {
            return None;
        }
        let line = format!(
            "project frames: {} in last second, mean {:.1} ms, worst {:.1} ms ({detail})",
            self.frames,
            self.sum_ms / self.frames as f32,
            self.worst_ms,
        );
        *self = Self {
            since: Some(now),
            ..Self::default()
        };
        Some(line)
    }
}

#[derive(PartialEq, Eq)]
pub(super) enum ProjectSource {
    NoRoom,
    Loading,
    Unavailable,
    Workspace(PathBuf),
}

/// Actions emitted by [`ProjectView`] that require the parent [`super::RoomiaApp`] (such as
/// delivering a session-bound `leader_input` request to the room's running leader).
pub(super) enum ProjectEvent {
    SendCiFix {
        room: PathBuf,
        run_id: u64,
        generation: u64,
        prompt: String,
    },
    DismissCiFix {
        room: PathBuf,
        request_id: String,
    },
    SendCommitMessage {
        room: PathBuf,
        generation: u64,
        prompt: String,
    },
    DismissCommitMessage {
        room: PathBuf,
        request_id: String,
    },
}

impl EventEmitter<ProjectEvent> for ProjectView {}

pub(super) struct ProjectView {
    source: ProjectSource,
    room: Option<PathBuf>,
    title: String,
    theme: Arc<Theme>,
    listing: ProjectTab,
    read: Option<Result<ProjectRead, String>>,
    /// The tree's list: its rows differ in height.
    scroll: ListState,
    /// The row heights the list was last told about.
    row_heights: Vec<f32>,
    focus: FocusHandle,
    find_focus: FocusHandle,
    every: Duration,
    /// The main window's, which the polls wait on.
    pub(super) presence: Rc<Presence>,
    file_cap: usize,
    watch: Option<Task<()>>,
    pub(super) repo: ProjectRepoState,
    repo_watch: Option<Task<()>>,
    remotes: remotes::ProjectRemotes,
    history: watch::History,

    editor: String,
    project_editor: String,
    limits: Limits,
    code: Code,
    pub(super) preview: ProjectPreview,
    /// The sub-tab shown, kept while the app runs.
    sub: ProjectSub,
    /// Controller slots of the sub-tabs that have no content yet.
    changes: changes::ProjectChanges,
    prs: pulls::ProjectPrs,
    ci: ci::ProjectCi,
    commits: commits::ProjectCommits,
    pub(super) issues: ProjectIssues,
    /// The open text file's lines; `None` for the listing and for files without text.
    data: Option<FileData>,
    /// The open image and what GPUI holds for it; dropping the cache releases that.
    image: ImageSlot<Entity<OpenImageCache>>,
    image_size: Option<(u32, u32)>,
    file_scroll: UniformListScrollHandle,
    tokens: TokenWindow,
    /// A file is being read off-thread. Dropping the task cancels it.
    loading: Option<Task<()>>,
    /// A whole file is being read for the clipboard.
    copying: Option<Task<()>>,
    blame_work: Option<BlameWork>,
    attribution: BlameAttribution,
    blame_save: Option<Task<()>>,
    claims: LineClaimsState,
    claims_task: Option<Task<()>>,
    /// Too narrow for the tree and the file side by side: one of them shows.
    narrow: bool,
    /// Why the last file could not be opened, or what the last `o` / `c` did.
    notice: Option<String>,
    goto: Option<GoTo>,
    /// The line the file being read opens on (see [`ProjectView::open_at`]).
    open_line: Option<u32>,
    /// A link followed while its room was still loading: room, path and line.
    pending_at: Option<(PathBuf, String, u32)>,
    frames: Option<Rc<RefCell<FrameLog>>>,
    #[cfg(feature = "snapshots")]
    snapshot_offline: bool,
}

impl ProjectView {
    pub(super) fn release_image(&mut self) {
        self.image.release();
    }

    pub(super) fn new(theme: Arc<Theme>, cx: &mut Context<Self>) -> Self {
        Self {
            source: ProjectSource::NoRoom,
            room: None,
            title: String::new(),
            listing: ProjectTab::new(theme.layout.project_blame),
            read: None,
            scroll: tree_list(&theme),
            row_heights: Vec::new(),
            focus: cx.focus_handle(),
            find_focus: cx.focus_handle(),
            every: Duration::ZERO,
            presence: Default::default(),
            file_cap: 0,
            watch: None,
            repo: ProjectRepoState::new(),
            repo_watch: None,
            remotes: remotes::ProjectRemotes::new(cx),
            history: Default::default(),
            editor: String::new(),
            project_editor: String::new(),
            limits: Limits::from_knobs(2, 20_000),
            code: Code::new(&theme, cx),
            preview: ProjectPreview::default(),
            sub: ProjectSub::default(),
            changes: changes::ProjectChanges::new(cx),
            prs: pulls::ProjectPrs::new(cx),
            ci: ci::ProjectCi::new(cx),
            commits: Default::default(),
            issues: ProjectIssues::new(cx),
            theme,
            data: None,
            image: ImageSlot::default(),
            image_size: None,
            file_scroll: UniformListScrollHandle::new(),
            tokens: TokenWindow::default(),
            loading: None,
            copying: None,
            blame_work: None,
            attribution: HashMap::new(),
            blame_save: None,
            claims: LineClaimsState::default(),
            claims_task: None,
            narrow: false,
            notice: None,
            goto: None,
            open_line: None,
            pending_at: None,
            frames: std::env::var_os("ROOMIA_FRAME_STATS")
                .is_some()
                .then(Default::default),
            #[cfg(feature = "snapshots")]
            snapshot_offline: false,
        }
    }

    #[cfg(feature = "snapshots")]
    pub(super) fn set_snapshot_offline(&mut self, offline: bool) {
        self.snapshot_offline = offline;
    }

    /// The sub-tab shown; a switch plays the page transition.
    pub(super) fn sub(&self) -> ProjectSub {
        self.sub
    }

    #[cfg(feature = "snapshots")]
    pub(super) fn snapshot_ready(&self, sub: ProjectSub) -> bool {
        if self.repo.is_loading() {
            return false;
        }
        match sub {
            ProjectSub::Files => {
                self.read.is_some() || !matches!(self.source, ProjectSource::Workspace(_))
            }
            ProjectSub::Changes => self.changes.is_ready(),
            ProjectSub::Commits => self.commits.is_ready(),
            ProjectSub::Issues | ProjectSub::Prs | ProjectSub::Ci => true,
        }
    }

    pub(super) fn sync(
        &mut self,
        source: ProjectSource,
        shown: bool,
        config: ProjectConfig,
        theme: &Arc<Theme>,
        cx: &mut Context<Self>,
    ) {
        let ProjectConfig {
            room,
            title,
            every,
            file_cap,
            editor,
            project_editor,
            limits,
        } = config;
        let layout_changed = theme.layout.project_blame != self.theme.layout.project_blame;
        let room_changed = self.room != room;
        self.room = room;
        if self.title != title {
            self.title = title;
            cx.notify();
        }
        self.theme = theme.clone();
        self.every = every;
        self.editor = editor;
        self.project_editor = project_editor;
        self.limits = limits;
        if self.code.key != Code::key(theme) {
            self.code = Code::new(theme, cx);
        }
        if self.source != source || room_changed || self.file_cap != file_cap {
            self.history = Default::default();
        }
        if self.source != source {
            self.source = source;
            self.listing = ProjectTab::new(self.listing.blame_on());
            self.read = None;
            self.scroll = tree_list(theme);
            self.row_heights.clear();
            self.watch = None;
            self.drop_file();
            self.preview = ProjectPreview::default();
            self.loading = None;
            self.copying = None;
            self.notice = None;
        } else if room_changed {
            self.claims.clear();
            self.claims_task = None;
            self.preview.clear_claims();
        }
        if self.file_cap != file_cap {
            self.file_cap = file_cap;
            self.watch = None;
        }
        if layout_changed && self.blame_save.is_none() {
            self.listing
                .set_blame_preference(theme.layout.project_blame);
            self.blame_work = None;
            self.attribution.clear();
            if self.listing.blame_on() {
                self.start_blame(cx);
            }
        }
        if self.source != ProjectSource::Loading
            && let Some((room, path, line)) = self.pending_at.take()
            && self.room.as_ref() == Some(&room)
        {
            self.open_at(Some(room), path, line, cx);
        }
        let root = match &self.source {
            ProjectSource::Workspace(root) => Some(root.as_path()),
            _ => None,
        };
        if self.repo.set_workspace(root.map(Path::to_owned)) {
            self.repo_watch = None;
            cx.notify();
        }
        self.remotes
            .sync(root.map(|root| (root.to_owned(), self.room_dir(root))));
        self.changes
            .sync(root, shown && self.sub == ProjectSub::Changes, cx);
        #[cfg(feature = "snapshots")]
        let skip_remote = self.snapshot_offline;
        #[cfg(not(feature = "snapshots"))]
        let skip_remote = false;
        if skip_remote {
            #[cfg(feature = "snapshots")]
            {
                const OFFLINE: &str = "Offline snapshot: GitHub CLI not queried.";
                self.issues.set_offline_notice(OFFLINE);
                self.prs.set_offline_notice(OFFLINE);
                self.ci.set_offline_notice(OFFLINE);
            }
        } else {
            self.issues.sync(
                root,
                &self.repo,
                shown && self.sub == ProjectSub::Issues,
                cx,
            );
            self.prs
                .sync(root, &self.repo, shown && self.sub == ProjectSub::Prs, cx);
            self.ci
                .sync(&self.repo, shown && self.sub == ProjectSub::Ci, cx);
        }
        self.commits
            .sync(root, shown && self.sub == ProjectSub::Commits, cx);
        if !shown {
            self.repo_watch = None;
            self.repo.cancel_refresh();
        } else {
            self.start_repo_watch(cx);
        }
        if !shown || self.sub != ProjectSub::Files {
            // Dropping the task stops its timer and prevents an in-flight read from publishing.
            self.watch = None;
            // An image off screen holds no decoded copy; the next draw loads it again.
            self.image.release();
        } else {
            self.start_watch(cx);
        }
    }

    fn start_repo_watch(&mut self, cx: &mut Context<Self>) {
        if self.repo_watch.is_none() && matches!(self.source, ProjectSource::Workspace(_)) {
            self.repo_watch = Some(Self::watch_repo(cx));
        }
    }

    fn start_watch(&mut self, cx: &mut Context<Self>) {
        if self.watch.is_none()
            && let ProjectSource::Workspace(root) = &self.source
        {
            self.watch = Some(Self::watch(root.clone(), self.file_cap, cx));
        }
    }

    pub(super) fn focus(&self, window: &mut Window, cx: &mut App) {
        self.focus.focus(window, cx);
    }

    pub(super) fn ci_fix_is_current(&self, run_id: u64, generation: u64) -> bool {
        self.ci.state.fix_is_current(run_id, generation)
    }

    pub(super) fn apply_ci_fix_state(
        &mut self,
        run_id: u64,
        generation: u64,
        next: crate::state::project_ci::FixStatus,
        cx: &mut Context<Self>,
    ) -> bool {
        let changed = self.ci.state.apply_fix_state(generation, run_id, next);
        if changed {
            cx.notify();
        }
        changed
    }

    pub(super) fn commit_draft_is_current(&self, generation: u64) -> bool {
        self.changes.commit.draft.is_current(generation)
    }

    fn apply_commit_draft_update(
        &mut self,
        generation: u64,
        update: commit_message::DraftUpdate,
        cx: &mut Context<Self>,
    ) -> bool {
        let changed = self.changes.commit.apply_draft_update(generation, update);
        if changed {
            cx.notify();
        }
        changed
    }

    /// What the Project tab holds, for the memory log.
    pub(super) fn sizes(&self, cx: &App) -> [(&'static str, u64); 3] {
        let image = self
            .image
            .cache()
            .and_then(|cache| cache.read(cx).decoded_bytes());
        [
            ("images_shown", u64::from(image.is_some())),
            ("images_shown_bytes", image.unwrap_or(0)),
            ("blame_commits", self.attribution.len() as u64),
        ]
    }

    pub(super) fn summary(&self) -> String {
        match &self.read {
            Some(Ok(read)) => format!(
                "{} paths, last read {} ms",
                read.index.len(),
                read.took.as_millis()
            ),
            Some(Err(error)) => format!("error {error}"),
            None => "not read yet".to_owned(),
        }
    }

    /// A row with the space above it. The mockup has the tree's gap between the root's rows only,
    /// and a margin over every folder.
    fn row_height(&self, nested: bool, is_dir: bool) -> f32 {
        let s = &self.theme.sizes;
        let gap = if nested { 0. } else { s.tiny };
        let margin = if is_dir { 2. * s.tiny } else { 0. };
        s.project_row_height + gap + margin
    }

    /// Tells the list which rows changed height. Rows outside the splice keep their place.
    fn sync_rows(&mut self) {
        let heights: Vec<f32> = self
            .listing
            .rows()
            .iter()
            .map(|row| self.row_height(row.depth > 0, row.child.is_dir))
            .collect();
        if heights == self.row_heights {
            return;
        }
        let old = &self.row_heights;
        let head = heights
            .iter()
            .zip(old)
            .take_while(|(new, old)| new == old)
            .count();
        let tail = heights[head..]
            .iter()
            .rev()
            .zip(old[head..].iter().rev())
            .take_while(|(new, old)| new == old)
            .count();
        let top = self.scroll.logical_scroll_top();
        self.scroll
            .splice(head..old.len() - tail, heights.len() - tail - head);
        // At the very top, rows added above the first one show.
        if top.item_ix == 0 && top.offset_in_item == px(0.) {
            self.scroll.scroll_to(top);
        }
        self.row_heights = heights;
    }

    /// The first row on screen and how many whole rows fit from it.
    fn visible_rows(&self) -> (usize, usize) {
        let top = self.scroll.logical_scroll_top().item_ix;
        let room = self.scroll.viewport_bounds().size.height;
        let mut used = px(0.);
        let page = self
            .row_heights
            .iter()
            .skip(top)
            .take_while(|height| {
                used += px(**height);
                used <= room
            })
            .count();
        (top, page)
    }

    /// Scrolls the tree as little as it takes to show the whole selected row.
    fn reveal_selected(&mut self) {
        self.sync_rows();
        let top = self.scroll.logical_scroll_top();
        let to = nearest_offset(
            &self.row_heights,
            (top.item_ix, f32::from(top.offset_in_item)),
            self.listing.selected(),
            f32::from(self.scroll.viewport_bounds().size.height),
        );
        if let Some((item_ix, offset)) = to {
            self.scroll.scroll_to(ListOffset {
                item_ix,
                offset_in_item: px(offset),
            });
        }
    }

    fn remember_scroll(&mut self) {
        let (top, page) = self.visible_rows();
        self.listing.set_scroll(top);
        self.listing.set_page(page);
    }

    /// A folder row was clicked: it opens or closes in place; an open file stays beside it.
    fn toggle_dir(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.focus(window, cx);
        self.loading = None;
        self.remember_scroll();
        if let Some(Ok(read)) = &self.read {
            self.listing.toggle(row, &read.index);
            if self.listing.file().is_none() {
                self.drop_file();
                self.select_preview(cx);
            }
            cx.notify();
        }
    }

    fn select_preview(&mut self, cx: &mut Context<Self>) {
        let ProjectSource::Workspace(root) = &self.source else {
            return;
        };
        let path = self
            .listing
            .selected_child()
            .filter(|child| {
                !child.is_dir && self.listing.file().is_none() && matches!(self.read, Some(Ok(_)))
            })
            .map(|child| child.path.as_str());
        self.preview.select(root, path, cx);
    }

    /// Shows Code and Blame for the selected file; the tree keeps the selection and the keys.
    fn show_selected(&mut self, cx: &mut Context<Self>) {
        self.loading = None;
        self.notice = None;
        let path = self
            .listing
            .selected_child()
            .filter(|child| !child.is_dir)
            .map(|child| child.path.clone());
        let Some(path) = path else {
            self.select_preview(cx);
            return;
        };
        self.preview = ProjectPreview::default();
        if self.listing.file().map(OpenFile::path) != Some(path.as_str()) {
            self.open_file(path, cx);
        }
        self.listing.set_tree_keys(true);
    }

    /// A file row was clicked. `into_file` (a double click) hands the keys to the code.
    fn click_file(&mut self, row: usize, into_file: bool, cx: &mut Context<Self>) {
        self.listing.select(row);
        self.show_selected(cx);
        if into_file || self.narrow {
            self.listing.set_tree_keys(false);
        }
        cx.notify();
    }

    fn set_narrow(&mut self, narrow: bool, cx: &mut Context<Self>) {
        if self.narrow == narrow {
            return;
        }
        self.narrow = narrow;
        if narrow {
            // The tree is hidden beside an open file, so it cannot keep the keys.
            self.listing.set_tree_keys(false);
        }
        cx.notify();
    }

    /// Frees what the open file held once the state no longer has it open.
    fn drop_file(&mut self) {
        self.data = None;
        self.image.set(None);
        self.image_size = None;
        self.tokens = TokenWindow::default();
        self.goto = None;
        self.blame_work = None;
        self.attribution.clear();
        self.claims.clear();
        self.claims_task = None;
    }

    /// Opens `path` (from the workspace's root) on `line`, for another tab's link into the code.
    pub(super) fn open_at(
        &mut self,
        room: Option<PathBuf>,
        path: String,
        line: u32,
        cx: &mut Context<Self>,
    ) {
        self.switch_sub(ProjectSub::Files, cx);
        self.pending_at = None;
        if self.source == ProjectSource::Loading {
            self.pending_at = room.map(|room| (room, path, line));
            return;
        }
        self.open_file(path, cx);
        self.open_line = Some(line);
        cx.notify();
    }

    /// Reads `path` off the UI thread; the file shows when it is ready. A newer request or any
    /// navigation drops the task, so a slow read never replaces what the user moved on to.
    fn open_file(&mut self, path: String, cx: &mut Context<Self>) {
        let ProjectSource::Workspace(root) = &self.source else {
            return;
        };
        let root = root.clone();
        let limits = self.limits;
        self.listing.set_tree_keys(false);
        self.notice = None;
        self.open_line = None;
        self.loading = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn({
                    let path = path.clone();
                    async move { project_file::load(&root, &path, limits) }
                })
                .await;
            this.update(cx, |view, cx| {
                view.loading = None;
                match result {
                    Ok(loaded) => view.file_loaded(loaded, cx),
                    Err(error) => {
                        // The tree moved on: the file shown before is not the selected one.
                        if !view.listing.keys_in_file()
                            && view.listing.file().is_some_and(|file| file.path() != path)
                        {
                            view.listing.close_file();
                            view.drop_file();
                        }
                        view.notice = Some(error);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn file_loaded(&mut self, loaded: Loaded, cx: &mut Context<Self>) {
        self.remember_scroll();
        self.drop_file();
        if let Some(Ok(read)) = &self.read {
            self.listing.reveal(loaded.open.path(), &read.index);
        }
        self.listing.show_file(loaded.open);
        self.preview = ProjectPreview::default();
        self.data = loaded.data;
        self.image.set(loaded.image);
        self.image_size = loaded.image_size;
        self.file_scroll = UniformListScrollHandle::new();
        if let Some(line) = self.open_line.take() {
            let lines = self.listing.file().map_or(0, OpenFile::line_count);
            let line = project_file::clamp_line(line, lines);
            self.listing.set_cursor(line);
            self.file_scroll
                .scroll_to_item_strict((line as usize).saturating_sub(1), ScrollStrategy::Center);
        }
        if self.listing.blame_on() {
            self.start_blame(cx);
        }
    }
}

impl Render for ProjectView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let started = Instant::now();
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let body = match self.sub {
            ProjectSub::Files => None,
            ProjectSub::Changes => Some(
                self.changes
                    .render(&theme, &self.code, &self.source, window, cx)
                    .into_any_element(),
            ),
            ProjectSub::Issues => Some(
                self.issues
                    .render(&theme, &self.code.font, &self.source, cx)
                    .into_any_element(),
            ),
            ProjectSub::Prs => Some(self.prs.render(self, cx).into_any_element()),
            ProjectSub::Ci => Some(self.ci.render(self, window, cx).into_any_element()),
            ProjectSub::Commits => Some(
                self.commits
                    .render_list(&theme, &self.code, &self.source, cx)
                    .into_any_element(),
            ),
        };
        if let Some(body) = body {
            let header = self.header(cx);
            let remotes = self.remotes_panel(window, cx);
            return div()
                .id("project")
                .track_focus(&self.focus)
                .on_key_down(cx.listener(Self::on_key))
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .bg(hsla(theme.backdrop(c.base)))
                .child(header)
                .children(remotes)
                .child(body);
        }
        self.sync_rows();
        self.load_history(cx);
        let file = self.listing.file().cloned();
        if file.is_none() && (self.data.is_some() || self.image.file().is_some()) {
            self.drop_file();
        }
        let file_view = file.as_ref().map(|file| {
            let bar = self.file_bar(file, cx);
            (bar, self.file_body(file, cx))
        });
        let detail = match (&file, &self.data) {
            (Some(file), Some(data)) => format!("{} · {} lines", file.path(), data.lines()),
            (Some(file), None) => file.path().to_owned(),
            _ => "listing".to_owned(),
        };
        let index = self.read.as_ref().and_then(|read| read.as_ref().ok());
        let header = self.header(cx);
        let remotes = self.remotes_panel(window, cx);

        let list = match (&self.source, &self.read) {
            (ProjectSource::NoRoom, _) => self.message(words::select_room()).into_any_element(),
            (ProjectSource::Loading, _) => self.message(words::reading_room()).into_any_element(),
            (ProjectSource::Unavailable, _) => {
                self.message(words::unavailable()).into_any_element()
            }
            (_, None) => self.message(words::reading_project()).into_any_element(),
            (_, Some(Err(error))) => self.message(error.clone()).into_any_element(),
            (_, Some(Ok(_))) if self.listing.rows().is_empty() => {
                let text = if self.listing.find().text().is_empty() {
                    words::folder_empty()
                } else {
                    words::no_files_match()
                };
                self.message(text).into_any_element()
            }
            (_, Some(Ok(_))) => list(
                self.scroll.clone(),
                cx.processor(|view, ix: usize, _, cx| {
                    view.rows(ix..ix + 1, cx)
                        .pop()
                        .unwrap_or_else(|| div().into_any_element())
                }),
            )
            .flex_1()
            .min_h_0()
            .w_full()
            .into_any_element(),
        };
        // The listing shows why a file did not open; an open file shows it in its bar.
        let listing_notice = file
            .is_none()
            .then(|| self.notice.clone())
            .flatten()
            .map(|notice| self.message(notice).text_color(hsla(c.warn)));
        let narrow = self.narrow;
        let preview_pane = (file_view.is_none() && index.is_some() && !narrow).then(|| {
            let actions = self.preview_actions(cx);
            self.preview
                .render(&theme, &self.code.font, self.code.cell, actions, cx)
        });
        let list_pane = div()
            .bg(hsla(c.sidebar))
            .py(px(18.))
            .px(px(s.gap))
            .gap(px(s.tiny))
            .when(preview_pane.is_none(), |el| {
                el.border_r_1().border_color(hsla(c.line))
            })
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .map(|el| {
                if (file_view.is_some() && !narrow) || preview_pane.is_some() {
                    el.flex_none()
                        .w(relative(0.42))
                        .min_w(px(s.project_list_width))
                        .max_w(px(720.0))
                } else {
                    el.flex_1().min_w_0()
                }
            })
            .children(index.map(|_| self.tree_head(window, cx)))
            .children(listing_notice)
            .child(list);
        let list_pane = (file_view.is_none() || !narrow).then_some(list_pane);
        // Beside the listing, split from it by a line: the file's bar and its body.
        let file_pane = file_view.map(|(bar, body)| {
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .overflow_hidden()
                .p(px(s.page_pad))
                .gap(px(10.))
                .child(bar)
                .child(body)
        });
        // Measures the pane: the sidebar takes part of the window's width.
        let measure = {
            let view = cx.entity().downgrade();
            let limit = px(2. * s.project_list_width);
            canvas(
                move |bounds, _, cx| {
                    let now = bounds.size.width < limit;
                    if now != narrow {
                        cx.defer(move |cx| {
                            view.update(cx, |view, cx| view.set_narrow(now, cx)).ok();
                        });
                    }
                },
                |_, (), _, _| (),
            )
            .w_full()
            .h(px(0.))
        };
        let frame = self.frames.clone().map(|log| {
            canvas(
                |_, _, _| (),
                move |_, (), _, _| {
                    let now = Instant::now();
                    let ms = (now - started).as_secs_f32() * 1000.0;
                    if let Some(line) = log.borrow_mut().record(ms, now, &detail) {
                        eprintln!("{line}");
                    }
                },
            )
            .w(px(0.))
            .h(px(0.))
        });
        div()
            .id("project")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(c.base)))
            .child(header)
            .children(remotes)
            .when(index.is_some_and(|read| read.index.capped), |el| {
                el.child(self.message(words::showing_up_to(self.file_cap)))
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .children(list_pane)
                    .children(file_pane.or(preview_pane)),
            )
            .child(measure)
            .children(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_offset_moves_only_as_far_as_the_row_needs() {
        let rows = [42., 36., 36., 40., 36.];
        assert_eq!(nearest_offset(&rows, (0, 0.), 1, 100.), None);
        assert_eq!(nearest_offset(&rows, (0, 0.), 2, 100.), Some((0, 14.)));
        assert_eq!(nearest_offset(&rows, (0, 0.), 4, 76.), Some((3, 0.)));
        assert_eq!(nearest_offset(&rows, (3, 0.), 1, 100.), Some((1, 0.)));
        assert_eq!(nearest_offset(&rows, (1, 5.), 1, 100.), Some((1, 0.)));
        assert_eq!(nearest_offset(&rows, (0, 0.), 4, 0.), None);
    }

    #[test]
    fn frame_log_prints_one_line_a_second_with_mean_and_worst() {
        let start = Instant::now();
        let mut log = FrameLog::default();
        assert_eq!(log.record(2.0, start, "x"), None);
        assert_eq!(
            log.record(6.0, start + Duration::from_millis(500), "x"),
            None
        );
        let line = log
            .record(4.0, start + Duration::from_millis(1000), "a.rs · 3 lines")
            .unwrap();
        assert_eq!(
            line,
            "project frames: 3 in last second, mean 4.0 ms, worst 6.0 ms (a.rs · 3 lines)"
        );
        // The next second starts from nothing.
        assert_eq!(
            log.record(1.0, start + Duration::from_millis(1100), "x"),
            None
        );
    }
}

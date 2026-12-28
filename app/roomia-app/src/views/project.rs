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
    AnyElement, App, ClipboardItem, Context, Div, Entity, FocusHandle, Font, FontWeight,
    HighlightStyle, Hsla, ImageCache, ImageCacheError, ImageCacheItem, IntoElement,
    ListHorizontalSizingBehavior, ObjectFit, ParentElement, Render, RenderImage, Resource,
    ScrollStrategy, SharedString, Styled, StyledImage, StyledText, Task, UniformListScrollHandle,
    Window, canvas, div, img, point, prelude::*, px, relative, uniform_list,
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
    project_issues::ProjectIssues,
    project_preview::ProjectPreview,
    widgets::{Icon, button, hsla, icon, pill},
};

mod words {
    use roomia_i18n::t;

    pub fn could_not_attribute_commits(error: &str) -> String {
        t(
            "project.could_not_attribute_commits",
            "Could not attribute commits: {error}",
        )
        .replace("{error}", error)
    }
    pub fn uncommitted() -> &'static str {
        t("project.uncommitted", "Uncommitted")
    }
    pub fn unknown_author() -> &'static str {
        t("project.unknown_author", "Unknown author")
    }
    pub fn age_just_now() -> &'static str {
        t("project.age_just_now", "just now")
    }
    pub fn age_year_one() -> &'static str {
        t("project.age_year_one", "1 year ago")
    }
    pub fn age_year_many(count: i64) -> String {
        t("project.age_year_many", "{count} years ago").replace("{count}", &count.to_string())
    }
    pub fn age_month_one() -> &'static str {
        t("project.age_month_one", "1 month ago")
    }
    pub fn age_month_many(count: i64) -> String {
        t("project.age_month_many", "{count} months ago").replace("{count}", &count.to_string())
    }
    pub fn age_day_one() -> &'static str {
        t("project.age_day_one", "1 day ago")
    }
    pub fn age_day_many(count: i64) -> String {
        t("project.age_day_many", "{count} days ago").replace("{count}", &count.to_string())
    }
    pub fn age_hour_one() -> &'static str {
        t("project.age_hour_one", "1 hour ago")
    }
    pub fn age_hour_many(count: i64) -> String {
        t("project.age_hour_many", "{count} hours ago").replace("{count}", &count.to_string())
    }
    pub fn age_minute_one() -> &'static str {
        t("project.age_minute_one", "1 minute ago")
    }
    pub fn age_minute_many(count: i64) -> String {
        t("project.age_minute_many", "{count} minutes ago").replace("{count}", &count.to_string())
    }
    pub fn copied_line(line: u32) -> String {
        t("project.copied_line", "Copied line {line}").replace("{line}", &line.to_string())
    }
    pub fn copied_path_line(path: &str, line: u32) -> String {
        t("project.copied_path_line", "Copied {path}:{line}")
            .replace("{path}", path)
            .replace("{line}", &line.to_string())
    }
    pub fn sub_files() -> &'static str {
        t("project.sub_files", "Files")
    }
    pub fn sub_issues() -> &'static str {
        t("project.sub_issues", "Issues")
    }
    pub fn open_file() -> &'static str {
        t("project.open_file", "Open file")
    }
    pub fn open_in_editor() -> &'static str {
        t("project.open_in_editor", "Open in editor")
    }
    pub fn mode_code() -> &'static str {
        t("project.mode_code", "Code")
    }
    pub fn mode_blame() -> &'static str {
        t("project.mode_blame", "Blame")
    }
    pub fn lines_count(count: &str) -> String {
        t("project.lines_count", "{count} lines").replace("{count}", count)
    }
    pub fn large_file(size: &str, lines: &str) -> String {
        t(
            "project.large_file",
            "Large file ({size}): showing the first {lines} lines",
        )
        .replace("{size}", size)
        .replace("{lines}", lines)
    }
    pub fn binary_file() -> &'static str {
        t("project.binary_file", "Binary file")
    }
    pub fn image_file() -> &'static str {
        t("project.image_file", "Image")
    }
    pub fn shown_plain(reason: &str) -> String {
        t("project.shown_plain", "shown plain: {reason}").replace("{reason}", reason)
    }
    pub fn not_utf8() -> &'static str {
        t("project.not_utf8", "not UTF-8")
    }
    pub fn unknown_date() -> &'static str {
        t("project.unknown_date", "Unknown date")
    }
    pub fn unpin_job() -> &'static str {
        t("project.unpin_job", "Unpin job")
    }
    pub fn pin_job() -> &'static str {
        t("project.pin_job", "Pin job")
    }
    pub fn file_removed() -> &'static str {
        t(
            "project.file_removed",
            "This file was removed outside Roomia. Press Esc to go back.",
        )
    }
    pub fn file_empty() -> &'static str {
        t("project.file_empty", "This file is empty.")
    }
    pub fn blaming() -> &'static str {
        t("project.blaming", "Blaming...")
    }
    pub fn go_to_line(lines: usize) -> String {
        t("project.go_to_line", "Go to line (1–{lines}):").replace("{lines}", &lines.to_string())
    }
    pub fn binary_file_size(size: &str) -> String {
        t("project.binary_file_size", "Binary file · {size}").replace("{size}", size)
    }
    pub fn show_in_folder() -> &'static str {
        t("project.show_in_folder", "Show in folder")
    }
    pub fn image_failed() -> &'static str {
        t("project.image_failed", "This image could not be drawn.")
    }
    pub fn select_room() -> &'static str {
        t(
            "project.select_room",
            "Select a room to browse its project.",
        )
    }
    pub fn reading_room() -> &'static str {
        t("project.reading_room", "Reading the room…")
    }
    pub fn unavailable() -> &'static str {
        t(
            "project.unavailable",
            "Could not read the room's workspace.",
        )
    }
    pub fn reading_project() -> &'static str {
        t("project.reading_project", "Reading project…")
    }
    pub fn folder_empty() -> &'static str {
        t(
            "project.folder_empty",
            "This folder is empty. Work done by jobs appears here after it lands.",
        )
    }
    pub fn showing_up_to(cap: usize) -> String {
        t("project.showing_up_to", "Showing up to {cap} paths.").replace("{cap}", &cap.to_string())
    }
    pub fn workspace_unavailable() -> &'static str {
        t(
            "project.workspace_unavailable",
            "The project workspace is unavailable.",
        )
    }
    pub fn could_not_run_git(error: &str) -> String {
        t("project.could_not_run_git", "Could not run git: {error}").replace("{error}", error)
    }
    pub fn changed_count(count: usize) -> String {
        t("project.changed_count", "{count} changed").replace("{count}", &count.to_string())
    }
}
use crate::{
    state::{
        editor,
        highlight::{Token, TokenClass, class_color},
        line_claims::{
            self, EvidenceStatus, LineClaim, LineClaimsLoad, LineClaimsState, LineEvidence,
        },
        open_external::{self, ProcessSpawner, Spawner},
        project::{Action, BlameState, Key, OpenFile, ProjectTab},
        project_file::{self, FileData, GoTo, GoToKey, ImageSlot, Limits, Loaded},
        project_issues::ProjectSub,
        project_tree::{self, Change, PathIndex},
    },
    theme::Theme,
};

/// What the Project pane takes from the app's settings and hardware level.
pub(super) struct ProjectConfig {
    pub room: Option<PathBuf>,
    pub every: Duration,
    pub file_cap: usize,
    /// `editor.command`, used when `project_editor` is empty.
    pub editor: String,
    /// `project_editor`; empty: `editor.command`, then [`editor::default_editor`].
    pub project_editor: String,
    pub limits: Limits,
}

/// The code font and its cell, from `terminal.*` in the theme, so code looks as in the leader pane.
struct Code {
    font: Font,
    cell: CellMetrics,
    key: (Vec<String>, u32, u32),
}

impl Code {
    fn new(theme: &Theme, cx: &App) -> Self {
        let t = &theme.terminal;
        let installed: Vec<String> = cx
            .text_system()
            .all_font_names()
            .into_iter()
            .map(|name| name.to_lowercase())
            .collect();
        let family = t
            .font
            .iter()
            .find(|family| installed.contains(&family.to_lowercase()))
            .unwrap_or(&t.font[0]);
        let font = terminal_font(family, cx);
        Self {
            cell: CellMetrics::measure(&font, t.font_size, t.line_height, cx),
            font,
            key: Self::key(theme),
        }
    }

    fn key(theme: &Theme) -> (Vec<String>, u32, u32) {
        let t = &theme.terminal;
        (
            t.font.clone(),
            t.font_size.to_bits(),
            t.line_height.to_bits(),
        )
    }
}

/// Lexer tokens kept for the lines around the viewport, so a scroll by a few lines lexes nothing.
#[derive(Default)]
struct TokenWindow {
    first: usize,
    rows: Vec<Vec<Token>>,
}

/// Lines lexed beyond the visible range on each side.
const TOKEN_MARGIN: usize = 64;

impl TokenWindow {
    fn covers(&self, range: &Range<usize>) -> bool {
        self.first <= range.start && range.end <= self.first + self.rows.len()
    }

    fn row(&self, line: usize) -> &[Token] {
        line.checked_sub(self.first)
            .and_then(|at| self.rows.get(at))
            .map_or(&[], Vec::as_slice)
    }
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

struct BlameWork {
    cancel: BlameCancel,
    _task: Task<()>,
}

impl Drop for BlameWork {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// The image cache of one open image file. An `img` without a cache leaves the decoded image in
/// GPUI's asset system and its tiles in the atlas until the app ends; releasing this entity frees
/// both.
#[derive(Default)]
struct OpenImageCache(Option<ImageCacheItem>);

impl OpenImageCache {
    fn new(cx: &mut App) -> Entity<Self> {
        let cache = cx.new(|_| Self::default());
        cx.observe_release(&cache, |cache, cx| {
            if let Some(Ok(image)) = cache.0.take().and_then(|item| item.get()) {
                cx.drop_image(image, None);
            }
        })
        .detach();
        cache
    }

    /// Size of the decoded frames; `None` while loading and after a failed load.
    fn decoded_bytes(&self) -> Option<u64> {
        let image = self.0.as_ref()?.get()?.ok()?;
        let frames = (0..image.frame_count()).filter_map(|frame| image.as_bytes(frame));
        Some(frames.map(|bytes| bytes.len() as u64).sum())
    }
}

impl ImageCache for OpenImageCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        self.0
            .get_or_insert_with(|| ImageCacheItem::new(resource, cx))
            .use_image(window)
    }
}

struct CommitAttribution {
    origin: Origin,
    agent: Option<String>,
}

type BlameAttribution = HashMap<String, CommitAttribution>;

fn prepare_blame(listing: &mut ProjectTab, root: &Path) -> Option<(u64, BlameRequest)> {
    if !listing.blame_on() {
        return None;
    }
    let file = listing.file()?;
    let mut request = BlameRequest::new(root, file.path());
    if let OpenFile::TooLarge { shown_lines, .. } = file {
        request.lines = Some((1, *shown_lines));
    }
    Some((listing.start_blame()?, request))
}

fn read_blame(
    request: &BlameRequest,
    room: &Path,
    cancel: &BlameCancel,
) -> Result<Option<(BlameMap, BlameAttribution)>, String> {
    let (map, outcome) =
        blame_map(&GitBlame, request, cancel).map_err(|error| format!("{error:#}"))?;
    if outcome == BlameOutcome::Cancelled || cancel.is_cancelled() {
        return Ok(None);
    }
    let shas: Vec<_> = map
        .commits
        .values()
        .filter(|commit| !commit.is_uncommitted())
        .map(|commit| commit.sha.as_str())
        .collect();
    let mut attribution = HashMap::new();
    if !shas.is_empty() {
        let origins = Attributor::new(&request.repo)
            .and_then(|mut source| source.origins(&shas))
            .map_err(|error| words::could_not_attribute_commits(&format!("{error:#}")))?;
        let mut jobs = JobFactsCache::new(room);
        for (sha, origin) in origins {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let agent = match &origin {
                Origin::Job { id, agent, .. } => {
                    let facts = jobs.get(id);
                    facts.agent.or(facts.account).or_else(|| agent.clone())
                }
                _ => None,
            };
            attribution.insert(sha, CommitAttribution { origin, agent });
        }
    }
    Ok(Some((map, attribution)))
}

fn save_blame_preference(path: &Path, on: bool) -> Result<(), String> {
    let mut file =
        roomia_core::settings::TomlFile::load(path).map_err(|error| format!("{error:#}"))?;
    file.set("layout.project_blame", toml_edit::Value::from(on), |text| {
        Theme::parse(text).map(drop)
    })
    .map_err(|error| format!("{error:?}"))
}

fn blame_label(commit: &BlameCommit, attribution: Option<&CommitAttribution>) -> String {
    if commit.is_uncommitted() {
        return words::uncommitted().into();
    }
    let author = commit.author.trim();
    match attribution {
        Some(CommitAttribution {
            origin: Origin::Job { id, .. },
            agent: Some(agent),
        }) => {
            format!("{agent} · {id}")
        }
        Some(CommitAttribution {
            origin: Origin::Unmarked { .. },
            ..
        })
        | None
            if !author.is_empty() =>
        {
            author.into()
        }
        Some(attribution) => attribution.origin.label(),
        None => words::unknown_author().into(),
    }
}

const DAY: i64 = 24 * 60 * 60;

fn relative_age(seconds: i64) -> String {
    /// Seconds in the unit, then its text for one and for many.
    type Unit = (i64, fn() -> &'static str, fn(i64) -> String);
    let units: [Unit; 5] = [
        (365 * DAY, words::age_year_one, words::age_year_many),
        (30 * DAY, words::age_month_one, words::age_month_many),
        (DAY, words::age_day_one, words::age_day_many),
        (3600, words::age_hour_one, words::age_hour_many),
        (60, words::age_minute_one, words::age_minute_many),
    ];
    for (length, one, many) in units {
        let count = seconds / length;
        if count > 0 {
            return if count == 1 {
                one().to_owned()
            } else {
                many(count)
            };
        }
    }
    words::age_just_now().into()
}

fn heat_bucket(seconds: i64) -> usize {
    [365 * DAY, 90 * DAY, 30 * DAY, 7 * DAY]
        .into_iter()
        .filter(|age| seconds < *age)
        .count()
}

fn hunk_starts_at(hunk: &BlameHunk, line: u32) -> bool {
    hunk.final_line == line
}

pub(super) struct ProjectView {
    source: ProjectSource,
    room: Option<PathBuf>,
    theme: Arc<Theme>,
    listing: ProjectTab,
    read: Option<Result<ProjectRead, String>>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    every: Duration,
    file_cap: usize,
    watch: Option<Task<()>>,

    editor: String,
    project_editor: String,
    limits: Limits,
    code: Code,
    pub(super) preview: ProjectPreview,
    /// The sub-tab shown, kept while the app runs.
    sub: ProjectSub,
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
    blame_work: Option<BlameWork>,
    attribution: BlameAttribution,
    blame_save: Option<Task<()>>,
    claims: LineClaimsState,
    claims_task: Option<Task<()>>,
    /// Why the last file could not be opened, or what the last `o` / `c` did.
    notice: Option<String>,
    goto: Option<GoTo>,
    /// The line the file being read opens on (see [`ProjectView::open_at`]).
    open_line: Option<u32>,
    frames: Option<Rc<RefCell<FrameLog>>>,
}

impl ProjectView {
    pub(super) fn new(theme: Arc<Theme>, cx: &mut Context<Self>) -> Self {
        Self {
            source: ProjectSource::NoRoom,
            room: None,
            listing: ProjectTab::new(theme.layout.project_blame),
            read: None,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            every: Duration::ZERO,
            file_cap: 0,
            watch: None,
            editor: String::new(),
            project_editor: String::new(),
            limits: Limits::from_knobs(2, 20_000),
            code: Code::new(&theme, cx),
            preview: ProjectPreview::default(),
            sub: ProjectSub::default(),
            issues: ProjectIssues::new(cx),
            theme,
            data: None,
            image: ImageSlot::default(),
            image_size: None,
            file_scroll: UniformListScrollHandle::new(),
            tokens: TokenWindow::default(),
            loading: None,
            blame_work: None,
            attribution: HashMap::new(),
            blame_save: None,
            claims: LineClaimsState::default(),
            claims_task: None,
            notice: None,
            goto: None,
            open_line: None,
            frames: std::env::var_os("ROOMIA_FRAME_STATS")
                .is_some()
                .then(Default::default),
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
            every,
            file_cap,
            editor,
            project_editor,
            limits,
        } = config;
        let layout_changed = theme.layout.project_blame != self.theme.layout.project_blame;
        let room_changed = self.room != room;
        self.room = room;
        self.theme = theme.clone();
        self.every = every;
        self.editor = editor;
        self.project_editor = project_editor;
        self.limits = limits;
        if self.code.key != Code::key(theme) {
            self.code = Code::new(theme, cx);
        }
        if self.source != source {
            self.source = source;
            self.listing = ProjectTab::new(self.listing.blame_on());
            self.read = None;
            self.scroll = UniformListScrollHandle::new();
            self.watch = None;
            self.drop_file();
            self.preview = ProjectPreview::default();
            self.loading = None;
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
        let root = match &self.source {
            ProjectSource::Workspace(root) => Some(root.as_path()),
            _ => None,
        };
        self.issues
            .sync(root, shown && self.sub == ProjectSub::Issues, cx);
        if !shown || self.sub != ProjectSub::Files {
            // Dropping the task stops its timer and prevents an in-flight read from publishing.
            self.watch = None;
            // An image off screen holds no decoded copy; the next draw loads it again.
            self.image.release();
        } else {
            self.start_watch(cx);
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

    fn watch(root: PathBuf, file_cap: usize, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let root = Arc::new(root);
            let git = cx
                .background_spawn({
                    let root = root.clone();
                    async move { GitFolder::find(&root).map(Arc::new) }
                })
                .await;
            let mut previous = None;
            loop {
                let Ok((dir, image, limits)) = this.read_with(cx, |view, _| {
                    let image = view.image.file().and(view.listing.file());
                    (
                        view.listing.dir().to_owned(),
                        image.map(|file| file.path().to_owned()),
                        view.limits,
                    )
                }) else {
                    break;
                };
                let (stamp, read, image) = cx
                    .background_spawn({
                        let root = root.clone();
                        let git = git.clone();
                        async move {
                            let image = image.map(|path| {
                                let now = project_file::load(&root, &path, limits).ok();
                                (path, now)
                            });
                            let stamp = FolderStamp::read(&root, &dir, git.as_deref());
                            let changed = previous.as_ref().is_none_or(|(old_dir, old_stamp)| {
                                stamp.changed_since(old_stamp, old_dir == &dir)
                            });
                            let read =
                                changed.then(|| ProjectRead::load(&root, git.as_deref(), file_cap));
                            ((dir, stamp), read, image)
                        }
                    })
                    .await;
                previous = (!read.as_ref().is_some_and(Result::is_err)).then_some(stamp);
                let Ok(every) = this.update(cx, |view, cx| {
                    if let Some((path, now)) = image {
                        view.image_checked(&path, now, cx);
                    }
                    if let Some(read) = read
                        && !matches!((&view.read, &read), (Some(Err(old)), Err(new)) if old == new)
                    {
                        if let Ok(read) = &read {
                            view.remember_scroll();
                            let scroll = view.listing.scroll();
                            let moved = view.listing.refresh(&read.index);
                            if moved || scroll != view.listing.scroll() {
                                view.scroll.scroll_to_item_strict(
                                    view.listing.scroll(),
                                    ScrollStrategy::Top,
                                );
                            }
                        }
                        view.read = Some(read);
                        view.select_preview(cx);
                        cx.notify();
                    }
                    view.every
                }) else {
                    break;
                };
                cx.background_executor().timer(every).await;
            }
        })
    }

    /// The poll's look at the open image file (`None`: it is gone). A new version is loaded in
    /// place of the old one; a removed file keeps its place, so it shows again when it is back.
    fn image_checked(&mut self, path: &str, now: Option<Loaded>, cx: &mut Context<Self>) {
        // Another file may have been opened while this one was read.
        if self.listing.file().map(OpenFile::path) != Some(path) || self.image.file().is_none() {
            return;
        }
        match now {
            Some(Loaded {
                open,
                image: Some(image),
                image_size,
                ..
            }) => {
                if self.image.file() == Some(&image) && !self.listing.removed() {
                    return;
                }
                self.image.set(Some(image));
                self.image_size = image_size;
                self.listing.file_changed(open);
            }
            _ => {
                if self.listing.removed() {
                    return;
                }
                self.image.release();
                self.listing.set_file_exists(false);
            }
        }
        cx.notify();
    }

    fn list_row_height(&self) -> f32 {
        self.theme.sizes.project_row_height
    }

    fn remember_scroll(&mut self) {
        let scroll = self.scroll.0.borrow();
        let row = px(self.list_row_height());
        let top = -scroll.base_handle.offset().y / row;
        self.listing.set_scroll(top.max(0.) as usize);
        let page = scroll.base_handle.bounds().size.height / row;
        drop(scroll);
        self.listing.set_page(page.floor() as usize);
    }

    /// A folder row was clicked. Beside an open file only the listing moves and the file stays.
    fn browse_dir(&mut self, dir: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.listing.file().is_none() {
            return self.open_dir(dir, window, cx);
        }
        self.focus(window, cx);
        if self.listing.dir() == dir {
            return;
        }
        self.remember_scroll();
        if let Some(Ok(read)) = &self.read {
            self.listing.browse_dir(dir, &read.index);
            self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
            cx.notify();
        }
    }

    fn open_dir(&mut self, dir: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.focus(window, cx);
        self.loading = None;
        if self.listing.dir() == dir && self.listing.file().is_none() {
            return;
        }
        self.remember_scroll();
        if let Some(Ok(read)) = &self.read {
            self.listing.open_dir(dir, &read.index);
            self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
            self.drop_file();
            self.select_preview(cx);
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

    fn room_dir(&self, root: &Path) -> PathBuf {
        self.room.clone().unwrap_or_else(|| root.join(".roomia"))
    }

    fn load_claims(&mut self, file: String, line: usize, cx: &mut Context<Self>) {
        let ProjectSource::Workspace(root) = &self.source else {
            return;
        };
        let room = self.room_dir(root);
        let workspace = root.clone();
        let generation = self.claims.open(file.clone(), line);
        self.claims_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { line_claims::read(&room, &workspace, &file, line) })
                .await;
            this.update(cx, |view, cx| {
                if view.claims.finish(generation, result) {
                    view.claims_task = None;
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    fn clear_claims(&mut self, cx: &mut Context<Self>) {
        self.claims.clear();
        self.claims_task = None;
        cx.notify();
    }

    pub(super) fn select_preview_line(
        &mut self,
        line: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus(window, cx);
        let ProjectSource::Workspace(root) = &self.source else {
            return;
        };
        let Some(file) = self.preview.path().map(str::to_owned) else {
            return;
        };
        let room = self.room_dir(root);
        let workspace = root.clone();
        let generation = self.preview.claims.open(file.clone(), line);
        self.preview.claims_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { line_claims::read(&room, &workspace, &file, line) })
                .await;
            this.update(cx, |view, cx| {
                if view.preview.claims.finish(generation, result) {
                    view.preview.claims_task = None;
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    pub(super) fn clear_preview_claims(&mut self, cx: &mut Context<Self>) {
        self.preview.clear_claims();
        cx.notify();
    }

    /// Opens `path` (from the workspace's root) on `line`, for another tab's link into the code.
    pub(super) fn open_at(&mut self, path: String, line: u32, cx: &mut Context<Self>) {
        self.switch_sub(ProjectSub::Files, cx);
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
                    Err(error) => view.notice = Some(error),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn file_loaded(&mut self, loaded: Loaded, cx: &mut Context<Self>) {
        self.remember_scroll();
        self.drop_file();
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

    fn start_blame(&mut self, cx: &mut Context<Self>) {
        let ProjectSource::Workspace(root) = &self.source else {
            return;
        };
        let Some((generation, request)) = prepare_blame(&mut self.listing, root) else {
            return;
        };
        let room = self.room_dir(root);
        let cancel = BlameCancel::new();
        let token = cancel.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { read_blame(&request, &room, &token) })
                .await;
            this.update(cx, |view, cx| {
                if view.listing.blame_gen() != generation {
                    return;
                }
                match result {
                    Ok(Some((map, attribution))) => {
                        if view.listing.blame_cached(generation, map) {
                            view.attribution = attribution;
                        }
                    }
                    Ok(None) => return,
                    Err(reason) => {
                        view.listing.blame_done(generation, Err(reason));
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.blame_work = Some(BlameWork {
            cancel,
            _task: task,
        });
    }

    fn apply_blame(&mut self, on: bool, cx: &mut Context<Self>) {
        if let Some(path) = self
            .theme
            .source_path
            .clone()
            .or_else(crate::theme::default_path)
        {
            let previous = self.blame_save.take();
            self.blame_save = Some(cx.background_executor().spawn(async move {
                if let Some(previous) = previous {
                    previous.await;
                }
                if let Err(error) = save_blame_preference(&path, on) {
                    eprintln!("theme: could not save layout.project_blame: {error}");
                }
            }));
        }
        self.blame_work = None;
        self.attribution.clear();
        if on {
            self.start_blame(cx);
        }
    }

    /// The file view's scroll position and page, taken from the list before a key moves the cursor.
    fn remember_file_scroll(&mut self) {
        let line = self.code.cell.height;
        let scroll = self.file_scroll.0.borrow();
        let top = -scroll.base_handle.offset().y / px(line);
        let page = scroll.base_handle.bounds().size.height / px(line);
        drop(scroll);
        self.listing.set_file_scroll(top.max(0.) as u32);
        self.listing.set_page((page.floor() as usize).max(1));
    }

    fn scroll_file_x(&mut self, cells: f32) {
        let scroll = self.file_scroll.0.borrow();
        let handle = &scroll.base_handle;
        let offset = handle.offset();
        let max = handle.max_offset().x;
        let x = (offset.x - px(cells * self.code.cell.width)).clamp(-max, px(0.));
        handle.set_offset(point(x, offset.y));
    }

    fn on_key(&mut self, event: &gpui::KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.sub == ProjectSub::Issues {
            if self.issues.key(&event.keystroke) {
                cx.notify();
                cx.stop_propagation();
            }
            return;
        }
        let stroke = &event.keystroke;
        if let Some(goto) = &mut self.goto {
            match goto.key(&stroke.key, stroke.key_char.as_deref()) {
                GoToKey::Go(line) => {
                    let lines = self.listing.file().map_or(0, OpenFile::line_count);
                    let line = project_file::clamp_line(line, lines);
                    self.remember_file_scroll();
                    self.listing.set_cursor(line);
                    self.file_scroll
                        .scroll_to_item_strict(line as usize - 1, ScrollStrategy::Center);
                    self.goto = None;
                }
                GoToKey::Cancel => self.goto = None,
                GoToKey::Typing | GoToKey::Ignored => {}
            }
            cx.notify();
            cx.stop_propagation();
            return;
        }
        let mods = stroke.modifiers;
        if stroke.key == "escape" && !mods.modified() {
            if self.listing.file().is_some() && self.claims.is_open() {
                self.clear_claims(cx);
                cx.stop_propagation();
                return;
            }
            if self.listing.file().is_none() && self.preview.claims.is_open() {
                self.clear_preview_claims(cx);
                cx.stop_propagation();
                return;
            }
        }
        let alt_only = mods
            == gpui::Modifiers {
                alt: true,
                ..Default::default()
            };
        let plain = !mods.control && !mods.alt && !mods.platform && !mods.function;
        let in_file = self.listing.file().is_some();
        if in_file && !mods.modified() {
            let step = match stroke.key.as_str() {
                "left" => Some(-4.),
                "right" => Some(4.),
                _ => None,
            };
            if let Some(cells) = step {
                self.scroll_file_x(cells);
                cx.notify();
                cx.stop_propagation();
                return;
            }
        }
        let typed = stroke
            .key_char
            .as_deref()
            .filter(|_| plain)
            .and_then(|text| text.chars().next().filter(|_| text.chars().count() == 1));
        let key = match (stroke.key.as_str(), alt_only, mods.modified()) {
            ("up", true, true) => Key::AltUp,
            ("left", true, true) => Key::AltLeft,
            ("right", true, true) => Key::AltRight,
            ("up", false, false) => Key::Up,
            ("down", false, false) => Key::Down,
            ("pageup", false, false) => Key::PageUp,
            ("pagedown", false, false) => Key::PageDown,
            ("home", false, false) => Key::Home,
            ("end", false, false) => Key::End,
            ("enter", false, false) => Key::Enter,
            ("backspace", false, false) => Key::Backspace,
            ("escape", false, false) => Key::Esc,
            // Shift alone is allowed: `C` is Copy path:line.
            _ => match typed {
                Some(ch @ ('o' | 'c' | 'C' | 'l' | 'b')) => Key::Char(ch),
                _ => return,
            },
        };
        self.notice = None;
        // The listing stays on screen beside a file; the file's page is the one its keys use.
        self.remember_scroll();
        if in_file {
            self.remember_file_scroll();
        }
        let Some(Ok(read)) = &self.read else { return };
        let before = self.listing.cursor();
        let action = self.listing.key(key, &read.index);
        match action {
            Action::None => return,
            Action::Redraw => {
                let history = matches!(
                    key,
                    Key::AltLeft
                        | Key::AltRight
                        | Key::AltUp
                        | Key::Backspace
                        | Key::Enter
                        | Key::Esc
                );
                if self.listing.file().is_some() {
                    if self.listing.cursor() != before {
                        self.file_scroll.scroll_to_item(
                            self.listing.cursor() as usize - 1,
                            ScrollStrategy::Nearest,
                        );
                    }
                } else if history && !in_file {
                    self.scroll
                        .scroll_to_item_strict(self.listing.scroll(), ScrollStrategy::Top);
                } else {
                    // A moved selection, or a closed file whose listing stayed on screen.
                    self.scroll
                        .scroll_to_item(self.listing.selected(), ScrollStrategy::Nearest);
                }
                if self.listing.file().is_none() {
                    self.loading = None;
                    self.drop_file();
                    self.select_preview(cx);
                }
            }
            Action::LoadFile(path) => self.open_file(path, cx),
            Action::OpenInEditor { path, line } => self.open_in_editor(&path, line, cx),
            Action::GoToLine => self.goto = Some(GoTo::default()),
            Action::CopyLine(line) => {
                let text = self
                    .data
                    .as_ref()
                    .and_then(|data| data.line(line as usize - 1))
                    .map(str::to_owned);
                if let Some(text) = text {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.notice = Some(words::copied_line(line));
                }
            }
            Action::CopyPathLine { path, line } => {
                cx.write_to_clipboard(ClipboardItem::new_string(format!("{path}:{line}")));
                self.notice = Some(words::copied_path_line(&path, line));
            }
            Action::SetBlame(on) => self.apply_blame(on, cx),
            Action::GoToFile => {}
        }
        cx.notify();
        cx.stop_propagation();
    }

    /// `project_editor`, else `editor.command`, else a found GUI editor, at `line`. Started without
    /// a shell and not waited on. No editor, or a failure, shows one line in the file bar.
    fn open_in_editor(&mut self, path: &str, line: u32, cx: &mut Context<Self>) {
        let ProjectSource::Workspace(base) = &self.source else {
            return;
        };
        let Some(template) = editor::chosen(&self.project_editor, &self.editor, || {
            editor::default_editor()
        }) else {
            self.notice = Some(editor::HINT.to_owned());
            return;
        };
        let result = open_external::resolve_in(base, path).and_then(|file| {
            let argv = editor::command(&template, &file, line as usize);
            let Some((program, args)) = argv.split_first() else {
                return Err(open_external::Template::parse(&template)
                    .err()
                    .unwrap_or_else(|| editor::HINT.to_owned()));
            };
            ProcessSpawner {
                system: |path: &Path| cx.open_with_system(path),
            }
            .spawn(program, args)
        });
        self.notice = result.err();
    }

    fn set_sub(&mut self, sub: ProjectSub, window: &mut Window, cx: &mut Context<Self>) {
        self.focus(window, cx);
        self.switch_sub(sub, cx);
    }

    fn switch_sub(&mut self, sub: ProjectSub, cx: &mut Context<Self>) {
        if self.sub == sub {
            return;
        }
        self.sub = sub;
        let root = match &self.source {
            ProjectSource::Workspace(root) => Some(root.as_path()),
            _ => None,
        };
        self.issues.sync(root, sub == ProjectSub::Issues, cx);
        match sub {
            ProjectSub::Files => self.start_watch(cx),
            ProjectSub::Issues => {
                self.watch = None;
                self.image.release();
            }
        }
        cx.notify();
    }

    /// The Files / Issues switch at the left of the header bar.
    fn sub_switch(&self, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .flex()
            .flex_none()
            .h(px(s.button))
            .rounded(px(theme.radii.button))
            .overflow_hidden()
            .border_1()
            .border_color(hsla(c.line))
            .text_size(px(s.text_small))
            .children(
                [
                    (ProjectSub::Files, words::sub_files()),
                    (ProjectSub::Issues, words::sub_issues()),
                ]
                .map(|(sub, label)| {
                    let active = self.sub == sub;
                    let second = sub == ProjectSub::Issues;
                    div()
                        .id(("project-sub-tab", usize::from(second)))
                        .flex()
                        .items_center()
                        .px(px(s.pad_small))
                        .cursor_pointer()
                        .text_color(hsla(if active { c.text } else { c.muted }))
                        .bg(hsla(if active { c.raised } else { c.bar }))
                        .when(second, |el| el.border_l_1().border_color(hsla(c.line)))
                        .hover(|el| el.bg(hsla(c.hover)))
                        .child(label)
                        .on_click(
                            cx.listener(move |view, _, window, cx| view.set_sub(sub, window, cx)),
                        )
                }),
            )
    }

    /// The bar over both sub-tabs.
    fn header_bar(&self) -> Div {
        let s = &self.theme.sizes;
        div()
            .flex_none()
            .h(px(s.bar_height))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .border_b_1()
            .border_color(hsla(self.theme.colors.line))
    }

    fn breadcrumb(&self, root: &Path, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let root_name = root
            .file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy();
        let dir = self.listing.dir();
        let open = self.listing.file().is_some();
        // The crumbs follow the listing; the file ends them only when it is in the folder shown.
        let file =
            self.listing
                .file()
                .map(OpenFile::path)
                .and_then(|path| match path.rsplit_once('/') {
                    Some((parent, name)) => (parent == dir).then_some(name),
                    None => dir.is_empty().then_some(path),
                });
        let crumbs = std::iter::once(("", root_name.as_ref()))
            .chain(
                dir.match_indices('/')
                    .map(|(end, _)| &dir[..end])
                    .chain((!dir.is_empty()).then_some(dir))
                    .map(|path| (path, path.rsplit('/').next().unwrap_or(path))),
            )
            .map(|(path, label)| (path, label, false))
            .chain(file.map(|name| ("", name, true)));
        div()
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .min_w_0()
            .overflow_hidden()
            .children(crumbs.enumerate().map(|(ix, (path, label, is_file))| {
                let current = is_file || (path == dir && !open);
                let path = path.to_owned();
                div()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .gap(px(s.tiny))
                    .when(ix > 0, |el| {
                        el.child(div().flex_none().text_color(hsla(c.faint)).child("/"))
                    })
                    .child(
                        div()
                            .id(("project-crumb", ix))
                            .px(px(s.tiny))
                            .rounded(px(theme.radii.row))
                            .truncate()
                            .text_color(hsla(if current { c.text } else { c.accent }))
                            .child(label.to_owned())
                            .when(!current, |el| {
                                el.cursor_pointer()
                                    .hover(|style| style.bg(hsla(c.hover)))
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.open_dir(&path, window, cx);
                                    }))
                            }),
                    )
            }))
    }

    fn rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(Ok(read)) = &self.read else {
            return Vec::new();
        };
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let open = self.listing.file().map(OpenFile::path);
        range
            .filter_map(|ix| self.listing.rows().get(ix).map(|child| (ix, child)))
            .map(|(ix, child)| {
                let changed = if child.is_dir {
                    read.index.dir_changed(&child.path)
                } else {
                    read.index.change(&child.path).is_some()
                };
                let glyph = if child.is_dir {
                    Icon::Folder
                } else {
                    Icon::File
                };
                // Beside an open file its row is the highlighted one; otherwise the keyboard's.
                let highlighted = match open {
                    Some(open) => child.path == open,
                    None => ix == self.listing.selected(),
                };
                let name = if child.is_dir || highlighted {
                    c.text
                } else {
                    c.muted
                };
                div()
                    .id(("project-row", ix))
                    .w_full()
                    .flex()
                    .items_center()
                    .h(px(self.list_row_height()))
                    .px(px(s.pad_small))
                    .gap(px(s.icon_gap))
                    .rounded(px(theme.radii.row))
                    .text_size(px(s.project_list_text))
                    .when(highlighted, |el| el.bg(hsla(c.raised)))
                    .child(icon(
                        glyph,
                        s.icon,
                        if child.is_dir { c.accent } else { c.faint },
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(name))
                            .child(child.name.clone()),
                    )
                    .when(changed, |el| {
                        el.child(div().flex_none().text_color(hsla(c.warn)).child("•"))
                    })
                    .cursor_pointer()
                    .hover(|style| style.bg(hsla(c.hover)))
                    .on_click({
                        let path = child.path.clone();
                        let is_dir = child.is_dir;
                        cx.listener(move |view, event: &gpui::ClickEvent, window, cx| {
                            if is_dir {
                                view.browse_dir(&path, window, cx);
                            } else {
                                view.focus(window, cx);
                                if event.click_count() >= 2 {
                                    view.open_file(path.clone(), cx);
                                } else {
                                    view.loading = None;
                                    view.notice = None;
                                    view.preview = ProjectPreview::default();
                                    if view.listing.file().is_some() {
                                        view.listing.close_file();
                                        view.drop_file();
                                    }
                                    view.listing.select(ix);
                                    view.select_preview(cx);
                                    cx.notify();
                                }
                            }
                        })
                    })
                    .into_any_element()
            })
            .collect()
    }

    fn message(&self, text: impl Into<SharedString>) -> Div {
        div()
            .px(px(self.theme.sizes.pad))
            .py(px(self.theme.sizes.pad_small))
            .text_color(hsla(self.theme.colors.faint))
            .child(text.into())
    }

    fn preview_actions(&self, cx: &mut Context<Self>) -> Option<Div> {
        let path = self
            .listing
            .selected_child()
            .filter(|child| !child.is_dir)?
            .path
            .clone();
        let editor_path = path.clone();
        let theme = &self.theme;
        Some(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(theme.sizes.pad_small))
                .child(
                    button(theme, "project-preview-open", words::open_file(), false).on_click(
                        cx.listener(move |view, _, _, cx| view.open_file(path.clone(), cx)),
                    ),
                )
                .child(
                    button(
                        theme,
                        "project-preview-editor",
                        words::open_in_editor(),
                        false,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.open_in_editor(&editor_path, 1, cx);
                        cx.notify();
                    })),
                ),
        )
    }

    // ---- the file view ----

    /// Width of the line-number column in cells: wide enough for the last line number.
    fn number_cols(lines: usize) -> usize {
        lines.to_string().len().max(3)
    }

    fn blame_gutter(&self, line: u32, width: f32, now: i64) -> Div {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        let gutter = div()
            .flex()
            .flex_none()
            .items_center()
            .w(px(width))
            .h_full()
            .gap(px(s.pad_small))
            .text_size(px(s.text_small));
        let Some((hunk, commit)) = self.listing.blame().map().and_then(|map| map.line(line)) else {
            return gutter;
        };
        let age = now.saturating_sub(commit.author_time);
        let uncommitted = commit.is_uncommitted();
        let color = if uncommitted {
            c.warn
        } else {
            c.accent
                .fade([0.18, 0.32, 0.50, 0.72, 1.0][heat_bucket(age)])
        };
        gutter
            .child(div().flex_none().w(px(s.tiny)).h_full().bg(hsla(color)))
            .when(hunk_starts_at(hunk, line), |el| {
                el.child(
                    div()
                        .max_w(px(width * 0.45))
                        .truncate()
                        .text_color(hsla(c.text))
                        .child(blame_label(commit, self.attribution.get(&commit.sha))),
                )
                .when(!uncommitted, |el| {
                    el.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(c.muted))
                            .child(commit.summary.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(hsla(c.faint))
                            .child(relative_age(age)),
                    )
                })
            })
    }

    /// The rows of lines `range` (0-based): blame gutter, number, and highlighted text. Only these lines
    /// are lexed and shaped, so the cost does not depend on the size of the file.
    fn code_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(data) = &self.data else {
            return Vec::new();
        };
        // The list measures line 0 on every frame: that single row never moves the window.
        let single = range.len() <= 1;
        if !single && !self.tokens.covers(&range) {
            let first = range.start.saturating_sub(TOKEN_MARGIN);
            let count = range.end + TOKEN_MARGIN - first;
            self.tokens = TokenWindow {
                first,
                rows: data.tokens(first, count),
            };
        }
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let cell = self.code.cell;
        let number_w = Self::number_cols(data.lines()) as f32 * cell.width;
        let blame_on = self.listing.blame_on();
        let gutter_w = s.jobs_agent_width + s.jobs_model_width + s.jobs_duration_width;
        let row_w = s.pad
            + number_w
            + s.pad
            + data.max_cols as f32 * cell.width
            + s.pad
            + if blame_on { gutter_w + s.pad } else { 0. };
        let pinned = self.listing.pinned_job();
        let now = Utc::now().timestamp();
        let colors: [Hsla; 8] = [
            TokenClass::Plain,
            TokenClass::Keyword,
            TokenClass::Type,
            TokenClass::String,
            TokenClass::Number,
            TokenClass::Attribute,
            TokenClass::Comment,
            TokenClass::Punctuation,
        ]
        .map(|class| hsla(class_color(class, theme)));
        let cursor = self.listing.cursor() as usize - 1;
        range
            .filter_map(|ix| data.line(ix).map(|line| (ix, line)))
            .map(|(ix, line)| {
                let lexed;
                let tokens: &[Token] = if single {
                    lexed = data.tokens(ix, 1);
                    lexed.first().map_or(&[], Vec::as_slice)
                } else {
                    self.tokens.row(ix)
                };
                let row = project_file::row_spans(line, tokens);
                let highlights = row
                    .spans
                    .iter()
                    .filter(|span| span.class != TokenClass::Plain)
                    .map(|span| {
                        (
                            span.range.clone(),
                            HighlightStyle {
                                color: Some(colors[span.class as usize]),
                                ..Default::default()
                            },
                        )
                    })
                    .collect::<Vec<_>>();
                let here = ix == cursor;
                let number = ix as u32 + 1;
                let pinned = pinned.is_some_and(|job| {
                    self.listing
                        .blame()
                        .map()
                        .and_then(|map| map.line(number))
                        .and_then(|(_, commit)| self.attribution.get(&commit.sha))
                        .and_then(|attribution| attribution.origin.job_id())
                        == Some(job)
                });
                div()
                    .id(("project-line", ix))
                    .flex()
                    .flex_none()
                    .items_center()
                    .h(px(cell.height))
                    .w(px(row_w))
                    .px(px(s.pad))
                    .gap(px(s.pad))
                    .whitespace_nowrap()
                    .when(here, |el| el.bg(hsla(c.raised)))
                    .when(pinned, |el| {
                        el.bg(hsla(c.accent.fade(if here { 0.22 } else { 0.12 })))
                    })
                    .when(blame_on, |el| {
                        el.child(self.blame_gutter(number, gutter_w, now))
                    })
                    .child(
                        div()
                            .flex_none()
                            .w(px(number_w))
                            .text_right()
                            .text_color(hsla(if here { c.text } else { c.faint }))
                            .child(SharedString::from(number.to_string())),
                    )
                    .child(StyledText::new(row.text).with_highlights(highlights))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.focus(window, cx);
                        view.remember_file_scroll();
                        view.listing.set_cursor(number);
                        if view.listing.blame_on() {
                            view.listing.show_card(number);
                        }
                        if let Some(path) = view.listing.file().map(|file| file.path().to_owned()) {
                            view.load_claims(path, number as usize, cx);
                        }
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect()
    }

    fn blame_toggle(&self, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .flex()
            .flex_none()
            .h(px(s.button))
            .rounded(px(theme.radii.button))
            .overflow_hidden()
            .border_1()
            .border_color(hsla(c.line))
            .children(
                [(false, words::mode_code()), (true, words::mode_blame())].map(|(on, label)| {
                    let active = self.listing.blame_on() == on;
                    div()
                        .id(("project-blame-mode", usize::from(on)))
                        .flex()
                        .items_center()
                        .px(px(s.pad_small))
                        .cursor_pointer()
                        .text_color(hsla(if active { c.text } else { c.muted }))
                        .bg(hsla(if active { c.raised } else { c.bar }))
                        .when(on, |el| el.border_l_1().border_color(hsla(c.line)))
                        .hover(|el| el.bg(hsla(c.hover)))
                        .child(label)
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.focus(window, cx);
                            if let Action::SetBlame(on) = view.listing.set_blame(on) {
                                view.apply_blame(on, cx);
                                cx.notify();
                            }
                        }))
                }),
            )
    }

    /// The top line of the file pane: the file's name, what it is, and the buttons.
    fn file_bar(&self, file: &OpenFile, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let size = |bytes: u64| project_file::human_bytes(bytes);
        let mut facts = match file {
            OpenFile::Text { lines, .. } => vec![
                words::lines_count(&project_file::grouped(*lines as usize)),
                size(self.data.as_ref().map_or(0, |data| data.bytes)),
            ],
            OpenFile::TooLarge {
                bytes, shown_lines, ..
            } => vec![words::large_file(
                &size(*bytes),
                &project_file::grouped(*shown_lines as usize),
            )],
            OpenFile::Binary { bytes, .. } => {
                vec![words::binary_file().to_owned(), size(*bytes)]
            }
            OpenFile::Image { bytes, .. } => {
                let mut facts = vec![words::image_file().to_owned(), size(*bytes)];
                facts.extend(
                    self.image_size
                        .map(|(width, height)| format!("{width} × {height} px")),
                );
                facts
            }
        };
        if let Some(data) = &self.data {
            facts.push(data.language_name().to_owned());
            if let Some(reason) = data.plain_reason {
                facts.push(words::shown_plain(reason));
            }
            if data.lossy {
                facts.push(words::not_utf8().to_owned());
            }
        }
        let name = file
            .path()
            .rsplit('/')
            .next()
            .unwrap_or(file.path())
            .to_owned();
        let path = file.path().to_owned();
        let line = self.listing.cursor().max(1);
        div()
            .flex_none()
            .h(px(s.bar_height))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .px(px(s.pad))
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
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(c.text))
                            .child(name),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(c.faint))
                            .child(facts.join(" · ")),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .children(self.notice.clone().map(|notice| {
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(c.warn))
                            .child(notice)
                    }))
                    .when(file.can_blame() && !self.listing.removed(), |el| {
                        el.child(self.blame_toggle(cx))
                    })
                    .child(
                        button(theme, "project-open-editor", words::open_in_editor(), false)
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.open_in_editor(&path, line, cx);
                                cx.notify();
                            })),
                    ),
            )
    }

    fn blame_card(&self, cx: &mut Context<Self>) -> Option<Div> {
        let line = self.listing.card()?;
        let (_, commit) = self.listing.blame().map()?.line(line)?;
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let attribution = self.attribution.get(&commit.sha);
        let title = blame_label(commit, attribution);
        let card = div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_t_1()
            .border_color(hsla(c.line))
            .bg(hsla(c.raised))
            .text_size(px(s.text_small));
        if commit.is_uncommitted() {
            return Some(card.child(title));
        }
        let date = DateTime::from_timestamp(commit.author_time, 0).map_or_else(
            || words::unknown_date().to_owned(),
            |date| {
                date.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            },
        );
        let pin = attribution
            .and_then(|attribution| attribution.origin.job_id())
            .map(|job| {
                let pinned = self.listing.pinned_job() == Some(job);
                let job = (!pinned).then(|| job.to_owned());
                button(
                    theme,
                    "project-pin-job",
                    if pinned {
                        words::unpin_job()
                    } else {
                        words::pin_job()
                    },
                    pinned,
                )
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.focus(window, cx);
                    view.listing.pin_job(job.clone());
                    cx.notify();
                }))
            });
        Some(
            card.child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().truncate().child(title))
                    .child(div().truncate().child(commit.summary.clone()))
                    .child(
                        div()
                            .truncate()
                            .text_color(hsla(c.muted))
                            .child(format!("{} · {date}", commit.sha)),
                    ),
            )
            .children(pin),
        )
    }

    fn file_body(&mut self, file: &OpenFile, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        if self.listing.removed() {
            return self.message(words::file_removed()).into_any_element();
        }
        match file {
            OpenFile::Text { lines: 0, .. } => self.message(words::file_empty()).into_any_element(),
            OpenFile::Text { .. } | OpenFile::TooLarge { .. } => {
                let lines = file.line_count() as usize;
                let cell = self.code.cell;
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .font(self.code.font.clone())
                    .text_size(px(cell.font_size))
                    .line_height(px(cell.height))
                    .text_color(hsla(c.text))
                    .children(match self.listing.blame() {
                        BlameState::Loading(_) => Some(self.message(words::blaming())),
                        BlameState::Failed(reason) => {
                            Some(self.message(reason.clone()).text_color(hsla(c.warn)))
                        }
                        _ => None,
                    })
                    .child(
                        uniform_list(
                            "project-lines",
                            lines,
                            cx.processor(|view, range, _, cx| view.code_rows(range, cx)),
                        )
                        .with_horizontal_sizing_behavior(
                            ListHorizontalSizingBehavior::Unconstrained,
                        )
                        .track_scroll(&self.file_scroll)
                        .flex_1()
                        .min_h_0(),
                    )
                    .children(self.goto.as_ref().map(|goto| {
                        div()
                            .flex_none()
                            .h(px(s.bar_height))
                            .flex()
                            .items_center()
                            .gap(px(s.pad_small))
                            .px(px(s.pad))
                            .border_t_1()
                            .border_color(hsla(c.line))
                            .bg(hsla(c.raised))
                            .child(
                                div()
                                    .text_color(hsla(c.faint))
                                    .child(words::go_to_line(lines)),
                            )
                            .child(
                                div()
                                    .text_color(hsla(c.text))
                                    .child(format!("{}▏", goto.text())),
                            )
                    }))
                    .children(self.blame_card(cx))
                    .children(render_claims_panel(
                        &self.claims,
                        &theme,
                        &self.code.font,
                        "project-claims",
                        |view, window, cx| {
                            view.focus(window, cx);
                            view.clear_claims(cx);
                        },
                        cx,
                    ))
                    .into_any_element()
            }
            OpenFile::Binary { bytes, path } => {
                let reveal = self.reveal_path(path);
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(s.pad))
                    .child(
                        div()
                            .text_color(hsla(c.muted))
                            .child(words::binary_file_size(&project_file::human_bytes(*bytes))),
                    )
                    .children(reveal.map(|target| {
                        button(&theme, "project-reveal", words::show_in_folder(), false)
                            .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&target)))
                    }))
                    .into_any_element()
            }
            OpenFile::Image { .. } => {
                let fallback = {
                    let faint = hsla(c.faint);
                    move || {
                        div()
                            .text_color(faint)
                            .child(words::image_failed())
                            .into_any_element()
                    }
                };
                let drawn = self.image.draw(|| OpenImageCache::new(cx));
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .p(px(s.pad))
                    .bg(hsla(c.canvas_dot))
                    .children(drawn.map(|(path, cache)| {
                        img(path.to_path_buf())
                            .image_cache(cache)
                            .object_fit(ObjectFit::Contain)
                            .w_full()
                            .h_full()
                            .with_fallback(fallback)
                    }))
                    .into_any_element()
            }
        }
    }

    /// The real path of `relative` for "Show in folder".
    fn reveal_path(&self, relative: &str) -> Option<PathBuf> {
        match &self.source {
            ProjectSource::Workspace(root) => {
                crate::state::open_external::resolve_in(root, relative).ok()
            }
            _ => None,
        }
    }
}

/// Bottom panel listing the claims that quote the clicked code line.
pub(super) fn render_claims_panel(
    claims: &LineClaimsState,
    theme: &Theme,
    code_font: &Font,
    id_prefix: &'static str,
    on_close: impl Fn(&mut ProjectView, &mut Window, &mut Context<ProjectView>) + 'static,
    cx: &mut Context<ProjectView>,
) -> Option<Div> {
    let (file, line) = claims.target()?;
    let s = &theme.sizes;
    let c = &theme.colors;
    let header = div()
        .flex_none()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(s.pad_small))
        .px(px(s.pad))
        .py(px(s.tiny))
        .border_b_1()
        .border_color(hsla(c.line_soft))
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .text_color(hsla(c.text))
                .child(line_claims::words::title(file, line)),
        )
        .child(
            div()
                .id((id_prefix, 0usize))
                .flex_none()
                .px(px(s.pad_small))
                .py(px(s.tiny))
                .rounded(px(theme.radii.row))
                .cursor_pointer()
                .text_color(hsla(c.muted))
                .hover(|style| style.bg(hsla(c.hover)).text_color(hsla(c.text)))
                .child(line_claims::words::close())
                .on_click(cx.listener(move |view, _, window, cx| on_close(view, window, cx))),
        );
    let body = div()
        .id((id_prefix, 1usize))
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .px(px(s.pad))
        .py(px(s.pad_small))
        .flex()
        .flex_col()
        .gap(px(s.pad_small));
    let body = match claims.load() {
        LineClaimsLoad::Loading => body.child(
            div()
                .text_color(hsla(c.muted))
                .child(line_claims::words::loading()),
        ),
        LineClaimsLoad::Failed(error) => body.child(
            div()
                .text_color(hsla(c.warn))
                .child(line_claims::words::failed(error)),
        ),
        LineClaimsLoad::Ready(snapshot) if snapshot.is_empty() => body.child(
            div()
                .text_color(hsla(c.muted))
                .child(line_claims::words::none()),
        ),
        LineClaimsLoad::Ready(snapshot) => body
            .children(
                snapshot
                    .claims
                    .iter()
                    .map(|claim| claim_item(claim, theme, code_font)),
            )
            .children(snapshot.unreadable.iter().map(|bad| {
                div()
                    .flex()
                    .items_start()
                    .gap(px(s.pad_small))
                    .p(px(s.pad_small))
                    .rounded(px(theme.radii.row))
                    .bg(hsla(c.bar))
                    .border_1()
                    .border_color(hsla(c.warn.fade(0.45)))
                    .child(pill(
                        theme,
                        line_claims::words::needs_look(),
                        c.warn,
                        c.warn.alpha(theme.opacity.pill_soft),
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(hsla(c.warn))
                            .child(line_claims::words::unreadable(&bad.id, &bad.error)),
                    )
            })),
    };
    Some(
        div()
            .flex_none()
            .flex()
            .flex_col()
            .max_h(px(260.))
            .border_t_1()
            .border_color(hsla(c.line))
            .bg(hsla(c.raised))
            .text_size(px(s.text_small))
            .line_height(px(s.text_small * 1.4))
            .text_color(hsla(c.text))
            .child(header)
            .child(body),
    )
}

fn claim_item(claim: &LineClaim, theme: &Theme, code_font: &Font) -> Div {
    let s = &theme.sizes;
    let c = &theme.colors;
    let badge = if claim.needs_look {
        pill(
            theme,
            line_claims::words::needs_look(),
            c.warn,
            c.warn.alpha(theme.opacity.pill_soft),
        )
    } else {
        pill(
            theme,
            line_claims::words::current(),
            c.good,
            c.good.alpha(theme.opacity.pill_soft),
        )
    };
    let meta: Vec<&str> = [
        Some(claim.id.as_str()),
        Some(claim.writer.as_str()),
        claim.job.as_deref(),
        Some(claim.created.as_str()),
    ]
    .into_iter()
    .flatten()
    .filter(|part| !part.is_empty())
    .collect();
    div()
        .flex()
        .flex_col()
        .gap(px(s.tiny))
        .p(px(s.pad_small))
        .rounded(px(theme.radii.row))
        .bg(hsla(c.bar))
        .border_1()
        .border_color(hsla(if claim.needs_look {
            c.warn.fade(0.45)
        } else {
            c.line_soft
        }))
        .child(
            div()
                .flex()
                .items_start()
                .gap(px(s.pad_small))
                .child(badge)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(hsla(c.text))
                        .child(claim.text.clone()),
                ),
        )
        .when(!meta.is_empty(), |el| {
            el.child(div().text_color(hsla(c.faint)).child(meta.join(" · ")))
        })
        .children(
            claim
                .evidence
                .iter()
                .map(|evidence| evidence_item(evidence, theme, code_font)),
        )
}

fn evidence_item(evidence: &LineEvidence, theme: &Theme, code_font: &Font) -> Div {
    let s = &theme.sizes;
    let c = &theme.colors;
    match &evidence.status {
        EvidenceStatus::Current {
            file,
            line,
            end_line,
        } => div()
            .text_color(hsla(c.muted))
            .child(line_claims::place_range(
                file,
                *line,
                *end_line,
                evidence.symbol.as_deref(),
            )),
        EvidenceStatus::NeedsLook { reason } => div()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .child(
                div()
                    .text_color(hsla(c.warn))
                    .child(line_claims::words::needs_look_reason(reason)),
            )
            .child(
                div()
                    .text_color(hsla(c.faint))
                    .child(line_claims::quoted_from(evidence)),
            )
            .when(!evidence.excerpt.is_empty(), |el| {
                el.child(
                    div()
                        .px(px(s.pad_small))
                        .py(px(s.tiny))
                        .rounded(px(theme.radii.row))
                        .bg(hsla(c.base))
                        .border_1()
                        .border_color(hsla(c.line_soft))
                        .font(code_font.clone())
                        .text_color(hsla(c.muted))
                        .child(evidence.excerpt.clone()),
                )
            }),
    }
}

impl Render for ProjectView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let started = Instant::now();
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        if self.sub == ProjectSub::Issues {
            let header = self.header_bar().child(self.sub_switch(cx));
            let issues = self.issues.render(&theme, &self.source, cx);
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
                .child(issues);
        }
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
        let header = match &self.source {
            ProjectSource::Workspace(root) => Some(
                self.header_bar()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(s.pad_small))
                            .min_w_0()
                            .child(self.sub_switch(cx))
                            .child(self.breadcrumb(root, cx)),
                    )
                    .children(index.and_then(|read| read.git_label.as_ref()).map(|label| {
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(c.faint))
                            .text_size(px(s.text_small))
                            .child(label.clone())
                    })),
            ),
            _ => None,
        };

        let list = match (&self.source, &self.read) {
            (ProjectSource::NoRoom, _) => self.message(words::select_room()).into_any_element(),
            (ProjectSource::Loading, _) => self.message(words::reading_room()).into_any_element(),
            (ProjectSource::Unavailable, _) => {
                self.message(words::unavailable()).into_any_element()
            }
            (_, None) => self.message(words::reading_project()).into_any_element(),
            (_, Some(Err(error))) => self.message(error.clone()).into_any_element(),
            (_, Some(Ok(_))) if self.listing.rows().is_empty() => {
                self.message(words::folder_empty()).into_any_element()
            }
            (_, Some(Ok(_))) => uniform_list(
                "project-rows",
                self.listing.rows().len(),
                cx.processor(|view, range, _, cx| view.rows(range, cx)),
            )
            .track_scroll(&self.scroll)
            .flex_1()
            .min_h_0()
            .w_full()
            .px(px(s.pad_small))
            .py(px(s.tiny))
            .into_any_element(),
        };
        // The listing shows why a file did not open; an open file shows it in its bar.
        let listing_notice = file
            .is_none()
            .then(|| self.notice.clone())
            .flatten()
            .map(|notice| self.message(notice).text_color(hsla(c.warn)));
        let preview_pane = (file_view.is_none() && index.is_some()).then(|| {
            let actions = self.preview_actions(cx);
            self.preview
                .render(&theme, &self.code.font, self.code.cell, actions, cx)
        });
        let list_pane = div()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .map(|el| {
                if file_view.is_some() || preview_pane.is_some() {
                    el.flex_none()
                        .w(px(s.project_list_width))
                        .max_w(relative(0.65))
                } else {
                    el.flex_1().min_w_0()
                }
            })
            .children(listing_notice)
            .child(list);
        // Beside the listing, split from it by a line: the file's bar and its body.
        let file_pane = file_view.map(|(bar, body)| {
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .overflow_hidden()
                .border_l_1()
                .border_color(hsla(c.line))
                .child(bar)
                .child(body)
        });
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
            .children(header)
            .when(index.is_some_and(|read| read.index.capped), |el| {
                el.child(self.message(words::showing_up_to(self.file_cap)))
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(list_pane)
                    .children(file_pane.or(preview_pane)),
            )
            .children(frame)
    }
}

// Cheap signals for the listing. An open image is checked on the same tick; refreshing an open
// text file will use the same active tab lifecycle.
struct FolderStamp {
    workspace: [Option<SystemTime>; 2],
    folder: [Option<SystemTime>; 2],
    git: [Option<SystemTime>; 4],
}

impl FolderStamp {
    fn read(root: &Path, dir: &str, git: Option<&GitFolder>) -> Self {
        let mtime = |path: &Path| fs::metadata(path).and_then(|meta| meta.modified()).ok();
        let folder_times = |path: &Path| [mtime(path), mtime(&path.join(".gitignore"))];
        let workspace = folder_times(root);
        let folder = if dir.is_empty() {
            workspace
        } else {
            folder_times(&root.join(dir))
        };
        let git = git.map_or([None; 4], |git| {
            let head = git.dir.join("HEAD");
            let head_time = mtime(&head);
            let ref_time = fs::read_to_string(head).ok().and_then(|head| {
                let reference = head.trim_end().strip_prefix("ref: refs/")?;
                mtime(&git.common.join("refs").join(reference))
            });
            [
                head_time,
                mtime(&git.dir.join("index")),
                mtime(&git.common.join("packed-refs")),
                ref_time,
            ]
        });
        Self {
            workspace,
            folder,
            git,
        }
    }

    fn changed_since(&self, previous: &Self, same_folder: bool) -> bool {
        // Navigation starts a new baseline for the shown folder's timestamps.
        self.workspace != previous.workspace
            || self.git != previous.git
            || (same_folder && self.folder != previous.folder)
    }
}

struct GitFolder {
    dir: PathBuf,
    common: PathBuf,
    prefix: String,
}

impl GitFolder {
    fn find(root: &Path) -> Option<Self> {
        let paths = git(
            root,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--absolute-git-dir",
                "--git-common-dir",
                "--show-prefix",
            ],
        )
        .ok()?;
        let paths = String::from_utf8_lossy(&paths);
        let mut lines = paths.split('\n');
        Some(Self {
            dir: lines.next()?.into(),
            common: lines.next()?.into(),
            prefix: lines.next()?.to_owned(),
        })
    }
}

struct ProjectRead {
    index: PathIndex,
    git_label: Option<String>,
    took: Duration,
}

impl ProjectRead {
    fn load(root: &Path, repo: Option<&GitFolder>, cap: usize) -> Result<Self, String> {
        let start = Instant::now();
        if !root.is_dir() {
            return Err(words::workspace_unavailable().into());
        }
        let (index, git_label) = if let Some(repo) = repo {
            let paths = git(
                root,
                &[
                    "ls-files",
                    "-z",
                    "--cached",
                    "--others",
                    "--exclude-standard",
                ],
            )?;
            let status = git(
                root,
                &[
                    "status",
                    "--porcelain=v2",
                    "--branch",
                    "--untracked-files=all",
                    "-z",
                    "--",
                    ".",
                ],
            )?;
            let mut changes = project_tree::parse_status(&status);
            changes.retain_mut(|change| {
                let Some(path) = change.path.strip_prefix(&repo.prefix) else {
                    return false;
                };
                change.path = path.to_owned();
                true
            });
            // ls-files still lists a tracked file deleted in the working directory.
            let removed: HashSet<_> = changes
                .iter()
                .filter(|change| {
                    matches!(
                        change.change,
                        Change::Deleted | Change::Renamed | Change::Conflicted
                    )
                })
                .filter(|change| {
                    fs::symlink_metadata(root.join(&change.path))
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                })
                .map(|change| change.path.as_str())
                .collect();
            let mut paths = project_tree::parse_ls_files(&paths);
            paths.retain(|path| !removed.contains(path.as_str()));
            let mut index = PathIndex::new(paths, cap);
            index.apply_status(&changes);
            (index, Some(git_label(&status, changes.len())))
        } else {
            (project_tree::walk_dir(root, cap), None)
        };
        Ok(Self {
            index,
            git_label,
            took: start.elapsed(),
        })
    }
}

pub(super) fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = roomia_platform::programs::git()
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["-c", "core.quotePath=false", "-c", "core.fsmonitor=false"])
        .args(args)
        .output()
        .map_err(|error| words::could_not_run_git(&error.to_string()))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

fn git_label(status: &[u8], changes: usize) -> String {
    let mut branch = None;
    let mut oid = None;
    for record in status
        .split(|byte| *byte == 0)
        .take_while(|record| record.starts_with(b"#"))
    {
        if let Some(head) = record.strip_prefix(b"# branch.head ")
            && head != b"(detached)"
        {
            branch = Some(String::from_utf8_lossy(head));
        }
        if let Some(head) = record.strip_prefix(b"# branch.oid ")
            && let Some(short) = head
                .get(..7)
                .filter(|sha| sha.iter().all(u8::is_ascii_hexdigit))
        {
            oid = Some(String::from_utf8_lossy(short));
        }
    }
    let changed = (changes > 0).then(|| words::changed_count(changes));
    branch
        .iter()
        .map(|value| value.as_ref())
        .chain(oid.iter().map(|value| value.as_ref()))
        .chain(changed.as_deref())
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blame_label_names_the_origin() {
        let mut commit = BlameCommit {
            sha: "abc".into(),
            author: " Outside Author ".into(),
            ..BlameCommit::default()
        };
        let mut attribution = CommitAttribution {
            origin: Origin::Job {
                id: "abc12".into(),
                mark: roomia_core::attribution::JobMark::Trailer,
                merge: false,
                merged_by: None,
                agent: None,
                model: None,
            },
            agent: Some("codex".into()),
        };
        assert_eq!(blame_label(&commit, Some(&attribution)), "codex · abc12");
        attribution.agent = None;
        assert_eq!(blame_label(&commit, Some(&attribution)), "Roomia job abc12");
        attribution.origin = Origin::Leader {
            account: "leader".into(),
        };
        assert_eq!(
            blame_label(&commit, Some(&attribution)),
            "Roomia leader (leader)"
        );
        attribution.origin = Origin::Unmarked {
            author: commit.author.clone(),
        };
        assert_eq!(blame_label(&commit, Some(&attribution)), "Outside Author");
        commit.sha = "0".repeat(40);
        assert_eq!(blame_label(&commit, None), "Uncommitted");
    }

    #[test]
    fn relative_blame_age_uses_whole_units() {
        assert_eq!(relative_age(-1), "just now");
        assert_eq!(relative_age(59), "just now");
        assert_eq!(relative_age(60), "1 minute ago");
        assert_eq!(relative_age(3600), "1 hour ago");
        assert_eq!(relative_age(2 * DAY + 17), "2 days ago");
        assert_eq!(relative_age(30 * DAY), "1 month ago");
        assert_eq!(relative_age(730 * DAY), "2 years ago");
    }

    #[test]
    fn heat_increases_for_newer_commits() {
        for (age, bucket) in [(365 * DAY, 0), (90 * DAY, 1), (30 * DAY, 2), (7 * DAY, 3)] {
            assert_eq!(heat_bucket(age), bucket);
            assert_eq!(heat_bucket(age - 1), bucket + 1);
        }
    }

    #[test]
    fn blame_heading_belongs_to_the_first_displayed_line_of_each_hunk() {
        let hunk = BlameHunk {
            sha: "abc".into(),
            orig_line: 1,
            final_line: 3,
            count: 2,
            filename: "file.txt".into(),
            previous: None,
        };
        assert!(!hunk_starts_at(&hunk, 1));
        assert!(hunk_starts_at(&hunk, 3));
        assert!(!hunk_starts_at(&hunk, 4));
        assert!(hunk_starts_at(
            &BlameHunk {
                final_line: 5,
                ..hunk
            },
            5
        ));
    }

    #[test]
    fn toggle_starts_blame_and_drops_the_cancelled_generation() {
        let workspace = tempfile::tempdir().unwrap();
        let mut listing = ProjectTab::new(false);
        listing.show_file(OpenFile::TooLarge {
            path: "file.txt".into(),
            bytes: 100,
            shown_lines: 2,
        });
        assert!(prepare_blame(&mut listing, workspace.path()).is_none());
        assert_eq!(listing.set_blame(true), Action::SetBlame(true));
        let (old, request) = prepare_blame(&mut listing, workspace.path()).unwrap();
        assert_eq!(request.repo, workspace.path());
        assert_eq!(request.path, Path::new("file.txt"));
        assert_eq!(request.lines, Some((1, 2)));
        assert!(matches!(listing.blame(), BlameState::Loading(_)));
        assert_eq!(listing.set_blame(false), Action::SetBlame(false));
        assert_eq!(listing.set_blame(true), Action::SetBlame(true));
        let (current, _) = prepare_blame(&mut listing, workspace.path()).unwrap();
        assert!(!listing.blame_cached(old, BlameMap::default()));
        assert!(!listing.blame_done(old, Err("stale error".into())));
        assert!(matches!(listing.blame(), BlameState::Loading(_)));
        assert!(listing.blame_cached(current, BlameMap::default()));
        assert!(matches!(listing.blame(), BlameState::Ready(_)));
    }

    #[test]
    fn saves_blame_in_the_existing_theme() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("theme.toml");
        fs::write(&path, "[layout]\nmemory_list_open = false\n").unwrap();
        for on in [true, false] {
            save_blame_preference(&path, on).unwrap();
            let theme = Theme::parse(&fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(theme.layout.project_blame, on);
            assert!(!theme.layout.memory_list_open);
        }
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

    #[test]
    fn token_window_covers_only_the_lines_it_lexed() {
        let window = TokenWindow {
            first: 10,
            rows: vec![Vec::new(); 5],
        };
        assert!(window.covers(&(10..15)));
        assert!(window.covers(&(12..13)));
        assert!(!window.covers(&(9..12)));
        assert!(!window.covers(&(14..16)));
        assert!(window.row(9).is_empty() && window.row(40).is_empty());
    }

    #[test]
    fn listing_stamp_uses_folder_times_only_for_the_same_folder() {
        let mut previous = FolderStamp {
            workspace: [None; 2],
            folder: [None; 2],
            git: [None; 4],
        };
        let stamp = FolderStamp {
            folder: [Some(SystemTime::UNIX_EPOCH), None],
            ..previous
        };
        assert!(!stamp.changed_since(&previous, false));
        assert!(stamp.changed_since(&previous, true));

        previous.workspace[1] = Some(SystemTime::UNIX_EPOCH);
        assert!(stamp.changed_since(&previous, false));
        previous.workspace = stamp.workspace;
        previous.git[0] = Some(SystemTime::UNIX_EPOCH);
        assert!(stamp.changed_since(&previous, false));
    }

    #[test]
    fn listing_uses_the_working_directory_and_workspace_relative_status() {
        let repo = tempfile::tempdir().unwrap();
        let workspace = repo.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        git(repo.path(), &["init", "--initial-branch=main"]).unwrap();
        for name in ["tracked.txt", "removed.txt", ".gitignore"] {
            fs::write(workspace.join(name), "ignored.txt\n").unwrap();
        }
        git(repo.path(), &["add", "workspace"]).unwrap();
        fs::remove_file(workspace.join("removed.txt")).unwrap();
        fs::write(workspace.join("new.txt"), "").unwrap();
        fs::write(workspace.join("ignored.txt"), "").unwrap();
        fs::write(repo.path().join("outside.txt"), "").unwrap();

        let git = GitFolder::find(&workspace).unwrap();
        let read = ProjectRead::load(&workspace, Some(&git), 10).unwrap();
        let rows = read.index.children("");
        let names: Vec<_> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, [".gitignore", "new.txt", "tracked.txt"]);
        assert_eq!(read.index.change("new.txt"), Some(Change::Untracked));
        assert_eq!(read.index.change("tracked.txt"), Some(Change::Added));
        assert_eq!(read.git_label.as_deref(), Some("main · 4 changed"));

        let untracked = repo.path().join("untracked");
        fs::create_dir(&untracked).unwrap();
        fs::write(untracked.join("new.txt"), "").unwrap();
        let git = GitFolder::find(&untracked).unwrap();
        let read = ProjectRead::load(&untracked, Some(&git), 10).unwrap();
        assert_eq!(read.index.change("new.txt"), Some(Change::Untracked));
    }
}

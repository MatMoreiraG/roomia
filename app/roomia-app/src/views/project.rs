//! The Project pane owns its navigation and watcher. Only this entity is notified by a read.

use std::{
    cell::RefCell,
    collections::HashSet,
    fs,
    ops::Range,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use gpui::{
    AnyElement, App, ClipboardItem, Context, Div, FocusHandle, Font, HighlightStyle, Hsla,
    IntoElement, ListHorizontalSizingBehavior, ObjectFit, ParentElement, Render, ScrollStrategy,
    SharedString, Styled, StyledImage, StyledText, Task, UniformListScrollHandle, Window, canvas,
    div, img, point, prelude::*, px, uniform_list,
};
use roomia_term::element::{CellMetrics, terminal_font};

use super::widgets::{Icon, button, hsla, icon};
use crate::{
    state::{
        highlight::{Token, TokenClass, class_color},
        open_external::{Launch, ProcessSpawner, Spawner},
        project::{Action, Key, OpenFile, ProjectTab, editor_launch},
        project_file::{self, FileData, GoTo, GoToKey, Limits, Loaded},
        project_tree::{self, Change, PathIndex},
    },
    theme::Theme,
};

/// What the Project pane takes from the app's settings and hardware level.
pub(super) struct ProjectConfig {
    pub every: Duration,
    pub file_cap: usize,
    /// `editor.command`; empty means the system's default app.
    pub editor: String,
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

pub(super) struct ProjectView {
    source: ProjectSource,
    theme: Arc<Theme>,
    listing: ProjectTab,
    read: Option<Result<ProjectRead, String>>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    every: Duration,
    file_cap: usize,
    watch: Option<Task<()>>,

    editor: String,
    limits: Limits,
    code: Code,
    /// The open text file's lines; `None` for the listing and for files without text.
    data: Option<FileData>,
    /// The real path of the open image.
    image: Option<PathBuf>,
    image_size: Option<(u32, u32)>,
    file_scroll: UniformListScrollHandle,
    tokens: TokenWindow,
    /// A file is being read off-thread. Dropping the task cancels it.
    loading: Option<Task<()>>,
    /// Why the last file could not be opened, or what the last `o` / `c` did.
    notice: Option<String>,
    goto: Option<GoTo>,
    frames: Option<Rc<RefCell<FrameLog>>>,
}

impl ProjectView {
    pub(super) fn new(theme: Arc<Theme>, cx: &mut Context<Self>) -> Self {
        Self {
            source: ProjectSource::NoRoom,
            listing: ProjectTab::new(true),
            read: None,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            every: Duration::ZERO,
            file_cap: 0,
            watch: None,
            editor: String::new(),
            limits: Limits::from_knobs(2, 20_000),
            code: Code::new(&theme, cx),
            theme,
            data: None,
            image: None,
            image_size: None,
            file_scroll: UniformListScrollHandle::new(),
            tokens: TokenWindow::default(),
            loading: None,
            notice: None,
            goto: None,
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
            every,
            file_cap,
            editor,
            limits,
        } = config;
        self.theme = theme.clone();
        self.every = every;
        self.editor = editor;
        self.limits = limits;
        if self.code.key != Code::key(theme) {
            self.code = Code::new(theme, cx);
        }
        if self.source != source {
            self.source = source;
            self.listing = ProjectTab::new(true);
            self.read = None;
            self.scroll = UniformListScrollHandle::new();
            self.watch = None;
            self.drop_file();
            self.loading = None;
            self.notice = None;
        }
        if self.file_cap != file_cap {
            self.file_cap = file_cap;
            self.watch = None;
        }
        if !shown {
            // Dropping the task stops its timer and prevents an in-flight read from publishing.
            self.watch = None;
        } else if self.watch.is_none()
            && let ProjectSource::Workspace(root) = &self.source
        {
            self.watch = Some(Self::watch(root.clone(), file_cap, cx));
        }
    }

    pub(super) fn focus(&self, window: &mut Window, cx: &mut App) {
        self.focus.focus(window, cx);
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
                let Ok(dir) = this.read_with(cx, |view, _| view.listing.dir().to_owned()) else {
                    break;
                };
                let (stamp, read) = cx
                    .background_spawn({
                        let root = root.clone();
                        let git = git.clone();
                        async move {
                            let stamp = FolderStamp::read(&root, &dir, git.as_deref());
                            let changed = previous.as_ref().is_none_or(|(old_dir, old_stamp)| {
                                stamp.changed_since(old_stamp, old_dir == &dir)
                            });
                            let read =
                                changed.then(|| ProjectRead::load(&root, git.as_deref(), file_cap));
                            ((dir, stamp), read)
                        }
                    })
                    .await;
                previous = (!read.as_ref().is_some_and(Result::is_err)).then_some(stamp);
                let Ok(every) = this.update(cx, |view, cx| {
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

    fn remember_scroll(&mut self) {
        let scroll = self.scroll.0.borrow();
        let row = px(self.theme.sizes.row_height);
        let top = -scroll.base_handle.offset().y / row;
        self.listing.set_scroll(top.max(0.) as usize);
        let page = scroll.base_handle.bounds().size.height / row;
        self.listing.set_page(page.floor() as usize);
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
            cx.notify();
        }
    }

    /// Frees what the open file held once the state no longer has it open.
    fn drop_file(&mut self) {
        self.data = None;
        self.image = None;
        self.image_size = None;
        self.tokens = TokenWindow::default();
        self.goto = None;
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
                    Ok(loaded) => view.file_loaded(loaded),
                    Err(error) => view.notice = Some(error),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn file_loaded(&mut self, loaded: Loaded) {
        self.remember_scroll();
        self.drop_file();
        self.listing.show_file(loaded.open);
        self.data = loaded.data;
        self.image = loaded.image;
        self.image_size = loaded.image_size;
        self.file_scroll = UniformListScrollHandle::new();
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
                Some(ch @ ('o' | 'c' | 'C' | 'l')) => Key::Char(ch),
                _ => return,
            },
        };
        self.notice = None;
        if in_file {
            self.remember_file_scroll();
        } else {
            self.remember_scroll();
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
                } else if history {
                    self.scroll
                        .scroll_to_item_strict(self.listing.scroll(), ScrollStrategy::Top);
                } else {
                    self.scroll
                        .scroll_to_item(self.listing.selected(), ScrollStrategy::Nearest);
                }
                if self.listing.file().is_none() {
                    self.drop_file();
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
                    self.notice = Some(format!("Copied line {line}"));
                }
            }
            Action::CopyPathLine { path, line } => {
                cx.write_to_clipboard(ClipboardItem::new_string(format!("{path}:{line}")));
                self.notice = Some(format!("Copied {path}:{line}"));
            }
            Action::SetBlame(_) | Action::GoToFile => {}
        }
        cx.notify();
        cx.stop_propagation();
    }

    /// `editor.command` (the system's default app when it is empty) at `line`. A failure shows in
    /// the file bar.
    fn open_in_editor(&mut self, path: &str, line: u32, cx: &mut Context<Self>) {
        let ProjectSource::Workspace(base) = &self.source else {
            return;
        };
        let result = editor_launch(&self.editor, base, path, line).and_then(|launch| {
            let mut spawner = ProcessSpawner {
                system: |path: &Path| cx.open_with_system(path),
            };
            match launch {
                Launch::System(path) => {
                    spawner.system(&path);
                    Ok(())
                }
                Launch::Program { program, args } => spawner.spawn(&program, &args),
            }
        });
        self.notice = result.err();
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
        let file = self
            .listing
            .file()
            .map(|file| file.path().rsplit('/').next().unwrap_or(file.path()));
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
                let current = is_file || (path == dir && file.is_none());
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
                div()
                    .id(("project-row", ix))
                    .flex()
                    .items_center()
                    .h(px(s.row_height))
                    .px(px(s.pad_small))
                    .gap(px(s.icon_gap))
                    .rounded(px(theme.radii.row))
                    .when(ix == self.listing.selected(), |el| el.bg(hsla(c.raised)))
                    .child(icon(
                        glyph,
                        s.icon_small,
                        if child.is_dir { c.accent } else { c.faint },
                    ))
                    .child(div().min_w_0().truncate().child(child.name.clone()))
                    .when(changed, |el| {
                        el.child(div().flex_none().text_color(hsla(c.warn)).child("•"))
                    })
                    .cursor_pointer()
                    .hover(|style| style.bg(hsla(c.hover)))
                    .on_click({
                        let path = child.path.clone();
                        let is_dir = child.is_dir;
                        cx.listener(move |view, _, window, cx| {
                            if is_dir {
                                view.open_dir(&path, window, cx);
                            } else {
                                view.focus(window, cx);
                                view.open_file(path.clone(), cx);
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

    // ---- the file view ----

    /// Width of the line-number column in cells: wide enough for the last line number.
    fn number_cols(lines: usize) -> usize {
        lines.to_string().len().max(3)
    }

    /// The rows of lines `range` (0-based): number, then the highlighted text. Only these lines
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
        let row_w = s.pad + number_w + s.pad + data.max_cols as f32 * cell.width + s.pad;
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
                    .child(
                        div()
                            .flex_none()
                            .w(px(number_w))
                            .text_right()
                            .text_color(hsla(if here { c.text } else { c.faint }))
                            .child(SharedString::from((ix + 1).to_string())),
                    )
                    .child(StyledText::new(row.text).with_highlights(highlights))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.focus(window, cx);
                        view.remember_file_scroll();
                        view.listing.set_cursor(ix as u32 + 1);
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect()
    }

    /// The line under the breadcrumb of an open file: what it is, and the buttons.
    fn file_bar(&self, file: &OpenFile, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let size = |bytes: u64| project_file::human_bytes(bytes);
        let mut facts = match file {
            OpenFile::Text { lines, .. } => vec![
                format!("{} lines", project_file::grouped(*lines as usize)),
                size(self.data.as_ref().map_or(0, |data| data.bytes)),
            ],
            OpenFile::TooLarge {
                bytes, shown_lines, ..
            } => vec![format!(
                "Large file ({}): showing the first {} lines",
                size(*bytes),
                project_file::grouped(*shown_lines as usize)
            )],
            OpenFile::Binary { bytes, .. } => vec!["Binary file".to_owned(), size(*bytes)],
            OpenFile::Image { bytes, .. } => {
                let mut facts = vec!["Image".to_owned(), size(*bytes)];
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
                facts.push(format!("shown plain: {reason}"));
            }
            if data.lossy {
                facts.push("not UTF-8".to_owned());
            }
        }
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
                    .truncate()
                    .text_color(hsla(c.faint))
                    .child(facts.join(" · ")),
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
                    .child(
                        button(theme, "project-open-editor", "Open in editor", false).on_click(
                            cx.listener(move |view, _, _, cx| {
                                view.open_in_editor(&path, line, cx);
                                cx.notify();
                            }),
                        ),
                    ),
            )
    }

    fn file_body(&mut self, file: &OpenFile, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        if self.listing.removed() {
            return self
                .message("This file was removed outside Roomia. Press Esc to go back.")
                .into_any_element();
        }
        match file {
            OpenFile::Text { lines: 0, .. } => {
                self.message("This file is empty.").into_any_element()
            }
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
                                    .child(format!("Go to line (1–{lines}):")),
                            )
                            .child(
                                div()
                                    .text_color(hsla(c.text))
                                    .child(format!("{}▏", goto.text())),
                            )
                    }))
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
                    .child(div().text_color(hsla(c.muted)).child(format!(
                        "Binary file · {}",
                        project_file::human_bytes(*bytes)
                    )))
                    .children(reveal.map(|target| {
                        button(&theme, "project-reveal", "Show in folder", false)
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
                            .child("This image could not be drawn.")
                            .into_any_element()
                    }
                };
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .p(px(s.pad))
                    .bg(hsla(c.canvas_dot))
                    .children(self.image.clone().map(|image| {
                        img(image)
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

impl Render for ProjectView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let started = Instant::now();
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let file = self.listing.file().cloned();
        if file.is_none() && (self.data.is_some() || self.image.is_some()) {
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
                    .child(self.breadcrumb(root, cx))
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

        let (file_bar, body) = match file_view {
            Some((bar, body)) => (Some(bar), body),
            None => (
                None,
                match (&self.source, &self.read) {
                    (ProjectSource::NoRoom, _) => self
                        .message("Select a room to browse its project.")
                        .into_any_element(),
                    (ProjectSource::Loading, _) => {
                        self.message("Reading the room…").into_any_element()
                    }
                    (ProjectSource::Unavailable, _) => self
                        .message("Could not read the room's workspace.")
                        .into_any_element(),
                    (_, None) => self.message("Reading project…").into_any_element(),
                    (_, Some(Err(error))) => self.message(error.clone()).into_any_element(),
                    (_, Some(Ok(_))) if self.listing.rows().is_empty() => {
                        self.message("This folder is empty.").into_any_element()
                    }
                    (_, Some(Ok(_))) => uniform_list(
                        "project-rows",
                        self.listing.rows().len(),
                        cx.processor(|view, range, _, cx| view.rows(range, cx)),
                    )
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .min_h_0()
                    .px(px(s.pad_small))
                    .py(px(s.tiny))
                    .into_any_element(),
                },
            ),
        };
        // The listing shows why a file did not open; an open file shows it in its bar.
        let listing_notice = file
            .is_none()
            .then(|| self.notice.clone())
            .flatten()
            .map(|notice| self.message(notice).text_color(hsla(c.warn)));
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
            .children(file_bar)
            .children(listing_notice)
            .when(index.is_some_and(|read| read.index.capped), |el| {
                el.child(self.message(format!("Showing up to {} paths.", self.file_cap)))
            })
            .child(body)
            .children(frame)
    }
}

// Cheap signals for the listing. Watching individual file contents and refreshing an open file
// will use the same active tab lifecycle.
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
            return Err("The project workspace is unavailable.".into());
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

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["-c", "core.quotePath=false", "-c", "core.fsmonitor=false"])
        .args(args)
        .output()
        .map_err(|error| format!("Could not run git: {error}"))?;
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
    let changed = (changes > 0).then(|| format!("{changes} changed"));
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

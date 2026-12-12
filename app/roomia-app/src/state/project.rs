//! State of the Project tab, pure: the folder shown, back/forward history that keeps scroll and
//! selection, the open file, the line cursor, the blame state with generation counters, the pinned
//! job, and the key table. No I/O here: a key returns an [`Action`] for the view to carry out
//! (read a file, start git, save a layout key, spawn the editor).
//!
//! **Blame generations.** Every change of what blame is about (a file opened, closed or edited,
//! blame started or cancelled) bumps `blame_gen`. A result carries the generation it was started
//! with; if it differs it is dropped, so a slow git for an old file never paints on a new one.
//!
//! **Esc order** (file view): the blame card, else the pinned job, else back to the folder.
//! In the listing Esc does nothing.
#![allow(dead_code)]

use std::path::Path;

use roomia_core::blame::{BlameEvent, BlameMap};

use super::{
    open_external::{self, Launch},
    project_tree::{Child, PathIndex},
};

/// What the file view shows. Binary, image and too-large files have no line cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenFile {
    Text {
        path: String,
        lines: u32,
    },
    Binary {
        path: String,
        bytes: u64,
    },
    Image {
        path: String,
        bytes: u64,
    },
    /// Above `max_file_mb`: only the first `shown_lines` lines are read.
    TooLarge {
        path: String,
        bytes: u64,
        shown_lines: u32,
    },
}

impl OpenFile {
    pub fn path(&self) -> &str {
        match self {
            Self::Text { path, .. }
            | Self::Binary { path, .. }
            | Self::Image { path, .. }
            | Self::TooLarge { path, .. } => path,
        }
    }

    /// Lines the cursor can sit on; 0 for files without text.
    pub fn line_count(&self) -> u32 {
        match self {
            Self::Text { lines, .. } => *lines,
            Self::TooLarge { shown_lines, .. } => *shown_lines,
            Self::Binary { .. } | Self::Image { .. } => 0,
        }
    }

    /// Blame is offered for text, and for the shown part of a huge file.
    pub fn can_blame(&self) -> bool {
        self.line_count() > 0
    }
}

/// Where the blame of the open file stands.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BlameState {
    #[default]
    Off,
    /// Hunks arrive in the map as git finds them.
    Loading(BlameMap),
    Ready(BlameMap),
    Failed(String),
}

impl BlameState {
    pub fn map(&self) -> Option<&BlameMap> {
        match self {
            Self::Loading(map) | Self::Ready(map) => Some(map),
            Self::Off | Self::Failed(_) => None,
        }
    }
}

/// A folder position that Back returns to as it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub dir: String,
    /// First visible row.
    pub scroll: usize,
    pub selected: usize,
}

/// A key the tab understands. The view maps GPUI keystrokes to these, and only while no text
/// input has focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Backspace,
    Esc,
    AltUp,
    AltLeft,
    AltRight,
    Char(char),
}

/// What the view must do after a key. State changes already happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    /// The folder or the listing changed: redraw.
    Redraw,
    /// A file was chosen: read it off-thread, then call [`ProjectTab::show_file`].
    LoadFile(String),
    /// The blame toggle flipped: save `layout.project_blame`, then start or cancel blame.
    SetBlame(bool),
    /// Open in the external editor (`open_external`), at `line` (1 for a listing).
    OpenInEditor {
        path: String,
        line: u32,
    },
    GoToFile,
    GoToLine,
    CopyLine(u32),
    CopyPathLine {
        path: String,
        line: u32,
    },
}

#[derive(Debug, Clone)]
pub struct ProjectTab {
    dir: String,
    rows: Vec<Child>,
    scroll: usize,
    selected: usize,
    /// Visible rows, set by the view; used by Page keys and to keep the selection visible.
    page: usize,
    back: Vec<Place>,
    forward: Vec<Place>,

    file: Option<OpenFile>,
    /// The open file is gone from disk: "This file was removed outside Roomia" + Back.
    removed: bool,
    /// 1-based line cursor, and the first visible line.
    cursor: u32,
    file_scroll: u32,

    blame_on: bool,
    blame: BlameState,
    blame_gen: u64,
    /// The line whose blame card is shown (by Enter or a click).
    card: Option<u32>,
    pinned_job: Option<String>,
}

impl ProjectTab {
    /// `blame_on` is the saved `layout.project_blame`.
    pub fn new(blame_on: bool) -> Self {
        Self {
            dir: String::new(),
            rows: Vec::new(),
            scroll: 0,
            selected: 0,
            page: 20,
            back: Vec::new(),
            forward: Vec::new(),
            file: None,
            removed: false,
            cursor: 1,
            file_scroll: 0,
            blame_on,
            blame: BlameState::Off,
            blame_gen: 0,
            card: None,
            pinned_job: None,
        }
    }

    // ---- reads ----

    pub fn dir(&self) -> &str {
        &self.dir
    }
    pub fn rows(&self) -> &[Child] {
        &self.rows
    }
    pub fn scroll(&self) -> usize {
        self.scroll
    }
    pub fn selected(&self) -> usize {
        self.selected
    }
    pub fn file(&self) -> Option<&OpenFile> {
        self.file.as_ref()
    }
    pub fn removed(&self) -> bool {
        self.removed
    }
    pub fn cursor(&self) -> u32 {
        self.cursor
    }
    pub fn file_scroll(&self) -> u32 {
        self.file_scroll
    }
    pub fn blame_on(&self) -> bool {
        self.blame_on
    }
    pub fn blame(&self) -> &BlameState {
        &self.blame
    }
    pub fn blame_gen(&self) -> u64 {
        self.blame_gen
    }
    pub fn card(&self) -> Option<u32> {
        self.card
    }
    pub fn pinned_job(&self) -> Option<&str> {
        self.pinned_job.as_deref()
    }
    pub fn can_back(&self) -> bool {
        self.file.is_some() || !self.back.is_empty()
    }
    pub fn can_forward(&self) -> bool {
        self.file.is_none() && !self.forward.is_empty()
    }
    pub fn selected_child(&self) -> Option<&Child> {
        self.rows.get(self.selected)
    }

    // ---- view feedback ----

    pub fn set_page(&mut self, rows: usize) {
        self.page = rows.max(1);
    }

    /// The view scrolled with the wheel.
    pub fn set_scroll(&mut self, scroll: usize) {
        self.scroll = scroll.min(self.rows.len().saturating_sub(1));
    }

    pub fn set_file_scroll(&mut self, scroll: u32) {
        self.file_scroll = scroll;
    }

    // ---- folders and history ----

    fn here(&self) -> Place {
        Place {
            dir: self.dir.clone(),
            scroll: self.scroll,
            selected: self.selected,
        }
    }

    fn load_rows(&mut self, index: &PathIndex) {
        self.rows = index.children(&self.dir);
    }

    fn restore(&mut self, place: Place, index: &PathIndex) {
        self.dir = place.dir;
        self.load_rows(index);
        let last = self.rows.len().saturating_sub(1);
        self.selected = place.selected.min(last);
        self.scroll = place.scroll.min(last);
    }

    /// Goes into `dir` (Enter, a breadcrumb part), closing an open file. The place left is kept
    /// for Back, and Forward is cleared, as a browser does.
    pub fn open_dir(&mut self, dir: &str, index: &PathIndex) {
        if dir == self.dir && self.file.is_none() {
            return;
        }
        self.close_file_state();
        self.enter_dir(dir, index);
    }

    /// A folder row clicked in the listing: the listing goes into `dir` and an open file stays
    /// open beside it. History works as in [`Self::open_dir`].
    pub fn browse_dir(&mut self, dir: &str, index: &PathIndex) {
        if self.file.is_none() {
            self.open_dir(dir, index);
        } else if dir != self.dir {
            self.enter_dir(dir, index);
        }
    }

    fn enter_dir(&mut self, dir: &str, index: &PathIndex) {
        let place = self.here();
        self.back.push(place);
        self.forward.clear();
        self.dir = dir.to_owned();
        self.load_rows(index);
        self.scroll = 0;
        self.selected = 0;
    }

    /// The index changed (a commit, a new file): list the same folder again. A folder that no
    /// longer exists moves up to the nearest one that does.
    /// Returns whether the folder changed.
    pub fn refresh(&mut self, index: &PathIndex) -> bool {
        let mut dir = self.dir.as_str();
        while !index.contains_dir(dir) {
            dir = parent(dir);
        }
        let rows = index.children(dir);
        let moved = dir != self.dir;
        if moved {
            self.dir = dir.to_owned();
            self.selected = 0;
            self.scroll = 0;
        } else {
            let last = rows.len().saturating_sub(1);
            self.selected = self
                .selected_child()
                .and_then(|child| rows.iter().position(|row| row.path == child.path))
                .unwrap_or(self.selected.min(last));
            self.scroll = self.scroll.min(last);
        }
        self.rows = rows;
        moved
    }

    /// Back: from a file to the folder, else one step back in history.
    pub fn back(&mut self, index: &PathIndex) -> Action {
        if self.file.is_some() {
            self.close_file();
            return Action::Redraw;
        }
        let Some(place) = self.back.pop() else {
            return Action::None;
        };
        let now = self.here();
        self.forward.push(now);
        self.restore(place, index);
        Action::Redraw
    }

    pub fn forward(&mut self, index: &PathIndex) -> Action {
        if self.file.is_some() {
            return Action::None;
        }
        let Some(place) = self.forward.pop() else {
            return Action::None;
        };
        let now = self.here();
        self.back.push(now);
        self.restore(place, index);
        Action::Redraw
    }

    /// The parent folder (Backspace, Alt+Up). Counts as a step in history.
    pub fn up(&mut self, index: &PathIndex) -> Action {
        if self.file.is_some() {
            self.close_file();
            return Action::Redraw;
        }
        if self.dir.is_empty() {
            return Action::None;
        }
        let parent = parent(&self.dir).to_owned();
        self.open_dir(&parent, index);
        Action::Redraw
    }

    // ---- the open file ----

    /// A file was read and classified. Folder scroll stays; the selection moves to the file's row
    /// when the listing shows it, so closing the file lands on it.
    pub fn show_file(&mut self, file: OpenFile) {
        if let Some(row) = self.rows.iter().position(|row| row.path == file.path()) {
            self.selected = row;
        }
        self.bump_blame();
        self.removed = false;
        self.cursor = 1;
        self.file_scroll = 0;
        self.card = None;
        self.file = Some(file);
    }

    fn close_file_state(&mut self) {
        self.bump_blame();
        self.file = None;
        self.removed = false;
        self.card = None;
    }

    /// Back to the folder, with its scroll and selection as they were.
    pub fn close_file(&mut self) {
        self.close_file_state();
    }

    /// The poll's stat of the open file: `false` means it was deleted. The view then shows the
    /// removed message and Back.
    pub fn set_file_exists(&mut self, exists: bool) {
        if self.file.is_none() {
            return;
        }
        if !exists && !self.removed {
            self.bump_blame();
            self.card = None;
        }
        self.removed = !exists;
    }

    /// The open text file was read again after an outside edit: the cursor and scroll keep their
    /// line numbers, clamped. Blame is stale: the caller restarts it if it is on.
    pub fn file_changed(&mut self, file: OpenFile) {
        self.bump_blame();
        self.removed = false;
        let lines = file.line_count();
        self.cursor = self.cursor.clamp(1, lines.max(1));
        self.file_scroll = self.file_scroll.min(lines.saturating_sub(1));
        self.card = self.card.filter(|line| *line <= lines);
        self.file = Some(file);
    }

    pub fn set_cursor(&mut self, line: u32) {
        let lines = self.file.as_ref().map_or(0, OpenFile::line_count);
        self.cursor = line.clamp(1, lines.max(1));
        self.keep_cursor_visible();
    }

    fn keep_cursor_visible(&mut self) {
        let top = self.file_scroll + 1;
        let page = self.page as u32;
        if self.cursor < top {
            self.file_scroll = self.cursor - 1;
        } else if self.cursor >= top + page {
            self.file_scroll = self.cursor - page;
        }
    }

    // ---- blame ----

    fn bump_blame(&mut self) {
        self.blame_gen += 1;
        self.blame = BlameState::Off;
    }

    /// Starts a blame of the open file. Returns the generation to tag the result with, or `None`
    /// when there is nothing to blame (no file, not text, removed).
    pub fn start_blame(&mut self) -> Option<u64> {
        if self.removed || !self.file.as_ref().is_some_and(OpenFile::can_blame) {
            return None;
        }
        self.blame_gen += 1;
        self.blame = BlameState::Loading(BlameMap::default());
        Some(self.blame_gen)
    }

    /// Cancels the running blame; its late results are dropped.
    pub fn cancel_blame(&mut self) {
        self.bump_blame();
        self.card = None;
        self.pinned_job = None;
    }

    /// A parsed event from git. Returns false when `generation` is stale and the event was dropped.
    pub fn blame_event(&mut self, generation: u64, event: BlameEvent) -> bool {
        if generation != self.blame_gen {
            return false;
        }
        if let BlameState::Loading(map) = &mut self.blame {
            map.apply(event);
            return true;
        }
        false
    }

    /// Git ended. Same stale rule as [`Self::blame_event`].
    pub fn blame_done(&mut self, generation: u64, result: Result<(), String>) -> bool {
        if generation != self.blame_gen {
            return false;
        }
        let state = std::mem::take(&mut self.blame);
        self.blame = match (state, result) {
            (BlameState::Loading(map), Ok(())) => BlameState::Ready(map),
            (_, Err(reason)) => BlameState::Failed(reason),
            (other, Ok(())) => other,
        };
        true
    }

    /// A complete blame map, for the current generation.
    pub fn blame_cached(&mut self, generation: u64, map: BlameMap) -> bool {
        if generation != self.blame_gen {
            return false;
        }
        self.blame = BlameState::Ready(map);
        true
    }

    /// The view saves `layout.project_blame` and starts or cancels the worker.
    pub fn set_blame(&mut self, on: bool) -> Action {
        if on == self.blame_on || self.removed || !self.file().is_some_and(OpenFile::can_blame) {
            return Action::None;
        }
        self.set_blame_preference(on);
        Action::SetBlame(on)
    }

    pub fn set_blame_preference(&mut self, on: bool) {
        self.blame_on = on;
        if !on {
            self.cancel_blame();
        }
    }

    // ---- card and pinned job ----

    pub fn show_card(&mut self, line: u32) {
        self.card = Some(line);
    }

    /// The pinned job's lines are tinted. `None` clears.
    pub fn pin_job(&mut self, job: Option<String>) {
        self.pinned_job = job;
    }

    // ---- keys ----

    pub fn key(&mut self, key: Key, index: &PathIndex) -> Action {
        match key {
            Key::Esc => return self.esc(),
            Key::AltLeft => return self.back(index),
            Key::AltRight => return self.forward(index),
            Key::Backspace | Key::AltUp => return self.up(index),
            Key::Char('t') => return Action::GoToFile,
            Key::Char('b') => return self.set_blame(!self.blame_on),
            _ => {}
        }
        if self.file.is_some() {
            self.file_key(key)
        } else {
            self.list_key(key, index)
        }
    }

    /// Card, else pinned job, else back to the folder. In the listing: nothing.
    fn esc(&mut self) -> Action {
        if self.card.take().is_some() || self.pinned_job.take().is_some() {
            return Action::Redraw;
        }
        if self.file.is_some() {
            self.close_file();
            return Action::Redraw;
        }
        Action::None
    }

    fn list_key(&mut self, key: Key, index: &PathIndex) -> Action {
        let last = self.rows.len().saturating_sub(1);
        let to = match key {
            Key::Up => self.selected.saturating_sub(1),
            Key::Down => (self.selected + 1).min(last),
            Key::PageUp => self.selected.saturating_sub(self.page),
            Key::PageDown => (self.selected + self.page).min(last),
            Key::Home => 0,
            Key::End => last,
            Key::Enter => return self.enter_selected(index),
            Key::Char('o') => {
                return match self.selected_child() {
                    Some(child) if !child.is_dir => Action::OpenInEditor {
                        path: child.path.clone(),
                        line: 1,
                    },
                    _ => Action::None,
                };
            }
            _ => return Action::None,
        };
        self.selected = to;
        if to < self.scroll {
            self.scroll = to;
        } else if to >= self.scroll + self.page {
            self.scroll = to + 1 - self.page;
        }
        Action::Redraw
    }

    fn enter_selected(&mut self, index: &PathIndex) -> Action {
        let Some(child) = self.selected_child().cloned() else {
            return Action::None;
        };
        if child.is_dir {
            self.open_dir(&child.path, index);
            Action::Redraw
        } else {
            Action::LoadFile(child.path)
        }
    }

    fn file_key(&mut self, key: Key) -> Action {
        let Some(file) = &self.file else {
            return Action::None;
        };
        let path = file.path().to_owned();
        let lines = file.line_count();
        let line = self.cursor;
        let page = self.page as u32;
        let to = match key {
            Key::Up => line.saturating_sub(1),
            Key::Down => line + 1,
            Key::PageUp => line.saturating_sub(page),
            Key::PageDown => line + page,
            Key::Home => 1,
            Key::End => lines,
            Key::Enter => {
                if lines == 0 || !self.blame_on || self.removed {
                    return Action::None;
                }
                self.show_card(line);
                return Action::Redraw;
            }
            Key::Char('o') => {
                return Action::OpenInEditor {
                    path,
                    line: line.max(1),
                };
            }
            Key::Char('l') if lines > 0 => return Action::GoToLine,
            Key::Char('c') if lines > 0 => return Action::CopyLine(line),
            Key::Char('C') if lines > 0 => return Action::CopyPathLine { path, line },
            _ => return Action::None,
        };
        self.set_cursor(to);
        Action::Redraw
    }
}

fn parent(dir: &str) -> &str {
    dir.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// What to start for [`Action::OpenInEditor`], through the merged `open_external`: the one place
/// here that looks at the disk (it resolves the path inside `base`).
pub fn editor_launch(template: &str, base: &Path, path: &str, line: u32) -> Result<Launch, String> {
    open_external::plan(template, base, path, line, 1)
}

#[cfg(test)]
mod tests {
    use roomia_core::blame::{BlameCommit, BlameHunk};

    use super::*;

    fn index() -> PathIndex {
        let paths = ["README.md", "src/a.rs", "src/b.rs", "src/sub/c.rs", "z.txt"];
        PathIndex::new(paths.iter().map(|p| (*p).to_owned()).collect(), 100)
    }

    fn text(path: &str, lines: u32) -> OpenFile {
        OpenFile::Text {
            path: path.into(),
            lines,
        }
    }

    fn event(line: u32) -> BlameEvent {
        BlameEvent::Hunk(BlameHunk {
            sha: "a".repeat(40),
            orig_line: line,
            final_line: line,
            count: 1,
            filename: "x".into(),
            previous: None,
        })
    }

    #[test]
    fn back_keeps_scroll_and_selection() {
        let idx = index();
        let mut tab = ProjectTab::new(true);
        tab.refresh(&idx);
        tab.set_page(1);
        // root rows: src, README.md, z.txt (folders first)
        tab.key(Key::Down, &idx);
        tab.key(Key::Down, &idx);
        assert_eq!((tab.selected(), tab.scroll()), (2, 2));
        tab.open_dir("src", &idx);
        assert_eq!((tab.selected(), tab.scroll()), (0, 0));
        tab.key(Key::Down, &idx);
        assert_eq!(tab.back(&idx), Action::Redraw);
        assert_eq!(tab.dir(), "");
        assert_eq!((tab.selected(), tab.scroll()), (2, 2));
        // Forward returns to src with its own selection.
        tab.forward(&idx);
        assert_eq!((tab.dir(), tab.selected()), ("src", 1));
    }

    #[test]
    fn refresh_keeps_an_indexed_folder_with_no_children() {
        let idx = PathIndex::from_ls_files(b"src/nested/\0src/nested-other/file\0", 100);
        let mut tab = ProjectTab::new(true);
        tab.open_dir("src/nested", &idx);
        assert!(!tab.refresh(&idx));
        assert_eq!(tab.dir(), "src/nested");
        assert!(tab.rows().is_empty());

        let idx = PathIndex::from_ls_files(b"src/nested-other/file\0", 100);
        assert!(tab.refresh(&idx));
        assert_eq!(tab.dir(), "src");
    }

    #[test]
    fn refresh_resets_selection_and_scroll_when_the_folder_disappears() {
        let idx = PathIndex::from_ls_files(b"src/deep/sub/a\0src/deep/sub/b\0src/a\0src/b\0", 100);
        let mut tab = ProjectTab::new(true);
        tab.open_dir("src/deep/sub", &idx);
        tab.set_page(1);
        tab.key(Key::End, &idx);
        assert_eq!((tab.selected(), tab.scroll()), (1, 1));

        let idx = PathIndex::from_ls_files(b"src/a\0src/b\0", 100);
        assert!(tab.refresh(&idx));
        assert_eq!(tab.dir(), "src");
        assert_eq!((tab.selected(), tab.scroll()), (0, 0));
    }

    #[test]
    fn refresh_keeps_the_selected_path_when_rows_move() {
        let idx = PathIndex::from_ls_files(b"src/b\0src/d\0", 100);
        let mut tab = ProjectTab::new(true);
        tab.open_dir("src", &idx);
        tab.set_page(1);
        tab.key(Key::End, &idx);

        let idx = PathIndex::from_ls_files(b"src/a\0src/b\0src/d\0", 100);
        assert!(!tab.refresh(&idx));
        assert_eq!((tab.selected(), tab.scroll()), (2, 1));
        assert_eq!(tab.selected_child().unwrap().path, "src/d");

        let idx = PathIndex::from_ls_files(b"src/d\0", 100);
        assert!(!tab.refresh(&idx));
        assert_eq!((tab.selected(), tab.scroll()), (0, 0));
        assert_eq!(tab.selected_child().unwrap().path, "src/d");
    }

    #[test]
    fn back_from_a_file_keeps_the_folder_place() {
        let idx = index();
        let mut tab = ProjectTab::new(true);
        tab.refresh(&idx);
        tab.key(Key::Down, &idx);
        tab.key(Key::Down, &idx);
        tab.show_file(text("z.txt", 10));
        tab.key(Key::Down, &idx);
        assert_eq!(tab.cursor(), 2);
        tab.back(&idx);
        assert!(tab.file().is_none());
        assert_eq!(tab.selected(), 2);
    }

    #[test]
    fn folder_clicks_beside_an_open_file_keep_it_open() {
        let idx = index();
        let mut tab = ProjectTab::new(true);
        tab.refresh(&idx);
        // A clicked file becomes the selected row.
        tab.show_file(text("z.txt", 10));
        assert_eq!(tab.selected(), 2);
        tab.browse_dir("src", &idx);
        assert_eq!(tab.dir(), "src");
        assert_eq!(tab.file().map(OpenFile::path), Some("z.txt"));
        // Esc closes the file and leaves the listing where it is.
        tab.key(Key::Esc, &idx);
        assert!(tab.file().is_none());
        assert_eq!(tab.dir(), "src");
        assert_eq!(tab.back(&idx), Action::Redraw);
        assert_eq!((tab.dir(), tab.selected()), ("", 2));
        // Without a file it is a plain open_dir.
        tab.browse_dir("src", &idx);
        assert_eq!(tab.dir(), "src");
    }

    #[test]
    fn esc_order() {
        let idx = index();
        let mut tab = ProjectTab::new(true);
        tab.refresh(&idx);
        assert_eq!(tab.key(Key::Esc, &idx), Action::None);
        tab.show_file(text("z.txt", 10));
        tab.pin_job(Some("w47g4".into()));
        tab.key(Key::Enter, &idx);
        assert_eq!(tab.card(), Some(1));
        tab.key(Key::Esc, &idx);
        assert_eq!((tab.card(), tab.pinned_job()), (None, Some("w47g4")));
        assert!(tab.file().is_some());
        tab.key(Key::Esc, &idx);
        assert_eq!(tab.pinned_job(), None);
        assert!(tab.file().is_some());
        tab.key(Key::Esc, &idx);
        assert!(tab.file().is_none());
    }

    #[test]
    fn b_toggles_and_asks_to_save_the_layout_key() {
        let idx = index();
        let mut tab = ProjectTab::new(true);
        tab.show_file(text("z.txt", 10));
        let generation = tab.start_blame().unwrap();
        assert_eq!(tab.key(Key::Char('b'), &idx), Action::SetBlame(false));
        assert!(!tab.blame_on());
        // Turning it off cancels: the running blame's results are dropped.
        assert!(!tab.blame_event(generation, event(1)));
        assert_eq!(*tab.blame(), BlameState::Off);
        assert_eq!(tab.key(Key::Char('b'), &idx), Action::SetBlame(true));
        // Not in the listing.
        tab.close_file();
        assert_eq!(tab.key(Key::Char('b'), &idx), Action::None);
    }

    #[test]
    fn stale_blame_generation_is_dropped() {
        let mut tab = ProjectTab::new(true);
        tab.show_file(text("a.rs", 10));
        let old = tab.start_blame().unwrap();
        assert!(tab.blame_event(old, event(1)));
        tab.show_file(text("b.rs", 10));
        assert!(!tab.blame_event(old, event(2)));
        assert!(!tab.blame_done(old, Ok(())));
        assert!(!tab.blame_cached(old, BlameMap::default()));
        assert_eq!(*tab.blame(), BlameState::Off);
        let new = tab.start_blame().unwrap();
        assert_ne!(old, new);
        assert!(tab.blame_event(new, event(3)));
        assert!(tab.blame_done(new, Ok(())));
        let BlameState::Ready(map) = tab.blame() else {
            panic!("not ready")
        };
        assert_eq!(map.hunks.len(), 1);
        assert_eq!(map.hunks[0].final_line, 3);
        let _ = BlameCommit::default;
    }

    #[test]
    fn file_deleted_while_open_is_removed() {
        let idx = index();
        let mut tab = ProjectTab::new(true);
        tab.show_file(text("z.txt", 10));
        let generation = tab.start_blame().unwrap();
        tab.set_file_exists(false);
        assert!(tab.removed());
        assert!(tab.file().is_some());
        assert!(!tab.blame_event(generation, event(1)));
        assert_eq!(tab.start_blame(), None);
        // Back works from the removed state.
        assert_eq!(tab.key(Key::Esc, &idx), Action::Redraw);
        assert!(tab.file().is_none() && !tab.removed());
    }

    #[test]
    fn outside_edit_clamps_cursor_and_drops_blame() {
        let mut tab = ProjectTab::new(true);
        tab.show_file(text("z.txt", 100));
        tab.set_cursor(80);
        let generation = tab.start_blame().unwrap();
        tab.file_changed(text("z.txt", 50));
        assert_eq!(tab.cursor(), 50);
        assert!(!tab.blame_done(generation, Ok(())));
    }

    #[test]
    fn keys_open_things() {
        let idx = index();
        let mut tab = ProjectTab::new(true);
        tab.refresh(&idx);
        assert_eq!(tab.key(Key::Char('t'), &idx), Action::GoToFile);
        // Selection 0 is the folder `src`: `o` does nothing on a folder, Enter goes in.
        assert_eq!(tab.key(Key::Char('o'), &idx), Action::None);
        tab.key(Key::Enter, &idx);
        assert_eq!(tab.dir(), "src");
        tab.key(Key::Down, &idx);
        assert_eq!(
            tab.key(Key::Char('o'), &idx),
            Action::OpenInEditor {
                path: "src/a.rs".into(),
                line: 1
            }
        );
        assert_eq!(
            tab.key(Key::Enter, &idx),
            Action::LoadFile("src/a.rs".into())
        );
        tab.show_file(text("src/a.rs", 30));
        tab.set_cursor(7);
        assert_eq!(
            tab.key(Key::Char('o'), &idx),
            Action::OpenInEditor {
                path: "src/a.rs".into(),
                line: 7
            }
        );
        assert_eq!(tab.key(Key::Char('l'), &idx), Action::GoToLine);
        // Backspace in a file goes back to the folder; again goes to the parent.
        tab.key(Key::Backspace, &idx);
        assert!(tab.file().is_none());
        tab.key(Key::Backspace, &idx);
        assert_eq!(tab.dir(), "");
    }

    #[test]
    fn binary_has_no_cursor_or_blame() {
        let idx = index();
        let mut tab = ProjectTab::new(true);
        tab.show_file(OpenFile::Binary {
            path: "x.bin".into(),
            bytes: 9,
        });
        assert_eq!(tab.start_blame(), None);
        assert_eq!(tab.key(Key::Enter, &idx), Action::None);
        assert_eq!(tab.key(Key::Char('c'), &idx), Action::None);
    }

    #[test]
    fn deleted_folder_moves_up_on_refresh() {
        let idx = index();
        let mut tab = ProjectTab::new(true);
        tab.open_dir("src/sub", &idx);
        let smaller = PathIndex::new(vec!["src/a.rs".into()], 100);
        tab.refresh(&smaller);
        assert_eq!(tab.dir(), "src");
    }
}

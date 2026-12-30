//! State of the Project tab, pure: the file tree (open folders, file name filter, scroll and
//! selection), open file, line cursor, blame state with generation counters, pinned job, key
//! table. No I/O: a key returns an [`Action`] for the view (read file, start git, save layout,
//! spawn editor).
//!
//! **Blame generations:** every change of what blame is about (file opened, closed, edited,
//! started or cancelled) bumps `blame_gen`; a result carrying another generation is dropped, so
//! a slow git for an old file never paints on a new one. **Esc order** (file view): blame card,
//! else pinned job, else back to the tree; in the tree Esc clears the filter.

#[cfg(test)]
use roomia_core::blame::BlameEvent;
use roomia_core::blame::BlameMap;
use std::collections::BTreeSet;

use super::{
    line_input::LineInput,
    project_tree::{Child, PathIndex, Row},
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

/// A key the tab understands. The view maps GPUI keystrokes to these; the filter box takes its
/// own and passes on Up, Down and Enter.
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
    Left,
    Right,
    AltUp,
    AltLeft,
    Char(char),
}

/// What the view must do after a key. State changes already happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    /// The tree or the file view changed: redraw.
    Redraw,
    /// A file was chosen: read it off-thread, then call [`ProjectTab::show_file`].
    LoadFile(String),
    /// The blame toggle flipped: save `layout.project_blame`, then start or cancel blame.
    SetBlame(bool),
    /// Open in the external editor (`editor`), at `line` (1 for a listing).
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
    /// The folders shown open, by path.
    open: BTreeSet<String>,
    /// The "Find a file" box.
    find: LineInput,
    rows: Vec<Row>,
    scroll: usize,
    selected: usize,
    /// Visible rows, set by the view; used by Page keys and to keep the selection visible.
    page: usize,

    file: Option<OpenFile>,
    /// The open file is shown for the tree's selection: the tree keeps the keys.
    tree_keys: bool,
    /// The open file is gone from disk: "This file was removed outside Roomia" + Back.
    removed: bool,
    /// 1-based line cursor, and the first visible line.
    cursor: u32,
    /// The other end of the line selection, which runs to the cursor; `None` selects nothing.
    anchor: Option<u32>,
    /// The left button went down on a line and is still held.
    dragging: bool,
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
            open: BTreeSet::new(),
            find: LineInput::default(),
            rows: Vec::new(),
            scroll: 0,
            selected: 0,
            page: 20,
            file: None,
            tree_keys: false,
            removed: false,
            cursor: 1,
            anchor: None,
            dragging: false,
            file_scroll: 0,
            blame_on,
            blame: BlameState::Off,
            blame_gen: 0,
            card: None,
            pinned_job: None,
        }
    }

    // ---- reads ----

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }
    pub fn open_dirs(&self) -> impl Iterator<Item = &str> {
        self.open.iter().map(String::as_str)
    }
    pub fn find(&self) -> &LineInput {
        &self.find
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
    /// Whether a file is open and the keys act on its lines, not on the tree.
    pub fn keys_in_file(&self) -> bool {
        self.file.is_some() && !self.tree_keys
    }
    /// Who takes the keys while a file is open.
    pub fn set_tree_keys(&mut self, tree: bool) {
        self.tree_keys = tree;
    }
    pub fn cursor(&self) -> u32 {
        self.cursor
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
    pub fn selected_child(&self) -> Option<&Child> {
        self.rows.get(self.selected).map(|row| &row.child)
    }

    pub fn select(&mut self, row: usize) {
        self.selected = row.min(self.rows.len().saturating_sub(1));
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

    // ---- the tree ----

    /// Lists the rows again, keeping the selected path when it is still shown.
    fn rebuild(&mut self, index: &PathIndex) {
        let rows = index.tree(&self.open, &self.find.text());
        let last = rows.len().saturating_sub(1);
        self.selected = self
            .selected_child()
            .and_then(|child| rows.iter().position(|row| row.child.path == child.path))
            .unwrap_or(self.selected.min(last));
        self.scroll = self.scroll.min(last);
        self.rows = rows;
    }

    /// The index changed (a commit, a new file): the folders that are gone close.
    pub fn refresh(&mut self, index: &PathIndex) {
        self.open.retain(|dir| index.contains_dir(dir));
        self.rebuild(index);
    }

    /// Opens or closes the folder at `row`. While a filter is typed every folder stays open.
    pub fn toggle(&mut self, row: usize, index: &PathIndex) {
        self.select(row);
        if !self.find.text().is_empty() {
            return;
        }
        let Some(child) = self.selected_child().filter(|child| child.is_dir) else {
            return;
        };
        let path = child.path.clone();
        if !self.open.remove(&path) {
            self.open.insert(path);
        }
        self.rebuild(index);
    }

    /// Opens the folders over `path`, so its row is listed.
    pub fn reveal(&mut self, path: &str, index: &PathIndex) {
        let mut dir = parent(path);
        while !dir.is_empty() {
            self.open.insert(dir.to_owned());
            dir = parent(dir);
        }
        self.rebuild(index);
    }

    /// A key typed in the filter box. A new filter selects its first file.
    pub fn find_key(&mut self, key: &str, typed: Option<&str>, index: &PathIndex) {
        let before = self.find.text();
        self.find.key(key, typed);
        if self.find.text() == before {
            return;
        }
        self.scroll = 0;
        self.rebuild(index);
        if !self.find.text().is_empty() {
            self.selected = self
                .rows
                .iter()
                .position(|row| !row.child.is_dir)
                .unwrap_or(0);
        }
    }

    /// Empties the filter box. Returns whether it held anything.
    pub fn clear_find(&mut self, index: &PathIndex) -> bool {
        if self.find.text().is_empty() {
            return false;
        }
        self.find = LineInput::default();
        self.rebuild(index);
        true
    }

    /// Right: opens the selected folder, or steps into an open one.
    fn expand(&mut self, index: &PathIndex) -> Action {
        match self.rows.get(self.selected) {
            Some(row) if row.child.is_dir && !row.open => self.toggle(self.selected, index),
            Some(row) if row.open => self.select(self.selected + 1),
            _ => return Action::None,
        }
        self.keep_selected_visible();
        Action::Redraw
    }

    /// Left, Backspace, Alt+Up: closes the selected open folder, else selects its parent.
    fn collapse(&mut self, index: &PathIndex) -> Action {
        let Some(row) = self.rows.get(self.selected) else {
            return Action::None;
        };
        if row.open && self.find.text().is_empty() {
            self.toggle(self.selected, index);
        } else {
            let dir = parent(&row.child.path);
            let Some(to) = self.rows.iter().position(|row| row.child.path == dir) else {
                return Action::None;
            };
            self.selected = to;
        }
        self.keep_selected_visible();
        Action::Redraw
    }

    fn keep_selected_visible(&mut self) {
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + self.page {
            self.scroll = self.selected + 1 - self.page;
        }
    }

    // ---- the open file ----

    /// A file was read and classified. Folder scroll stays; the selection moves to the file's row
    /// when the listing shows it, so closing the file lands on it.
    pub fn show_file(&mut self, file: OpenFile) {
        if let Some(row) = self
            .rows
            .iter()
            .position(|row| row.child.path == file.path())
        {
            self.selected = row;
        }
        self.bump_blame();
        self.removed = false;
        self.cursor = 1;
        self.clear_selection();
        self.file_scroll = 0;
        self.card = None;
        self.file = Some(file);
    }

    fn close_file_state(&mut self) {
        self.bump_blame();
        self.file = None;
        self.clear_selection();
        self.removed = false;
        self.card = None;
    }

    /// Back to the tree, with its scroll and selection as they were.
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
        // The same line numbers may hold other text now.
        self.clear_selection();
        self.cursor = self.cursor.clamp(1, lines.max(1));
        self.file_scroll = self.file_scroll.min(lines.saturating_sub(1));
        self.card = self.card.filter(|line| *line <= lines);
        self.file = Some(file);
    }

    /// Moves the cursor and drops the line selection.
    pub fn set_cursor(&mut self, line: u32) {
        self.anchor = None;
        self.move_cursor(line);
    }

    /// Selects from where the selection began (else the cursor) to `line`.
    pub fn extend_selection(&mut self, line: u32) {
        self.anchor.get_or_insert(self.cursor);
        self.move_cursor(line);
    }

    /// The first and last selected line (1-based).
    pub fn selection(&self) -> Option<(u32, u32)> {
        let anchor = self.anchor?;
        Some((anchor.min(self.cursor), anchor.max(self.cursor)))
    }

    /// `false` when nothing was selected.
    pub fn clear_selection(&mut self) -> bool {
        self.dragging = false;
        self.anchor.take().is_some()
    }

    /// The left button went down on `line`; with `extend` (Shift) the selection grows to it.
    pub fn press_line(&mut self, line: u32, extend: bool) {
        if extend {
            self.extend_selection(line);
        } else {
            self.set_cursor(line);
        }
        self.dragging = true;
    }

    /// The pointer is over `line`, the left button held or not.
    pub fn drag_to(&mut self, line: u32, held: bool) -> bool {
        self.dragging &= held;
        if !self.dragging || line == self.cursor {
            return false;
        }
        self.extend_selection(line);
        true
    }

    pub fn release_line(&mut self) {
        self.dragging = false;
    }

    fn move_cursor(&mut self, line: u32) {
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
    #[cfg(test)]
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
            Key::Esc => return self.esc(index),
            Key::AltLeft if self.file.is_some() => {
                self.close_file();
                return Action::Redraw;
            }
            // In the tree they go up a folder, even with a file shown beside it.
            Key::Backspace | Key::AltUp if self.keys_in_file() => {
                self.close_file();
                return Action::Redraw;
            }
            Key::Backspace | Key::AltUp => return self.collapse(index),
            Key::Char('t') => return Action::GoToFile,
            Key::Char('b') => return self.set_blame(!self.blame_on),
            _ => {}
        }
        if self.keys_in_file() {
            return self.file_key(key);
        }
        if self.file.is_some() {
            // Beside the tree, the file's own letters still work, and Enter on its row steps in.
            match key {
                Key::Char(_) => return self.file_key(key),
                Key::Enter
                    if self.file.as_ref().map(OpenFile::path)
                        == self.selected_child().map(|child| child.path.as_str()) =>
                {
                    self.tree_keys = false;
                    return Action::Redraw;
                }
                _ => {}
            }
        }
        self.list_key(key, index)
    }

    /// Card, else pinned job, else back to the tree. In the tree: clears the filter.
    fn esc(&mut self, index: &PathIndex) -> Action {
        if self.card.take().is_some() || self.pinned_job.take().is_some() {
            return Action::Redraw;
        }
        if self.file.is_some() {
            self.close_file();
            return Action::Redraw;
        }
        if self.clear_find(index) {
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
            Key::Left => return self.collapse(index),
            Key::Right => return self.expand(index),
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
        self.keep_selected_visible();
        Action::Redraw
    }

    fn enter_selected(&mut self, index: &PathIndex) -> Action {
        let Some(child) = self.selected_child().cloned() else {
            return Action::None;
        };
        if child.is_dir {
            self.toggle(self.selected, index);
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

    fn paths(tab: &ProjectTab) -> Vec<&str> {
        tab.rows()
            .iter()
            .map(|row| row.child.path.as_str())
            .collect()
    }

    #[test]
    fn a_file_shown_for_the_selection_leaves_the_keys_in_the_tree() {
        let index = index();
        let mut tab = ProjectTab::new(false);
        tab.refresh(&index);
        tab.key(Key::End, &index);
        let selected = tab.selected();
        let path = tab.selected_child().unwrap().path.clone();
        tab.show_file(text(&path, 9));
        tab.set_tree_keys(true);
        tab.key(Key::Up, &index);
        assert_eq!((tab.selected(), tab.cursor()), (selected - 1, 1));
        tab.key(Key::Down, &index);
        // Enter on the shown file's row steps into the code.
        assert_eq!(tab.key(Key::Enter, &index), Action::Redraw);
        assert!(tab.keys_in_file());
        tab.key(Key::Down, &index);
        assert_eq!((tab.selected(), tab.cursor()), (selected, 2));
    }

    #[test]
    fn folders_open_and_close_in_the_same_list() {
        let idx = index();
        let mut tab = ProjectTab::new(true);
        tab.refresh(&idx);
        assert_eq!(paths(&tab), ["src", "README.md", "z.txt"]);
        assert_eq!(tab.key(Key::Enter, &idx), Action::Redraw);
        assert_eq!(
            paths(&tab),
            [
                "src",
                "src/sub",
                "src/a.rs",
                "src/b.rs",
                "README.md",
                "z.txt"
            ]
        );
        tab.key(Key::Right, &idx);
        assert_eq!(tab.selected(), 1);
        tab.key(Key::Left, &idx);
        assert_eq!(tab.selected(), 0);
        tab.key(Key::Left, &idx);
        assert_eq!(paths(&tab), ["src", "README.md", "z.txt"]);
    }

    #[test]
    fn refresh_closes_gone_folders_and_keeps_the_selected_path() {
        let mut tab = ProjectTab::new(true);
        tab.reveal("src/sub/c.rs", &index());
        tab.select(2);
        assert_eq!(tab.selected_child().unwrap().path, "src/sub/c.rs");
        let idx = PathIndex::from_ls_files(b"aaa\0src/sub/c.rs\0", 100);
        tab.refresh(&idx);
        assert_eq!(tab.selected_child().unwrap().path, "src/sub/c.rs");
        tab.refresh(&PathIndex::from_ls_files(b"aaa\0", 100));
        assert_eq!(paths(&tab), ["aaa"]);
        assert_eq!(tab.open_dirs().count(), 0);
        assert_eq!(tab.selected(), 0);
    }

    #[test]
    fn the_filter_selects_a_file_and_esc_clears_it() {
        let idx = index();
        let mut tab = ProjectTab::new(true);
        tab.refresh(&idx);
        tab.find_key("c", Some("c"), &idx);
        assert_eq!(paths(&tab), ["src", "src/sub", "src/sub/c.rs"]);
        assert_eq!(tab.selected_child().unwrap().path, "src/sub/c.rs");
        assert_eq!(tab.key(Key::Esc, &idx), Action::Redraw);
        assert_eq!(paths(&tab), ["src", "README.md", "z.txt"]);
        assert_eq!(tab.key(Key::Esc, &idx), Action::None);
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
        tab.key(Key::Down, &idx);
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
        // Backspace in a file goes back to the tree; again selects the parent folder.
        tab.key(Key::Backspace, &idx);
        assert!(tab.file().is_none());
        tab.key(Key::Backspace, &idx);
        assert_eq!(tab.selected(), 0);
    }

    #[test]
    fn drag_and_shift_select_a_line_range_until_the_cursor_moves() {
        let mut tab = ProjectTab::new(false);
        tab.show_file(text("z.txt", 10));
        assert_eq!(tab.selection(), None);
        tab.press_line(5, false);
        assert_eq!(tab.selection(), None);
        assert!(tab.drag_to(2, true));
        assert_eq!(tab.selection(), Some((2, 5)));
        assert!(!tab.drag_to(8, false));
        assert!(!tab.drag_to(8, true));
        assert_eq!(tab.selection(), Some((2, 5)));
        tab.press_line(9, true);
        assert_eq!(tab.selection(), Some((5, 9)));
        tab.extend_selection(99);
        assert_eq!(tab.selection(), Some((5, 10)));
        tab.set_cursor(3);
        assert_eq!(tab.selection(), None);
        tab.extend_selection(4);
        tab.file_changed(text("z.txt", 10));
        assert_eq!(tab.selection(), None);
        tab.extend_selection(6);
        tab.close_file();
        assert_eq!(tab.selection(), None);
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
}

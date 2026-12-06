//! Memory tab data and pure note navigation, search and graph logic.

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    time::Instant,
};

use roomia_core::vault::{Listed, note::Note, stale::Staleness};

use super::graph_sim::{Camera, Frame, GraphInput, Params, SimRunner, Vec2};
use crate::theme::Color;

pub const FOLDERS: [&str; 5] = ["knowledge", "decisions", "open", "log", "user"];

/// The layout seed: the same vault always opens to the same picture.
const GRAPH_SEED: u64 = 0x5eed_9a7f;

#[derive(Clone, Debug, PartialEq)]
pub struct MemoryNote {
    pub path: String,
    pub note: Note,
    pub state: Staleness,
}

impl From<Listed> for MemoryNote {
    fn from(note: Listed) -> Self {
        Self {
            path: note.path,
            note: note.note,
            state: note.state,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub vault_root: PathBuf,
    pub notes: Vec<MemoryNote>,
    pub obsidian_installed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    pub name: String,
    pub folders: Vec<Folder>,
    pub notes: Vec<usize>,
}

/// Where the graph was last painted, in window pixels. The paint writes it; pointer events and
/// the next frame read it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Viewport {
    pub origin: Vec2,
    pub size: Vec2,
}

/// What the pointer is doing in the graph.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Drag {
    #[default]
    None,
    /// Panning from empty space. `velocity` is screen pixels per second, smoothed.
    Pan {
        last: Vec2,
        at: Instant,
        velocity: Vec2,
        moved: f32,
    },
    /// Holding a node. `grab` is the node centre minus the pointer, in world units.
    Node {
        node: usize,
        grab: Vec2,
        last: Vec2,
        moved: f32,
    },
}

/// The graph's physics, camera and pointer state.
#[derive(Debug, Default)]
pub struct GraphState {
    runner: Option<SimRunner>,
    input: GraphInput,
    frame: Frame,
    pub camera: Camera,
    pub edges: Vec<(usize, usize)>,
    pub degree: Vec<u32>,
    /// Linked notes, both directions, per note.
    pub neighbours: Vec<Vec<usize>>,
    /// Index into [`FOLDERS`], or `FOLDERS.len()` for anything else.
    pub groups: Vec<usize>,
    /// Notes written or checked in the last day.
    pub recent: Vec<bool>,
    pub hover: Option<usize>,
    pub drag: Drag,
    pub viewport: Rc<Cell<Viewport>>,
    seen_viewport: Viewport,
    last_tick: Option<Instant>,
    /// Bumped by every click, so a single click that turns out to be a double does nothing.
    pub click: u64,
}

impl GraphState {
    pub(crate) fn set_notes(&mut self, notes: &[MemoryNote]) {
        self.edges = graph_edges(notes);
        self.degree = vec![0; notes.len()];
        self.neighbours = vec![Vec::new(); notes.len()];
        for &(from, to) in &self.edges {
            if from == to {
                continue;
            }
            self.degree[from] += 1;
            self.degree[to] += 1;
            self.neighbours[from].push(to);
            self.neighbours[to].push(from);
        }
        for list in &mut self.neighbours {
            list.sort_unstable();
            list.dedup();
        }
        self.groups = notes.iter().map(|note| folder_group(&note.path)).collect();
        let today = chrono::Utc::now().date_naive();
        self.recent = notes
            .iter()
            .map(|note| {
                [note.note.created(), note.note.checked()]
                    .into_iter()
                    .flatten()
                    .filter_map(|text| {
                        chrono::NaiveDate::parse_from_str(text.get(..10)?, "%Y-%m-%d").ok()
                    })
                    .any(|date| (today - date).num_days() <= 1)
            })
            .collect();
        let group_count = if self.groups.contains(&FOLDERS.len()) {
            FOLDERS.len() + 1
        } else {
            FOLDERS.len()
        };
        self.input = GraphInput {
            keys: notes.iter().map(|note| note.path.clone()).collect(),
            groups: self.groups.clone(),
            group_count,
            edges: self.edges.clone(),
        };
        if self.hover.is_some_and(|hover| hover >= notes.len()) {
            self.hover = None;
        }
        if matches!(self.drag, Drag::Node { node, .. } if node >= notes.len()) {
            self.drag = Drag::None;
        }
        if let Some(runner) = &mut self.runner {
            runner.set_graph(self.input.clone());
        }
    }

    /// The graph is on screen: the physics runs (starting it the first time).
    pub fn show(&mut self) {
        match &self.runner {
            Some(runner) => runner.pause(false),
            None => {
                self.runner = Some(SimRunner::start(
                    self.input.clone(),
                    GRAPH_SEED,
                    Params::default(),
                ));
            }
        }
    }

    /// The graph left the screen: the physics stops stepping and keeps its positions.
    pub fn hide(&mut self) {
        if let Some(runner) = &self.runner {
            runner.pause(true);
        }
        self.drag = Drag::None;
        self.hover = None;
    }

    /// Takes the latest positions and advances the camera. Returns whether another frame is
    /// wanted (the physics is awake, the camera is moving or the size changed).
    pub fn advance(&mut self, now: Instant) -> bool {
        let awake = self
            .runner
            .as_ref()
            .is_some_and(|runner| runner.latest(&mut self.frame));
        let viewport = self.viewport.get();
        let resized = viewport.size != self.seen_viewport.size;
        if resized {
            self.seen_viewport = viewport;
            self.camera.viewport = [viewport.size[0].max(1.0), viewport.size[1].max(1.0)];
            if let Some(runner) = &self.runner {
                runner.wake();
            }
        }
        let dt = self
            .last_tick
            .map_or(0.0, |last| now.duration_since(last).as_secs_f32());
        let fit = self
            .camera
            .follow
            .then(|| self.camera.fit_for(self.positions(), FIT_MARGIN))
            .flatten();
        let moving = self.camera.tick(dt, fit);
        let wanted = awake || moving || resized;
        self.last_tick = wanted.then_some(now);
        wanted
    }

    /// The positions for the current notes, empty until the physics has caught up with them.
    pub fn positions(&self) -> &[Vec2] {
        let current = self
            .runner
            .as_ref()
            .is_some_and(|runner| runner.generation() == self.frame.generation)
            && self.frame.positions.len() == self.input.keys.len();
        if current { &self.frame.positions } else { &[] }
    }

    #[cfg(test)]
    pub fn awake(&self) -> bool {
        self.runner.as_ref().is_some_and(SimRunner::awake)
    }

    pub fn pin(&self, node: usize, at: Vec2) {
        if let Some(runner) = &self.runner {
            runner.pin(node, at);
        }
    }

    pub fn release(&self) {
        if let Some(runner) = &self.runner {
            runner.release();
        }
    }

    /// Runs the layout again from its seed and fits it.
    pub fn reset(&mut self) {
        if let Some(runner) = &self.runner {
            runner.reset();
        }
        self.camera.fit();
    }

    /// Screen radius of a node with `degree` links at the current zoom.
    pub fn radius(&self, degree: u32) -> f32 {
        node_radius(degree, self.camera.zoom)
    }

    /// The node under a point of the graph (pixels from its top left), if any.
    pub fn node_at(&self, at: Vec2) -> Option<usize> {
        let slack = 4.0;
        let mut best: Option<(usize, f32)> = None;
        for (index, world) in self.positions().iter().enumerate() {
            let screen = self.camera.to_screen(*world);
            let radius = self.radius(self.degree.get(index).copied().unwrap_or(0)) + slack;
            let d2 = (screen[0] - at[0]).powi(2) + (screen[1] - at[1]).powi(2);
            if d2 <= radius * radius && best.is_none_or(|(_, best)| d2 < best) {
                best = Some((index, d2));
            }
        }
        best.map(|(index, _)| index)
    }

    /// Whether `note` is the hovered node or linked to it.
    pub fn lit(&self, note: usize) -> bool {
        self.hover.is_some_and(|hover| {
            hover == note
                || self
                    .neighbours
                    .get(hover)
                    .is_some_and(|list| list.binary_search(&note).is_ok())
        })
    }
}

/// Screen pixels kept free around a fitted graph.
pub const FIT_MARGIN: f32 = 36.0;

/// A node's radius on screen: a little larger with more links, scaled by zoom within limits.
pub fn node_radius(degree: u32, zoom: f32) -> f32 {
    let world = 5.0 + 1.6 * (degree as f32).sqrt().min(6.0);
    (world * zoom).clamp(1.6, 30.0)
}

fn folder_group(path: &str) -> usize {
    let top = path.split('/').next().unwrap_or_default();
    FOLDERS
        .iter()
        .position(|folder| *folder == top)
        .unwrap_or(FOLDERS.len())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Editor {
    pub path: String,
    pub text: String,
    pub is_new: bool,
}

#[derive(Debug, Default)]
pub struct MemoryTab {
    room: Option<PathBuf>,
    snapshot: Option<Result<Snapshot, String>>,
    selected: Option<String>,
    pub search: String,
    pub show_graph: bool,
    pub show_logs: bool,
    pub editor: Option<Editor>,
    pub saving: bool,
    pub error: Option<String>,
    pub graph: GraphState,
}

impl MemoryTab {
    pub fn show_room(&mut self, room: &Path) {
        if self.room.as_deref() == Some(room) {
            return;
        }
        self.room = Some(room.to_owned());
        self.snapshot = None;
        self.selected = None;
        self.search.clear();
        self.show_graph = false;
        self.show_logs = false;
        self.editor = None;
        self.saving = false;
        self.error = None;
        self.graph = GraphState::default();
    }

    pub fn set_snapshot(&mut self, room: &Path, snapshot: Result<Snapshot, String>) -> bool {
        if self.room.as_deref() != Some(room) {
            return false;
        }
        if self.snapshot.as_ref() == Some(&snapshot) {
            return false;
        }
        let notes = snapshot.as_ref().ok().map(|snapshot| &snapshot.notes);
        if self.selected.as_ref().is_none_or(|path| {
            !notes.is_some_and(|notes| notes.iter().any(|note| &note.path == path))
        }) {
            self.selected = notes.and_then(|notes| notes.first().map(|note| note.path.clone()));
        }
        self.graph.set_notes(notes.map_or(&[], Vec::as_slice));
        self.snapshot = Some(snapshot);
        true
    }

    pub fn snapshot(&self) -> Option<&Result<Snapshot, String>> {
        self.snapshot.as_ref()
    }

    pub fn notes(&self) -> &[MemoryNote] {
        match &self.snapshot {
            Some(Ok(snapshot)) => &snapshot.notes,
            _ => &[],
        }
    }

    pub fn selected(&self) -> Option<&MemoryNote> {
        let path = self.selected.as_deref()?;
        self.notes().iter().find(|note| note.path == path)
    }

    pub fn select(&mut self, path: &str) {
        if self.notes().iter().any(|note| note.path == path) {
            self.selected = Some(path.to_owned());
            self.editor = None;
            self.error = None;
        }
    }

    pub fn selected_path(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    pub fn visible_indices(&self) -> Vec<usize> {
        search(self.notes(), &self.search)
    }

    pub fn tree(&self) -> Vec<Folder> {
        build_tree(self.notes())
    }

    pub fn backlinks(&self) -> Vec<usize> {
        self.selected()
            .map(|selected| backlinks(self.notes(), &selected.path))
            .unwrap_or_default()
    }

    pub fn vault_root(&self) -> Option<&Path> {
        match self.snapshot.as_ref()? {
            Ok(snapshot) => Some(snapshot.vault_root.as_path()),
            Err(_) => None,
        }
    }

    pub fn obsidian_installed(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|snapshot| matches!(snapshot, Ok(snapshot) if snapshot.obsidian_installed))
    }

    pub fn begin_edit(&mut self, path: String, text: String, is_new: bool) {
        self.editor = Some(Editor { path, text, is_new });
        self.error = None;
    }

    pub fn open_new_note(&mut self, path: String) {
        self.selected = Some(path.clone());
        self.editor = Some(Editor {
            path,
            text: String::new(),
            is_new: true,
        });
        self.error = None;
    }

    pub fn finish_save(&mut self, result: Result<(), String>) {
        self.saving = false;
        match result {
            Ok(()) => {
                self.error = None;
                // Saved once, the note is the user's even if empty.
                if let Some(editor) = &mut self.editor {
                    editor.is_new = false;
                }
            }
            Err(error) => self.error = Some(error),
        }
    }

    /// Closes the editor. Returns the path of a note created by "New note" and never saved, for
    /// the caller to remove if it is still empty on disk.
    pub fn close_editor(&mut self) -> Option<String> {
        self.error = None;
        self.editor
            .take()
            .filter(|editor| editor.is_new)
            .map(|editor| editor.path)
    }
}

pub fn build_tree(notes: &[MemoryNote]) -> Vec<Folder> {
    let mut roots: Vec<Folder> = FOLDERS
        .iter()
        .map(|name| Folder {
            name: (*name).to_owned(),
            folders: Vec::new(),
            notes: Vec::new(),
        })
        .collect();
    for (index, note) in notes.iter().enumerate() {
        let mut parts = note.path.split('/').peekable();
        let Some(root_name) = parts.next() else {
            continue;
        };
        let Some(root) = roots.iter_mut().find(|folder| folder.name == root_name) else {
            continue;
        };
        let mut folder = root;
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                folder.notes.push(index);
            } else {
                let position = folder
                    .folders
                    .iter()
                    .position(|child| child.name == part)
                    .unwrap_or_else(|| {
                        folder.folders.push(Folder {
                            name: part.to_owned(),
                            folders: Vec::new(),
                            notes: Vec::new(),
                        });
                        folder.folders.len() - 1
                    });
                folder = &mut folder.folders[position];
            }
        }
    }
    roots
}

pub fn search(notes: &[MemoryNote], query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    notes
        .iter()
        .enumerate()
        .filter(|(_, note)| {
            query.is_empty()
                || note.path.to_lowercase().contains(&query)
                || note
                    .note
                    .summary()
                    .is_some_and(|summary| summary.to_lowercase().contains(&query))
                || note.note.body.to_lowercase().contains(&query)
        })
        .map(|(index, _)| index)
        .collect()
}

pub fn resolve_link(notes: &[MemoryNote], target: &str) -> Option<usize> {
    let target = target
        .split(['|', '#'])
        .next()
        .unwrap_or_default()
        .trim()
        .trim_start_matches("./");
    if target.is_empty() {
        return None;
    }
    let with_extension = if target.ends_with(".md") {
        target.to_owned()
    } else {
        format!("{target}.md")
    };
    notes
        .iter()
        .position(|note| note.path == target || note.path == with_extension)
        .or_else(|| {
            let basename = Path::new(target).file_stem()?.to_str()?;
            notes.iter().position(|note| {
                Path::new(&note.path)
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    == Some(basename)
            })
        })
        .or_else(|| {
            notes.iter().position(|note| {
                note.note
                    .summary()
                    .is_some_and(|summary| summary.eq_ignore_ascii_case(target))
            })
        })
}

pub fn backlinks(notes: &[MemoryNote], path: &str) -> Vec<usize> {
    notes
        .iter()
        .enumerate()
        .filter(|(_, note)| {
            note.note.links().iter().any(|target| {
                resolve_link(notes, target).is_some_and(|target| notes[target].path == path)
            })
        })
        .map(|(index, _)| index)
        .collect()
}

/// `palette` is the theme's `colors.writers`, never empty.
pub fn writer_color(writer: Option<&str>, palette: &[Color]) -> Color {
    match writer {
        None | Some("user") => Color::rgb(0xb7bac2),
        Some("roomia") => Color::rgb(0x777d88),
        Some(writer) => {
            let hash = writer.bytes().fold(0xcbf29ce484222325_u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
            });
            palette
                .get(hash as usize % palette.len().max(1))
                .copied()
                .unwrap_or(Color::rgb(0xb7bac2))
        }
    }
}

pub fn is_faded(note: &MemoryNote) -> bool {
    matches!(note.state, Staleness::MaybeOutdated | Staleness::AnchorLost)
        || matches!(
            note.note.status(),
            Some("wrong" | "outdated" | "superseded" | "closed" | "done" | "dropped")
        )
}

pub fn is_thick_border(note: &MemoryNote) -> bool {
    matches!(note.note.note_type(), Some("trap" | "rule"))
}

/// Every resolved link as `(source, target)`, once each, in note and link order. Resolves the
/// way [`resolve_link`] does, through indexes, so thousands of notes stay fast.
pub fn graph_edges(notes: &[MemoryNote]) -> Vec<(usize, usize)> {
    let mut by_path: HashMap<&str, usize> = HashMap::with_capacity(notes.len());
    let mut by_stem: HashMap<&str, usize> = HashMap::with_capacity(notes.len());
    let mut by_summary: HashMap<String, usize> = HashMap::with_capacity(notes.len());
    for (index, note) in notes.iter().enumerate() {
        by_path.entry(note.path.as_str()).or_insert(index);
        if let Some(stem) = Path::new(&note.path)
            .file_stem()
            .and_then(|stem| stem.to_str())
        {
            by_stem.entry(stem).or_insert(index);
        }
        if let Some(summary) = note.note.summary() {
            by_summary
                .entry(summary.to_ascii_lowercase())
                .or_insert(index);
        }
    }
    let resolve = |target: &str| -> Option<usize> {
        let target = target
            .split(['|', '#'])
            .next()
            .unwrap_or_default()
            .trim()
            .trim_start_matches("./");
        if target.is_empty() {
            return None;
        }
        let with_extension = if target.ends_with(".md") {
            target.to_owned()
        } else {
            format!("{target}.md")
        };
        let exact = [by_path.get(target), by_path.get(with_extension.as_str())]
            .into_iter()
            .flatten()
            .min()
            .copied();
        exact
            .or_else(|| {
                let stem = Path::new(target).file_stem()?.to_str()?;
                by_stem.get(stem).copied()
            })
            .or_else(|| by_summary.get(&target.to_ascii_lowercase()).copied())
    };
    let mut seen = HashSet::new();
    let mut edges = Vec::new();
    for (source, note) in notes.iter().enumerate() {
        for target in note.note.links() {
            if let Some(target) = resolve(&target)
                && seen.insert((source, target))
            {
                edges.push((source, target));
            }
        }
    }
    edges
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use roomia_core::vault::note::Note;

    fn note(path: &str, body: &str, front: &str) -> MemoryNote {
        MemoryNote {
            path: path.into(),
            note: Note::parse(&format!("---\n{front}\n---\n{body}")),
            state: Staleness::Fresh,
        }
    }

    #[test]
    fn builds_folder_tree_with_nested_log_notes() {
        let notes = vec![
            note("knowledge/how.md", "body", ""),
            note("log/jobs/2026-01/job.md", "body", ""),
            note("user/note.md", "body", ""),
        ];
        let tree = build_tree(&notes);
        assert_eq!(
            tree.iter()
                .map(|folder| folder.name.as_str())
                .collect::<Vec<_>>(),
            ["knowledge", "decisions", "open", "log", "user"]
        );
        assert_eq!(tree[0].notes, [0]);
        assert_eq!(tree[3].folders[0].name, "jobs");
        assert_eq!(tree[4].notes, [2]);
    }

    #[test]
    fn resolves_wikilinks_and_builds_backlinks_and_search_results() {
        let notes = vec![
            note(
                "knowledge/merge.md",
                "[[decisions/locking|locking]]",
                "summary: Merge locking",
            ),
            note("decisions/locking.md", "A rule", "type: rule"),
            note("user/scratch.md", "nothing", ""),
        ];
        assert_eq!(resolve_link(&notes, "decisions/locking|locking"), Some(1));
        assert_eq!(backlinks(&notes, "decisions/locking.md"), [0]);
        assert_eq!(search(&notes, "merge lock"), [0]);
        assert_eq!(search(&notes, "nothing"), [2]);
    }

    #[test]
    fn graph_positions_and_writer_colours_are_stable() {
        let notes = vec![
            note("knowledge/a.md", "[[decisions/b]]", "writer: one"),
            note("decisions/b.md", "", "writer: two"),
            note("log/today.md", "", ""),
        ];
        assert_eq!(graph_edges(&notes), [(0, 1)]);
        let palette = crate::theme::Theme::default().colors.writers;
        let color = |writer| writer_color(Some(writer), &palette);
        assert_eq!(color("roomia"), color("roomia"));
        assert_ne!(color("user"), color("roomia"));
        assert_ne!(color("one"), color("two"));
        // A theme's own colours are used.
        let mine = [crate::theme::Color::rgb(0x010203)];
        assert_eq!(writer_color(Some("one"), &mine), mine[0]);
    }

    #[test]
    fn indexed_edges_resolve_like_resolve_link() {
        let mut notes = synthetic_notes(300, 4);
        notes.push(note(
            "user/dup.md",
            "[[Dup]] [[knowledge/n-1]] [[nothing]]",
            "",
        ));
        notes.push(note("open/dup.md", "", "summary: Dup"));
        let mut slow = Vec::new();
        for (source, note) in notes.iter().enumerate() {
            for target in note.note.links() {
                if let Some(target) = resolve_link(&notes, &target)
                    && !slow.contains(&(source, target))
                {
                    slow.push((source, target));
                }
            }
        }
        assert!(slow.len() > 300);
        assert_eq!(graph_edges(&notes), slow);
    }

    #[test]
    fn graph_state_counts_links_marks_recent_notes_and_finds_nodes() {
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let notes = vec![
            note("knowledge/a.md", "[[decisions/b]] [[c]]", "writer: one"),
            note(
                "decisions/b.md",
                "[[knowledge/a]]",
                &format!("created: {today}"),
            ),
            note("elsewhere/c.md", "", "created: 2001-01-01"),
        ];
        let mut graph = GraphState::default();
        graph.set_notes(&notes);
        assert_eq!(graph.edges, [(0, 1), (0, 2), (1, 0)]);
        assert_eq!(graph.degree, [3, 2, 1]);
        assert_eq!(graph.neighbours, [vec![1, 2], vec![0], vec![0]]);
        assert_eq!(graph.groups, [0, 1, FOLDERS.len()]);
        assert_eq!(graph.recent, [false, true, false]);
        assert_eq!(graph.input.group_count, FOLDERS.len() + 1);
        graph.hover = Some(2);
        assert!(graph.lit(0) && graph.lit(2) && !graph.lit(1));
        // Nothing is placed until the physics has published positions for these notes.
        assert!(graph.positions().is_empty());
        assert_eq!(graph.node_at([0.0, 0.0]), None);
        assert!(node_radius(25, 1.0) > node_radius(0, 1.0));
        assert_eq!(node_radius(0, 0.0001), 1.6);
    }

    #[test]
    fn the_graph_physics_starts_when_shown_and_publishes_positions() {
        let notes = synthetic_notes(40, 2);
        let mut graph = GraphState::default();
        graph.set_notes(&notes);
        graph.viewport.set(Viewport {
            origin: [0.0, 0.0],
            size: [800.0, 600.0],
        });
        graph.show();
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        while graph.advance(Instant::now()) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert_eq!(graph.positions().len(), 40);
        assert!(!graph.awake());
        // Each placed node is found where it is drawn.
        let world = graph.positions()[7];
        let screen = graph.camera.to_screen(world);
        assert_eq!(graph.node_at(screen), Some(7));
        graph.hide();
        assert!(!graph.awake());
    }

    /// `n` notes spread over the folders, each linking to a few earlier ones. Built in memory
    /// for tests and timings; nothing is written to a vault.
    pub(crate) fn synthetic_notes(n: usize, seed: u64) -> Vec<MemoryNote> {
        let mut state = seed;
        let mut next = move |below: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) as usize) % below.max(1)
        };
        let path = |index: usize| format!("{}/n-{index}", FOLDERS[index % 4]);
        (0..n)
            .map(|index| {
                let links: Vec<String> = if index == 0 {
                    Vec::new()
                } else {
                    (0..1 + next(3))
                        .map(|_| format!("[[{}]]", path(next(index))))
                        .collect()
                };
                let writer = ["one", "two", "three", "roomia"][next(4)];
                note(
                    &format!("{}.md", path(index)),
                    &links.join(" "),
                    &format!("writer: {writer}"),
                )
            })
            .collect()
    }

    #[test]
    fn identifies_faded_notes_and_thick_border_types() {
        let mut outdated = note("knowledge/trap.md", "", "type: trap\nstatus: outdated");
        outdated.state = Staleness::MaybeOutdated;
        assert!(is_faded(&outdated));
        assert!(is_thick_border(&outdated));
    }

    #[test]
    fn closing_a_new_note_before_saving_hands_back_its_path() {
        let mut tab = MemoryTab::default();
        tab.open_new_note("user/note-1.md".into());
        assert_eq!(tab.close_editor().as_deref(), Some("user/note-1.md"));
        assert!(tab.editor.is_none());

        tab.open_new_note("user/note-2.md".into());
        tab.finish_save(Ok(()));
        assert_eq!(tab.close_editor(), None);

        tab.begin_edit("user/old.md".into(), "text".into(), false);
        assert_eq!(tab.close_editor(), None);
    }
}

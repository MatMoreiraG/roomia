//! Memory tab data and pure note navigation, search and graph logic.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use roomia_core::vault::{Listed, note::Note, stale::Staleness};

use crate::theme::Color;

const FOLDERS: [&str; 5] = ["knowledge", "decisions", "open", "log", "user"];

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

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GraphPoint {
    pub note: usize,
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GraphFolder {
    pub name: &'static str,
    pub x: f32,
    pub y: f32,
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
    graph: Vec<GraphPoint>,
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
        self.graph.clear();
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
        self.graph = notes.map_or_else(Vec::new, |notes| graph_layout(notes));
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

    pub fn graph(&self) -> &[GraphPoint] {
        &self.graph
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
            Ok(()) => self.error = None,
            Err(error) => self.error = Some(error),
        }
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

pub fn graph_layout(notes: &[MemoryNote]) -> Vec<GraphPoint> {
    let mut groups: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, note) in notes.iter().enumerate() {
        if let Some(folder) = note.path.split('/').next() {
            groups.entry(folder).or_default().push(index);
        }
    }
    let mut positions = vec![
        GraphPoint {
            note: 0,
            x: 0.5,
            y: 0.5
        };
        notes.len()
    ];
    for (folder_index, folder) in FOLDERS.iter().enumerate() {
        let Some(indices) = groups.get(folder) else {
            continue;
        };
        let center_angle = -std::f32::consts::FRAC_PI_2
            + std::f32::consts::TAU * folder_index as f32 / FOLDERS.len() as f32;
        let center_x = 0.5 + center_angle.cos() * 0.32;
        let center_y = 0.5 + center_angle.sin() * 0.32;
        for (place, &note) in indices.iter().enumerate() {
            let angle = std::f32::consts::TAU * place as f32 / indices.len() as f32;
            let radius = if indices.len() == 1 {
                0.0
            } else {
                (0.055 + 0.012 * (indices.len() as f32).sqrt()).min(0.18)
            };
            positions[note] = GraphPoint {
                note,
                x: (center_x + angle.cos() * radius).clamp(0.06, 0.94),
                y: (center_y + angle.sin() * radius).clamp(0.08, 0.92),
            };
        }
    }
    positions
}

pub fn graph_folders() -> Vec<GraphFolder> {
    FOLDERS
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let angle = -std::f32::consts::FRAC_PI_2
                + std::f32::consts::TAU * index as f32 / FOLDERS.len() as f32;
            GraphFolder {
                name,
                x: 0.5 + angle.cos() * 0.43,
                y: 0.5 + angle.sin() * 0.43,
            }
        })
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

pub fn graph_edges(notes: &[MemoryNote]) -> Vec<(usize, usize)> {
    let mut edges = Vec::new();
    for (source, note) in notes.iter().enumerate() {
        for target in note.note.links() {
            if let Some(target) = resolve_link(notes, &target)
                && !edges.contains(&(source, target))
            {
                edges.push((source, target));
            }
        }
    }
    edges
}

#[cfg(test)]
mod tests {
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
        assert_eq!(graph_layout(&notes), graph_layout(&notes));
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
    fn identifies_faded_notes_and_thick_border_types() {
        let mut outdated = note("knowledge/trap.md", "", "type: trap\nstatus: outdated");
        outdated.state = Staleness::MaybeOutdated;
        assert!(is_faded(&outdated));
        assert!(is_thick_border(&outdated));
    }
}

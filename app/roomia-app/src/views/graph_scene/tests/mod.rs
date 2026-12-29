use super::*;
use crate::state::graph_density::{Density, budget};
use crate::state::graph_filter::GraphFilter;
use crate::state::graph_prepare::PreparedGraph;
use crate::state::graph_sim::{GraphSim, Params};
use crate::state::map_level::tests::{
    FOLDERS as MAP_FOLDERS, level as map_level_of, notes as map_notes,
};
use crate::state::map_level::{self, MAP_ZOOM};
use crate::state::memory::tests::{
    REALISTIC_MIX, print_table, realistic_folders, realistic_vault, synthetic_notes,
    synthetic_notes_worded,
};
use crate::state::memory::{Snapshot, Viewport, note_title};
use crate::views::memory_graph::card_notes;
use roomia_core::vault::{note::Note, stale::Staleness};
use std::collections::BTreeSet;
use std::time::Instant;

mod bench;
mod build;
mod cache;
mod map;
mod paint;

/// Shows the graph for `notes` in an 1200 by 800 view and waits until the physics sleeps.
fn settled(notes: &[MemoryNote]) -> GraphState {
    settled_with(notes, None)
}

/// [`settled`] under hardware `knobs`, so the physics follows the profile's tick rate and
/// `graph_sim_node_cap` (a vault above the cap keeps its spawn layout).
fn settled_with(notes: &[MemoryNote], knobs: Option<crate::state::hardware::Knobs>) -> GraphState {
    let mut graph = GraphState::default();
    graph.lens = Lens::OFF;
    if let Some(knobs) = knobs {
        graph.set_knobs(knobs);
    }
    graph.set_notes(notes, &[]);
    graph.viewport.set(Viewport {
        origin: [0.0, 0.0],
        size: [1200.0, 800.0],
    });
    graph.show();
    let deadline = Instant::now() + Duration::from_secs(120);
    while graph.advance(Instant::now()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(15));
    }
    settle_camera(&mut graph);
    graph
}

/// Runs the camera on a made-up 60 Hz clock until it stops moving.
fn settle_camera(graph: &mut GraphState) {
    let mut at = Instant::now();
    for _ in 0..600 {
        at += Duration::from_millis(16);
        if !graph.advance(at) {
            break;
        }
    }
}

fn note(path: &str, front: &str) -> MemoryNote {
    MemoryNote {
        path: path.into(),
        note: Note::parse(&format!("---\n{front}\n---\n")),
        state: Staleness::Fresh,
    }
}

/// The node the scene draws for graph node `index`, found by its screen position.
fn drawn<'a>(scene: &'a Scene, graph: &GraphState, index: usize) -> &'a NodeDraw {
    let at = graph.to_screen(graph.positions()[index]);
    scene
        .nodes
        .iter()
        .find(|node| (node.at[0] - at[0]).abs() < 0.01 && (node.at[1] - at[1]).abs() < 0.01)
        .unwrap()
}

/// The graph for `notes` where the physics first placed it (not settled), fitted to an
/// 1200 by 800 view, physics paused: fast enough for thousands of notes in a debug test.
fn placed(notes: &[MemoryNote]) -> GraphState {
    let mut graph = GraphState::default();
    graph.lens = Lens::OFF;
    graph.set_notes(notes, &[]);
    graph.viewport.set(Viewport {
        origin: [0.0, 0.0],
        size: [1200.0, 800.0],
    });
    graph.show();
    let deadline = Instant::now() + Duration::from_secs(60);
    while graph.positions().len() != notes.len() && Instant::now() < deadline {
        graph.advance(Instant::now());
        std::thread::sleep(Duration::from_millis(5));
    }
    graph.hide();
    graph.poll();
    graph.camera.fit();
    settle_camera(&mut graph);
    graph
}

fn label_alpha(scene: &Scene, theme: &crate::theme::Theme) -> Vec<f32> {
    let full = theme.colors.text.a;
    scene
        .labels
        .iter()
        .map(|label| label.color.a / full)
        .collect()
}

/// A view of the whole map (in its own units) in an 1200 by 800 view, no lens, its zoom
/// times `shrink`.
fn map_view(level: &MapLevel, shrink: f32) -> MapView<'static> {
    let mut camera = Camera::default();
    camera.viewport = [1200.0, 800.0];
    let (lo, hi) = level.bounds;
    let (center, zoom) = camera.fit_for(&[lo, hi], 20.0, Lens::OFF).unwrap();
    camera.center = center;
    camera.zoom = zoom * shrink;
    MapView {
        camera,
        lens: Lens::OFF,
        positions: &[],
        edges: &[],
    }
}

fn regions_with_notes(level: &MapLevel) -> usize {
    level.regions.iter().filter(|r| r.notes > 0).count()
}

/// Builds the Map level for the graph's notes, as the view does: on the map the physics
/// lays the notes out in.
fn attach_map(graph: &mut GraphState) {
    let notes: Vec<map_level::MapNote> = (0..graph.len())
        .map(|i| map_level::MapNote {
            folder: graph.info[i].folder.as_ref(),
            salt: i as u64,
            rank: graph.importance.rank_of(i),
            score: graph.importance.score_of(i),
            faded: false,
        })
        .collect();
    let map = graph.map().cloned().expect("the graph has a map");
    let level = MapLevel::build(map, &notes, (graph.build_id(), 0));
    graph.map_level = Some(std::rc::Rc::new(level));
}

/// What the view's `prepare_map_level` costs the UI thread on every apply: the real
/// `memory_graph::card_notes` and the `MapLevel` built from them. Returns the two times in
/// ms and the level.
fn apply_ui_cost(graph: &GraphState, snapshot: &Snapshot) -> (f64, f64, MapLevel) {
    let started = Instant::now();
    let cards = card_notes(snapshot, graph);
    let cards_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    let info = graph.whole_info();
    let map = graph.map().cloned().expect("the graph has a map");
    let map_notes: Vec<map_level::MapNote> = cards
        .iter()
        .enumerate()
        .map(|(index, note)| map_level::MapNote {
            folder: &note.folder,
            // FNV-1a over the key, as `memory_graph::key_hash`.
            salt: note.key.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
            }),
            rank: note.rank,
            score: note.score,
            faded: info[index].faded,
        })
        .collect();
    let level = MapLevel::build_visible(
        map,
        &map_notes,
        graph.whole_visible_mask(),
        (graph.build_id(), 0),
        graph.filter_rev(),
    );
    (cards_ms, started.elapsed().as_secs_f64() * 1000.0, level)
}

use super::*;
use roomia_core::vault::note::Note;

/// Builds `large_count` notes in `files/` grouped into `clusters` tightly linked clusters
/// (with cross-cluster links and cross-region links to `decisions/`).
fn large_region_notes(large_count: usize, clusters: usize) -> Vec<MemoryNote> {
    let mut notes = Vec::with_capacity(large_count + 4);
    let per_cluster = (large_count / clusters).max(1);
    for i in 0..large_count {
        let c = (i / per_cluster).min(clusters - 1);
        let cluster_start = c * per_cluster;
        let mut body = String::new();
        // Link to cluster head and previous node in cluster to form tight clusters.
        if i > cluster_start {
            body.push_str(&format!("[[files/n{cluster_start}]] "));
            body.push_str(&format!("[[files/n{}]] ", i - 1));
        }
        // Add occasional cross-cluster links so sub-regions have sibling ghosts.
        if i == cluster_start && c > 0 {
            let prev_head = (c - 1) * per_cluster;
            body.push_str(&format!("[[files/n{prev_head}]] "));
        }
        // Link cluster heads to another region (`decisions/`) for cross-region ghosts.
        if i == cluster_start {
            body.push_str(&format!("[[decisions/d{}]]", c % 4));
        }
        notes.push(MemoryNote {
            path: format!("files/n{i}.md"),
            note: Note::parse(&format!("---\nsummary: note {i}\n---\n{body}\n")),
            state: Staleness::Fresh,
        });
    }
    for d in 0..4 {
        notes.push(MemoryNote {
            path: format!("decisions/d{d}.md"),
            note: Note::parse(&format!("---\nsummary: decision {d}\n---\n")),
            state: Staleness::Fresh,
        });
    }
    notes
}

#[test]
fn large_region_builds_sub_map_and_small_region_does_not() {
    // Exactly `SUBREGION_MIN` (1,500) notes: does NOT build `sub_map`.
    let small_notes = large_region_notes(SUBREGION_MIN, 6);
    let mut small = GraphState {
        lens: Lens::OFF,
        ..GraphState::default()
    };
    small.set_notes(&small_notes, &[]);
    let files_id = small.map().unwrap().region("files").unwrap();
    assert!(small.open_region(files_id));
    let open = small.region().unwrap();
    assert_eq!(open.own, SUBREGION_MIN);
    assert!(open.sub_map.is_none());
    assert!(open.sub.is_none());
    assert!(!small.is_subregion_map());

    // `SUBREGION_MIN + 1` (1,501) notes: builds `sub_map`.
    let big_notes = large_region_notes(SUBREGION_MIN + 1, 16);
    let mut big = GraphState {
        lens: Lens::OFF,
        ..GraphState::default()
    };
    big.set_notes(&big_notes, &[]);
    let files_id = big.map().unwrap().region("files").unwrap();
    assert!(big.open_region(files_id));
    let open = big.region().unwrap();
    assert_eq!(open.own, SUBREGION_MIN + 1);
    assert!(open.sub.is_none());
    let sub_map = open
        .sub_map
        .as_ref()
        .expect("sub_map built for > 1500 notes");
    assert!(!sub_map.regions.is_empty());
    assert!(sub_map.regions.len() <= crate::state::graph_map::MAX_SUBREGIONS);
    assert!(big.is_subregion_map());
}

#[test]
fn entering_and_leaving_subregion_steps_back_to_parent_then_map() {
    let notes = large_region_notes(SUBREGION_MIN + 20, 8);
    let mut graph = GraphState {
        lens: Lens::OFF,
        ..GraphState::default()
    };
    graph.viewport.set(Viewport {
        origin: [0.0, 0.0],
        size: [1200.0, 800.0],
    });
    graph.camera.viewport = [1200.0, 800.0];
    graph.set_notes(&notes, &[]);

    // Open the large `files` region.
    let files_id = graph.map().unwrap().region("files").unwrap();
    assert!(graph.open_region(files_id));
    let parent_own = graph.region().unwrap().own;
    let parent_len = graph.len();
    assert_eq!(parent_own, SUBREGION_MIN + 20);
    assert!(graph.is_subregion_map());
    let sub_map = graph.region().unwrap().sub_map.clone().unwrap();
    assert!(sub_map.regions.len() >= 2);

    // Drill into sub-region 0.
    assert!(graph.enter_subregion(0));
    assert!(!graph.is_subregion_map());
    let open = graph.region().unwrap();
    assert_eq!(open.id, files_id);
    assert_eq!(open.sub, Some(0));
    assert!(open.sub_name().is_some());
    assert!(open.own > 0 && open.own < parent_own);
    assert!(
        open.ghosts() > 0,
        "cross-cluster / cross-region 1-hop ghosts"
    );
    // Ghosts are pinned off the sub-region's coast, own nodes are free.
    let input = graph.input();
    assert!(input.part);
    for (i, fixed) in input.fixed.iter().enumerate() {
        assert_eq!(fixed.is_some(), i >= open.own);
        if let Some(spot) = fixed {
            assert!(
                !sub_map.inside(0, *spot),
                "ghost {i} sits inside sub-region 0"
            );
        }
    }
    // Cannot drill a second level inside a sub-region.
    assert!(!graph.enter_subregion(1));

    // First `leave_region`: returns from `Region { id, sub: Some(0) }` to `Region { id, sub: None }`.
    assert!(graph.leave_region());
    let open = graph.region().unwrap();
    assert_eq!(open.id, files_id);
    assert_eq!(open.sub, None);
    assert_eq!(open.own, parent_own);
    assert_eq!(graph.len(), parent_len);
    assert!(graph.is_subregion_map());

    // Second `leave_region`: returns from `Region { id, sub: None }` back to whole vault / Map.
    assert!(graph.leave_region());
    assert!(graph.region().is_none());
    assert_eq!(graph.len(), notes.len());

    // Re-enter region + sub-region, then `leave_to_map` jumps straight back to Map.
    assert!(graph.open_region(files_id));
    assert!(graph.enter_subregion(0));
    assert_eq!(graph.region().unwrap().sub, Some(0));
    assert!(graph.leave_to_map());
    assert!(graph.region().is_none());
    assert_eq!(graph.len(), notes.len());
}

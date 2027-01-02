use super::tests::*;
use super::*;
use crate::state::graph_camera::GraphCamera;

#[test]
fn auto_density_follows_measured_frames_and_a_chosen_level_ignores_them() {
    let mut graph = GraphState::default();
    assert_eq!(graph.effective_density(), Density::High);
    for _ in 0..29 {
        graph.frame_ms.set(30.0);
        graph.take_frame_time();
    }
    assert_eq!(graph.effective_density(), Density::High);
    graph.frame_ms.set(30.0);
    graph.take_frame_time();
    assert_eq!(graph.effective_density(), Density::Medium);
    assert_eq!(graph.budget(), budget(Density::Medium));
    // A taken measurement is not counted twice.
    graph.take_frame_time();
    assert_eq!(graph.frame_ms.get(), 0.0);
    // A chosen level is used as is and never reports Auto.
    graph.set_density(Density::Max);
    for _ in 0..100 {
        graph.density_frame(40.0);
    }
    assert_eq!(graph.effective_density(), Density::Max);
    graph.set_density(Density::Auto);
    assert_ne!(graph.effective_density(), Density::Auto);
}

#[test]
fn graph_positions_and_folder_colours_are_stable() {
    let notes = vec![
        note("knowledge/a.md", "[[decisions/b]]", "writer: one"),
        note("decisions/b.md", "", "writer: two"),
        note("log/today.md", "", ""),
    ];
    assert_eq!(graph_edges(&notes), [(0, 1)]);
    let colors = crate::theme::Theme::default().colors;
    // The colour follows the folder, whoever wrote the note.
    assert_eq!(note_folder("knowledge/a.md"), "knowledge");
    assert_eq!(note_folder("Start.md"), "other");
    assert_ne!(
        colors.folder_color(note_folder(&notes[0].path)),
        colors.folder_color(note_folder(&notes[1].path))
    );
    let mut graph = GraphState::default();
    graph.set_notes(&notes, &[]);
    assert_eq!(graph.folders, ["decisions", "knowledge", "log"]);
    assert_eq!(&*graph.info[0].folder, "knowledge");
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
    graph.set_notes(&notes, &[]);
    assert_eq!(graph.edges, [(0, 1), (0, 2), (1, 0)]);
    assert_eq!(graph.degree, [3, 2, 1]);
    assert_eq!(graph.neighbours, [vec![1, 2], vec![0], vec![0]]);
    assert_eq!(
        graph.groups,
        [
            folder_group("knowledge/a.md"),
            folder_group("decisions/b.md"),
            FOLDERS.len()
        ]
    );
    assert_eq!(graph.recent, [false, true, false]);
    // The graph lives on a biome map with one region per folder with notes.
    let map = graph.map().expect("a graph with notes has a map");
    assert_eq!(map.regions.len(), 3);
    assert_eq!(graph.input.regions.len(), 3);
    for (node, path) in ["knowledge/a.md", "decisions/b.md", "elsewhere/c.md"]
        .iter()
        .enumerate()
    {
        let region = &map.regions[graph.input.regions[node] as usize];
        assert_eq!(region.name, note_folder(path));
    }
    graph.hover = Some(2);
    assert!(graph.lit(0) && graph.lit(2) && !graph.lit(1));
    // Nothing is placed until the physics has published positions for these notes.
    assert!(graph.positions().is_empty());
    assert_eq!(graph.node_at([0.0, 0.0]), None);
    assert_eq!(graph.importance.score.len(), 3);
    // The size follows importance, not links: the decision note outranks the others.
    assert!(graph.radius(1) >= graph.radius(2));
    assert_eq!(screen_radius(4.0, 0.0001), 1.6);
    assert_eq!(screen_radius(18.0, 100.0), 30.0);
}

fn entry_vault(with_index: Option<(&str, &str)>) -> Vec<MemoryNote> {
    let mut notes = Vec::new();
    if let Some((path, front)) = with_index {
        let links: Vec<String> = (0..200)
            .map(|i| format!("[[{}/n{i}]]", ["knowledge", "decisions", "log"][i % 3]))
            .collect();
        notes.push(note(path, &links.join(" "), front));
    }
    for i in 0..200 {
        let link = if i > 0 {
            format!(
                "[[{}/n{}]]",
                ["knowledge", "decisions", "log"][(i - 1) % 3],
                i - 1
            )
        } else {
            String::new()
        };
        notes.push(note(
            &format!("{}/n{i}.md", ["knowledge", "decisions", "log"][i % 3]),
            &link,
            "",
        ));
    }
    notes
}

#[test]
fn entry_pages_are_left_out_of_edges_and_importance() {
    let plain = entry_vault(None);
    let mut base = GraphState::default();
    base.set_notes(&plain, &[]);
    for (path, front) in [
        ("index.md", ""),
        ("Start.md", ""),
        ("INDEX.md", ""),
        ("knowledge/home.md", "type: index"),
        ("knowledge/home.md", "entry: true"),
    ] {
        let notes = entry_vault(Some((path, front)));
        let mut graph = GraphState::default();
        graph.set_notes(&notes, &[]);
        // Same links (shifted by the one extra node), none touching the entry page.
        let shifted: Vec<(usize, usize)> =
            base.edges.iter().map(|&(a, b)| (a + 1, b + 1)).collect();
        assert_eq!(graph.edges, shifted, "{path} {front}");
        assert_eq!(graph.input.edges, shifted);
        assert!(graph.input.center[0]);
        // Importance of everything else is as without the page, which ranks last.
        assert_eq!(&graph.importance.score[1..], &base.importance.score[..]);
        assert_eq!(graph.importance.rank_of(0), 200);
        for i in 0..200 {
            assert_eq!(graph.importance.rank_of(i + 1), base.importance.rank_of(i));
        }
        assert_eq!(world_radius(graph.importance.score_of(0)), WORLD_RADIUS.0);
        assert_eq!(graph.degree[0], 0);
    }
    // Not entries: a nested index.md links count as usual.
    let notes = entry_vault(Some(("concepts/index.md", "")));
    let mut graph = GraphState::default();
    graph.set_notes(&notes, &[]);
    assert!(!graph.entry[0]);
    assert_eq!(graph.edges.len(), base.edges.len() + 200);
}

#[test]
fn an_entry_page_is_still_a_clickable_node() {
    let notes = entry_vault(Some(("index.md", "")));
    let mut graph = GraphState {
        lens: Lens::OFF,
        ..GraphState::default()
    };
    graph.set_notes(&notes, &[]);
    graph.viewport.set(Viewport {
        origin: [0.0, 0.0],
        size: [800.0, 600.0],
    });
    graph.show();
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    while graph.advance(Instant::now()) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    assert_eq!(graph.positions().len(), 201);
    let screen = graph.camera.to_screen(graph.positions()[0]);
    assert!(graph.node_at(screen).is_some());
    assert_eq!(graph.node_at(screen), Some(0));
    graph.hide();
}

#[test]
fn fit_all_at_rest_brings_the_shown_notes_back_on_screen() {
    let notes = synthetic_notes(40, 2);
    let mut graph = GraphState::default();
    graph.set_notes(&notes, &[]);
    // A new room's default filter: a few notes shown, most hidden.
    graph.set_visible_mask((0..40).map(|node| node < 3).collect());
    graph.viewport.set(Viewport {
        origin: [0.0, 0.0],
        size: [800.0, 600.0],
    });
    graph.show();
    let settle = |graph: &mut GraphState| {
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        while graph.advance(Instant::now()) {
            assert!(Instant::now() < deadline, "never settled");
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    };
    settle(&mut graph);
    graph.camera.pan_by([50_000.0, 0.0]);
    settle(&mut graph);
    graph.camera.fit();
    assert!(
        graph.advance(Instant::now()),
        "\"Fit all\" asked for no frame"
    );
    std::thread::sleep(std::time::Duration::from_millis(15));
    settle(&mut graph);
    for node in 0..3 {
        let at = graph.camera.to_screen(graph.positions()[node]);
        assert!(
            (0.0..=800.0).contains(&at[0]) && (0.0..=600.0).contains(&at[1]),
            "note {node} is off screen at {at:?}"
        );
    }
    // The hidden notes take no part in the framing.
    let shown = &graph.positions()[..3];
    let lens = graph.lens;
    let (center, _) = graph.camera.fit_for(shown, FIT_MARGIN, lens).unwrap();
    let at = graph.camera.to_screen(center);
    assert!((at[0] - 400.0).abs() < 1.0 && (at[1] - 300.0).abs() < 1.0);
}

#[test]
fn the_graph_physics_starts_when_shown_and_publishes_positions() {
    let notes = synthetic_notes(40, 2);
    let mut graph = GraphState {
        lens: Lens::OFF,
        ..GraphState::default()
    };
    graph.set_notes(&notes, &[]);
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
    // With the lens on, a node is found where the lens draws it, for every node.
    graph.lens = Lens { d: 0.6 };
    for index in 0..40 {
        let seen = graph.to_screen(graph.positions()[index]);
        let found = graph.node_at(seen).expect("a node under its own centre");
        let there = graph.to_screen(graph.positions()[found]);
        assert!(
            found == index
                || (there[0] - seen[0]).hypot(there[1] - seen[1]) <= graph.radius(found) + 4.0
        );
        let back = graph.to_world(seen);
        let world = graph.positions()[index];
        assert!((back[0] - world[0]).abs() < 0.05 && (back[1] - world[1]).abs() < 0.05);
    }
    graph.hide();
    assert!(!graph.awake());
}

#[test]
fn a_pan_keeps_the_grabbed_point_under_the_pointer_through_the_lens() {
    let lens = Lens { d: 0.6 };
    let mut camera = Camera::default();
    camera.viewport = [1200.0, 800.0];
    camera.zoom = 1.7;
    camera.center = [30.0, -12.0];
    let vp = camera.viewport;
    let mut last = [980.0, 150.0];
    let grabbed = camera.to_world(lens.inverse(vp, last));
    for at in [[960.0, 190.0], [700.0, 420.0], [300.0, 700.0], [20.0, 30.0]] {
        let delta = {
            let (from, to) = (lens.inverse(vp, last), lens.inverse(vp, at));
            [to[0] - from[0], to[1] - from[1]]
        };
        camera.pan_by(delta);
        let under = lens.forward(vp, camera.to_screen(grabbed));
        assert!((under[0] - at[0]).abs() < 0.01 && (under[1] - at[1]).abs() < 0.01);
        last = at;
    }
}

#[test]
fn the_position_grid_finds_every_node_in_a_rectangle() {
    let mut state = 7_u64;
    let mut next = move || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((state >> 40) as f32 / (1u64 << 24) as f32) * 2000.0 - 1000.0
    };
    // Clustered and spread points, with duplicates.
    let mut points: Vec<Vec2> = (0..GRID_MIN * 2).map(|_| [next(), next() * 0.3]).collect();
    points.extend(std::iter::repeat_n([12.5, -3.0], 50));
    let space = Space::build(&points, &vec![0; points.len()], 1, &[]);
    assert!(space.indexed());
    for (lo, hi) in [
        ([-50.0, -50.0], [80.0, 20.0]),
        ([-2000.0, -2000.0], [2000.0, 2000.0]),
        ([900.0, 250.0], [1500.0, 900.0]),
        ([5000.0, 5000.0], [6000.0, 6000.0]),
    ] {
        let mut found = Vec::new();
        space.near(lo, hi, |index| found.push(index)).unwrap();
        found.sort_unstable();
        let found: HashSet<usize> = found.into_iter().collect();
        for (index, p) in points.iter().enumerate() {
            let inside = p[0] >= lo[0] && p[0] <= hi[0] && p[1] >= lo[1] && p[1] <= hi[1];
            assert!(!inside || found.contains(&index), "missed {index} at {p:?}");
        }
    }
    // Folder stats: one group, its centre is the mean.
    let mean = points.iter().fold([0.0f64; 2], |sum, p| {
        [sum[0] + f64::from(p[0]), sum[1] + f64::from(p[1])]
    });
    let n = points.len() as f64;
    let (center, _, count) = space.groups[0];
    assert_eq!(count, points.len());
    assert!((f64::from(center[0]) - mean[0] / n).abs() < 1e-2);
    // Small graphs are not indexed.
    assert!(!Space::build(&points[..10], &[0; 10], 1, &[]).indexed());

    // Clusters: every node in exactly one, found by a rectangle, links once per pair.
    let edges: Vec<(usize, usize)> = (1..points.len()).map(|i| (i, i / 2)).collect();
    let rank = Importance {
        score: vec![0.0; points.len()],
        rank: (0..points.len() as u32).collect(),
    };
    let clusters = Clusters::build(&points, &rank, &edges, &[], 64.0);
    let total: u32 = clusters.points.iter().map(|cluster| cluster.count).sum();
    assert_eq!(total as usize, points.len());
    let mut all = Vec::new();
    clusters.near([-5000.0, -5000.0], [5000.0, 5000.0], |k| all.push(k));
    assert_eq!(all, (0..clusters.points.len()).collect::<Vec<_>>());
    let mut some = Vec::new();
    clusters.near([0.0, 0.0], [130.0, 60.0], |k| some.push(k));
    for (k, cluster) in clusters.points.iter().enumerate() {
        let inside = cluster.at[0] >= 0.0
            && cluster.at[0] < 128.0
            && cluster.at[1] >= 0.0
            && cluster.at[1] < 64.0;
        assert!(
            !inside || some.contains(&k),
            "cluster {k} at {:?}",
            cluster.at
        );
    }
    for k in 0..clusters.points.len() {
        for &(other, _) in clusters.links(k) {
            assert_ne!(other as usize, k);
            let back = clusters.links(other as usize);
            assert_eq!(back.iter().filter(|(o, _)| *o as usize == k).count(), 1);
        }
    }
}

#[test]
fn the_card_with_the_tab_hidden_takes_zero_physics_steps_and_draws_its_own_layout() {
    let (mut tab, _) = tab_with(200);
    // The sidebar card is on screen, the Memory tab's graph is not.
    tab.preview = VaultPreview::Graph;
    tab.view = MemoryView::Notes;
    let mut asked = 0;
    for _ in 0..60 {
        if let Some(job) = tab.sync_preview(true) {
            asked += 1;
            assert!(tab.graph.apply_preview(job.run(CARD)));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(asked, 1, "the card layout is computed once");
    assert!(!tab.graph.has_runner(), "no physics thread for a card");
    assert_eq!(tab.graph.steps(), 0);
    let layout = tab.graph.preview().expect("a picture to draw");
    assert_eq!(layout.dots.nodes.len(), 200);
    let (lo, hi) = layout.dots.bounds;
    assert!(lo[0] < hi[0] && lo[1] < hi[1]);
    assert!(
        layout
            .dots
            .nodes
            .iter()
            .all(|(p, _)| p[0].is_finite() && p[1].is_finite())
    );
    // Off screen or in the other mode the card does not even look.
    assert!(tab.sync_preview(false).is_none());
}

#[test]
fn a_stale_card_layout_is_dropped_when_the_graph_changed() {
    let (mut tab, room) = tab_with(30);
    let job = tab.sync_preview(true).expect("asked");
    assert!(tab.set_snapshot(room, Ok(snapshot(synthetic_notes(31, 3)))));
    tab.settle_graph();
    assert!(
        !tab.graph.apply_preview(job.run(CARD)),
        "built for the old graph"
    );
    assert!(
        tab.sync_preview(true).is_some(),
        "asked again for the new one"
    );
}

#[test]
fn hiding_the_graph_stops_the_physics_and_a_repeated_show_does_not_wake_it() {
    let mut graph = GraphState {
        lens: Lens::OFF,
        ..GraphState::default()
    };
    graph.set_notes(&synthetic_notes(400, 4), &[]);
    graph.viewport.set(Viewport {
        origin: [0.0, 0.0],
        size: [800.0, 600.0],
    });
    graph.show();
    std::thread::sleep(Duration::from_millis(60));
    graph.hide();
    std::thread::sleep(Duration::from_millis(40));
    let paused_at = graph.steps();
    assert!(paused_at > 0, "it was stepping while shown");
    for _ in 0..20 {
        // Repainting a hidden graph (the card, another tab) does not step it.
        graph.hide();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(graph.steps(), paused_at);

    // Shown again it settles; then showing it on every repaint changes nothing.
    graph.show();
    let deadline = Instant::now() + Duration::from_secs(60);
    while graph.advance(Instant::now()) {
        assert!(Instant::now() < deadline, "never settled");
        std::thread::sleep(Duration::from_millis(10));
    }
    let settled_at = graph.steps();
    for _ in 0..50 {
        graph.show();
        assert!(!graph.advance(Instant::now()), "a repaint asked for frames");
        std::thread::sleep(Duration::from_millis(4));
    }
    assert_eq!(graph.steps(), settled_at, "stepped after settling");
    // An event wakes it: a new note is a new graph.
    graph.set_notes(&synthetic_notes(401, 4), &[]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while graph.steps() == settled_at {
        assert!(Instant::now() < deadline, "the new graph never stepped");
        std::thread::sleep(Duration::from_millis(5));
    }
    graph.hide();
}

#[test]
fn the_position_index_interval_follows_the_knob_rate() {
    let now = Instant::now();
    let ago = Some(now - Duration::from_millis(80));
    let slow = Duration::from_millis(200);
    let fast = Duration::from_millis(50);
    assert!(!space_due(GRID_MIN, GRID_MIN, true, ago, now, slow));
    assert!(space_due(GRID_MIN, GRID_MIN, true, ago, now, fast));
}

#[test]
fn the_position_index_of_a_big_moving_graph_is_rebuilt_ten_times_a_second_at_most() {
    let now = Instant::now();
    let ago = |ms: u64| Some(now - Duration::from_millis(ms));
    // Small graphs always follow the nodes.
    assert!(space_due(300, 300, true, ago(1), now, SPACE_INTERVAL));
    // Big and moving: not before the interval has passed.
    assert!(!space_due(
        GRID_MIN,
        GRID_MIN,
        true,
        ago(30),
        now,
        SPACE_INTERVAL
    ));
    assert!(space_due(
        GRID_MIN,
        GRID_MIN,
        true,
        ago(100),
        now,
        SPACE_INTERVAL
    ));
    // At rest, a new index at once; so when the node count changed or none was built.
    assert!(space_due(
        GRID_MIN,
        GRID_MIN,
        false,
        ago(1),
        now,
        SPACE_INTERVAL
    ));
    assert!(space_due(
        GRID_MIN + 1,
        GRID_MIN,
        true,
        ago(1),
        now,
        SPACE_INTERVAL
    ));
    assert!(space_due(
        GRID_MIN,
        GRID_MIN,
        true,
        None,
        now,
        SPACE_INTERVAL
    ));
}

#[test]
fn graph_state_swaps_shape_buffers_and_keeps_adjacency_and_filtering_on_switch() {
    let notes = vec![
        note("decisions/a.md", "[[modules/b]]", ""),
        note("modules/b.md", "[[decisions/a]] [[sessions/s1]]", ""),
        note("sessions/s1.md", "[[decisions/a]]", ""),
    ];
    let mut graph = GraphState::default();
    assert_eq!(graph.shape(), GraphShape::Brain);
    assert!(graph.shape_buffer().is_none());

    graph.set_notes(&notes, &[]);
    assert_eq!(graph.shape(), GraphShape::Brain);
    let brain_buf = Arc::clone(graph.shape_buffer().expect("shape buffer applied"));
    assert_eq!(brain_buf.shape, GraphShape::Brain);
    assert_eq!(brain_buf.notes.len(), 3);
    assert!(graph.shape_switch_job(GraphShape::Brain).is_none());

    // Toggling visibility updates visible_mask and scene_stamp without rebuilding shape_buffer.
    let stamp_before_filter = graph.scene_stamp();
    graph.set_visible_mask(vec![true, true, false]);
    assert_ne!(graph.scene_stamp(), stamp_before_filter);
    assert!(Arc::ptr_eq(
        &brain_buf,
        graph.shape_buffer().expect("buffer kept across filter")
    ));

    let edges_before = graph.edges.clone();
    let neighbours_before = graph.neighbours.clone();
    let mask_before = graph.visible_mask.clone();
    let stamp_before_switch = graph.scene_stamp();

    // Re-projecting onto Galaxy off-thread swaps the buffer in O(1) and retires the old Arc.
    let job = graph
        .shape_switch_job(GraphShape::Galaxy)
        .expect("switch job created");
    let built = job.run();
    let retired = graph
        .apply_shape_switch(built)
        .expect("old buffer returned for off-thread drop");
    assert!(Arc::ptr_eq(&retired, &brain_buf));
    assert_eq!(graph.shape(), GraphShape::Galaxy);
    assert_ne!(graph.scene_stamp(), stamp_before_switch);
    assert_eq!(graph.edges, edges_before);
    assert_eq!(graph.neighbours, neighbours_before);
    assert_eq!(graph.visible_mask, mask_before);
    assert!(graph.shape_switch_job(GraphShape::Galaxy).is_none());

    // A stale switch job from an older graph build is ignored after a new vault apply.
    let stale_job = graph
        .shape_switch_job(GraphShape::World)
        .expect("world switch job");
    graph.set_notes(&notes[..2], &[]);
    let applied_after_rebuild = Arc::clone(graph.shape_buffer().expect("rebuilt buffer"));
    assert!(graph.apply_shape_switch(stale_job.run()).is_none());
    assert!(Arc::ptr_eq(
        &applied_after_rebuild,
        graph.shape_buffer().expect("stale switch ignored")
    ));
}

#[test]
fn graph_state_keeps_camera_state_per_shape_and_preserves_viewport() {
    let mut graph = GraphState::default();
    graph.camera.viewport = [1000.0, 600.0];
    graph.camera.center = [120.0, -45.0];
    graph.camera.zoom = 2.5;
    graph.camera.follow = false;

    assert!(graph.set_shape(GraphShape::World));
    assert_eq!(graph.shape(), GraphShape::World);
    assert_eq!(graph.camera.center, [0.0, 0.0]);
    assert_eq!(graph.camera.zoom, 1.0);
    assert_eq!(graph.camera.viewport, [1000.0, 600.0]);

    graph.camera.center = [-30.0, 80.0];
    graph.camera.zoom = 1.75;
    graph.camera.viewport = [1280.0, 720.0];

    assert!(graph.set_shape(GraphShape::Galaxy));
    assert_eq!(graph.camera.center, [0.0, 0.0]);
    assert_eq!(graph.camera.zoom, 1.0);
    assert_eq!(graph.camera.viewport, [1280.0, 720.0]);

    assert!(graph.set_shape(GraphShape::Brain));
    assert_eq!(graph.camera.center, [120.0, -45.0]);
    assert_eq!(graph.camera.zoom, 2.5);
    assert_eq!(graph.camera.viewport, [1280.0, 720.0]);

    assert!(graph.set_shape(GraphShape::World));
    assert_eq!(graph.camera.center, [-30.0, 80.0]);
    assert_eq!(graph.camera.zoom, 1.75);
    assert_eq!(
        graph.camera_for_shape(GraphShape::Brain).center,
        [120.0, -45.0]
    );
    assert!(!graph.set_shape(GraphShape::World));
}

fn shape_frame(
    graph: &mut GraphState,
    pose: &mut GraphCamera,
    at: Instant,
) -> Option<ShapeEffects> {
    graph.begin_shape_frame(pose, Some(ShapeStyle::Kinetic), at);
    graph.end_shape_frame(*pose)
}

fn shape_graph(count: usize) -> GraphState {
    let notes: Vec<MemoryNote> = (0..count)
        .map(|i| note(&format!("modules/n{i}.md"), "", ""))
        .collect();
    let mut graph = GraphState::default();
    graph.camera.viewport = [1000.0, 600.0];
    graph.set_notes(&notes, &[]);
    graph
}

#[test]
fn motion_off_settles_at_once() {
    let mut graph = shape_graph(30);
    let mut pose = GraphCamera::overview(GraphShape::Brain);
    let now = Instant::now();
    shape_frame(&mut graph, &mut pose, now).expect("entry journey");

    // Turned off in the middle of the entry: no morph, no effects, no further frames.
    graph.motion_speed = Some(0.0);
    assert!(shape_frame(&mut graph, &mut pose, now).is_none());
    assert!(!graph.advance_shape(now));

    // A flight asked for with motion off is there in the same frame.
    graph.camera.glide_to([300.0, -120.0], 0.4);
    assert!(!graph.advance_shape(now));
    assert_eq!(graph.camera.center, [300.0, -120.0]);
    assert_eq!(graph.camera.zoom, 0.4);
}

#[test]
fn a_note_that_missed_a_frame_leaves_no_trail_back_to_its_old_place() {
    let mut graph = shape_graph(30);
    let mut pose = GraphCamera::overview(GraphShape::Brain);
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);

    let first = shape_frame(&mut graph, &mut pose, at(0)).expect("entry journey");
    assert!(first.trails.is_empty());
    let moving = shape_frame(&mut graph, &mut pose, at(200)).expect("entry journey");
    assert!(!moving.trails.is_empty());

    graph.set_visible_mask(vec![false; 30]);
    let hidden = shape_frame(&mut graph, &mut pose, at(400)).expect("entry journey");
    assert!(hidden.trails.is_empty());

    graph.set_visible_mask(vec![true; 30]);
    let shown = shape_frame(&mut graph, &mut pose, at(600)).expect("entry journey");
    assert!(shown.trails.is_empty());
    let next = shape_frame(&mut graph, &mut pose, at(800)).expect("entry journey");
    assert!(!next.trails.is_empty());
}

#[test]
fn repeated_shape_changes_settle_without_effects_or_transition_geometry() {
    let mut graph = shape_graph(30);
    let mut pose = GraphCamera::overview(GraphShape::Brain);
    let mut now = Instant::now();
    shape_frame(&mut graph, &mut pose, now);

    // Each pair interrupts the first morph with the second, then lets it settle.
    for targets in [
        [GraphShape::Galaxy, GraphShape::Brain],
        [GraphShape::World, GraphShape::Galaxy],
        [GraphShape::World, GraphShape::Brain],
    ] {
        for target in targets {
            let job = graph.shape_switch_job(target).expect("switch job");
            graph.apply_shape_switch(job.run());
            pose = GraphCamera::overview(target);
            now += Duration::from_millis(16);
            let first = shape_frame(&mut graph, &mut pose, now).expect("switch journey");
            assert!(first.trails.is_empty());
            now += Duration::from_millis(200);
            shape_frame(&mut graph, &mut pose, now).expect("switch journey");
        }
        for _ in 0..2 {
            now += Duration::from_secs(3);
            assert!(shape_frame(&mut graph, &mut pose, now).is_none());
            // Outside and inside a draw pass the settled shape is the only geometry.
            let settled = Arc::clone(graph.shape_buffer().expect("settled buffer"));
            graph.begin_shape_frame(&mut pose, Some(ShapeStyle::Kinetic), now);
            assert!(Arc::ptr_eq(
                &settled,
                graph.shape_buffer().expect("drawn buffer")
            ));
            graph.end_shape_frame(pose);
        }
    }
}

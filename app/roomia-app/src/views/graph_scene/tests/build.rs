use super::*;

fn knob_budget(preset: crate::state::hardware::Preset) -> Budget {
    let knobs = crate::state::hardware::presets()
        .into_iter()
        .find(|entry| entry.0 == preset)
        .map(|entry| entry.1)
        .unwrap();
    Budget::from_knobs(&knobs)
}

#[test]
fn a_light_scene_has_no_shadows_and_at_most_label_limit_labels() {
    use crate::state::hardware::Preset;
    let notes = synthetic_notes(300, 4);
    let theme = crate::theme::Theme::default();
    let mut graph = settled(&notes);
    // Zoomed in until the labels are all shown, so only the limit holds them back.
    graph.camera.zoom_at([600.0, 400.0], 3.0);
    settle_camera(&mut graph);
    let knobs = knob_budget(Preset::Light);
    assert!(!knobs.shadows);
    let density = budget(Density::Light);
    let density_labels = density.label_limit;
    for (source, light, label_limit) in [("density", density, density_labels), ("knobs", knobs, 60)]
    {
        let scene = build_scene(&graph, None, &theme, &light);
        assert!(!scene.nodes.is_empty(), "{source}");
        assert!(
            scene.nodes.iter().all(|node| node.shadow.is_none()),
            "{source}"
        );
        assert!(scene.labels.len() <= label_limit, "{source}");
        // The same view at High has more detail to draw.
        let high = build_scene(&graph, None, &theme, &budget(Density::High));
        assert!(high.labels.len() >= scene.labels.len(), "{source}");
    }
    // High knobs give the High density's budget.
    assert_eq!(knob_budget(Preset::High), budget(Density::High));
}

#[test]
fn the_shadows_flag_turns_every_shadow_off() {
    let notes = synthetic_notes(40, 3);
    let theme = crate::theme::Theme::default();
    let graph = settled(&notes);
    let high = budget(Density::High);
    let lit = build_scene(&graph, None, &theme, &high);
    assert!(lit.nodes.iter().any(|node| node.shadow.is_some()));
    let flat = Budget {
        shadows: false,
        ..high
    };
    let scene = build_scene(&graph, None, &theme, &flat);
    assert!(scene.nodes.iter().all(|node| node.shadow.is_none()));
}

#[test]
fn overlapping_labels_keep_the_first_and_distant_labels_fit() {
    let label = |text: &'static str, at| LabelDraw {
        text: text.into(),
        at,
        color: crate::theme::Theme::default().colors.text,
        size: 12.0,
        bold: false,
        backing: None,
    };
    let candidates = [
        label("first", [100.0, 100.0]),
        label("second", [100.0, 100.0]),
        label("third", [100.0, 100.0]),
        label("distant", [300.0, 100.0]),
    ];
    let mut placed = Vec::new();
    let kept = candidates
        .iter()
        .filter(|label| place_label(&mut placed, label))
        .map(|label| label.text.as_ref())
        .collect::<Vec<&str>>();
    assert_eq!(kept, ["first", "distant"]);
}

#[test]
fn hovered_label_wins_a_collision_with_the_selection() {
    let notes = [
        note("files/first.md", ""),
        note("files/second.md", ""),
        note("files/third.md", ""),
    ];
    let mut graph = placed(&notes);
    let theme = crate::theme::Theme::default();
    let high = budget(Density::High);
    graph.camera.zoom = 0.00001;
    let selected = build_scene(&graph, Some(0), &theme, &high);
    assert_eq!(selected.labels.len(), 1);
    assert_eq!(selected.labels[0].text, graph.info[0].stem);
    graph.hover = Some(2);
    let hovered = build_scene(&graph, Some(0), &theme, &high);
    assert_eq!(hovered.labels.len(), 1);
    assert_eq!(hovered.labels[0].text, graph.info[2].title);
}

#[test]
fn a_scene_draws_every_note_in_view_and_labels_the_hovered_one() {
    let notes = synthetic_notes(60, 3);
    let theme = crate::theme::Theme::default();
    let mut graph = settled(&notes);
    assert_eq!(graph.positions().len(), 60);
    let scene = build_scene(&graph, None, &theme, &budget(Density::High));
    // Fit all keeps every note on screen.
    assert_eq!(scene.nodes.len(), 60);
    let links: usize = scene.edges.iter().map(|batch| batch.edges.len()).sum();
    assert_eq!(links, graph.edges.len());
    for batch in &scene.edges {
        assert!(edge_path(batch, Point::default()).is_some());
    }

    let hovered = (0..notes.len())
        .min_by_key(|&index| graph.importance.rank_of(index))
        .unwrap();
    graph.hover = Some(hovered);
    let lit = build_scene(&graph, None, &theme, &budget(Density::High));
    let title = note_title(&notes[hovered]);
    assert!(lit.labels.iter().any(|label| label.text.as_ref() == title));
    // The hovered note is drawn last, on top.
    let top = lit.nodes.last().unwrap().at;
    let at = graph.camera.to_screen(graph.positions()[hovered]);
    assert!((top[0] - at[0]).abs() < 0.01 && (top[1] - at[1]).abs() < 0.01);
}

#[test]
fn a_link_too_short_to_show_its_bow_is_drawn_straight_and_keeps_its_taper() {
    assert_eq!(link_bow(16.0), 0.0);
    assert_eq!(link_bow(17.0), LINK_BOW);

    let notes = synthetic_notes(60, 3);
    let theme = crate::theme::Theme::default();
    let mut graph = placed(&notes);
    // Zoomed out, but not so far that no link is curved.
    graph.camera.zoom = 0.25;
    let scene = build_scene(&graph, None, &theme, &budget(Density::High));
    let edges: Vec<_> = scene.edges.iter().flat_map(|batch| &batch.edges).collect();
    assert!(!edges.is_empty());
    for edge in edges {
        let length = (edge.to[0] - edge.from[0]).hypot(edge.to[1] - edge.from[1]);
        assert_eq!(edge.bow, link_bow(length), "{edge:?}");
        assert!(edge.start_width > edge.end_width, "{edge:?}");
    }
}

#[test]
fn a_rebuild_tag_draws_a_thin_ring_and_writer_alone_does_not() {
    let notes = vec![
        note("knowledge/tagged.md", "tags: [rebuild]"),
        note("decisions/plain.md", ""),
        note("knowledge/writer.md", "writer: rebuild"),
    ];
    let theme = crate::theme::Theme::default();
    let c = &theme.colors;
    let base = theme.backdrop(c.base);
    let graph = placed(&notes);
    let index_of = |stem: &str| {
        graph
            .info
            .iter()
            .position(|info| info.stem.as_ref() == stem)
            .unwrap()
    };
    let tagged = index_of("tagged");
    assert!(graph.info[tagged].rebuild);
    assert!(!graph.info[index_of("plain")].rebuild);
    assert!(!graph.info[index_of("writer")].rebuild);
    let scene = build_scene(&graph, None, &theme, &budget(Density::High));
    let node = drawn(&scene, &graph, tagged);
    assert_eq!(node.ring, c.muted);
    assert_ne!(node.ring, base);
    assert!(node.ring_width >= 1.0);
    for stem in ["plain", "writer"] {
        assert_eq!(drawn(&scene, &graph, index_of(stem)).ring, base);
    }
}

#[test]
fn labels_fade_in_by_links_and_show_in_full_once_zoomed_in() {
    let notes = synthetic_notes(60, 3);
    let theme = crate::theme::Theme::default();
    let mut graph = placed(&notes);
    let center = [600.0, 400.0];
    let zoom_to = |graph: &mut GraphState, zoom: f32| {
        graph.camera.zoom_at(center, zoom / graph.camera.zoom);
        settle_camera(graph);
    };
    // Far out: no names.
    zoom_to(&mut graph, 0.5);
    assert!(
        build_scene(&graph, None, &theme, &budget(Density::High))
            .labels
            .is_empty()
    );
    // Halfway through the fade: some names, the best linked first.
    zoom_to(&mut graph, LABEL_ZOOM - 0.1 - LABEL_FADE * 0.5);
    let scene = build_scene(&graph, None, &theme, &budget(Density::High));
    let visible = scene.nodes.len();
    assert!(!scene.labels.is_empty() && scene.labels.len() < visible);
    let rank_of = |text: &str| {
        let index = graph
            .info
            .iter()
            .position(|info| info.stem.as_ref() == text)
            .unwrap();
        graph.importance.rank_of(index)
    };
    let mut by_rank: Vec<_> = scene
        .labels
        .iter()
        .zip(label_alpha(&scene, &theme))
        .map(|(label, alpha)| (rank_of(&label.text), alpha))
        .collect();
    by_rank.sort_unstable_by_key(|&(rank, _)| rank);
    assert!(by_rank.windows(2).all(|pair| pair[0].1 >= pair[1].1));
    // Zoomed in: the names that fit are at full opacity.
    zoom_to(&mut graph, LABEL_ZOOM);
    let scene = build_scene(&graph, None, &theme, &budget(Density::High));
    assert!(!scene.labels.is_empty() && scene.labels.len() <= scene.nodes.len());
    assert!(
        label_alpha(&scene, &theme)
            .iter()
            .all(|a| (a - 1.0).abs() < 1e-4)
    );
    // Sizes snap, so a zoom reuses shaped lines.
    for label in &scene.labels {
        assert_eq!(label.size % LABEL_SIZE_STEP, 0.0);
    }
}

#[test]
fn a_crowded_view_draws_points_within_budgets_and_keeps_the_hover_on_top() {
    let notes = synthetic_notes(budget(Density::High).point_limit * 2, 5);
    let theme = crate::theme::Theme::default();
    let mut graph = placed(&notes);
    let scene = build_scene(&graph, None, &theme, &budget(Density::High));
    let edges: usize = scene.edges.iter().map(|batch| batch.edges.len()).sum();
    assert!(
        scene.nodes.len() < notes.len(),
        "not binned: {}",
        scene.nodes.len()
    );
    assert!(scene.nodes.len() as f32 <= budget(Density::High).point_cells * 1.2);
    assert!(
        scene
            .nodes
            .iter()
            .all(|node| node.shadow.is_none() && node.ring_width == 0.0)
    );
    assert!(edges <= budget(Density::High).point_edges);
    assert!(scene.labels.len() <= budget(Density::High).label_limit);

    let hub = (0..notes.len())
        .min_by_key(|&index| graph.importance.rank_of(index))
        .unwrap();
    graph.hover = Some(hub);
    let scene = build_scene(&graph, Some(hub), &theme, &budget(Density::High));
    let top = scene.nodes.last().unwrap();
    let at = graph.camera.to_screen(graph.positions()[hub]);
    assert!((top.at[0] - at[0]).abs() < 0.01 && (top.at[1] - at[1]).abs() < 0.01);
    assert!(top.ring_width > 0.0, "the hovered node keeps its full look");
    assert!(
        scene
            .labels
            .iter()
            .any(|label| label.text == graph.info[hub].title)
    );

    // Zoomed in on a corner: only what is on screen, drawn in full, labels capped.
    graph.hover = None;
    graph.camera.zoom_at([600.0, 400.0], 6.0);
    settle_camera(&mut graph);
    let scene = build_scene(&graph, None, &theme, &budget(Density::High));
    assert!(scene.nodes.len() < budget(Density::High).point_limit);
    assert!(scene.labels.len() <= budget(Density::High).label_limit);
    let brute = (0..notes.len())
        .filter(|&index| {
            let p = graph.camera.to_screen(graph.positions()[index]);
            let r = graph.radius(index) + 2.0;
            p[0] >= -r && p[1] >= -r && p[0] <= 1200.0 + r && p[1] <= 800.0 + r
        })
        .count();
    assert_eq!(
        scene.nodes.len(),
        brute,
        "the grid finds exactly the visible nodes"
    );
}

#[test]
fn hidden_nodes_and_edges_are_skipped_and_hover_shows_hidden_neighbor_count() {
    let mk = |path: &str, body: &str| MemoryNote {
        path: path.into(),
        note: Note::parse(&format!("---\nsummary: {path}\n---\n{body}")),
        state: Staleness::Fresh,
    };
    let notes = vec![
        mk("files/a.md", "Links [[files/b]]"),
        mk("files/b.md", "Target"),
        mk("sessions/2026-12-08-s1.md", "Links [[files/a]]"),
        mk("sessions/2026-12-08-s2.md", "Links [[files/a]]"),
    ];
    let mut graph = settled(&notes);
    let theme = crate::theme::Theme::default();
    let b = budget(Density::High);

    // Hide the two session notes (indices 2 and 3).
    graph.set_visible_mask(vec![true, true, false, false]);
    let scene = build_scene(&graph, None, &theme, &b);
    assert_eq!(scene.nodes.len(), 2, "only visible nodes are drawn");
    let edge_count: usize = scene.edges.iter().map(|batch| batch.edges.len()).sum();
    assert_eq!(edge_count, 1, "edges to hidden nodes are not drawn");

    // Hover node 0 (files/a.md), which has 2 hidden session neighbors.
    graph.hover = Some(0);
    let hovered_scene = build_scene(&graph, None, &theme, &b);
    let hovered_label = hovered_scene
        .labels
        .iter()
        .find(|label| label.bold)
        .expect("hovered node has a bold label");
    assert!(
        hovered_label.text.ends_with(" (+2 hidden)"),
        "expected (+2 hidden) suffix, got: {}",
        hovered_label.text
    );

    // Hover node 1 (files/b.md), which has 0 hidden neighbors: no suffix.
    graph.hover = Some(1);
    let clean_scene = build_scene(&graph, None, &theme, &b);
    let clean_label = clean_scene
        .labels
        .iter()
        .find(|label| label.bold)
        .expect("hovered node has a bold label");
    assert!(
        !clean_label.text.contains("hidden"),
        "unexpected hidden suffix: {}",
        clean_label.text
    );
}

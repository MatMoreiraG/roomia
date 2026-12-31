use super::*;

/// Asks `cache` for the scene of `graph` as the view does and checks the answer is what a
/// fresh build gives, whether it was kept or not. Returns whether it was kept.
fn cached(
    cache: &mut SceneCache,
    graph: &GraphState,
    selected: Option<usize>,
    theme: &Arc<crate::theme::Theme>,
    budget: &Budget,
) -> (Rc<Scene>, bool) {
    let (scene, kept) = cache.scene(graph, selected, theme, budget);
    let fresh = build_scene(graph, selected, theme, budget);
    assert_eq!(format!("{scene:?}"), format!("{fresh:?}"));
    (scene, kept)
}

#[test]
fn a_scene_is_kept_until_something_it_is_made_from_changes() {
    let notes = synthetic_notes(120, 5);
    let theme = Arc::new(crate::theme::Theme::default());
    let high = budget(Density::High);
    let mut graph = settled(&notes);
    let mut cache = SceneCache::default();

    let (first, kept) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(!kept);
    assert!(!first.nodes.is_empty());
    // A repaint with nothing changed: the same scene.
    let (again, kept) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(kept && Rc::ptr_eq(&first, &again));
    // An unchanged theme clone of the same `Arc` is the same theme.
    let (_, kept) = cached(&mut cache, &graph, None, &theme.clone(), &high);
    assert!(kept);

    // Each of these changes the scene and builds a new one.
    graph.hover = Some(3);
    let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(!kept, "a hover");
    let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(kept);
    graph.hover = None;
    let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(!kept, "the hover leaving");
    let (_, kept) = cached(&mut cache, &graph, Some(2), &theme, &high);
    assert!(!kept, "the selection");
    let (_, kept) = cached(&mut cache, &graph, Some(2), &theme, &high);
    assert!(kept);
    let other = Arc::new(crate::theme::Theme::default());
    let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &high);
    assert!(!kept, "a new theme");
    let light = budget(Density::Light);
    let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
    assert!(!kept, "a new budget");
    graph.camera.zoom_at([600.0, 400.0], 1.5);
    settle_camera(&mut graph);
    let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
    assert!(!kept, "a zoom");
    graph.camera.pan_by([40.0, 0.0]);
    settle_camera(&mut graph);
    let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
    assert!(!kept, "a pan");
    graph.lens = Lens { d: 0.3 };
    let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
    assert!(!kept, "the lens");
    graph.drag = Drag::Node {
        node: 1,
        grab: [0.0, 0.0],
        last: [300.0, 300.0],
        moved: 0.0,
    };
    let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
    assert!(!kept, "a held node");
    graph.drag = Drag::None;
    let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
    assert!(!kept, "the node let go");
    let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
    assert!(kept);
    // A new layout (the vault changed) is a new scene even where the numbers agree.
    graph.set_notes(&notes, &[]);
    let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
    assert!(!kept, "a new layout");
}

/// A graph, a cache that has seen it once (one base made), and the usual theme and budget.
fn warm_cache() -> (GraphState, SceneCache, Arc<crate::theme::Theme>, Budget) {
    let notes = synthetic_notes(120, 5);
    let theme = Arc::new(crate::theme::Theme::default());
    let high = budget(Density::High);
    let graph = settled(&notes);
    let mut cache = SceneCache::default();
    cached(&mut cache, &graph, None, &theme, &high);
    assert_eq!(cache.base_builds, 1);
    (graph, cache, theme, high)
}

#[test]
fn a_camera_change_reuses_the_base_and_builds_a_scene_equal_to_a_direct_one() {
    let (mut graph, mut cache, theme, high) = warm_cache();
    type Change = (&'static str, fn(&mut GraphState));
    let changes: [Change; 7] = [
        ("a zoom", |graph| {
            graph.camera.zoom_at([600.0, 400.0], 1.5);
            settle_camera(graph);
        }),
        ("a pan", |graph| {
            graph.camera.pan_by([40.0, -25.0]);
            settle_camera(graph);
        }),
        ("the lens", |graph| graph.lens = Lens { d: 0.3 }),
        ("a hover", |graph| graph.hover = Some(3)),
        ("another hover", |graph| graph.hover = Some(7)),
        ("the hover leaving", |graph| graph.hover = None),
        ("a held node", |graph| {
            graph.drag = Drag::Node {
                node: 1,
                grab: [0.0, 0.0],
                last: [300.0, 300.0],
                moved: 0.0,
            };
        }),
    ];
    let mut last = None;
    for (what, change) in changes {
        change(&mut graph);
        let (scene, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(!kept && cache.base_builds == 1, "{what}");
        assert!(last.is_none_or(|last| !Rc::ptr_eq(&last, &scene)), "{what}");
        last = Some(scene);
    }
    // Back to a view seen before the base changed nothing: the scene is kept again.
    let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(kept && cache.base_builds == 1);
}

#[test]
fn only_a_theme_or_layout_change_rebuilds_the_base() {
    let (mut graph, mut cache, theme, high) = warm_cache();
    let mut mask = vec![true; graph.len()];
    mask[0] = false;
    graph.set_visible_mask(mask);
    let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(!kept && cache.base_builds == 1, "a filter");
    let other = Arc::new(crate::theme::Theme::default());
    let (_, kept) = cached(&mut cache, &graph, None, &other, &high);
    assert!(!kept && cache.base_builds == 2, "a theme");
    let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &high);
    assert!(!kept && cache.base_builds == 2, "the selection");
    let light = budget(Density::Light);
    let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
    assert!(!kept && cache.base_builds == 2, "the budget");
    graph.set_notes(&synthetic_notes(120, 5), &[]);
    let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
    assert!(!kept && cache.base_builds == 3, "a new layout");
    let (_, kept) = cached(&mut cache, &graph, Some(2), &other, &light);
    assert!(kept && cache.base_builds == 3, "nothing changed");
}

/// A graph at the Map level with its lands, and a cache that has seen it once.
fn map_cache() -> (GraphState, SceneCache, Arc<crate::theme::Theme>, Snapshot) {
    let notes = realistic_vault(400, 3);
    let snapshot = Snapshot::new(
        std::path::PathBuf::from("/tmp/vault"),
        notes.clone(),
        false,
        Vec::new(),
        0,
    );
    let mut graph = settled(&notes);
    let (_, _, level) = apply_ui_cost(&graph, &snapshot);
    graph.map_level = Some(Rc::new(level));
    graph
        .camera
        .zoom_at([600.0, 400.0], (MAP_ZOOM * 0.5) / graph.camera.zoom);
    settle_camera(&mut graph);
    assert_eq!(graph.level(), Level::Map);
    let theme = Arc::new(crate::theme::Theme::default());
    let mut cache = SceneCache::default();
    cached(&mut cache, &graph, None, &theme, &budget(Density::High));
    (graph, cache, theme, snapshot)
}

#[test]
fn the_map_level_reuses_its_base_for_a_region_hover_and_rebuilds_for_a_new_level() {
    let (mut graph, mut cache, theme, snapshot) = map_cache();
    let high = budget(Density::High);
    assert_eq!(cache.base_builds, 1);
    // Nothing changed: the scene is kept, lands and all.
    let (scene, kept) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(kept && !scene.lands.is_empty());
    for hover in [Some(0), Some(1), None] {
        graph.hover_region = hover;
        let (scene, kept) = cached(&mut cache, &graph, None, &theme, &high);
        assert!(!kept && !scene.lands.is_empty() && cache.base_builds == 1);
    }
    graph.camera.pan_by([30.0, 10.0]);
    settle_camera(&mut graph);
    let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(!kept && cache.base_builds == 1, "a pan");
    // A rebuilt Map level (a filter or a new layout) is a new scene.
    graph.map_level = graph.map_level.as_ref().map(|level| level.clone());
    let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(kept, "the same Map level");
    let (_, _, level) = apply_ui_cost(&graph, &snapshot);
    graph.map_level = Some(Rc::new(level));
    let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(!kept && cache.base_builds == 2, "a new Map level");
}

#[test]
fn a_hovered_land_keeps_its_paths_and_a_moved_one_makes_them_again() {
    let (mut graph, mut cache, theme, _) = map_cache();
    let high = budget(Density::High);
    let origin = point(px(10.0), px(20.0));
    let (calm, _) = cache.scene(&graph, None, &theme, &high);
    calm.paths_at(origin);
    graph.hover_region = Some(0);
    let (lit, _) = cache.scene(&graph, None, &theme, &high);
    assert!(calm.lands[0].same_shape(&lit.lands[0]));
    assert_eq!(calm.cables.len(), lit.cables.len());
    for (before, after) in calm.cables.iter().zip(&lit.cables) {
        assert!(before.same_trunk(after));
        assert_eq!(before.fan, after.fan);
    }
    let lent = lit.paths_at(origin);
    assert!(lit.prior.0.borrow().is_none(), "the prior scene is let go");
    let fresh = ScenePaths::build(&lit, origin, None);
    assert_eq!(format!("{lent:?}"), format!("{fresh:?}"));
    // A pan moves the rings: no land keeps its paths.
    graph.camera.pan_by([30.0, 10.0]);
    settle_camera(&mut graph);
    let (moved, _) = cache.scene(&graph, None, &theme, &high);
    assert!(!lit.lands[0].same_shape(&moved.lands[0]));
    let again = moved.paths_at(origin);
    let fresh = ScenePaths::build(&moved, origin, None);
    assert_eq!(format!("{again:?}"), format!("{fresh:?}"));
}

#[test]
fn land_rings_are_projected_again_only_when_the_view_moves() {
    let (mut graph, mut cache, theme, _) = map_cache();
    let high = budget(Density::High);
    let (calm, _) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(!calm.lands.is_empty());
    let shared = |a: &Scene, b: &Scene| {
        a.lands.len() == b.lands.len()
            && (a.lands.iter().zip(&b.lands))
                .all(|(a, b)| Rc::ptr_eq(&a.contours, &b.contours))
    };
    graph.hover_region = Some(0);
    let (lit, kept) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(!kept && shared(&calm, &lit), "a region hover");
    let mut mask = vec![true; graph.len()];
    mask[0] = false;
    graph.set_visible_mask(mask);
    let (filtered, kept) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(!kept && shared(&lit, &filtered), "the nodes changed");
    graph.camera.pan_by([30.0, 10.0]);
    settle_camera(&mut graph);
    let (panned, _) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(!shared(&filtered, &panned), "a pan");
    graph.lens = Lens { d: 0.3 };
    let (lensed, _) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(!shared(&panned, &lensed), "the lens");
}

#[test]
fn the_base_outlives_moving_nodes_filters_and_level_tiers() {
    let (mut graph, mut cache, theme, _) = map_cache();
    let high = budget(Density::High);
    assert_eq!(cache.base_builds, 1);
    assert_eq!(graph.level(), Level::Map);

    // Pan, zoom within the same level tier, and hover all reuse the base.
    graph.camera.pan_by([30.0, -15.0]);
    settle_camera(&mut graph);
    cached(&mut cache, &graph, None, &theme, &high);
    assert_eq!(cache.base_builds, 1, "pan within Map tier");

    graph.camera.zoom_at([600.0, 400.0], 1.1);
    settle_camera(&mut graph);
    assert_eq!(graph.level(), Level::Map);
    cached(&mut cache, &graph, None, &theme, &high);
    assert_eq!(cache.base_builds, 1, "zoom within Map tier");

    graph.hover_region = Some(0);
    cached(&mut cache, &graph, None, &theme, &high);
    assert_eq!(cache.base_builds, 1, "hover within Map tier");
    graph.hover_region = None;
    cached(&mut cache, &graph, None, &theme, &high);
    assert_eq!(cache.base_builds, 1, "unhover within Map tier");

    // Crossing the zoom level tier keeps the base: the lands and the Map level are the same.
    graph
        .camera
        .zoom_at([600.0, 400.0], 1.5 / graph.camera.zoom);
    settle_camera(&mut graph);
    assert_eq!(graph.level(), Level::Region);
    cached(&mut cache, &graph, None, &theme, &high);
    assert_eq!(cache.base_builds, 1, "changed level tier to Region");

    // Pan, same-tier zoom, and hover at the Region tier keep the base too.
    graph.camera.pan_by([-20.0, 10.0]);
    settle_camera(&mut graph);
    cached(&mut cache, &graph, None, &theme, &high);
    assert_eq!(cache.base_builds, 1, "pan within Region tier");

    graph.camera.zoom_at([600.0, 400.0], 1.2);
    settle_camera(&mut graph);
    assert_eq!(graph.level(), Level::Region);
    cached(&mut cache, &graph, None, &theme, &high);
    assert_eq!(cache.base_builds, 1, "zoom within Region tier");

    graph.hover = Some(0);
    cached(&mut cache, &graph, None, &theme, &high);
    assert_eq!(cache.base_builds, 1, "hover within Region tier");
    graph.hover = None;
    cached(&mut cache, &graph, None, &theme, &high);
    assert_eq!(cache.base_builds, 1, "unhover within Region tier");

    // A moved node makes a new scene on the same base.
    let before = graph.positions()[0];
    graph.pin(0, [before[0] + 60.0, before[1] + 60.0]);
    let deadline = Instant::now() + Duration::from_secs(10);
    while graph.positions()[0] == before && Instant::now() < deadline {
        graph.advance(Instant::now());
        std::thread::sleep(Duration::from_millis(5));
    }
    graph.release();
    assert_ne!(graph.positions()[0], before, "pinned node moved");
    let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(!kept && cache.base_builds == 1, "a moved node");

    // So does a changed filter.
    let mut mask = vec![true; graph.len()];
    mask[0] = false;
    graph.set_visible_mask(mask);
    let (_, kept) = cached(&mut cache, &graph, None, &theme, &high);
    assert!(!kept && cache.base_builds == 1, "a changed filter");

    // A changed theme forces a rebuild.
    let other = Arc::new(crate::theme::Theme::default());
    cached(&mut cache, &graph, None, &other, &high);
    assert_eq!(cache.base_builds, 2, "a changed theme");

    // Crossing back to the Map level tier keeps it.
    graph
        .camera
        .zoom_at([600.0, 400.0], (MAP_ZOOM * 0.5) / graph.camera.zoom);
    settle_camera(&mut graph);
    assert_eq!(graph.level(), Level::Map);
    cached(&mut cache, &graph, None, &other, &high);
    assert_eq!(cache.base_builds, 2, "changed level tier back to Map");
}

#[test]
fn moving_nodes_change_the_stamp_and_a_resting_graph_does_not() {
    let notes = synthetic_notes(200, 9);
    let mut graph = GraphState::default();
    graph.lens = Lens::OFF;
    graph.set_notes(&notes, &[]);
    graph.viewport.set(Viewport {
        origin: [0.0, 0.0],
        size: [1200.0, 800.0],
    });
    graph.show();
    let mut stamps = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let awake = graph.advance(Instant::now());
        let stamp = graph.scene_stamp();
        if !graph.positions().is_empty() && stamps.last() != Some(&stamp) {
            stamps.push(stamp);
        }
        if (!awake && !graph.positions().is_empty()) || Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    // The positions arrived and moved on the way to rest: several distinct stamps.
    assert!(
        stamps.len() >= 2,
        "{} stamps while the nodes moved",
        stamps.len()
    );
    settle_camera(&mut graph);
    let rest = graph.scene_stamp();
    assert!(!graph.advance(Instant::now()));
    assert!(graph.scene_stamp() == rest);
}

#[test]
fn a_kept_scene_keeps_its_paths_for_one_window_position() {
    let notes = synthetic_notes(120, 5);
    let theme = Arc::new(crate::theme::Theme::default());
    let graph = settled(&notes);
    let mut cache = SceneCache::default();
    let (scene, _) = cache.scene(&graph, None, &theme, &budget(Density::High));
    assert!(!scene.edges.is_empty());
    let origin = point(px(10.0), px(20.0));
    let first = scene.paths_at(origin);
    assert_eq!(first.edges.len(), scene.edges.len());
    assert!(first.edges.iter().all(Option::is_some));
    assert!(Rc::ptr_eq(&first, &scene.paths_at(origin)));
    // The paths hold window positions, so a moved graph makes them again.
    let moved = scene.paths_at(point(px(30.0), px(20.0)));
    assert!(!Rc::ptr_eq(&first, &moved));
}

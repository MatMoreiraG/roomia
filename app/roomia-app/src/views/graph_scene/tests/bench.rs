use super::*;

/// The platform's text shaper (cosmic-text on Linux) and a UI font, as the paint uses them,
/// for timing label shaping without a window. `None` when no font can be resolved.
fn bench_text() -> Option<(std::sync::Arc<dyn gpui::PlatformTextSystem>, gpui::FontId)> {
    let text = gpui_platform::current_platform(true).text_system();
    let theme = crate::theme::Theme::default();
    let installed: Vec<String> = text.all_font_names();
    let family = theme
        .fonts
        .ui
        .iter()
        .find(|family| {
            installed
                .iter()
                .any(|name| name.eq_ignore_ascii_case(family))
        })
        .cloned()
        .or_else(|| installed.first().cloned())?;
    let id = text.font_id(&gpui::font(SharedString::from(family))).ok()?;
    Some((text, id))
}

/// The four hardware profiles (Light, Medium, High, Max) with the budgets
/// `Budget::from_knobs` gives them, as the benches loop over them.
fn profiles() -> Vec<(String, crate::state::hardware::Knobs, Budget)> {
    crate::state::hardware::presets()
        .into_iter()
        .map(|(preset, knobs)| (format!("{preset:?}"), knobs, Budget::from_knobs(&knobs)))
        .collect()
}

/// Zooms in around the middle until no more than `budget.label_limit` notes are on screen and
/// the zoom is past `LABEL_ZOOM`, so the names that fit are fully opaque.
fn zoom_to_labels(graph: &mut GraphState, theme: &crate::theme::Theme, budget: &Budget) {
    for _ in 0..80 {
        let scene = build_scene(graph, None, theme, budget);
        if graph.camera.zoom >= LABEL_ZOOM && scene.nodes.len() <= budget.label_limit {
            return;
        }
        graph.camera.zoom_at([600.0, 400.0], 1.15);
        settle_camera(graph);
    }
}

/// One frame's cost on the UI thread, in ms: what the view does before the scene
/// (`prep`), the scene, the link paths and the label shaping. `zooming` gives the labels a
/// new size every frame, as a wheel zoom does; GPUI's own line cache only keeps the last
/// frame's layouts, keyed by size, so every label is shaped again then.
#[derive(Default)]
struct FrameCost {
    prep: f64,
    scene: f64,
    paths: f64,
    shape: f64,
    raster: f64,
    first: f64,
    nodes: usize,
    labels: usize,
    shaped: usize,
    rastered: usize,
}

/// Builds the GPUI paths `paint_scene` builds for `scene`: the lands' fills and outlines and
/// every link batch (the CPU part of painting them; the GPU part is not timed).
fn build_paths(scene: &Scene) {
    for land in &scene.lands {
        if land.fill.is_some() {
            let _ = land_path(land, Point::default());
        }
        if let Some(stroke) = land.stroke {
            let _ = edge_path(&land_outline(land, stroke), Point::default());
        }
    }
    for batch in &scene.edges {
        let _ = edge_path(batch, Point::default());
    }
    for cable in &scene.cables {
        let _ = cable_path(cable, Point::default());
        if !cable.fan.is_empty() {
            let _ = edge_shapes_path(&cable.fan, Point::default());
        }
    }
}

/// Mean ms to build `scene`'s paths over `rounds` runs.
fn paths_cost(scene: &Scene, rounds: usize) -> f64 {
    let started = Instant::now();
    for _ in 0..rounds {
        build_paths(scene);
    }
    started.elapsed().as_secs_f64() * 1000.0 / rounds as f64
}

fn frame_cost(
    graph: &mut GraphState,
    notes: &[MemoryNote],
    theme: &crate::theme::Theme,
    text: Option<&(std::sync::Arc<dyn gpui::PlatformTextSystem>, gpui::FontId)>,
    budget: &Budget,
    zooming: bool,
) -> FrameCost {
    let rounds = 20;
    let mut cost = FrameCost::default();
    let mut seen = std::collections::HashSet::new();
    let mut atlas = std::collections::HashSet::new();
    let mut glyphs = Vec::new();
    let ms = |since: Instant| since.elapsed().as_secs_f64() * 1000.0 / f64::from(rounds);
    for round in 0..=rounds {
        if zooming {
            // A slow wheel zoom in: a new zoom, so a new label size, every frame.
            graph.camera.zoom_at([600.0, 400.0], 1.01);
            settle_camera(graph);
        }
        let started = Instant::now();
        // What `memory_graph_view` does every frame before the scene.
        let folders = graph.folders.clone();
        assert!(!folders.is_empty());
        let selected = graph.index_of(&notes[0].path);
        cost.prep += ms(started);
        let started = Instant::now();
        let scene = build_scene(graph, selected, theme, budget);
        cost.scene += ms(started);
        let started = Instant::now();
        build_paths(&scene);
        cost.paths += ms(started);
        cost.nodes = scene.nodes.len();
        cost.labels = scene.labels.len() + scene.folders.len();
        let started = Instant::now();
        if let Some((system, font)) = text {
            // `LabelLines`: a line shaped once is kept while it is used.
            for label in scene.labels.iter().chain(&scene.folders) {
                let key = (
                    label.text.clone(),
                    label.size.to_bits(),
                    label.bold,
                    label.color.rgb_u32(),
                    label.color.a.to_bits(),
                );
                if !seen.insert(key) {
                    continue;
                }
                let runs = [gpui::FontRun {
                    len: label.text.len(),
                    font_id: *font,
                }];
                let layout = system.layout_line(&label.text, px(label.size), &runs);
                assert!(layout.len == label.text.len());
                cost.shaped += 1;
                for run in &layout.runs {
                    for glyph in &run.glyphs {
                        let x = f32::from(glyph.position.x);
                        glyphs.push(gpui::RenderGlyphParams {
                            font_id: run.font_id,
                            glyph_id: glyph.id,
                            font_size: px(label.size),
                            subpixel_variant: point((x.fract() * 4.0) as u8, 0),
                            scale_factor: 1.0,
                            is_emoji: false,
                            subpixel_rendering: false,
                            dilation: 0,
                        });
                    }
                }
            }
        }
        cost.shape += ms(started);
        // The glyph atlas keeps every glyph ever drawn, keyed by size: a new size rasterizes
        // each glyph again.
        let started = Instant::now();
        if let Some((system, _)) = text {
            for params in glyphs.drain(..) {
                if atlas.contains(&params) {
                    continue;
                }
                if let Ok(bounds) = system.glyph_raster_bounds(&params)
                    && bounds.size.width.0 > 0
                {
                    let _ = system.rasterize_glyph(&params, bounds);
                    cost.rastered += 1;
                }
                atlas.insert(params);
            }
        }
        cost.raster += ms(started);
        if round == 0 {
            // A warm-up frame, so the steady state is timed; it is reported as `first`
            // (it builds the cluster level and shapes every label).
            let first = (cost.prep + cost.scene + cost.paths + cost.shape + cost.raster)
                * f64::from(rounds);
            cost = FrameCost {
                first,
                ..FrameCost::default()
            };
        }
    }
    cost.shaped /= rounds as usize;
    cost.rastered /= rounds as usize;
    cost
}

/// Frame cost on the UI thread for 300, 5,000, 25,000 and 50,000 notes under each profile (Light,
/// Medium, High, Max: `Budget::from_knobs`, profile knobs on the graph for `graph_sim_node_cap`),
/// on the overview, zoomed in until every name shows, and while zooming there. Prints one table,
/// a row per size, profile and view. CPU gate: scene + paths + shape <= 6 ms at 50k, first
/// frame <= 16 ms at Max. Run with
/// `cargo test --release --manifest-path app/roomia-app/Cargo.toml graph_frame_cost -- --ignored --nocapture --test-threads=1`.
#[test]
#[ignore = "timing; run by hand in release"]
fn graph_frame_cost() {
    let theme = crate::theme::Theme::default();
    let text = bench_text();
    if text.is_none() {
        println!("no font found: label shaping not timed");
    }
    let mut rows = Vec::new();
    for n in [300, 5_000, 25_000, 50_000] {
        let notes = synthetic_notes_worded(n, 7);
        for (profile, knobs, budget) in profiles() {
            let started = Instant::now();
            let mut graph = settled_with(&notes, Some(knobs));
            println!(
                "{n} notes, {} links, {profile}: settled in {:.1} s",
                graph.edges.len(),
                started.elapsed().as_secs_f64()
            );
            let mut report = |what: &str, zoom: f32, cost: FrameCost| {
                let work = cost.scene + cost.paths + cost.shape;
                rows.push(vec![
                    n.to_string(),
                    profile.clone(),
                    what.to_owned(),
                    format!("{zoom:.2}"),
                    format!("{:.2}", cost.prep),
                    format!("{:.2}", cost.scene),
                    format!("{:.2}", cost.paths),
                    format!("{:.2}", cost.shape),
                    format!("{:.2}", cost.raster),
                    format!("{:.2}", cost.prep + work + cost.raster),
                    format!("{:.2}", cost.first),
                    cost.nodes.to_string(),
                    cost.labels.to_string(),
                    cost.shaped.to_string(),
                    cost.rastered.to_string(),
                    if work <= 6.0 { "ok" } else { "OVER" }.to_owned(),
                ]);
            };
            let zoom = graph.camera.zoom;
            let cost = frame_cost(&mut graph, &notes, &theme, text.as_ref(), &budget, false);
            report("overview", zoom, cost);
            zoom_to_labels(&mut graph, &theme, &budget);
            let zoom = graph.camera.zoom;
            let cost = frame_cost(&mut graph, &notes, &theme, text.as_ref(), &budget, false);
            report("zoomed", zoom, cost);
            let cost = frame_cost(&mut graph, &notes, &theme, text.as_ref(), &budget, true);
            report("zooming", graph.camera.zoom, cost);
        }
    }
    print_table(
        "graph_frame_cost (ms per frame; total = prep + scene + paths + shape + raster; \
             first = the warm-up frame; gate: scene + paths + shape <= 6 ms)",
        3,
        &[
            "notes", "profile", "view", "zoom", "prep", "scene", "paths", "shape", "raster",
            "total", "first", "nodes", "labels", "shaped", "glyphs", "gate",
        ],
        &rows,
    );
}

/// The best of five batches' mean ms of `work` over `rounds` runs: a busy machine slows
/// a batch, never speeds it up.
fn mean_ms(rounds: usize, mut work: impl FnMut()) -> f64 {
    (0..5)
        .map(|_| {
            let started = Instant::now();
            for _ in 0..rounds {
                work();
            }
            started.elapsed().as_secs_f64() * 1000.0 / rounds as f64
        })
        .fold(f64::MAX, f64::min)
}

/// The link, land and cable paths of `scene`, each timed on its own (ms): what
/// `paint_scene` spends building the GPUI paths, which tessellates them.
fn path_parts(scene: &Scene, rounds: usize) -> (f64, f64, f64) {
    let origin = Point::default();
    let edges = mean_ms(rounds, || {
        for batch in &scene.edges {
            let _ = edge_path(batch, origin);
        }
    });
    let lands = mean_ms(rounds, || {
        for land in &scene.lands {
            if land.fill.is_some() {
                let _ = land_path(land, origin);
            }
            if let Some(stroke) = land.stroke {
                let _ = edge_path(&land_outline(land, stroke), origin);
            }
        }
    });
    let cables = mean_ms(rounds, || {
        for cable in &scene.cables {
            let _ = cable_path(cable, origin);
            if !cable.fan.is_empty() {
                let _ = edge_shapes_path(&cable.fan, origin);
            }
        }
    });
    (edges, lands, cables)
}

/// Label preparation of `scene`, in ms: shaping every distinct line cold (the first frame
/// and every new zoom size), rasterizing its glyphs cold, and the warm per-frame lookup
/// `paint_label` does (building the `LabelKey` and finding it in a map). The paint itself
/// (quads, glyph quads) needs a window and is not here.
fn label_parts(
    scene: &Scene,
    text: Option<&(std::sync::Arc<dyn gpui::PlatformTextSystem>, gpui::FontId)>,
    rounds: usize,
) -> (f64, f64, f64, usize) {
    let labels: Vec<&LabelDraw> = scene
        .folders
        .iter()
        .chain(&scene.labels)
        .chain(&scene.region_labels)
        .collect();
    let family = gpui::font(SharedString::from("Inter"));
    let key = |label: &LabelDraw| LabelKey {
        text: label.text.clone(),
        font: family.clone(),
        size: label.size.to_bits(),
        color: (label.color.rgb_u32(), label.color.a.to_bits()),
    };
    let mut kept: std::collections::HashMap<LabelKey, ()> = std::collections::HashMap::new();
    for label in &labels {
        kept.insert(key(label), ());
    }
    let warm = mean_ms(rounds, || {
        for label in &labels {
            assert!(kept.contains_key(&key(label)));
        }
    });
    let Some((system, font)) = text else {
        return (0.0, 0.0, warm, labels.len());
    };
    let started = Instant::now();
    let mut glyphs = Vec::new();
    for label in &labels {
        let runs = [gpui::FontRun {
            len: label.text.len(),
            font_id: *font,
        }];
        let layout = system.layout_line(&label.text, px(label.size), &runs);
        for run in &layout.runs {
            for glyph in &run.glyphs {
                glyphs.push(gpui::RenderGlyphParams {
                    font_id: run.font_id,
                    glyph_id: glyph.id,
                    font_size: px(label.size),
                    subpixel_variant: point((f32::from(glyph.position.x).fract() * 4.0) as u8, 0),
                    scale_factor: 1.0,
                    is_emoji: false,
                    subpixel_rendering: false,
                    dilation: 0,
                });
            }
        }
    }
    let shape = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    let mut seen = std::collections::HashSet::new();
    for params in glyphs {
        if !seen.insert(params.clone()) {
            continue;
        }
        if let Ok(bounds) = system.glyph_raster_bounds(&params)
            && bounds.size.width.0 > 0
        {
            let _ = system.rasterize_glyph(&params, bounds);
        }
    }
    let raster = started.elapsed().as_secs_f64() * 1000.0;
    (shape, raster, warm, labels.len())
}

/// Frame cost of the graph on about 2,000 notes, one headless table (no window, so GPU
/// submission and `Window::paint_*` bookkeeping are not in it): per view, `build_scene`, the
/// links', lands' and cables' path building (tessellation) and label preparation, timed
/// separately. The vault is `realistic_vault(2000, 42)`; the profile is High.
/// Run with
/// `cargo test --release --manifest-path app/roomia-app/Cargo.toml frame_cost_2000_notes -- --ignored --nocapture --test-threads=1`.
#[test]
#[ignore = "timing; run by hand in release"]
fn frame_cost_2000_notes() {
    let n = 2_000;
    let theme = crate::theme::Theme::default();
    let text = bench_text();
    let notes = realistic_vault(n, 42);
    let snapshot = Snapshot::new(
        std::path::PathBuf::from("/tmp/vault"),
        notes.clone(),
        false,
        Vec::new(),
        0,
    );
    let (_, knobs, high) = profiles()
        .into_iter()
        .find(|(name, ..)| name == "High")
        .unwrap();
    let prepared = PreparedGraph::build(&notes, &[], (0..notes.len()).collect(), 0);
    let mut graph = GraphState::default();
    // As the view sets it every frame: the theme's fisheye lens is on.
    graph.lens = Lens {
        d: theme.graph.lens,
    };
    graph.set_knobs(knobs);
    graph.apply(prepared);
    let (_, _, level) = apply_ui_cost(&graph, &snapshot);
    graph.map_level = Some(std::rc::Rc::new(level));
    graph.viewport.set(Viewport {
        origin: [0.0, 0.0],
        size: [1200.0, 800.0],
    });
    graph.show();
    let deadline = Instant::now() + Duration::from_secs(120);
    while graph.advance(Instant::now()) || graph.positions().is_empty() {
        assert!(Instant::now() < deadline, "the physics never settled");
        std::thread::sleep(Duration::from_millis(15));
    }
    graph.hide();
    graph.poll();
    graph.camera.fit();
    settle_camera(&mut graph);
    println!(
        "{n} notes, {} links, {} regions",
        graph.edges.len(),
        graph.map_level.as_ref().map_or(0, |m| m.map.regions.len())
    );

    let rounds = 30;
    let mut rows = Vec::new();
    let mut measure = |view: &str, graph: &GraphState, high: &Budget| {
        let scene_ms = mean_ms(rounds, || {
            let _ = build_scene(graph, None, &theme, high);
        });
        let scene = build_scene(graph, None, &theme, high);
        let (edges, lands, cables) = path_parts(&scene, rounds);
        let (shape, raster, warm, labels) = label_parts(&scene, text.as_ref(), rounds);
        let edge_count: usize = scene.edges.iter().map(|batch| batch.edges.len()).sum();
        let curved = scene
            .edges
            .iter()
            .flat_map(|batch| &batch.edges)
            .filter(|edge| edge.bow != 0.0)
            .count();
        let paths = edges + lands + cables;
        // A repaint that changes nothing: the kept scene found by its stamp, and its paths
        // cloned for the paint.
        let shared = Arc::new(theme.clone());
        let mut cache = SceneCache::default();
        let (kept, _) = cache.scene(graph, None, &shared, high);
        let held = kept.paths_at(Point::default());
        let key_ms = mean_ms(rounds * 10, || {
            let (_, reused) = cache.scene(graph, None, &shared, high);
            assert!(reused);
        });
        let clone_ms = mean_ms(rounds, || {
            for path in [&held.edges, &held.fans, &held.cables, &held.land_fills]
                .into_iter()
                .chain([&held.land_outlines])
                .flatten()
                .flatten()
            {
                let copy = path.clone();
                std::hint::black_box(&copy);
            }
        });
        rows.push(vec![
            view.to_owned(),
            format!("{scene_ms:.3}"),
            format!("{edges:.3}"),
            format!("{lands:.3}"),
            format!("{cables:.3}"),
            format!("{paths:.3}"),
            format!("{warm:.3}"),
            format!("{shape:.3}"),
            format!("{raster:.3}"),
            format!("{:.3}", scene_ms + paths + warm),
            format!("{:.3}", key_ms + clone_ms + warm),
            scene.nodes.len().to_string(),
            format!("{edge_count} ({curved} curved)"),
            scene.lands.len().to_string(),
            scene.cables.len().to_string(),
            labels.to_string(),
        ]);
    };

    // The Map level: the whole vault zoomed out.
    graph
        .camera
        .zoom_at([600.0, 400.0], (MAP_ZOOM * 0.5) / graph.camera.zoom);
    settle_camera(&mut graph);
    assert_eq!(graph.level(), Level::Map);
    measure("map", &graph, &high);
    graph.hover_region = Some(0);
    measure("map, region hovered", &graph, &high);
    graph.hover_region = None;
    // The Region level, as the overview and zoomed in until the names show.
    graph
        .camera
        .zoom_at([600.0, 400.0], 1.0 / graph.camera.zoom);
    settle_camera(&mut graph);
    assert_eq!(graph.level(), Level::Region);
    measure("region", &graph, &high);
    graph.hover = (0..graph.len()).max_by_key(|&index| graph.neighbours[index].len());
    measure("region, node hovered", &graph, &high);
    graph.hover = None;
    // Where the region scene's time goes: no curved links, no links, no names.
    for (what, variant) in [
        (
            "region, straight links",
            Budget {
                curved_edge_limit: 0,
                ..high
            },
        ),
        (
            "region, no links",
            Budget {
                edge_limit: 0,
                ..high
            },
        ),
        (
            "region, no names",
            Budget {
                label_limit: 0,
                ..high
            },
        ),
    ] {
        measure(what, &graph, &variant);
    }
    zoom_to_labels(&mut graph, &theme, &high);
    measure("region, zoomed to names", &graph, &high);
    print_table(
        "frame_cost_2000_notes (ms per frame, High profile, 1200x800; paths = links + lands + \
             cables; names warm = LabelKey lookup per frame; shape and glyphs = cold, once per size; \
             repaint = the same frame when nothing changed: stamp compare + path clones + names \
             warm)",
        1,
        &[
            "view",
            "scene",
            "link paths",
            "land paths",
            "cable paths",
            "paths",
            "names warm",
            "shape",
            "glyphs",
            "frame",
            "repaint",
            "nodes",
            "links",
            "lands",
            "cables",
            "names",
        ],
        &rows,
    );
}

/// CPU cost of `build_scene` alone on about 2,000 notes (`realistic_vault(2000, 42)`) under
/// each hardware profile (Light, Medium, High, Max: the profile's knobs go on the graph, its
/// `Budget::from_knobs` builds the scenes), at the Map level, the Region level and zoomed in
/// until the names show. One table, a row per profile and view; no paths, text or GPU
/// (`frame_cost_2000_notes` has the parts at High). Run with
/// `cargo test --release --manifest-path app/roomia-app/Cargo.toml profile_scene_cost_2000_notes -- --ignored --nocapture --test-threads=1`.
#[test]
#[ignore = "timing; run by hand in release"]
fn profile_scene_cost_2000_notes() {
    let n = 2_000;
    let theme = crate::theme::Theme::default();
    let notes = realistic_vault(n, 42);
    let snapshot = Snapshot::new(
        std::path::PathBuf::from("/tmp/vault"),
        notes.clone(),
        false,
        Vec::new(),
        0,
    );
    let rounds = 30;
    let mut rows = Vec::new();
    for (profile, knobs, budget) in profiles() {
        let prepared = PreparedGraph::build(&notes, &[], (0..notes.len()).collect(), 0);
        let mut graph = GraphState::default();
        graph.lens = Lens {
            d: theme.graph.lens,
        };
        graph.set_knobs(knobs);
        graph.apply(prepared);
        let (_, _, level) = apply_ui_cost(&graph, &snapshot);
        graph.map_level = Some(std::rc::Rc::new(level));
        graph.viewport.set(Viewport {
            origin: [0.0, 0.0],
            size: [1200.0, 800.0],
        });
        graph.show();
        let deadline = Instant::now() + Duration::from_secs(120);
        while graph.advance(Instant::now()) || graph.positions().is_empty() {
            assert!(
                Instant::now() < deadline,
                "{profile}: physics never settled"
            );
            std::thread::sleep(Duration::from_millis(15));
        }
        graph.hide();
        graph.poll();
        graph.camera.fit();
        settle_camera(&mut graph);

        let mut measure = |view: &str, graph: &GraphState| {
            let scene_ms = mean_ms(rounds, || {
                let _ = build_scene(graph, None, &theme, &budget);
            });
            let scene = build_scene(graph, None, &theme, &budget);
            let (nodes, labels, edges) = drawn_counts(&scene);
            rows.push(vec![
                profile.clone(),
                view.to_owned(),
                format!("{:.2}", graph.camera.zoom),
                format!("{scene_ms:.3}"),
                nodes.to_string(),
                edges.to_string(),
                scene.lands.len().to_string(),
                labels.to_string(),
            ]);
        };

        graph
            .camera
            .zoom_at([600.0, 400.0], (MAP_ZOOM * 0.5) / graph.camera.zoom);
        settle_camera(&mut graph);
        assert_eq!(graph.level(), Level::Map);
        measure("map", &graph);
        graph
            .camera
            .zoom_at([600.0, 400.0], 1.0 / graph.camera.zoom);
        settle_camera(&mut graph);
        assert_eq!(graph.level(), Level::Region);
        measure("region", &graph);
        zoom_to_labels(&mut graph, &theme, &budget);
        measure("region, zoomed to names", &graph);
    }
    print_table(
        "profile_scene_cost_2000_notes (ms per build_scene, best of 5 batches, 1200x800)",
        2,
        &[
            "profile", "view", "zoom", "scene", "nodes", "links", "lands", "names",
        ],
        &rows,
    );
}

/// `build_scene` timed over `rounds` frames; returns the mean ms and the last scene.
fn scene_cost(
    graph: &GraphState,
    theme: &crate::theme::Theme,
    budget: &Budget,
    rounds: usize,
) -> (f64, Scene) {
    let mut total = Duration::ZERO;
    let mut last = Scene::default();
    for _ in 0..rounds {
        let started = Instant::now();
        last = build_scene(graph, None, theme, budget);
        total += started.elapsed();
    }
    (total.as_secs_f64() * 1000.0 / rounds as f64, last)
}

/// What a scene drew, for the bench's report line.
fn drawn_counts(scene: &Scene) -> (usize, usize, usize) {
    (
        scene.nodes.len(),
        scene.labels.len() + scene.folders.len(),
        scene.edges.iter().map(|batch| batch.edges.len()).sum(),
    )
}

/// T54 scale check on a realistic vault (`memory::tests::realistic_vault`), at 5,000, 25,000 and
/// 50,000 notes under each profile (Light, Medium, High, Max; profile knobs on the graph,
/// `Budget::from_knobs` for scenes). Per size and profile: prepare and apply, biome map,
/// per-apply UI cost (`card_notes` + `MapLevel`), `Space::build` + `Clusters::build`, time to
/// first Region-level frame, and scene + paths at Map and Region, in one table. CPU gate: frame
/// (scene + paths) <= 6 ms and per-apply UI cost <= 8 ms at 50k. Run with
/// `cargo test --release --manifest-path app/roomia-app/Cargo.toml t54_scale_check_5k_and_50k -- --ignored --nocapture --test-threads=1`.
#[test]
#[ignore = "timing; run by hand in release"]
fn t54_scale_check_5k_and_50k() {
    let theme = crate::theme::Theme::default();
    let mut rows = Vec::new();
    let mut sim_line = String::new();
    for n in [5_000usize, 25_000, 50_000] {
        let notes = realistic_vault(n, 42);
        let snapshot = Snapshot::new(
            std::path::PathBuf::from("/tmp/vault"),
            notes.clone(),
            false,
            Vec::new(),
            0,
        );
        for (profile, knobs, high) in profiles() {
            let started = Instant::now();
            let prepared = PreparedGraph::build(&notes, &[], (0..notes.len()).collect(), 0);
            let prepare_ms = started.elapsed().as_secs_f64() * 1000.0;
            let mut graph = GraphState::default();
            graph.lens = Lens::OFF;
            graph.set_knobs(knobs);
            let started = Instant::now();
            graph.apply(prepared);
            let apply_ms = started.elapsed().as_secs_f64() * 1000.0;

            // The biome map on its own (the GraphJob builds it, off the UI thread).
            let map_notes: Vec<map_level::MapNote> = (0..graph.len())
                .map(|i| map_level::MapNote {
                    folder: graph.info[i].folder.as_ref(),
                    salt: i as u64,
                    rank: graph.importance.rank_of(i),
                    score: graph.importance.score_of(i),
                    faded: graph.info[i].faded,
                })
                .collect();
            let started = Instant::now();
            let input = map_level::map_input(0, &map_notes);
            let _biome = crate::state::graph_map::build(&input);
            let biome_ms = started.elapsed().as_secs_f64() * 1000.0;
            drop(map_notes);
            // What the UI thread pays per apply: `card_notes` and the Map level.
            let (cards_ms, level_ms, level) = apply_ui_cost(&graph, &snapshot);
            graph.map_level = Some(std::rc::Rc::new(level));

            // Time to the first Region-level frame: physics publishes, the camera fits and
            // zooms in, one scene builds.
            graph.viewport.set(Viewport {
                origin: [0.0, 0.0],
                size: [1200.0, 800.0],
            });
            let started = Instant::now();
            graph.show();
            let deadline = started + Duration::from_secs(180);
            while graph.positions().is_empty() {
                assert!(Instant::now() < deadline, "{n}: physics never published");
                graph.advance(Instant::now());
                std::thread::sleep(Duration::from_millis(5));
            }
            graph.hide();
            graph.poll();
            graph.camera.fit();
            settle_camera(&mut graph);
            graph
                .camera
                .zoom_at([600.0, 400.0], 1.0 / graph.camera.zoom.max(0.01));
            settle_camera(&mut graph);
            assert_eq!(graph.level(), Level::Region);
            let first = build_scene(&graph, None, &theme, &high);
            let first_frame_ms = started.elapsed().as_secs_f64() * 1000.0;
            assert!(!first.nodes.is_empty(), "{n} {profile}: empty first frame");
            // A profile whose physics runs at this size (n within `sim_node_cap`) first waits for
            // the thread to publish, which is no frame cost; the bound is for the skipped ones.
            if n >= 50_000 && n > high.sim_node_cap {
                assert!(
                    first_frame_ms < 1_000.0,
                    "first Region-level frame {first_frame_ms:.1} ms at {n} ({profile})"
                );
            }

            // Steady-state frames: the whole vault at the Map level, then zoomed in.
            graph
                .camera
                .zoom_at([600.0, 400.0], (MAP_ZOOM * 0.5) / graph.camera.zoom);
            settle_camera(&mut graph);
            assert_eq!(graph.level(), Level::Map);
            let (map_ms, map_scene) = scene_cost(&graph, &theme, &high, 10);
            let map_paths_ms = paths_cost(&map_scene, 10);
            graph
                .camera
                .zoom_at([600.0, 400.0], 1.0 / graph.camera.zoom);
            settle_camera(&mut graph);
            assert_eq!(graph.level(), Level::Region);
            let (region_ms, region_scene) = scene_cost(&graph, &theme, &high, 10);
            let region_paths_ms = paths_cost(&region_scene, 10);
            let (region_nodes, _, region_edges) = drawn_counts(&region_scene);

            // What the UI thread pays when the positions change: the position index and the
            // clusters of the level this view draws (as `scene_cost`'s scene picked it).
            let cell = (1200.0 * 800.0 / high.point_cells).sqrt().max(3.0);
            let cluster_level = (cell / graph.camera.zoom).log2().ceil() as i32;
            let rounds = 5;
            let started = Instant::now();
            for _ in 0..rounds {
                graph.rebuild_space();
                let _ = graph.clusters(cluster_level);
            }
            let space_ms = started.elapsed().as_secs_f64() * 1000.0 / f64::from(rounds);

            let map_total = map_ms + map_paths_ms;
            let region_total = region_ms + region_paths_ms;
            let ui_ms = cards_ms + level_ms;
            rows.push(vec![
                n.to_string(),
                profile.clone(),
                format!("{prepare_ms:.1}"),
                format!("{apply_ms:.1}"),
                format!("{biome_ms:.1}"),
                format!("{cards_ms:.2}"),
                format!("{level_ms:.2}"),
                format!("{ui_ms:.2}"),
                format!("{space_ms:.2}"),
                format!("{first_frame_ms:.1}"),
                format!("{map_ms:.2}"),
                format!("{map_paths_ms:.2}"),
                format!("{map_total:.2}"),
                format!("{region_ms:.2}"),
                format!("{region_paths_ms:.2}"),
                format!("{region_total:.2}"),
                region_nodes.to_string(),
                region_edges.to_string(),
                if map_total.max(region_total) <= 6.0 && ui_ms <= 8.0 {
                    "ok"
                } else {
                    "OVER"
                }
                .to_owned(),
            ]);
            println!("{n} notes, {} links, {profile}: done", graph.edges.len());
            if n == 5_000 && profile == "High" {
                let mut sim = GraphSim::new(graph.input(), 1, Params::for_nodes(n));
                let started = Instant::now();
                for _ in 0..120 {
                    sim.step();
                }
                sim_line = format!(
                    "sim_step at {n} notes: {:.3} ms/step (`sim_step_cost` has the other sizes)",
                    started.elapsed().as_secs_f64() * 1000.0 / 120.0
                );
            }
        }
    }
    print_table(
        "t54_scale_check_5k_and_50k (ms; apply UI = card_notes + MapLevel; Space+Clus = \
             Space::build + Clusters::build; first = wall time to the first Region frame, \
             including the wait for physics to publish; gate: frame <= 6 and apply UI <= 8)",
        2,
        &[
            "notes",
            "profile",
            "prepare",
            "apply",
            "biome",
            "card_notes",
            "MapLevel",
            "apply UI",
            "Space+Clus",
            "first",
            "Map scene",
            "Map paths",
            "Map total",
            "Reg scene",
            "Reg paths",
            "Reg total",
            "Reg nodes",
            "Reg edges",
            "gate",
        ],
        &rows,
    );
    println!("{sim_line}");
}

/// T54 map-level scale check: one million notes as map entries only (folder, salt,
/// rank, score — no `MemoryNote` bodies) through the importance weights, the biome
/// map, the Map level's dots and one Map-level scene. Run with
/// `cargo test --release --manifest-path app/roomia-app/Cargo.toml t54_scale_check_1m_map_level -- --ignored --nocapture`.
#[test]
#[ignore = "timing; run by hand in release"]
fn t54_scale_check_1m_map_level() {
    let n = 1_000_000usize;
    let theme = crate::theme::Theme::default();
    let started = Instant::now();
    let folders = realistic_folders(n, 7);
    // Importance-like scores per folder (type weight plus link heat folded in); the
    // rank is the index order, which is all the dots' ordering needs.
    let score_of = |folder: usize| match REALISTIC_MIX[folder].0 {
        "concepts" | "decisions" => 1.7,
        "rules" | "traps" => 1.5,
        "open" => 1.2,
        "files" => 0.9,
        "other" => 0.8,
        "sessions" => 0.5,
        _ => 0.4,
    };
    let notes: Vec<map_level::MapNote> = (0..n)
        .map(|i| {
            let folder = folders[i];
            let hash = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            map_level::MapNote {
                folder: REALISTIC_MIX[folder].0,
                salt: hash,
                rank: i as u32,
                score: score_of(folder) + ((hash >> 40) as f32) * (1.0 / 16_777_216.0),
                faded: i % 211 == 0,
            }
        })
        .collect();
    let entries_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    let input = map_level::map_input(7, &notes);
    let map = std::sync::Arc::new(crate::state::graph_map::build(&input));
    let map_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    let level = MapLevel::build(map, &notes, (1, 7));
    let level_ms = started.elapsed().as_secs_f64() * 1000.0;
    let view = map_view(&level, 1.0);
    let kept: usize = level.regions.iter().map(|region| region.dots.len()).sum();
    println!(
        "1M map entries in {entries_ms:.1} ms (UI thread, per apply), biome map {map_ms:.1} ms \
             (background), MapLevel {level_ms:.1} ms (UI thread, per apply; {kept} dots kept)"
    );
    let mut rows = Vec::new();
    for (profile, _, budget) in profiles() {
        let started = Instant::now();
        let scene = build_map_scene(&level, &view, None, &theme, &budget);
        let scene_ms = started.elapsed().as_secs_f64() * 1000.0;
        let paths_ms = paths_cost(&scene, 10);
        if profile == "High" {
            assert!(
                scene_ms < 4.0,
                "Map-level scene {scene_ms:.2} ms at 1M notes"
            );
        }
        rows.push(vec![
            profile,
            format!("{scene_ms:.2}"),
            format!("{paths_ms:.2}"),
            format!("{:.2}", scene_ms + paths_ms),
            scene.lands.len().to_string(),
            scene.nodes.len().to_string(),
            scene.region_labels.len().to_string(),
        ]);
    }
    print_table(
        "t54_scale_check_1m_map_level (ms; one Map scene of 1M notes per profile)",
        1,
        &[
            "profile",
            "scene",
            "paths",
            "total",
            "lands",
            "dots drawn",
            "names",
        ],
        &rows,
    );
}

/// Fixed-seed overview workloads. Run with graph_density_counts --ignored --nocapture.
#[test]
#[ignore = "builds a 50,000-note vault"]
fn graph_density_counts() {
    let theme = crate::theme::Theme::default();
    for n in [0, 32, 3_200, 50_000] {
        let notes = synthetic_notes(n, 7);
        let mut graph = placed(&notes);
        assert_eq!(graph.positions().len(), n);
        graph.hover = (0..n).min_by_key(|&i| graph.importance.rank_of(i));
        for (profile, _, budget) in profiles() {
            let scene = build_scene(&graph, graph.hover, &theme, &budget);
            let nodes = scene.nodes.len();
            let edges: usize = scene.edges.iter().map(|batch| batch.edges.len()).sum();
            let labels = scene.labels.len();
            let shadows = scene
                .nodes
                .iter()
                .filter(|node| node.shadow.is_some())
                .count();
            println!(
                "{n} notes {profile} nodes={nodes} edges={edges} labels={labels} shadows={shadows}"
            );
            assert_eq!(nodes == 0, n == 0);
            assert!(nodes <= budget.max_nodes + budget.point_cells as usize);
            assert!(edges <= budget.edge_limit);
            assert!(labels <= budget.label_limit);
            assert!(shadows <= budget.shadow_limit);
        }
    }
}

#[test]
fn hovered_links_and_clusters_share_the_point_budget() {
    let mut graph = placed(&synthetic_notes(64, 7));
    graph.hover = Some(0);
    let theme = crate::theme::Theme::default();
    let tight = Budget {
        max_nodes: 2,
        point_cells: 4.0,
        edge_limit: 1,
        label_limit: 1,
        ..budget(Density::High)
    };
    let scene = build_scene(&graph, Some(1), &theme, &tight);
    assert!(scene.nodes.len() <= 6);
    assert!(
        scene
            .edges
            .iter()
            .map(|batch| batch.edges.len())
            .sum::<usize>()
            <= 1
    );
    assert!(scene.labels.len() <= 1);
}

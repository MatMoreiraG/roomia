use super::*;

#[test]
fn a_new_rooms_two_unlinked_notes_are_both_drawn_through_the_lens() {
    let theme = crate::theme::Theme::default();
    let notes = [note("index.md", "type: index"), note("guide.md", "")];
    // A wide view and a tall one: whichever way the two notes lie, one of them has them
    // close to the middle of two opposite edges, where the lens stretches the most.
    for size in [[1400.0, 400.0], [400.0, 1400.0], [800.0, 600.0]] {
        let mut graph = GraphState::default();
        graph.lens = Lens {
            d: theme.graph.lens,
        };
        graph.set_notes(&notes, &[]);
        let mask = GraphFilter::default().visible_mask(&notes, &graph.lands, chrono::Utc::now());
        graph.set_visible_mask(mask);
        graph.viewport.set(Viewport {
            origin: [0.0, 0.0],
            size,
        });
        graph.show();
        let deadline = Instant::now() + Duration::from_secs(60);
        while graph.advance(Instant::now()) || graph.positions().len() != 2 {
            assert!(Instant::now() < deadline, "never settled");
            std::thread::sleep(Duration::from_millis(15));
        }
        settle_camera(&mut graph);
        attach_map(&mut graph);
        assert!(graph.edges.is_empty());
        let scene = build_scene(&graph, None, &theme, &budget(Density::High));
        assert_eq!(scene.nodes.len(), 2, "{size:?}");
        for node in 0..2 {
            let at = graph.to_screen(graph.positions()[node]);
            assert!(
                (0.0..=size[0]).contains(&at[0]) && (0.0..=size[1]).contains(&at[1]),
                "note {node} is off a {size:?} view at {at:?}"
            );
        }
    }
}

#[test]
fn map_and_nodes_share_their_units_so_nothing_jumps_at_the_map_zoom() {
    let theme = crate::theme::Theme::default();
    let notes = synthetic_notes(300, 4);
    let mut graph = placed(&notes);
    attach_map(&mut graph);
    // The map the Map level draws is the one the physics placed the nodes in, unscaled:
    // every node stands on its own folder's land.
    let level = graph.map_level.clone().unwrap();
    assert!(std::sync::Arc::ptr_eq(&level.map, graph.map().unwrap()));
    let positions = graph.positions().to_vec();
    for (node, p) in positions.iter().enumerate() {
        let region = graph.region_at(*p).expect("a node in the ocean");
        assert_eq!(
            level.map.regions[region as usize].name,
            &*graph.info[node].folder
        );
    }
    // Just below the Map zoom, each dot is drawn where its node is: at the same screen
    // point the Region level draws the node, one step of zoom later.
    graph
        .camera
        .zoom_at([600.0, 400.0], MAP_ZOOM * 0.98 / graph.camera.zoom);
    settle_camera(&mut graph);
    assert_eq!(graph.level(), Level::Map);
    let scene = build_scene(&graph, None, &theme, &budget(Density::High));
    let mut checked = 0;
    for region in &level.regions {
        for dot in region.dots.iter().take(5) {
            let want = graph.camera.to_screen(positions[dot.node]);
            let onscreen = (0.0..=1200.0).contains(&want[0]) && (0.0..=800.0).contains(&want[1]);
            if !onscreen {
                continue;
            }
            let drawn = scene.nodes.iter().any(|node| {
                (node.at[0] - want[0]).abs() < 0.01 && (node.at[1] - want[1]).abs() < 0.01
            });
            assert!(drawn, "dot of note {} not on its node", dot.node);
            checked += 1;
        }
    }
    assert!(checked >= 5, "only {checked} dots on screen");
}

/// Waits until the (paused) physics thread has taken every command and published, and
/// takes its positions.
fn caught_up(graph: &mut GraphState) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while (graph.awake() || graph.positions_pending()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
        graph.poll();
    }
    graph.poll();
    assert!(!graph.positions_pending(), "the physics never caught up");
}

#[test]
fn a_click_on_a_land_opens_its_region_with_ghosts_and_leaving_brings_everything_back() {
    let theme = crate::theme::Theme::default();
    let notes = synthetic_notes(300, 4);
    let mut graph = placed(&notes);
    caught_up(&mut graph);
    attach_map(&mut graph);
    graph
        .camera
        .zoom_at([600.0, 400.0], MAP_ZOOM * 0.5 / graph.camera.zoom);
    settle_camera(&mut graph);
    assert_eq!(graph.level(), Level::Map);
    let whole = graph.positions().to_vec();
    let n = whole.len();
    // At the Map level no note is hit, even right on one.
    for (node, &p) in whole.iter().enumerate().take(40) {
        assert_eq!(graph.node_at(graph.to_screen(p)), None, "note {node} hit");
    }

    let level = graph.map_level.clone().unwrap();
    let id = level.by_weight()[0];
    let name = level.map.regions[id as usize].name.clone();
    let own: Vec<usize> = (0..n)
        .filter(|&i| *graph.info[i].folder == *name && !graph.entry[i])
        .collect();
    let ghosts: BTreeSet<usize> = own
        .iter()
        .flat_map(|&i| graph.neighbours[i].iter().copied())
        .filter(|&j| *graph.info[j].folder != *name && !graph.entry[j])
        .collect();
    assert!(!own.is_empty() && !ghosts.is_empty());
    let back = (graph.camera.center, graph.camera.zoom);

    // A click on the land opens it.
    let core = level.map.regions[id as usize].core;
    assert!(graph.click_map(graph.to_screen(core)));
    assert_eq!(graph.level(), Level::Region);
    let open = graph.region().unwrap();
    assert_eq!((open.id, open.name.as_str()), (id, name.as_str()));
    assert_eq!(&open.nodes[..open.own], &own[..]);
    assert_eq!(
        open.nodes[open.own..]
            .iter()
            .copied()
            .collect::<BTreeSet<_>>(),
        ghosts
    );
    assert_eq!(graph.len(), own.len() + ghosts.len());
    assert_eq!(
        graph.whole_len(),
        n,
        "the card and the map still see the vault"
    );
    // The physics gets only the region: its notes free, the ghosts held, all one hop out.
    let input = graph.input();
    assert!(input.part);
    assert_eq!(input.keys.len(), graph.len());
    for (index, fixed) in input.fixed.iter().enumerate() {
        assert_eq!(fixed.is_some(), index >= own.len(), "node {index}");
    }
    for &(from, to) in &input.edges {
        assert!(
            from < own.len() || to < own.len(),
            "a link between two ghosts"
        );
    }
    for (index, &node) in own.iter().enumerate() {
        assert_eq!(input.keys[index], notes[node].path);
    }
    // The notes are drawn where they were at once (no blank frame, no jump), the ghosts
    // off the land; the physics thread agrees once it has caught up.
    let bridged = graph.positions().to_vec();
    for (index, &node) in own.iter().enumerate() {
        assert_eq!(bridged[index], whole[node]);
    }
    for &spot in &bridged[own.len()..] {
        assert!(!level.map.inside(id, spot), "a ghost on the land");
    }
    caught_up(&mut graph);
    assert_eq!(graph.positions(), &bridged[..]);

    // Notes can be clicked now; ghosts cannot.
    graph.camera.center = core;
    graph.camera.zoom = 1.0;
    let note = graph.to_screen(bridged[0]);
    assert_eq!(graph.node_at(note), Some(0));
    let ghost = own.len();
    assert_eq!(graph.node_at(graph.to_screen(bridged[ghost])), None);
    // Ghosts are drawn dim, under the region's notes, and nameless unless lit.
    let scene = build_scene(&graph, None, &theme, &budget(Density::High));
    let ghost_at = graph.to_screen(bridged[ghost]);
    let drawn = scene
        .nodes
        .iter()
        .position(|node| {
            (node.at[0] - ghost_at[0]).abs() < 0.01 && (node.at[1] - ghost_at[1]).abs() < 0.01
        })
        .expect("the ghost is drawn");
    let full = theme.colors.folder_color(&graph.info[ghost].folder).a;
    assert!(scene.nodes[drawn].fill.a <= full * GHOST_ALPHA + 1e-4);
    assert!(scene.nodes[drawn].glow.is_none() && scene.nodes[drawn].shadow.is_none());
    let stem = &graph.info[ghost].stem;
    assert!(!scene.labels.iter().any(|label| &label.text == stem));

    // A vault refresh keeps the region open and its notes where they are.
    graph.set_notes(&notes, &[]);
    assert_eq!(graph.region().map(|open| open.own), Some(own.len()));
    assert_eq!(graph.positions(), &bridged[..]);
    caught_up(&mut graph);

    // Leaving: the whole graph comes back with every note outside the region exactly where
    // it was, and the region's notes where the region left them.
    let shown = graph.positions().to_vec();
    assert!(graph.leave_region());
    assert!(graph.region().is_none() && !graph.leave_region());
    assert_eq!(graph.len(), n);
    let restored = graph.positions().to_vec();
    let mut expected = whole.clone();
    for (index, &node) in own.iter().enumerate() {
        expected[node] = shown[index];
    }
    assert_eq!(restored, expected);
    caught_up(&mut graph);
    assert_eq!(
        graph.positions(),
        &expected[..],
        "the physics put a note elsewhere"
    );
    // The camera heads back to the map view it came from: the Map level, already.
    assert_eq!(graph.level(), Level::Map);
    settle_camera(&mut graph);
    assert_eq!((graph.camera.center, graph.camera.zoom), back);
}

#[test]
fn map_zoom_is_where_note_names_start() {
    assert!((MAP_ZOOM - (LABEL_ZOOM - 0.1 - LABEL_FADE)).abs() < 1e-6);
}

fn map_link_end(node: usize, region: u8, at: Vec2) -> MapDot {
    MapDot {
        node,
        region,
        at,
        in_view: true,
    }
}

#[test]
fn map_links_form_cables_of_at_most_twenty_and_fade_to_single_edges() {
    let theme = crate::theme::Theme::default();
    let colors = &theme.colors;
    let region = |id| colors.folder_color(["notes", "files", "decisions"][id as usize]);
    let links = || {
        (0..250)
            .rev()
            .map(|row| {
                let from = map_link_end(row, 1, [25.0, row as f32]);
                let to = map_link_end(row + 250, 2, [225.0, row as f32 + 10.0]);
                if row % 2 == 0 { [from, to] } else { [to, from] }
            })
            .chain([[
                map_link_end(0, 1, [25.0, 0.0]),
                map_link_end(10, 1, [25.0, 10.0]),
            ]])
    };
    let count_edges =
        |edges: &[EdgeBatch]| edges.iter().map(|batch| batch.edges.len()).sum::<usize>();
    let bundle_links = budget(Density::High).bundle_links;
    assert_eq!(bundle_links, 20);
    let (edges, cables) = map_edges(
        links(),
        EDGE_BUNDLE_ZOOM * 0.8,
        None,
        1_000,
        bundle_links,
        &theme,
        region,
    );
    assert!(edges.is_empty());
    let mut expected = vec![bundle_links; 12];
    expected.push(10);
    assert_eq!(
        cables.iter().map(|cable| cable.links).collect::<Vec<_>>(),
        expected
    );
    assert!(cables.iter().all(|cable| cable.links <= bundle_links));
    assert_eq!(cables.iter().map(|cable| cable.links).sum::<usize>(), 250);
    assert_eq!(cables[0].from, [25.0, 9.5]);
    assert_eq!(cables[0].to, [225.0, 19.5]);
    assert_eq!(cables[0].tie, [125.0, 14.5]);
    assert_eq!(cables[0].fan.len(), 40);
    assert!(cables[0].width() > cables[12].width());
    let expected = 0.66 * theme.graph.link_rest_alpha / 0.32;
    assert!((cables[0].color.a - expected).abs() < 1e-5);
    assert!(cables[0].color.s > 0.0);
    assert!(cable_path(&cables[0], Point::default()).is_some());

    let zoom = (EDGE_BUNDLE_ZOOM + MAP_ZOOM) * 0.5;
    let (edges, fading) = map_edges(links(), zoom, None, 1_000, bundle_links, &theme, region);
    assert_eq!(count_edges(&edges), 251);
    assert_eq!(fading.len(), 13);
    assert!((fading[0].color.a * 2.0 - cables[0].color.a).abs() < 1e-5);

    let (edges, cables) = map_edges(links(), MAP_ZOOM, None, 1_000, bundle_links, &theme, region);
    assert_eq!(count_edges(&edges), 251);
    assert!(cables.is_empty());

    let links = links().chain([[
        map_link_end(500, 0, [5.0, 0.0]),
        map_link_end(0, 1, [25.0, 0.0]),
    ]]);
    let (edges, cables) = map_edges(
        links,
        EDGE_BUNDLE_ZOOM * 0.8,
        None,
        3,
        bundle_links,
        &theme,
        region,
    );
    assert!(edges.is_empty());
    assert_eq!(cables.len(), 3);
    for (index, cable) in cables.iter().enumerate() {
        assert_eq!(cable.links, bundle_links);
        assert_eq!(cable.from, [25.0, 9.5 + 20.0 * index as f32]);
        assert!(cable.fan.is_empty());
    }
}

#[test]
fn light_cables_carry_up_to_100_links_and_max_up_to_10() {
    let theme = crate::theme::Theme::default();
    let colors = &theme.colors;
    let region = |id| colors.folder_color(["notes", "files", "decisions"][id as usize]);
    let links = || {
        (0..250).map(|row| {
            let from = map_link_end(row, 1, [25.0, row as f32]);
            let to = map_link_end(row + 250, 2, [225.0, row as f32 + 10.0]);
            [from, to]
        })
    };
    let largest_cable = |density| {
        let bundle_links = budget(density).bundle_links;
        let (_, cables) = map_edges(
            links(),
            EDGE_BUNDLE_ZOOM * 0.8,
            None,
            1_000,
            bundle_links,
            &theme,
            region,
        );
        assert!(cables.iter().all(|cable| cable.links <= bundle_links));
        cables.iter().map(|cable| cable.links).max()
    };
    assert_eq!(largest_cable(Density::Light), Some(100));
    assert_eq!(largest_cable(Density::Max), Some(10));
}

#[test]
fn moving_map_dots_preserves_members_of_each_cable() {
    let theme = crate::theme::Theme::default();
    let colors = &theme.colors;
    let cables = |offset: f32| {
        let links = (0..41).rev().map(|node| {
            // Move neighbours on either side of a chunk boundary past each other.
            let y = node as f32 + if node % 2 == 0 { -offset } else { offset };
            [
                map_link_end(node, 0, [node as f32, y]),
                map_link_end(node + 41, 1, [(node + 41) as f32, y]),
            ]
        });
        map_edges(
            links,
            EDGE_BUNDLE_ZOOM,
            None,
            100,
            budget(Density::High).bundle_links,
            &theme,
            |_| colors.muted,
        )
        .1
    };
    let members = |cables: &[CableDraw]| {
        cables
            .iter()
            .map(|cable| {
                cable
                    .fan
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|[first, second]| [first.from[0] as usize, second.to[0] as usize])
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    let before = cables(0.0);
    let after = cables(0.75);
    assert_eq!(members(&before)[0].len(), 20);
    assert_eq!(members(&before), members(&after));
    assert_ne!(before[2].from, after[2].from);
}

#[test]
fn a_map_cable_crossing_the_view_survives_panning_its_end_off_screen() {
    let theme = crate::theme::Theme::default();
    let notes = map_notes(300, &MAP_FOLDERS);
    let level = map_level_of(&notes);
    let mut dots = level.regions.iter().filter_map(|r| r.dots.first());
    let from = dots.next().unwrap().node;
    let to = dots.next().unwrap().node;
    let edges = [(from, to)];
    let mut view = map_view(&level, 1.0);
    let [width, height] = view.camera.viewport;
    view.camera.zoom = view.camera.zoom.min(EDGE_BUNDLE_ZOOM);
    let mut positions = vec![[0.0; 2]; notes.len()];
    positions[from] = view.camera.to_world([12.0, height * 0.5]);
    positions[to] = view.camera.to_world([width * 0.75, height * 0.5]);
    view.positions = &positions;
    view.edges = &edges;
    let budget = budget(Density::High);

    let before = build_map_scene(&level, &view, None, &theme, &budget);
    view.camera.pan_by([-48.0, 0.0]);
    let after = build_map_scene(&level, &view, None, &theme, &budget);
    assert_eq!(before.cables.len(), 1);
    assert_eq!(after.cables.len(), 1);
    assert!(before.cables[0].from[0] > 0.0);
    assert!(after.cables[0].from[0] < 0.0 && after.cables[0].to[0] > 0.0);
    assert_eq!(before.cables[0].color, after.cables[0].color);
    let path = cable_path(&after.cables[0], Point::default()).unwrap();
    let mask = ContentMask {
        bounds: Bounds {
            origin: Point::default(),
            size: size(px(width), px(height)),
        },
    };
    assert!(gpui::PaintedPath::new(path, 1.0, mask, after.cables[0].color.into()).tile_count() > 0);
}

#[test]
fn the_map_level_draws_lands_and_region_names_but_no_note_names() {
    let theme = crate::theme::Theme::default();
    let notes = synthetic_notes(300, 4);
    let mut graph = placed(&notes);
    attach_map(&mut graph);
    let regions = regions_with_notes(graph.map_level.as_ref().unwrap());
    assert!(regions >= 2);
    // Zoomed out: the Map level.
    graph
        .camera
        .zoom_at([600.0, 400.0], MAP_ZOOM * 0.5 / graph.camera.zoom);
    settle_camera(&mut graph);
    assert_eq!(graph.level(), Level::Map);
    // A note hover left over from the Region level names nothing here.
    graph.hover = Some(0);
    let scene = build_scene(&graph, Some(0), &theme, &budget(Density::High));
    let ids = graph.map_level.as_ref().unwrap().regions.len();
    let with_notes = scene.lands.iter().filter(|l| usize::from(l.region) < ids);
    assert_eq!(with_notes.count(), regions);
    assert!(scene.labels.is_empty(), "note names at the Map level");
    assert!(scene.halos.is_empty() && scene.folders.is_empty());
    assert!(!scene.region_labels.is_empty());
    assert!(!scene.nodes.is_empty());
    assert!(scene.lands.iter().all(|land| {
        land.fill
            .is_some_and(|f| f.a <= theme.graph.land_fill_alpha + 1e-6)
            && land.stroke.is_some()
    }));
    graph.hover = None;

    // The pointer over a region's core hovers that region, not a note.
    let level = graph.map_level.clone().unwrap();
    let id = level.by_weight()[0];
    let core = level.map.regions[id as usize].core;
    let at = graph.to_screen(core);
    assert!(graph.hover_at(at));
    assert_eq!((graph.hover, graph.hover_region), (None, Some(id)));
    let scene = build_scene(&graph, None, &theme, &budget(Density::High));
    let hovered = scene.lands.iter().find(|land| land.region == id).unwrap();
    assert!(hovered.fill.is_some());
    assert!(hovered.stroke.is_some_and(|s| s.a > LAND_COAST_ALPHA));

    // Zoomed in on a continent: the Region level, note by note, as before.
    graph.camera.zoom_at(at, 2.0 / graph.camera.zoom);
    settle_camera(&mut graph);
    assert_eq!(graph.level(), Level::Region);
    graph.hover_region = None;
    let scene = build_scene(&graph, None, &theme, &budget(Density::High));
    assert!(scene.lands.is_empty() && scene.region_labels.is_empty());
    assert!(!scene.nodes.is_empty() && !scene.labels.is_empty());
}

#[test]
fn map_lands_match_the_regions_with_notes() {
    let theme = crate::theme::Theme::default();
    let notes = map_notes(1_000, &MAP_FOLDERS);
    let level = map_level_of(&notes);
    let scene = build_map_scene(
        &level,
        &map_view(&level, 1.0),
        None,
        &theme,
        &budget(Density::High),
    );
    // The empty continents come after the regions.
    let lands: Vec<_> = (scene.lands.iter())
        .filter(|land| usize::from(land.region) < level.regions.len())
        .collect();
    assert_eq!(lands.len(), regions_with_notes(&level));
    assert_eq!(lands.len(), MAP_FOLDERS.len());
    assert!(scene.labels.is_empty());
    for land in lands {
        assert!(!land.contours.is_empty());
        assert!(
            land.fill
                .is_some_and(|f| f.a <= theme.graph.land_fill_alpha + 1e-6)
        );
        let stroke = land.stroke.expect("coastline stroke");
        let folder = theme
            .colors
            .folder_color(&level.map.regions[land.region as usize].name);
        assert_eq!(stroke.rgb_u32(), folder.rgb_u32());
        assert!(land.width >= theme.graph.land_border);
    }
}

#[test]
fn region_names_never_overlap() {
    let theme = crate::theme::Theme::default();
    let mut folders: Vec<&'static str> = memory::FOLDERS.to_vec();
    folders.extend(["archive", "drafts", "zettel"]);
    let level = map_level_of(&map_notes(2_000, &folders));
    let mut fewest = usize::MAX;
    for shrink in [1.6, 1.0, 0.5, 0.25, 0.1] {
        let scene = build_map_scene(
            &level,
            &map_view(&level, shrink),
            None,
            &theme,
            &budget(Density::High),
        );
        let boxes: Vec<[f32; 4]> = scene.region_labels.iter().map(label_box).collect();
        for (i, a) in boxes.iter().enumerate() {
            for b in &boxes[i + 1..] {
                let apart = a[2] <= b[0] || b[2] <= a[0] || a[3] <= b[1] || b[3] <= a[1];
                assert!(apart, "region names overlap at {shrink}: {a:?} {b:?}");
            }
        }
        fewest = fewest.min(boxes.len());
    }
    // Far out the names collide, and the collision test drops some.
    assert!(fewest < folders.len(), "no name was dropped");
    assert!(fewest >= 1, "the heaviest region always has its name");
}

#[test]
fn hovering_a_region_dims_the_other_lands() {
    let theme = crate::theme::Theme::default();
    let level = map_level_of(&map_notes(1_200, &MAP_FOLDERS));
    let view = map_view(&level, 1.0);
    let high = budget(Density::High);
    let calm = build_map_scene(&level, &view, None, &theme, &high);
    let k = level.by_weight()[2];
    let lit = build_map_scene(&level, &view, Some(k), &theme, &high);
    assert_eq!(calm.lands.len(), lit.lands.len());
    for (before, after) in calm.lands.iter().zip(&lit.lands) {
        assert_eq!(before.region, after.region);
        if after.region == k {
            assert!(after.fill.is_some());
            assert!(after.stroke.unwrap().a > before.stroke.unwrap().a);
        } else {
            assert!(after.fill.unwrap().a < before.fill.unwrap().a);
            assert!(
                after.stroke.unwrap().a < before.stroke.unwrap().a,
                "region {} not dimmed",
                after.region
            );
        }
    }
}

#[test]
fn map_dot_count_does_not_grow_with_the_vault() {
    let theme = crate::theme::Theme::default();
    let high = budget(Density::High);
    let count = |n: usize| {
        let level = map_level_of(&map_notes(n, &MAP_FOLDERS));
        build_map_scene(&level, &map_view(&level, 1.0), None, &theme, &high)
            .nodes
            .len()
    };
    // A 1k-note vault shows all its dots; huge vaults stay bounded by the screen-cell budget.
    let small = count(1_000);
    assert_eq!(small, 1_000);
    let huge = count(100_000);
    assert!(huge > 0 && huge <= high.point_cells as usize);
}

#[test]
fn a_crowded_map_bins_its_dots() {
    let theme = crate::theme::Theme::default();
    let level = map_level_of(&map_notes(6_000, &MAP_FOLDERS));
    let tight = Budget {
        point_limit: 500,
        point_cells: 300.0,
        ..budget(Density::Max)
    };
    let scene = build_map_scene(&level, &map_view(&level, 1.0), None, &theme, &tight);
    assert!(!scene.nodes.is_empty());
    assert!(scene.nodes.len() < MAP_FOLDERS.len() * tight.map_dots_per_region);
    assert!(scene.nodes.len() as f32 <= tight.point_cells * 1.2);
    assert!(scene.nodes.iter().all(|node| node.ring_width == 0.0));
}

/// The platform's text shaper (cosmic-text on Linux) and a UI font, as the paint uses them,
/// for timing label shaping without a window. `None` when no font can be resolved.

#[test]
fn large_region_renders_subregion_lands_hover_and_drills_in_on_click() {
    let theme = crate::theme::Theme::default();
    let high = budget(Density::High);
    let n_large = crate::state::graph_map::SUBREGION_MIN + 20;
    let clusters = 6usize;
    let per_cluster = n_large / clusters;
    let mut notes = Vec::with_capacity(n_large + 2);
    for i in 0..n_large {
        let c = (i / per_cluster).min(clusters - 1);
        let head = c * per_cluster;
        let body = if i > head {
            format!("[[files/n{head}]] [[files/n{}]]", i - 1)
        } else if c > 0 {
            format!("[[files/n{}]] [[decisions/d0]]", (c - 1) * per_cluster)
        } else {
            "[[decisions/d0]]".to_owned()
        };
        notes.push(MemoryNote {
            path: format!("files/n{i}.md"),
            note: Note::parse(&format!("---\nsummary: item {i}\n---\n{body}\n")),
            state: Staleness::Fresh,
        });
    }
    notes.push(MemoryNote {
        path: "decisions/d0.md".into(),
        note: Note::parse("---\nsummary: root decision\n---\n"),
        state: Staleness::Fresh,
    });

    let mut graph = placed(&notes);
    caught_up(&mut graph);
    attach_map(&mut graph);

    let files_id = graph.map().unwrap().region("files").unwrap();
    assert!(graph.open_region(files_id));
    settle_camera(&mut graph);
    assert!(graph.is_subregion_map());

    // Inside the large region (`sub: None`): renders nested sub-region lands and labels,
    // no per-note edges or note labels.
    let sub_map = graph.region().unwrap().sub_map.clone().unwrap();
    assert!(sub_map.regions.len() >= 2, "expected multiple sub-regions");
    let scene = build_scene(&graph, None, &theme, &high);
    assert_eq!(scene.lands.len(), sub_map.regions.len());
    assert!(!scene.region_labels.is_empty());
    assert!(scene.labels.is_empty());

    // Hovering a sub-region highlights it with a stroke and dims other sub-regions.
    let target_sub = 0u8;
    let core = sub_map.regions[target_sub as usize].core;
    let screen_core = graph.to_screen(core);
    assert!(graph.hover_at(screen_core));
    assert_eq!((graph.hover, graph.hover_region), (None, Some(target_sub)));
    let hovered_scene = build_scene(&graph, None, &theme, &high);
    let hovered_land = hovered_scene
        .lands
        .iter()
        .find(|l| l.region == target_sub)
        .expect("hovered sub-region land drawn");
    assert!(hovered_land.fill.is_some());
    assert!(hovered_land.stroke.unwrap().a > LAND_COAST_ALPHA);
    for other in hovered_scene
        .lands
        .iter()
        .filter(|l| l.region != target_sub)
    {
        assert!(other.fill.unwrap().a <= theme.graph.land_fill_alpha + 1e-6);
        let calm_other = scene
            .lands
            .iter()
            .find(|l| l.region == other.region)
            .unwrap();
        assert!(other.stroke.unwrap().a < calm_other.stroke.unwrap().a);
    }

    // Clicking the sub-region drills into `sub: Some(target_sub)` and switches to note view.
    assert!(graph.click_map(screen_core));
    assert_eq!(graph.region().unwrap().sub, Some(target_sub));
    assert!(!graph.is_subregion_map());
    let sub_scene = build_scene(&graph, None, &theme, &high);
    assert!(sub_scene.lands.is_empty());
    assert!(sub_scene.region_labels.is_empty());
    assert!(!sub_scene.nodes.is_empty());
}

use super::*;

/// A curved link's bow, as a share of its length.
pub(super) const LINK_BOW: f32 = 0.12;
/// A bow that leaves the straight line by less than this many pixels is not drawn.
const MIN_BOW_SAG: f32 = 1.0;

/// The bow of a curved link `length` pixels long. Its middle leaves the straight line by half the
/// control point's offset; when that is too little to see, as for most links once zoomed out, the
/// link is drawn straight (four lines to tessellate instead of two curves), with the same taper.
pub(super) fn link_bow(length: f32) -> f32 {
    if length * LINK_BOW * 0.5 < MIN_BOW_SAG {
        0.0
    } else {
        LINK_BOW
    }
}

/// Lays out one frame: culls off-screen content, picks level of detail and colours for hover and
/// selection. Pure, so tests can measure its cost, which follows what is on screen, not the whole
/// graph: big graphs find visible nodes via the position grid and links via each node's list; a
/// crowded view turns into binned points with bounded links and labels.
#[cfg(test)]
pub(in crate::views) fn build_scene(
    graph: &GraphState,
    selected: Option<usize>,
    theme: &crate::theme::Theme,
    budget: &Budget,
) -> Scene {
    build_scene_on(
        &SceneBase::new(graph, theme),
        graph,
        selected,
        theme,
        budget,
    )
}

/// [`build_scene`] on a base made for the same graph, selection, theme and budget.
pub(super) fn build_scene_on(
    shared: &SceneBase,
    graph: &GraphState,
    selected: Option<usize>,
    theme: &crate::theme::Theme,
    budget: &Budget,
) -> Scene {
    let c = &theme.colors;
    let s = &theme.sizes;
    let positions = graph.positions();
    let n = graph.len();
    if positions.len() != n || n == 0 {
        return Scene::default();
    }
    if graph.is_subregion_map()
        && let Some(level) = graph.sub_level()
    {
        let view = MapView {
            camera: graph.camera,
            lens: graph.lens,
            positions: if level.built_for.0 == graph.build_id() {
                positions
            } else {
                &[]
            },
            edges: &graph.edges,
        };
        let colors = shared.region_colors(level, theme);
        let rings = &mut shared.rings.borrow_mut();
        return map_scene(
            level,
            &colors,
            &view,
            graph.hover_region,
            theme,
            budget,
            rings,
        );
    }
    if graph.level() == Level::Map
        && let Some(level) = &graph.map_level
    {
        let view = MapView {
            camera: graph.camera,
            lens: graph.lens,
            // A Map level left from the previous layout (until the view builds the new one)
            // numbers its notes differently: it keeps its own spawn points.
            positions: if level.built_for.0 == graph.build_id() {
                positions
            } else {
                &[]
            },
            edges: &graph.edges,
        };
        let colors = shared.region_colors(level, theme);
        let rings = &mut shared.rings.borrow_mut();
        return map_scene(
            level,
            &colors,
            &view,
            graph.hover_region,
            theme,
            budget,
            rings,
        );
    }
    let camera = graph.camera;
    let zoom = camera.zoom;
    let size = camera.viewport;
    let lens = graph.lens;
    // The held node sits under the pointer now, not one physics tick later.
    let held = match graph.drag {
        Drag::Node {
            node, grab, last, ..
        } if node < n => {
            // The grab is in world units: add it before the lens, not after.
            let pointer = lens.inverse(size, last);
            Some((
                node,
                lens.forward(
                    size,
                    [pointer[0] + grab[0] * zoom, pointer[1] + grab[1] * zoom],
                ),
            ))
        }
        _ => None,
    };
    let at = |index: usize| -> Vec2 {
        match held {
            Some((node, point)) if node == index => point,
            _ => graph.to_screen(positions[index]),
        }
    };
    // Importance rank, 0 first; `heft` flips it so that bigger sorts first.
    let heft = |index: usize| u32::MAX - graph.importance.rank_of(index);
    let radius = |index: usize| graph.radius(index);
    let inside = |p: Vec2, margin: f32| {
        p[0] >= -margin && p[1] >= -margin && p[0] <= size[0] + margin && p[1] <= size[1] + margin
    };

    // A crowded view of a big graph draws clusters (point mode): the grid says how crowded
    // without looking at the nodes.
    let reach = graph.max_radius() + 2.0;
    // The lens keeps the corners and pulls the middle out, so the world's box is that of the
    // corners seen back through it.
    let corners = [
        [-reach, -reach],
        [size[0] + reach, -reach],
        [-reach, size[1] + reach],
        [size[0] + reach, size[1] + reach],
    ]
    .map(|corner| graph.to_world(corner));
    let lo = [
        corners.iter().fold(f32::MAX, |m, c| m.min(c[0])),
        corners.iter().fold(f32::MAX, |m, c| m.min(c[1])),
    ];
    let hi = [
        corners.iter().fold(f32::MIN, |m, c| m.max(c[0])),
        corners.iter().fold(f32::MIN, |m, c| m.max(c[1])),
    ];
    let indexed = graph.space.indexed();
    let detail_limit = budget.point_limit.min(budget.max_nodes);
    let points = n > detail_limit
        && graph.space.count_near(lo, hi).unwrap_or_else(|| {
            (0..n)
                .filter(|&i| graph.is_visible(i) && inside(at(i), radius(i) + 2.0))
                .take(detail_limit.saturating_add(1))
                .count()
        }) > detail_limit;
    let hover = graph.hover;

    // The nodes drawn one by one: every one on screen (in index order for small graphs, in
    // grid order for big ones, with a mask to ask about any node), or in point mode only the
    // hovered neighbourhood and the selected note.
    let mut visible: Vec<usize> = Vec::new();
    let mut mask = vec![false; if indexed && !points { n } else { 0 }];
    {
        let mut consider = |index: usize| {
            if visible.len() >= detail_limit
                || index >= n
                || !graph.is_visible(index)
                || !inside(at(index), radius(index) + 2.0)
            {
                return;
            }
            if let Some(seen) = mask.get_mut(index) {
                if *seen {
                    return;
                }
                *seen = true;
            } else if points && visible.contains(&index) {
                return;
            }
            visible.push(index);
        };
        if points {
            hover.into_iter().for_each(&mut consider);
            selected.into_iter().for_each(&mut consider);
            if let Some(hover) = hover {
                for &next in graph
                    .neighbours
                    .get(hover)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
                {
                    consider(next);
                }
            }
        } else if graph.space.near(lo, hi, &mut consider).is_none() {
            (0..n).for_each(consider);
        } else if let Some((node, _)) = held {
            consider(node);
        }
    }
    let shown = |index: usize| mask.get(index).copied().unwrap_or(false);
    let visible_count = visible.len();
    // Curves only once zoomed in; `curved_edge_limit` then says how many edges (in drawing
    // order: lit first, then by importance) are curved.
    let curve_ok = !points && zoom >= 0.2;
    // Every link and node asks for its land's colour: they are worked out once per base (see
    // `SceneBase`).
    let color = |index: usize| {
        let info = &graph.info[index];
        (shared.lands.get(info.land).copied()).unwrap_or_else(|| c.folder_color(&info.folder))
    };
    let base = theme.backdrop(c.base);

    // Folder halos and names, from where each folder's notes are (kept per physics frame).
    // In steps, so the shaped folder names are reused while zooming.
    let folder_alpha = (((2.2 - zoom) / 1.4).clamp(0.0, 1.0) * 16.0).round() / 16.0 * 0.9;
    let mut halos = Vec::new();
    let mut folders = Vec::new();
    for (group, &(world, rms, count)) in graph.space.groups.iter().enumerate() {
        if count == 0 {
            continue;
        }
        let flat = camera.to_screen(world);
        let center = lens.forward(size, flat);
        let magnify = lens.scale(size, flat);
        let rms = rms * zoom * magnify;
        let reach = rms * 1.25 + 24.0 * zoom.min(1.5) * magnify;
        if !inside(center, reach) {
            continue;
        }
        halos.push(Halo {
            at: center,
            radius: reach,
            color: c.raised.alpha(0.55),
        });
        if folder_alpha > 0.01 {
            folders.push(LabelDraw {
                text: graph.lands.group_name(group),
                at: [center[0], center[1] - rms - s.text_title * 2.0],
                color: c.muted.fade(folder_alpha),
                size: s.text_title,
                bold: true,
                backing: None,
            });
        }
    }

    // The links worth a look: every one in a small graph, else those touching a visible
    // node, each once; in point mode only the hovered node's (the rest go cluster to cluster).
    let mut candidates: Vec<usize> = Vec::new();
    if points {
        if let Some(hover) = hover {
            let own = graph.incident.get(hover).map(Vec::as_slice).unwrap_or(&[]);
            candidates.extend(own.iter().map(|&edge| edge as usize));
        }
    } else if indexed {
        for &node in &visible {
            for &edge in graph.incident.get(node).map(Vec::as_slice).unwrap_or(&[]) {
                let (from, to) = graph.edges[edge as usize];
                let other = if from == node { to } else { from };
                if from == node || !shown(other) {
                    candidates.push(edge as usize);
                }
            }
        }
    } else {
        candidates.extend(0..graph.edges.len());
    }

    // Point mode: the cluster level whose cells are about `Budget::point_cells` to the screen, and the
    // clusters on screen (in cluster order, so a binary search finds them).
    let mut clusters = None;
    let mut shown_clusters: Vec<usize> = Vec::new();
    if points {
        let cell = (size[0] * size[1] / budget.point_cells).sqrt().max(3.0);
        let level = (cell / zoom).log2().ceil() as i32;
        let level_clusters = graph.clusters(level);
        level_clusters.near(lo, hi, |cluster| shown_clusters.push(cluster));
        // Partial cells along the viewport boundary can exceed the target.
        let cap = budget.point_cells as usize;
        if shown_clusters.len() > cap {
            shown_clusters.select_nth_unstable_by_key(cap, |&id| {
                (graph.importance.rank_of(level_clusters.points[id].best), id)
            });
            shown_clusters.truncate(cap);
            shown_clusters.sort_unstable();
        }
        clusters = Some((level_clusters, 2f32.powi(level) * zoom));
    }

    // Links, dimmed under a hover except the hovered node's own, which are drawn last.
    let (mut dim, mut normal, mut lit) = (Vec::new(), Vec::new(), Vec::new());
    let on_screen = |a: Vec2, b: Vec2| {
        let length = ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2)).sqrt();
        let margin = length * 0.15 + 4.0;
        !(a[0].max(b[0]) < -margin
            || a[1].max(b[1]) < -margin
            || a[0].min(b[0]) > size[0] + margin
            || a[1].min(b[1]) > size[1] + margin)
    };
    let mut add_link =
        |from: usize, a: Vec2, b: Vec2, touches: bool, ghostly: bool, curved: bool| {
            // A link is as thick as the lens makes things where it is: `a` and `b` are already
            // through the lens, so look at where its middle was before.
            let middle = lens.inverse(size, [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5]);
            let width = (1.1 * zoom * lens.scale(size, middle)).clamp(0.6, 3.2);
            let shape = EdgeShape {
                from: a,
                to: b,
                start_width: if curved { width * 1.7 } else { width },
                end_width: if curved { width * 0.45 } else { width },
                bow: if curved {
                    link_bow((b[0] - a[0]).hypot(b[1] - a[1]))
                } else {
                    0.0
                },
            };
            if touches {
                push_edge(
                    &mut lit,
                    color(from).alpha(theme.graph.link_lit_alpha),
                    shape,
                );
            } else if hover.is_some() {
                push_edge(
                    &mut dim,
                    c.line_soft.alpha(theme.graph.link_dim_alpha),
                    shape,
                );
            } else if ghostly {
                push_edge(
                    &mut normal,
                    color(from).alpha(theme.graph.link_rest_alpha * GHOST_ALPHA),
                    shape,
                );
            } else {
                push_edge(
                    &mut normal,
                    color(from).alpha(theme.graph.link_rest_alpha),
                    shape,
                );
            }
        };
    // The region's links, at most `budget.edge_limit`: those touching the hovered or the
    // selected note first, then the most important endpoints; the faintest are dropped.
    // `pending` holds (lit, importance, edge, from, to) for the ones on screen.
    let mut pending: Vec<(bool, f32, usize, usize, usize)> = Vec::new();
    for edge in candidates {
        let (from, to) = graph.edges[edge];
        if !graph.is_visible(from) || !graph.is_visible(to) {
            continue;
        }
        if !on_screen(at(from), at(to)) {
            continue;
        }
        let lit = [hover, selected]
            .into_iter()
            .flatten()
            .any(|node| node == from || node == to);
        let weight = graph.importance.score_of(from) + graph.importance.score_of(to);
        pending.push((lit, weight, edge, from, to));
    }
    // Lit first, then heavier, then the lower edge index (stable across frames).
    let order = |a: &(bool, f32, usize, usize, usize), b: &(bool, f32, usize, usize, usize)| {
        b.0.cmp(&a.0).then(b.1.total_cmp(&a.1)).then(a.2.cmp(&b.2))
    };
    let limit = if points {
        budget.point_edge_limit()
    } else {
        budget.edge_limit
    };
    if limit == 0 {
        pending.clear();
    } else if pending.len() > limit {
        pending.select_nth_unstable_by(limit - 1, order);
        pending.truncate(limit);
    }
    pending.sort_unstable_by(order);
    let mut drawn = pending.len();
    let mut curved_drawn = 0;
    for (_, _, _, from, to) in pending {
        let (a, b) = (at(from), at(to));
        let length = ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2)).sqrt();
        let curved = curve_ok && curved_drawn < budget.curved_edge_limit;
        if !curved && length < 1.5 {
            continue;
        }
        curved_drawn += usize::from(curved);
        let touches = hover.is_some_and(|hover| hover == from || hover == to);
        let ghostly = graph.is_ghost(from) || graph.is_ghost(to);
        add_link(from, a, b, touches, ghostly, curved);
    }
    if let Some((clusters, _)) = &clusters {
        'links: for &cluster in &shown_clusters {
            for &(other, node) in clusters.links(cluster) {
                let other = other as usize;
                if cluster < other || shown_clusters.binary_search(&other).is_err() {
                    if drawn >= limit {
                        break 'links;
                    }
                    drawn += 1;
                    let a = graph.to_screen(clusters.points[cluster].at);
                    let b = graph.to_screen(clusters.points[other].at);
                    if on_screen(a, b) && ((b[0] - a[0]).hypot(b[1] - a[1])) >= 1.5 {
                        add_link(node as usize, a, b, false, false, false);
                    }
                }
            }
        }
    }
    let mut edges = dim;
    edges.append(&mut normal);
    edges.append(&mut lit);

    // One node drawn in full: ring, glow and shadow as the view allows.
    let shadows = !points && budget.shadows && visible_count <= budget.shadow_limit;
    let full_node = |index: usize| -> NodeDraw {
        let info = &graph.info[index];
        let dimmed = hover.is_some() && !graph.lit(index);
        let hovered = hover == Some(index);
        let ghost = graph.is_ghost(index);
        let mut fill = color(index);
        if info.faded {
            fill = fill.fade(theme.opacity.missing);
        }
        if dimmed {
            fill = fill.fade(0.22);
        }
        if ghost {
            // A note of another region, linked from this one: held off the coast, quiet.
            fill = fill.fade(GHOST_ALPHA);
            let r = radius(index);
            return NodeDraw {
                at: at(index),
                radius: r,
                fill,
                ring: base,
                ring_width: (r * 0.16).clamp(0.6, 1.4),
                glow: None,
                shadow: None,
            };
        }
        let chosen = selected == Some(index);
        let r = radius(index) * if hovered { 1.25 } else { 1.0 };
        let recent = graph.recent.get(index).copied().unwrap_or(false);
        NodeDraw {
            at: at(index),
            radius: r,
            fill: if info.thick { fill.fade(0.45) } else { fill },
            ring: if chosen {
                c.accent
            } else if info.thick {
                fill
            } else if info.rebuild {
                c.muted
            } else {
                base
            },
            ring_width: if chosen || info.thick {
                (r * 0.28).clamp(1.2, 3.0)
            } else if info.rebuild {
                (r * 0.20).clamp(1.0, 1.8)
            } else {
                (r * 0.16).clamp(0.6, 1.4)
            },
            glow: if hovered {
                Some(color(index).alpha(0.75))
            } else if recent && !dimmed && shadows {
                Some(color(index).alpha(0.45))
            } else {
                None
            },
            shadow: (shadows && !dimmed && r > 2.5).then_some(c.shadow),
        }
    };

    // Nodes back to front: dimmed first, then by importance, so the important and the lit ones
    // sit on top. The index breaks ties, so big graphs (visible in grid order) draw the same
    // every frame.
    // Ghosts go first, under the region's own notes.
    let key = |index: usize| {
        (
            !graph.is_ghost(index),
            graph.lit(index),
            hover == Some(index),
            heft(index),
            index,
        )
    };
    let mut nodes = Vec::new();
    if let Some((clusters, cell)) = &clusters {
        let mut order = shown_clusters.clone();
        order.sort_by_key(|&cluster| (heft(clusters.points[cluster].best), cluster));
        nodes.reserve(order.len() + visible.len());
        for cluster in order {
            let point = clusters.points[cluster];
            let mut fill = color(point.best);
            if graph.info[point.best].faded {
                fill = fill.fade(theme.opacity.missing);
            }
            if hover.is_some() {
                fill = fill.fade(0.22);
            }
            nodes.push(NodeDraw {
                at: graph.to_screen(point.at),
                radius: radius(point.best).min(cell * 0.6).max(1.6),
                fill,
                ring: base,
                ring_width: 0.0,
                glow: None,
                shadow: None,
            });
        }
    }
    // In point mode `visible` is only the hovered neighbourhood and the selected note, which
    // keep their full look on top.
    let mut order = visible.clone();
    order.sort_by_key(|&index| key(index));
    nodes.reserve(order.len());
    nodes.extend(order.into_iter().map(full_node));

    // Labels: at most `budget.label_limit`, by priority (hovered, its neighbours, the selected note,
    // then links), fading in with zoom (hubs first) and out at the end of the budget.
    let label_size = (s.text_small * zoom.powf(0.2).clamp(0.9, 1.25) / LABEL_SIZE_STEP).round()
        * LABEL_SIZE_STEP;
    let first_label_zoom = LABEL_ZOOM - 0.1 - LABEL_FADE;
    let all_labels = zoom > first_label_zoom;
    // In point mode the best linked note of each cluster on screen may get a label too.
    let mut pool = visible;
    if let Some((clusters, _)) = &clusters
        && all_labels
    {
        pool.extend(
            shown_clusters
                .iter()
                .map(|&cluster| clusters.points[cluster].best),
        );
        pool.sort_unstable();
        pool.dedup();
        pool.retain(|&index| inside(at(index), radius(index) + 2.0));
    }
    // (class, links, tie break, node); higher sorts first.
    let mut picks: Vec<(u8, u32, usize, usize)> = pool
        .iter()
        .copied()
        .filter_map(|index| {
            let hovered = hover == Some(index);
            let lit = hovered || graph.lit(index);
            let chosen = selected == Some(index);
            // A ghost is named only when the hovered note links to it.
            if !(lit || chosen || all_labels) || (graph.is_ghost(index) && !lit) {
                return None;
            }
            let class = 4 * u8::from(hovered) + 2 * u8::from(lit) + u8::from(chosen);
            Some((class, heft(index), usize::MAX - index, index))
        })
        .collect();
    let candidates = picks.len();
    if budget.label_limit == 0 {
        picks.clear();
    } else if picks.len() > budget.label_limit {
        picks.select_nth_unstable_by(budget.label_limit - 1, |a, b| b.cmp(a));
        picks.truncate(budget.label_limit);
    }
    picks.sort_unstable_by(|a, b| b.cmp(a));
    let focused = picks.partition_point(|pick| pick.0 > 0);
    let plain = (picks.len() - focused).max(1) as f32;
    let note_label = |rank: usize| {
        let (class, _, _, index) = picks[rank];
        let lit_here = class >= 2;
        let mut alpha = 1.0;
        if class == 0 {
            let q = (rank - focused) as f32 / plain;
            let start = LABEL_ZOOM - 0.1 - LABEL_FADE * (1.0 - q);
            alpha *= ((zoom - start) / 0.1).clamp(0.0, 1.0);
            if candidates > budget.label_limit {
                alpha *= ((budget.label_limit - rank) as f32 / 40.0).clamp(0.0, 1.0);
            }
            // A few steps of fade, so shaped lines are reused while it changes.
            alpha = (alpha * 8.0).round() / 8.0;
            if alpha <= 0.0 {
                return None;
            }
        }
        let info = &graph.info[index];
        let hovered = hover == Some(index);
        let quiet = hover.is_some() && !lit_here;
        let p = at(index);
        let text: SharedString = if hovered {
            let hidden = hidden_neighbors(index, &graph.neighbours, &graph.visible_mask);
            if hidden > 0 {
                format!("{} (+{hidden} hidden)", info.title).into()
            } else {
                info.title.clone()
            }
        } else {
            info.stem.clone()
        };
        Some(LabelDraw {
            text,
            at: [
                p[0],
                p[1] + radius(index) * if hovered { 1.25 } else { 1.0 } + 3.0,
            ],
            color: if quiet {
                c.faint.fade(0.4 * alpha)
            } else {
                c.text.fade(alpha)
            },
            size: label_size,
            bold: hovered,
            backing: (!quiet).then_some(base.alpha(0.72 * alpha)),
        })
    };
    let mut placed = Vec::with_capacity(picks.len() + folders.len());
    let mut labels = Vec::with_capacity(picks.len());
    // Focused notes get first choice of space, then folder names, then ordinary note names.
    labels.extend(
        (0..focused)
            .filter_map(note_label)
            .filter(|label| place_label(&mut placed, label)),
    );
    folders.retain(|label| place_label(&mut placed, label));
    labels.extend(
        (focused..picks.len())
            .filter_map(note_label)
            .filter(|label| place_label(&mut placed, label)),
    );
    labels.reverse();

    Scene {
        halos,
        folders,
        edges,
        nodes,
        labels,
        ..Scene::default()
    }
}

/// The estimated `[left, top, right, bottom]` of the text and its backing. Allow a full em
/// per character so wide letters and fallback glyphs have room.
pub(super) fn label_box(label: &LabelDraw) -> [f32; 4] {
    let pad = label
        .backing
        .map_or(0.0, |_| label.size * LABEL_BACKING_PAD);
    let width = label.text.chars().count() as f32 * label.size * LABEL_CHAR_WIDTH;
    let half_width = width * 0.5 + pad;
    [
        label.at[0] - half_width,
        label.at[1],
        label.at[0] + half_width,
        label.at[1] + label.size * LABEL_LINE_HEIGHT,
    ]
}

pub(super) fn place_label(placed: &mut Vec<[f32; 4]>, label: &LabelDraw) -> bool {
    let b = label_box(label);
    let clear = placed.iter().all(|p| {
        b[2] + LABEL_GAP <= p[0]
            || p[2] + LABEL_GAP <= b[0]
            || b[3] + LABEL_GAP <= p[1]
            || p[3] + LABEL_GAP <= b[1]
    });
    if clear {
        placed.push(b);
    }
    clear
}

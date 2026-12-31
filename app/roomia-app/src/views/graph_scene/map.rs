use super::*;

/// Coastline alpha when calm and when hovered, plus the faint hover tint.
pub(super) const LAND_COAST_ALPHA: f32 = 0.85;
/// The other lands' coastline alpha while one is hovered, kept readable.
const LAND_DIM_COAST_ALPHA: f32 = 0.5;
const LAND_HOVER_COAST_ALPHA: f32 = 0.95;
const LAND_HOVER_TINT: f32 = 0.10;
/// The other lands' coast and dot alpha while one is hovered.
const LAND_DIM: f32 = 0.4;
/// Coast strength of a sparse room's lands with no note.
const LAND_EMPTY_COAST: f32 = 0.6;
/// Largest name, in pixels, of a sparse room's smallest lands.
const SPARSE_LAND_NAME: f32 = 16.0;
/// How much border and region names grow when zoomed out past the Map level, at most.
const MAP_ZOOM_BOOST: f32 = 2.0;

/// Scale for border and names: 1 at the Map level's zoom, up to `MAP_ZOOM_BOOST` far out.
fn map_zoom_boost(zoom: f32) -> f32 {
    (MAP_ZOOM / zoom.max(f32::EPSILON)).clamp(1.0, MAP_ZOOM_BOOST)
}
/// Region name size per pixel of the square root of its area on screen, and its limits as
/// multiples of the small text size.
const REGION_LABEL_SCALE: f32 = 0.075;
const REGION_LABEL_SIZES: (f32, f32) = (1.0, 2.6);

/// How the Map level is seen: the graph's camera and lens, and where the notes are. The map and
/// the nodes share their world units, so the camera maps both.
#[derive(Clone, Copy, Debug)]
pub(in crate::views) struct MapView<'a> {
    pub(in crate::views) camera: Camera,
    pub(in crate::views) lens: Lens,
    /// The nodes' positions; a dot is drawn on its node, so it does not jump when the zoom
    /// crosses into the Region level. Empty (or stale) falls back to the map's spawn point.
    pub(in crate::views) positions: &'a [Vec2],
    /// Graph edges `(from, to)` by node index; drawn under the dots on the full map.
    pub(in crate::views) edges: &'a [(usize, usize)],
}

#[derive(Clone, Copy)]
pub(super) struct MapDot {
    pub(super) node: usize,
    pub(super) region: u8,
    pub(super) at: Vec2,
    pub(super) in_view: bool,
}

pub(super) type MapLink = [MapDot; 2];

pub(super) fn map_edges(
    links: impl Iterator<Item = MapLink>,
    zoom: f32,
    hover: Option<u8>,
    limit: usize,
    bundle_links: usize,
    theme: &crate::theme::Theme,
    region_color: impl Fn(u8) -> Color,
) -> (Vec<EdgeBatch>, Vec<CableDraw>) {
    let mut edges = Vec::new();
    let mut cables = Vec::new();
    if limit == 0 {
        return (edges, cables);
    }
    let single_alpha = ((zoom - EDGE_BUNDLE_ZOOM) / (MAP_ZOOM - EDGE_BUNDLE_ZOOM)).clamp(0.0, 1.0);
    let bundle_alpha = 1.0 - single_alpha;
    let muted = theme.colors.muted;
    let &crate::theme::GraphTheme {
        link_rest_alpha,
        link_dim_alpha,
        link_lit_alpha,
        ..
    } = &theme.graph;
    // The Map level keeps its own look (cables and region links); the three theme alphas move it
    // in proportion to their change from the old note-level defaults (0.32, 0.08 and 0.9).
    let rest_scale = link_rest_alpha / 0.32;
    let dim_scale = link_dim_alpha / 0.08;
    let lit_scale = link_lit_alpha / 0.9;
    let mut singles = Vec::new();
    let mut single_count = 0;
    let mut pairs: BTreeMap<(u8, u8), Vec<MapLink>> = BTreeMap::new();
    for [a, b] in links {
        if bundle_alpha > 0.0 && a.region != b.region {
            let [start, end] = if a.region < b.region { [a, b] } else { [b, a] };
            pairs
                .entry((start.region, end.region))
                .or_default()
                .push([start, end]);
        }
        if single_alpha > 0.0 {
            single_count += 1;
            if a.in_view && b.in_view && singles.len() < limit {
                singles.push([a, b]);
            }
            if bundle_alpha == 0.0 && singles.len() == limit {
                break;
            }
        }
    }

    let mut groups = Vec::new();
    for (&pair, links) in &mut pairs {
        links.sort_unstable_by_key(|link| link.map(|end| end.node));
        groups.extend(links.chunks(bundle_links.max(1)).map(|group| (pair, group)));
    }
    // Keep the largest trunks first. The stable sort breaks ties by region pair, then by
    // the notes in each chunk. Panning and simulation affect neither key.
    groups.sort_by_key(|(_, group)| Reverse(group.len()));
    groups.truncate(limit);

    // Reserve singles during the cross-fade using the full link count so their appearing
    // at the viewport edge cannot evict a fan.
    let single_budget = single_count.min(limit - groups.len());
    let mut fan_budget = limit - groups.len() - single_budget;
    for [a, b] in singles.into_iter().take(single_budget) {
        let (ra, rb) = (a.region, b.region);
        let touches_hover = hover.is_some_and(|h| h == ra || h == rb);
        let (color, alpha) = match (ra == rb, touches_hover, hover.is_some()) {
            (true, true, _) => (region_color(ra), 0.42 * lit_scale),
            (true, false, true) => (region_color(ra), 0.06 * dim_scale),
            (true, false, false) => (region_color(ra), 0.22 * rest_scale),
            (false, true, _) => (muted, 0.28 * lit_scale),
            (false, false, true) => (muted, 0.03 * dim_scale),
            (false, false, false) => (muted, 0.11 * rest_scale),
        };
        push_edge(
            &mut edges,
            color.alpha(alpha * single_alpha),
            EdgeShape {
                from: a.at,
                to: b.at,
                start_width: 0.75,
                end_width: 0.75,
                bow: 0.0,
            },
        );
    }
    for ((ra, rb), group) in groups {
        let mut color = blend_region_colors(hsla(region_color(ra)), hsla(region_color(rb)));
        let alpha = match hover {
            Some(h) if h == ra || h == rb => 0.88 * lit_scale,
            Some(_) => 0.35 * dim_scale,
            None => 0.66 * rest_scale,
        };
        color.a = alpha.min(1.0) * bundle_alpha;
        let mut from = [0.0; 2];
        let mut to = [0.0; 2];
        for [a, b] in group {
            for axis in 0..2 {
                from[axis] += a.at[axis];
                to[axis] += b.at[axis];
            }
        }
        let count = group.len() as f32;
        from = from.map(|sum| sum / count);
        to = to.map(|sum| sum / count);
        let tie = [(from[0] + to[0]) * 0.5, (from[1] + to[1]) * 0.5];
        let mut fan = Vec::new();
        let strands = 2 * group.len();
        if strands <= fan_budget {
            fan_budget -= strands;
            fan.reserve(strands);
            for [a, b] in group {
                for (from, to) in [(a.at, from), (to, b.at)] {
                    fan.push(EdgeShape {
                        from,
                        to,
                        start_width: 0.55,
                        end_width: 0.55,
                        bow: 0.0,
                    });
                }
            }
        }
        cables.push(CableDraw {
            from,
            to,
            tie,
            links: group.len(),
            color,
            fan,
        });
    }
    (edges, cables)
}

fn blend_region_colors(a: gpui::Hsla, b: gpui::Hsla) -> gpui::Hsla {
    // Follow the shorter hue arc and keep some saturation even for muted region colours.
    let hue_delta = (b.h - a.h + 0.5).rem_euclid(1.0) - 0.5;
    gpui::Hsla {
        h: (a.h + hue_delta * 0.5).rem_euclid(1.0),
        s: ((a.s + b.s) * 0.5).max(0.32),
        l: (a.l + b.l) * 0.5,
        a: 1.0,
    }
}

/// The Map level's frame: every land, filled with its folder colour, the hovered one outlined
/// and the others dimmed, those with no note shown (empty or filtered out) dimmed too; each
/// region's best `map_dots_per_region` dots; and region names placed greedily by importance, the
/// lands with no note last, so none overlaps another. The overview cables and individual map
/// links connect the prepared dots.
#[cfg(test)]
pub(in crate::views) fn build_map_scene(
    level: &MapLevel,
    view: &MapView,
    hover: Option<u8>,
    theme: &crate::theme::Theme,
    budget: &Budget,
) -> Scene {
    let colors = region_colors(level, theme);
    let mut rings = LandRings::default();
    map_scene(level, &colors, view, hover, theme, budget, &mut rings)
}

/// [`build_map_scene`] with the regions' colours (by region id) already worked out, and the
/// lands' rings kept from earlier frames of this `level`.
pub(super) fn map_scene(
    level: &MapLevel,
    region_colors: &[Color],
    view: &MapView,
    hover: Option<u8>,
    theme: &crate::theme::Theme,
    budget: &Budget,
    rings: &mut LandRings,
) -> Scene {
    let c = &theme.colors;
    let s = &theme.sizes;
    let map = &level.map;
    let camera = view.camera;
    let size = camera.viewport;
    let flat = |p: Vec2| camera.to_screen(p);
    let screen = |p: Vec2| view.lens.forward(size, flat(p));
    let inside = |p: Vec2, margin: f32| {
        p[0] >= -margin && p[1] >= -margin && p[0] <= size[0] + margin && p[1] <= size[1] + margin
    };
    // The lens keeps the corners, so a box seen without it is on screen exactly when it is
    // with it.
    let box_shown = |(lo, hi): (Vec2, Vec2)| {
        let (a, b) = (flat(lo), flat(hi));
        a[0] <= size[0] && a[1] <= size[1] && b[0] >= 0.0 && b[1] >= 0.0
    };
    let base = theme.backdrop(c.base);
    let has_notes = |id: usize| level.regions.get(id).is_some_and(|r| r.notes > 0);

    // The regions by id, then the empty continents, which have no region id of their own.
    let every: Vec<_> = map.regions.iter().chain(&map.blank).collect();
    let mut lands = Vec::new();
    rings.view(camera, view.lens);
    for (id, region) in every.iter().enumerate() {
        if !box_shown(region.bbox) {
            continue;
        }
        let color =
            (region_colors.get(id).copied()).unwrap_or_else(|| c.folder_color(&region.name));
        let hovered = hover == Some(id as u8);
        // A sparse room's smallest lands keep their full fill, so they read as places.
        let (fill_strength, coast_strength) = if has_notes(id) {
            (1.0, 1.0)
        } else if region.radius == SPARSE_RADIUS {
            (1.0, LAND_EMPTY_COAST)
        } else {
            (LAND_DIM, LAND_DIM)
        };
        let fill_alpha = if hovered {
            LAND_HOVER_TINT.max(theme.graph.land_fill_alpha)
        } else if hover.is_some() {
            theme.graph.land_fill_alpha * LAND_DIM
        } else {
            theme.graph.land_fill_alpha
        };
        let fill = Some(color.alpha(fill_alpha * fill_strength));
        let coast_alpha = if hovered {
            LAND_HOVER_COAST_ALPHA
        } else if hover.is_some() {
            LAND_DIM_COAST_ALPHA
        } else {
            LAND_COAST_ALPHA
        };
        let stroke = Some(color.alpha(coast_alpha * coast_strength));
        lands.push(LandDraw {
            region: id as u8,
            contours: rings.get(id, || {
                (region.contours.iter())
                    .map(|ring| ring.iter().map(|&p| screen(p)).collect())
                    .collect()
            }),
            fill,
            stroke,
            width: theme.graph.land_border * map_zoom_boost(camera.zoom),
        });
    }

    // Dots: the prepared best of each region, best drawn last (on top).
    let zoom = camera.zoom;
    let per_region = budget.map_dots_per_region;
    let mut dots: Vec<(u32, NodeDraw)> = Vec::new();
    let max_node = if view.edges.is_empty() {
        0
    } else {
        level
            .regions
            .iter()
            .flat_map(|r| r.dots.iter().take(per_region).map(|d| d.node + 1))
            .max()
            .unwrap_or(0)
    };
    let mut dot_pos = vec![None; max_node];
    let bundle_links = zoom < MAP_ZOOM && !dot_pos.is_empty();
    for (id, notes) in level.regions.iter().enumerate() {
        let Some(region) = map.regions.get(id) else {
            continue;
        };
        let region_shown = box_shown(region.bbox);
        if notes.dots.is_empty() || (!region_shown && !bundle_links) {
            continue;
        }
        let color = region_colors[id];
        let dim = hover.is_some_and(|hovered| hovered as usize != id);
        for dot in notes.dots.iter().take(per_region) {
            let unlensed = flat(view.positions.get(dot.node).copied().unwrap_or(dot.at));
            let at = view.lens.forward(size, unlensed);
            let r = screen_radius(
                world_radius(dot.score),
                zoom * view.lens.scale(size, unlensed),
            );
            let in_view = region_shown && inside(at, r + 2.0);
            // Bundle the prepared dots even off screen. The content mask clips the finished
            // path, so a crossing survives when either end leaves.
            if let Some(slot) = dot_pos.get_mut(dot.node) {
                *slot = Some(MapDot {
                    node: dot.node,
                    region: id as u8,
                    at,
                    in_view,
                });
            }
            if !in_view {
                continue;
            }
            let mut fill = color;
            if dot.faded {
                fill = fill.fade(theme.opacity.missing);
            }
            if dim {
                fill = fill.fade(LAND_DIM);
            }
            dots.push((
                dot.rank,
                NodeDraw {
                    at,
                    radius: r,
                    fill,
                    ring: base,
                    ring_width: (r * 0.16).clamp(0.6, 1.4),
                    glow: None,
                    shadow: None,
                },
            ));
        }
    }
    let links = view
        .edges
        .iter()
        .filter_map(|&(from, to)| Some([(*dot_pos.get(from)?)?, (*dot_pos.get(to)?)?]));
    let (edges, cables) = map_edges(
        links,
        zoom,
        hover,
        budget.point_edge_limit(),
        budget.bundle_links,
        theme,
        |id| region_colors[id as usize],
    );
    dots.sort_by_key(|(rank, _)| Reverse(*rank));
    // A crowded map (many regions at a high density) bins its dots per screen cell as the
    // Region level's point mode does: one plain point per cell, the cell's best note.
    if dots.len() > budget.point_limit.min(budget.max_nodes) {
        let cell = (size[0] * size[1] / budget.point_cells).sqrt().max(3.0);
        let mut best: std::collections::HashMap<(i32, i32), usize> =
            std::collections::HashMap::new();
        for (index, (rank, dot)) in dots.iter().enumerate() {
            let key = (
                (dot.at[0] / cell).floor() as i32,
                (dot.at[1] / cell).floor() as i32,
            );
            let slot = best.entry(key).or_insert(index);
            if dots[*slot].0 > *rank {
                *slot = index;
            }
        }
        let mut keep = vec![false; dots.len()];
        for index in best.into_values() {
            keep[index] = true;
        }
        dots = dots
            .into_iter()
            .zip(keep)
            .filter_map(|(dot, keep)| keep.then_some(dot))
            .map(|(rank, mut dot)| {
                dot.radius = dot.radius.min(cell * 0.6).max(1.6);
                dot.ring_width = 0.0;
                (rank, dot)
            })
            .collect();
    }
    // The best ranks are last. Keep those when partial cells exceed the target.
    dots.drain(..dots.len().saturating_sub(budget.point_cells as usize));
    let nodes = dots.into_iter().map(|(_, dot)| dot).collect();

    // Region names at their cores, the heaviest first; a name that would touch one already
    // placed is left out.
    let mut placed: Vec<[f32; 4]> = Vec::new();
    let mut region_labels = Vec::new();
    let order = (level.by_weight().into_iter().map(usize::from))
        .chain((0..every.len()).filter(|&id| !has_notes(id)));
    for id in order {
        if region_labels.len() >= budget.label_limit {
            break;
        }
        let Some(region) = every.get(id) else {
            continue;
        };
        let at = screen(region.core);
        if !inside(at, 0.0) {
            continue;
        }
        let area = region.cells as f32 * (map.cell * zoom).powi(2);
        let base_size = (REGION_LABEL_SCALE * area.sqrt()).clamp(
            s.text_small * REGION_LABEL_SIZES.0,
            s.text_small * REGION_LABEL_SIZES.1,
        );
        // Steps of 4 px: each size adds to the GPU glyph atlas, which only grows.
        let scale = theme.graph.region_name_size * map_zoom_boost(zoom);
        let mut size = (base_size * scale / 4.0).round() * 4.0;
        // A bigger name would hide a smallest land's outline or push out its neighbour's name.
        if region.radius == SPARSE_RADIUS {
            size = size.min(SPARSE_LAND_NAME * theme.graph.region_name_size);
        }
        let label = LabelDraw {
            text: region.label.clone().into(),
            at: [at[0], at[1] - size * LABEL_LINE_HEIGHT * 0.5],
            color: if !has_notes(id) {
                c.text.fade(0.5)
            } else if hover.is_some_and(|hovered| hovered as usize != id) {
                c.text.fade(0.75)
            } else {
                c.text
            },
            size,
            bold: true,
            backing: Some(base.alpha(theme.graph.region_name_halo)),
        };
        if place_label(&mut placed, &label) {
            region_labels.push(label);
        }
    }

    Scene {
        lands,
        edges,
        cables,
        nodes,
        region_labels,
        ..Scene::default()
    }
}

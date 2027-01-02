use super::*;

/// The tessellated paths of one scene at one window position, in the order `paint_scene`
/// paints them. Tessellating them is the CPU part of painting links, lands and cables; a
/// kept scene paints the same paths again instead of making them again.
#[derive(Debug)]
pub(super) struct ScenePaths {
    pub(super) edges: Vec<Option<gpui::Path>>,
    pub(super) fans: Vec<Option<gpui::Path>>,
    pub(super) cables: Vec<Option<gpui::Path>>,
    pub(super) land_fills: Vec<Option<gpui::Path>>,
    pub(super) land_outlines: Vec<Option<gpui::Path>>,
}

/// The paths of `prior` at `origin`, with `prior` itself, if it was painted there.
fn painted_prior(prior: &Scene, origin: Point<Pixels>) -> Option<(Rc<ScenePaths>, &Scene)> {
    let kept = prior.paths.borrow();
    let (at, paths) = kept.as_ref()?;
    (*at == origin).then(|| (paths.clone(), prior))
}

impl ScenePaths {
    /// The land path at `index` of `scene`: the one `prior` made when its land has the same
    /// shape, else made now.
    pub(super) fn land(
        scene: &Scene,
        index: usize,
        prior: Option<&(Rc<ScenePaths>, &Scene)>,
        pick: fn(&ScenePaths) -> &[Option<gpui::Path>],
        make: impl FnOnce(&LandDraw) -> Option<gpui::Path>,
    ) -> Option<gpui::Path> {
        let land = &scene.lands[index];
        if let Some((paths, old_scene)) = prior
            && old_scene
                .lands
                .get(index)
                .is_some_and(|old| old.same_shape(land))
            && let Some(path) = pick(paths).get(index)
        {
            return path.clone();
        }
        make(land)
    }

    pub(super) fn build(scene: &Scene, origin: Point<Pixels>, prior: Option<&Scene>) -> Self {
        let prior = prior.and_then(|old| painted_prior(old, origin));
        Self {
            edges: scene
                .edges
                .iter()
                .enumerate()
                .map(|(index, batch)| {
                    if let Some((paths, old_scene)) = &prior
                        && old_scene
                            .edges
                            .get(index)
                            .is_some_and(|old| old.edges == batch.edges)
                        && let Some(path) = paths.edges.get(index)
                    {
                        return path.clone();
                    }
                    edge_path(batch, origin)
                })
                .collect(),
            fans: scene
                .cables
                .iter()
                .enumerate()
                .map(|(index, cable)| {
                    if let Some((paths, old_scene)) = &prior
                        && old_scene
                            .cables
                            .get(index)
                            .is_some_and(|old| old.fan == cable.fan)
                        && let Some(path) = paths.fans.get(index)
                    {
                        return path.clone();
                    }
                    (!cable.fan.is_empty())
                        .then(|| edge_shapes_path(&cable.fan, origin))
                        .flatten()
                })
                .collect(),
            cables: scene
                .cables
                .iter()
                .enumerate()
                .map(|(index, cable)| {
                    if let Some((paths, old_scene)) = &prior
                        && old_scene
                            .cables
                            .get(index)
                            .is_some_and(|old| old.same_trunk(cable))
                        && let Some(path) = paths.cables.get(index)
                    {
                        return path.clone();
                    }
                    cable_path(cable, origin)
                })
                .collect(),
            land_fills: (0..scene.lands.len())
                .map(|index| {
                    let pick: fn(&ScenePaths) -> &[Option<gpui::Path>] = |p| &p.land_fills;
                    Self::land(scene, index, prior.as_ref(), pick, |land| {
                        land.fill.and_then(|_| land_path(land, origin))
                    })
                })
                .collect(),
            land_outlines: (0..scene.lands.len())
                .map(|index| {
                    let pick: fn(&ScenePaths) -> &[Option<gpui::Path>] = |p| &p.land_outlines;
                    Self::land(scene, index, prior.as_ref(), pick, |land| {
                        land.stroke
                            .and_then(|stroke| edge_path(&land_outline(land, stroke), origin))
                    })
                })
                .collect(),
        }
    }
}

impl Scene {
    /// The paths of this scene at `origin`: made once, then shared by every paint at it.
    pub(super) fn paths_at(&self, origin: Point<Pixels>) -> Rc<ScenePaths> {
        let mut kept = self.paths.borrow_mut();
        if let Some((at, paths)) = kept.as_ref()
            && *at == origin
        {
            return paths.clone();
        }
        let prior = self.prior.0.borrow_mut().take();
        let paths = Rc::new(ScenePaths::build(self, origin, prior.as_deref()));
        *kept = Some((origin, paths.clone()));
        paths
    }

    /// Lends `prior` (the scene this one replaces) to the first `paths_at`.
    pub(super) fn inherit_from(&self, prior: &Rc<Scene>) {
        prior.prior.0.borrow_mut().take();
        *self.prior.0.borrow_mut() = Some(prior.clone());
    }
}

/// A land's rings as one filled path (non-zero: holes run the other way).
pub(super) fn land_path(land: &LandDraw, origin: Point<Pixels>) -> Option<gpui::Path> {
    let mut path = PathBuilder::fill().with_style(PathStyle::Fill(FillOptions {
        fill_rule: FillRule::NonZero,
    }));
    let at = |p: Vec2| origin + point(px(p[0]), px(p[1]));
    for ring in land.contours.iter().filter(|ring| ring.len() >= 3) {
        path.move_to(at(ring[0]));
        for &p in &ring[1..] {
            path.line_to(at(p));
        }
        path.close();
    }
    path.build().ok()
}

/// A land's outline as straight segments grouped into one path.
pub(super) fn land_outline(land: &LandDraw, color: Color) -> EdgeBatch {
    let mut edges = Vec::new();
    for ring in land.contours.iter() {
        for (i, &from) in ring.iter().enumerate() {
            edges.push(EdgeShape {
                from,
                to: ring[(i + 1) % ring.len()],
                start_width: land.width,
                end_width: land.width,
                bow: 0.0,
            });
        }
    }
    EdgeBatch { color, edges }
}

/// Adds one tapered, bowed link to a fill path. `origin` is the graph's window position.
fn add_edge(path: &mut PathBuilder, edge: &EdgeShape, origin: Point<Pixels>) {
    let at = |p: Vec2| origin + point(px(p[0]), px(p[1]));
    let d = [edge.to[0] - edge.from[0], edge.to[1] - edge.from[1]];
    let length = (d[0] * d[0] + d[1] * d[1]).sqrt();
    if length < 0.01 {
        return;
    }
    let normal = [-d[1] / length, d[0] / length];
    let (w0, w1) = (edge.start_width * 0.5, edge.end_width * 0.5);
    if edge.bow == 0.0 {
        path.move_to(at([
            edge.from[0] + normal[0] * w0,
            edge.from[1] + normal[1] * w0,
        ]));
        path.line_to(at([
            edge.to[0] + normal[0] * w1,
            edge.to[1] + normal[1] * w1,
        ]));
        path.line_to(at([
            edge.to[0] - normal[0] * w1,
            edge.to[1] - normal[1] * w1,
        ]));
        path.line_to(at([
            edge.from[0] - normal[0] * w0,
            edge.from[1] - normal[1] * w0,
        ]));
        path.close();
        return;
    }
    let bend = edge.bow * length;
    let ctrl = [
        (edge.from[0] + edge.to[0]) * 0.5 + normal[0] * bend,
        (edge.from[1] + edge.to[1]) * 0.5 + normal[1] * bend,
    ];
    let unit_normal = |a: Vec2, b: Vec2| {
        let t = [b[0] - a[0], b[1] - a[1]];
        let l = (t[0] * t[0] + t[1] * t[1]).sqrt().max(1e-4);
        [-t[1] / l, t[0] / l]
    };
    let n0 = unit_normal(edge.from, ctrl);
    let n1 = unit_normal(ctrl, edge.to);
    let wc = (w0 + w1) * 0.5;
    path.move_to(at([edge.from[0] + n0[0] * w0, edge.from[1] + n0[1] * w0]));
    path.curve_to(
        at([edge.to[0] + n1[0] * w1, edge.to[1] + n1[1] * w1]),
        at([ctrl[0] + normal[0] * wc, ctrl[1] + normal[1] * wc]),
    );
    path.line_to(at([edge.to[0] - n1[0] * w1, edge.to[1] - n1[1] * w1]));
    path.curve_to(
        at([edge.from[0] - n0[0] * w0, edge.from[1] - n0[1] * w0]),
        at([ctrl[0] - normal[0] * wc, ctrl[1] - normal[1] * wc]),
    );
    path.close();
}

/// The links of one batch as a single filled path (non-zero, so crossings stay solid).
pub(in crate::views) fn edge_path(batch: &EdgeBatch, origin: Point<Pixels>) -> Option<gpui::Path> {
    edge_shapes_path(&batch.edges, origin)
}

pub(super) fn edge_shapes_path(edges: &[EdgeShape], origin: Point<Pixels>) -> Option<gpui::Path> {
    let mut path = PathBuilder::fill().with_style(PathStyle::Fill(FillOptions {
        fill_rule: FillRule::NonZero,
    }));
    for edge in edges {
        add_edge(&mut path, edge, origin);
    }
    path.build().ok()
}

pub(super) fn cable_path(cable: &CableDraw, origin: Point<Pixels>) -> Option<gpui::Path> {
    let [dx, dy] = [cable.to[0] - cable.from[0], cable.to[1] - cable.from[1]];
    let length = dx.hypot(dy);
    if length < 0.01 {
        return None;
    }
    let half_width = cable.width() * 0.5;
    let normal = [-dy / length * half_width, dx / length * half_width];
    let at = |p: Vec2, side: f32| {
        origin + point(px(p[0] + normal[0] * side), px(p[1] + normal[1] * side))
    };
    // Mirror the two quadratic controls around the tie so both halves share a tangent.
    let first = [
        cable.from[0] + dx / 3.0 - dy * 0.14,
        cable.from[1] + dy / 3.0 + dx * 0.14,
    ];
    let second = [
        cable.to[0] - dx / 3.0 + dy * 0.14,
        cable.to[1] - dy / 3.0 - dx * 0.14,
    ];
    let mut path = PathBuilder::fill();
    path.move_to(at(cable.from, 1.0));
    path.curve_to(at(cable.tie, 1.0), at(first, 1.0));
    path.curve_to(at(cable.to, 1.0), at(second, 1.0));
    path.line_to(at(cable.to, -1.0));
    path.curve_to(at(cable.tie, -1.0), at(second, -1.0));
    path.curve_to(at(cable.from, -1.0), at(first, -1.0));
    path.close();
    path.build().ok()
}

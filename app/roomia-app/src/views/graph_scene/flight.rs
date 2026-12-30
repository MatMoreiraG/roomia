//! Flight arcs between linked notes on the World globe, and the small planes flying them.
//!
//! [`FlightLinks`] orders the linked pairs, the most important first, when the graph or the filter
//! changes; [`FlightRoutes::project`] turns their routes into screen geometry for one frame. An arc follows
//! the great circle between its two notes and rises above the globe, more the farther apart they
//! are. Whatever is on the far side of the globe is left out. Only the World shape has flights.

use std::f32::consts::{FRAC_PI_2, PI};
use std::rc::Rc;

use crate::state::{
    graph_camera::{CameraProjection, ProjectedPoint, WORLD_FRONT_LINE_DEPTH},
    graph_prepare::{NotePoint, ShapeBuffer},
    graph_shape::{GraphShape, Vec3},
};

/// The most arcs drawn, whatever the number of links.
const MAX_ARCS: usize = 48;
/// The most planes, one each on the most important arcs.
const MAX_PLANES: usize = 12;
/// The angle one straight piece of an arc spans at most.
const SEGMENT_ANGLE: f32 = PI / 32.0;
/// How far above its two notes an arc between opposite sides of the globe rises.
const MAX_ALTITUDE: f32 = 0.3;
/// How fast a plane flies, in radians of globe per millisecond.
const PLANE_SPEED: f64 = 0.00016;
/// The step along an arc that gives a plane its heading.
const HEADING_STEP: f32 = 0.01;

/// The path between two linked notes, in shape space.
#[derive(Clone, Copy, Debug)]
struct Route {
    from: usize,
    to: usize,
    /// Unit direction of the departure.
    start: Vec3,
    /// Unit direction at a right angle to `start`, towards the arrival.
    side: Vec3,
    angle: f32,
    start_radius: f32,
    end_radius: f32,
    /// Where on the route its plane is at time zero, in `[0, 1)`.
    phase: f32,
}

impl Route {
    fn between(from: &NotePoint, to: &NotePoint) -> Option<Self> {
        let (start, start_radius) = direction(from.position)?;
        let (end, end_radius) = direction(to.position)?;
        let cos = dot(start, end).clamp(-1.0, 1.0);
        let angle = cos.acos();
        let rejected = std::array::from_fn(|i| end[i] - start[i] * cos);
        // Notes at the same or opposite places have no single great circle: any one will do.
        let (side, _) = direction(rejected).or_else(|| {
            let axis = if start[1].abs() < 0.9 {
                [0.0, 1.0, 0.0]
            } else {
                [1.0, 0.0, 0.0]
            };
            direction(std::array::from_fn(|i| {
                axis[i] - start[i] * dot(start, axis)
            }))
        })?;
        let mix = from.identity_hash.rotate_left(32) ^ to.identity_hash;
        let phase = (mix.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40) as f32 / 16_777_216.0;
        Some(Self {
            from: from.node,
            to: to.node,
            start,
            side,
            angle,
            start_radius,
            end_radius,
            phase,
        })
    }

    /// The point `t` of the way along the route (`0` departure, `1` arrival).
    fn at(&self, t: f32) -> Vec3 {
        let (sin, cos) = (self.angle * t).sin_cos();
        let altitude = MAX_ALTITUDE * (self.angle / PI) * (PI * t).sin();
        let radius =
            self.start_radius + (self.end_radius - self.start_radius) * t + altitude.max(0.0);
        std::array::from_fn(|i| (self.start[i] * cos + self.side[i] * sin) * radius)
    }

    /// The pieces of the route on the near side of the globe.
    fn visible_runs(&self, camera: &CameraProjection) -> Vec<Vec<ProjectedPoint>> {
        let segments = ((self.angle / SEGMENT_ANGLE).ceil() as usize).max(2);
        let mut runs = Vec::new();
        let mut run = Vec::new();
        let mut previous: Option<(Vec3, f32)> = None;
        for step in 0..=segments {
            let position = self.at(step as f32 / segments as f32);
            let depth = camera.depth(position);
            let front = depth > WORLD_FRONT_LINE_DEPTH;
            if let Some((last, last_depth)) = previous
                && front != (last_depth > WORLD_FRONT_LINE_DEPTH)
            {
                // Depth is linear in position, so this is where the segment crosses the edge.
                let f = (WORLD_FRONT_LINE_DEPTH - last_depth) / (depth - last_depth);
                let edge = std::array::from_fn(|i| last[i] + (position[i] - last[i]) * f);
                run.push(camera.project(edge));
                if !front {
                    runs.push(std::mem::take(&mut run));
                }
            }
            if front {
                run.push(camera.project(position));
            }
            previous = Some((position, depth));
        }
        if !run.is_empty() {
            runs.push(run);
        }
        runs
    }

    /// The route's plane at `time_ms`, when it is on screen and on the near side. Without a time
    /// the plane rests at the top of the arc.
    fn plane(&self, camera: &CameraProjection, time_ms: Option<f64>) -> Option<Plane> {
        let t = match time_ms {
            // The shortest routes still take a moment, so their planes do not flicker.
            Some(time) => {
                let duration = f64::from(self.angle.max(FRAC_PI_2 / 4.0)) / PLANE_SPEED;
                (f64::from(self.phase) + time / duration).rem_euclid(1.0) as f32
            }
            None => 0.5,
        };
        let point = camera.project(self.at(t));
        if point.depth <= WORLD_FRONT_LINE_DEPTH || !point.in_viewport(camera.viewport) {
            return None;
        }
        let behind = camera.project(self.at((t - HEADING_STEP).max(0.0)));
        let ahead = camera.project(self.at((t + HEADING_STEP).min(1.0)));
        Some(Plane {
            point,
            heading: (ahead.y - behind.y).atan2(ahead.x - behind.x),
        })
    }
}

/// One arc on screen.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct FlightArc {
    /// Graph node indices of the two linked notes.
    pub(super) from: usize,
    pub(super) to: usize,
    /// Polylines in viewport pixels, each point with its depth. The painter clips them to the
    /// viewport.
    pub(super) runs: Vec<Vec<ProjectedPoint>>,
}

/// One plane on screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Plane {
    pub(super) point: ProjectedPoint,
    /// Screen angle of its nose in radians: `0` points right, positive turns downwards.
    pub(super) heading: f32,
}

/// The flights of one frame.
#[derive(Debug, Default)]
pub(super) struct Flights {
    /// Most important first: paint in reverse to keep the important arcs on top.
    pub(super) arcs: Vec<FlightArc>,
    pub(super) planes: Vec<Plane>,
}

/// The linked pairs that may fly, most important first. Sorting them looks at every link but at
/// no position, so one sort serves every frame of a morph.
#[derive(Debug, Default)]
pub(super) struct FlightLinks(Vec<(usize, usize)>);

impl FlightLinks {
    /// The links in `edges` (node index pairs) whose two notes are visible under `visible_mask`
    /// (empty shows every note). Two notes linked both ways count once. The choice does not
    /// depend on the camera, so turning the globe never swaps arcs.
    pub(super) fn sort(
        buffer: &ShapeBuffer,
        edges: &[(usize, usize)],
        visible_mask: &[bool],
    ) -> Self {
        if buffer.shape != GraphShape::World {
            return Self::default();
        }
        let shown = |node: usize| {
            visible_mask
                .get(node)
                .copied()
                .unwrap_or(true)
                .then(|| buffer.note(node))
                .flatten()
        };
        let mut links: Vec<_> = edges
            .iter()
            .filter(|(from, to)| from != to)
            .filter_map(|&(from, to)| {
                let (a, b) = (shown(from)?, shown(to)?);
                let (x, y) = (a.importance_rank, b.importance_rank);
                let key = (x.min(y), x.max(y), from.min(to), from.max(to));
                Some((key, a.node, b.node))
            })
            .collect();
        links.sort_unstable_by_key(|&(key, from, _)| (key, from));
        links.dedup_by_key(|link| link.0);
        Self(links.into_iter().map(|(_, from, to)| (from, to)).collect())
    }
}

/// The routes of one graph under one filter.
#[derive(Debug, Default)]
pub(super) struct FlightRoutes {
    /// Most important first.
    routes: Vec<Route>,
}

#[derive(Clone, Debug)]
pub(super) struct PlaneLayer {
    pub routes: Rc<FlightRoutes>,
    pub camera: CameraProjection,
    pub resting: Vec<Plane>,
    pub color: crate::theme::Color,
}

impl FlightRoutes {
    pub(super) fn limit(&mut self, limit: usize) {
        self.routes.truncate(limit);
    }

    /// The routes of the first [`MAX_ARCS`] of `links`, between where `buffer` has the notes.
    pub(super) fn between(buffer: &ShapeBuffer, links: &FlightLinks) -> Self {
        let routes = links
            .0
            .iter()
            .filter_map(|&(from, to)| Route::between(buffer.note(from)?, buffer.note(to)?))
            .take(MAX_ARCS)
            .collect();
        Self { routes }
    }

    /// [`FlightLinks::sort`] and [`FlightRoutes::between`] in one.
    #[cfg(test)]
    fn select(buffer: &ShapeBuffer, edges: &[(usize, usize)], visible_mask: &[bool]) -> Self {
        Self::between(buffer, &FlightLinks::sort(buffer, edges, visible_mask))
    }

    /// The flights seen through `camera` at `time_ms`. Pass `None` when motion is off (reduced
    /// motion): the planes then stand still.
    pub(super) fn project(&self, camera: &CameraProjection, time_ms: Option<f64>) -> Flights {
        if camera.shape != GraphShape::World {
            return Flights::default();
        }
        let arcs = self
            .routes
            .iter()
            .filter_map(|route| {
                let runs = route.visible_runs(camera);
                (!runs.is_empty()).then_some(FlightArc {
                    from: route.from,
                    to: route.to,
                    runs,
                })
            })
            .collect();
        Flights {
            arcs,
            planes: self.planes(camera, time_ms),
        }
    }

    pub(super) fn planes(&self, camera: &CameraProjection, time_ms: Option<f64>) -> Vec<Plane> {
        self.routes
            .iter()
            .take(MAX_PLANES)
            .filter_map(|route| route.plane(camera, time_ms))
            .collect()
    }
}

/// The unit direction and length of `v`, unless it is too short to have a direction.
fn direction(v: Vec3) -> Option<(Vec3, f32)> {
    let length = dot(v, v).sqrt();
    (length > 1e-4).then(|| (v.map(|c| c / length), length))
}

fn dot(a: Vec3, b: Vec3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::graph_camera::GraphCamera;

    const FRONT: [Vec3; 3] = [[0.0, 0.0, 1.0], [0.6, 0.0, 0.8], [-0.6, 0.0, 0.8]];

    /// Looking straight down `+z`, so a point's depth is its `z`.
    fn camera(shape: GraphShape) -> CameraProjection {
        let mut camera = GraphCamera::overview(shape);
        camera.pitch = 0.0;
        camera.projection(shape, [1200.0, 800.0])
    }

    /// The World with one note per position, most important first.
    fn with_notes(positions: &[Vec3]) -> ShapeBuffer {
        let mut buffer = ShapeBuffer::empty(GraphShape::World);
        buffer.notes = positions
            .iter()
            .enumerate()
            .map(|(node, &position)| NotePoint {
                node,
                region: 0,
                position,
                identity_hash: node as u64,
                importance_score: 0.0,
                importance_rank: node as u32,
                degree: 1,
                faded: false,
                recent: false,
                entry: false,
            })
            .collect();
        buffer
    }

    fn pairs(flights: &Flights) -> Vec<(usize, usize)> {
        flights.arcs.iter().map(|arc| (arc.from, arc.to)).collect()
    }

    #[test]
    fn only_visible_distinct_links_fly_most_important_first() {
        let buffer = with_notes(&FRONT);
        let edges = [(2, 1), (1, 1), (0, 9), (1, 0), (0, 1)];
        let camera = camera(GraphShape::World);
        let all = FlightRoutes::select(&buffer, &edges, &[]).project(&camera, None);
        assert_eq!(pairs(&all), [(0, 1), (2, 1)]);
        let filtered =
            FlightRoutes::select(&buffer, &edges, &[true, true, false]).project(&camera, None);
        assert_eq!(pairs(&filtered), [(0, 1)]);
    }

    #[test]
    fn arcs_and_planes_are_bounded() {
        let positions: Vec<Vec3> = (0..100)
            .map(|i| [(i as f32 * 0.005) - 0.25, 0.0, 0.95])
            .collect();
        let edges: Vec<_> = (1..100).map(|i| (0, i)).collect();
        let routes = FlightRoutes::select(&with_notes(&positions), &edges, &[]);
        let flights = routes.project(&camera(GraphShape::World), None);
        assert_eq!(flights.arcs.len(), MAX_ARCS);
        assert_eq!(flights.planes.len(), MAX_PLANES);
    }

    #[test]
    fn other_shapes_have_no_flights() {
        let mut buffer = with_notes(&FRONT);
        let routes = FlightRoutes::select(&buffer, &[(0, 1)], &[]);
        let flights = routes.project(&camera(GraphShape::Galaxy), Some(10.0));
        assert!(flights.arcs.is_empty() && flights.planes.is_empty());
        buffer.shape = GraphShape::Brain;
        assert!(
            FlightRoutes::select(&buffer, &[(0, 1)], &[])
                .routes
                .is_empty()
        );
    }

    #[test]
    fn arcs_join_their_notes_and_rise_above_the_globe() {
        let buffer = with_notes(&[[1.0, 0.0, 0.0], [0.0, 0.0, 1.0]]);
        let route = FlightRoutes::select(&buffer, &[(0, 1)], &[]).routes[0];
        for (t, note) in [(0.0, 0), (1.0, 1)] {
            let end = route.at(t);
            let position = buffer.notes[note].position;
            assert!((0..3).all(|i| (end[i] - position[i]).abs() < 1e-5));
        }
        let top = route.at(0.5);
        assert!((dot(top, top).sqrt() - (1.0 + MAX_ALTITUDE * 0.5)).abs() < 1e-5);
    }

    #[test]
    fn the_far_side_is_hidden_and_arcs_stop_at_the_edge() {
        let buffer = with_notes(&[
            [0.0, 0.0, 1.0],
            [0.6, 0.0, -0.8],
            [0.0, 0.6, -0.8],
            [0.6, 0.0, -0.8],
        ]);
        let camera = camera(GraphShape::World);
        let flights =
            FlightRoutes::select(&buffer, &[(0, 1), (2, 3)], &[]).project(&camera, Some(0.0));
        assert_eq!(pairs(&flights), [(0, 1)]);
        let runs = &flights.arcs[0].runs;
        assert_eq!(runs.len(), 1);
        assert!((runs[0].last().unwrap().depth - WORLD_FRONT_LINE_DEPTH).abs() < 1e-4);
        assert!(
            runs[0]
                .iter()
                .all(|point| point.depth > WORLD_FRONT_LINE_DEPTH - 1e-4)
        );
        assert!(
            flights
                .planes
                .iter()
                .all(|plane| plane.point.depth > WORLD_FRONT_LINE_DEPTH)
        );
    }

    #[test]
    fn planes_fly_with_time_and_stand_still_without_it() {
        let buffer = with_notes(&FRONT);
        let routes = FlightRoutes::select(&buffer, &[(2, 1)], &[]);
        let camera = camera(GraphShape::World);
        let at = |time| routes.project(&camera, time).planes;
        assert_ne!(at(Some(0.0)), at(Some(500.0)));
        let still = at(None);
        assert_eq!(still, at(None));
        // At the top of an arc from left to right the nose points right.
        assert!((still[0].point.x - 600.0).abs() < 1e-2);
        assert!(still[0].heading.abs() < 1e-3);
    }

    #[test]
    fn opposite_and_coincident_notes_keep_finite_routes() {
        let buffer = with_notes(&[[0.0, 0.0, 1.0], [0.0, 0.0, -1.0], [0.0, 0.0, 1.0]]);
        let routes = FlightRoutes::select(&buffer, &[(0, 1), (0, 2)], &[]).routes;
        assert_eq!(routes.len(), 2);
        for route in routes {
            assert!(route.at(0.5).iter().all(|c| c.is_finite()));
        }
    }
}

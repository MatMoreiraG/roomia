//! 3D camera state, navigation and perspective projection for the Memory graph.
//!
//! Pure math with no GPUI types or view wiring, ported from the approved mockup (`graph.js`).
//! Supports orbit, pan, anchor-preserving zoom, overview and section fit, note focus,
//! shortest-angle camera flights, ambient rotation, and perspective projection with camera-space
//! depth values.

// The shape view uses the pose and projection; orbit, spin, fits, flights and the mini preview
// wait for later steps.
#![allow(dead_code)]

use std::f32::consts::PI;

use super::graph_shape::{GraphShape, Vec3};
use super::graph_sim::Vec2;

/// Minimum allowed zoom factor.
pub const ZOOM_MIN: f32 = 0.45;
/// Maximum allowed zoom factor.
pub const ZOOM_MAX: f32 = 7.0;
/// Maximum zoom chosen automatically when fitting a section.
pub const FIT_MAX_ZOOM: f32 = 6.0;
/// Minimum zoom when focusing a single note.
pub const FOCUS_MIN_ZOOM: f32 = 2.85;
/// Maximum zoom when focusing a single note.
pub const FOCUS_MAX_ZOOM: f32 = 5.0;

/// Orbit drag sensitivity in radians per logical pixel.
pub const ORBIT_SENSITIVITY: f32 = 0.009;
/// Keyboard arrow orbit step in radians.
pub const KEY_ORBIT_STEP: f32 = 0.14;
/// Mouse-wheel zoom exponent rate per pixel of scroll delta.
pub const WHEEL_ZOOM_RATE: f32 = 0.0015;
/// Toolbar `+` / `-` zoom multiplier per step.
pub const BUTTON_ZOOM_STEP: f32 = 1.28;
/// Keyboard `+` zoom multiplier.
pub const KEY_ZOOM_IN: f32 = 1.25;
/// Keyboard `-` zoom multiplier.
pub const KEY_ZOOM_OUT: f32 = 0.8;

/// Perspective lens distance for [`GraphShape::World`].
pub const LENS_WORLD: f32 = 10.0;
/// Perspective lens distance for [`GraphShape::Brain`] and [`GraphShape::Galaxy`].
pub const LENS_DEFAULT: f32 = 4.8;
/// Minimum camera-space depth for a [`GraphShape::World`] point to count as front-facing.
pub const WORLD_FRONT_DEPTH: f32 = 0.096;
/// Minimum camera-space depth for a [`GraphShape::World`] line segment to count as front-facing.
pub const WORLD_FRONT_LINE_DEPTH: f32 = 0.17;

/// Horizontal pixel margin reserved when fitting a section into the viewport.
pub const FIT_MARGIN_X: f32 = 160.0;
/// Vertical pixel margin reserved when fitting a section into the viewport.
pub const FIT_MARGIN_Y: f32 = 155.0;
/// Vertical pixel bias applied when fitting a section (leaves room for the top bar).
pub const FIT_OFFSET_Y: f32 = 12.0;
/// Fraction of viewport width to shift a focused note left of center (clear of the note card).
pub const FOCUS_CARD_CLEARANCE_RATIO: f32 = 0.16;
/// Maximum horizontal pixel shift when focusing a note.
pub const FOCUS_CARD_CLEARANCE_MAX: f32 = 166.0;

/// Default overview pitch for [`GraphShape::Brain`].
pub const OVERVIEW_PITCH_BRAIN: f32 = 0.0;
/// Default overview pitch for [`GraphShape::World`].
pub const OVERVIEW_PITCH_WORLD: f32 = -0.19;
/// Default overview pitch for [`GraphShape::Galaxy`].
pub const OVERVIEW_PITCH_GALAXY: f32 = -0.64;
/// Mini preview pitch for [`GraphShape::World`].
pub const MINI_PITCH_WORLD: f32 = -0.17;

/// Ambient rock phase speed (rad/ms) for [`GraphShape::Brain`].
pub const BRAIN_ROCK_RATE: f32 = 0.00034;
/// Ambient rock yaw amplitude (rad) for [`GraphShape::Brain`].
pub const BRAIN_ROCK_AMPLITUDE: f32 = 0.105;
/// Ambient yaw spin speed (rad/ms) for [`GraphShape::World`].
pub const WORLD_SPIN_RATE: f32 = 0.00005;
/// Ambient yaw spin speed (rad/ms) for [`GraphShape::Galaxy`].
pub const GALAXY_SPIN_RATE: f32 = 0.000105;

/// Minimum denominator `lens - depth` to keep perspective projection finite.
const MIN_PERSPECTIVE_DENOM: f32 = 1e-4;

/// 3D camera pose for the Memory graph.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GraphCamera {
    /// Horizontal orbit angle in radians.
    pub yaw: f32,
    /// Vertical orbit angle in radians.
    pub pitch: f32,
    /// Zoom factor, clamped to `[ZOOM_MIN, ZOOM_MAX]`.
    pub zoom: f32,
    /// Horizontal pan offset in logical pixels from the viewport center.
    pub x: f32,
    /// Vertical pan offset in logical pixels from the viewport center.
    pub y: f32,
}

impl Default for GraphCamera {
    fn default() -> Self {
        Self::overview(GraphShape::Brain)
    }
}

/// A 3D point projected onto the 2D viewport together with its camera-space depth.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProjectedPoint {
    /// Screen X coordinate in logical pixels from the viewport's left edge.
    pub x: f32,
    /// Screen Y coordinate in logical pixels from the viewport's top edge.
    pub y: f32,
    /// Camera-space depth (`+` toward the viewer, `-` away from the viewer).
    pub depth: f32,
    /// Perspective scale factor `lens / (lens - depth)`.
    pub perspective: f32,
}

impl ProjectedPoint {
    /// Screen position `[x, y]` in logical pixels.
    #[inline]
    pub fn screen(self) -> Vec2 {
        [self.x, self.y]
    }

    /// Whether the projected point lies strictly inside `(0, width) x (0, height)`.
    #[inline]
    pub fn in_viewport(self, viewport: Vec2) -> bool {
        self.x > 0.0 && self.y > 0.0 && self.x < viewport[0] && self.y < viewport[1]
    }

    /// Whether the point lies on the visible front hemisphere of [`GraphShape::World`].
    #[inline]
    pub fn is_world_front(self) -> bool {
        self.depth > WORLD_FRONT_DEPTH
    }

    /// Whether the point lies on the front-facing line hemisphere of [`GraphShape::World`].
    #[inline]
    pub fn is_world_front_line(self) -> bool {
        self.depth > WORLD_FRONT_LINE_DEPTH
    }
}

/// Precomputed per-frame projection parameters for projecting batches of 3D points without
/// repeating trigonometry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraProjection {
    pub shape: GraphShape,
    pub viewport: Vec2,
    pub center: Vec2,
    pub scale: f32,
    pub lens: f32,
    pub cos_yaw: f32,
    pub sin_yaw: f32,
    pub cos_pitch: f32,
    pub sin_pitch: f32,
}

impl CameraProjection {
    /// Projects a 3D point in shape space to viewport coordinates, camera-space depth and
    /// perspective factor.
    #[inline]
    pub fn project(&self, point: Vec3) -> ProjectedPoint {
        let [x, y, z] = point;
        let rx = x * self.cos_yaw + z * self.sin_yaw;
        let rz = z * self.cos_yaw - x * self.sin_yaw;
        let ry = y * self.cos_pitch - rz * self.sin_pitch;
        let depth = y * self.sin_pitch + rz * self.cos_pitch;
        let perspective = self.lens / (self.lens - depth).max(MIN_PERSPECTIVE_DENOM);
        ProjectedPoint {
            x: self.center[0] + rx * self.scale * perspective,
            y: self.center[1] + ry * self.scale * perspective,
            depth,
            perspective,
        }
    }

    /// Camera-space depth of a 3D point (`+` toward the viewer, `-` away from the viewer).
    #[inline]
    pub fn depth(&self, point: Vec3) -> f32 {
        let [x, y, z] = point;
        let rz = z * self.cos_yaw - x * self.sin_yaw;
        y * self.sin_pitch + rz * self.cos_pitch
    }

    /// Whether a projected point is visible on screen (inside the viewport, and on the facing
    /// hemisphere for [`GraphShape::World`]).
    #[inline]
    pub fn is_visible(&self, projected: ProjectedPoint) -> bool {
        projected.in_viewport(self.viewport)
            && (self.shape != GraphShape::World || projected.is_world_front())
    }

    /// Hemisphere facing factor (`side * cos(yaw) * cos(pitch)`), used to shade the two
    /// [`GraphShape::Brain`] hemispheres (`side = -1.0` or `+1.0`).
    #[inline]
    pub fn hemisphere_facing(&self, side: f32) -> f32 {
        side * self.cos_yaw * self.cos_pitch
    }
}

/// Deterministic smooth transition between two [`GraphCamera`] poses.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraFlight {
    pub from: GraphCamera,
    pub to: GraphCamera,
    pub age_ms: f32,
    pub duration_ms: f32,
}

impl CameraFlight {
    /// Creates a flight from `from` to `to`, taking the shortest yaw turn.
    pub fn new(from: GraphCamera, mut to: GraphCamera, duration_ms: f32) -> Self {
        to.yaw = from.yaw + shortest_angle_delta(from.yaw, to.yaw);
        to.zoom = to.zoom.clamp(ZOOM_MIN, ZOOM_MAX);
        Self {
            from,
            to,
            age_ms: 0.0,
            duration_ms: duration_ms.max(0.0),
        }
    }

    /// Advances the flight by `dt_ms` milliseconds and returns the interpolated camera pose.
    pub fn advance(&mut self, dt_ms: f32) -> GraphCamera {
        if dt_ms > 0.0 && dt_ms.is_finite() {
            self.age_ms = (self.age_ms + dt_ms).min(self.duration_ms);
        }
        let u = ease_smoothstep(self.progress());
        GraphCamera {
            yaw: mix(self.from.yaw, self.to.yaw, u),
            pitch: mix(self.from.pitch, self.to.pitch, u),
            zoom: mix(self.from.zoom, self.to.zoom, u).clamp(ZOOM_MIN, ZOOM_MAX),
            x: mix(self.from.x, self.to.x, u),
            y: mix(self.from.y, self.to.y, u),
        }
    }

    /// Linear progress in `[0.0, 1.0]`.
    #[inline]
    pub fn progress(&self) -> f32 {
        if self.duration_ms <= 0.0 {
            1.0
        } else {
            (self.age_ms / self.duration_ms).clamp(0.0, 1.0)
        }
    }

    /// Whether the flight has reached its destination.
    #[inline]
    pub fn is_finished(&self) -> bool {
        self.progress() >= 1.0
    }
}

impl GraphCamera {
    /// Default overview camera pose for `shape`.
    pub fn overview(shape: GraphShape) -> Self {
        Self {
            yaw: 0.0,
            pitch: overview_pitch(shape),
            zoom: 1.0,
            x: 0.0,
            y: 0.0,
        }
    }

    /// Lightweight independent camera pose for the sidebar mini preview, matching `graph.js`.
    pub fn mini_preview(shape: GraphShape, turn: f32) -> Self {
        let yaw = match shape {
            GraphShape::Brain => 0.35 * (turn * 3.0).sin(),
            GraphShape::World | GraphShape::Galaxy => turn,
        };
        let pitch = match shape {
            GraphShape::Brain => OVERVIEW_PITCH_BRAIN,
            GraphShape::World => MINI_PITCH_WORLD,
            GraphShape::Galaxy => OVERVIEW_PITCH_GALAXY,
        };
        Self {
            yaw,
            pitch,
            zoom: 1.0,
            x: 0.0,
            y: 0.0,
        }
    }

    /// Computes `(yaw, pitch)` that rotates `point` onto the front `+z` axis.
    pub fn aim_at_direction(point: Vec3) -> (f32, f32) {
        let [x, y, z] = point;
        let yaw = -x.atan2(z);
        let pitch = y.atan2(x.hypot(z));
        (yaw, pitch)
    }

    /// Orbits the camera from a pointer drag delta `(dx, dy)` in logical pixels.
    ///
    /// Matches `graph.js`: manual orbit is unrestricted in both yaw and pitch.
    pub fn orbit_drag(&mut self, dx: f32, dy: f32) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        self.yaw += dx * ORBIT_SENSITIVITY;
        self.pitch -= dy * ORBIT_SENSITIVITY;
    }

    /// Orbits the camera by explicit `(delta_yaw, delta_pitch)` radians.
    pub fn orbit_radians(&mut self, delta_yaw: f32, delta_pitch: f32) {
        if !delta_yaw.is_finite() || !delta_pitch.is_finite() {
            return;
        }
        self.yaw += delta_yaw;
        self.pitch += delta_pitch;
    }

    /// Orbits the camera by discrete keyboard arrow steps (`+1` right/up, `-1` left/down).
    pub fn orbit_key(&mut self, yaw_steps: i32, pitch_steps: i32) {
        self.yaw += yaw_steps as f32 * KEY_ORBIT_STEP;
        self.pitch += pitch_steps as f32 * KEY_ORBIT_STEP;
    }

    /// Advances ambient idle rotation for `shape` by `dt_ms` milliseconds scaled by `rate`.
    ///
    /// Brain gently rocks around its profile; World and Galaxy rotate steadily.
    pub fn advance_spin(&mut self, shape: GraphShape, dt_ms: f32, rate: f32, rock_phase: &mut f32) {
        if !dt_ms.is_finite() || !rate.is_finite() || dt_ms <= 0.0 || rate <= 0.0 {
            return;
        }
        match shape {
            GraphShape::Brain => {
                let prev = *rock_phase;
                *rock_phase = prev + dt_ms * rate * BRAIN_ROCK_RATE;
                self.yaw += BRAIN_ROCK_AMPLITUDE * (rock_phase.sin() - prev.sin());
            }
            GraphShape::World => {
                self.yaw += dt_ms * rate * WORLD_SPIN_RATE;
            }
            GraphShape::Galaxy => {
                self.yaw += dt_ms * rate * GALAXY_SPIN_RATE;
            }
        }
    }

    /// Pans the camera by `(dx, dy)` logical pixels.
    pub fn pan(&mut self, dx: f32, dy: f32) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        self.x += dx;
        self.y += dy;
    }

    /// Sets the pan offset directly in logical pixels from the viewport center.
    pub fn set_pan(&mut self, x: f32, y: f32) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        self.x = x;
        self.y = y;
    }

    /// Multiplies zoom by `factor` (clamped to `[ZOOM_MIN, ZOOM_MAX]`) while keeping the point at
    /// `anchor` (offset in logical pixels from the viewport center) stationary on screen.
    pub fn zoom_by(&mut self, factor: f32, anchor: Vec2) {
        if !factor.is_finite() || factor <= 0.0 || !anchor[0].is_finite() || !anchor[1].is_finite()
        {
            return;
        }
        let old_zoom = if self.zoom.is_finite() && self.zoom > 0.0 {
            self.zoom
        } else {
            1.0
        };
        let next_zoom = (old_zoom * factor).clamp(ZOOM_MIN, ZOOM_MAX);
        let ratio = next_zoom / old_zoom;
        self.x = anchor[0] - (anchor[0] - self.x) * ratio;
        self.y = anchor[1] - (anchor[1] - self.y) * ratio;
        self.zoom = next_zoom;
    }

    /// Multiplies zoom by `factor` around a viewport-relative screen position `[px, py]`.
    pub fn zoom_at_screen(&mut self, factor: f32, screen_pos: Vec2, viewport: Vec2) {
        let anchor = [
            screen_pos[0] - viewport[0] * 0.5,
            screen_pos[1] - viewport[1] * 0.5,
        ];
        self.zoom_by(factor, anchor);
    }

    /// Applies mouse-wheel zoom (`delta_y < 0` zooms in, `delta_y > 0` zooms out) around
    /// `screen_pos` in `viewport`.
    pub fn zoom_wheel(&mut self, delta_y: f32, screen_pos: Vec2, viewport: Vec2) {
        if !delta_y.is_finite() {
            return;
        }
        let factor = (-delta_y * WHEEL_ZOOM_RATE).exp();
        self.zoom_at_screen(factor, screen_pos, viewport);
    }

    /// Applies toolbar button zoom steps (`+1` zooms in by [`BUTTON_ZOOM_STEP`], `-1` zooms out)
    /// around the viewport center.
    pub fn zoom_step(&mut self, steps: i32) {
        self.zoom_by(BUTTON_ZOOM_STEP.powi(steps), [0.0, 0.0]);
    }

    /// Applies keyboard `+` / `-` zoom around the viewport center.
    pub fn zoom_key(&mut self, zoom_in: bool) {
        let factor = if zoom_in { KEY_ZOOM_IN } else { KEY_ZOOM_OUT };
        self.zoom_by(factor, [0.0, 0.0]);
    }

    /// Rounded zoom percentage for UI display (e.g. `100` for `1.0`).
    #[inline]
    pub fn zoom_percent(&self) -> u32 {
        (self.zoom.clamp(ZOOM_MIN, ZOOM_MAX) * 100.0).round() as u32
    }

    /// Resets the camera to the default overview pose for `shape`.
    pub fn fit_overview(&mut self, shape: GraphShape) {
        *self = Self::overview(shape);
    }

    /// Computes the target pose that frames `points` inside `viewport`, matching `sectionFrame()`
    /// in `graph.js`.
    ///
    /// - For [`GraphShape::World`], rotates the globe to face the centroid of `points`.
    /// - For [`GraphShape::Galaxy`], tests 16 yaw orientations (`self.yaw + i * π/16`) and picks
    ///   the orientation that maximizes zoom.
    /// - Returns [`GraphCamera::overview`] if `points` is empty or `viewport` has non-positive
    ///   dimensions.
    pub fn fit_section_pose(
        &self,
        shape: GraphShape,
        viewport: Vec2,
        points: &[Vec3],
    ) -> GraphCamera {
        let [w, h] = viewport;
        if points.is_empty() || w <= 0.0 || h <= 0.0 || !w.is_finite() || !h.is_finite() {
            return Self::overview(shape);
        }

        let mut base = Self::overview(shape);
        if shape == GraphShape::World {
            let mut sum = [0.0f64; 3];
            for p in points {
                sum[0] += f64::from(p[0]);
                sum[1] += f64::from(p[1]);
                sum[2] += f64::from(p[2]);
            }
            let len = (sum[0] * sum[0] + sum[1] * sum[1] + sum[2] * sum[2]).sqrt();
            if len > 1e-6 {
                let (yaw, pitch) =
                    Self::aim_at_direction([sum[0] as f32, sum[1] as f32, sum[2] as f32]);
                base.yaw = yaw;
                base.pitch = pitch;
            }
        }

        let scale = base_scale(shape, viewport);
        if scale <= 0.0 {
            return base;
        }
        let avail_w = if w > FIT_MARGIN_X {
            w - FIT_MARGIN_X
        } else {
            (w * 0.5).max(1.0)
        };
        let avail_h = if h > FIT_MARGIN_Y {
            h - FIT_MARGIN_Y
        } else {
            (h * 0.5).max(1.0)
        };
        let lens = lens_distance(shape);
        let cos_pitch = base.pitch.cos();
        let sin_pitch = base.pitch.sin();
        let attempts = if shape == GraphShape::Galaxy { 16 } else { 1 };

        let mut best_zoom = -1.0f32;
        let mut best = base;
        for i in 0..attempts {
            let yaw = if shape == GraphShape::Galaxy {
                self.yaw + (i as f32) * PI / 16.0
            } else {
                base.yaw
            };
            let proj = CameraProjection {
                shape,
                viewport,
                center: [0.0, 0.0],
                scale,
                lens,
                cos_yaw: yaw.cos(),
                sin_yaw: yaw.sin(),
                cos_pitch,
                sin_pitch,
            };
            let mut left = f32::INFINITY;
            let mut right = f32::NEG_INFINITY;
            let mut top = f32::INFINITY;
            let mut bottom = f32::NEG_INFINITY;
            for &p in points {
                let q = proj.project(p);
                left = left.min(q.x);
                right = right.max(q.x);
                top = top.min(q.y);
                bottom = bottom.max(q.y);
            }
            let span_x = right - left;
            let span_y = bottom - top;
            let zx = if span_x > 1e-4 {
                avail_w / span_x
            } else {
                FIT_MAX_ZOOM
            };
            let zy = if span_y > 1e-4 {
                avail_h / span_y
            } else {
                FIT_MAX_ZOOM
            };
            let zoom = zx.min(zy).min(FIT_MAX_ZOOM).clamp(ZOOM_MIN, FIT_MAX_ZOOM);
            if zoom > best_zoom {
                best_zoom = zoom;
                best = GraphCamera {
                    yaw,
                    pitch: base.pitch,
                    zoom,
                    x: -(left + right) * zoom * 0.5,
                    y: FIT_OFFSET_Y - (top + bottom) * zoom * 0.5,
                };
            }
        }
        best
    }

    /// Immediately fits `points` inside `viewport`.
    pub fn fit_section(&mut self, shape: GraphShape, viewport: Vec2, points: &[Vec3]) {
        *self = self.fit_section_pose(shape, viewport, points);
    }

    /// Computes the target pose that focuses a single 3D note `point`, matching `flyToNote()` in
    /// `graph.js`.
    ///
    /// For [`GraphShape::World`], rotates via the shortest yaw arc so `point` faces the viewer;
    /// for Brain and Galaxy, keeps the current orientation. Shifts horizontally left of center to
    /// clear the note card.
    pub fn focus_point_pose(&self, shape: GraphShape, viewport: Vec2, point: Vec3) -> GraphCamera {
        let [w, h] = viewport;
        if w <= 0.0 || h <= 0.0 || !w.is_finite() || !h.is_finite() {
            return *self;
        }
        let (yaw, pitch) = if shape == GraphShape::World {
            let (target_yaw, target_pitch) = Self::aim_at_direction(point);
            (
                self.yaw + shortest_angle_delta(self.yaw, target_yaw),
                target_pitch,
            )
        } else {
            (self.yaw, self.pitch)
        };
        let zoom = self.zoom.max(FOCUS_MIN_ZOOM).clamp(1.0, FOCUS_MAX_ZOOM);
        let proj = CameraProjection {
            shape,
            viewport,
            center: [0.0, 0.0],
            scale: base_scale(shape, viewport) * zoom,
            lens: lens_distance(shape),
            cos_yaw: yaw.cos(),
            sin_yaw: yaw.sin(),
            cos_pitch: pitch.cos(),
            sin_pitch: pitch.sin(),
        };
        let target = proj.project(point);
        let clearance = (w * FOCUS_CARD_CLEARANCE_RATIO).min(FOCUS_CARD_CLEARANCE_MAX);
        GraphCamera {
            yaw,
            pitch,
            zoom,
            x: -clearance - target.x,
            y: -target.y,
        }
    }

    /// Immediately focuses a single 3D note `point`.
    pub fn focus_point(&mut self, shape: GraphShape, viewport: Vec2, point: Vec3) {
        *self = self.focus_point_pose(shape, viewport, point);
    }

    /// Builds a reusable [`CameraProjection`] for the main graph viewport.
    pub fn projection(&self, shape: GraphShape, viewport: Vec2) -> CameraProjection {
        let zoom = self.zoom.clamp(ZOOM_MIN, ZOOM_MAX);
        CameraProjection {
            shape,
            viewport,
            center: [viewport[0] * 0.5 + self.x, viewport[1] * 0.5 + self.y],
            scale: base_scale(shape, viewport) * zoom,
            lens: lens_distance(shape),
            cos_yaw: self.yaw.cos(),
            sin_yaw: self.yaw.sin(),
            cos_pitch: self.pitch.cos(),
            sin_pitch: self.pitch.sin(),
        }
    }

    /// Builds a reusable [`CameraProjection`] for the sidebar mini preview.
    pub fn mini_projection(&self, shape: GraphShape, viewport: Vec2) -> CameraProjection {
        let zoom = self.zoom.clamp(ZOOM_MIN, ZOOM_MAX);
        CameraProjection {
            shape,
            viewport,
            center: [viewport[0] * 0.5 + self.x, viewport[1] * 0.5 + self.y],
            scale: mini_scale(shape, viewport) * zoom,
            lens: lens_distance(shape),
            cos_yaw: self.yaw.cos(),
            sin_yaw: self.yaw.sin(),
            cos_pitch: self.pitch.cos(),
            sin_pitch: self.pitch.sin(),
        }
    }

    /// Projects a single 3D point onto the main graph viewport.
    #[inline]
    pub fn project(&self, shape: GraphShape, viewport: Vec2, point: Vec3) -> ProjectedPoint {
        self.projection(shape, viewport).project(point)
    }

    /// Camera-space depth of a 3D point (`+` toward the viewer, `-` away from the viewer).
    #[inline]
    pub fn depth(&self, point: Vec3) -> f32 {
        let [x, y, z] = point;
        let rz = z * self.yaw.cos() - x * self.yaw.sin();
        y * self.pitch.sin() + rz * self.pitch.cos()
    }
}

/// Default overview pitch (radians) for `shape`.
#[inline]
pub fn overview_pitch(shape: GraphShape) -> f32 {
    match shape {
        GraphShape::Brain => OVERVIEW_PITCH_BRAIN,
        GraphShape::World => OVERVIEW_PITCH_WORLD,
        GraphShape::Galaxy => OVERVIEW_PITCH_GALAXY,
    }
}

/// Perspective lens distance for `shape`.
#[inline]
pub fn lens_distance(shape: GraphShape) -> f32 {
    match shape {
        GraphShape::World => LENS_WORLD,
        GraphShape::Brain | GraphShape::Galaxy => LENS_DEFAULT,
    }
}

/// Unzoomed projection scale (pixels per unit) for the main graph viewport.
#[inline]
pub fn base_scale(shape: GraphShape, viewport: Vec2) -> f32 {
    let [w, h] = viewport;
    if w <= 0.0 || h <= 0.0 {
        return 0.0;
    }
    match shape {
        GraphShape::Brain => (w * 0.321).min(h * 0.47),
        GraphShape::Galaxy => (w * 0.355).min(h * 0.47),
        GraphShape::World => (w * 0.39).min(h * 0.425),
    }
}

/// Unzoomed projection scale (pixels per unit) for the sidebar mini preview.
#[inline]
pub fn mini_scale(shape: GraphShape, viewport: Vec2) -> f32 {
    let [w, h] = viewport;
    if w <= 0.0 || h <= 0.0 {
        return 0.0;
    }
    let base = w.min(h) * 0.47;
    match shape {
        GraphShape::Brain => base * 0.83,
        GraphShape::Galaxy => base * 0.91,
        GraphShape::World => base,
    }
}

/// Shortest signed angular delta in `(-π, π]` from `from` to `to` (radians).
#[inline]
pub fn shortest_angle_delta(from: f32, to: f32) -> f32 {
    let d = to - from;
    d.sin().atan2(d.cos())
}

/// Cubic smoothstep easing `t^2 * (3 - 2t)` on `[0, 1]`.
#[inline]
pub fn ease_smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[cfg(test)]
mod tests {
    use std::f32::consts::{FRAC_PI_2, TAU};

    use super::*;

    const VP: Vec2 = [1200.0, 800.0];

    fn approx(a: f32, b: f32, eps: f32) {
        assert!(
            (a - b).abs() <= eps,
            "expected {a} to be within {eps} of {b} (diff = {})",
            (a - b).abs()
        );
    }

    #[test]
    fn overview_poses_and_lenses_match_mockup() {
        let brain = GraphCamera::overview(GraphShape::Brain);
        assert_eq!(brain, GraphCamera::default());
        approx(brain.yaw, 0.0, 1e-6);
        approx(brain.pitch, 0.0, 1e-6);
        approx(brain.zoom, 1.0, 1e-6);
        approx(brain.x, 0.0, 1e-6);
        approx(brain.y, 0.0, 1e-6);
        approx(lens_distance(GraphShape::Brain), 4.8, 1e-6);

        let world = GraphCamera::overview(GraphShape::World);
        approx(world.pitch, -0.19, 1e-6);
        approx(lens_distance(GraphShape::World), 10.0, 1e-6);

        let galaxy = GraphCamera::overview(GraphShape::Galaxy);
        approx(galaxy.pitch, -0.64, 1e-6);
        approx(lens_distance(GraphShape::Galaxy), 4.8, 1e-6);
    }

    #[test]
    fn orbit_drag_and_keys_are_deterministic_and_unrestricted() {
        let mut cam = GraphCamera::overview(GraphShape::Brain);
        cam.orbit_drag(100.0, -50.0);
        approx(cam.yaw, 0.9, 1e-6);
        approx(cam.pitch, 0.45, 1e-6);

        // Manual orbit is unrestricted past ±π/2 and ±2π, matching graph.js.
        cam.orbit_drag(1000.0, -500.0);
        assert!(cam.yaw > TAU);
        assert!(cam.pitch > PI);

        let mut key_cam = GraphCamera::overview(GraphShape::Brain);
        key_cam.orbit_key(2, -1);
        approx(key_cam.yaw, 0.28, 1e-6);
        approx(key_cam.pitch, -0.14, 1e-6);

        // Non-finite deltas are ignored.
        let snapshot = key_cam;
        key_cam.orbit_drag(f32::NAN, 10.0);
        key_cam.orbit_radians(1.0, f32::INFINITY);
        assert_eq!(key_cam, snapshot);
    }

    #[test]
    fn pan_shifts_projected_points_by_exact_pixel_delta() {
        let mut cam = GraphCamera::overview(GraphShape::Brain);
        let p = [0.35, -0.25, 0.4];
        let before = cam.project(GraphShape::Brain, VP, p);
        cam.pan(42.5, -18.25);
        let after = cam.project(GraphShape::Brain, VP, p);
        approx(after.x - before.x, 42.5, 1e-4);
        approx(after.y - before.y, -18.25, 1e-4);
        approx(after.depth, before.depth, 1e-6);
        approx(after.perspective, before.perspective, 1e-6);
    }

    #[test]
    fn zoom_clamps_to_limits_and_preserves_anchor_screen_position() {
        let mut cam = GraphCamera::overview(GraphShape::Brain);
        let point = [0.42, -0.18, 0.25];
        let screen_before = cam.project(GraphShape::Brain, VP, point).screen();

        // Zooming around the projected point keeps it fixed on screen.
        cam.zoom_wheel(-240.0, screen_before, VP);
        assert!(cam.zoom > 1.0 && cam.zoom < ZOOM_MAX);
        let screen_after = cam.project(GraphShape::Brain, VP, point).screen();
        approx(screen_after[0], screen_before[0], 1e-3);
        approx(screen_after[1], screen_before[1], 1e-3);

        // Clamp upper limit at ZOOM_MAX (7.0).
        for _ in 0..40 {
            cam.zoom_step(1);
        }
        approx(cam.zoom, ZOOM_MAX, 1e-6);
        assert_eq!(cam.zoom_percent(), 700);

        // Clamp lower limit at ZOOM_MIN (0.45).
        for _ in 0..40 {
            cam.zoom_step(-1);
        }
        approx(cam.zoom, ZOOM_MIN, 1e-6);
        assert_eq!(cam.zoom_percent(), 45);

        // Keyboard zoom steps match 1.25 / 0.8 and round-trip.
        let mut kcam = GraphCamera::overview(GraphShape::Brain);
        kcam.zoom_key(true);
        approx(kcam.zoom, 1.25, 1e-6);
        kcam.zoom_key(false);
        approx(kcam.zoom, 1.0, 1e-6);

        // Invalid zoom factors are ignored.
        let saved = kcam;
        kcam.zoom_by(0.0, [0.0, 0.0]);
        kcam.zoom_by(-2.0, [0.0, 0.0]);
        kcam.zoom_by(f32::NAN, [0.0, 0.0]);
        assert_eq!(kcam, saved);
    }

    #[test]
    fn perspective_projection_and_depth_ordering_match_formula() {
        let cam = GraphCamera::overview(GraphShape::Brain);
        let proj = cam.projection(GraphShape::Brain, VP);

        // Origin projects to viewport center with depth 0 and perspective 1.
        let origin = proj.project([0.0, 0.0, 0.0]);
        approx(origin.x, 600.0, 1e-5);
        approx(origin.y, 400.0, 1e-5);
        approx(origin.depth, 0.0, 1e-6);
        approx(origin.perspective, 1.0, 1e-6);

        // Closer (+z) point has larger depth and larger perspective magnification than farther (-z).
        let near = proj.project([0.5, 0.0, 0.8]);
        let far = proj.project([0.5, 0.0, -0.8]);
        assert!(near.depth > far.depth);
        approx(near.depth, 0.8, 1e-6);
        approx(far.depth, -0.8, 1e-6);
        approx(near.perspective, 4.8 / (4.8 - 0.8), 1e-6);
        approx(far.perspective, 4.8 / (4.8 + 0.8), 1e-6);
        assert!(near.x - 600.0 > far.x - 600.0);

        // Matches standalone depth helper.
        approx(cam.depth([0.5, 0.0, 0.8]), near.depth, 1e-6);
        approx(proj.depth([0.5, 0.0, -0.8]), far.depth, 1e-6);

        // Rotating yaw by +π/2 moves +z to +x and -x to +z.
        let rotated = GraphCamera {
            yaw: FRAC_PI_2,
            ..cam
        };
        let p_front = rotated.project(GraphShape::Brain, VP, [0.0, 0.0, 1.0]);
        approx(p_front.depth, 0.0, 1e-5);
        assert!(p_front.x > 600.0);
        let p_left = rotated.project(GraphShape::Brain, VP, [-1.0, 0.0, 0.0]);
        approx(p_left.depth, 1.0, 1e-5);
        approx(p_left.x, 600.0, 1e-4);

        // World front-hemisphere culling threshold (0.096).
        let world_proj = GraphCamera {
            yaw: 0.0,
            pitch: 0.0,
            zoom: 1.0,
            x: 0.0,
            y: 0.0,
        }
        .projection(GraphShape::World, VP);
        let front = world_proj.project([0.0, 0.0, 0.2]);
        let back = world_proj.project([0.0, 0.0, 0.05]);
        assert!(world_proj.is_visible(front));
        assert!(front.is_world_front());
        assert!(front.is_world_front_line());
        assert!(!world_proj.is_visible(back));
        assert!(!back.is_world_front());
    }

    #[test]
    fn fit_section_frames_points_within_margins_for_all_shapes() {
        // Brain section: cluster of points in one lobe.
        let brain_pts = [
            [-0.70, -0.40, 0.15],
            [-0.30, -0.40, 0.20],
            [-0.70, -0.10, -0.15],
            [-0.30, -0.10, -0.20],
        ];
        let mut cam = GraphCamera::overview(GraphShape::Brain);
        cam.fit_section(GraphShape::Brain, VP, &brain_pts);
        assert!(cam.zoom >= ZOOM_MIN && cam.zoom <= FIT_MAX_ZOOM);
        let proj = cam.projection(GraphShape::Brain, VP);
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for &p in &brain_pts {
            let q = proj.project(p);
            min_x = min_x.min(q.x);
            max_x = max_x.max(q.x);
            min_y = min_y.min(q.y);
            max_y = max_y.max(q.y);
        }
        // Horizontally centered and vertically centered at VP_H/2 + FIT_OFFSET_Y.
        approx((min_x + max_x) * 0.5, VP[0] * 0.5, 1e-2);
        approx((min_y + max_y) * 0.5, VP[1] * 0.5 + FIT_OFFSET_Y, 1e-2);
        assert!(max_x - min_x <= VP[0] - FIT_MARGIN_X + 1e-2);
        assert!(max_y - min_y <= VP[1] - FIT_MARGIN_Y + 1e-2);

        // World section: points on the back hemisphere get rotated to the front.
        let world_pts = [
            [-0.3, 0.1, -0.92],
            [-0.1, 0.2, -0.95],
            [-0.2, -0.1, -0.95],
            [0.0, 0.0, -0.98],
        ];
        let mut wcam = GraphCamera::overview(GraphShape::World);
        wcam.fit_section(GraphShape::World, VP, &world_pts);
        let wproj = wcam.projection(GraphShape::World, VP);
        for &p in &world_pts {
            let q = wproj.project(p);
            assert!(
                q.depth > 0.8,
                "expected world section rotated to front, got depth {}",
                q.depth
            );
            assert!(wproj.is_visible(q));
        }

        // Galaxy section: an elongated arm is oriented to maximize zoom in a wide viewport.
        let arm_pts: Vec<Vec3> = (0..12)
            .map(|i| {
                let t = i as f32 / 11.0;
                [0.1 * t, 0.02, 0.1 + 0.9 * t]
            })
            .collect();
        let start = GraphCamera::overview(GraphShape::Galaxy);
        let fitted = start.fit_section_pose(GraphShape::Galaxy, VP, &arm_pts);
        assert!(fitted.zoom >= ZOOM_MIN && fitted.zoom <= FIT_MAX_ZOOM);
        // Comparing against fixed yaw=0 on the same wide viewport: Galaxy search finds >= zoom.
        let unrotated_proj = start.projection(GraphShape::Galaxy, VP);
        let (mut l, mut r, mut t, mut b) = (
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::INFINITY,
            f32::NEG_INFINITY,
        );
        for &p in &arm_pts {
            let q = unrotated_proj.project(p);
            l = l.min(q.x);
            r = r.max(q.x);
            t = t.min(q.y);
            b = b.max(q.y);
        }
        let unrotated_zoom = ((VP[0] - FIT_MARGIN_X) / (r - l))
            .min((VP[1] - FIT_MARGIN_Y) / (b - t))
            .min(FIT_MAX_ZOOM);
        assert!(fitted.zoom + 1e-4 >= unrotated_zoom);

        // Empty point list falls back cleanly to overview.
        let empty = cam.fit_section_pose(GraphShape::Galaxy, VP, &[]);
        assert_eq!(empty, GraphCamera::overview(GraphShape::Galaxy));
    }

    #[test]
    fn focus_point_places_note_left_of_center_and_faces_world_note() {
        let mut cam = GraphCamera::overview(GraphShape::World);
        let note = [0.6, -0.3, -0.7];
        cam.focus_point(GraphShape::World, VP, note);
        approx(cam.zoom, FOCUS_MIN_ZOOM, 1e-6);

        let q = cam.project(GraphShape::World, VP, note);
        let expected_clearance = (VP[0] * FOCUS_CARD_CLEARANCE_RATIO).min(FOCUS_CARD_CLEARANCE_MAX);
        approx(q.x, VP[0] * 0.5 - expected_clearance, 1e-2);
        approx(q.y, VP[1] * 0.5, 1e-2);
        let norm = (note[0] * note[0] + note[1] * note[1] + note[2] * note[2]).sqrt();
        approx(q.depth, norm, 1e-4);

        // Existing higher zoom is preserved up to FOCUS_MAX_ZOOM.
        cam.zoom = 6.5;
        let focused = cam.focus_point_pose(GraphShape::Brain, VP, [0.2, 0.1, 0.3]);
        approx(focused.zoom, FOCUS_MAX_ZOOM, 1e-6);
    }

    #[test]
    fn flight_uses_shortest_yaw_path_and_finishes_at_target() {
        let from = GraphCamera {
            yaw: 0.1,
            pitch: 0.0,
            zoom: 1.0,
            x: 0.0,
            y: 0.0,
        };
        let to = GraphCamera {
            yaw: TAU - 0.1,
            pitch: -0.5,
            zoom: 3.0,
            x: -80.0,
            y: 20.0,
        };
        let mut flight = CameraFlight::new(from, to, 1000.0);
        // Shortest turn from +0.1 to 2π - 0.1 is -0.2 rad, not +(2π - 0.2).
        approx(flight.to.yaw - flight.from.yaw, -0.2, 1e-5);

        let mid = flight.advance(500.0);
        assert!(!flight.is_finished());
        approx(mid.yaw, 0.0, 1e-5);
        approx(mid.zoom, 2.0, 1e-5);

        let end = flight.advance(500.0);
        assert!(flight.is_finished());
        approx(end.yaw, -0.1, 1e-5);
        approx(end.pitch, -0.5, 1e-5);
        approx(end.zoom, 3.0, 1e-5);
        approx(end.x, -80.0, 1e-4);
        approx(end.y, 20.0, 1e-4);
    }

    #[test]
    fn ambient_spin_and_mini_preview_match_shape_rules() {
        let mut brain = GraphCamera::overview(GraphShape::Brain);
        let mut phase = 0.0;
        brain.advance_spin(GraphShape::Brain, 1000.0, 1.0, &mut phase);
        approx(phase, 0.34, 1e-6);
        approx(brain.yaw, 0.105 * 0.34f32.sin(), 1e-6);

        let mut world = GraphCamera::overview(GraphShape::World);
        world.advance_spin(GraphShape::World, 1000.0, 1.0, &mut phase);
        approx(world.yaw, 0.05, 1e-6);

        let mut galaxy = GraphCamera::overview(GraphShape::Galaxy);
        galaxy.advance_spin(GraphShape::Galaxy, 1000.0, 1.0, &mut phase);
        approx(galaxy.yaw, 0.105, 1e-6);

        // Mini preview camera scales and pitches match graph.js.
        let mini_w = GraphCamera::mini_preview(GraphShape::World, 0.5);
        approx(mini_w.yaw, 0.5, 1e-6);
        approx(mini_w.pitch, -0.17, 1e-6);
        approx(
            mini_scale(GraphShape::Brain, [200.0, 100.0]),
            100.0 * 0.47 * 0.83,
            1e-5,
        );
        approx(
            mini_scale(GraphShape::Galaxy, [200.0, 100.0]),
            100.0 * 0.47 * 0.91,
            1e-5,
        );
        approx(
            mini_scale(GraphShape::World, [200.0, 100.0]),
            100.0 * 0.47,
            1e-5,
        );
    }
}

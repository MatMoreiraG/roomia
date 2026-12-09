//! A fisheye lens over the graph: the middle of the view looks bigger than the corners while the
//! world keeps its real size. Pure maths on screen points (pixels from the view's top left), with
//! no GPUI types.
//!
//! Radial Sarkar-Brown around the middle of the viewport: with `x = r / R`, `R` half the
//! diagonal, a point moves along its own direction to radius `g(x) * R`, where
//! `g(x) = (1 + d) x / (1 + d x)`. The corners (`x = 1`) stay where they are.

use super::graph_sim::Vec2;

/// The lens strength `d`: 0 is off (the identity), 0.6 the default.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Lens {
    pub d: f32,
}

impl Default for Lens {
    fn default() -> Self {
        Self { d: 0.6 }
    }
}

impl Lens {
    #[cfg(test)]
    pub const OFF: Lens = Lens { d: 0.0 };

    fn centre(viewport: Vec2) -> (Vec2, f32) {
        let half = [viewport[0] * 0.5, viewport[1] * 0.5];
        (half, (half[0] * half[0] + half[1] * half[1]).sqrt())
    }

    fn active(&self, radius: f32) -> bool {
        self.d > 0.0 && radius > 1e-6
    }

    /// A screen point seen through the lens.
    pub fn forward(&self, viewport: Vec2, p: Vec2) -> Vec2 {
        let (c, radius) = Self::centre(viewport);
        let v = [p[0] - c[0], p[1] - c[1]];
        let r = (v[0] * v[0] + v[1] * v[1]).sqrt();
        if !self.active(radius) || r < 1e-6 {
            return p;
        }
        let x = r / radius;
        let k = (1.0 + self.d) / (1.0 + self.d * x);
        [c[0] + v[0] * k, c[1] + v[1] * k]
    }

    /// The screen point that `forward` sends to `p`.
    pub fn inverse(&self, viewport: Vec2, p: Vec2) -> Vec2 {
        let (c, radius) = Self::centre(viewport);
        let v = [p[0] - c[0], p[1] - c[1]];
        let r = (v[0] * v[0] + v[1] * v[1]).sqrt();
        if !self.active(radius) || r < 1e-6 {
            return p;
        }
        let y = r / radius;
        // Past `y = (1 + d) / d` nothing maps there; keep the answer finite.
        let x = y / (1.0 + self.d - self.d * y).max(1e-3);
        let k = x / y;
        [c[0] + v[0] * k, c[1] + v[1] * k]
    }

    /// How much the lens enlarges things around `p` (a point before the lens): the geometric mean
    /// of the radial and the tangential stretch, `sqrt(g'(x) g(x) / x)`, which is
    /// `(1 + d) / (1 + d x)^1.5`. It is `1 + d` in the middle (no division by zero) and
    /// `1 / sqrt(1 + d)` at the corners.
    pub fn scale(&self, viewport: Vec2, p: Vec2) -> f32 {
        let (c, radius) = Self::centre(viewport);
        if !self.active(radius) {
            return 1.0;
        }
        let r = ((p[0] - c[0]).powi(2) + (p[1] - c[1]).powi(2)).sqrt();
        let x = r / radius;
        (1.0 + self.d) / (1.0 + self.d * x).powf(1.5)
    }

    /// The smallest stretch in any direction anywhere inside the view (the radial one at the
    /// corners), so a distance on screen is at most this many times shorter before the lens.
    pub fn least_stretch(&self) -> f32 {
        1.0 / (1.0 + self.d.max(0.0))
    }

    /// The largest scale: the middle's.
    pub fn most_scale(&self) -> f32 {
        1.0 + self.d.max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIEWPORTS: [Vec2; 4] = [
        [1200.0, 800.0],
        [300.0, 900.0],
        [640.0, 640.0],
        [2000.0, 120.0],
    ];

    fn grid(vp: Vec2) -> Vec<Vec2> {
        let mut points = Vec::new();
        for i in 0..=12 {
            for j in 0..=12 {
                points.push([vp[0] * i as f32 / 12.0, vp[1] * j as f32 / 12.0]);
            }
        }
        points
    }

    fn radius(vp: Vec2, p: Vec2) -> f32 {
        ((p[0] - vp[0] * 0.5).powi(2) + (p[1] - vp[1] * 0.5).powi(2)).sqrt()
    }

    #[test]
    fn inverse_undoes_forward_on_a_grid() {
        for d in [0.2, 0.6, 1.0] {
            let lens = Lens { d };
            for vp in VIEWPORTS {
                for p in grid(vp) {
                    let back = lens.inverse(vp, lens.forward(vp, p));
                    assert!((back[0] - p[0]).abs() < 1e-3, "{vp:?} {p:?} {back:?}");
                    assert!((back[1] - p[1]).abs() < 1e-3, "{vp:?} {p:?} {back:?}");
                }
            }
        }
    }

    #[test]
    fn forward_grows_with_the_radius() {
        let lens = Lens::default();
        for vp in VIEWPORTS {
            let mut last = -1.0;
            for step in 0..200 {
                let p = [vp[0] * 0.5 + step as f32 * vp[0] / 400.0, vp[1] * 0.5];
                let r = radius(vp, lens.forward(vp, p));
                assert!(r > last, "not monotone at step {step}");
                last = r;
            }
        }
    }

    #[test]
    fn the_corners_stay_and_the_middle_grows() {
        let lens = Lens::default();
        for vp in VIEWPORTS {
            for corner in [[0.0, 0.0], [vp[0], 0.0], [0.0, vp[1]], [vp[0], vp[1]]] {
                let at = lens.forward(vp, corner);
                assert!((at[0] - corner[0]).abs() < 1e-2 && (at[1] - corner[1]).abs() < 1e-2);
                assert!(lens.scale(vp, corner) < 1.0);
            }
            let middle = [vp[0] * 0.5, vp[1] * 0.5];
            assert_eq!(lens.forward(vp, middle), middle);
            assert!((lens.scale(vp, middle) - 1.6).abs() < 1e-4);
            assert!((lens.scale(vp, [0.0, 0.0]) - 0.79).abs() < 0.01);
            // Points inside the view move outwards.
            let p = [vp[0] * 0.6, vp[1] * 0.5];
            assert!(radius(vp, lens.forward(vp, p)) > radius(vp, p));
        }
    }

    #[test]
    fn scale_matches_the_numeric_stretch() {
        let lens = Lens::default();
        let vp = [1200.0, 800.0];
        let p = [900.0, 300.0];
        let h = 0.01;
        let at = lens.forward(vp, p);
        let along = lens.forward(vp, [p[0] + h, p[1]]);
        let across = lens.forward(vp, [p[0], p[1] + h]);
        // The local area ratio is the square of the scale.
        let area = ((along[0] - at[0]) * (across[1] - at[1])
            - (along[1] - at[1]) * (across[0] - at[0]))
            / (h * h);
        assert!((lens.scale(vp, p).powi(2) - area).abs() < 0.01);
    }

    #[test]
    fn a_lens_of_zero_is_the_identity() {
        let lens = Lens { d: 0.0 };
        for vp in VIEWPORTS {
            for p in grid(vp) {
                assert_eq!(lens.forward(vp, p), p);
                assert_eq!(lens.inverse(vp, p), p);
                assert_eq!(lens.scale(vp, p), 1.0);
            }
        }
        assert_eq!(Lens::OFF, lens);
    }
}

//! Fixed 3D point clouds for the Brain, World and Galaxy memory graphs.
//!
//! Pure geometry with no drawing code, ported from the approved mockup (`graph.js` and `world.js`).
//! Each shape is complete from the start regardless of how many notes exist: [`ShapeCloud::build`]
//! returns the decorative dot cloud grouped into `1..=MAX_REGIONS` regions (plus the dotted ocean
//! sphere for [`GraphShape::World`]), and [`ShapeCloud::note_position`] returns a stable 3D
//! position for any note given its region and identity.

mod world;

use std::{f32::consts::TAU, sync::OnceLock};

pub use world::CONTINENT_NAMES;

/// A 3D point in shape space (`+x` right, `+y` down, `+z` toward the viewer).
pub type Vec3 = [f32; 3];

/// Maximum number of regions supported by the app.
pub const MAX_REGIONS: usize = 14;

/// Number of natural base sections in the Brain (lobes) and World (continents).
pub const BASE_REGIONS: usize = 8;

/// Names of the eight base Brain sections, in lobe order.
pub const ANATOMY_NAMES: [&str; BASE_REGIONS] = [
    "Frontal pole",
    "Upper frontal",
    "Parietal",
    "Occipital",
    "Lower frontal",
    "Temporal",
    "Cerebellum",
    "Brainstem",
];

/// Default spiral twist (radians per unit radius) for [`GraphShape::Galaxy`].
const GALAXY_TWIST: f32 = 3.25;
/// Decorative star count for a complete [`GraphShape::Galaxy`] cloud.
const GALAXY_DOTS: usize = 3200;
/// Radius of the [`GraphShape::World`] sphere.
const GLOBE_RADIUS: f32 = 0.98;

/// Steps a vault's notes are counted in when sizing the Brain's regions. A region's patch changes
/// only when its share of the notes crosses a step, so most edits move no note.
const SURFACE_STEPS: usize = 40;

const BRAIN_W: usize = 600;
const BRAIN_H: usize = 460;
const WORLD_W: usize = 1440;
const WORLD_H: usize = 720;

/// Lateral cortex, temporal lobe, cerebellum and brainstem masks in 600x460 space.
const BRAIN_LOBES: [&str; BASE_REGIONS] = [
    "M15 213 Q5 178 35 158 Q26 127 67 110 Q66 83 104 76 Q110 50 161 49 C188 65 148 88 174 110 S206 129 191 159 Q186 179 146 175 C121 170 115 204 86 198 S54 229 15 213Z",
    "M172 44 Q188 23 226 26 Q249 3 288 18 Q314 7 344 24 C304 43 344 74 301 97 C270 114 315 145 286 169 Q265 181 244 176 Q213 166 194 178 C222 131 205 125 183 106 S212 66 172 44Z",
    "M354 25 Q397 14 427 44 Q467 38 485 70 Q526 73 537 116 Q489 95 468 138 T420 147 C386 121 378 177 343 172 Q321 166 292 180 C323 144 283 119 311 102 C355 79 318 48 354 25Z",
    "M546 129 Q575 137 570 170 Q599 185 585 222 Q601 249 571 269 Q568 306 518 308 C487 305 485 281 447 280 L383 280 Q431 256 418 224 T451 185 Q472 181 464 156 C487 144 484 102 546 129Z",
    "M17 222 C55 236 65 205 86 207 S121 182 148 184 Q180 187 205 181 Q242 180 255 201 C260 223 178 204 165 257 Q154 294 128 286 Q95 312 64 280 Q30 285 29 256 Q4 249 17 222Z",
    "M174 265 C189 213 276 239 264 194 Q297 182 340 181 C384 188 393 134 418 158 Q438 175 456 160 Q461 174 437 179 C373 206 461 235 360 281 Q330 292 306 311 Q269 335 243 316 C198 339 158 302 174 265Z",
    "M365 295 C410 279 476 288 506 314 Q544 330 517 354 Q508 389 466 385 Q438 407 404 382 Q363 378 358 350 Q338 321 365 295Z",
    "M299 326 Q310 312 348 300 Q328 353 391 385 L416 440 Q395 457 371 448 L340 405 Q292 376 299 326Z",
];

/// Cortical and cerebellar grooves carved out of the Brain masks as negative space.
const BRAIN_SULCI: &str = "\
  M42 149 Q67 159 98 116 T159 92 M91 124 Q121 129 106 149 T132 171 \
  M60 209 C56 145 135 169 112 183 M209 34 Q211 71 242 66 T257 106 Q251 123 274 141 \
  M293 28 C300 53 258 46 260 66 M196 114 C268 90 201 163 250 171 \
  M379 31 C401 81 340 80 354 112 S387 108 401 128 M451 56 C406 47 436 101 399 98 \
  M488 79 Q440 85 456 129 M558 171 Q528 155 500 192 T461 211 Q431 218 456 246 \
  M572 235 C525 269 536 191 493 225 S512 277 522 294 M67 217 C52 264 97 243 120 222 T177 199 \
  M138 280 Q148 259 108 242 M196 274 C233 247 253 283 278 233 S346 239 387 184 \
  M263 313 C236 260 316 293 333 248 S380 248 407 218 M349 263 Q372 230 391 253 \
  M354 320 Q404 290 505 328 M354 341 Q389 316 523 348 M381 362 Q422 345 510 365";

/// One of the three 3D memory graph shapes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GraphShape {
    #[default]
    Brain,
    World,
    Galaxy,
}

/// A complete 3D point cloud for one [`GraphShape`] partitioned into `1..=MAX_REGIONS` regions.
#[derive(Clone, Debug, PartialEq)]
pub struct ShapeCloud {
    pub shape: GraphShape,
    /// Decorative 3D dots grouped by region index (`0..region_count`).
    pub regions: Vec<Vec<Vec3>>,
    /// Non-region context dots: the dotted ocean sphere for [`GraphShape::World`], empty otherwise.
    pub background: Vec<Vec3>,
    /// Representative 3D centroid per region, in the same order as `regions`.
    pub centroids: Vec<Vec3>,
    /// Number of spiral arms used when `shape == GraphShape::Galaxy`.
    galaxy_arms: usize,
}

impl ShapeCloud {
    /// Builds the complete 3D decorative dot cloud for `shape` with `region_count` regions
    /// (clamped to `1..=MAX_REGIONS`).
    pub fn build(shape: GraphShape, region_count: usize) -> Self {
        let count = region_count.clamp(1, MAX_REGIONS);
        match shape {
            GraphShape::Brain => build_brain(count),
            GraphShape::World => build_world(count),
            GraphShape::Galaxy => build_galaxy(count),
        }
    }

    /// [`Self::build`], except that a Brain given `shares` (one per region, from
    /// [`surface_shares`]) divides its surface in those proportions instead of by lobe. The
    /// outline and the hemispheres are the same either way.
    pub fn build_shared(shape: GraphShape, region_count: usize, shares: &[u16]) -> Self {
        if shape == GraphShape::Brain && !shares.is_empty() {
            brain_cloud(spread_regions(brain_base(), shares))
        } else {
            Self::build(shape, region_count)
        }
    }

    /// Number of regions in this cloud (`1..=MAX_REGIONS`).
    pub fn region_count(&self) -> usize {
        self.regions.len()
    }

    /// Stable 3D position for a note given its region index and string identity (e.g. vault path).
    #[allow(dead_code)]
    pub fn note_position(&self, region: usize, identity: &str) -> Vec3 {
        self.note_position_id(region, identity_hash(identity))
    }

    /// Stable 3D position for a note given its region index and numeric identity hash.
    pub fn note_position_id(&self, region: usize, id: u64) -> Vec3 {
        let count = self.regions.len().max(1);
        let r = region % count;
        match self.shape {
            GraphShape::Galaxy => {
                let arms = self.galaxy_arms.max(count);
                let arms_for_region = (arms - 1 - r) / count + 1;
                let pick = (splitmix64(id ^ 0x9e37_79b9_7f4a_7c15) as usize) % arms_for_region;
                let arm = r + pick * count;
                let u = unit_f32(id);
                let v = unit_f32(id.wrapping_add(0x1000_0001));
                let w = unit_f32(id.wrapping_add(0x2000_0003));
                let k = unit_f32(id.wrapping_add(0x3000_0007));
                galaxy_point(arm, arms, u, v, w, k)
            }
            GraphShape::Brain => {
                let dots = &self.regions[r];
                if dots.is_empty() {
                    return [0.0, 0.0, 0.0];
                }
                let idx = (splitmix64(id) as usize) % dots.len();
                let base = dots[idx];
                // Subtle deterministic offset so two notes sharing a sample dot remain distinct.
                let jx = (unit_f32(id.wrapping_add(11)) - 0.5) * 0.006;
                let jy = (unit_f32(id.wrapping_add(23)) - 0.5) * 0.006;
                let jz = (unit_f32(id.wrapping_add(37)) - 0.5) * 0.006;
                [base[0] + jx, base[1] + jy, base[2] + jz]
            }
            GraphShape::World => {
                let dots = &self.regions[r];
                if dots.is_empty() {
                    return [0.0, 0.0, GLOBE_RADIUS];
                }
                let idx = (splitmix64(id) as usize) % dots.len();
                let base = dots[idx];
                let w = unit_f32(id ^ 0x517c_c1b7_2722_0a95);
                let lift = 1.0 + 0.045 * w;
                [base[0] * lift, base[1] * lift, base[2] * lift]
            }
        }
    }
}

/// FNV-1a 64-bit hash over a note's stable identity string.
pub fn identity_hash(identity: &str) -> u64 {
    identity.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Maps longitude and latitude (degrees) onto a sphere of radius `radius`, matching `graph.js`.
pub fn sphere(lon_deg: f32, lat_deg: f32, radius: f32) -> Vec3 {
    let rad = std::f32::consts::PI / 180.0;
    let a = (lon_deg - 3.0) * rad;
    let b = lat_deg * rad;
    [
        radius * a.sin() * b.cos(),
        -radius * b.sin(),
        radius * a.cos() * b.cos(),
    ]
}

/// Mirrors a base Brain tissue point onto one hemisphere (`side = -1.0` or `+1.0`), aligning
/// both hemispheres in profile without flattening their depth.
pub fn anatomy(point: Vec3, side: f32) -> Vec3 {
    let [x, y, z] = point;
    let depth = side * z;
    let k = 1.0 - depth / 4.8;
    [x * k, y * k, depth]
}

/// Maps `(u, v, w, k)` in `[0, 1)` to a 3D point on spiral arm `arm` of `arms`.
pub fn galaxy_point(arm: usize, arms: usize, u: f32, v: f32, w: f32, k: f32) -> Vec3 {
    let arms = arms.max(1) as f32;
    let r = 0.012 + u.powf(0.84) * 1.12;
    let angle = (arm as f32) * TAU / arms + r * GALAXY_TWIST + (w + v - 1.0) * 0.32;
    let height = (k - 0.5) * (0.034 + 0.15 * (1.0 - u).powi(3)) + 0.034 * r * (2.0 * angle).sin();
    [r * angle.cos(), height, r * angle.sin()]
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn unit_f32(seed: u64) -> f32 {
    ((splitmix64(seed) >> 40) as f32) * (1.0 / 16_777_216.0)
}

fn shuffle(dots: &mut [Vec3], seed: u64) {
    for i in (1..dots.len()).rev() {
        let j = (splitmix64(seed.wrapping_add(i as u64)) as usize) % (i + 1);
        dots.swap(i, j);
    }
}

fn centroid(points: &[Vec3]) -> Vec3 {
    if points.is_empty() {
        return [0.0, 0.0, 0.0];
    }
    let mut sum = [0.0f64; 3];
    for p in points {
        sum[0] += f64::from(p[0]);
        sum[1] += f64::from(p[1]);
        sum[2] += f64::from(p[2]);
    }
    let inv = 1.0 / points.len() as f64;
    [
        (sum[0] * inv) as f32,
        (sum[1] * inv) as f32,
        (sum[2] * inv) as f32,
    ]
}

/// Groups 8 base point clouds into `count` (`1..=MAX_REGIONS`) non-empty spatial regions while
/// preserving every dot. When `count < 8`, adjacent base regions merge; when `count > 8`, the
/// largest region splits along its widest spatial axis (`axes` is 2 for Brain's 2D silhouette or
/// 3 for World's 3D sphere).
fn partition_regions(
    base: &[Vec<Vec3>; BASE_REGIONS],
    count: usize,
    axes: usize,
) -> Vec<Vec<Vec3>> {
    if count == BASE_REGIONS {
        return base.to_vec();
    }
    if count < BASE_REGIONS {
        let mut merged = vec![Vec::new(); count];
        for (i, pts) in base.iter().enumerate() {
            let slot = (i * count) / BASE_REGIONS;
            merged[slot].extend_from_slice(pts);
        }
        return merged;
    }
    let mut parts: Vec<Vec<Vec3>> = base.to_vec();
    while parts.len() < count {
        let largest = (0..parts.len())
            .max_by_key(|&i| parts[i].len())
            .unwrap_or(0);
        if parts[largest].len() < 2 {
            break;
        }
        let mut pts = parts.swap_remove(largest);
        let axis = widest_axis(&pts, axes);
        pts.sort_by(|a, b| a[axis].total_cmp(&b[axis]));
        let mid = pts.len() / 2;
        let right = pts.split_off(mid);
        parts.push(pts);
        parts.push(right);
    }
    for (i, part) in parts.iter_mut().enumerate() {
        shuffle(part, 0x7061_7274_u64.wrapping_mul((i + 1) as u64));
    }
    parts
}

fn widest_axis(pts: &[Vec3], axes: usize) -> usize {
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    for p in pts {
        for d in 0..axes {
            lo[d] = lo[d].min(p[d]);
            hi[d] = hi[d].max(p[d]);
        }
    }
    (0..axes)
        .max_by(|&a, &b| (hi[a] - lo[a]).total_cmp(&(hi[b] - lo[b])))
        .unwrap_or(0)
}

/// Each region's part of the Brain's surface for `populations` notes per region: proportional to
/// its notes, with one step more so that a small folder still has a patch. Empty for a vault
/// without notes, which keeps the anatomical lobes.
pub fn surface_shares(populations: &[usize]) -> Vec<u16> {
    let total: usize = populations.iter().sum();
    if total == 0 {
        return Vec::new();
    }
    populations
        .iter()
        .map(|&notes| 1 + ((notes * SURFACE_STEPS + total / 2) / total) as u16)
        .collect()
}

/// Cuts the whole Brain surface into one compact patch per share, in region order.
fn spread_regions(base: &[Vec<Vec3>; BASE_REGIONS], shares: &[u16]) -> Vec<Vec<Vec3>> {
    let mut dots: Vec<Vec3> = base.iter().flatten().copied().collect();
    let mut parts = vec![Vec::new(); shares.len()];
    bisect(&mut dots, shares, &mut parts);
    parts
}

/// Halves the shares by weight and the dots across their widest side in the same ratio, until
/// each share has its own patch. `shares` are positive and as many as `parts`.
fn bisect(dots: &mut [Vec3], shares: &[u16], parts: &mut [Vec<Vec3>]) {
    if let [part] = parts {
        *part = dots.to_vec();
        return;
    }
    let total: usize = shares.iter().map(|&share| usize::from(share)).sum();
    let (mut split, mut left) = (1, usize::from(shares[0]));
    while split + 1 < shares.len() && 2 * left + usize::from(shares[split]) <= total {
        left += usize::from(shares[split]);
        split += 1;
    }
    let axis = widest_axis(dots, 2);
    dots.sort_by(|a, b| a[axis].total_cmp(&b[axis]));
    let (near, far) = dots.split_at_mut(dots.len() * left / total);
    let (first, rest) = parts.split_at_mut(split);
    bisect(near, &shares[..split], first);
    bisect(far, &shares[split..], rest);
}

fn build_brain(region_count: usize) -> ShapeCloud {
    brain_cloud(partition_regions(brain_base(), region_count, 2))
}

/// The Brain with `grouped` as its regions, each mirrored onto both hemispheres.
fn brain_cloud(grouped: Vec<Vec<Vec3>>) -> ShapeCloud {
    let regions: Vec<Vec<Vec3>> = grouped
        .into_iter()
        .enumerate()
        .map(|(r, pts)| {
            let mut both = Vec::with_capacity(pts.len() * 2);
            for p in &pts {
                both.push(anatomy(*p, -1.0));
                both.push(anatomy(*p, 1.0));
            }
            shuffle(&mut both, 0x6272_6169_6e00_u64.wrapping_add(r as u64));
            both
        })
        .collect();
    let centroids = regions.iter().map(|pts| centroid(pts)).collect();
    ShapeCloud {
        shape: GraphShape::Brain,
        regions,
        background: Vec::new(),
        centroids,
        galaxy_arms: 0,
    }
}

fn build_world(region_count: usize) -> ShapeCloud {
    let base = world_base();
    let regions = partition_regions(base, region_count, 3);
    let centroids = regions
        .iter()
        .map(|pts| {
            let c = centroid(pts);
            let len = (c[0] * c[0] + c[1] * c[1] + c[2] * c[2]).sqrt();
            if len > 1e-6 {
                [
                    c[0] / len * GLOBE_RADIUS,
                    c[1] / len * GLOBE_RADIUS,
                    c[2] / len * GLOBE_RADIUS,
                ]
            } else {
                [0.0, 0.0, GLOBE_RADIUS]
            }
        })
        .collect();
    ShapeCloud {
        shape: GraphShape::World,
        regions,
        background: world_sea().clone(),
        centroids,
        galaxy_arms: 0,
    }
}

fn build_galaxy(region_count: usize) -> ShapeCloud {
    // Keep at least four spiral arms for 1- or 2-region vaults so the galaxy stays full.
    let arms = if region_count < 3 { 4 } else { region_count };
    let mut regions = vec![Vec::new(); region_count];
    for i in 0..GALAXY_DOTS {
        let arm = i % arms;
        let region = arm % region_count;
        let seed = (i as u64).wrapping_mul(4).wrapping_add(1);
        let u = unit_f32(seed);
        let v = unit_f32(seed + 1);
        let w = unit_f32(seed + 2);
        let k = unit_f32(seed + 3);
        regions[region].push(galaxy_point(arm, arms, u, v, w, k));
    }
    let centroids = regions.iter().map(|pts| centroid(pts)).collect();
    ShapeCloud {
        shape: GraphShape::Galaxy,
        regions,
        background: Vec::new(),
        centroids,
        galaxy_arms: arms,
    }
}

fn brain_base() -> &'static [Vec<Vec3>; BASE_REGIONS] {
    static CACHE: OnceLock<[Vec<Vec3>; BASE_REGIONS]> = OnceLock::new();
    CACHE.get_or_init(sample_brain_lobes)
}

fn world_base() -> &'static [Vec<Vec3>; BASE_REGIONS] {
    static CACHE: OnceLock<[Vec<Vec3>; BASE_REGIONS]> = OnceLock::new();
    CACHE.get_or_init(sample_world_continents)
}

fn world_sea() -> &'static Vec<Vec3> {
    static CACHE: OnceLock<Vec<Vec3>> = OnceLock::new();
    CACHE.get_or_init(sample_world_sea)
}

fn sample_world_sea() -> Vec<Vec3> {
    let rad = std::f32::consts::PI / 180.0;
    let mut sea = Vec::new();
    let mut lat = -88.0f32;
    while lat < 90.0 {
        let count = ((360.0 * (lat * rad).cos() / 2.14).round() as usize).max(1);
        for i in 0..count {
            let lon = (i as f32 + 0.5) * 360.0 / count as f32;
            sea.push(sphere(lon, lat, GLOBE_RADIUS));
        }
        lat += 2.14;
    }
    sea
}

fn sample_brain_lobes() -> [Vec<Vec3>; BASE_REGIONS] {
    let sulci = flatten_svg_paths(BRAIN_SULCI);
    let mut mask = vec![false; BRAIN_W * BRAIN_H];
    std::array::from_fn(|g| {
        mask.fill(false);
        let rings = flatten_svg_paths(BRAIN_LOBES[g]);
        rasterize_nonzero(&rings, BRAIN_W, BRAIN_H, &mut mask);
        carve_polylines(&sulci, 3.25, BRAIN_W, BRAIN_H, &mut mask);
        let inside = |x: f32, y: f32| -> bool {
            let xi = x.floor() as isize;
            let yi = y.floor() as isize;
            if xi < 0 || yi < 0 || xi >= BRAIN_W as isize || yi >= BRAIN_H as isize {
                return false;
            }
            mask[yi as usize * BRAIN_W + xi as usize]
        };

        let gap = 4.1f32;
        let mut dots = Vec::new();
        let mut row = 0usize;
        let mut y = gap * 0.5;
        while y < BRAIN_H as f32 {
            let mut x = gap * if row % 2 == 1 { 0.75 } else { 0.25 };
            let mut col = 0usize;
            while x < BRAIN_W as f32 {
                let seed = ((g as u64) << 40) | ((row as u64) << 20) | (col as u64);
                let bx = x + (unit_f32(seed.wrapping_mul(2)) - 0.5) * gap * 0.48;
                let by = y + (unit_f32(seed.wrapping_mul(2) + 1) - 0.5) * gap * 0.48;
                if inside(bx, by) {
                    let u = (bx - 300.0) / 262.0;
                    let v = (by - 229.0) / 262.0;
                    let depth = if g == 7 {
                        0.105
                    } else if g == 6 {
                        0.38 * (1.0 - ((bx - 439.0) / 98.0).powi(2) - ((by - 339.0) / 60.0).powi(2))
                            .max(0.04)
                            .sqrt()
                    } else {
                        0.64 * (1.0 - (u / 1.13).powi(2) - ((by - 170.0) / 174.0).powi(2))
                            .max(0.035)
                            .sqrt()
                    };
                    let mut ridge = 0u32;
                    for d in [4.0f32, 9.0, 15.0] {
                        for (a, b) in [(d, 0.0), (-d, 0.0), (0.0, d), (0.0, -d)] {
                            if inside(bx + a, by + b) {
                                ridge += 1;
                            }
                        }
                    }
                    let z = depth * (0.5 + 0.042 * ridge as f32)
                        + 0.022 * (bx * 0.13 + (by * 0.16).sin() * 2.0).sin();
                    dots.push([u, v, z]);
                }
                x += gap;
                col += 1;
            }
            y += gap * 0.88;
            row += 1;
        }
        shuffle(&mut dots, 0x6c6f_6265_u64.wrapping_add(g as u64 * 3200));
        dots
    })
}

fn sample_world_continents() -> [Vec<Vec3>; BASE_REGIONS] {
    let rad = std::f32::consts::PI / 180.0;
    let mut mask = vec![false; WORLD_W * WORLD_H];
    std::array::from_fn(|g| {
        mask.fill(false);
        let rings: Vec<Vec<[f32; 2]>> = world::continent_rings(g)
            .into_iter()
            .map(|ring| {
                ring.into_iter()
                    .map(|[lon, lat]| [lon * 4.0 + 720.0, -lat * 4.0 + 360.0])
                    .collect()
            })
            .collect();
        rasterize_nonzero(&rings, WORLD_W, WORLD_H, &mut mask);
        let inside = |x: f32, y: f32| -> bool {
            let xi = x.floor() as isize;
            let yi = y.floor() as isize;
            if xi < 0 || yi < 0 || xi >= WORLD_W as isize || yi >= WORLD_H as isize {
                return false;
            }
            mask[yi as usize * WORLD_W + xi as usize]
        };

        let gap = 3.55f32;
        let mut dots = Vec::new();
        let mut row = 0usize;
        let mut y = gap * 0.5;
        while y < WORLD_H as f32 {
            let lat_deg = 90.0 - y / 4.0;
            let cos_lat = (lat_deg * rad).cos().max(0.02);
            let dx = gap / cos_lat;
            let mut x = dx * if row % 2 == 1 { 0.75 } else { 0.25 };
            let mut col = 0usize;
            while x < WORLD_W as f32 {
                let seed = ((g as u64) << 40) | ((row as u64) << 20) | (col as u64);
                let bx = x + (unit_f32(seed.wrapping_mul(2)) - 0.5) * dx * 0.19;
                let by = y + (unit_f32(seed.wrapping_mul(2) + 1) - 0.5) * gap * 0.19;
                if inside(bx, by) {
                    dots.push(sphere(bx / 4.0 - 180.0, 90.0 - by / 4.0, GLOBE_RADIUS));
                }
                x += dx;
                col += 1;
            }
            y += gap * 0.88;
            row += 1;
        }
        shuffle(&mut dots, 0x6c61_6e64_u64.wrapping_add(g as u64 * 3200));
        dots
    })
}

/// Scanline-fills closed polygon rings onto `mask` using the non-zero winding rule.
fn rasterize_nonzero(rings: &[Vec<[f32; 2]>], width: usize, height: usize, mask: &mut [bool]) {
    let mut rows: Vec<Vec<(f32, i32)>> = vec![Vec::new(); height];
    for ring in rings {
        if ring.len() < 3 {
            continue;
        }
        for i in 0..ring.len() {
            let [x0, y0] = ring[i];
            let [x1, y1] = ring[(i + 1) % ring.len()];
            if (y1 - y0).abs() < 1e-6 {
                continue;
            }
            let (ymin, ymax, dir) = if y0 < y1 { (y0, y1, 1) } else { (y1, y0, -1) };
            let first = ((ymin - 0.5).ceil() as isize).max(0) as usize;
            let last = ((ymax - 0.5).floor() as isize).min(height as isize - 1);
            if last < first as isize {
                continue;
            }
            let inv_dy = 1.0 / (y1 - y0);
            for (y, row) in rows
                .iter_mut()
                .enumerate()
                .take(last as usize + 1)
                .skip(first)
            {
                let sy = y as f32 + 0.5;
                if sy >= ymin && sy < ymax {
                    let x = x0 + (sy - y0) * inv_dy * (x1 - x0);
                    row.push((x, dir));
                }
            }
        }
    }
    for (y, hits) in rows.iter_mut().enumerate() {
        if hits.is_empty() {
            continue;
        }
        hits.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut winding = 0i32;
        let mut prev_x = 0.0f32;
        for &(x, dir) in hits.iter() {
            if winding != 0 {
                let x_start = ((prev_x - 0.5).ceil() as isize).max(0) as usize;
                let x_end = ((x - 0.5).floor() as isize).min(width as isize - 1);
                if x_end >= x_start as isize {
                    let base = y * width;
                    for px in x_start..=x_end as usize {
                        mask[base + px] = true;
                    }
                }
            }
            winding += dir;
            prev_x = x;
        }
    }
}

/// Clears every pixel within `radius` of any polyline segment in `lines`.
fn carve_polylines(
    lines: &[Vec<[f32; 2]>],
    radius: f32,
    width: usize,
    height: usize,
    mask: &mut [bool],
) {
    let r2 = radius * radius;
    for line in lines {
        for seg in line.windows(2) {
            let [x0, y0] = seg[0];
            let [x1, y1] = seg[1];
            let min_x = ((x0.min(x1) - radius).floor() as isize).max(0) as usize;
            let max_x = ((x0.max(x1) + radius).ceil() as isize).min(width as isize - 1);
            let min_y = ((y0.min(y1) - radius).floor() as isize).max(0) as usize;
            let max_y = ((y0.max(y1) + radius).ceil() as isize).min(height as isize - 1);
            if max_x < min_x as isize || max_y < min_y as isize {
                continue;
            }
            let dx = x1 - x0;
            let dy = y1 - y0;
            let len2 = dx * dx + dy * dy;
            for py in min_y..=max_y as usize {
                let cy = py as f32 + 0.5;
                let row = py * width;
                for px in min_x..=max_x as usize {
                    if !mask[row + px] {
                        continue;
                    }
                    let cx = px as f32 + 0.5;
                    let t = if len2 > 1e-6 {
                        (((cx - x0) * dx + (cy - y0) * dy) / len2).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let ddx = cx - (x0 + t * dx);
                    let ddy = cy - (y0 + t * dy);
                    if ddx * ddx + ddy * ddy <= r2 {
                        mask[row + px] = false;
                    }
                }
            }
        }
    }
}

/// Flattens an SVG path string containing absolute `M`, `L`, `Q`, `T`, `C`, `S`, `Z` commands into
/// polylines.
fn flatten_svg_paths(d: &str) -> Vec<Vec<[f32; 2]>> {
    const CURVE_STEPS: usize = 20;
    let bytes = d.as_bytes();
    let mut pos = 0usize;
    let mut paths: Vec<Vec<[f32; 2]>> = Vec::new();
    let mut current: Vec<[f32; 2]> = Vec::new();
    let mut cur = [0.0f32, 0.0];
    let mut start = [0.0f32, 0.0];
    let mut last_ctrl = [0.0f32, 0.0];
    let mut last_cmd = b' ';
    let mut cmd = b' ';

    let skip_ws = |pos: &mut usize| {
        while *pos < bytes.len() && (bytes[*pos].is_ascii_whitespace() || bytes[*pos] == b',') {
            *pos += 1;
        }
    };
    let next_num = |pos: &mut usize| -> Option<f32> {
        skip_ws(pos);
        if *pos >= bytes.len() {
            return None;
        }
        let b = bytes[*pos];
        if !(b.is_ascii_digit() || b == b'-' || b == b'+' || b == b'.') {
            return None;
        }
        let start_i = *pos;
        if b == b'-' || b == b'+' {
            *pos += 1;
        }
        while *pos < bytes.len() && (bytes[*pos].is_ascii_digit() || bytes[*pos] == b'.') {
            *pos += 1;
        }
        d[start_i..*pos].parse::<f32>().ok()
    };

    loop {
        skip_ws(&mut pos);
        if pos >= bytes.len() {
            break;
        }
        if bytes[pos].is_ascii_alphabetic() {
            cmd = bytes[pos];
            pos += 1;
        }
        match cmd {
            b'M' => {
                if !current.is_empty() {
                    paths.push(std::mem::take(&mut current));
                }
                let (Some(x), Some(y)) = (next_num(&mut pos), next_num(&mut pos)) else {
                    break;
                };
                cur = [x, y];
                start = cur;
                current.push(cur);
                last_cmd = b'M';
                cmd = b'L';
            }
            b'L' => {
                let (Some(x), Some(y)) = (next_num(&mut pos), next_num(&mut pos)) else {
                    break;
                };
                cur = [x, y];
                current.push(cur);
                last_cmd = b'L';
            }
            b'Q' => {
                let (Some(cx), Some(cy), Some(x), Some(y)) = (
                    next_num(&mut pos),
                    next_num(&mut pos),
                    next_num(&mut pos),
                    next_num(&mut pos),
                ) else {
                    break;
                };
                let p0 = cur;
                let p1 = [cx, cy];
                let p2 = [x, y];
                for s in 1..=CURVE_STEPS {
                    let t = s as f32 / CURVE_STEPS as f32;
                    let mt = 1.0 - t;
                    current.push([
                        mt * mt * p0[0] + 2.0 * mt * t * p1[0] + t * t * p2[0],
                        mt * mt * p0[1] + 2.0 * mt * t * p1[1] + t * t * p2[1],
                    ]);
                }
                cur = p2;
                last_ctrl = p1;
                last_cmd = b'Q';
            }
            b'T' => {
                let (Some(x), Some(y)) = (next_num(&mut pos), next_num(&mut pos)) else {
                    break;
                };
                let p0 = cur;
                let p1 = if last_cmd == b'Q' || last_cmd == b'T' {
                    [2.0 * cur[0] - last_ctrl[0], 2.0 * cur[1] - last_ctrl[1]]
                } else {
                    cur
                };
                let p2 = [x, y];
                for s in 1..=CURVE_STEPS {
                    let t = s as f32 / CURVE_STEPS as f32;
                    let mt = 1.0 - t;
                    current.push([
                        mt * mt * p0[0] + 2.0 * mt * t * p1[0] + t * t * p2[0],
                        mt * mt * p0[1] + 2.0 * mt * t * p1[1] + t * t * p2[1],
                    ]);
                }
                cur = p2;
                last_ctrl = p1;
                last_cmd = b'T';
            }
            b'C' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x), Some(y)) = (
                    next_num(&mut pos),
                    next_num(&mut pos),
                    next_num(&mut pos),
                    next_num(&mut pos),
                    next_num(&mut pos),
                    next_num(&mut pos),
                ) else {
                    break;
                };
                let p0 = cur;
                let p1 = [x1, y1];
                let p2 = [x2, y2];
                let p3 = [x, y];
                for s in 1..=CURVE_STEPS {
                    let t = s as f32 / CURVE_STEPS as f32;
                    let mt = 1.0 - t;
                    current.push([
                        mt * mt * mt * p0[0]
                            + 3.0 * mt * mt * t * p1[0]
                            + 3.0 * mt * t * t * p2[0]
                            + t * t * t * p3[0],
                        mt * mt * mt * p0[1]
                            + 3.0 * mt * mt * t * p1[1]
                            + 3.0 * mt * t * t * p2[1]
                            + t * t * t * p3[1],
                    ]);
                }
                cur = p3;
                last_ctrl = p2;
                last_cmd = b'C';
            }
            b'S' => {
                let (Some(x2), Some(y2), Some(x), Some(y)) = (
                    next_num(&mut pos),
                    next_num(&mut pos),
                    next_num(&mut pos),
                    next_num(&mut pos),
                ) else {
                    break;
                };
                let p0 = cur;
                let p1 = if last_cmd == b'C' || last_cmd == b'S' {
                    [2.0 * cur[0] - last_ctrl[0], 2.0 * cur[1] - last_ctrl[1]]
                } else {
                    cur
                };
                let p2 = [x2, y2];
                let p3 = [x, y];
                for s in 1..=CURVE_STEPS {
                    let t = s as f32 / CURVE_STEPS as f32;
                    let mt = 1.0 - t;
                    current.push([
                        mt * mt * mt * p0[0]
                            + 3.0 * mt * mt * t * p1[0]
                            + 3.0 * mt * t * t * p2[0]
                            + t * t * t * p3[0],
                        mt * mt * mt * p0[1]
                            + 3.0 * mt * mt * t * p1[1]
                            + 3.0 * mt * t * t * p2[1]
                            + t * t * t * p3[1],
                    ]);
                }
                cur = p3;
                last_ctrl = p2;
                last_cmd = b'S';
            }
            b'Z' | b'z' => {
                cur = start;
                if !current.is_empty() {
                    paths.push(std::mem::take(&mut current));
                }
                last_cmd = b'Z';
            }
            _ => break,
        }
    }
    if !current.is_empty() {
        paths.push(current);
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_finite(p: Vec3) -> bool {
        p[0].is_finite() && p[1].is_finite() && p[2].is_finite()
    }

    #[test]
    fn every_shape_is_complete_for_all_region_counts_up_to_fourteen() {
        for shape in [GraphShape::Brain, GraphShape::World, GraphShape::Galaxy] {
            let baseline_total: usize = ShapeCloud::build(shape, BASE_REGIONS)
                .regions
                .iter()
                .map(Vec::len)
                .sum();
            assert!(baseline_total > 1000, "{shape:?} should be a dense cloud");

            for requested in [0, 1, 2, 3, 5, 8, 11, MAX_REGIONS, MAX_REGIONS + 5] {
                let cloud = ShapeCloud::build(shape, requested);
                let expected_regions = requested.clamp(1, MAX_REGIONS);
                assert_eq!(cloud.region_count(), expected_regions);
                assert_eq!(cloud.centroids.len(), expected_regions);
                for (r, dots) in cloud.regions.iter().enumerate() {
                    assert!(
                        !dots.is_empty(),
                        "{shape:?} region {r} empty for count {requested}"
                    );
                    assert!(dots.iter().copied().all(is_finite));
                }
                assert!(cloud.centroids.iter().copied().all(is_finite));
                let total: usize = cloud.regions.iter().map(Vec::len).sum();
                assert_eq!(
                    total, baseline_total,
                    "{shape:?} total dot count changed for {requested} regions"
                );
            }
        }
    }

    #[test]
    fn clouds_and_note_positions_are_deterministic_and_stable() {
        for shape in [GraphShape::Brain, GraphShape::World, GraphShape::Galaxy] {
            let a = ShapeCloud::build(shape, 10);
            let b = ShapeCloud::build(shape, 10);
            assert_eq!(a, b);

            let p1 = a.note_position(3, "decisions/graph-shape.md");
            let p2 = b.note_position(3, "decisions/graph-shape.md");
            assert_eq!(p1, p2);
            assert!(is_finite(p1));

            let p3 = a.note_position(3, "decisions/other-note.md");
            assert_ne!(p1, p3);

            // Out-of-range region wraps safely without panicking.
            let wrapped = a.note_position(23, "decisions/graph-shape.md");
            assert_eq!(wrapped, p1);
        }
    }

    #[test]
    fn brain_has_symmetric_hemispheres_and_carved_sulci() {
        let cloud = ShapeCloud::build(GraphShape::Brain, BASE_REGIONS);
        assert!(cloud.background.is_empty());
        let left = cloud
            .regions
            .iter()
            .flatten()
            .filter(|p| p[2] < 0.0)
            .count();
        let right = cloud
            .regions
            .iter()
            .flatten()
            .filter(|p| p[2] > 0.0)
            .count();
        assert_eq!(left, right);
        assert!(left > 2000);

        // Verify sulci actually carve negative space out of the lobes.
        let mut raw = vec![false; BRAIN_W * BRAIN_H];
        let mut carved = vec![false; BRAIN_W * BRAIN_H];
        let sulci = flatten_svg_paths(BRAIN_SULCI);
        let rings = flatten_svg_paths(BRAIN_LOBES[1]);
        rasterize_nonzero(&rings, BRAIN_W, BRAIN_H, &mut raw);
        rasterize_nonzero(&rings, BRAIN_W, BRAIN_H, &mut carved);
        carve_polylines(&sulci, 3.25, BRAIN_W, BRAIN_H, &mut carved);
        let raw_count = raw.iter().filter(|&&b| b).count();
        let carved_count = carved.iter().filter(|&&b| b).count();
        assert!(carved_count > 0 && carved_count < raw_count);
    }

    #[test]
    fn surface_shares_follow_the_notes_in_coarse_steps() {
        assert!(surface_shares(&[0; BASE_REGIONS]).is_empty());
        assert_eq!(surface_shares(&[0, 3, 1]), [1, 31, 11]);
        assert_eq!(
            surface_shares(&[3000, 500, 500]),
            surface_shares(&[3001, 500, 500])
        );
    }

    #[test]
    fn a_shared_brain_gives_dense_regions_more_of_the_same_surface() {
        let lobes = ShapeCloud::build(GraphShape::Brain, BASE_REGIONS);
        let mut populations = [2; MAX_REGIONS];
        populations[10] = 3000;
        let shares = surface_shares(&populations);
        let cloud = ShapeCloud::build_shared(GraphShape::Brain, MAX_REGIONS, &shares);
        assert_eq!(cloud.region_count(), MAX_REGIONS);

        // The same dots, so the same silhouette.
        let sorted = |cloud: &ShapeCloud| {
            let mut dots: Vec<[u32; 3]> = cloud
                .regions
                .iter()
                .flatten()
                .map(|p| p.map(f32::to_bits))
                .collect();
            dots.sort_unstable();
            dots
        };
        assert_eq!(sorted(&cloud), sorted(&lobes));

        let total = sorted(&cloud).len() as f32;
        let weight: u16 = shares.iter().sum();
        for (dots, &share) in cloud.regions.iter().zip(&shares) {
            let expected = total * f32::from(share) / f32::from(weight);
            assert!((dots.len() as f32 - expected).abs() < 16.0);
            let left = dots.iter().filter(|p| p[2] < 0.0).count();
            let right = dots.iter().filter(|p| p[2] > 0.0).count();
            assert_eq!((left, right), (dots.len() / 2, dots.len() / 2));
        }
        assert!(cloud.regions[10].len() as f32 > total * 0.5);

        for shape in [GraphShape::World, GraphShape::Galaxy] {
            assert_eq!(
                ShapeCloud::build_shared(shape, MAX_REGIONS, &shares),
                ShapeCloud::build(shape, MAX_REGIONS)
            );
        }
    }

    #[test]
    fn world_decodes_real_continents_and_sea_on_the_sphere() {
        for g in 0..BASE_REGIONS {
            let rings = world::continent_rings(g);
            assert!(!rings.is_empty(), "continent {g} has no rings");
            for ring in &rings {
                assert!(ring.len() >= 3);
                for &[lon, lat] in ring {
                    assert!((-180.1..=180.1).contains(&lon), "bad lon {lon}");
                    assert!((-90.1..=90.1).contains(&lat), "bad lat {lat}");
                }
            }
        }

        let cloud = ShapeCloud::build(GraphShape::World, BASE_REGIONS);
        assert!(cloud.background.len() > 5000);
        for &p in cloud
            .background
            .iter()
            .chain(cloud.regions.iter().flatten())
        {
            let r = (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt();
            assert!((r - GLOBE_RADIUS).abs() < 1e-3, "unexpected radius {r}");
        }

        // Antarctica (continent 6) sits at the south pole (+y in screen-down sphere coords).
        assert_eq!(CONTINENT_NAMES[6], "Antarctica");
        assert!(cloud.centroids[6][1] > 0.7);
        // North America (continent 0) sits in the northern hemisphere (-y).
        assert_eq!(CONTINENT_NAMES[0], "North America");
        assert!(cloud.centroids[0][1] < -0.4);
        assert_eq!(ANATOMY_NAMES.len(), BASE_REGIONS);

        // World note positions float slightly above the globe surface (1.0..1.045 * GLOBE_RADIUS).
        for i in 0..50 {
            let p = cloud.note_position(i % BASE_REGIONS, &format!("notes/n{i}.md"));
            let r = (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt();
            assert!(
                (GLOBE_RADIUS - 1e-3..=GLOBE_RADIUS * 1.045 + 1e-3).contains(&r),
                "world note radius {r} out of range"
            );
        }
    }

    #[test]
    fn galaxy_stays_within_spiral_disk_and_covers_all_regions() {
        let cloud = ShapeCloud::build(GraphShape::Galaxy, MAX_REGIONS);
        assert!(cloud.background.is_empty());
        for (r, dots) in cloud.regions.iter().enumerate() {
            assert!(dots.len() >= 200, "arm {r} too sparse: {}", dots.len());
            for &p in dots {
                let radial = (p[0] * p[0] + p[2] * p[2]).sqrt();
                assert!((0.01..=1.15).contains(&radial), "bad radial {radial}");
                assert!(p[1].abs() < 0.25, "bad height {}", p[1]);
            }
        }

        // Even with 1 region, notes spread across the full 4-arm spiral.
        let single = ShapeCloud::build(GraphShape::Galaxy, 1);
        let xs: Vec<f32> = (0..100)
            .map(|i| single.note_position(0, &format!("n{i}"))[0])
            .collect();
        assert!(xs.iter().any(|&x| x > 0.3) && xs.iter().any(|&x| x < -0.3));
    }
}

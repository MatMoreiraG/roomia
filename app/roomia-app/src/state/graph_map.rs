//! Biome map behind the Memory graph: pure functions, no I/O, no GPU.
//! Each vault folder (category) is a land region on a 256×256 grid with no planet outline.
//! Every category has a fixed anchor on a hexagonal lattice (thinking top, code left and bottom,
//! activity right), the same in every vault; the seed only bends coasts with low-amplitude
//! domain-warp noise that never moves an anchor.
//! A region's radius grows with the square root of its total note importance, up to
//! [`MAX_GROWTH`] times the starting area; extra weight becomes `density` for physics.
//! Ownership is a weighted Voronoi on warped points cut at distance 1; fragments split off by
//! the warp become ocean or join the surrounding neighbour. Weights are quantized in 5% steps,
//! so a new note moves a coast by a cell or two and the same input gives the same map bit for
//! bit. A known folder without notes (legacy ones apart), and the wiki without pages, still show
//! as the smallest land ([`BiomeMap::blank`]), drawn only: no region, and move no coast or note.

use std::{collections::BTreeMap, fmt, sync::Arc};

use roomia_core::vault::pages::WIKI_FOLDER;

use super::graph_sim::Vec2;
use super::lands::is_wiki;
use super::memory::LEGACY_FOLDERS;

/// Spacing scale between neighbouring anchors, in world units.
pub const D: f32 = 640.0;
/// Reference region radius, in world units (used for warp scaling and ceiling).
pub const R0: f32 = 240.0;
/// Cells per side of the grid.
pub const GRID: u16 = 256;
/// Owner of a cell that belongs to no region.
pub const OCEAN: u8 = 255;
/// Smallest continent radius, in world units (snug fit for 1–4 note folders).
pub const MIN_RADIUS: f32 = 46.0;
/// Smallest continent radius while the room has few notes: each land, empty or not, is then as
/// wide as its name on the first view, and still clear of its neighbours.
pub const SPARSE_RADIUS: f32 = 140.0;
/// Most notes a room can have and still count as having few.
const SPARSE_NOTES: f32 = 200.0;
/// A region never grows past this many times [`R0`]'s area.
pub const MAX_GROWTH: f32 = 2.6;
/// Domain-warp amplitude, in world units.
pub const WARP_AMP: f32 = 0.30 * R0;
/// Domain-warp frequency, per world unit.
pub const WARP_FREQ: f32 = 1.0 / (0.70 * R0);
/// Grid margin around the anchors' bounding box, in world units.
const MARGIN: f32 = 2.0 * R0;
/// Maximum radial stretch toward strongly linked neighbour continents (subtle bias).
const LINK_BIAS_MAX: f32 = 0.14;
/// Gentle horizontal-over-vertical growth tendency for continents (~±11% radius).
const HORIZ_BIAS: f32 = 0.11;
/// Weights are quantized to powers of this before anything uses them.
const WEIGHT_STEP: f64 = 1.05;
/// Ramer-Douglas-Peucker tolerance, in cells.
const SIMPLIFY_CELLS: f32 = 0.6;
/// Share of a region's cells a single spawn rank can land in.
const SPAWN_BAND: f32 = 0.12;
/// Regions with strictly more than this many notes subdivide into nested sub-regions.
pub const SUBREGION_MIN: usize = 1_500;
/// Maximum number of sub-regions inside a subdivided region (top 12 clusters + `"misc"`).
pub const MAX_SUBREGIONS: usize = 13;
/// Golden angle in radians: π·(3 - √5) ≈ 2.3999632.
const GOLDEN_ANGLE: f32 = 2.399_963_2;

/// √3/2: vertical step of the flat-top hexagonal lattice.
const H: f32 = 0.866_025_4;

/// Fixed anchors of the known folders arranged like a world map (in units of [`D`], y pointing
/// down): large continents staggered across NW/SW/Centre-N/Centre-SE/NE with smaller islands
/// woven between them so no big-or-small straight belt forms.
pub const ANCHORS: &[(&str, Vec2)] = &[
    // Large continents staggered across the globe.
    ("modules", [-1.12, -0.44]),
    ("commands", [-1.02, 0.56]),
    ("concepts", [-0.12, -0.45]),
    ("files", [0.65, 0.42]),
    ("sessions", [1.75, -0.35]),
    // Islands woven between and around the main continents.
    ("settings", [-0.38, 0.22]),
    ("problems", [0.75, -0.35]),
    ("knowledge", [-0.85, -1.12]),
    ("decisions", [0.62, -1.10]),
    ("agents", [1.52, -1.12]),
    ("programs", [-1.78, 0.10]),
    ("bulletin", [2.52, -0.18]),
    ("screens", [-0.32, 1.02]),
    ("open", [0.82, 1.22]),
    ("log", [1.58, 1.24]),
    ("user", [-1.75, 0.95]),
];

/// Outer archipelago slots for unknown folders and root notes (first slot sits in the SE like
/// Oceania), keeping the staggered world-map silhouette.
pub const FREE_SLOTS: &[Vec2] = &[
    [2.05, 0.68],
    [-2.18, -0.82],
    [2.45, -1.05],
    [-1.42, -1.68],
    [-0.12, -1.65],
    [1.12, -1.78],
    [-1.18, 1.48],
    [0.05, 1.75],
    [2.32, 1.48],
    [-2.78, -0.22],
    [3.30, -0.30],
    [-2.68, 0.68],
    [3.08, 0.62],
    [-2.25, -1.68],
    [2.25, -1.82],
    [-2.18, 1.75],
    [3.15, 1.45],
    [-3.05, -1.08],
    [3.22, -1.08],
    [-3.58, 0.15],
    [3.92, 0.18],
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MapInput {
    /// The vault seed, `Snapshot.map_seed`.
    pub seed: u64,
    pub cats: Vec<CatInput>,
    /// Inter-category link counts `(from_folder, to_folder, count)`: gives each continent a
    /// subtle growth tendency toward the continents it references most.
    pub links: Vec<(String, String, u32)>,
}

/// One category: a top folder, a land of the wiki, or the vault root's notes under any name not
/// in [`ANCHORS`].
#[derive(Clone, Debug, PartialEq)]
pub struct CatInput {
    pub name: String,
    /// What the map shows, when not `name`.
    pub label: Option<String>,
    /// Sum of the importance of its notes.
    pub weight: f32,
    pub notes: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Region {
    /// The category's name, unique in the map.
    pub name: String,
    /// The text shown for it.
    pub label: String,
    /// Fixed anchor, world units.
    pub anchor: Vec2,
    /// Radius used for the mask, world units.
    pub radius: f32,
    /// Deepest cell of the region (pole of inaccessibility): label spot and wall target.
    pub core: Vec2,
    /// Closed polygons in world units (the last point joins the first); outer coasts run
    /// clockwise on screen, holes the other way.
    pub contours: Vec<Vec<Vec2>>,
    /// World-space bounding box of the region's cells: (min, max).
    pub bbox: (Vec2, Vec2),
    pub cells: u32,
    /// 1 up to the area ceiling; weight / ceiling weight above it.
    pub density: f32,
}

pub struct BiomeMap {
    /// World position of the grid's top-left corner.
    pub origin: Vec2,
    /// Side of a cell, world units.
    pub cell: f32,
    pub size: u16,
    /// Region id per cell, row by row; [`OCEAN`] for none.
    owner: Vec<u8>,
    pub regions: Vec<Region>,
    /// The empty continents (see [`blank_regions`]): no owner cell, region id or physics.
    pub blank: Vec<Region>,
    /// Hash of the quantized input: same key, same map.
    pub key: u64,
    /// Per region, its cells by distance to the core.
    order: Vec<Vec<u32>>,
}

impl fmt::Debug for BiomeMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BiomeMap")
            .field("regions", &self.regions.len())
            .field("cell", &self.cell)
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// Two maps are equal when their keys are: the key hashes everything a map is built from.
impl PartialEq for BiomeMap {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

/// Builds the map again only when the quantized input changes.
#[derive(Default)]
pub struct MapCache {
    last: Option<Arc<BiomeMap>>,
}

impl MapCache {
    pub const fn new() -> Self {
        Self { last: None }
    }

    pub fn get(&mut self, input: &MapInput) -> Arc<BiomeMap> {
        let sites = resolve(input);
        let key = key_of(input.seed, &sites, &input.links);
        if let Some(map) = &self.last
            && map.key == key
        {
            return map.clone();
        }
        let map = Arc::new(build_sites(input.seed, &sites, &input.links, key));
        self.last = Some(map.clone());
        map
    }
}

/// A category placed on the lattice, with its weight and note count quantized.
#[derive(Debug)]
struct Site {
    name: String,
    label: Option<String>,
    /// World units.
    anchor: Vec2,
    /// `None` without notes: the anchor is reserved, with no land.
    bucket: Option<i32>,
    /// Quantized note count, `None` without notes.
    notes_bucket: Option<i32>,
}

impl Site {
    fn weight(&self) -> f32 {
        self.bucket.map_or(0.0, unbucket)
    }

    fn notes(&self) -> f32 {
        self.notes_bucket.map_or(0.0, unbucket)
    }
}

fn bucket(weight: f32) -> i32 {
    if weight.is_finite() && weight > 1e-6 {
        ((weight as f64).ln() / WEIGHT_STEP.ln()).round() as i32
    } else {
        // Notes with no importance still own land, at the smallest weight.
        -300
    }
}

fn unbucket(bucket: i32) -> f32 {
    (bucket as f64 * WEIGHT_STEP.ln()).exp() as f32
}

/// The fixed anchors first, then unknown names in alphabetical order on the free slots, then the
/// wiki's lands (see [`place_lands`]). Duplicate names are merged.
fn resolve(input: &MapInput) -> Vec<Site> {
    let mut merged: BTreeMap<&str, (f32, u32)> = BTreeMap::new();
    for cat in &input.cats {
        let entry = merged.entry(cat.name.as_str()).or_default();
        if cat.weight.is_finite() {
            entry.0 += cat.weight.max(0.0);
        }
        entry.1 = entry.1.saturating_add(cat.notes);
    }
    let bucket_of = |name: &str| {
        merged
            .get(name)
            .filter(|(_, notes)| *notes > 0)
            .map(|(weight, notes)| (bucket(*weight), bucket(*notes as f32)))
    };
    let label_of = |name: &str| {
        (input.cats.iter())
            .find(|cat| cat.name == name)
            .and_then(|cat| cat.label.clone())
    };
    let mut sites: Vec<Site> = ANCHORS
        .iter()
        .map(|(name, at)| {
            let b = bucket_of(name);
            Site {
                name: (*name).to_owned(),
                label: label_of(name),
                anchor: scale(*at, D),
                bucket: b.map(|(w, _)| w),
                notes_bucket: b.map(|(_, n)| n),
            }
        })
        .collect();
    let (wiki, unknown): (Vec<&str>, Vec<&str>) = merged
        .keys()
        .filter(|name| !ANCHORS.iter().any(|(known, _)| known == *name))
        .partition(|name| is_wiki(name));
    let vacant: Vec<Vec2> = ANCHORS
        .iter()
        .filter(|(name, _)| bucket_of(name).is_none())
        .map(|(_, at)| *at)
        .collect();
    let lands: Vec<(&str, u32)> = wiki.iter().map(|name| (*name, merged[name].1)).collect();
    let places = place_lands(&lands, &vacant, unknown.len());
    for (name, at) in wiki.iter().zip(places) {
        let b = bucket_of(name);
        sites.push(Site {
            name: (*name).to_owned(),
            label: label_of(name),
            anchor: scale(at, D),
            bucket: b.map(|(w, _)| w),
            notes_bucket: b.map(|(_, n)| n),
        });
    }
    for (slot, name) in unknown.iter().enumerate() {
        let b = bucket_of(name);
        sites.push(Site {
            name: (*name).to_owned(),
            label: label_of(name),
            anchor: scale(free_slot(slot), D),
            bucket: b.map(|(w, _)| w),
            notes_bucket: b.map(|(_, n)| n),
        });
    }
    sites
}

/// Free slots the wiki's lands fill before they go further out.
const FREE_TIER: usize = 7;
/// Where the map's left side ends, in units of [`D`]: about the middle of [`ANCHORS`].
const MIDDLE: f32 = 0.4;

/// A spot for each of the wiki's `lands` (key, notes), in units of [`D`]: the `vacant` anchors,
/// then the free slots from `first_free` on, nearest tier first. Each land tries the spots in an
/// order hashed from its key, so another land moves only those it takes a spot from. The large
/// lands choose first and share themselves out between the two sides.
fn place_lands(lands: &[(&str, u32)], vacant: &[Vec2], first_free: usize) -> Vec<Vec2> {
    let total: u64 = lands.iter().map(|(_, notes)| u64::from(*notes)).sum();
    let end = ((first_free + lands.len()) / FREE_TIER + 1) * FREE_TIER;
    let mut spots: Vec<(usize, Vec2)> = vacant.iter().map(|at| (0, *at)).collect();
    spots.extend((first_free..end).map(|slot| (1 + slot / FREE_TIER, free_slot(slot))));
    let mut order: Vec<(bool, u64, usize)> = lands
        .iter()
        .enumerate()
        .map(|(index, (key, notes))| {
            let mut hash = Fnv::default();
            hash.write(key.as_bytes());
            let small = u64::from(*notes) * (lands.len() as u64) < total;
            (small, mix64(hash.0), index)
        })
        .collect();
    order.sort_unstable();
    let mut places = vec![[0.0; 2]; lands.len()];
    // Large lands on the left less those on the right.
    let mut lean = 0_i32;
    for (small, hash, index) in order {
        let left = lean < 0 || (lean == 0 && hash & 1 == 0);
        let best = (0..spots.len()).min_by_key(|&spot| {
            let (tier, at) = spots[spot];
            let far_side = !small && (at[0] < MIDDLE) != left;
            // Hashed by where the spot is, so filling another anchor does not reorder the rest.
            let place = (u64::from(at[0].to_bits()) << 32) | u64::from(at[1].to_bits());
            (tier, far_side, mix64(hash ^ mix64(place)))
        });
        let Some(best) = best else {
            break;
        };
        let (_, at) = spots.swap_remove(best);
        if !small {
            lean += if at[0] < MIDDLE { 1 } else { -1 };
        }
        places[index] = at;
    }
    places
}

fn key_of(seed: u64, sites: &[Site], links: &[(String, String, u32)]) -> u64 {
    let mut hash = Fnv::default();
    hash.write(&seed.to_le_bytes());
    for site in sites {
        hash.write(site.name.as_bytes());
        hash.write(&[0]);
        if let Some(label) = &site.label {
            hash.write(label.as_bytes());
            hash.write(&[0]);
        }
        hash.write(&site.anchor[0].to_bits().to_le_bytes());
        hash.write(&site.anchor[1].to_bits().to_le_bytes());
        match (site.bucket, site.notes_bucket) {
            (Some(bucket), Some(notes_bucket)) => {
                hash.write(&[1]);
                hash.write(&bucket.to_le_bytes());
                hash.write(&notes_bucket.to_le_bytes());
            }
            _ => hash.write(&[0]),
        }
    }
    if !links.is_empty() {
        let mut sorted: Vec<(&str, &str, i32)> = links
            .iter()
            .filter(|(a, b, c)| a != b && *c > 0)
            .map(|(a, b, c)| (a.as_str(), b.as_str(), bucket(*c as f32)))
            .collect();
        sorted.sort_unstable();
        for (a, b, bkt) in sorted {
            hash.write(a.as_bytes());
            hash.write(&[0]);
            hash.write(b.as_bytes());
            hash.write(&[0]);
            hash.write(&bkt.to_le_bytes());
        }
    }
    hash.0
}

/// Hash of the quantized input, the [`BiomeMap::key`] [`build`] would produce.
#[cfg(test)]
pub fn key(input: &MapInput) -> u64 {
    key_of(input.seed, &resolve(input), &input.links)
}

/// Builds the map without a cache (the app goes through [`MapCache`]).
#[cfg(test)]
pub fn build(input: &MapInput) -> BiomeMap {
    let sites = resolve(input);
    let key = key_of(input.seed, &sites, &input.links);
    build_sites(input.seed, &sites, &input.links, key)
}

/// Per-continent angular shape profile: random multi-harmonic peninsulas/bays seeded from
/// `(vault_seed, folder_name)` plus a subtle directional pull toward linked neighbour continents.
#[derive(Clone, Debug)]
struct ContinentShape {
    /// Four harmonic modes `(amplitude, phase)` for frequencies 2, 3, 4, 5.
    harmonics: [(f32, f32); 4],
    /// `(angle_rad, share)` pairs for linked neighbours, shares summing to ≤ 1.
    link_pulls: Vec<(f32, f32)>,
}

impl ContinentShape {
    fn new(seed: u64, name: &str, link_pulls: Vec<(f32, f32)>) -> Self {
        let mut h = Fnv::default();
        h.write(&seed.to_le_bytes());
        h.write(name.as_bytes());
        let base = mix64(h.0 ^ 0xa5a5_5a5a_f0f0_0f0f);
        let ranges = [(0.11, 0.21), (0.09, 0.18), (0.06, 0.14), (0.04, 0.10)];
        let mut harmonics = [(0.0, 0.0); 4];
        for (i, &(lo, hi)) in ranges.iter().enumerate() {
            let s1 = mix64(base ^ ((i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15)));
            let s2 = mix64(s1 ^ 0xbf58_476d_1ce4_e5b9);
            harmonics[i] = (lo + unit(s1) * (hi - lo), unit(s2) * std::f32::consts::TAU);
        }
        Self {
            harmonics,
            link_pulls,
        }
    }

    /// Radial multiplier at direction `theta` (radians) from the continent's anchor.
    fn scale_at(&self, theta: f32) -> f32 {
        let mut factor = 1.0_f32 + HORIZ_BIAS * (2.0 * theta).cos();
        for (i, &(amp, phase)) in self.harmonics.iter().enumerate() {
            let k = (i + 2) as f32;
            factor += amp * (k * theta + phase).cos();
        }
        let mut pull = 0.0_f32;
        for &(angle, share) in &self.link_pulls {
            let c = (theta - angle).cos();
            if c > 0.0 {
                pull += share * c * c;
            }
        }
        (factor + LINK_BIAS_MAX * pull).clamp(0.55, 1.55)
    }
}

fn build_sites(seed: u64, sites: &[Site], links: &[(String, String, u32)], key: u64) -> BiomeMap {
    let size = GRID as usize;

    // Grid: a square around every anchor, reserved ones included, so it does not move when a
    // folder gains its first note.
    let mut lo = [f32::MAX; 2];
    let mut hi = [f32::MIN; 2];
    for site in sites {
        for axis in 0..2 {
            lo[axis] = lo[axis].min(site.anchor[axis]);
            hi[axis] = hi[axis].max(site.anchor[axis]);
        }
    }
    let side = (hi[0] - lo[0]).max(hi[1] - lo[1]) + 2.0 * MARGIN;
    let cell = side / size as f32;
    let origin = [
        (lo[0] + hi[0]) / 2.0 - side / 2.0,
        (lo[1] + hi[1]) / 2.0 - side / 2.0,
    ];

    let live: Vec<&Site> = sites
        .iter()
        .filter(|site| site.bucket.is_some())
        .take(OCEAN as usize)
        .collect();
    let mut weights: Vec<f32> = live.iter().map(|site| site.weight()).collect();
    weights.sort_by(f32::total_cmp);
    let reference = match weights.len() {
        0 => 1.0,
        n if n % 2 == 1 => weights[n / 2],
        n => (weights[n / 2 - 1] + weights[n / 2]) / 2.0,
    }
    .max(1.0);
    let max_radius = R0 * MAX_GROWTH.sqrt();
    let mut radii: Vec<f32> = live
        .iter()
        .map(|site| {
            // Continent area follows the actual dot count and importance weight so continents
            // fit snugly around their dots with minimal empty interior.
            let target_area = site.notes() * 680.0 + site.weight() * 110.0;
            (target_area / std::f32::consts::PI)
                .sqrt()
                .clamp(smallest_radius(sites), max_radius)
        })
        .collect();
    let anchors: Vec<Vec2> = live.iter().map(|site| site.anchor).collect();

    // Build subtle per-continent directional link tendencies toward linked neighbours.
    let mut link_totals: Vec<BTreeMap<usize, f32>> = vec![BTreeMap::new(); live.len()];
    if !links.is_empty() {
        let idx_by_name: BTreeMap<&str, usize> = live
            .iter()
            .enumerate()
            .map(|(i, s)| (s.name.as_str(), i))
            .collect();
        for (from, to, count) in links {
            if *count == 0 {
                continue;
            }
            if let (Some(&a), Some(&b)) =
                (idx_by_name.get(from.as_str()), idx_by_name.get(to.as_str()))
                && a != b
            {
                let w = unbucket(bucket(*count as f32));
                *link_totals[a].entry(b).or_insert(0.0) += w;
                *link_totals[b].entry(a).or_insert(0.0) += w * 0.5;
            }
        }
    }
    let shapes: Vec<ContinentShape> = live
        .iter()
        .enumerate()
        .map(|(id, site)| {
            let total: f32 = link_totals[id].values().sum();
            let pulls = if total > 0.0 {
                link_totals[id]
                    .iter()
                    .map(|(&other, &w)| {
                        let dx = anchors[other][0] - anchors[id][0];
                        let dy = anchors[other][1] - anchors[id][1];
                        (dy.atan2(dx), w / total)
                    })
                    .collect()
            } else {
                Vec::new()
            };
            ContinentShape::new(seed, &site.name, pulls)
        })
        .collect();

    let grid = Grid { size, origin, cell };
    let warped = warp_field(&grid, seed);
    let seeds: Vec<usize> = anchors.iter().map(|at| grid.index_of(*at)).collect();

    // Rasterize, then shrink any region the warp pushed past the ceiling and do it again.
    let ceiling = MAX_GROWTH * std::f32::consts::PI * R0 * R0 / (cell * cell);
    let mut owner = Vec::new();
    for _ in 0..8 {
        owner = rasterize(&grid, &warped, &anchors, &radii, &shapes);
        clean_fragments(&mut owner, size, &seeds);
        let mut counts = vec![0_u32; anchors.len()];
        for &id in &owner {
            if id != OCEAN {
                counts[id as usize] += 1;
            }
        }
        let mut over = false;
        for (radius, &count) in radii.iter_mut().zip(&counts) {
            if count as f32 > ceiling {
                *radius *= (ceiling / count as f32).sqrt() * 0.99;
                over = true;
            }
        }
        if !over {
            break;
        }
    }

    let names: Vec<String> = live.iter().map(|site| site.name.clone()).collect();
    let live_weights: Vec<f32> = live.iter().map(|site| site.weight()).collect();
    let mut map = finalize_map(
        &grid,
        owner,
        &names,
        &anchors,
        &radii,
        &live_weights,
        reference,
        key,
    );
    for (region, site) in map.regions.iter_mut().zip(&live) {
        if let Some(label) = &site.label {
            region.label = label.clone();
        }
    }
    map.blank = blank_regions(&grid, &warped, &map.owner, seed, sites);
    map
}

/// [`SPARSE_RADIUS`] for a room with few notes, else [`MIN_RADIUS`].
fn smallest_radius(sites: &[Site]) -> f32 {
    if sites.iter().map(Site::notes).sum::<f32>() <= SPARSE_NOTES {
        SPARSE_RADIUS
    } else {
        MIN_RADIUS
    }
}

/// The known folders with no note, save the [`LEGACY_FOLDERS`], and the wiki's land when it has no
/// page. Each is the smallest land, cut wherever `land` (the categories with notes) already is.
/// `sites` is [`resolve`]'s.
fn blank_regions(
    grid: &Grid,
    warped: &[Vec2],
    land: &[u8],
    seed: u64,
    sites: &[Site],
) -> Vec<Region> {
    // A wiki land may stand on the anchor of an empty folder.
    let taken = |at: Vec2| {
        sites
            .iter()
            .any(|site| site.bucket.is_some() && site.anchor == at)
    };
    let wiki_key = format!("{WIKI_FOLDER}/");
    // Name, label and anchor. The known folders come first in `sites`.
    let mut places: Vec<(&str, &str, Vec2)> = sites[..ANCHORS.len()]
        .iter()
        .filter(|site| site.bucket.is_none() && !taken(site.anchor))
        .filter(|site| !LEGACY_FOLDERS.contains(&site.name.as_str()))
        .map(|site| (site.name.as_str(), site.name.as_str(), site.anchor))
        .collect();
    if !sites.iter().any(|site| is_wiki(&site.name)) {
        // With no wiki land, every other site is an unknown folder, on the first free slots.
        let at = place_lands(&[(wiki_key.as_str(), 0)], &[], sites.len() - ANCHORS.len());
        places.push((wiki_key.as_str(), WIKI_FOLDER, scale(at[0], D)));
    }
    let names: Vec<String> = places.iter().map(|(name, ..)| (*name).to_owned()).collect();
    let anchors: Vec<Vec2> = places.iter().map(|&(.., at)| at).collect();
    let radius = smallest_radius(sites);
    let radii = vec![radius; places.len()];
    let shapes: Vec<ContinentShape> = names
        .iter()
        .map(|name| ContinentShape::new(seed, name, Vec::new()))
        .collect();
    let mut owner = rasterize(grid, warped, &anchors, &radii, &shapes);
    for (cell, &with_notes) in owner.iter_mut().zip(land) {
        if with_notes != OCEAN {
            *cell = OCEAN;
        }
    }
    // One outline each: drop the pieces the warp or the cut split off.
    if radius == SPARSE_RADIUS {
        let seeds: Vec<usize> = anchors.iter().map(|at| grid.index_of(*at)).collect();
        clean_fragments(&mut owner, grid.size, &seeds);
    }
    let mut regions = finalize_map(grid, owner, &names, &anchors, &radii, &[], 1.0, 0).regions;
    for (region, (_, label, _)) in regions.iter_mut().zip(&places) {
        region.label = (*label).to_owned();
    }
    regions.retain(|region| region.cells > 0);
    regions
}

/// Derives per-region stats, chamfer cores, spawn ordering and simplified contours from an owner
/// grid, producing a finished [`BiomeMap`].
#[allow(clippy::too_many_arguments)]
fn finalize_map(
    grid: &Grid,
    owner: Vec<u8>,
    names: &[String],
    anchors: &[Vec2],
    radii: &[f32],
    weights: &[f32],
    reference: f32,
    key: u64,
) -> BiomeMap {
    let size = grid.size;
    let count = names.len();
    let depth = chamfer(&owner, size);
    let mut regions = Vec::with_capacity(count);
    let mut order = Vec::with_capacity(count);
    let mut visited = vec![0_u8; size * size];
    // One pass over the grid for every region's cells, extent and deepest cell.
    struct Stats {
        min: [usize; 2],
        max: [usize; 2],
        best: (u32, f32, usize),
        members: Vec<u32>,
    }
    let mut stats: Vec<Stats> = (0..count)
        .map(|_| Stats {
            min: [usize::MAX; 2],
            max: [0; 2],
            best: (0, f32::MAX, usize::MAX),
            members: Vec::new(),
        })
        .collect();
    for (index, &own) in owner.iter().enumerate() {
        let Some(s) = stats.get_mut(own as usize) else {
            continue;
        };
        let (x, y) = (index % size, index / size);
        s.members.push(index as u32);
        s.min = [s.min[0].min(x), s.min[1].min(y)];
        s.max = [s.max[0].max(x), s.max[1].max(y)];
        if depth[index] >= s.best.0 {
            let from_anchor = dist2(grid.center(index), anchors[own as usize]);
            if depth[index] > s.best.0 || from_anchor < s.best.1 {
                s.best = (depth[index], from_anchor, index);
            }
        }
    }
    for (id, stat) in stats.into_iter().enumerate() {
        let id_u8 = id as u8;
        let Stats {
            min,
            max,
            best,
            members,
        } = stat;
        let cells = members.len() as u32;
        let core = if best.2 < size * size {
            grid.center(best.2)
        } else {
            anchors[id]
        };
        // Squared distances are non-negative, so their bits sort like the values.
        let mut keyed: Vec<u64> = members
            .iter()
            .map(|&index| {
                (u64::from(dist2(grid.center(index as usize), core).to_bits()) << 32)
                    | u64::from(index)
            })
            .collect();
        keyed.sort_unstable();
        let members: Vec<u32> = keyed.into_iter().map(|key| key as u32).collect();
        let contours = contours(&owner, size, id_u8, (min, max), &mut visited)
            .into_iter()
            .map(|ring| ring.into_iter().map(|p| grid.world(p)).collect())
            .collect();
        let bbox = if min[0] <= max[0] {
            (
                grid.world([min[0] as f32, min[1] as f32]),
                grid.world([max[0] as f32 + 1.0, max[1] as f32 + 1.0]),
            )
        } else {
            (anchors[id], anchors[id])
        };
        let weight = weights.get(id).copied().unwrap_or(0.0);
        regions.push(Region {
            name: names[id].clone(),
            label: names[id].clone(),
            anchor: anchors[id],
            radius: radii[id],
            core,
            contours,
            bbox,
            cells,
            density: (weight / (MAX_GROWTH * reference.max(1e-6))).max(1.0),
        });
        order.push(members);
    }

    BiomeMap {
        origin: grid.origin,
        cell: grid.cell,
        size: size as u16,
        owner,
        regions,
        blank: Vec::new(),
        key,
        order,
    }
}

/// Deterministic label propagation on intra-region undirected edges.
///
/// Every node `i` starts with label `i`. For `rounds` rounds, nodes are visited in ascending
/// index order `0..node_count` and adopt the most frequent label among their neighbours (ties
/// broken by the smallest label; isolated nodes keep their own label).
pub fn label_propagate(
    node_count: usize,
    intra_edges: &[(usize, usize)],
    rounds: usize,
) -> Vec<usize> {
    if node_count == 0 {
        return Vec::new();
    }
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); node_count];
    for &(a, b) in intra_edges {
        if a < node_count && b < node_count && a != b {
            adj[a].push(b);
            adj[b].push(a);
        }
    }
    for list in &mut adj {
        list.sort_unstable();
        list.dedup();
    }
    let mut labels: Vec<usize> = (0..node_count).collect();
    let mut next_labels: Vec<usize> = Vec::new();
    let mut buf: Vec<usize> = Vec::new();
    let pick_mode = |neighbors: &[usize], src: &[usize], buf: &mut Vec<usize>| -> usize {
        buf.clear();
        buf.extend(neighbors.iter().map(|&nbr| src[nbr]));
        buf.sort_unstable();
        let mut best_label = buf[0];
        let mut best_count = 0usize;
        let mut run_label = buf[0];
        let mut run_count = 0usize;
        for &lbl in buf.iter() {
            if lbl == run_label {
                run_count += 1;
            } else {
                if run_count > best_count {
                    best_count = run_count;
                    best_label = run_label;
                }
                run_label = lbl;
                run_count = 1;
            }
        }
        if run_count > best_count {
            best_label = run_label;
        }
        best_label
    };
    for round in 0..rounds {
        let mut changed = false;
        if round == 0 {
            // First round runs synchronously so every community seeds from its local minimum
            // neighbour without an ascending index sweep cascading across a single bridge edge.
            next_labels.resize(node_count, 0);
            for i in 0..node_count {
                let chosen = if adj[i].is_empty() {
                    labels[i]
                } else {
                    pick_mode(&adj[i], &labels, &mut buf)
                };
                if chosen != labels[i] {
                    changed = true;
                }
                next_labels[i] = chosen;
            }
            std::mem::swap(&mut labels, &mut next_labels);
        } else {
            // Subsequent rounds update in index order `0..node_count` to converge without
            // bipartite/star 2-cycle oscillation.
            for i in 0..node_count {
                if adj[i].is_empty() {
                    continue;
                }
                let best_label = pick_mode(&adj[i], &labels, &mut buf);
                if best_label != labels[i] {
                    labels[i] = best_label;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    labels
}

/// Consolidated sub-region assignment for a region's nodes.
#[derive(Clone, Debug, PartialEq)]
pub struct SubregionPlan {
    /// Sub-region id (`0..names.len()`) per node.
    pub subregions: Vec<u8>,
    /// Display name per sub-region (`"misc"` for the overflow bucket when > 12 clusters).
    pub names: Vec<String>,
    /// Total importance weight per sub-region.
    pub weights: Vec<f32>,
}

/// Consolidates label-propagation clusters into at most [`MAX_SUBREGIONS`] sub-regions: the top
/// 12 by total importance (ties broken deterministically by smallest label), plus a 13th `"misc"`
/// bucket for any remaining clusters.
///
/// Each top sub-region is named from its highest-importance node in `node_names` (if provided and
/// non-empty) or `"cluster-<label>"` otherwise, with deterministic deduplication.
pub fn assign_subregions(
    labels: &[usize],
    importance: &[f32],
    node_names: Option<&[&str]>,
) -> SubregionPlan {
    if labels.is_empty() {
        return SubregionPlan {
            subregions: Vec::new(),
            names: Vec::new(),
            weights: Vec::new(),
        };
    }
    struct ClusterAcc {
        total_imp: f64,
        best_node: usize,
        best_imp: f32,
    }
    let mut by_label: BTreeMap<usize, ClusterAcc> = BTreeMap::new();
    for (node, &label) in labels.iter().enumerate() {
        let imp = importance
            .get(node)
            .copied()
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
            .max(0.0);
        by_label
            .entry(label)
            .and_modify(|acc| {
                acc.total_imp += f64::from(imp);
                if imp > acc.best_imp {
                    acc.best_imp = imp;
                    acc.best_node = node;
                }
            })
            .or_insert(ClusterAcc {
                total_imp: f64::from(imp),
                best_node: node,
                best_imp: imp,
            });
    }
    let mut clusters: Vec<(usize, ClusterAcc)> = by_label.into_iter().collect();
    clusters
        .sort_by(|(la, a), (lb, b)| b.total_imp.total_cmp(&a.total_imp).then_with(|| la.cmp(lb)));

    let top_limit = MAX_SUBREGIONS - 1;
    let has_misc = clusters.len() > top_limit;
    let top_count = clusters.len().min(top_limit);
    let sub_count = top_count + usize::from(has_misc);

    let mut label_to_sub: BTreeMap<usize, u8> = BTreeMap::new();
    let mut names = Vec::with_capacity(sub_count);
    let mut weights = Vec::with_capacity(sub_count);
    let mut used_names: BTreeMap<String, usize> = BTreeMap::new();
    if has_misc {
        // Reserve `"misc"` for the overflow bucket so top clusters never collide with it.
        used_names.insert("misc".to_owned(), 1);
    }

    for (sub_id, (label, acc)) in clusters.iter().take(top_count).enumerate() {
        label_to_sub.insert(*label, sub_id as u8);
        let base = node_names
            .and_then(|ns| ns.get(acc.best_node))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("cluster-{label}"));
        let name = if let Some(seen) = used_names.get_mut(&base) {
            *seen += 1;
            let mut n = *seen;
            loop {
                let candidate = format!("{base}-{n}");
                if !used_names.contains_key(&candidate) {
                    used_names.insert(candidate.clone(), 1);
                    break candidate;
                }
                n += 1;
            }
        } else {
            used_names.insert(base.clone(), 1);
            base
        };
        names.push(name);
        weights.push(acc.total_imp as f32);
    }

    if has_misc {
        let misc_id = top_count as u8;
        let mut misc_weight = 0.0_f64;
        for (label, acc) in clusters.iter().skip(top_count) {
            label_to_sub.insert(*label, misc_id);
            misc_weight += acc.total_imp;
        }
        names.push("misc".to_owned());
        weights.push(misc_weight as f32);
    }

    let subregions = labels.iter().map(|label| label_to_sub[label]).collect();
    SubregionPlan {
        subregions,
        names,
        weights,
    }
}

/// Builds a nested [`BiomeMap`] subdividing `parent_region` inside `parent`.
///
/// Sub-region anchors sit on a golden-angle spiral around `parent`'s core for `parent_region`,
/// each strictly inside `parent_region`. Every grid cell where `parent.owner_at(p) != Some(parent_region)`
/// stays [`OCEAN`], so every nested cell and contour lies strictly inside the parent region mask.
pub fn subdivide(
    parent: &BiomeMap,
    parent_region: u8,
    sub_names: &[String],
    sub_weights: &[f32],
    seed: u64,
) -> BiomeMap {
    let size = GRID as usize;
    let empty = || BiomeMap {
        origin: parent.origin,
        cell: parent.cell,
        size: GRID,
        owner: vec![OCEAN; size * size],
        regions: Vec::new(),
        blank: Vec::new(),
        key: 0,
        order: Vec::new(),
    };
    let Some(parent_reg) = parent.regions.get(parent_region as usize) else {
        return empty();
    };
    let k = sub_names.len().min(OCEAN as usize);
    if k == 0 || parent_reg.cells == 0 {
        return empty();
    }

    let (lo, hi) = parent_reg.bbox;
    let pad = parent.cell * 2.0;
    let side = ((hi[0] - lo[0]).max(hi[1] - lo[1]) + 2.0 * pad).max(parent.cell * 4.0);
    let cell = side / size as f32;
    let origin = [
        (lo[0] + hi[0]) * 0.5 - side * 0.5,
        (lo[1] + hi[1]) * 0.5 - side * 0.5,
    ];
    let grid = Grid { size, origin, cell };

    // Clip mask: require the cell's centre and all four corners to lie in `parent_region` so
    // raw marching-squares midpoints stay strictly inside the parent mask. Fall back to centre
    // only for degenerate tiny regions.
    let half = 0.5 * cell;
    let mut parent_mask = vec![false; size * size];
    let mut mask_cells = Vec::new();
    for (index, slot) in parent_mask.iter_mut().enumerate() {
        let c = grid.center(index);
        let inside_all = parent.inside(parent_region, c)
            && parent.inside(parent_region, [c[0] - half, c[1] - half])
            && parent.inside(parent_region, [c[0] + half, c[1] - half])
            && parent.inside(parent_region, [c[0] - half, c[1] + half])
            && parent.inside(parent_region, [c[0] + half, c[1] + half]);
        if inside_all {
            *slot = true;
            mask_cells.push(index);
        }
    }
    if mask_cells.len() < k {
        mask_cells.clear();
        for (index, slot) in parent_mask.iter_mut().enumerate() {
            let inside = parent.inside(parent_region, grid.center(index));
            *slot = inside;
            if inside {
                mask_cells.push(index);
            }
        }
    }
    if mask_cells.is_empty() {
        return empty();
    }

    let eq_radius = ((parent_reg.cells as f32 * parent.cell * parent.cell) / std::f32::consts::PI)
        .sqrt()
        .max(cell);
    let core_idx = grid.index_of(parent_reg.core);
    let core = if parent_mask[core_idx] && parent.inside(parent_region, parent_reg.core) {
        parent_reg.core
    } else {
        grid.center(mask_cells[mask_cells.len() / 2])
    };
    let angle0 = unit(mix64(seed ^ u64::from(parent_region))) * std::f32::consts::TAU;

    let mut anchors: Vec<Vec2> = Vec::with_capacity(k);
    let mut seeds: Vec<usize> = Vec::with_capacity(k);
    let step = (cell * 0.5).max(1e-3);
    for i in 0..k {
        let candidate = if i == 0 {
            core
        } else {
            let theta = angle0 + i as f32 * GOLDEN_ANGLE;
            let dir = [theta.cos(), theta.sin()];
            let r_target = eq_radius * 0.65 * (i as f32 / k as f32).sqrt();
            let mut r_edge = 0.0_f32;
            let mut t = step;
            while t <= side {
                let p = [core[0] + dir[0] * t, core[1] + dir[1] * t];
                if !parent.inside(parent_region, p) {
                    break;
                }
                let idx = grid.index_of(p);
                if !parent_mask[idx] {
                    break;
                }
                r_edge = t;
                t += step;
            }
            let r = r_target.min(r_edge * 0.72);
            [core[0] + dir[0] * r, core[1] + dir[1] * r]
        };
        let mut seed_idx = grid.index_of(candidate);
        let valid = parent_mask[seed_idx]
            && parent.inside(parent_region, candidate)
            && !seeds.contains(&seed_idx);
        let anchor = if valid {
            candidate
        } else {
            // Find the closest unoccupied cell in `parent_mask` to `candidate`.
            if let Some(&fallback) =
                mask_cells
                    .iter()
                    .filter(|idx| !seeds.contains(idx))
                    .min_by(|&&a, &&b| {
                        dist2(grid.center(a), candidate)
                            .total_cmp(&dist2(grid.center(b), candidate))
                            .then_with(|| a.cmp(&b))
                    })
            {
                seed_idx = fallback;
                grid.center(fallback)
            } else {
                // Fewer mask cells than sub-regions: share `core`.
                seed_idx = grid.index_of(core);
                core
            }
        };
        seeds.push(seed_idx);
        anchors.push(anchor);
    }

    let buckets: Vec<i32> = (0..k)
        .map(|i| bucket(sub_weights.get(i).copied().unwrap_or(1.0)))
        .collect();
    let weights: Vec<f32> = buckets.iter().map(|&b| unbucket(b)).collect();
    let mut sorted_weights = weights.clone();
    sorted_weights.sort_by(f32::total_cmp);
    let reference = match sorted_weights.len() {
        0 => 1.0,
        n if n % 2 == 1 => sorted_weights[n / 2],
        n => (sorted_weights[n / 2 - 1] + sorted_weights[n / 2]) / 2.0,
    }
    .max(1e-6);
    let sub_r0 = (eq_radius / (k as f32).sqrt().max(1.0)).max(cell * 2.0);
    let radii: Vec<f32> = weights
        .iter()
        .map(|&w| sub_r0 * (w / reference).clamp(0.4, MAX_GROWTH).sqrt())
        .collect();

    let warp_amp = 0.12 * sub_r0;
    let warp_freq = 1.0 / (0.9 * sub_r0);
    let sub_seed = seed ^ mix64(u64::from(parent_region) + 1);
    let warped = warp_field_scaled(&grid, sub_seed, warp_amp, warp_freq);

    let mut owner = vec![OCEAN; size * size];
    for &index in &mask_cells {
        let q = warped[index];
        let mut best_id = 0u8;
        let mut best_d = f32::MAX;
        for (id, (anchor, radius)) in anchors.iter().zip(&radii).enumerate() {
            let d = dist2(q, *anchor).sqrt() / radius;
            if d < best_d {
                best_d = d;
                best_id = id as u8;
            }
        }
        owner[index] = best_id;
    }
    for (id, &seed_idx) in seeds.iter().enumerate() {
        if parent_mask[seed_idx] {
            owner[seed_idx] = id as u8;
        }
    }
    clean_fragments(&mut owner, size, &seeds);

    let mut hash = Fnv::default();
    hash.write(&seed.to_le_bytes());
    hash.write(&parent.key.to_le_bytes());
    hash.write(&[parent_region]);
    for i in 0..k {
        hash.write(sub_names[i].as_bytes());
        hash.write(&[0]);
        hash.write(&anchors[i][0].to_bits().to_le_bytes());
        hash.write(&anchors[i][1].to_bits().to_le_bytes());
        hash.write(&buckets[i].to_le_bytes());
    }

    finalize_map(
        &grid,
        owner,
        &sub_names[..k],
        &anchors,
        &radii,
        &weights,
        reference,
        hash.0,
    )
}

impl BiomeMap {
    /// The region owning the cell under a world point; `None` for ocean or off the grid.
    pub fn owner_at(&self, w: Vec2) -> Option<u8> {
        let index = self.cell_at(w)?;
        Some(self.owner[index]).filter(|id| *id != OCEAN)
    }

    pub fn inside(&self, r: u8, w: Vec2) -> bool {
        r != OCEAN && self.owner_at(w) == Some(r)
    }

    /// A deterministic point inside region `r`: `rank_frac` 0 (most important) lands near the
    /// core, 1 near the far coast; `salt` (a note's hash) picks the cell and the spot in it.
    /// Off-range ids get the grid's centre.
    pub fn spawn(&self, r: u8, salt: u64, rank_frac: f32) -> Vec2 {
        let Some(cells) = self.order.get(r as usize).filter(|cells| !cells.is_empty()) else {
            let half = self.cell * self.size as f32 / 2.0;
            return [self.origin[0] + half, self.origin[1] + half];
        };
        let n = cells.len();
        let frac = if rank_frac.is_nan() {
            0.0
        } else {
            rank_frac.clamp(0.0, 1.0)
        };
        let band = ((n as f32 * SPAWN_BAND).ceil() as usize).clamp(1, n);
        let hash = mix64(salt ^ mix64(u64::from(r) + 0x5bd1_e995));
        let start = (frac * (n - band) as f32).round() as usize;
        let pick = (start + (unit(hash) * band as f32) as usize).min(n - 1);
        let index = cells[pick] as usize;
        let size = self.size as usize;
        let jitter = [
            unit(mix64(hash ^ 0x1234_5678)) - 0.5,
            unit(mix64(hash ^ 0x8765_4321)) - 0.5,
        ];
        [
            self.origin[0] + ((index % size) as f32 + 0.5 + 0.9 * jitter[0]) * self.cell,
            self.origin[1] + ((index / size) as f32 + 0.5 + 0.9 * jitter[1]) * self.cell,
        ]
    }

    /// The box around every land, the empty continents included: (min, max).
    pub fn bounds(&self) -> Option<(Vec2, Vec2)> {
        (self.regions.iter().chain(&self.blank))
            .map(|region| region.bbox)
            .reduce(|(a, b), (lo, hi)| {
                (
                    [a[0].min(lo[0]), a[1].min(lo[1])],
                    [b[0].max(hi[0]), b[1].max(hi[1])],
                )
            })
    }

    /// Region id of a category, if it has land.
    pub fn region(&self, name: &str) -> Option<u8> {
        self.regions
            .iter()
            .position(|region| region.name == name)
            .map(|id| id as u8)
    }

    /// Region id per cell, row by row, [`OCEAN`] for none.
    #[cfg(test)]
    pub fn owners(&self) -> &[u8] {
        &self.owner
    }

    fn cell_at(&self, w: Vec2) -> Option<usize> {
        let x = (w[0] - self.origin[0]) / self.cell;
        let y = (w[1] - self.origin[1]) / self.cell;
        let size = self.size as f32;
        if !(x >= 0.0 && x < size && y >= 0.0 && y < size) {
            return None;
        }
        let size = self.size as usize;
        Some((y as usize).min(size - 1) * size + (x as usize).min(size - 1))
    }
}

struct Grid {
    size: usize,
    origin: Vec2,
    cell: f32,
}

impl Grid {
    /// Grid coordinates (cells, 0 at the top-left corner) to world.
    fn world(&self, g: Vec2) -> Vec2 {
        [
            self.origin[0] + g[0] * self.cell,
            self.origin[1] + g[1] * self.cell,
        ]
    }

    fn center(&self, index: usize) -> Vec2 {
        self.world([
            (index % self.size) as f32 + 0.5,
            (index / self.size) as f32 + 0.5,
        ])
    }

    fn index_of(&self, w: Vec2) -> usize {
        let clamp = |v: f32| (v.max(0.0) as usize).min(self.size - 1);
        let x = clamp((w[0] - self.origin[0]) / self.cell);
        let y = clamp((w[1] - self.origin[1]) / self.cell);
        y * self.size + x
    }
}

/// The warped position of every cell centre: fixed by the seed, whatever the weights.
fn warp_field(grid: &Grid, seed: u64) -> Vec<Vec2> {
    warp_field_scaled(grid, seed, WARP_AMP, WARP_FREQ)
}

/// Like [`warp_field`], with custom warp amplitude and frequency (used for nested sub-region maps).
fn warp_field_scaled(grid: &Grid, seed: u64, amp: f32, freq: f32) -> Vec<Vec2> {
    let (h, s1, s2) = warp_seeds(seed);
    // The lattice values each octave reads, hashed once instead of four times per cell.
    let far = grid.cell * grid.size as f32;
    let octaves = |s: Vec2| {
        let lo = [grid.origin[0] * freq + s[0], grid.origin[1] * freq + s[1]];
        let hi = [
            (grid.origin[0] + far) * freq + s[0],
            (grid.origin[1] + far) * freq + s[1],
        ];
        (
            Lattice::new(h, lo, hi),
            Lattice::new(second_octave_seed(h), second_octave(lo), second_octave(hi)),
        )
    };
    let (x1, x2) = octaves(s1);
    let (y1, y2) = octaves(s2);
    // Noise coordinates split by axis: a column (or row) shares its lattice cell and weight, so
    // they are worked out once per column and once per row.
    let knots = |axis: usize| -> Vec<[Knot; 4]> {
        (0..grid.size)
            .map(|i| {
                let f = (grid.origin[axis] + (i as f32 + 0.5) * grid.cell) * freq;
                let (a, b) = (f + s1[axis], f + s2[axis]);
                [
                    knot(a),
                    knot(second_octave([a, a])[axis]),
                    knot(b),
                    knot(second_octave([b, b])[axis]),
                ]
            })
            .collect()
    };
    let (columns, rows) = (knots(0), knots(1));
    let mut warped = Vec::with_capacity(grid.size * grid.size);
    for (row, ky) in rows.iter().enumerate() {
        for (column, kx) in columns.iter().enumerate() {
            let p = grid.center(row * grid.size + column);
            let fbm = |first: &Lattice, second: &Lattice, k: usize| {
                (value_noise(first, kx[k], ky[k]) + 0.5 * value_noise(second, kx[k + 1], ky[k + 1]))
                    / 1.5
            };
            warped.push([p[0] + amp * fbm(&x1, &x2, 0), p[1] + amp * fbm(&y1, &y2, 2)]);
        }
    }
    warped
}

/// The noise seed and the noise-space offsets s1 (x warp) and s2 (y warp) of a vault seed.
fn warp_seeds(seed: u64) -> (u64, Vec2, Vec2) {
    let h = mix64(seed ^ 0x9e37_79b9_7f4a_7c15);
    let offset = |salt: u64| -> Vec2 {
        [
            unit(mix64(h ^ salt)) * 256.0,
            unit(mix64(h ^ salt.rotate_left(17))) * 256.0,
        ]
    };
    (h, offset(1), offset(2))
}

/// A noise coordinate on one axis: its lattice cell and smoothstep weight.
#[derive(Clone, Copy)]
struct Knot {
    cell: i32,
    weight: f32,
}

fn knot(v: f32) -> Knot {
    let floor = v.floor();
    let t = v - floor;
    Knot {
        cell: floor as i32,
        weight: t * t * (3.0 - 2.0 * t),
    }
}

/// Lattice values over a rectangle of noise space, hashing on demand outside it.
struct Lattice {
    seed: u64,
    x0: i32,
    y0: i32,
    width: usize,
    height: usize,
    values: Vec<f32>,
}

impl Lattice {
    fn new(seed: u64, lo: Vec2, hi: Vec2) -> Self {
        let (x0, y0) = (lo[0].floor() as i32, lo[1].floor() as i32);
        let width = (hi[0].floor() as i32 - x0 + 2).max(0) as usize;
        let height = (hi[1].floor() as i32 - y0 + 2).max(0) as usize;
        let mut values = Vec::with_capacity(width * height);
        for y in 0..height as i32 {
            for x in 0..width as i32 {
                values.push(lattice(x0 + x, y0 + y, seed));
            }
        }
        Self {
            seed,
            x0,
            y0,
            width,
            height,
            values,
        }
    }

    fn get(&self, x: i32, y: i32) -> f32 {
        let (dx, dy) = (x - self.x0, y - self.y0);
        if dx >= 0 && dy >= 0 && (dx as usize) < self.width && (dy as usize) < self.height {
            self.values[dy as usize * self.width + dx as usize]
        } else {
            lattice(x, y, self.seed)
        }
    }
}

/// Weighted Voronoi on the warped points with per-continent organic angular silhouettes: the
/// closest anchor in units of its directional radius, if within 1. Ties go to the lower id.
fn rasterize(
    grid: &Grid,
    warped: &[Vec2],
    anchors: &[Vec2],
    radii: &[f32],
    shapes: &[ContinentShape],
) -> Vec<u8> {
    let size = grid.size;
    let mut owner = vec![OCEAN; size * size];
    let mut best = vec![1.0_f32; size * size];
    // The warp moves a point at most this far; angular lobes reach up to 1.55× radius.
    let reach = WARP_AMP * std::f32::consts::SQRT_2 + grid.cell;
    for (id, ((anchor, radius), shape)) in anchors.iter().zip(radii).zip(shapes).enumerate() {
        let max_r = radius * 1.55;
        let span = |axis: usize| {
            let lo = (anchor[axis] - max_r - reach - grid.origin[axis]) / grid.cell;
            let hi = (anchor[axis] + max_r + reach - grid.origin[axis]) / grid.cell;
            (lo.floor().max(0.0) as usize)..((hi.ceil().max(0.0) as usize).min(size))
        };
        let warp_scale = (radius / R0).clamp(0.35, 1.15);
        for y in span(1) {
            for x in span(0) {
                let index = y * size + x;
                let center = grid.center(index);
                let wx = center[0] + (warped[index][0] - center[0]) * warp_scale;
                let wy = center[1] + (warped[index][1] - center[1]) * warp_scale;
                let dx = wx - anchor[0];
                let dy = wy - anchor[1];
                let dist = (dx * dx + dy * dy).sqrt();
                let eff_radius = if dist > 1e-4 {
                    radius * shape.scale_at(dy.atan2(dx))
                } else {
                    *radius
                };
                let d = dist / eff_radius;
                if d < best[index] || (owner[index] == OCEAN && d <= 1.0) {
                    best[index] = d;
                    owner[index] = id as u8;
                }
            }
        }
    }
    owner
}

const STEPS4: [(isize, isize); 4] = [(0, -1), (1, 0), (0, 1), (-1, 0)];

fn neighbour(index: usize, size: usize, (dx, dy): (isize, isize)) -> Option<usize> {
    let x = (index % size) as isize + dx;
    let y = (index / size) as isize + dy;
    (x >= 0 && y >= 0 && (x as usize) < size && (y as usize) < size)
        .then(|| y as usize * size + x as usize)
}

/// Keeps each region to the 4-connected piece around its anchor. Other pieces become ocean when
/// they touch it, or join the region that touches them most when other regions surround them.
fn clean_fragments(owner: &mut [u8], size: usize, seeds: &[usize]) {
    let mut main = vec![false; owner.len()];
    let mut stack = Vec::new();
    for (id, &seed) in seeds.iter().enumerate() {
        if owner[seed] as usize != id || main[seed] {
            continue;
        }
        main[seed] = true;
        stack.push(seed);
        while let Some(index) = stack.pop() {
            for step in STEPS4 {
                if let Some(next) = neighbour(index, size, step)
                    && !main[next]
                    && owner[next] as usize == id
                {
                    main[next] = true;
                    stack.push(next);
                }
            }
        }
    }

    let mut seen = main.clone();
    let mut piece = Vec::new();
    for start in 0..owner.len() {
        let id = owner[start];
        if id == OCEAN || seen[start] {
            continue;
        }
        piece.clear();
        seen[start] = true;
        stack.push(start);
        let mut touches_ocean = false;
        let mut contacts = [0_u32; 256];
        while let Some(index) = stack.pop() {
            piece.push(index);
            for step in STEPS4 {
                match neighbour(index, size, step) {
                    None => touches_ocean = true,
                    Some(next) if owner[next] == OCEAN => touches_ocean = true,
                    Some(next) if owner[next] == id => {
                        if !seen[next] {
                            seen[next] = true;
                            stack.push(next);
                        }
                    }
                    Some(next) if main[next] => contacts[owner[next] as usize] += 1,
                    Some(_) => {}
                }
            }
        }
        let (best, count) = contacts
            .iter()
            .enumerate()
            .fold((OCEAN, 0), |acc, (other, &count)| {
                if count > acc.1 {
                    (other as u8, count)
                } else {
                    acc
                }
            });
        let new = if touches_ocean || count == 0 {
            OCEAN
        } else {
            best
        };
        for &index in &piece {
            owner[index] = new;
            main[index] = new != OCEAN;
        }
    }
}

/// 3-4 chamfer distance from each land cell to the nearest cell of another owner or the grid
/// edge.
fn chamfer(owner: &[u8], size: usize) -> Vec<u32> {
    let mut depth: Vec<u32> = owner
        .iter()
        .map(|&id| if id == OCEAN { 0 } else { u32::MAX })
        .collect();
    let forward = [(-1, -1, 4), (0, -1, 3), (1, -1, 4), (-1, 0, 3)];
    let backward = [(1, 0, 3), (-1, 1, 4), (0, 1, 3), (1, 1, 4)];
    let n = size as isize;
    let relax = |x: isize, y: isize, mask: &[(isize, isize, u32)], depth: &mut Vec<u32>| {
        let index = (y * n + x) as usize;
        let own = owner[index];
        if own == OCEAN {
            return;
        }
        let mut best = depth[index];
        for &(dx, dy, w) in mask {
            let (nx, ny) = (x + dx, y + dy);
            let from = if nx >= 0 && ny >= 0 && nx < n && ny < n {
                let next = (ny * n + nx) as usize;
                if owner[next] == own { depth[next] } else { 0 }
            } else {
                0
            };
            best = best.min(from.saturating_add(w));
        }
        depth[index] = best;
    };
    for y in 0..n {
        for x in 0..n {
            relax(x, y, &forward, &mut depth);
        }
    }
    for y in (0..n).rev() {
        for x in (0..n).rev() {
            relax(x, y, &backward, &mut depth);
        }
    }
    depth
}

/// Outward normals of a cell's sides: top, right, bottom, left. Walking a side goes along the
/// next side's normal, so a lone cell is walked clockwise on screen.
const NORMALS: [(isize, isize); 4] = [(0, -1), (1, 0), (0, 1), (-1, 0)];

/// Coasts of region `id`: marching squares on the mask (the midpoints of the boundary cell sides,
/// with diagonal touches kept apart), then Ramer-Douglas-Peucker and one Chaikin pass. Grid
/// coordinates. `visited` holds a bit per cell side and must not be shared between owners.
fn contours(
    owner: &[u8],
    size: usize,
    id: u8,
    (min, max): ([usize; 2], [usize; 2]),
    visited: &mut [u8],
) -> Vec<Vec<Vec2>> {
    let inside = |x: isize, y: isize| {
        x >= 0
            && y >= 0
            && (x as usize) < size
            && (y as usize) < size
            && owner[y as usize * size + x as usize] == id
    };
    let boundary =
        |x: isize, y: isize, side: usize| !inside(x + NORMALS[side].0, y + NORMALS[side].1);
    let mut rings = Vec::new();
    if min[0] > max[0] {
        return rings;
    }
    for y in min[1]..=max[1] {
        for x in min[0]..=max[0] {
            let (x, y) = (x as isize, y as isize);
            if !inside(x, y) {
                continue;
            }
            for side in 0..4 {
                let bit = 1 << side;
                if visited[y as usize * size + x as usize] & bit != 0 || !boundary(x, y, side) {
                    continue;
                }
                let start = (x, y, side);
                let mut at = start;
                let mut ring = Vec::new();
                loop {
                    let (cx, cy, s) = at;
                    visited[cy as usize * size + cx as usize] |= 1 << s;
                    let (nx, ny) = NORMALS[s];
                    ring.push([
                        cx as f32 + 0.5 + 0.5 * nx as f32,
                        cy as f32 + 0.5 + 0.5 * ny as f32,
                    ]);
                    let (tx, ty) = NORMALS[(s + 1) % 4];
                    let ahead = (cx + tx, cy + ty);
                    at = if !inside(ahead.0, ahead.1) {
                        (cx, cy, (s + 1) % 4)
                    } else if !inside(ahead.0 + nx, ahead.1 + ny) {
                        (ahead.0, ahead.1, s)
                    } else {
                        (ahead.0 + nx, ahead.1 + ny, (s + 3) % 4)
                    };
                    if at == start {
                        break;
                    }
                }
                rings.push(chaikin(&simplify_closed(&ring, SIMPLIFY_CELLS)));
            }
        }
    }
    rings
}

/// Ramer-Douglas-Peucker on a closed ring, split at its first point and the point farthest from
/// it. Rings it would reduce below a triangle are kept as they are.
fn simplify_closed(ring: &[Vec2], epsilon: f32) -> Vec<Vec2> {
    if ring.len() < 4 {
        return ring.to_vec();
    }
    let far = (1..ring.len())
        .max_by(|a, b| dist2(ring[0], ring[*a]).total_cmp(&dist2(ring[0], ring[*b])))
        .unwrap_or(1);
    let mut keep = vec![false; ring.len() + 1];
    let closed: Vec<Vec2> = ring.iter().copied().chain([ring[0]]).collect();
    keep[0] = true;
    keep[far] = true;
    keep[ring.len()] = true;
    let mut stack = vec![(0, far), (far, ring.len())];
    while let Some((a, b)) = stack.pop() {
        let mut worst = (0.0, 0);
        for i in a + 1..b {
            let d = segment_dist2(closed[i], closed[a], closed[b]);
            if d > worst.0 {
                worst = (d, i);
            }
        }
        if worst.0 > epsilon * epsilon {
            keep[worst.1] = true;
            stack.push((a, worst.1));
            stack.push((worst.1, b));
        }
    }
    let out: Vec<Vec2> = (0..ring.len())
        .filter(|i| keep[*i])
        .map(|i| ring[i])
        .collect();
    if out.len() < 3 { ring.to_vec() } else { out }
}

/// One pass of Chaikin corner cutting on a closed ring.
fn chaikin(ring: &[Vec2]) -> Vec<Vec2> {
    let n = ring.len();
    let mut out = Vec::with_capacity(2 * n);
    for i in 0..n {
        let (a, b) = (ring[i], ring[(i + 1) % n]);
        out.push([0.75 * a[0] + 0.25 * b[0], 0.75 * a[1] + 0.25 * b[1]]);
        out.push([0.25 * a[0] + 0.75 * b[0], 0.25 * a[1] + 0.75 * b[1]]);
    }
    out
}

fn segment_dist2(p: Vec2, a: Vec2, b: Vec2) -> f32 {
    let ab = [b[0] - a[0], b[1] - a[1]];
    let len2 = ab[0] * ab[0] + ab[1] * ab[1];
    let t = if len2 > 0.0 {
        (((p[0] - a[0]) * ab[0] + (p[1] - a[1]) * ab[1]) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    dist2(p, [a[0] + t * ab[0], a[1] + t * ab[1]])
}

fn dist2(a: Vec2, b: Vec2) -> f32 {
    let (dx, dy) = (a[0] - b[0], a[1] - b[1]);
    dx * dx + dy * dy
}

fn scale(v: Vec2, by: f32) -> Vec2 {
    [v[0] * by, v[1] * by]
}

/// Slot `i` for unknown folders: [`FREE_SLOTS`], then rings 4 and up of the lattice.
fn free_slot(i: usize) -> Vec2 {
    if let Some(slot) = FREE_SLOTS.get(i) {
        return *slot;
    }
    let mut i = i - FREE_SLOTS.len();
    let mut ring = 4;
    loop {
        let sites = hex_ring(ring);
        if i < sites.len() {
            return sites[i];
        }
        i -= sites.len();
        ring += 1;
    }
}

/// Lattice sites `n` steps from the centre, by distance, then clockwise from the top.
fn hex_ring(n: i32) -> Vec<Vec2> {
    let mut sites = Vec::new();
    for a in -n..=n {
        for b in -n..=n {
            if (a.abs() + b.abs() + (a + b).abs()) / 2 == n {
                sites.push([b as f32 * H, a as f32 + b as f32 * 0.5]);
            }
        }
    }
    sites.sort_by(|p, q| {
        let rank = |v: &Vec2| {
            (
                (dist2(*v, [0.0, 0.0]).sqrt() * 1000.0).round() as i64,
                angle(*v),
            )
        };
        let (rp, rq) = (rank(p), rank(q));
        rp.0.cmp(&rq.0).then(rp.1.total_cmp(&rq.1))
    });
    sites
}

/// Clockwise angle on screen from the top, in [0, 2π).
fn angle(v: Vec2) -> f32 {
    let a = v[0].atan2(-v[1]);
    if a < 0.0 {
        a + std::f32::consts::TAU
    } else {
        a
    }
}

/// splitmix64 finalizer.
fn mix64(mut h: u64) -> u64 {
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// A hash to [0, 1).
fn unit(h: u64) -> f32 {
    (h >> 40) as f32 / (1_u64 << 24) as f32
}

/// Lattice value in [-1, 1].
fn lattice(x: i32, y: i32, seed: u64) -> f32 {
    let h = mix64(
        seed ^ (x as u32 as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ (y as u32 as u64).wrapping_mul(0xc2b2_ae3d_27d4_eb4f),
    );
    unit(h) * 2.0 - 1.0
}

/// Value noise in [-1, 1] with smoothstep interpolation.
fn value_noise(lattice: &Lattice, x: Knot, y: Knot) -> f32 {
    let (a, b) = (lattice.get(x.cell, y.cell), lattice.get(x.cell + 1, y.cell));
    let (c, d) = (
        lattice.get(x.cell, y.cell + 1),
        lattice.get(x.cell + 1, y.cell + 1),
    );
    let top = a + x.weight * (b - a);
    let bottom = c + x.weight * (d - c);
    top + y.weight * (bottom - top)
}

/// Where the second octave (twice the frequency, shifted) reads noise space.
fn second_octave(p: Vec2) -> Vec2 {
    [p[0] * 2.0 + 17.3, p[1] * 2.0 + 41.9]
}

fn second_octave_seed(seed: u64) -> u64 {
    mix64(seed ^ 0xa5a5)
}

#[derive(Clone, Copy)]
struct Fnv(u64);

impl Default for Fnv {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Fnv {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::memory::FOLDERS;
    use super::*;

    fn cat(name: &str, weight: f32, notes: u32) -> CatInput {
        CatInput {
            name: name.into(),
            label: None,
            weight,
            notes,
        }
    }

    /// The 16 known folders with varied weights, plus the root notes.
    fn vault(seed: u64) -> MapInput {
        let weights = [
            40.0, 120.0, 15.0, 8.0, 22.0, 9.0, 60.0, 85.0, 140.0, 33.0, 300.0, 18.0, 70.0, 5.0,
            110.0, 12.0,
        ];
        let mut cats: Vec<CatInput> = FOLDERS
            .iter()
            .zip(weights)
            .map(|(name, weight)| cat(name, weight, (weight / 2.0) as u32 + 1))
            .collect();
        cats.push(cat("other", 6.0, 3));
        MapInput {
            seed,
            cats,
            links: Vec::new(),
        }
    }

    fn owner_hash(map: &BiomeMap) -> u64 {
        let mut hash = Fnv::default();
        hash.write(map.owners());
        hash.0
    }

    fn area(ring: &[Vec2]) -> f32 {
        let n = ring.len();
        (0..n)
            .map(|i| {
                let (a, b) = (ring[i], ring[(i + 1) % n]);
                a[0] * b[1] - b[0] * a[1]
            })
            .sum::<f32>()
            / 2.0
    }

    fn components(map: &BiomeMap, id: u8) -> usize {
        let size = map.size as usize;
        let mut seen = vec![false; size * size];
        let mut count = 0;
        for start in 0..size * size {
            if map.owner[start] != id || seen[start] {
                continue;
            }
            count += 1;
            seen[start] = true;
            let mut stack = vec![start];
            while let Some(index) = stack.pop() {
                for step in STEPS4 {
                    if let Some(next) = neighbour(index, size, step)
                        && !seen[next]
                        && map.owner[next] == id
                    {
                        seen[next] = true;
                        stack.push(next);
                    }
                }
            }
        }
        count
    }

    /// q = p + A·(fbm(p·f + s1), fbm(p·f + s2)), hashing every lattice value.
    fn direct_warp(p: Vec2, seed: u64) -> Vec2 {
        let (h, s1, s2) = warp_seeds(seed);
        let noise = |q: Vec2, seed: u64| {
            let (fx, fy) = (q[0].floor(), q[1].floor());
            let (x, y) = (fx as i32, fy as i32);
            let smooth = |t: f32| t * t * (3.0 - 2.0 * t);
            let (u, v) = (smooth(q[0] - fx), smooth(q[1] - fy));
            let l = |dx, dy| lattice(x + dx, y + dy, seed);
            let top = l(0, 0) + u * (l(1, 0) - l(0, 0));
            let bottom = l(0, 1) + u * (l(1, 1) - l(0, 1));
            top + v * (bottom - top)
        };
        let fbm =
            |q: Vec2| (noise(q, h) + 0.5 * noise(second_octave(q), second_octave_seed(h))) / 1.5;
        let f = [p[0] * WARP_FREQ, p[1] * WARP_FREQ];
        [
            p[0] + WARP_AMP * fbm([f[0] + s1[0], f[1] + s1[1]]),
            p[1] + WARP_AMP * fbm([f[0] + s2[0], f[1] + s2[1]]),
        ]
    }

    #[test]
    fn warp_matches_the_direct_formula_and_stays_small() {
        for seed in [0, 5, u64::MAX] {
            let map = build(&vault(seed));
            let grid = Grid {
                size: map.size as usize,
                origin: map.origin,
                cell: map.cell,
            };
            let warped = warp_field(&grid, seed);
            for (index, q) in warped.iter().enumerate() {
                let p = grid.center(index);
                assert!(dist2(*q, p).sqrt() <= WARP_AMP * std::f32::consts::SQRT_2);
                if index % 97 == 0 {
                    assert_eq!(*q, direct_warp(p, seed), "cell {index}");
                }
            }
        }
    }

    #[test]
    fn anchors_cover_the_known_folders_on_a_lattice() {
        let mut names: Vec<&str> = ANCHORS.iter().map(|(name, _)| *name).collect();
        names.sort_unstable();
        let mut folders = FOLDERS.to_vec();
        folders.sort_unstable();
        assert_eq!(names, folders);
        let all: Vec<Vec2> = ANCHORS
            .iter()
            .map(|(_, at)| *at)
            .chain(FREE_SLOTS.iter().copied())
            .collect();
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert!(dist2(*a, *b) > 0.50, "{a:?} {b:?}");
            }
        }
        assert!(free_slot(FREE_SLOTS.len())[0].is_finite());
    }

    #[test]
    fn same_input_gives_the_same_map_and_another_seed_another() {
        let a = build(&vault(7));
        let b = build(&vault(7));
        assert_eq!(owner_hash(&a), owner_hash(&b));
        assert_eq!(a.regions, b.regions);
        assert_eq!(a.key, b.key);
        let c = build(&vault(8));
        assert_ne!(owner_hash(&a), owner_hash(&c));
        assert_ne!(a.key, c.key);
        // Input order does not matter.
        let mut shuffled = vault(7);
        shuffled.cats.reverse();
        assert_eq!(owner_hash(&build(&shuffled)), owner_hash(&a));
    }

    #[test]
    fn each_region_is_one_piece_around_its_anchor() {
        for seed in 0..12 {
            let mut input = vault(seed);
            input.cats[(seed as usize) % 16].weight = 1e6;
            let map = build(&input);
            assert_eq!(map.regions.len(), 17);
            for (id, region) in map.regions.iter().enumerate() {
                let id = id as u8;
                assert_eq!(map.owner_at(region.anchor), Some(id), "{}", region.name);
                assert_eq!(components(&map, id), 1, "{} seed {seed}", region.name);
                assert_eq!(map.owner_at(region.core), Some(id));
            }
        }
    }

    #[test]
    fn regions_never_pass_the_area_ceiling() {
        let start = std::f32::consts::PI * R0 * R0;
        for seed in 0..8 {
            for heavy in [1.0, 10.0, 1e3, 1e9] {
                let mut input = vault(seed);
                for cat in input.cats.iter_mut().step_by(3) {
                    cat.weight *= heavy;
                }
                let map = build(&input);
                for region in &map.regions {
                    let ratio = region.cells as f32 * map.cell * map.cell / start;
                    assert!(ratio <= MAX_GROWTH * 1.05, "{} {ratio}", region.name);
                    assert!(region.density >= 1.0);
                }
            }
        }
        let mut input = vault(1);
        input.cats[0].weight = 1e4;
        let map = build(&input);
        let heavy = &map.regions[map.region(FOLDERS[0]).unwrap() as usize];
        assert!(heavy.density > 10.0);
    }

    #[test]
    fn one_more_note_moves_few_cells() {
        for seed in 0..4 {
            let before = build(&vault(seed));
            let land = before.owners().iter().filter(|o| **o != OCEAN).count();
            for i in 0..17 {
                let mut input = vault(seed);
                input.cats[i].weight += 2.0;
                input.cats[i].notes += 1;
                let after = build(&input);
                let moved = before
                    .owners()
                    .iter()
                    .zip(after.owners())
                    .filter(|(a, b)| a != b)
                    .count();
                assert!(
                    (moved as f32) < 0.03 * land as f32,
                    "seed {seed} cat {i}: {moved} of {land}"
                );
            }
        }
    }

    #[test]
    fn unknown_folders_take_the_free_slots_alphabetically() {
        let mut input = vault(3);
        input.cats.push(cat("zebra", 10.0, 4));
        input.cats.push(cat("alpha", 10.0, 4));
        let map = build(&input);
        let at = |name: &str| map.regions[map.region(name).unwrap() as usize].anchor;
        assert_eq!(at("alpha"), scale(FREE_SLOTS[0], D));
        assert_eq!(at("other"), scale(FREE_SLOTS[1], D));
        assert_eq!(at("zebra"), scale(FREE_SLOTS[2], D));

        let mut input = vault(3);
        input.cats.retain(|cat| cat.name != "other");
        input.cats.push(cat("mystery", 4.0, 1));
        let map = build(&input);
        assert_eq!(at_of(&map, "mystery"), scale(FREE_SLOTS[0], D));
    }

    #[test]
    fn wiki_lands_take_vacant_anchors_and_large_ones_both_sides() {
        let vacant: Vec<Vec2> = ANCHORS.iter().map(|(_, at)| *at).collect();
        let large = ["wiki/a", "wiki/b", "wiki/c", "wiki/d"].map(|key| (key, 100));
        let small = ["wiki/e", "wiki/f", "wiki/g"].map(|key| (key, 10));
        let lands = [&large[..], &small[..]].concat();
        let places = place_lands(&lands, &vacant, 0);
        assert!(places.iter().all(|at| vacant.contains(at)));
        for (i, at) in places.iter().enumerate() {
            assert!(!places[..i].contains(at), "two lands on one spot");
        }
        let left = places[..4].iter().filter(|at| at[0] < MIDDLE).count();
        assert_eq!(left, 2);
        // One more small land leaves the large ones where they are.
        let more = [&lands[..], &[("wiki/h", 10)]].concat();
        assert_eq!(place_lands(&more, &vacant, 0)[..4], places[..4]);
        // With no vacant anchor they go to the free slots the other folders leave.
        let places = place_lands(&lands, &[], 2);
        assert!(places.iter().all(|at| FREE_SLOTS[2..].contains(at)));
    }

    #[test]
    fn wiki_lands_leave_the_history_folders_in_place() {
        let mut input = vault(3);
        input
            .cats
            .retain(|cat| cat.name != "modules" && cat.name != "user");
        for key in ["wiki/a", "wiki/b", "wiki/c"] {
            input.cats.push(CatInput {
                label: Some(key[5..].to_owned()),
                ..cat(key, 30.0, 20)
            });
        }
        let map = build(&input);
        assert_eq!(map.regions.len(), 18);
        assert_eq!(at_of(&map, "files"), at_of(&build(&vault(3)), "files"));
        assert_eq!(at_of(&map, "other"), scale(FREE_SLOTS[0], D));
        let region = &map.regions[map.region("wiki/b").unwrap() as usize];
        assert_eq!(region.label, "b");
        // A new label is a new map.
        let old = key(&input);
        input.cats.last_mut().unwrap().label = Some("other name".into());
        assert_ne!(key(&input), old);
    }

    fn at_of(map: &BiomeMap, name: &str) -> Vec2 {
        map.regions[map.region(name).unwrap() as usize].anchor
    }

    #[test]
    fn empty_categories_keep_their_anchor_without_land() {
        let mut input = vault(5);
        input.cats[0].notes = 0;
        let map = build(&input);
        assert_eq!(map.region(FOLDERS[0]), None);
        let reserved = ANCHORS.iter().find(|(n, _)| *n == FOLDERS[0]).unwrap().1;
        assert_eq!(map.owner_at(scale(reserved, D)), None);
        assert_eq!(map.regions.len(), 16);
    }

    #[test]
    fn a_vault_with_two_notes_yields_all_the_continents() {
        let map = build(&MapInput {
            seed: 7,
            cats: vec![cat("other", 2.0, 2)],
            links: Vec::new(),
        });
        let mut names: Vec<&str> = (map.regions.iter().chain(&map.blank))
            .map(|region| region.name.as_str())
            .collect();
        names.sort_unstable();
        let mut want = FOLDERS.to_vec();
        want.retain(|folder| !LEGACY_FOLDERS.contains(folder));
        want.extend(["other", "wiki/"]);
        want.sort_unstable();
        assert_eq!(names, want);
        for (name, at) in ANCHORS {
            if LEGACY_FOLDERS.contains(name) {
                continue;
            }
            let region = map.blank.iter().find(|region| region.name == *name);
            assert_eq!(region.unwrap().anchor, scale(*at, D), "{name}");
        }
    }

    #[test]
    fn anchors_are_fixed_across_seeds() {
        let maps: Vec<BiomeMap> = [1, 99, u64::MAX].map(|seed| build(&vault(seed))).into();
        for (name, at) in ANCHORS {
            for map in &maps {
                assert_eq!(at_of(map, name), scale(*at, D));
            }
        }
        assert_eq!(maps[0].origin, maps[1].origin);
        assert_eq!(maps[0].cell, maps[1].cell);
    }

    #[test]
    fn contours_are_closed_and_match_the_cell_area() {
        for seed in 0..4 {
            let map = build(&vault(seed));
            let cell_area = map.cell * map.cell;
            for region in &map.regions {
                assert!(!region.contours.is_empty());
                let mut total = 0.0;
                for ring in &region.contours {
                    assert!(ring.len() >= 3);
                    // Closed: the closing edge is no longer than the longest other edge.
                    let gap = dist2(ring[0], ring[ring.len() - 1]);
                    let longest = ring
                        .windows(2)
                        .map(|w| dist2(w[0], w[1]))
                        .fold(0.0, f32::max);
                    assert!(gap <= longest + 1e-3, "{} gap {gap}", region.name);
                    total += area(ring);
                    for p in ring {
                        assert!(p[0] >= region.bbox.0[0] - 1e-3 && p[0] <= region.bbox.1[0] + 1e-3);
                        assert!(p[1] >= region.bbox.0[1] - 1e-3 && p[1] <= region.bbox.1[1] + 1e-3);
                    }
                }
                let cells = region.cells as f32 * cell_area;
                // The organic coast cuts corners, so the outline holds less than the cells.
                let tol = (0.30 * cells).max(6.0 * cell_area);
                assert!(
                    (total - cells).abs() <= tol,
                    "{}: contour {total} cells {cells}",
                    region.name
                );
            }
        }
    }

    #[test]
    fn lone_cell_traces_a_clockwise_diamond() {
        let size = 4;
        let mut owner = vec![OCEAN; size * size];
        owner[5] = 0;
        // Diagonal neighbour: a separate ring.
        owner[10] = 0;
        let mut visited = vec![0; size * size];
        let rings = contours(&owner, size, 0, ([1, 1], [2, 2]), &mut visited);
        assert_eq!(rings.len(), 2);
        for ring in rings {
            // The marching-squares diamond, then Chaikin keeps 7/8 of it.
            assert!((area(&ring) - 0.5 * 0.875).abs() < 1e-5, "{}", area(&ring));
        }
    }

    #[test]
    fn inside_agrees_with_owner_at() {
        let map = build(&vault(11));
        let span = map.cell * map.size as f32;
        let mut h = 1_u64;
        for _ in 0..20_000 {
            h = mix64(h);
            let w = [
                map.origin[0] - 50.0 + unit(h) * (span + 100.0),
                map.origin[1] - 50.0 + unit(mix64(h ^ 7)) * (span + 100.0),
            ];
            let owner = map.owner_at(w);
            for id in 0..map.regions.len() as u8 {
                assert_eq!(map.inside(id, w), owner == Some(id));
            }
            assert!(!map.inside(OCEAN, w));
        }
    }

    #[test]
    fn spawn_lands_inside_and_ranks_by_distance_to_the_core() {
        let map = build(&vault(2));
        for (id, region) in map.regions.iter().enumerate() {
            let id = id as u8;
            let (mut near, mut far) = (0.0, 0.0);
            for salt in 0..200_u64 {
                for frac in [0.0, 0.3, 0.7, 1.0] {
                    assert!(map.inside(id, map.spawn(id, salt, frac)), "{}", region.name);
                }
                near += dist2(map.spawn(id, salt, 0.0), region.core).sqrt();
                far += dist2(map.spawn(id, salt, 1.0), region.core).sqrt();
            }
            assert!(near < far, "{}", region.name);
            assert_eq!(map.spawn(id, 9, 0.5), map.spawn(id, 9, 0.5));
        }
    }

    #[test]
    fn cache_rebuilds_only_when_the_quantized_key_changes() {
        let mut cache = MapCache::default();
        let a = cache.get(&vault(4));
        let mut nudged = vault(4);
        nudged.cats[0].weight *= 1.004;
        assert_eq!(key(&nudged), a.key);
        assert!(Arc::ptr_eq(&a, &cache.get(&nudged)));
        let mut moved = vault(4);
        moved.cats[0].weight *= 1.2;
        let b = cache.get(&moved);
        assert!(!Arc::ptr_eq(&a, &b));
        assert_ne!(a.key, b.key);
    }

    /// Writes `graph-map.pgm` and `graph-map.svg` into the cargo target directory.
    #[test]
    #[ignore]
    fn map_dump() {
        let map = build(&vault(42));
        let size = map.size as usize;
        let exe = std::env::current_exe().unwrap();
        // The profile directory's parent: `--target-dir`, or `target` by default.
        let target = exe
            .ancestors()
            .find(|dir| {
                dir.file_name()
                    .is_some_and(|n| n == "debug" || n == "release")
            })
            .and_then(|profile| profile.parent())
            .unwrap()
            .to_path_buf();
        let mut pgm = format!("P5\n{size} {size}\n255\n").into_bytes();
        let mut shade: Vec<u8> = map
            .owners()
            .iter()
            .map(|&o| {
                if o == OCEAN {
                    0
                } else {
                    60 + ((o as u32 * 37) % 190) as u8
                }
            })
            .collect();
        for region in &map.regions {
            let at = |w: Vec2| {
                let x = ((w[0] - map.origin[0]) / map.cell) as usize;
                let y = ((w[1] - map.origin[1]) / map.cell) as usize;
                y.min(size - 1) * size + x.min(size - 1)
            };
            shade[at(region.anchor)] = 255;
            shade[at(region.core)] = 0;
        }
        pgm.extend(shade);
        std::fs::write(target.join("graph-map.pgm"), pgm).unwrap();

        let side = map.cell * size as f32;
        let mut svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' viewBox='{} {} {side} {side}' \
             width='1024' height='1024' style='background:#111'>\n",
            map.origin[0], map.origin[1]
        );
        for (id, region) in map.regions.iter().enumerate() {
            let hue = id * 360 / map.regions.len();
            let d: String = region
                .contours
                .iter()
                .map(|ring| {
                    let pts: Vec<String> = ring
                        .iter()
                        .map(|p| format!("{:.1},{:.1}", p[0], p[1]))
                        .collect();
                    format!("M{}Z", pts.join("L"))
                })
                .collect();
            svg += &format!(
                "<path d='{d}' fill='hsl({hue},45%,35%)' fill-rule='evenodd' stroke='#ddd' \
                 stroke-width='3'/>\n<text x='{}' y='{}' fill='#fff' font-size='40' \
                 text-anchor='middle'>{}</text>\n",
                region.core[0], region.core[1], region.name
            );
            let vertices: usize = region.contours.iter().map(Vec::len).sum();
            println!(
                "{:10} cells {:5} radius {:5.0} density {:5.2} rings {} vertices {vertices}",
                region.name,
                region.cells,
                region.radius,
                region.density,
                region.contours.len()
            );
        }
        svg += "</svg>\n";
        std::fs::write(target.join("graph-map.svg"), svg).unwrap();
        println!("wrote {}", target.join("graph-map.{pgm,svg}").display());
    }

    /// Time of `build` for 17 categories; run in release.
    #[test]
    #[ignore]
    fn map_cost() {
        let runs = 50;
        let _ = build(&vault(0));
        let start = std::time::Instant::now();
        for seed in 0..runs {
            std::hint::black_box(build(&vault(seed)));
        }
        let ms = start.elapsed().as_secs_f64() * 1000.0 / runs as f64;
        println!("build with 17 regions: {ms:.2} ms");

        let map = build(&vault(0));
        let size = map.size as usize;
        let grid = Grid {
            size,
            origin: map.origin,
            cell: map.cell,
        };
        let anchors: Vec<Vec2> = map.regions.iter().map(|r| r.anchor).collect();
        let radii: Vec<f32> = map.regions.iter().map(|r| r.radius).collect();
        let seeds: Vec<usize> = anchors.iter().map(|a| grid.index_of(*a)).collect();
        let time = |label: &str, f: &mut dyn FnMut()| {
            let start = std::time::Instant::now();
            for _ in 0..runs {
                f();
            }
            let ms = start.elapsed().as_secs_f64() * 1000.0 / runs as f64;
            println!("  {label:12} {ms:.2} ms");
        };
        let warped = warp_field(&grid, 0);
        time("warp", &mut || {
            std::hint::black_box(warp_field(&grid, 0));
        });
        let shapes: Vec<ContinentShape> = map
            .regions
            .iter()
            .map(|r| ContinentShape::new(0, &r.name, Vec::new()))
            .collect();
        let mut owner = Vec::new();
        time("rasterize", &mut || {
            owner = rasterize(&grid, &warped, &anchors, &radii, &shapes);
            clean_fragments(&mut owner, size, &seeds);
        });
        time("chamfer", &mut || {
            std::hint::black_box(chamfer(&owner, size));
        });
        time("contours", &mut || {
            let mut visited = vec![0; size * size];
            for (id, region) in map.regions.iter().enumerate() {
                let lo = ((region.bbox.0[0] - map.origin[0]) / map.cell) as usize;
                let top = ((region.bbox.0[1] - map.origin[1]) / map.cell) as usize;
                let hi = ((region.bbox.1[0] - map.origin[0]) / map.cell) as usize - 1;
                let bottom = ((region.bbox.1[1] - map.origin[1]) / map.cell) as usize - 1;
                let bounds = ([lo, top], [hi, bottom]);
                std::hint::black_box(contours(&owner, size, id as u8, bounds, &mut visited));
            }
        });
    }

    #[test]
    fn label_propagation_is_deterministic_and_recovers_clusters() {
        // Three 5-node cliques bridged lightly, plus two isolated nodes (15 and 16).
        let mut edges = Vec::new();
        for cluster in 0..3 {
            let base = cluster * 5;
            for i in 0..5 {
                for j in (i + 1)..5 {
                    edges.push((base + i, base + j));
                }
            }
        }
        edges.push((4, 5));
        edges.push((9, 10));
        // Duplicate and reversed edges must not change the result.
        let mut shuffled = edges.clone();
        shuffled.reverse();
        shuffled.push((5, 4));
        shuffled.push((0, 0)); // self-loop ignored

        let a = label_propagate(17, &edges, 10);
        let b = label_propagate(17, &edges, 10);
        let c = label_propagate(17, &shuffled, 10);
        assert_eq!(a, b);
        assert_eq!(a, c);
        // Each clique converges to one label, distinct from the other cliques.
        assert!(a[0..5].iter().all(|&l| l == a[0]));
        assert!(a[5..10].iter().all(|&l| l == a[5]));
        assert!(a[10..15].iter().all(|&l| l == a[10]));
        assert_ne!(a[0], a[5]);
        assert_ne!(a[5], a[10]);
        assert_ne!(a[0], a[10]);
        // Isolated nodes keep their own label.
        assert_eq!(a[15], 15);
        assert_eq!(a[16], 16);

        // Tie-breaking picks the smallest label deterministically: node 0 connects to 1 and 2.
        let tie1 = label_propagate(3, &[(0, 1), (0, 2)], 1);
        assert_eq!(tie1, vec![1, 0, 0]);
        let tie2 = label_propagate(3, &[(0, 1), (0, 2)], 2);
        assert_eq!(tie2, vec![0, 0, 0]);
    }

    #[test]
    fn assign_subregions_caps_at_max_subregions_and_assigns_every_node() {
        // 60 distinct clusters (3 nodes each = 180 nodes) with varied importance.
        let cluster_count = 60usize;
        let mut labels = Vec::new();
        let mut importance = Vec::new();
        let mut names_owned = Vec::new();
        for c in 0..cluster_count {
            for k in 0..3 {
                labels.push(c);
                // Cluster `c` has total importance proportional to `c + 1`.
                importance.push((c + 1) as f32 + k as f32 * 0.1);
                names_owned.push(format!("note-{c}-{k}"));
            }
        }
        let name_refs: Vec<&str> = names_owned.iter().map(String::as_str).collect();
        let plan = assign_subregions(&labels, &importance, Some(&name_refs));
        let plan2 = assign_subregions(&labels, &importance, Some(&name_refs));
        assert_eq!(plan, plan2, "deterministic assignment");
        assert_eq!(plan.names.len(), MAX_SUBREGIONS);
        assert_eq!(plan.weights.len(), MAX_SUBREGIONS);
        assert_eq!(plan.names.last().map(String::as_str), Some("misc"));
        assert_eq!(plan.subregions.len(), labels.len());
        // Every node belongs to exactly one valid sub-region in `0..sub_count`.
        for &sub in &plan.subregions {
            assert!((sub as usize) < plan.names.len());
        }
        // Top 12 clusters (59 down to 48) map to 0..12 in descending importance order;
        // each named after its highest-importance node (`k == 2`).
        for rank in 0..(MAX_SUBREGIONS - 1) {
            let expected_cluster = cluster_count - 1 - rank;
            assert_eq!(plan.names[rank], format!("note-{expected_cluster}-2"));
            let start = expected_cluster * 3;
            assert!(
                plan.subregions[start..start + 3]
                    .iter()
                    .all(|&s| s == rank as u8)
            );
        }
        // Clusters 0..48 all merge into `"misc"` (id 12).
        let misc_id = (MAX_SUBREGIONS - 1) as u8;
        for c in 0..(cluster_count - (MAX_SUBREGIONS - 1)) {
            let start = c * 3;
            assert!(
                plan.subregions[start..start + 3]
                    .iter()
                    .all(|&s| s == misc_id)
            );
        }

        // Fewer than 12 clusters: no `"misc"` bucket created.
        // Cluster 1 has importance 5.0 (rank 0); clusters 0 and 2 tie at 3.0, so smallest label
        // (0) wins rank 1 and cluster 2 gets rank 2.
        let small = assign_subregions(&[0, 0, 1, 2], &[2.0, 1.0, 5.0, 3.0], None);
        assert_eq!(small.names.len(), 3);
        assert!(!small.names.iter().any(|n| n == "misc"));
        assert_eq!(small.subregions, vec![1, 1, 0, 2]);
    }

    #[test]
    fn subdivide_stays_strictly_inside_parent_mask_and_contours() {
        let parent = build(&vault(7));
        let sub_names: Vec<String> = (0..MAX_SUBREGIONS)
            .map(|i| {
                if i + 1 == MAX_SUBREGIONS {
                    "misc".to_owned()
                } else {
                    format!("sub-{i}")
                }
            })
            .collect();
        let sub_weights: Vec<f32> = (0..MAX_SUBREGIONS)
            .map(|i| 100.0 / (i as f32 + 1.0))
            .collect();

        // Check across several distinct parent regions.
        for parent_id in [0u8, 1, 5, 10] {
            let sub = subdivide(&parent, parent_id, &sub_names, &sub_weights, 42);
            let sub2 = subdivide(&parent, parent_id, &sub_names, &sub_weights, 42);
            assert_eq!(sub.key, sub2.key);
            assert_eq!(sub.owners(), sub2.owners());
            assert_eq!(sub.regions.len(), MAX_SUBREGIONS);

            let size = sub.size as usize;
            let grid = Grid {
                size,
                origin: sub.origin,
                cell: sub.cell,
            };

            // (1) Every occupied cell center lies strictly inside `parent_id`.
            let mut occupied = 0usize;
            for (index, &own) in sub.owners().iter().enumerate() {
                if own != OCEAN {
                    occupied += 1;
                    let center = grid.center(index);
                    assert_eq!(
                        parent.owner_at(center),
                        Some(parent_id),
                        "sub-cell {index} outside parent {parent_id}"
                    );
                }
            }
            assert!(occupied > 0);

            // (2) Every sub-region has land, anchor strictly inside parent, core inside itself,
            //     and every contour vertex inside the parent mask (or within half a parent cell).
            let half_parent = parent.cell * 0.5;
            let near_parent = |p: Vec2| {
                if parent.owner_at(p) == Some(parent_id) {
                    return true;
                }
                const OFFSETS: [[f32; 2]; 8] = [
                    [1.0, 0.0],
                    [-1.0, 0.0],
                    [0.0, 1.0],
                    [0.0, -1.0],
                    [0.707, 0.707],
                    [-0.707, 0.707],
                    [0.707, -0.707],
                    [-0.707, -0.707],
                ];
                OFFSETS.iter().any(|d| {
                    parent.owner_at([p[0] + d[0] * half_parent, p[1] + d[1] * half_parent])
                        == Some(parent_id)
                })
            };

            for (sid, region) in sub.regions.iter().enumerate() {
                let sid = sid as u8;
                assert!(region.cells > 0, "sub-region {sid} has no cells");
                assert_eq!(
                    parent.owner_at(region.anchor),
                    Some(parent_id),
                    "anchor of sub-region {sid} outside parent {parent_id}"
                );
                assert_eq!(sub.owner_at(region.core), Some(sid));
                assert_eq!(parent.owner_at(region.core), Some(parent_id));
                assert!(!region.contours.is_empty());
                for ring in &region.contours {
                    assert!(ring.len() >= 3);
                    for &vertex in ring {
                        assert!(
                            near_parent(vertex),
                            "contour vertex {vertex:?} of sub-region {sid} outside parent {parent_id}"
                        );
                    }
                }
                // Spawn points land strictly inside both the sub-region and the parent region.
                let spawned = sub.spawn(sid, 12345, 0.25);
                assert_eq!(sub.owner_at(spawned), Some(sid));
                assert_eq!(parent.owner_at(spawned), Some(parent_id));
            }
        }
    }
}

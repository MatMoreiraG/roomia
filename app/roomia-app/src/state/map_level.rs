//! The graph's Map level (zoomed out): the biome map, one land per folder with notes, and a few
//! dots per region. Pure state, no GPUI.
//!
//! Everything a Map frame needs is worked out once per layout ([`MapLevel::build`]): which notes
//! sit in which region, their importance, and the best [`MAX_DOTS_PER_REGION`] of each region
//! already placed. A frame then walks regions and those dots only, so its cost does not grow
//! with the number of notes.

use std::{collections::BTreeMap, rc::Rc};

use super::{
    graph_map::{BiomeMap, CatInput, MapInput},
    graph_sim::Vec2,
};

/// Below this camera zoom the graph shows the Map level, from it on the Region level (today's
/// note by note pipeline). It is the zoom where the first note names start to fade in
/// (`graph_scene`'s `LABEL_ZOOM - 0.1 - LABEL_FADE`), so the Region level always has names to
/// show and the Map level covers the zooms where notes were nameless dust.
pub const MAP_ZOOM: f32 = 0.85;

/// The most dots a region keeps: the largest `Budget::map_dots_per_region` (density Max).
pub const MAX_DOTS_PER_REGION: usize = 400;

/// Which picture the graph draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// Zoomed out: lands, region names and a few dots per region; no note hit-test.
    Map,
    /// Zoomed in: every note, its links and names.
    Region,
}

/// What the Map level needs to know about one note.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MapNote<'a> {
    /// The note's folder (first path segment): its region's name.
    pub folder: &'a str,
    /// Stable per-note hash; picks the dot's spot in its region.
    pub salt: u64,
    /// Importance rank in the vault, 0 first.
    pub rank: u32,
    pub score: f32,
    pub faded: bool,
}

/// One note's dot, placed in map units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MapDot {
    pub node: usize,
    pub at: Vec2,
    pub rank: u32,
    pub score: f32,
    pub faded: bool,
}

/// The notes of one region.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RegionNotes {
    pub notes: u32,
    /// Sum of the notes' importance: orders the region names.
    pub weight: f32,
    /// The region's best notes, most important first, at most [`MAX_DOTS_PER_REGION`].
    pub dots: Vec<MapDot>,
}

/// The Map level of one layout.
pub struct MapLevel {
    pub map: Rc<BiomeMap>,
    /// Per region id of `map`.
    pub regions: Vec<RegionNotes>,
    /// The box around every land, in map units.
    pub bounds: (Vec2, Vec2),
    /// What it was built for (the graph's build and the vault seed), so it is built once.
    pub built_for: (u64, u64),
}

impl std::fmt::Debug for MapLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MapLevel")
            .field("regions", &self.regions.len())
            .field("bounds", &self.bounds)
            .field("built_for", &self.built_for)
            .finish_non_exhaustive()
    }
}

/// The map's input for these notes: one category per folder, weighted by importance. The
/// sidebar card groups notes the same way, so both get the same map (and share its cache).
pub fn map_input(seed: u64, notes: &[MapNote]) -> MapInput {
    let mut cats: BTreeMap<&str, CatInput> = BTreeMap::new();
    for note in notes {
        let cat = cats.entry(note.folder).or_insert_with(|| CatInput {
            name: note.folder.to_owned(),
            weight: 0.0,
            notes: 0,
        });
        cat.weight += note.score.max(0.0);
        cat.notes += 1;
    }
    MapInput {
        seed,
        cats: cats.into_values().collect(),
    }
}

impl MapLevel {
    /// Sorts the notes into regions and places each region's best ones. Notes whose folder has
    /// no land are left out. Within a region the most important notes sit nearest the core,
    /// as on the sidebar card (`BiomeMap::spawn` with the place in the region's order).
    pub fn build(map: Rc<BiomeMap>, notes: &[MapNote], built_for: (u64, u64)) -> Self {
        let count = map.regions.len();
        let mut members: Vec<Vec<(u32, usize)>> = vec![Vec::new(); count];
        let mut regions = vec![RegionNotes::default(); count];
        let mut last: Option<(&str, Option<u8>)> = None;
        for (node, note) in notes.iter().enumerate() {
            let region = match last {
                Some((folder, region)) if folder == note.folder => region,
                _ => {
                    let region = map.region(note.folder);
                    last = Some((note.folder, region));
                    region
                }
            };
            let Some(region) = region else { continue };
            let id = region as usize;
            members[id].push((note.rank, node));
            regions[id].notes += 1;
            regions[id].weight += note.score.max(0.0);
        }
        for (id, list) in members.iter_mut().enumerate() {
            let keep = list.len().min(MAX_DOTS_PER_REGION);
            if keep < list.len() {
                list.select_nth_unstable(keep);
                list.truncate(keep);
            }
            list.sort_unstable();
            let last = (regions[id].notes as usize).saturating_sub(1).max(1) as f32;
            regions[id].dots = list
                .iter()
                .enumerate()
                .map(|(place, &(rank, node))| {
                    let note = &notes[node];
                    MapDot {
                        node,
                        at: map.spawn(id as u8, note.salt, place as f32 / last),
                        rank,
                        score: note.score,
                        faded: note.faded,
                    }
                })
                .collect();
        }
        let mut lo = [f32::MAX; 2];
        let mut hi = [f32::MIN; 2];
        for region in &map.regions {
            for axis in 0..2 {
                lo[axis] = lo[axis].min(region.bbox.0[axis]);
                hi[axis] = hi[axis].max(region.bbox.1[axis]);
            }
        }
        let bounds = if map.regions.is_empty() {
            ([0.0; 2], [0.0; 2])
        } else {
            (lo, hi)
        };
        Self {
            map,
            regions,
            bounds,
            built_for,
        }
    }

    /// The region with notes under a point of the map, if any (`None` over the ocean).
    pub fn region_at(&self, at: Vec2) -> Option<u8> {
        self.map
            .owner_at(at)
            .filter(|&id| self.regions.get(id as usize).is_some_and(|r| r.notes > 0))
    }

    /// Region ids with notes, the heaviest first (ties by id).
    pub fn by_weight(&self) -> Vec<u8> {
        let mut ids: Vec<u8> = (0..self.regions.len())
            .filter(|&id| self.regions[id].notes > 0)
            .map(|id| id as u8)
            .collect();
        ids.sort_by(|&a, &b| {
            self.regions[b as usize]
                .weight
                .total_cmp(&self.regions[a as usize].weight)
                .then(a.cmp(&b))
        });
        ids
    }
}

/// Where the map sits in the graph's world: a uniform scale and an offset.
///
/// Until the physics places notes inside their regions (T48), the nodes' world and the map's
/// differ in size, so the map is fitted onto the box of the nodes. Then the two levels show
/// the same part of the vault at the same place on screen. Once the physics works in map units
/// this becomes [`MapFrame::IDENTITY`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MapFrame {
    pub scale: f32,
    pub offset: Vec2,
}

impl MapFrame {
    pub const IDENTITY: Self = Self {
        scale: 1.0,
        offset: [0.0, 0.0],
    };

    /// Fits the `map` box inside the `graph` box, centred, keeping the map's proportions.
    /// A degenerate box gives the identity.
    pub fn fit(map: (Vec2, Vec2), graph: (Vec2, Vec2)) -> Self {
        let span = |b: (Vec2, Vec2)| [b.1[0] - b.0[0], b.1[1] - b.0[1]];
        let (m, g) = (span(map), span(graph));
        if !(m[0] > 1.0 && m[1] > 1.0 && g[0] > 1.0 && g[1] > 1.0) {
            return Self::IDENTITY;
        }
        let scale = (g[0] / m[0]).min(g[1] / m[1]);
        let mid = |b: (Vec2, Vec2)| [(b.0[0] + b.1[0]) * 0.5, (b.0[1] + b.1[1]) * 0.5];
        let (mm, gm) = (mid(map), mid(graph));
        Self {
            scale,
            offset: [gm[0] - mm[0] * scale, gm[1] - mm[1] * scale],
        }
    }

    pub fn to_graph(self, p: Vec2) -> Vec2 {
        [
            p[0] * self.scale + self.offset[0],
            p[1] * self.scale + self.offset[1],
        ]
    }

    pub fn to_map(self, p: Vec2) -> Vec2 {
        [
            (p[0] - self.offset[0]) / self.scale,
            (p[1] - self.offset[1]) / self.scale,
        ]
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::state::graph_map::build;

    pub(crate) const FOLDERS: [&str; 6] = [
        "decisions",
        "knowledge",
        "files",
        "modules",
        "agents",
        "concepts",
    ];

    /// `n` notes spread over `folders`, ranked in index order.
    pub(crate) fn notes(n: usize, folders: &[&'static str]) -> Vec<MapNote<'static>> {
        (0..n)
            .map(|i| MapNote {
                folder: folders[i % folders.len()],
                salt: (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15),
                rank: i as u32,
                score: 1.0 + (i % 7) as f32 * 0.3,
                faded: false,
            })
            .collect()
    }

    pub(crate) fn level(notes: &[MapNote]) -> MapLevel {
        let map = Rc::new(build(&map_input(7, notes)));
        MapLevel::build(map, notes, (1, 7))
    }

    #[test]
    fn every_region_with_notes_keeps_its_best_dots_inside_its_land() {
        let notes = notes(3_000, &FOLDERS);
        let level = level(&notes);
        assert_eq!(level.map.regions.len(), FOLDERS.len());
        for (id, region) in level.regions.iter().enumerate() {
            assert_eq!(region.notes, 500);
            assert_eq!(region.dots.len(), MAX_DOTS_PER_REGION);
            assert!(region.dots.windows(2).all(|w| w[0].rank < w[1].rank));
            // The best of the region, not any 400.
            let best = notes
                .iter()
                .enumerate()
                .filter(|(_, n)| level.map.region(n.folder) == Some(id as u8))
                .map(|(_, n)| n.rank)
                .min()
                .unwrap();
            assert_eq!(region.dots[0].rank, best);
            for dot in &region.dots {
                assert!(level.map.inside(id as u8, dot.at), "dot off its land");
            }
        }
    }

    #[test]
    fn region_at_finds_each_land_and_nothing_over_the_ocean() {
        let level = level(&notes(600, &FOLDERS));
        for (id, region) in level.map.regions.iter().enumerate() {
            assert_eq!(level.region_at(region.core), Some(id as u8));
        }
        let (lo, _) = level.bounds;
        assert_eq!(level.region_at([lo[0] - 50.0, lo[1] - 50.0]), None);
        assert_eq!(level.by_weight().len(), FOLDERS.len());
    }

    #[test]
    fn map_frame_round_trips_and_fits_inside() {
        let frame = MapFrame::fit(
            ([-100.0, -50.0], [300.0, 150.0]),
            ([0.0, 0.0], [100.0, 100.0]),
        );
        assert!((frame.scale - 0.25).abs() < 1e-6);
        let p = [37.0, -12.0];
        let q = frame.to_map(frame.to_graph(p));
        assert!((q[0] - p[0]).abs() < 1e-3 && (q[1] - p[1]).abs() < 1e-3);
        let (a, b) = (
            frame.to_graph([-100.0, -50.0]),
            frame.to_graph([300.0, 150.0]),
        );
        assert!(a[0] >= -1e-3 && b[0] <= 100.0 + 1e-3 && a[1] >= 0.0 && b[1] <= 100.0);
        assert_eq!(
            MapFrame::fit(([0.0; 2], [0.0; 2]), ([0.0; 2], [9.0; 2])),
            MapFrame::IDENTITY
        );
    }
}

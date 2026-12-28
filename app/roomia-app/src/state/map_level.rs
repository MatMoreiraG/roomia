//! The graph's Map level (zoomed out): the biome map, one land per folder with notes, and a few
//! dots per region. Pure state, no GPUI.
//!
//! Everything a Map frame needs is worked out once per layout ([`MapLevel::build`]): which notes
//! sit in which region, their importance, and the best [`MAX_DOTS_PER_REGION`] of each region
//! already placed. A frame then walks regions and those dots only, so its cost does not grow
//! with the number of notes.

use std::{collections::BTreeMap, sync::Arc};

use super::{
    graph_map::{BiomeMap, CatInput, MapInput, OCEAN},
    graph_sim::Vec2,
};

/// Below this camera zoom the graph shows the Map level, from it on the Region level (today's
/// note by note pipeline). It is the zoom where the first note names start to fade in
/// (`graph_scene`'s `LABEL_ZOOM - 0.1 - LABEL_FADE`), so the Region level always has names to
/// show and the Map level covers the zooms where notes were nameless dust.
pub const MAP_ZOOM: f32 = 0.85;

/// The most dots a region keeps: the largest `Budget::map_dots_per_region` (density Max).
pub const MAX_DOTS_PER_REGION: usize = 4_000;

/// How far past its coast an open region's ghosts sit, in map cells.
pub const GHOST_OFFSET: f32 = 1.5;

/// Which picture the graph draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// Zoomed out: lands, region names and a few dots per region; no note hit-test. A click on
    /// a land opens that region.
    Map,
    /// Note by note, with links and names: an open region (its notes and its ghosts), or the
    /// whole graph zoomed in past [`MAP_ZOOM`].
    Region,
}

/// The nodes of region `open`'s graph: its own notes in node order, then the notes of other
/// regions linked to one of them (one hop), each once, in node order: the ghosts. Entry pages
/// are left out, as they sit at the map's centre and not in a region. Returns the nodes and how
/// many of them are the region's own.
pub fn region_members(
    regions: &[u8],
    neighbours: &[Vec<usize>],
    entry: &[bool],
    open: u8,
) -> (Vec<usize>, usize) {
    if open == OCEAN {
        return (Vec::new(), 0);
    }
    let is_entry = |node: usize| entry.get(node).copied().unwrap_or(false);
    let mut nodes: Vec<usize> = (0..regions.len())
        .filter(|&node| regions[node] == open && !is_entry(node))
        .collect();
    let own = nodes.len();
    let mut ghost = vec![false; regions.len()];
    for &node in &nodes {
        for &other in neighbours.get(node).map(Vec::as_slice).unwrap_or(&[]) {
            if other < regions.len() && regions[other] != open && !is_entry(other) {
                ghost[other] = true;
            }
        }
    }
    nodes.extend((0..regions.len()).filter(|&node| ghost[node]));
    (nodes, own)
}

/// Where a ghost of region `open` is held: just off its coast, on the line from the region's
/// core toward `toward` (where the ghost's note sits in the whole graph), so each ghost faces
/// its own region and the links to it point that way.
pub fn ghost_spot(map: &BiomeMap, open: u8, toward: Vec2) -> Vec2 {
    let Some(region) = map.regions.get(open as usize) else {
        return toward;
    };
    let core = region.core;
    let d = [toward[0] - core[0], toward[1] - core[1]];
    let length = (d[0] * d[0] + d[1] * d[1]).sqrt();
    let dir = if length > 1e-3 && length.is_finite() {
        [d[0] / length, d[1] / length]
    } else {
        [1.0, 0.0]
    };
    let (lo, hi) = region.bbox;
    let reach = ((hi[0] - lo[0]).powi(2) + (hi[1] - lo[1]).powi(2)).sqrt() + map.cell;
    let along = |t: f32| [core[0] + dir[0] * t, core[1] + dir[1] * t];
    let step = map.cell * 0.5;
    let mut last_inside = 0.0_f32;
    let mut t = 0.0_f32;
    while t < reach {
        if map.inside(open, along(t)) {
            last_inside = t;
        }
        t += step;
    }
    along(last_inside + GHOST_OFFSET * map.cell)
}

/// What the Map level needs to know about one note.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MapNote<'a> {
    /// The key of the note's land (see `lands`): its region's name.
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
    /// Where the map spawns the note. The scene draws the dot where the note's node is, when
    /// the physics has placed it (map and graph share their units).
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
    pub map: Arc<BiomeMap>,
    /// Per region id of `map`.
    pub regions: Vec<RegionNotes>,
    /// The box around every land, in map units.
    pub bounds: (Vec2, Vec2),
    /// What it was built for (the graph's build and the vault seed), so it is built once.
    pub built_for: (u64, u64),
    /// The graph filter revision this map level was built for.
    pub filter_rev: u64,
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

/// The map's input for these notes: one category per land (`MapNote::folder`), weighted by importance. The
/// sidebar card groups notes the same way, so both get the same map (and share its cache).
pub fn map_input(seed: u64, notes: &[MapNote]) -> MapInput {
    map_input_with_links(seed, notes, &[])
}

/// Like [`map_input`], also summarizing inter-folder link counts so each continent gets a subtle
/// growth tendency toward the continents it references most.
pub fn map_input_with_links(seed: u64, notes: &[MapNote], edges: &[(usize, usize)]) -> MapInput {
    let mut cats: BTreeMap<&str, CatInput> = BTreeMap::new();
    for note in notes {
        let cat = cats.entry(note.folder).or_insert_with(|| CatInput {
            name: note.folder.to_owned(),
            label: None,
            weight: 0.0,
            notes: 0,
        });
        cat.weight += note.score.max(0.0);
        cat.notes += 1;
    }
    let mut pair_counts: BTreeMap<(&str, &str), u32> = BTreeMap::new();
    for &(from, to) in edges {
        let (Some(a), Some(b)) = (notes.get(from), notes.get(to)) else {
            continue;
        };
        if a.folder != b.folder {
            *pair_counts.entry((a.folder, b.folder)).or_insert(0) += 1;
        }
    }
    let links = pair_counts
        .into_iter()
        .map(|((a, b), count)| (a.to_owned(), b.to_owned(), count))
        .collect();
    MapInput {
        seed,
        cats: cats.into_values().collect(),
        links,
    }
}

/// Each note's region in `map` ([`OCEAN`] when its folder has no land) and its place among the
/// region's notes, 0 for the best to 1 for the last, by `(rank, index)`: the `rank_frac` the
/// physics spawns it with (`GraphInput::spawn_rank`), the same order as the Map level's dots and
/// the sidebar card.
pub fn region_slots(map: &BiomeMap, folders: &[&str], ranks: &[u32]) -> (Vec<u8>, Vec<f32>) {
    let mut regions = Vec::with_capacity(folders.len());
    let mut members: Vec<Vec<(u32, usize)>> = vec![Vec::new(); map.regions.len()];
    let mut last: Option<(&str, Option<u8>)> = None;
    for (node, &folder) in folders.iter().enumerate() {
        let region = match last {
            Some((seen, region)) if seen == folder => region,
            _ => {
                let region = map.region(folder);
                last = Some((folder, region));
                region
            }
        };
        regions.push(region.unwrap_or(OCEAN));
        if let Some(region) = region {
            let rank = ranks.get(node).copied().unwrap_or(u32::MAX);
            members[region as usize].push((rank, node));
        }
    }
    let mut places = vec![0.5; folders.len()];
    for list in &mut members {
        list.sort_unstable();
        let last = list.len().saturating_sub(1).max(1) as f32;
        for (place, &(_, node)) in list.iter().enumerate() {
            places[node] = place as f32 / last;
        }
    }
    (regions, places)
}

/// Per-node place (`0.0` for the most important to `1.0` for the last) within its already-assigned
/// region id (ignoring [`OCEAN`] or out-of-range ids, which receive `0.5`).
pub fn assigned_slots(regions: &[u8], region_count: usize, ranks: &[u32]) -> Vec<f32> {
    let mut members: Vec<Vec<(u32, usize)>> = vec![Vec::new(); region_count];
    for (node, &region) in regions.iter().enumerate() {
        if (region as usize) < region_count {
            let rank = ranks.get(node).copied().unwrap_or(u32::MAX);
            members[region as usize].push((rank, node));
        }
    }
    let mut places = vec![0.5; regions.len()];
    for list in &mut members {
        list.sort_unstable();
        let last = list.len().saturating_sub(1).max(1) as f32;
        for (place, &(_, node)) in list.iter().enumerate() {
            places[node] = place as f32 / last;
        }
    }
    places
}

impl MapLevel {
    /// Sorts the notes into regions and places each region's best ones. Notes whose folder has
    /// no land are left out. Within a region the most important notes sit nearest the core,
    /// as on the sidebar card (`BiomeMap::spawn` with the place in the region's order).
    #[cfg(test)]
    pub fn build(map: Arc<BiomeMap>, notes: &[MapNote], built_for: (u64, u64)) -> Self {
        Self::build_visible(map, notes, &[], built_for, 0)
    }

    /// Like [`Self::build`], but includes only notes marked visible in `visible_mask` (an empty
    /// mask treats every note as visible). `MapDot::node` keeps its original index into `notes`.
    pub fn build_visible(
        map: Arc<BiomeMap>,
        notes: &[MapNote<'_>],
        visible_mask: &[bool],
        built_for: (u64, u64),
        filter_rev: u64,
    ) -> Self {
        let mut last: Option<(&str, Option<u8>)> = None;
        Self::build_with_lookup(
            map,
            notes,
            visible_mask,
            built_for,
            filter_rev,
            |map, _node, note| match last {
                Some((folder, region)) if folder == note.folder => region,
                _ => {
                    let region = map.region(note.folder);
                    last = Some((note.folder, region));
                    region
                }
            },
        )
    }

    /// Like [`Self::build_visible`], but uses an explicit region id per note (for nested
    /// sub-region maps where clusters are assigned by label propagation rather than folder).
    pub fn build_assigned(
        map: Arc<BiomeMap>,
        regions_of: &[u8],
        notes: &[MapNote<'_>],
        visible_mask: &[bool],
        built_for: (u64, u64),
        filter_rev: u64,
    ) -> Self {
        let count = map.regions.len();
        Self::build_with_lookup(
            map,
            notes,
            visible_mask,
            built_for,
            filter_rev,
            |_map, node, _note| {
                regions_of
                    .get(node)
                    .copied()
                    .filter(|&id| (id as usize) < count)
            },
        )
    }

    fn build_with_lookup<'a>(
        map: Arc<BiomeMap>,
        notes: &[MapNote<'a>],
        visible_mask: &[bool],
        built_for: (u64, u64),
        filter_rev: u64,
        mut region_of: impl FnMut(&BiomeMap, usize, MapNote<'a>) -> Option<u8>,
    ) -> Self {
        let count = map.regions.len();
        let mut members: Vec<Vec<(u32, usize)>> = vec![Vec::new(); count];
        let mut regions = vec![RegionNotes::default(); count];
        for (node, &note) in notes.iter().enumerate() {
            if !visible_mask.get(node).copied().unwrap_or(true) {
                continue;
            }
            let Some(region) = region_of(&map, node, note) else {
                continue;
            };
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
            filter_rev,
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
        let map = Arc::new(build(&map_input(7, notes)));
        MapLevel::build(map, notes, (1, 7))
    }

    #[test]
    fn every_region_with_notes_keeps_its_best_dots_inside_its_land() {
        let per_folder = MAX_DOTS_PER_REGION + 100;
        let notes = notes(FOLDERS.len() * per_folder, &FOLDERS);
        let level = level(&notes);
        assert_eq!(level.map.regions.len(), FOLDERS.len());
        for (id, region) in level.regions.iter().enumerate() {
            assert_eq!(region.notes, per_folder as u32);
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
    fn region_slots_follow_the_dots_order() {
        let notes = notes(900, &FOLDERS);
        let level = level(&notes);
        let folders: Vec<&str> = notes.iter().map(|note| note.folder).collect();
        let ranks: Vec<u32> = notes.iter().map(|note| note.rank).collect();
        let (regions, places) = region_slots(&level.map, &folders, &ranks);
        for (id, region) in level.regions.iter().enumerate() {
            for dot in &region.dots {
                assert_eq!(regions[dot.node], id as u8);
                // The physics spawns each note where its dot is.
                let at = level
                    .map
                    .spawn(id as u8, notes[dot.node].salt, places[dot.node]);
                assert_eq!(at, dot.at);
            }
        }
        assert!(places.iter().all(|p| (0.0..=1.0).contains(p)));
        let (regions, _) = region_slots(&level.map, &["nowhere"], &[0]);
        assert_eq!(regions, [OCEAN]);
    }

    #[test]
    fn a_region_holds_its_own_notes_then_its_one_hop_ghosts_once_each() {
        // Regions: 0 0 1 1 2 0, plus an entry page (6) in region 1.
        let regions = [0, 0, 1, 1, 2, 0, 1];
        let links = [(0, 2), (1, 2), (2, 3), (3, 4), (5, 4), (0, 6), (1, 5)];
        let mut neighbours = vec![Vec::new(); regions.len()];
        for (a, b) in links {
            neighbours[a].push(b);
            neighbours[b].push(a);
        }
        let entry = [false, false, false, false, false, false, true];
        // 2 is linked twice and counted once; 3 is two hops away; 6 is an entry page.
        assert_eq!(
            region_members(&regions, &neighbours, &entry, 0),
            (vec![0, 1, 5, 2, 4], 3)
        );
        assert_eq!(
            region_members(&regions, &neighbours, &entry, 2),
            (vec![4, 3, 5], 1)
        );
        assert_eq!(
            region_members(&regions, &neighbours, &entry, 9),
            (vec![], 0)
        );
        assert_eq!(
            region_members(&regions, &neighbours, &entry, OCEAN),
            (vec![], 0)
        );
    }

    #[test]
    fn a_ghost_sits_just_off_the_coast_facing_its_note() {
        let level = level(&notes(600, &FOLDERS));
        let map = &level.map;
        for (id, region) in map.regions.iter().enumerate() {
            let id = id as u8;
            for other in &map.regions {
                if other.core == region.core {
                    continue;
                }
                let spot = ghost_spot(map, id, other.core);
                assert!(
                    !map.inside(id, spot),
                    "ghost of {} on its land",
                    region.name
                );
                // Toward the other region: closer to it than the core is.
                let d = |a: Vec2, b: Vec2| ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt();
                assert!(d(spot, other.core) < d(region.core, other.core));
                // Near the coast: a couple of cells back toward the core is land again.
                let back = {
                    let (x, y) = (region.core[0] - spot[0], region.core[1] - spot[1]);
                    let l = (x * x + y * y).sqrt();
                    [x / l, y / l]
                };
                let near = (1..=4).any(|half_cells| {
                    let t = map.cell * (GHOST_OFFSET + half_cells as f32 * 0.5);
                    map.inside(id, [spot[0] + back[0] * t, spot[1] + back[1] * t])
                });
                assert!(near, "ghost of {} far from the coast", region.name);
            }
        }
        // The same input gives the same spot; a point at the core still gives one off the land.
        let core = map.regions[0].core;
        assert_eq!(
            ghost_spot(map, 0, [9.0, 9.0]),
            ghost_spot(map, 0, [9.0, 9.0])
        );
        assert!(!map.inside(0, ghost_spot(map, 0, core)));
    }
}

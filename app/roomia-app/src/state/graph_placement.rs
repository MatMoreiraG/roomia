//! Stable mapping from vault folders and note identities to fixed 3D shape positions.
//!
//! Pure state with no GPUI types, built on top of [`super::graph_shape`].
//!
//! A [`RegionMap`] assigns stable folder/land keys to deterministic region indices independent of
//! input order and independent of the active [`GraphShape`], handling zero through [`MAX_REGIONS`]
//! (14) regions — and overflowing gracefully when a vault has more than 14 folders.
//!
//! [`ShapePlacement`] pairs a [`RegionMap`] with a complete [`ShapeCloud`] so that:
//! - an empty vault (zero folders, zero notes) still renders the complete [`BASE_REGIONS`]-section
//!   shape (8 Brain lobes, 8 World continents + sea, or 8 Galaxy arms);
//! - adding, removing, filtering or reordering notes within existing folders never moves any
//!   remaining note's 3D position, except that a Brain sized by population
//!   ([`RegionMap::spread_over`]) is redrawn when a region's share of the notes crosses a step;
//! - switching between Brain, World and Galaxy preserves every folder's and note's region index.

use std::collections::{BTreeMap, HashMap};

use super::graph_shape::{
    ANATOMY_NAMES, BASE_REGIONS, CONTINENT_NAMES, GraphShape, MAX_REGIONS, ShapeCloud, Vec3,
    identity_hash, surface_shares,
};

/// Known vault folders in canonical display order, matching `state::memory::FOLDERS`.
const KNOWN_FOLDERS: [&str; 16] = [
    "modules",
    "files",
    "commands",
    "settings",
    "screens",
    "programs",
    "agents",
    "concepts",
    "decisions",
    "problems",
    "sessions",
    "bulletin",
    "knowledge",
    "open",
    "log",
    "user",
];

/// Input describing one stable vault folder or wiki land.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FolderSpec {
    /// Stable folder or land key (e.g. `"decisions"`, `"wiki/crates/core/src"`).
    pub key: String,
    /// Human-readable label shown in legends and headers.
    pub label: String,
}

impl FolderSpec {
    pub fn new(key: impl Into<String>, label: impl Into<String>) -> Self {
        let key = key.into();
        let label = label.into();
        let label = if label.is_empty() {
            default_label(&key)
        } else {
            label
        };
        Self { key, label }
    }

    #[allow(dead_code)]
    pub fn from_key(key: impl Into<String>) -> Self {
        let key = key.into();
        let label = default_label(&key);
        Self { key, label }
    }
}

/// Input describing one note to place in 3D shape space.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NoteSpec {
    /// Stable note identity (vault-relative path, e.g. `"decisions/graph-shape.md"`).
    pub identity: String,
    /// Stable folder or land key this note belongs to.
    pub folder: String,
}

impl NoteSpec {
    pub fn new(identity: impl Into<String>, folder: impl Into<String>) -> Self {
        Self {
            identity: identity.into(),
            folder: folder.into(),
        }
    }
}

/// Shape-independent, deterministic assignment of folder keys to region indices.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegionMap {
    /// Primary folders assigned 1-to-1 to regions `0..slots.len()` (at most [`MAX_REGIONS`]).
    slots: Vec<FolderSpec>,
    /// Lookup from every known folder key (including overflow beyond [`MAX_REGIONS`]) to its
    /// region index in `0..cloud_region_count()`.
    by_key: HashMap<String, usize>,
    /// Each region's part of the Brain's surface ([`surface_shares`]), or empty for the lobes.
    shares: Vec<u16>,
}

impl RegionMap {
    /// An empty region map (zero folders). Produces a complete [`BASE_REGIONS`]-section cloud.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Builds a deterministic, order-independent region map from `folders`.
    ///
    /// Duplicate keys are merged (preferring the first custom non-empty label over a default key
    /// label). Up to [`MAX_REGIONS`] folders receive dedicated 1-to-1 regions in canonical order;
    /// any overflow folders map deterministically into `0..MAX_REGIONS` by hashing their key.
    pub fn build(folders: impl IntoIterator<Item = FolderSpec>) -> Self {
        let mut unique: BTreeMap<String, String> = BTreeMap::new();
        for folder in folders {
            let default = default_label(&folder.key);
            let entry = unique.entry(folder.key).or_default();
            if !folder.label.is_empty()
                && (entry.is_empty() || (*entry == default && folder.label != default))
            {
                *entry = folder.label;
            }
        }
        if unique.is_empty() {
            return Self::empty();
        }

        let mut ordered: Vec<FolderSpec> = unique
            .into_iter()
            .map(|(key, label)| FolderSpec::new(key, label))
            .collect();
        ordered.sort_by(|a, b| folder_sort_key(&a.key).cmp(&folder_sort_key(&b.key)));

        let mut slots = Vec::with_capacity(ordered.len().min(MAX_REGIONS));
        let mut by_key = HashMap::with_capacity(ordered.len());
        for folder in ordered {
            if slots.len() < MAX_REGIONS {
                let idx = slots.len();
                by_key.insert(folder.key.clone(), idx);
                slots.push(folder);
            } else {
                let idx = (identity_hash(&folder.key) as usize) % MAX_REGIONS;
                by_key.insert(folder.key, idx);
            }
        }

        Self {
            slots,
            by_key,
            shares: Vec::new(),
        }
    }

    /// This map with the Brain's surface divided by how many of `notes` each region holds, so a
    /// dense folder spreads over more of it. Pass the whole vault: the sizes stay with the map,
    /// so showing part of it moves nothing.
    pub fn spread_over(mut self, notes: &[NoteSpec]) -> Self {
        let mut populations = vec![0; self.cloud_region_count()];
        for note in notes {
            populations[self.resolve_folder(&note.folder)] += 1;
        }
        self.shares = surface_shares(&populations);
        self
    }

    fn cloud(&self, shape: GraphShape) -> ShapeCloud {
        ShapeCloud::build_shared(shape, self.cloud_region_count(), &self.shares)
    }

    /// True when the vault has no folders (empty vault).
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Total number of distinct folder keys registered (including any overflow beyond 14).
    #[allow(dead_code)]
    pub fn folder_count(&self) -> usize {
        self.by_key.len()
    }

    /// Number of dedicated folder region slots (`0..=MAX_REGIONS`).
    #[allow(dead_code)]
    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// Number of regions in the underlying [`ShapeCloud`]: [`BASE_REGIONS`] (8) for an empty
    /// vault, or `1..=MAX_REGIONS` otherwise.
    pub fn cloud_region_count(&self) -> usize {
        if self.slots.is_empty() {
            BASE_REGIONS
        } else {
            self.slots.len()
        }
    }

    /// Primary folder specs in region-index order (`0..slot_count()`).
    pub fn slots(&self) -> &[FolderSpec] {
        &self.slots
    }

    /// Returns the assigned region index for `folder_key`, if registered in this map.
    #[allow(dead_code)]
    pub fn region_of_folder(&self, folder_key: &str) -> Option<usize> {
        self.by_key.get(folder_key).copied()
    }

    /// Resolves `folder_key` to a valid region index in `0..cloud_region_count()`.
    ///
    /// Registered folders return their assigned index; unregistered keys fall back to a
    /// deterministic hash into `0..cloud_region_count()`.
    pub fn resolve_folder(&self, folder_key: &str) -> usize {
        if let Some(&idx) = self.by_key.get(folder_key) {
            return idx;
        }
        let count = self.cloud_region_count();
        (identity_hash(folder_key) as usize) % count
    }

    /// Places `notes` onto `shape` using this fixed region map without altering region slots.
    pub fn place(&self, shape: GraphShape, notes: &[NoteSpec]) -> ShapePlacement {
        let region_count = self.cloud_region_count();
        let cloud = self.cloud(shape);
        // Registered folders are members even when `notes` holds none of theirs.
        let mut tallies = vec![BTreeMap::<&str, usize>::new(); region_count];
        for (key, &region) in &self.by_key {
            tallies[region].insert(key, 0);
        }
        let placed_notes: Vec<PlacedNote> = notes
            .iter()
            .map(|note| {
                let region = self.resolve_folder(&note.folder);
                *tallies[region].entry(&note.folder).or_default() += 1;
                let hash = identity_hash(&note.identity);
                let position = cloud.note_position_id(region, hash);
                PlacedNote {
                    identity: note.identity.clone(),
                    identity_hash: hash,
                    region,
                    position,
                }
            })
            .collect();
        let members = tallies.into_iter().map(region_members).collect();
        let regions = build_placed_regions(shape, self, &cloud, members);
        ShapePlacement {
            shape,
            region_map: self.clone(),
            cloud,
            regions,
            notes: placed_notes,
        }
    }
}

/// One region in a [`ShapePlacement`], pairing its folder metadata with shape geometry.
#[derive(Clone, Debug, PartialEq)]
pub struct PlacedRegion {
    /// Region index in `0..cloud.region_count()`.
    pub index: usize,
    /// Primary folder key assigned to this region, or `None` for empty-vault decorative regions.
    pub folder_key: Option<String>,
    /// Display label (folder label when assigned, otherwise the shape place name).
    pub label: String,
    /// Shape-specific place name (e.g. `"Frontal pole"`, `"North America"`, `"Arm 1"`).
    pub place: String,
    /// Representative 3D centroid from [`ShapeCloud::centroids`].
    pub centroid: Vec3,
    /// Number of placed notes in this region: the sum over [`Self::members`].
    pub note_count: usize,
    /// Every folder sharing this region, in canonical order, with its own population.
    pub members: Vec<RegionMember>,
}

impl PlacedRegion {
    /// Folders in this region besides the one it is named after (more than [`MAX_REGIONS`]
    /// folders), so [`Self::label`] does not speak for their notes.
    #[allow(dead_code)]
    pub fn overflow(&self) -> impl Iterator<Item = &RegionMember> {
        self.members
            .iter()
            .filter(|member| self.folder_key.as_ref() != Some(&member.folder_key))
    }
}

/// One folder's share of a region's population.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegionMember {
    /// Stable folder or land key.
    pub folder_key: String,
    /// Number of placed notes of this folder.
    pub note_count: usize,
}

/// One note placed at a fixed 3D coordinate in shape space.
#[derive(Clone, Debug, PartialEq)]
pub struct PlacedNote {
    /// Stable note identity (vault-relative path).
    pub identity: String,
    /// Deterministic 64-bit FNV-1a hash of `identity`.
    pub identity_hash: u64,
    /// Region index in `0..cloud.region_count()`.
    pub region: usize,
    /// Fixed 3D coordinate in shape space.
    pub position: Vec3,
}

/// Complete, immutable 3D placement of a vault's regions and notes onto one [`GraphShape`].
#[derive(Clone, Debug, PartialEq)]
pub struct ShapePlacement {
    pub shape: GraphShape,
    pub region_map: RegionMap,
    pub cloud: ShapeCloud,
    pub regions: Vec<PlacedRegion>,
    pub notes: Vec<PlacedNote>,
}

impl ShapePlacement {
    /// Builds a complete empty-vault placement (zero notes, [`BASE_REGIONS`] decorative sections).
    pub fn empty(shape: GraphShape) -> Self {
        RegionMap::empty().place(shape, &[])
    }

    /// Builds a placement for `shape` from `folders` and `notes`.
    ///
    /// Any folder key referenced by `notes` that is absent from `folders` is automatically
    /// included in the [`RegionMap`] so no note is orphaned.
    #[allow(dead_code)]
    pub fn build(shape: GraphShape, folders: &[FolderSpec], notes: &[NoteSpec]) -> Self {
        let mut all_folders = Vec::with_capacity(folders.len());
        all_folders.extend(folders.iter().cloned());
        for note in notes {
            all_folders.push(FolderSpec::from_key(note.folder.clone()));
        }
        let region_map = RegionMap::build(all_folders);
        region_map.place(shape, notes)
    }

    /// Re-projects the same regions and notes onto `shape`, preserving every folder's and note's
    /// region index.
    pub fn with_shape(&self, shape: GraphShape) -> Self {
        if shape == self.shape {
            return self.clone();
        }
        let cloud = self.region_map.cloud(shape);
        let members = self.regions.iter().map(|r| r.members.clone()).collect();
        let notes: Vec<PlacedNote> = self
            .notes
            .iter()
            .map(|note| PlacedNote {
                identity: note.identity.clone(),
                identity_hash: note.identity_hash,
                region: note.region,
                position: cloud.note_position_id(note.region, note.identity_hash),
            })
            .collect();
        let regions = build_placed_regions(shape, &self.region_map, &cloud, members);
        ShapePlacement {
            shape,
            region_map: self.region_map.clone(),
            cloud,
            regions,
            notes,
        }
    }

    /// Returns the assigned region index for `folder_key`, if present.
    #[allow(dead_code)]
    pub fn region_of_folder(&self, folder_key: &str) -> Option<usize> {
        self.region_map.region_of_folder(folder_key)
    }

    /// Returns metadata for region `index`, if in range.
    #[allow(dead_code)]
    pub fn region(&self, index: usize) -> Option<&PlacedRegion> {
        self.regions.get(index)
    }

    /// Finds the first placed note matching `identity`.
    #[allow(dead_code)]
    pub fn note_by_identity(&self, identity: &str) -> Option<&PlacedNote> {
        self.notes.iter().find(|note| note.identity == identity)
    }

    /// Stable 3D position for `(region, identity)` on this placement's [`ShapeCloud`].
    #[allow(dead_code)]
    pub fn note_position(&self, region: usize, identity: &str) -> Vec3 {
        self.cloud.note_position(region, identity)
    }
}

/// Human-readable shape place name for region `region` out of `region_count`.
///
/// Brain and World use their anatomical lobe / continent names when `region_count == BASE_REGIONS`
/// (8, including empty vaults) and honest numbered region names when merged or split. Galaxy arms
/// are always numbered `"Arm 1"` through `"Arm N"`.
pub fn place_name(shape: GraphShape, region: usize, region_count: usize) -> String {
    match shape {
        GraphShape::Galaxy => format!("Arm {}", region + 1),
        GraphShape::Brain => {
            if region_count == BASE_REGIONS && region < BASE_REGIONS {
                ANATOMY_NAMES[region].to_owned()
            } else {
                format!("Region {}", region + 1)
            }
        }
        GraphShape::World => {
            if region_count == BASE_REGIONS && region < BASE_REGIONS {
                CONTINENT_NAMES[region].to_owned()
            } else {
                format!("Region {}", region + 1)
            }
        }
    }
}

fn build_placed_regions(
    shape: GraphShape,
    region_map: &RegionMap,
    cloud: &ShapeCloud,
    members: Vec<Vec<RegionMember>>,
) -> Vec<PlacedRegion> {
    let region_count = cloud.region_count();
    members
        .into_iter()
        .enumerate()
        .map(|(index, members)| {
            // A region sized by its notes is not a lobe, so it has no anatomical name.
            let place = if shape == GraphShape::Brain && !region_map.shares.is_empty() {
                format!("Region {}", index + 1)
            } else {
                place_name(shape, index, region_count)
            };
            let slot = region_map.slots().get(index);
            let folder_key = slot.map(|s| s.key.clone());
            let label = slot.map_or_else(|| place.clone(), |s| s.label.clone());
            let centroid = cloud.centroids.get(index).copied().unwrap_or([0.0; 3]);
            let note_count = members.iter().map(|member| member.note_count).sum();
            PlacedRegion {
                index,
                folder_key,
                label,
                place,
                centroid,
                note_count,
                members,
            }
        })
        .collect()
}

fn region_members(tally: BTreeMap<&str, usize>) -> Vec<RegionMember> {
    let mut members: Vec<RegionMember> = tally
        .into_iter()
        .map(|(key, note_count)| RegionMember {
            folder_key: key.to_owned(),
            note_count,
        })
        .collect();
    members.sort_by(|a, b| folder_sort_key(&a.folder_key).cmp(&folder_sort_key(&b.folder_key)));
    members
}

fn default_label(key: &str) -> String {
    if key.is_empty() {
        "other".to_owned()
    } else {
        key.to_owned()
    }
}

/// Canonical sort key matching `Lands::decide`: known vault folders in display order, then other
/// non-wiki folders alphabetically, then `wiki/` lands alphabetically.
fn folder_sort_key(key: &str) -> (u8, usize, &str) {
    if let Some(pos) = KNOWN_FOLDERS.iter().position(|&known| known == key) {
        (0, pos, key)
    } else if key.starts_with("wiki/") {
        (2, 0, key)
    } else {
        (1, 0, key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_finite(p: Vec3) -> bool {
        p[0].is_finite() && p[1].is_finite() && p[2].is_finite()
    }

    fn sample_folders(count: usize) -> Vec<FolderSpec> {
        let pool = [
            "modules",
            "files",
            "commands",
            "settings",
            "screens",
            "programs",
            "agents",
            "concepts",
            "decisions",
            "problems",
            "sessions",
            "bulletin",
            "wiki/crates/core",
            "wiki/crates/cli",
            "wiki/crates/app",
            "custom-a",
            "custom-b",
            "custom-c",
        ];
        (0..count)
            .map(|i| {
                let key = pool
                    .get(i)
                    .map(|&s| s.to_owned())
                    .unwrap_or_else(|| format!("extra-{i:02}"));
                FolderSpec::from_key(key)
            })
            .collect()
    }

    #[test]
    fn handles_zero_through_fourteen_regions_across_all_shapes() {
        for shape in [GraphShape::Brain, GraphShape::World, GraphShape::Galaxy] {
            for region_count in 0..=MAX_REGIONS {
                let folders = sample_folders(region_count);
                let notes: Vec<NoteSpec> = folders
                    .iter()
                    .enumerate()
                    .flat_map(|(fi, folder)| {
                        (0..3).map(move |ni| {
                            NoteSpec::new(
                                format!("{}/note-{fi}-{ni}.md", folder.key),
                                folder.key.clone(),
                            )
                        })
                    })
                    .collect();

                let placement = ShapePlacement::build(shape, &folders, &notes);
                let expected_cloud_regions = if region_count == 0 {
                    BASE_REGIONS
                } else {
                    region_count
                };

                assert_eq!(placement.cloud.region_count(), expected_cloud_regions);
                assert_eq!(placement.regions.len(), expected_cloud_regions);
                assert_eq!(placement.region_map.slot_count(), region_count);
                assert_eq!(placement.notes.len(), notes.len());

                let total_dots: usize = placement.cloud.regions.iter().map(Vec::len).sum();
                assert!(
                    total_dots > 1000,
                    "{shape:?} with {region_count} regions should be a complete dot cloud"
                );
                if shape == GraphShape::World {
                    assert!(placement.cloud.background.len() > 5000);
                } else {
                    assert!(placement.cloud.background.is_empty());
                }

                for (i, region) in placement.regions.iter().enumerate() {
                    assert_eq!(region.index, i);
                    assert!(is_finite(region.centroid));
                    assert!(!region.label.is_empty());
                    assert!(!region.place.is_empty());
                    if region_count == 0 {
                        assert!(region.folder_key.is_none());
                        assert_eq!(region.note_count, 0);
                    } else {
                        assert!(region.folder_key.is_some());
                        assert_eq!(region.note_count, 3);
                    }
                }

                // Every folder gets a unique region index for 1..=14.
                let mut seen_regions = std::collections::HashSet::new();
                for folder in &folders {
                    let idx = placement
                        .region_of_folder(&folder.key)
                        .expect("folder should be mapped");
                    assert!(idx < expected_cloud_regions);
                    assert!(seen_regions.insert(idx));
                }

                for placed in &placement.notes {
                    assert!(placed.region < expected_cloud_regions);
                    assert!(is_finite(placed.position));
                }
            }
        }
    }

    #[test]
    fn empty_vault_displays_complete_base_regions_with_place_names() {
        for shape in [GraphShape::Brain, GraphShape::World, GraphShape::Galaxy] {
            let placement = ShapePlacement::empty(shape);
            assert!(placement.region_map.is_empty());
            assert!(placement.notes.is_empty());
            assert_eq!(placement.regions.len(), BASE_REGIONS);
            for (i, region) in placement.regions.iter().enumerate() {
                let expected = match shape {
                    GraphShape::Brain => ANATOMY_NAMES[i].to_owned(),
                    GraphShape::World => CONTINENT_NAMES[i].to_owned(),
                    GraphShape::Galaxy => format!("Arm {}", i + 1),
                };
                assert_eq!(region.place, expected);
                assert_eq!(region.label, expected);
                assert!(region.folder_key.is_none());
                assert_eq!(region.note_count, 0);
            }
        }
    }

    #[test]
    fn overflow_beyond_fourteen_folders_maps_deterministically_into_fourteen_regions() {
        let folders = sample_folders(22);
        let notes: Vec<NoteSpec> = folders
            .iter()
            .map(|f| NoteSpec::new(format!("{}/item.md", f.key), f.key.clone()))
            .collect();

        let a = ShapePlacement::build(GraphShape::Brain, &folders, &notes);
        let mut reversed_folders = folders.clone();
        reversed_folders.reverse();
        let b = ShapePlacement::build(GraphShape::Brain, &reversed_folders, &notes);

        assert_eq!(a.cloud.region_count(), MAX_REGIONS);
        assert_eq!(a.region_map.slot_count(), MAX_REGIONS);
        assert_eq!(a.region_map.folder_count(), 22);
        assert_eq!(a, b);

        let counted: usize = a.regions.iter().map(|r| r.note_count).sum();
        assert_eq!(counted, 22);
        for folder in &folders {
            let idx = a
                .region_of_folder(&folder.key)
                .expect("overflow folder mapped");
            assert!(idx < MAX_REGIONS);
        }
        for placed in &a.notes {
            assert!(placed.region < MAX_REGIONS);
            assert!(is_finite(placed.position));
        }
    }

    #[test]
    fn region_members_account_for_every_note_including_overflow() {
        let folders = sample_folders(22);
        let notes: Vec<NoteSpec> = folders
            .iter()
            .enumerate()
            .flat_map(|(fi, folder)| {
                (0..=fi % 3).map(move |ni| {
                    NoteSpec::new(format!("{}/{ni}.md", folder.key), folder.key.clone())
                })
            })
            .collect();
        let placement = ShapePlacement::build(GraphShape::Brain, &folders, &notes);

        for region in &placement.regions {
            let placed = placement
                .notes
                .iter()
                .filter(|note| note.region == region.index)
                .count();
            assert_eq!(region.note_count, placed);
            let members: usize = region.members.iter().map(|m| m.note_count).sum();
            assert_eq!(members, placed);
        }
        let overflow: Vec<&RegionMember> = placement
            .regions
            .iter()
            .flat_map(|r| r.overflow())
            .collect();
        assert_eq!(overflow.len(), 22 - MAX_REGIONS);
        for member in overflow {
            assert!(
                !placement
                    .region_map
                    .slots()
                    .iter()
                    .any(|slot| slot.key == member.folder_key)
            );
        }
        let world = placement.with_shape(GraphShape::World);
        for (a, b) in placement.regions.iter().zip(&world.regions) {
            assert_eq!(a.members, b.members);
        }

        // A folder the fixed map never saw is still a member of the region its notes land in.
        let stray = [NoteSpec::new("stray/a.md", "stray")];
        let filtered = placement.region_map.place(GraphShape::Brain, &stray);
        let region = &filtered.regions[filtered.notes[0].region];
        assert_eq!(region.note_count, 1);
        assert!(
            region
                .overflow()
                .any(|m| m.folder_key == "stray" && m.note_count == 1)
        );
    }

    #[test]
    fn note_positions_are_stable_across_additions_removals_and_reordering() {
        let folders = sample_folders(8);
        let base_notes = vec![
            NoteSpec::new("decisions/one.md", "decisions"),
            NoteSpec::new("decisions/two.md", "decisions"),
            NoteSpec::new("modules/state.md", "modules"),
            NoteSpec::new("concepts/vault.md", "concepts"),
            NoteSpec::new("problems/bug.md", "problems"),
        ];

        for shape in [GraphShape::Brain, GraphShape::World, GraphShape::Galaxy] {
            let initial = ShapePlacement::build(shape, &folders, &base_notes);

            // Add 200 extra notes across existing folders and reverse the input order.
            let mut grown = base_notes.clone();
            for i in 0..200 {
                let folder = &folders[i % folders.len()].key;
                grown.push(NoteSpec::new(format!("{folder}/extra-{i}.md"), folder));
            }
            grown.reverse();
            let mut shuffled_folders = folders.clone();
            shuffled_folders.reverse();

            let after_growth = ShapePlacement::build(shape, &shuffled_folders, &grown);
            assert_eq!(initial.region_map, after_growth.region_map);
            for orig in &initial.notes {
                let found = after_growth
                    .note_by_identity(&orig.identity)
                    .expect("original note still present");
                assert_eq!(found.region, orig.region);
                assert_eq!(found.position, orig.position);
                assert_eq!(found.identity_hash, orig.identity_hash);
            }

            // Filter down to a single note while keeping the vault's RegionMap fixed.
            let subset = [base_notes[2].clone()];
            let filtered = initial.region_map.place(shape, &subset);
            assert_eq!(filtered.notes.len(), 1);
            assert_eq!(filtered.notes[0], initial.notes[2]);
            assert_eq!(filtered.regions.len(), initial.regions.len());
        }
    }

    #[test]
    fn switching_shapes_preserves_region_indices_and_round_trips() {
        let folders = sample_folders(6);
        let notes = vec![
            NoteSpec::new("modules/a.md", "modules"),
            NoteSpec::new("files/b.md", "files"),
            NoteSpec::new("commands/c.md", "commands"),
            NoteSpec::new("settings/d.md", "settings"),
        ];

        let brain = ShapePlacement::build(GraphShape::Brain, &folders, &notes);
        let world = brain.with_shape(GraphShape::World);
        let galaxy = world.with_shape(GraphShape::Galaxy);
        let back_to_brain = galaxy.with_shape(GraphShape::Brain);

        assert_eq!(brain.region_map, world.region_map);
        assert_eq!(brain.region_map, galaxy.region_map);
        assert_eq!(brain, back_to_brain);

        for i in 0..notes.len() {
            assert_eq!(brain.notes[i].region, world.notes[i].region);
            assert_eq!(brain.notes[i].region, galaxy.notes[i].region);
            assert_ne!(brain.notes[i].position, world.notes[i].position);
            assert_ne!(world.notes[i].position, galaxy.notes[i].position);
        }
    }

    #[test]
    fn a_dense_folder_spreads_over_the_brain_and_keeps_its_places() {
        let notes: Vec<NoteSpec> = (0..2000)
            .map(|i| {
                let folder = if i < 1900 { "modules" } else { "files" };
                NoteSpec::new(format!("{folder}/{i}.md"), folder)
            })
            .collect();
        let map = RegionMap::build(sample_folders(8)).spread_over(&notes);
        let brain = map.place(GraphShape::Brain, &notes);
        let total: usize = brain.cloud.regions.iter().map(Vec::len).sum();
        assert!(brain.cloud.regions[0].len() > total * 3 / 4);
        assert!(brain.cloud.regions.iter().all(|dots| !dots.is_empty()));
        assert_eq!(brain.regions[0].place, "Region 1");

        // Showing part of the vault moves nothing, and the shapes round-trip.
        let part = map.place(GraphShape::Brain, &notes[..1]);
        assert_eq!(part.notes[0], brain.notes[0]);
        let back = brain
            .with_shape(GraphShape::World)
            .with_shape(GraphShape::Brain);
        assert_eq!(back, brain);
    }

    #[test]
    fn canonical_folder_order_and_deduplication() {
        let map = RegionMap::build([
            FolderSpec::from_key("wiki/crates/cli"),
            FolderSpec::from_key("zebra"),
            FolderSpec::new("decisions", ""),
            FolderSpec::new("decisions", "Decisions"),
            FolderSpec::from_key("modules"),
            FolderSpec::from_key("alpha"),
            FolderSpec::from_key("wiki/crates/app"),
        ]);

        let keys: Vec<&str> = map.slots().iter().map(|s| s.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "modules",
                "decisions",
                "alpha",
                "zebra",
                "wiki/crates/app",
                "wiki/crates/cli",
            ]
        );
        assert_eq!(map.slots()[1].label, "Decisions");
    }

    #[test]
    fn place_names_match_shape_and_region_count() {
        assert_eq!(place_name(GraphShape::Brain, 0, 8), "Frontal pole");
        assert_eq!(place_name(GraphShape::Brain, 7, 8), "Brainstem");
        assert_eq!(place_name(GraphShape::Brain, 0, 5), "Region 1");
        assert_eq!(place_name(GraphShape::Brain, 13, 14), "Region 14");

        assert_eq!(place_name(GraphShape::World, 0, 8), "North America");
        assert_eq!(place_name(GraphShape::World, 6, 8), "Antarctica");
        assert_eq!(place_name(GraphShape::World, 2, 10), "Region 3");

        assert_eq!(place_name(GraphShape::Galaxy, 0, 1), "Arm 1");
        assert_eq!(place_name(GraphShape::Galaxy, 7, 8), "Arm 8");
        assert_eq!(place_name(GraphShape::Galaxy, 13, 14), "Arm 14");
    }
}

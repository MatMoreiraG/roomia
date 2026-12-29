use super::*;

/// An open region: the graph shows only its notes, and their links to other regions end at
/// ghosts held still just off its coast. Large regions (`own > SUBREGION_MIN`) also carry a
/// nested [`BiomeMap`] of sub-regions and can drill in one level (`sub: Some(sub_id)`).
#[derive(Debug)]
pub struct RegionView {
    pub id: u8,
    /// The key of its land, which finds it again after a refresh.
    pub name: String,
    /// The text shown for it.
    pub label: String,
    /// Active sub-region id when drilled into a sub-region (`None` at the parent region level).
    pub sub: Option<u8>,
    /// Nested biome map built when the region has strictly more than [`SUBREGION_MIN`] notes.
    pub sub_map: Option<Arc<BiomeMap>>,
    /// Prepared map level for `sub_map` (used to render nested lands, dots and labels).
    sub_level: Option<Rc<MapLevel>>,
    /// Per parent-region own note (`0..parent_own`), its assigned sub-region id.
    sub_assignments: Vec<u8>,
    /// Per node of the active graph (the region's, or the open sub-region's), its node in the
    /// whole graph: own notes first, then ghosts.
    pub nodes: Vec<usize>,
    /// How many of `nodes` are the active region/sub-region's own notes.
    pub own: usize,
    /// The whole graph, set aside while the region (or any of its sub-regions) is open.
    pub(super) whole: PreparedGraph,
    /// The whole graph's positions when the region opened (empty if it had none yet): where
    /// everything outside the region is drawn again on the way out.
    whole_positions: Vec<Vec2>,
    /// The whole graph's visibility mask while the region is open.
    whole_visible_mask: Vec<bool>,
    /// The camera's centre and zoom before the region opened, glided back to when it closes.
    pub(super) back: (Vec2, f32),
    /// Parent region state set aside while a sub-region (`sub: Some(_)`) is open.
    pub(super) parent_state: Option<ParentRegionState>,
}

/// The parent region's graph and camera state, kept while drilled into one of its sub-regions.
#[derive(Debug)]
pub(super) struct ParentRegionState {
    pub(super) graph: PreparedGraph,
    pub(super) positions: Vec<Vec2>,
    nodes: Vec<usize>,
    own: usize,
    visible_mask: Vec<bool>,
    /// Local indices in the parent region graph corresponding to the active sub-region's nodes.
    sub_local_nodes: Vec<usize>,
    pub(super) back: (Vec2, f32),
}

impl RegionView {
    pub fn ghosts(&self) -> usize {
        self.nodes.len() - self.own
    }

    /// Display name of the active sub-region, if drilled into one.
    pub fn sub_name(&self) -> Option<&str> {
        let sub = self.sub? as usize;
        self.sub_map
            .as_ref()?
            .regions
            .get(sub)
            .map(|region| region.name.as_str())
    }
}

/// FNV-1a over a note key, matching `memory_graph::key_hash`.
fn key_hash(key: &str) -> u64 {
    key.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Builds a [`MapLevel`] for a nested sub-region [`BiomeMap`] from the parent region's own notes.
#[allow(clippy::too_many_arguments)]
fn build_sub_level(
    sub_map: &Arc<BiomeMap>,
    sub_assignments: &[u8],
    info: &[NodeInfo],
    importance: &Importance,
    keys: &[String],
    visible_mask: &[bool],
    build_id: u64,
    filter_rev: u64,
) -> MapLevel {
    let notes: Vec<MapNote> = info
        .iter()
        .enumerate()
        .map(|(index, item)| MapNote {
            folder: item.folder.as_ref(),
            salt: keys.get(index).map_or(index as u64, |k| key_hash(k)),
            rank: importance.rank_of(index),
            score: importance.score_of(index),
            faded: item.faded,
        })
        .collect();
    MapLevel::build_assigned(
        sub_map.clone(),
        sub_assignments,
        &notes,
        visible_mask,
        (build_id, sub_map.key),
        filter_rev,
    )
}

impl GraphState {
    /// Bridges a new whole graph (just swapped in while `open` was open) with where its notes
    /// were: the old whole graph's positions by key, the region's own notes from `before`. A
    /// note new to the vault starts at its region's core until the physics places it.
    pub(super) fn bridge_whole(&mut self, open: &RegionView, before: &HashMap<String, Vec2>) {
        let old_keys = &open.whole.input.keys;
        if open.whole_positions.len() != old_keys.len() {
            return;
        }
        let mut fresh: Vec<Option<Vec2>> = vec![None; self.input.keys.len()];
        let own_slice = match &open.parent_state {
            Some(parent) => &parent.nodes[..parent.own],
            None => &open.nodes[..open.own],
        };
        let own_keys = own_slice.iter().filter_map(|&node| old_keys.get(node));
        for (key, &at) in old_keys.iter().zip(&open.whole_positions) {
            if let Some(&node) = self.by_path.get(key) {
                fresh[node] = Some(at);
            }
        }
        for key in own_keys {
            if let (Some(&node), Some(&at)) = (self.by_path.get(key), before.get(key)) {
                fresh[node] = Some(at);
            }
        }
        let map = self.input.map.clone();
        self.bridge = fresh
            .into_iter()
            .enumerate()
            .map(|(node, at)| {
                at.unwrap_or_else(|| {
                    let region = self.input.regions.get(node).copied().unwrap_or(OCEAN);
                    map.as_ref()
                        .and_then(|map| map.regions.get(region as usize))
                        .map_or([0.0, 0.0], |region| region.core)
                })
            })
            .collect();
    }

    /// The open region, if any.
    pub fn region(&self) -> Option<&RegionView> {
        self.region.as_ref()
    }

    /// Whether the view is currently showing a large region's nested sub-region map
    /// (`Region { id, sub: None }` with `sub_map: Some(_)`).
    pub fn is_subregion_map(&self) -> bool {
        self.region
            .as_ref()
            .is_some_and(|open| open.sub.is_none() && open.sub_map.is_some())
    }

    /// The prepared [`MapLevel`] for the open large region's nested sub-region map, if active.
    pub fn sub_level(&self) -> Option<&Rc<MapLevel>> {
        let open = self.region.as_ref()?;
        open.sub.is_none().then_some(open.sub_level.as_ref())?
    }

    /// The sub-region with notes under `world` when viewing a large region's nested map.
    pub fn subregion_at(&self, world: Vec2) -> Option<u8> {
        self.sub_level()?.region_at(world)
    }

    /// A click at `at` (pixels from the graph's top left): at the Map level, on a land with
    /// notes, it opens that region; inside a large region's sub-region map, clicking a sub-region
    /// drills into it. Returns whether it did.
    pub fn click_map(&mut self, at: Vec2) -> bool {
        if self.is_subregion_map() {
            return self
                .subregion_at(self.to_world(at))
                .is_some_and(|sub_id| self.enter_subregion(sub_id));
        }
        self.level() == Level::Map
            && self
                .region_at(self.to_world(at))
                .is_some_and(|id| self.open_region(id))
    }

    /// Opens region `id` of the map: the camera glides to it and the physics runs on its notes
    /// alone, their links to other regions ending at ghosts held off its coast. From another
    /// open region it switches. Returns whether it opened (a land with notes).
    pub fn open_region(&mut self, id: u8) -> bool {
        if let Some(open) = &self.region
            && open.id == id
        {
            return if open.sub.is_some() {
                self.leave_region()
            } else {
                false
            };
        }
        let back = match &self.region {
            Some(open) => open.back,
            None => (self.camera.center, self.camera.resting_zoom()),
        };
        self.close_all_regions();
        self.hover = None;
        self.hover_region = None;
        self.drag = Drag::None;
        if self.enter(id, back, &HashMap::new()) {
            self.camera.fit();
            true
        } else {
            self.camera.glide_to(back.0, back.1);
            false
        }
    }

    /// Drills into sub-region `sub_id` of an open large region: narrows the active view/sim
    /// subset to that sub-region's nodes + 1-hop ghosts pinned on the sub-region contour, and
    /// glides the camera to the sub-region's bounding box.
    pub fn enter_subregion(&mut self, sub_id: u8) -> bool {
        let back = (self.camera.center, self.camera.resting_zoom());
        if !self.enter_subregion_with_back(sub_id, back) {
            return false;
        }
        if let Some(bbox) = self
            .region
            .as_ref()
            .and_then(|open| open.sub_map.as_ref())
            .and_then(|map| map.regions.get(sub_id as usize))
            .map(|region| region.bbox)
            && let Some((center, zoom)) =
                self.camera
                    .fit_for(&[bbox.0, bbox.1], FIT_MARGIN, self.lens)
        {
            self.camera.glide_to(center, zoom);
        } else {
            self.camera.fit();
        }
        true
    }

    pub(super) fn enter_subregion_with_back(&mut self, sub_id: u8, back: (Vec2, f32)) -> bool {
        let (sub_map, sub_assignments, parent_nodes, parent_own) = {
            let Some(open) = &self.region else {
                return false;
            };
            if open.sub.is_some() {
                return false;
            }
            let Some(sub_map) = open.sub_map.clone() else {
                return false;
            };
            if (sub_id as usize) >= sub_map.regions.len() {
                return false;
            }
            (
                sub_map,
                open.sub_assignments.clone(),
                open.nodes.clone(),
                open.own,
            )
        };
        let local_regions: Vec<u8> = (0..parent_nodes.len())
            .map(|i| {
                if i < parent_own {
                    sub_assignments.get(i).copied().unwrap_or(OCEAN)
                } else {
                    OCEAN
                }
            })
            .collect();
        let (local_nodes, sub_own) =
            region_members(&local_regions, &self.neighbours, &self.entry, sub_id);
        if sub_own == 0 {
            return false;
        }
        let parent_positions = self.positions().to_vec();
        let spots: Vec<Vec2> = local_nodes[sub_own..]
            .iter()
            .map(|&local_ghost| {
                let toward = parent_positions
                    .get(local_ghost)
                    .copied()
                    .unwrap_or_else(|| {
                        let home = local_regions.get(local_ghost).copied().unwrap_or(OCEAN);
                        sub_map
                            .regions
                            .get(home as usize)
                            .map_or([0.0, 0.0], |region| region.core)
                    });
                ghost_spot(&sub_map, sub_id, toward)
            })
            .collect();
        let own_ranks: Vec<u32> = local_nodes[..sub_own]
            .iter()
            .map(|&local_idx| self.importance.rank_of(local_idx))
            .collect();
        let own_sub_ids = vec![sub_id; sub_own];
        let own_slots = assigned_slots(&own_sub_ids, sub_map.regions.len(), &own_ranks);
        let bridge: Vec<Vec2> = local_nodes[..sub_own]
            .iter()
            .enumerate()
            .map(|(slot_i, &local_idx)| {
                parent_positions
                    .get(local_idx)
                    .copied()
                    .filter(|&p| sub_map.inside(sub_id, p))
                    .unwrap_or_else(|| {
                        sub_map.spawn(
                            sub_id,
                            key_hash(&self.input.keys[local_idx]),
                            own_slots[slot_i],
                        )
                    })
            })
            .chain(spots.iter().copied())
            .collect();

        let parent_visible_mask = self.visible_mask.clone();
        let sub_visible_mask: Vec<bool> = local_nodes
            .iter()
            .map(|&local_idx| parent_visible_mask.get(local_idx).copied().unwrap_or(true))
            .collect();

        let mut graph = self.region_graph(&local_nodes, sub_own, &spots);
        let mut input = (*graph.input).clone();
        input.map = Some(sub_map.clone());
        input.regions = (0..local_nodes.len())
            .map(|i| if i < sub_own { sub_id } else { OCEAN })
            .collect();
        input.spawn_rank = (0..local_nodes.len())
            .map(|i| own_slots.get(i).copied().unwrap_or(0.5))
            .collect();
        graph.input = Arc::new(input);

        let sub_whole_nodes: Vec<usize> = local_nodes
            .iter()
            .map(|&local_idx| parent_nodes[local_idx])
            .collect();
        let parent_graph = self.swap_graph(graph);
        self.visible_mask = sub_visible_mask;
        self.bridge = bridge;
        self.hover = None;
        self.hover_region = None;
        self.drag = Drag::None;
        if let Some(open) = &mut self.region {
            let old_nodes = std::mem::replace(&mut open.nodes, sub_whole_nodes);
            let old_own = std::mem::replace(&mut open.own, sub_own);
            open.sub = Some(sub_id);
            open.parent_state = Some(ParentRegionState {
                graph: parent_graph,
                positions: parent_positions,
                nodes: old_nodes,
                own: old_own,
                visible_mask: parent_visible_mask,
                sub_local_nodes: local_nodes,
                back,
            });
        }
        true
    }

    /// Steps back one level: from an open sub-region (`Region { id, sub: Some(_) }`) back to its
    /// parent region (`Region { id, sub: None }`); from a parent region (`sub: None`) back to
    /// `Level::Map`. Returns whether a step back occurred.
    pub fn leave_region(&mut self) -> bool {
        if let Some(back) = self.close_subregion() {
            self.hover = None;
            self.hover_region = None;
            self.drag = Drag::None;
            self.camera.glide_to(back.0, back.1);
            return true;
        }
        let Some(back) = self.close_region() else {
            return false;
        };
        self.hover = None;
        self.hover_region = None;
        self.drag = Drag::None;
        self.camera.glide_to(back.0, back.1);
        true
    }

    /// Leaves directly back to `Level::Map`, closing any open sub-region and its parent region.
    /// Returns whether a region was open.
    pub fn leave_to_map(&mut self) -> bool {
        let Some(back) = self.close_all_regions() else {
            return false;
        };
        self.hover = None;
        self.hover_region = None;
        self.drag = Drag::None;
        self.camera.glide_to(back.0, back.1);
        true
    }

    /// Closes an open sub-region back into its parent region, preserving the sub-region's own
    /// updated positions. Returns the parent camera view to glide back to, if a sub-region was open.
    fn close_subregion(&mut self) -> Option<(Vec2, f32)> {
        let has_sub = self
            .region
            .as_ref()
            .is_some_and(|open| open.parent_state.is_some());
        if !has_sub {
            return None;
        }
        let shown = self.positions().to_vec();
        let (parent, sub_own) = {
            let open = self.region.as_mut()?;
            let sub_own = open.own;
            let parent = open.parent_state.take()?;
            open.sub = None;
            open.nodes = parent.nodes.clone();
            open.own = parent.own;
            (parent, sub_own)
        };
        let mut bridge = parent.positions;
        if bridge.len() == parent.graph.input.keys.len()
            && shown.len() == parent.sub_local_nodes.len()
        {
            for (sub_idx, &local_idx) in parent.sub_local_nodes[..sub_own].iter().enumerate() {
                if local_idx < bridge.len() {
                    bridge[local_idx] = shown[sub_idx];
                }
            }
        } else {
            bridge.clear();
        }
        drop(self.swap_graph(parent.graph));
        self.visible_mask = parent.visible_mask;
        self.bridge = bridge;
        Some(parent.back)
    }

    /// Closes any open sub-region and then the parent region, returning the vault map camera view.
    fn close_all_regions(&mut self) -> Option<(Vec2, f32)> {
        let _ = self.close_subregion();
        self.close_region()
    }

    /// Swaps the whole graph back in, bridged with the positions it had plus the region's notes
    /// where they are now. Returns the view to go back to, if a region was open.
    fn close_region(&mut self) -> Option<(Vec2, f32)> {
        let open = self.region.take()?;
        let shown = self.positions();
        let mut bridge = open.whole_positions;
        if bridge.len() == open.whole.input.keys.len() && shown.len() == open.nodes.len() {
            for (index, &node) in open.nodes[..open.own].iter().enumerate() {
                bridge[node] = shown[index];
            }
        } else {
            bridge.clear();
        }
        drop(self.swap_graph(open.whole));
        self.visible_mask = open.whole_visible_mask;
        self.bridge = bridge;
        Some(open.back)
    }

    /// Swaps the whole graph (in `self`) for region `id`'s. Nodes take their position from
    /// `before` by key if there, else from the whole graph; ghosts are held off the coast
    /// facing their note. False, changing nothing, when the region has no notes.
    pub(super) fn enter(
        &mut self,
        id: u8,
        back: (Vec2, f32),
        before: &HashMap<String, Vec2>,
    ) -> bool {
        let Some(map) = self.input.map.clone() else {
            return false;
        };
        let Some((name, label)) = map
            .regions
            .get(id as usize)
            .map(|region| (region.name.clone(), region.label.clone()))
        else {
            return false;
        };
        let (nodes, own) = region_members(&self.input.regions, &self.neighbours, &self.entry, id);
        if own == 0 {
            return false;
        }
        let whole_positions = self.positions().to_vec();
        let at = |node: usize| {
            before
                .get(&self.input.keys[node])
                .or_else(|| whole_positions.get(node))
                .copied()
        };
        let spots: Vec<Vec2> = nodes[own..]
            .iter()
            .map(|&node| {
                if let Some(&spot) = before.get(&self.input.keys[node]) {
                    return spot;
                }
                let toward = whole_positions.get(node).copied().unwrap_or_else(|| {
                    let home = self.input.regions.get(node).copied().unwrap_or(OCEAN);
                    map.regions
                        .get(home as usize)
                        .map_or([0.0, 0.0], |region| region.core)
                });
                ghost_spot(&map, id, toward)
            })
            .collect();
        let mut bridge: Option<Vec<Vec2>> = nodes[..own]
            .iter()
            .map(|&node| at(node))
            .chain(spots.iter().copied().map(Some))
            .collect();
        let whole_visible_mask = self.visible_mask.clone();
        let region_visible_mask: Vec<bool> = nodes
            .iter()
            .map(|&node| whole_visible_mask.get(node).copied().unwrap_or(true))
            .collect();
        let mut graph = self.region_graph(&nodes, own, &spots);

        // Large regions (`own > SUBREGION_MIN`) subdivide into nested sub-regions via
        // deterministic label propagation + clipped `BiomeMap`.
        let (sub_map, sub_level, sub_assignments) = if own > SUBREGION_MIN {
            let intra: Vec<(usize, usize)> = graph
                .edges
                .iter()
                .copied()
                .filter(|&(a, b)| a < own && b < own)
                .collect();
            let labels = label_propagate(own, &intra, 10);
            let scores: Vec<f32> = (0..own).map(|i| graph.importance.score_of(i)).collect();
            let stems: Vec<&str> = (0..own).map(|i| graph.info[i].stem.as_ref()).collect();
            let plan = assign_subregions(&labels, &scores, Some(&stems));
            let sub_seed = map.key ^ u64::from(id);
            let sub_map = Arc::new(subdivide(&map, id, &plan.names, &plan.weights, sub_seed));
            let own_ranks: Vec<u32> = (0..own).map(|i| graph.importance.rank_of(i)).collect();
            let sub_slots = assigned_slots(&plan.subregions, sub_map.regions.len(), &own_ranks);

            let mut input = (*graph.input).clone();
            input.map = Some(sub_map.clone());
            input.regions = (0..nodes.len())
                .map(|i| plan.subregions.get(i).copied().unwrap_or(OCEAN))
                .collect();
            input.spawn_rank = (0..nodes.len())
                .map(|i| sub_slots.get(i).copied().unwrap_or(0.5))
                .collect();
            graph.input = Arc::new(input);

            if let Some(pos) = &mut bridge {
                for (i, slot) in pos.iter_mut().take(own).enumerate() {
                    let sub_id = plan.subregions[i];
                    if !sub_map.inside(sub_id, *slot) {
                        *slot = sub_map.spawn(sub_id, key_hash(&graph.input.keys[i]), sub_slots[i]);
                    }
                }
            }
            let level = build_sub_level(
                &sub_map,
                &plan.subregions,
                &graph.info[..own],
                &graph.importance,
                &graph.input.keys[..own],
                &region_visible_mask,
                self.build,
                self.filter_rev,
            );
            (Some(sub_map), Some(Rc::new(level)), plan.subregions)
        } else {
            (None, None, Vec::new())
        };

        let whole = self.swap_graph(graph);
        self.visible_mask = region_visible_mask;
        self.bridge = bridge.unwrap_or_default();
        self.region = Some(RegionView {
            id,
            name,
            label,
            sub: None,
            sub_map,
            sub_level,
            sub_assignments,
            nodes,
            own,
            whole,
            whole_positions,
            whole_visible_mask,
            back,
            parent_state: None,
        });
        true
    }

    /// The graph of `nodes` (nodes of the whole graph in `self`): the first `own` free, the
    /// rest ghosts held at `spots`. Each note keeps its vault-wide importance, so sizes and the
    /// label order do not change on the way in. Only links touching one of the region's own
    /// notes are kept.
    fn region_graph(&self, nodes: &[usize], own: usize, spots: &[Vec2]) -> PreparedGraph {
        let n = nodes.len();
        let mut local = vec![u32::MAX; self.info.len()];
        for (index, &node) in nodes.iter().enumerate() {
            local[node] = index as u32;
        }
        let edges: Vec<(usize, usize)> = self
            .edges
            .iter()
            .filter_map(|&(from, to)| {
                let (a, b) = (*local.get(from)? as usize, *local.get(to)? as usize);
                (a < n && b < n && (a < own || b < own)).then_some((a, b))
            })
            .collect();
        let (degree, neighbours, incident) = link_lists(n, &edges);
        let pick = |list: &[bool]| -> Vec<bool> {
            nodes
                .iter()
                .map(|&node| list.get(node).copied().unwrap_or(false))
                .collect()
        };
        let info: Vec<NodeInfo> = nodes.iter().map(|&node| self.info[node].clone()).collect();
        let present: HashSet<&str> = info.iter().map(|note| note.folder.as_ref()).collect();
        let folders = self
            .folders
            .iter()
            .filter(|folder| present.contains(folder.as_str()))
            .cloned()
            .collect();
        let keys: Vec<String> = nodes
            .iter()
            .map(|&node| self.input.keys[node].clone())
            .collect();
        let entry = pick(&self.entry);
        let input = Arc::new(GraphInput {
            keys: keys.clone(),
            edges: edges.clone(),
            center: entry.clone(),
            map: self.input.map.clone(),
            regions: nodes
                .iter()
                .map(|&node| self.input.regions.get(node).copied().unwrap_or(OCEAN))
                .collect(),
            spawn_rank: nodes
                .iter()
                .map(|&node| self.input.spawn_rank.get(node).copied().unwrap_or(0.5))
                .collect(),
            fixed: (0..n)
                .map(|index| index.checked_sub(own).map(|ghost| spots[ghost]))
                .collect(),
            part: true,
        });
        PreparedGraph {
            indices: Vec::new(),
            entry,
            edges,
            degree,
            importance: Arc::new(Importance {
                score: nodes
                    .iter()
                    .map(|&node| self.importance.score_of(node))
                    .collect(),
                rank: nodes
                    .iter()
                    .map(|&node| self.importance.rank_of(node))
                    .collect(),
            }),
            neighbours,
            // Ghosts count in no folder's halo or name: those belong to the region's notes.
            groups: nodes
                .iter()
                .enumerate()
                .map(|(index, &node)| {
                    if index < own {
                        self.groups[node]
                    } else {
                        NO_GROUP
                    }
                })
                .collect(),
            recent: pick(&self.recent),
            info,
            folders,
            lands: self.lands.clone(),
            incident,
            by_path: keys
                .into_iter()
                .enumerate()
                .map(|(i, key)| (key, i))
                .collect(),
            input,
        }
    }

    /// The node of the whole graph that node `node` of the shown graph is.
    pub fn whole_node(&self, node: usize) -> Option<usize> {
        match &self.region {
            Some(open) => open.nodes.get(node).copied(),
            None => (node < self.info.len()).then_some(node),
        }
    }

    /// Whether node `node` is a ghost of the open region: drawn dim, never hit or dragged.
    pub fn is_ghost(&self, node: usize) -> bool {
        self.region
            .as_ref()
            .is_some_and(|open| node >= open.own && node < open.nodes.len())
    }

    /// How many notes the whole graph has, also while a region is open.
    pub fn whole_len(&self) -> usize {
        self.whole_info().len()
    }

    /// The whole graph's per-note facts, also while a region is open (the sidebar card and the
    /// Map level draw the whole vault).
    pub fn whole_info(&self) -> &[NodeInfo] {
        self.region
            .as_ref()
            .map_or(&self.info, |open| &open.whole.info)
    }

    /// Whether node `node` is visible under the current filter (an empty mask means all visible).
    pub fn is_visible(&self, node: usize) -> bool {
        self.visible_mask.get(node).copied().unwrap_or(true)
    }

    /// The whole graph's visibility mask, also while a region is open.
    pub fn whole_visible_mask(&self) -> &[bool] {
        self.region
            .as_ref()
            .map_or(&self.visible_mask, |open| &open.whole_visible_mask)
    }

    /// Whether whole-graph node `node` is visible under the current filter.
    #[cfg(test)]
    pub fn is_whole_visible(&self, node: usize) -> bool {
        self.whole_visible_mask().get(node).copied().unwrap_or(true)
    }

    /// Bumped whenever the visibility mask changes, so `MapLevel` rebuilds without resetting physics.
    pub fn filter_rev(&self) -> u64 {
        self.filter_rev
    }

    /// Replaces the whole graph's visibility mask without touching physics positions or importance.
    pub fn set_visible_mask(&mut self, whole_mask: Vec<bool>) {
        let next_rev = self.filter_rev.wrapping_add(1);
        if let Some(open) = &mut self.region {
            self.visible_mask = open
                .nodes
                .iter()
                .map(|&node| whole_mask.get(node).copied().unwrap_or(true))
                .collect();
            if let Some(parent) = &mut open.parent_state {
                parent.visible_mask = parent
                    .nodes
                    .iter()
                    .map(|&node| whole_mask.get(node).copied().unwrap_or(true))
                    .collect();
                if let Some(sub_map) = &open.sub_map {
                    let level = build_sub_level(
                        sub_map,
                        &open.sub_assignments,
                        &parent.graph.info[..parent.own],
                        &parent.graph.importance,
                        &parent.graph.input.keys[..parent.own],
                        &parent.visible_mask,
                        self.build,
                        next_rev,
                    );
                    open.sub_level = Some(Rc::new(level));
                }
            } else if let Some(sub_map) = &open.sub_map {
                let level = build_sub_level(
                    sub_map,
                    &open.sub_assignments,
                    &self.info[..open.own],
                    &self.importance,
                    &self.input.keys[..open.own],
                    &self.visible_mask,
                    self.build,
                    next_rev,
                );
                open.sub_level = Some(Rc::new(level));
            }
            open.whole_visible_mask = whole_mask;
        } else {
            self.visible_mask = whole_mask;
        }
        if self.hover.is_some_and(|hover| !self.is_visible(hover)) {
            self.hover = None;
        }
        if matches!(self.drag, Drag::Node { node, .. } if !self.is_visible(node)) {
            self.drag = Drag::None;
        }
        self.filter_rev = next_rev;
        self.space_stamp = None;
        self.space.clusters.borrow_mut().clear();
    }

    /// The whole graph's importance, also while a region is open.
    pub fn whole_importance(&self) -> &Importance {
        self.region
            .as_ref()
            .map_or(&self.importance, |open| &open.whole.importance)
    }
}

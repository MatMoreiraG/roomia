use super::*;

/// The scene kept for the next frame, in two layers. The base holds what neither the camera nor
/// the pointer changes (the nodes' positions, filters, level, Map level, selection, theme and
/// budget; see [`SceneBase`]) and is made once for as long as those stay. The scene itself is
/// made on top of it again when the camera or the pointer changes. The globe's ticker (and
/// anything else that repaints the app) renders the graph about thirty times a second with the
/// layout at rest; those frames reuse the scene and its paths.
#[derive(Default)]
pub(in crate::views) struct SceneCache {
    pub(in crate::views) nav: super::super::memory_graph::GraphNav,
    base: Option<BaseEntry>,
    kept: Option<(u64, memory::SceneViewStamp, Rc<Scene>)>,
    /// The last frame of the 3D shape view (see `shape_scene`).
    pub(super) shape: Option<shape_scene::ShapeKept>,
    /// How many bases were made, read by the tests.
    pub(super) base_builds: u64,
}

struct BaseEntry {
    key: BaseKey,
    /// Counts the bases made: a scene is kept only with the base it was made on.
    generation: u64,
    shared: Rc<SceneBase>,
}

struct BaseKey {
    stamp: memory::SceneBaseStamp,
    level: Level,
    selected: Option<usize>,
    theme: Arc<crate::theme::Theme>,
    budget: Budget,
}

impl BaseKey {
    fn matches(
        &self,
        stamp: &memory::SceneBaseStamp,
        level: Level,
        selected: Option<usize>,
        theme: &Arc<crate::theme::Theme>,
        budget: &Budget,
    ) -> bool {
        self.level == level
            && self.selected == selected
            && Arc::ptr_eq(&self.theme, theme)
            && self.budget == *budget
            && self.stamp == *stamp
    }
}

impl SceneCache {
    pub(in crate::views) fn release(&mut self, cx: &mut gpui::App) {
        self.base = None;
        self.kept = None;
        self.shape = None;
        self.nav.frost.release_images(cx);
    }

    /// A shape's paths depend only on the edges and window origin. Label and
    /// region hover changes can share them outright, including their tessellation.
    pub(super) fn reuse_shape_edges(scene: &mut Scene, prior: &Scene) {
        scene.edges.clone_from(&prior.edges);
        scene.paths.clone_from(&prior.paths);
    }

    /// What the kept scene holds, for the memory log. Paths are what the GPU is handed.
    pub(in crate::views) fn sizes(&self) -> Vec<(&'static str, u64)> {
        let flat = self.kept.as_ref().map(|(_, _, scene)| scene);
        let Some(scene) = flat.or_else(|| self.shape.as_ref().map(|kept| &kept.scene)) else {
            return Vec::new();
        };
        let paths = scene.paths.borrow().as_ref().map_or(0, |(_, paths)| {
            [
                &paths.edges,
                &paths.fans,
                &paths.cables,
                &paths.land_fills,
                &paths.land_outlines,
            ]
            .iter()
            .map(|list| list.iter().flatten().count())
            .sum()
        });
        let edges: usize = scene.edges.iter().map(|batch| batch.edges.len()).sum();
        [
            ("scene_nodes", scene.nodes.len() + scene.decorative.len()),
            (
                "scene_labels",
                scene.labels.len() + scene.region_labels.len(),
            ),
            ("scene_edges", edges),
            ("scene_cables", scene.cables.len()),
            ("scene_lands", scene.lands.len()),
            ("scene_paths", paths),
        ]
        .map(|(name, size)| (name, size as u64))
        .to_vec()
    }

    /// The scene for `graph`, and whether it is the one kept from the last frame. The theme
    /// is compared by identity: a changed theme is a new `Arc`.
    pub(in crate::views) fn scene(
        &mut self,
        graph: &GraphState,
        selected: Option<usize>,
        theme: &Arc<crate::theme::Theme>,
        budget: &Budget,
    ) -> (Rc<Scene>, bool) {
        let stamp = graph.scene_stamp();
        let (generation, shared) = self.base_for(graph, &stamp.base, selected, theme, budget);
        if let Some((kept_on, view, scene)) = &self.kept
            && *kept_on == generation
            && *view == stamp.view
        {
            return (scene.clone(), true);
        }
        let scene = Rc::new(build_scene_on(&shared, graph, selected, theme, budget));
        if let Some((_, _, prior)) = &self.kept {
            scene.inherit_from(prior);
        }
        self.kept = Some((generation, stamp.view, scene.clone()));
        (scene, false)
    }

    /// The base for the graph as it is: the kept one, else a new one.
    fn base_for(
        &mut self,
        graph: &GraphState,
        stamp: &memory::SceneBaseStamp,
        selected: Option<usize>,
        theme: &Arc<crate::theme::Theme>,
        budget: &Budget,
    ) -> (u64, Rc<SceneBase>) {
        let level = if graph.map_level.is_some() {
            graph.level()
        } else {
            Level::Region
        };
        if let Some(entry) = &self.base
            && entry.key.matches(stamp, level, selected, theme, budget)
        {
            return (entry.generation, entry.shared.clone());
        }
        self.base_builds += 1;
        let shared = Rc::new(SceneBase::new(graph, theme));
        self.base = Some(BaseEntry {
            key: BaseKey {
                stamp: stamp.clone(),
                level,
                selected,
                theme: theme.clone(),
                budget: *budget,
            },
            generation: self.base_builds,
            shared: shared.clone(),
        });
        (self.base_builds, shared)
    }
}

/// What a scene needs that depends on neither camera nor pointer, made once per base: the land
/// colours nodes ask for and the Map level's region colours (each a string-keyed lookup, asked
/// for again by every node, link and dot every frame before).
///
/// Per-frame work that is in screen pixels or follows zoom or hover stays out: camera and lens
/// projection, culling and point-mode clusters, link choice and order (lit first), widths and
/// curve limit, label thresholds and placement, land rings and paths tessellated from them (a
/// land keeps its paths only when its rings did not move; see [`Prior`]).
pub(super) struct SceneBase {
    /// The colour of each of the vault's lands (`GraphState::lands`).
    pub(super) lands: Vec<Color>,
    /// The Map level's region colours by region id (empty at the Region level).
    regions: Vec<Color>,
}

impl SceneBase {
    pub(super) fn new(graph: &GraphState, theme: &crate::theme::Theme) -> Self {
        let colors = theme.colors.land_colors(graph.lands.keys());
        Self {
            lands: graph.lands.keys().map(|key| colors.get(key)).collect(),
            regions: map_level_of(graph)
                .map(|level| region_colors(level, theme))
                .unwrap_or_default(),
        }
    }

    /// The region colours of `level`: the base's, or made now should the base be for another
    /// Map level (it never is, as the base's key holds both levels).
    pub(super) fn region_colors(
        &self,
        level: &MapLevel,
        theme: &crate::theme::Theme,
    ) -> Cow<'_, [Color]> {
        if self.regions.len() == level.map.regions.len() {
            Cow::Borrowed(&self.regions)
        } else {
            Cow::Owned(region_colors(level, theme))
        }
    }
}

/// The Map level a Map scene of `graph` is drawn from, if there is one.
fn map_level_of(graph: &GraphState) -> Option<&MapLevel> {
    match graph.sub_level() {
        Some(level) if graph.is_subregion_map() => Some(level),
        _ => graph.map_level.as_deref(),
    }
}

pub(super) fn region_colors(level: &MapLevel, theme: &crate::theme::Theme) -> Vec<Color> {
    let keys = || level.map.regions.iter().map(|region| region.name.as_str());
    let colors = theme.colors.land_colors(keys());
    keys().map(|key| colors.get(key)).collect()
}

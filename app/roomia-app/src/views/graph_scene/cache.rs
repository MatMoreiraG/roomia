use super::*;
use crate::state::lands::Lands;

/// The scene kept for the next frame, and under it the base: what stays while the nodes move
/// (see [`SceneBase`]). The scene is made on top of the base again when the graph, the camera,
/// the pointer, the selection, the theme or the budget changes. The globe's ticker (and anything
/// else that repaints the app) renders the graph about thirty times a second with the layout at
/// rest; those frames reuse the scene and its paths.
#[derive(Default)]
pub(in crate::views) struct SceneCache {
    pub(in crate::views) nav: super::super::memory_graph::GraphNav,
    base: Option<BaseEntry>,
    kept: Option<KeptScene>,
    /// The last frame of the 3D shape view (see `shape_scene`).
    pub(super) shape: Option<shape_scene::ShapeKept>,
    /// How many bases were made, read by the tests.
    pub(super) base_builds: u64,
}

/// A base and what it is made from, compared by identity.
struct BaseEntry {
    lands: Arc<Lands>,
    level: Option<Rc<MapLevel>>,
    theme: Arc<crate::theme::Theme>,
    shared: Rc<SceneBase>,
}

impl BaseEntry {
    fn matches(&self, graph: &GraphState, theme: &Arc<crate::theme::Theme>) -> bool {
        let level = map_level_of(graph);
        Arc::ptr_eq(&self.lands, &graph.lands)
            && Arc::ptr_eq(&self.theme, theme)
            && self.level.as_ref().map(Rc::as_ptr) == level.map(Rc::as_ptr)
    }
}

/// The last scene and everything it was built from.
struct KeptScene {
    stamp: memory::SceneStamp,
    selected: Option<usize>,
    theme: Arc<crate::theme::Theme>,
    budget: Budget,
    scene: Rc<Scene>,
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
        let flat = self.kept.as_ref().map(|kept| &kept.scene);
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
        if let Some(kept) = &self.kept
            && kept.selected == selected
            && Arc::ptr_eq(&kept.theme, theme)
            && kept.budget == *budget
            && kept.stamp == stamp
        {
            return (kept.scene.clone(), true);
        }
        let shared = self.base_for(graph, theme);
        let scene = Rc::new(build_scene_on(&shared, graph, selected, theme, budget));
        if let Some(prior) = &self.kept {
            scene.inherit_from(&prior.scene);
        }
        self.kept = Some(KeptScene {
            stamp,
            selected,
            theme: theme.clone(),
            budget: *budget,
            scene: scene.clone(),
        });
        (scene, false)
    }

    /// The base for the graph as it is: the kept one, else a new one.
    fn base_for(&mut self, graph: &GraphState, theme: &Arc<crate::theme::Theme>) -> Rc<SceneBase> {
        if let Some(entry) = &self.base
            && entry.matches(graph, theme)
        {
            return entry.shared.clone();
        }
        self.base_builds += 1;
        let shared = Rc::new(SceneBase::new(graph, theme));
        self.base = Some(BaseEntry {
            lands: graph.lands.clone(),
            level: map_level_of(graph).cloned(),
            theme: theme.clone(),
            shared: shared.clone(),
        });
        shared
    }
}

/// One land's coast rings on screen, shared by the scenes that draw it from the same view.
pub(super) type Rings = Rc<Vec<Vec<Vec2>>>;

/// The lands' rings as last projected. They follow the camera and the lens, not the nodes or the
/// pointer, so a frame that changes only those takes them from here.
#[derive(Default)]
pub(super) struct LandRings {
    seen: Option<(Camera, Lens)>,
    by_id: std::collections::HashMap<usize, Rings>,
}

impl LandRings {
    /// Forgets the rings if they were projected from another view.
    pub(super) fn view(&mut self, camera: Camera, lens: Lens) {
        if self.seen != Some((camera, lens)) {
            self.seen = Some((camera, lens));
            self.by_id.clear();
        }
    }

    /// The rings of land `id`: the kept ones, else those `project` makes now.
    pub(super) fn get(&mut self, id: usize, project: impl FnOnce() -> Vec<Vec<Vec2>>) -> Rings {
        self.by_id
            .entry(id)
            .or_insert_with(|| Rc::new(project()))
            .clone()
    }
}

/// What a scene needs that stays while the nodes move, made once per vault lands, Map level and
/// theme: the land colours nodes ask for, the Map level's region colours (each a string-keyed
/// lookup, asked for again by every node, link and dot otherwise) and the lands' rings on screen.
///
/// Per-frame work that follows the nodes, zoom or hover stays out: node projection, culling and
/// point-mode clusters, link choice and order (lit first), widths and curve limit, label
/// thresholds and placement. A land keeps its tessellated paths only when its rings did not
/// move (see [`Prior`]).
pub(super) struct SceneBase {
    /// The colour of each of the vault's lands (`GraphState::lands`).
    pub(super) lands: Vec<Color>,
    /// The Map level's region colours by region id (empty at the Region level).
    regions: Vec<Color>,
    pub(super) rings: RefCell<LandRings>,
}

impl SceneBase {
    pub(super) fn new(graph: &GraphState, theme: &crate::theme::Theme) -> Self {
        let colors = theme.colors.land_colors(graph.lands.keys());
        Self {
            lands: graph.lands.keys().map(|key| colors.get(key)).collect(),
            regions: map_level_of(graph)
                .map(|level| region_colors(level, theme))
                .unwrap_or_default(),
            rings: RefCell::default(),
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
fn map_level_of(graph: &GraphState) -> Option<&Rc<MapLevel>> {
    match graph.sub_level() {
        Some(level) if graph.is_subregion_map() => Some(level),
        _ => graph.map_level.as_ref(),
    }
}

pub(super) fn region_colors(level: &MapLevel, theme: &crate::theme::Theme) -> Vec<Color> {
    let keys = || level.map.regions.iter().map(|region| region.name.as_str());
    let colors = theme.colors.land_colors(keys());
    keys().map(|key| colors.get(key)).collect()
}

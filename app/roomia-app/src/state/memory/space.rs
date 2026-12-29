use super::*;

/// Graphs with at least this many nodes keep a grid of their positions, so a frame only looks
/// at what is on screen. Smaller ones look at every node, as before.
pub const GRID_MIN: usize = 2_000;

/// The group of a node that counts in no folder's halo or name: an open region's ghosts.
pub const NO_GROUP: usize = usize::MAX;

/// Positions as a frame needs them, derived when they change instead of every frame.
#[derive(Debug, Default)]
pub struct Space {
    /// Per folder group: world centre, root mean square spread, node count.
    pub groups: Vec<(Vec2, f32, usize)>,
    grid: Option<Grid>,
    /// Cluster levels built for these positions so far, by level.
    pub(super) clusters: std::cell::RefCell<Vec<(i32, Rc<Clusters>)>>,
}

/// The nodes merged by world cell (`2^level` world units a side) for a far view of a big
/// graph, with the links between cells once each. Built once per layout and level, so a far
/// frame walks the cells on screen instead of every node and link.
#[derive(Debug)]
pub struct Clusters {
    cell: f32,
    /// `(row, column)` per cluster, sorted.
    keys: Vec<(i32, i32)>,
    pub points: Vec<Cluster>,
    /// Per cluster, `link_start[c]..link_start[c + 1]` in `links`: the other cluster and the
    /// first linked node on this side (for the colour).
    link_start: Vec<u32>,
    links: Vec<(u32, u32)>,
}

#[derive(Clone, Copy, Debug)]
pub struct Cluster {
    /// Mean world position of its nodes.
    pub at: Vec2,
    pub count: u32,
    /// Its best linked node, which gives it its colour and size.
    pub best: usize,
}

impl Clusters {
    pub(in crate::state) fn build(
        points: &[Vec2],
        rank: &Importance,
        edges: &[(usize, usize)],
        visible_mask: &[bool],
        cell: f32,
    ) -> Self {
        let is_visible = |index: usize| visible_mask.get(index).copied().unwrap_or(true);
        let key = |p: Vec2| ((p[1] / cell).floor() as i32, (p[0] / cell).floor() as i32);
        let mut keyed: Vec<((i32, i32), u32)> = points
            .iter()
            .enumerate()
            .filter(|&(index, _)| is_visible(index))
            .map(|(index, p)| (key(*p), index as u32))
            .collect();
        keyed.sort_unstable();
        let mut keys = Vec::new();
        let mut clusters: Vec<Cluster> = Vec::new();
        let mut sums: Vec<[f64; 2]> = Vec::new();
        let mut of_node = vec![u32::MAX; points.len()];
        for &(k, index) in &keyed {
            let index = index as usize;
            if keys.last() != Some(&k) {
                keys.push(k);
                clusters.push(Cluster {
                    at: [0.0, 0.0],
                    count: 0,
                    best: index,
                });
                sums.push([0.0, 0.0]);
            }
            let c = clusters.len() - 1;
            let cluster = &mut clusters[c];
            cluster.count += 1;
            if rank.rank_of(index) < rank.rank_of(cluster.best) {
                cluster.best = index;
            }
            sums[c][0] += f64::from(points[index][0]);
            sums[c][1] += f64::from(points[index][1]);
            of_node[index] = c as u32;
        }
        for (cluster, sum) in clusters.iter_mut().zip(&sums) {
            let n = f64::from(cluster.count);
            cluster.at = [(sum[0] / n) as f32, (sum[1] / n) as f32];
        }
        // Links between clusters, once per pair, in both directions.
        let mut pairs: Vec<(u32, u32, u32, u32)> = edges
            .iter()
            .filter_map(|&(from, to)| {
                let (a, b) = (*of_node.get(from)?, *of_node.get(to)?);
                (a != u32::MAX && b != u32::MAX && a != b).then_some(if a < b {
                    (a, b, from as u32, to as u32)
                } else {
                    (b, a, to as u32, from as u32)
                })
            })
            .collect();
        pairs.sort_unstable();
        pairs.dedup_by_key(|pair| (pair.0, pair.1));
        let mut link_start = vec![0u32; clusters.len() + 1];
        for &(a, b, ..) in &pairs {
            link_start[a as usize + 1] += 1;
            link_start[b as usize + 1] += 1;
        }
        for c in 0..clusters.len() {
            link_start[c + 1] += link_start[c];
        }
        let mut fill = link_start.clone();
        let mut links = vec![(0u32, 0u32); pairs.len() * 2];
        for &(a, b, node_a, node_b) in &pairs {
            links[fill[a as usize] as usize] = (b, node_a);
            fill[a as usize] += 1;
            links[fill[b as usize] as usize] = (a, node_b);
            fill[b as usize] += 1;
        }
        Self {
            cell,
            keys,
            points: clusters,
            link_start,
            links,
        }
    }

    /// Clusters whose cell overlaps the world rectangle `lo`..`hi`.
    pub fn near(&self, lo: Vec2, hi: Vec2, mut each: impl FnMut(usize)) {
        let (r0, r1) = (
            (lo[1] / self.cell).floor() as i32,
            (hi[1] / self.cell).floor() as i32,
        );
        let (c0, c1) = (
            (lo[0] / self.cell).floor() as i32,
            (hi[0] / self.cell).floor() as i32,
        );
        let first = self.keys.partition_point(|k| *k < (r0, i32::MIN));
        let last = self.keys.partition_point(|k| *k <= (r1, i32::MAX));
        let mut at = first;
        while at < last {
            let row = self.keys[at].0;
            let start = at + self.keys[at..last].partition_point(|k| *k < (row, c0));
            let end = at + self.keys[at..last].partition_point(|k| *k <= (row, c1));
            (start..end).for_each(&mut each);
            at += self.keys[at..last].partition_point(|k| k.0 <= row);
        }
    }

    /// The clusters linked to `cluster`, each with a node of the link on this side.
    pub fn links(&self, cluster: usize) -> &[(u32, u32)] {
        let start = self.link_start[cluster] as usize;
        let end = self.link_start[cluster + 1] as usize;
        &self.links[start..end]
    }
}

/// A uniform bucket grid over the world positions (a counting sort: `start` per cell indexes
/// `items`).
#[derive(Debug)]
struct Grid {
    origin: Vec2,
    cell: f32,
    cols: usize,
    rows: usize,
    start: Vec<u32>,
    items: Vec<u32>,
}

impl Grid {
    fn build(points: &[Vec2], visible_mask: &[bool]) -> Self {
        let is_visible = |index: usize| visible_mask.get(index).copied().unwrap_or(true);
        let (mut lo, mut hi) = ([f32::MAX; 2], [f32::MIN; 2]);
        let mut count = 0usize;
        for (index, p) in points.iter().enumerate() {
            if !is_visible(index) {
                continue;
            }
            count += 1;
            for axis in 0..2 {
                lo[axis] = lo[axis].min(p[axis]);
                hi[axis] = hi[axis].max(p[axis]);
            }
        }
        let span = [(hi[0] - lo[0]).max(1.0), (hi[1] - lo[1]).max(1.0)];
        // About four nodes per cell, at most 1024 cells a side.
        let cell = (span[0] * span[1] / (count as f32 / 4.0).max(1.0))
            .sqrt()
            .max(span[0].max(span[1]) / 1024.0)
            .max(1e-3);
        let cols = ((span[0] / cell) as usize + 1).min(1025);
        let rows = ((span[1] / cell) as usize + 1).min(1025);
        let mut grid = Self {
            origin: lo,
            cell,
            cols,
            rows,
            start: vec![0; cols * rows + 1],
            items: vec![0; count],
        };
        let cells: Vec<(usize, usize)> = points
            .iter()
            .enumerate()
            .filter(|&(index, _)| is_visible(index))
            .map(|(index, p)| (index, grid.cell_of(*p)))
            .collect();
        for &(_, c) in &cells {
            grid.start[c + 1] += 1;
        }
        for c in 0..cols * rows {
            grid.start[c + 1] += grid.start[c];
        }
        let mut fill = grid.start.clone();
        for &(index, c) in &cells {
            grid.items[fill[c] as usize] = index as u32;
            fill[c] += 1;
        }
        grid
    }

    fn column(&self, x: f32) -> usize {
        (((x - self.origin[0]) / self.cell).max(0.0) as usize).min(self.cols - 1)
    }

    fn row(&self, y: f32) -> usize {
        (((y - self.origin[1]) / self.cell).max(0.0) as usize).min(self.rows - 1)
    }

    fn cell_of(&self, p: Vec2) -> usize {
        self.row(p[1]) * self.cols + self.column(p[0])
    }

    /// Every node in the cells overlapping the world rectangle `lo`..`hi`: a superset of the
    /// nodes inside it.
    fn near(&self, lo: Vec2, hi: Vec2, mut each: impl FnMut(usize)) {
        if hi[0] < self.origin[0]
            || hi[1] < self.origin[1]
            || lo[0] > self.origin[0] + self.cell * self.cols as f32
            || lo[1] > self.origin[1] + self.cell * self.rows as f32
        {
            return;
        }
        let (c0, c1) = (self.column(lo[0]), self.column(hi[0]));
        let (r0, r1) = (self.row(lo[1]), self.row(hi[1]));
        for row in r0..=r1 {
            let first = self.start[row * self.cols + c0] as usize;
            let last = self.start[row * self.cols + c1 + 1] as usize;
            for &item in &self.items[first..last] {
                each(item as usize);
            }
        }
    }
}

impl Space {
    pub(super) fn build(
        points: &[Vec2],
        groups: &[usize],
        group_count: usize,
        visible_mask: &[bool],
    ) -> Self {
        let is_visible = |index: usize| visible_mask.get(index).copied().unwrap_or(true);
        let mut sums = vec![[0.0f64; 3]; group_count.max(1)];
        let last = sums.len() - 1;
        let group_of = |index: usize| {
            if !is_visible(index) {
                return None;
            }
            match groups.get(index).copied().unwrap_or(0) {
                NO_GROUP => None,
                group => Some(group.min(last)),
            }
        };
        let mut visible_count = 0usize;
        for (index, p) in points.iter().enumerate() {
            if is_visible(index) {
                visible_count += 1;
            }
            let Some(group) = group_of(index) else {
                continue;
            };
            sums[group][0] += f64::from(p[0]);
            sums[group][1] += f64::from(p[1]);
            sums[group][2] += 1.0;
        }
        let centers: Vec<Vec2> = sums
            .iter()
            .map(|s| {
                let n = s[2].max(1.0);
                [(s[0] / n) as f32, (s[1] / n) as f32]
            })
            .collect();
        let mut spread = vec![0.0f64; sums.len()];
        for (index, p) in points.iter().enumerate() {
            let Some(group) = group_of(index) else {
                continue;
            };
            let c = centers[group];
            spread[group] += f64::from((p[0] - c[0]).powi(2) + (p[1] - c[1]).powi(2));
        }
        Self {
            groups: sums
                .iter()
                .zip(centers)
                .zip(spread)
                .map(|((s, center), spread)| {
                    let rms = (spread / s[2].max(1.0)).sqrt() as f32;
                    (center, rms, s[2] as usize)
                })
                .collect(),
            grid: (visible_count >= GRID_MIN).then(|| Grid::build(points, visible_mask)),
            clusters: Default::default(),
        }
    }

    /// About how many nodes lie in the world rectangle `lo`..`hi` (counted by whole grid
    /// cells, so a little over), or `None` when not indexed. Costs the cells, not the nodes.
    pub fn count_near(&self, lo: Vec2, hi: Vec2) -> Option<usize> {
        let grid = self.grid.as_ref()?;
        if hi[0] < grid.origin[0]
            || hi[1] < grid.origin[1]
            || lo[0] > grid.origin[0] + grid.cell * grid.cols as f32
            || lo[1] > grid.origin[1] + grid.cell * grid.rows as f32
        {
            return Some(0);
        }
        let (c0, c1) = (grid.column(lo[0]), grid.column(hi[0]));
        let (r0, r1) = (grid.row(lo[1]), grid.row(hi[1]));
        Some(
            (r0..=r1)
                .map(|row| {
                    (grid.start[row * grid.cols + c1 + 1] - grid.start[row * grid.cols + c0])
                        as usize
                })
                .sum(),
        )
    }

    /// Whether the nodes are indexed (big graphs).
    pub fn indexed(&self) -> bool {
        self.grid.is_some()
    }

    /// Calls `each` for the nodes that may lie in the world rectangle `lo`..`hi`; `None`
    /// when the nodes are not indexed (small graphs), and the caller scans them all.
    pub fn near(&self, lo: Vec2, hi: Vec2, each: impl FnMut(usize)) -> Option<()> {
        self.grid.as_ref().map(|grid| grid.near(lo, hi, each))
    }
}

/// The longest a big graph's position index may lag the physics while it moves at the default
/// rate: the index is a sort of every node, so it is rebuilt ten times a second at most, not
/// every frame. The hardware knobs change it (`Budget::space_hz`).
#[cfg(test)]
pub const SPACE_INTERVAL: Duration = Duration::from_millis(100);

/// Whether the position index should be rebuilt now. Small graphs always (it is cheap and the
/// folder labels follow the nodes); big ones while moving at most every `interval`, and
/// at once when they stop or when the number of nodes changed (the old index would point past
/// the end).
pub(super) fn space_due(
    len: usize,
    built_for: usize,
    awake: bool,
    built_at: Option<Instant>,
    now: Instant,
    interval: Duration,
) -> bool {
    len < GRID_MIN
        || !awake
        || len != built_for
        || built_at.is_none_or(|at| now.saturating_duration_since(at) >= interval)
}

//! The centre region's pane layout: several rooms side by side (or stacked), each with a share
//! of the space and one of them focused. Pure state — no GPUI — kept in `layout.toml`.
//!
//! A missing, unreadable or hand-mangled file never crashes the app: [`load`] returns `None`
//! or a [`Layout`] repaired by [`Layout::normalise`], and the caller falls back to its default.
use std::{
    collections::{BTreeMap, HashMap},
    io::Write,
    path::{Path, PathBuf},
};

use roomia_core::{registry::RoomPaths, room::RoomId};

/// Which way the panes split. `Horizontal` puts them side by side, `Vertical` stacks them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Split {
    Horizontal,
    Vertical,
}

/// One pane: the room it shows.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Pane {
    pub room: PathBuf,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MinimizedPane {
    pub room: PathBuf,
    /// Position in the order that includes both visible and minimized panes.
    slot: usize,
    ratio: f32,
}

/// The whole centre region: the panes, their shares of the space and the focused one.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Layout {
    pub split: Split,
    /// Visible panes, up to MAX_PANES. Each room appears at most once across both lists.
    pub panes: Vec<Pane>,
    /// Same length as `panes`, each >= MIN_RATIO, summing to 1.0.
    pub ratios: Vec<f32>,
    /// Index into `panes`.
    pub focused: usize,
    /// Hidden panes, ordered by their saved slot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub minimized: Vec<MinimizedPane>,
}

/// The most panes the centre region shows.
pub const MAX_PANES: usize = 4;
/// The smallest share of the space a pane may have.
pub const MIN_RATIO: f32 = 0.15;

impl Layout {
    pub fn room_paths(&self) -> impl Iterator<Item = &Path> {
        self.panes
            .iter()
            .map(|pane| pane.room.as_path())
            .chain(self.minimized.iter().map(|pane| pane.room.as_path()))
    }
    /// A layout with the one room filling the region.
    pub fn single(room: PathBuf) -> Self {
        Self {
            split: Split::Horizontal,
            panes: vec![Pane { room }],
            ratios: vec![1.0],
            focused: 0,
            minimized: Vec::new(),
        }
    }

    /// Opens a new pane at `at` with equal shares, restores a minimized room in its saved slot,
    /// or focuses an already visible room. Returns false when another visible pane cannot fit.
    pub fn open(&mut self, room: PathBuf, at: usize) -> bool {
        if self.focus_room(&room) {
            return true;
        }
        if self.is_minimized(&room) {
            return self.restore(&room);
        }
        if self.panes.len() >= MAX_PANES {
            return false;
        }
        let at = at.min(self.panes.len());
        let slot = self.visible_slot(at);
        for pane in self.minimized.iter_mut().filter(|pane| pane.slot >= slot) {
            pane.slot += 1;
        }
        self.panes.insert(at, Pane { room });
        let share = 1.0 / self.panes.len() as f32;
        self.ratios = vec![share; self.panes.len()];
        self.focused = at;
        true
    }

    /// Closes the pane at `index`, giving its share to its neighbours. Never closes the last
    /// pane. Returns false for a bad index or the last pane.
    pub fn close(&mut self, index: usize) -> bool {
        let slot = self.visible_slot(index);
        let Some((_, share)) = self.take_visible_pane(index) else {
            return false;
        };
        self.forget_slot(slot);
        // The closed pane's share goes half to each neighbour; a lone neighbour takes it all.
        let left = index.checked_sub(1);
        let right = (index < self.panes.len()).then_some(index);
        let each = if left.is_some() && right.is_some() {
            share * 0.5
        } else {
            share
        };
        for neighbour in [left, right].into_iter().flatten() {
            if let Some(ratio) = self.ratios.get_mut(neighbour) {
                *ratio += each;
            }
        }
        self.normalise();
        true
    }

    pub fn is_minimized(&self, room: &Path) -> bool {
        self.minimized.iter().any(|pane| pane.room == room)
    }

    /// Hides a pane and grows those left in the grid in proportion to their shares.
    pub fn minimize(&mut self, index: usize) -> bool {
        let slot = self.visible_slot(index);
        let Some((pane, ratio)) = self.take_visible_pane(index) else {
            return false;
        };
        self.minimized.push(MinimizedPane {
            room: pane.room,
            slot,
            ratio,
        });
        self.normalise();
        true
    }

    /// Restores a room to its saved slot and focuses it if the visible grid has room.
    pub fn restore(&mut self, room: &Path) -> bool {
        if self.panes.len() >= MAX_PANES {
            return false;
        }
        let Some(index) = self.minimized.iter().position(|pane| pane.room == room) else {
            return false;
        };
        let pane = self.minimized.remove(index);
        let at = pane.slot - index;
        let minimum = MIN_RATIO * self.panes.len() as f32;
        let ratio = pane.ratio.min(1.0 - minimum);
        let remaining = 1.0 - ratio;
        // Keep the restored share while enforcing the floor on the other panes.
        let extra = |share: f32| (share * remaining - MIN_RATIO).max(0.0);
        let extra_total: f32 = self.ratios.iter().copied().map(extra).sum();
        let available = (remaining - minimum).max(0.0);
        let scale = if extra_total > available {
            available / extra_total
        } else {
            1.0
        };
        for share in &mut self.ratios {
            *share = MIN_RATIO + extra(*share) * scale;
        }
        self.panes.insert(at, Pane { room: pane.room });
        self.ratios.insert(at, ratio);
        self.focused = at;
        self.normalise();
        true
    }

    fn visible_slot(&self, index: usize) -> usize {
        let mut slot = index;
        for pane in &self.minimized {
            if pane.slot > slot {
                break;
            }
            slot = slot.saturating_add(1);
        }
        slot
    }

    fn forget_slot(&mut self, slot: usize) {
        for pane in self.minimized.iter_mut().filter(|pane| pane.slot > slot) {
            pane.slot -= 1;
        }
    }

    fn take_visible_pane(&mut self, index: usize) -> Option<(Pane, f32)> {
        if self.panes.len() <= 1 || index >= self.panes.len() {
            return None;
        }
        let share = self.ratios.get(index).copied().unwrap_or(0.0);
        if index < self.ratios.len() {
            self.ratios.remove(index);
        }
        let pane = self.panes.remove(index);
        self.focused = match self.focused.cmp(&index) {
            std::cmp::Ordering::Less => self.focused,
            std::cmp::Ordering::Equal => index.min(self.panes.len().saturating_sub(1)),
            std::cmp::Ordering::Greater => self.focused - 1,
        };
        Some((pane, share))
    }

    /// Focuses the pane at `index`, clamped into range.
    pub fn focus(&mut self, index: usize) {
        if self.panes.is_empty() {
            self.focused = 0;
            return;
        }
        self.focused = index.min(self.panes.len() - 1);
    }

    /// Focuses the pane showing `room`. Returns false when no pane shows it.
    pub fn focus_room(&mut self, room: &Path) -> bool {
        match self.panes.iter().position(|pane| pane.room == room) {
            Some(index) => {
                self.focused = index;
                true
            }
            None => false,
        }
    }

    /// Moves the pane at `from` to `to`, keeping the ratios paired with their panes. The focus
    /// stays on the same room, so it follows the pane when the focused one moves.
    #[allow(dead_code)]
    pub fn move_pane(&mut self, from: usize, to: usize) {
        if self.panes.len() < 2 || from >= self.panes.len() {
            return;
        }
        let focused_room = self.panes[self.focused.min(self.panes.len() - 1)]
            .room
            .clone();
        let pane = self.panes.remove(from);
        let ratio = self
            .ratios
            .get(from)
            .copied()
            .unwrap_or(1.0 / self.panes.len() as f32);
        if from < self.ratios.len() {
            self.ratios.remove(from);
        }
        let to = to.min(self.panes.len());
        self.panes.insert(to, pane);
        self.ratios.insert(to.min(self.ratios.len()), ratio);
        if let Some(index) = self.panes.iter().position(|pane| pane.room == focused_room) {
            self.focused = index;
        }
        self.normalise();
    }

    /// Drags the divider between pane `divider` and `divider + 1` by `delta`, a fraction of the
    /// total size. Positive `delta` grows the pane before the divider. Clamped so both sides
    /// keep at least MIN_RATIO.
    pub fn drag_divider(&mut self, divider: usize, delta: f32) {
        if self.panes.len() < 2 || divider >= self.panes.len() - 1 || !delta.is_finite() {
            return;
        }
        let Some((left, right)) = self
            .ratios
            .get(divider)
            .copied()
            .zip(self.ratios.get(divider + 1).copied())
        else {
            return;
        };
        let low = MIN_RATIO - left;
        let high = right - MIN_RATIO;
        if low > high {
            return;
        }
        let delta = delta.clamp(low, high);
        self.ratios[divider] = left + delta;
        self.ratios[divider + 1] = right - delta;
    }

    /// Shows a room selected in the sidebar, restoring it if minimized or focusing it if visible.
    /// Returns false when restoring would exceed MAX_PANES.
    pub fn replace_focused(&mut self, room: PathBuf) -> bool {
        if self.focus_room(&room) {
            return true;
        }
        if self.is_minimized(&room) {
            return self.restore(&room);
        }
        if self.panes.is_empty() {
            self.panes.push(Pane { room });
            self.ratios = vec![1.0];
            self.focused = 0;
            return true;
        }
        let index = self.focused.min(self.panes.len() - 1);
        self.panes[index].room = room;
        true
    }

    /// Drops the panes whose room no longer exists. When none are left the layout is empty and
    /// the caller falls back to [`Layout::single`].
    pub fn retain_rooms(&mut self, mut exists: impl FnMut(&Path) -> bool) {
        let old_ratios = std::mem::take(&mut self.ratios);
        let mut panes = Vec::new();
        let mut ratios = Vec::new();
        for (index, pane) in std::mem::take(&mut self.panes).into_iter().enumerate() {
            if exists(&pane.room) {
                panes.push(pane);
                ratios.push(old_ratios.get(index).copied().unwrap_or(f32::NAN));
            } else {
                self.forget_slot(self.visible_slot(panes.len()));
            }
        }
        for index in (0..self.minimized.len()).rev() {
            if !exists(&self.minimized[index].room) {
                let pane = self.minimized.remove(index);
                self.forget_slot(pane.slot);
            }
        }
        self.panes = panes;
        self.ratios = ratios;
        self.normalise();
    }

    /// Update the paths of both visible and minimized panes before checking for missing rooms.
    pub fn resolve_rooms(&mut self, resolve: impl Fn(&Path) -> Option<PathBuf>) {
        let mut changed = false;
        for room in self
            .panes
            .iter_mut()
            .map(|pane| &mut pane.room)
            .chain(self.minimized.iter_mut().map(|pane| &mut pane.room))
        {
            if let Some(path) = resolve(room)
                && path != *room
            {
                *room = path;
                changed = true;
            }
        }
        if changed {
            let focused = self.panes.get(self.focused).map(|pane| pane.room.clone());
            let mut seen = std::collections::HashSet::new();
            self.retain_rooms(|room| seen.insert(room.to_owned()));
            if let Some(room) = focused {
                self.focus_room(&room);
            }
        }
    }

    /// Repairs the layout in place: truncates to MAX_PANES, drops duplicate rooms, fixes the
    /// ratios' length, NaN, negatives and sum, enforces MIN_RATIO and clamps the focus.
    pub fn normalise(&mut self) {
        self.panes.truncate(MAX_PANES);
        let mut seen = std::collections::HashSet::new();
        self.panes.retain(|pane| seen.insert(pane.room.clone()));
        self.minimized.sort_by_key(|pane| pane.slot);
        self.minimized.retain(|pane| seen.insert(pane.room.clone()));
        if self.panes.is_empty() && !self.minimized.is_empty() {
            let pane = self.minimized.remove(0);
            self.forget_slot(pane.slot);
            self.panes.push(Pane { room: pane.room });
            self.ratios = vec![1.0];
        }
        let count = self.panes.len();
        let mut next_slot = 0;
        for (index, pane) in self.minimized.iter_mut().enumerate() {
            pane.slot = pane.slot.clamp(next_slot, count + index);
            next_slot = pane.slot + 1;
            pane.ratio = if pane.ratio.is_finite() {
                pane.ratio.clamp(MIN_RATIO, 1.0)
            } else {
                MIN_RATIO
            };
        }
        if count == 0 {
            self.ratios.clear();
            self.focused = 0;
            return;
        }
        let old = std::mem::take(&mut self.ratios);
        let share = 1.0 / count as f32;
        // A missing, NaN or negative share counts as an equal share.
        let mut ratios: Vec<f32> = (0..count)
            .map(|index| match old.get(index).copied() {
                Some(ratio) if ratio.is_finite() && ratio >= 0.0 => ratio,
                _ => share,
            })
            .collect();
        // Ratios that already meet the contract are kept as they are, so normalise is
        // idempotent and a save/load round-trip does not drift the shares.
        let sum: f32 = ratios.iter().sum();
        let valid = ratios
            .iter()
            .all(|ratio| ratio.is_finite() && *ratio >= MIN_RATIO)
            && (sum - 1.0).abs() <= 1e-5;
        if !valid {
            if !sum.is_finite() || sum <= 0.0 {
                ratios = vec![share; count];
            } else {
                for ratio in &mut ratios {
                    *ratio /= sum;
                }
            }
            // Raise whatever sits under MIN_RATIO, taking the share back from the rest. Each
            // pass fixes at least one pane for good, so count passes always suffice.
            for _ in 0..=count {
                let low: Vec<usize> = (0..count).filter(|&i| ratios[i] < MIN_RATIO).collect();
                if low.is_empty() {
                    break;
                }
                let deficit: f32 = low.iter().map(|&i| MIN_RATIO - ratios[i]).sum();
                for &i in &low {
                    ratios[i] = MIN_RATIO;
                }
                let rest_sum: f32 = (0..count)
                    .filter(|i| !low.contains(i))
                    .map(|i| ratios[i])
                    .sum();
                let scale = (rest_sum - deficit) / rest_sum;
                if !rest_sum.is_finite() || rest_sum <= 0.0 || !scale.is_finite() || scale < 0.0 {
                    ratios = vec![share; count];
                    break;
                }
                for (index, ratio) in ratios.iter_mut().enumerate() {
                    if !low.contains(&index) {
                        *ratio *= scale;
                    }
                }
            }
            // Fold the float dust into the biggest share so the sum is as close to 1.0 as f32
            // gets.
            let mut biggest = 0;
            for i in 1..count {
                if ratios[i] > ratios[biggest] {
                    biggest = i;
                }
            }
            let dust = 1.0 - ratios.iter().sum::<f32>();
            ratios[biggest] += dust;
        }
        self.ratios = ratios;
        self.focused = self.focused.min(count - 1);
    }
}

/// Resolve open panes from the same bindings across registry polls. Keep an unresolved pane
/// while its binding is fenced or awaiting relink so the next poll can restore it.
pub fn resolve_open_rooms(
    rooms: &[PathBuf],
    paths: &RoomPaths,
    ids: &mut HashMap<PathBuf, RoomId>,
) -> HashMap<PathBuf, Option<PathBuf>> {
    ids.retain(|room, _| rooms.contains(room));
    let mut moved = HashMap::new();
    for room in rooms {
        let location = if let Some(id) = ids.get(room) {
            paths.locate(id).map(Some)
        } else if room.join("sessions.json").is_file() {
            Ok(paths.current(room))
        } else {
            paths.saved(room)
        };
        match location {
            Ok(Some(location)) => {
                ids.insert(location.room.clone(), location.id);
                if location.room != *room {
                    moved.insert(room.clone(), Some(location.room));
                }
            }
            Ok(None) => {}
            Err(_) => {
                moved.insert(room.clone(), None);
            }
        }
    }
    moved
}

#[derive(serde::Deserialize, serde::Serialize)]
struct LayoutFile {
    #[serde(flatten)]
    layout: Layout,
    #[serde(default)]
    room_ids: Option<BTreeMap<PathBuf, RoomId>>,
}

/// Reads `layout.toml` and repairs whatever it holds. `None` when the file is missing,
/// unreadable or not a layout at all — the caller uses its default.
pub fn load(path: &Path) -> Option<Layout> {
    let text = std::fs::read_to_string(path).ok()?;
    let LayoutFile {
        mut layout,
        room_ids,
    } = toml::from_str(&text).ok()?;
    layout.normalise();
    let paths = RoomPaths::read();
    layout.resolve_rooms(|room| {
        if let Some(ids) = &room_ids {
            if let Some(id) = ids.get(room) {
                return paths.locate(id).ok().map(|location| location.room);
            }
            if room.join("sessions.json").is_file() {
                return None;
            }
        }
        paths
            .saved(room)
            .ok()
            .flatten()
            .map(|location| location.room)
    });
    (!layout.panes.is_empty()).then_some(layout)
}

/// [`load`]s `path`. While that file is absent, first copies to it the one an older version kept
/// at `old`, which is never changed or removed. Reads `old` directly if the copy fails.
pub fn load_or_adopt(path: &Path, old: Option<&Path>) -> Option<Layout> {
    if let Some(old) = old
        && matches!(path.try_exists(), Ok(false))
        && let Ok(contents) = std::fs::read(old)
        && let Err(error) = replace(path, &contents)
    {
        eprintln!("could not save {}: {error}", path.display());
        return load(old);
    }
    load(path)
}

/// Writes `layout` to `path` atomically.
pub fn save(path: &Path, layout: &Layout) -> std::io::Result<()> {
    let paths = RoomPaths::read();
    let room_ids = layout
        .room_paths()
        .filter_map(|room| Some((room.to_owned(), paths.current(room)?.id)))
        .collect();
    let saved = LayoutFile {
        layout: layout.clone(),
        room_ids: Some(room_ids),
    };
    let body = toml::to_string(&saved).map_err(std::io::Error::other)?;
    let contents = format!("# roomia's pane layout; safe to delete.\n{body}");
    replace(path, contents.as_bytes())
}

/// Replaces `path` atomically: a temp file in the same folder, then rename.
fn replace(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(dir)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".layout-")
        .suffix(".tmp")
        .tempfile_in(dir)?;
    temp.write_all(contents)?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(name: &str) -> PathBuf {
        PathBuf::from(format!("/rooms/{name}"))
    }

    fn layout_of(names: &[&str]) -> Layout {
        let mut layout = Layout::single(room(names[0]));
        for (index, name) in names.iter().enumerate().skip(1) {
            assert!(layout.open(room(name), index));
        }
        layout
    }

    fn sum_ratios(layout: &Layout) -> f32 {
        layout.ratios.iter().sum()
    }

    fn ratios_ok(layout: &Layout) -> bool {
        layout.ratios.len() == layout.panes.len()
            && layout
                .ratios
                .iter()
                .all(|ratio| ratio.is_finite() && *ratio >= MIN_RATIO)
            && (sum_ratios(layout) - 1.0).abs() < 1e-5
            && layout.focused < layout.panes.len()
    }

    #[test]
    fn open_up_to_max_then_refuses() {
        let mut layout = Layout::single(room("a"));
        for name in ["b", "c", "d"] {
            assert!(layout.open(room(name), layout.panes.len()));
        }
        assert_eq!(layout.panes.len(), MAX_PANES);
        assert!(ratios_ok(&layout));
        assert!(!layout.open(room("e"), 0));
        assert_eq!(layout.panes.len(), MAX_PANES);
        // The equal shares survive every open.
        for ratio in &layout.ratios {
            assert!((ratio - 1.0 / MAX_PANES as f32).abs() < 1e-6);
        }
    }

    #[test]
    fn open_existing_room_only_focuses() {
        let mut layout = layout_of(&["a", "b", "c"]);
        let before = layout.clone();
        assert!(layout.open(room("b"), 0));
        assert_eq!(layout.panes, before.panes);
        assert_eq!(layout.ratios, before.ratios);
        assert_eq!(layout.focused, 1);
    }

    #[test]
    fn close_keeps_ratios_summing_to_one_and_focus_valid() {
        let mut layout = layout_of(&["a", "b", "c"]);
        layout.drag_divider(0, 0.1);
        layout.focus(2);
        assert!(layout.close(0));
        assert_eq!(layout.panes.len(), 2);
        assert!(ratios_ok(&layout));
        // The closed pane's share went to its neighbour.
        assert!(layout.ratios[0] > 1.0 / 3.0);
        assert!(layout.focused < layout.panes.len());
        // Closing the focused pane moves the focus somewhere valid.
        let focused_room = layout.panes[layout.focused].room.clone();
        let index = layout
            .panes
            .iter()
            .position(|pane| pane.room == focused_room)
            .unwrap();
        assert!(layout.close(index));
        assert!(ratios_ok(&layout));
    }

    #[test]
    fn close_of_the_last_pane_refused() {
        let mut layout = Layout::single(room("a"));
        assert!(!layout.close(0));
        assert!(!layout.close(5));
        assert_eq!(layout.panes.len(), 1);
        assert_eq!(layout.ratios, vec![1.0]);
    }

    #[test]
    fn minimize_and_restore_keep_slot_and_share() {
        let mut layout = layout_of(&["a", "b", "c"]);
        layout.drag_divider(0, 0.1);
        layout.focus(1);
        let before = layout.clone();
        assert!(layout.minimize(1));
        assert_eq!(layout.panes[layout.focused].room, room("c"));
        assert!(ratios_ok(&layout));
        assert!(layout.restore(&room("b")));
        assert_eq!(layout.panes, before.panes);
        assert_eq!(layout.focused, 1);
        assert!(layout.minimized.is_empty());
        for (current, original) in layout.ratios.iter().zip(before.ratios) {
            assert!((current - original).abs() < 1e-6);
        }
    }

    #[test]
    fn minimized_slots_survive_multiple_minimizations_and_restores() {
        let mut layout = layout_of(&["a", "b", "c", "d"]);
        assert!(layout.minimize(1));
        assert!(layout.minimize(1));
        assert!(layout.restore(&room("c")));
        assert!(layout.restore(&room("b")));
        assert_eq!(layout.panes, layout_of(&["a", "b", "c", "d"]).panes);
    }

    #[test]
    fn minimized_panes_do_not_count_towards_the_visible_cap() {
        let mut layout = layout_of(&["a", "b", "c", "d"]);
        layout.drag_divider(0, -1.0);
        let saved_share = layout.ratios[1];
        assert!(layout.minimize(1));
        assert!(layout.open(room("e"), 0));
        assert_eq!(layout.panes.len(), MAX_PANES);
        let full = layout.clone();
        assert!(!layout.restore(&room("b")));
        assert!(!layout.replace_focused(room("b")));
        assert!(!layout.open(room("b"), 0));
        assert_eq!(layout, full);
        assert!(layout.close(1));
        layout.drag_divider(0, -1.0);
        assert!(layout.restore(&room("b")));
        assert_eq!(layout.panes, layout_of(&["e", "b", "c", "d"]).panes);
        assert!((layout.ratios[1] - saved_share).abs() < 1e-6);
        assert!(ratios_ok(&layout));
    }

    #[test]
    fn minimizing_the_last_visible_pane_is_refused() {
        let mut layout = layout_of(&["a", "b"]);
        assert!(layout.minimize(1));
        let before = layout.clone();
        assert!(!layout.minimize(0));
        assert_eq!(layout, before);
    }

    #[test]
    fn opening_a_minimized_room_restores_it_in_its_saved_slot() {
        let initial = layout_of(&["a", "b", "c"]);
        let mut layout = initial.clone();
        assert!(layout.minimize(1));
        assert!(layout.open(room("b"), 0));
        assert_eq!(layout.panes, initial.panes);
        assert_eq!(layout.focused, 1);
        assert!(layout.minimized.is_empty());

        assert!(layout.minimize(1));
        assert!(layout.replace_focused(room("b")));
        assert_eq!(layout.panes, initial.panes);
        assert_eq!(layout.focused, 1);
        assert!(layout.minimized.is_empty());
    }

    #[test]
    fn drag_divider_clamps_at_min_ratio_on_both_sides() {
        let mut layout = layout_of(&["a", "b", "c"]);
        // Drag hard left: the left pane may not shrink below MIN_RATIO.
        layout.drag_divider(0, -1.0);
        assert!((layout.ratios[0] - MIN_RATIO).abs() < 1e-6);
        let expected = 1.0 / 3.0 + (1.0 / 3.0 - MIN_RATIO);
        assert!((layout.ratios[1] - expected).abs() < 1e-5);
        assert!(ratios_ok(&layout));
        // Drag hard right: the right pane may not shrink below MIN_RATIO.
        layout.drag_divider(0, 1.0);
        assert!((layout.ratios[1] - MIN_RATIO).abs() < 1e-6);
        assert!(ratios_ok(&layout));
        // Out-of-range dividers do nothing.
        let before = layout.clone();
        layout.drag_divider(2, 0.5);
        layout.drag_divider(usize::MAX, 0.5);
        assert_eq!(layout, before);
    }

    #[test]
    fn move_pane_keeps_focus_on_the_moved_pane() {
        let mut layout = layout_of(&["a", "b", "c"]);
        assert!(layout.focus_room(Path::new("/rooms/b")));
        layout.move_pane(1, 0);
        assert_eq!(layout.panes[0].room, room("b"));
        assert_eq!(layout.focused, 0);
        assert!(layout.focus_room(Path::new("/rooms/b")));
        // Moving a pane that is not focused keeps the focus on its own room.
        layout.move_pane(2, 0);
        assert_eq!(layout.panes[layout.focused].room, room("b"));
        assert!(ratios_ok(&layout));
    }

    #[test]
    fn replace_focused_shows_the_room_or_focuses_it_when_open() {
        let mut layout = layout_of(&["a", "b"]);
        layout.replace_focused(room("c"));
        assert_eq!(layout.panes[layout.focused].room, room("c"));
        assert_eq!(layout.panes.len(), 2);
        // Already open elsewhere: focus that pane, do not duplicate.
        layout.replace_focused(room("a"));
        assert_eq!(layout.panes.len(), 2);
        assert_eq!(layout.panes[layout.focused].room, room("a"));
        // On an empty layout it becomes the single pane.
        let mut empty = Layout::single(room("a"));
        empty.panes.clear();
        empty.ratios.clear();
        empty.focused = 3;
        empty.replace_focused(room("z"));
        assert_eq!(empty.panes.len(), 1);
        assert_eq!(empty.panes[0].room, room("z"));
        assert_eq!(empty.focused, 0);
    }

    #[test]
    fn retain_rooms_drops_the_gone_and_fixes_focus() {
        let mut layout = layout_of(&["a", "b", "c"]);
        layout.focus(2);
        layout.retain_rooms(|room| room != Path::new("/rooms/b"));
        assert_eq!(layout.panes.len(), 2);
        assert!(ratios_ok(&layout));
        assert!(layout.panes.iter().all(|pane| pane.room != room("b")));
        // The focused room survived, so the focus is still on it.
        assert_eq!(layout.panes[layout.focused].room, room("c"));
        // Dropping the focused pane keeps the focus valid.
        layout.retain_rooms(|room| room != Path::new("/rooms/c"));
        assert!(ratios_ok(&layout));
        // Nothing left: the layout is empty and the caller falls back to single().
        layout.retain_rooms(|_| false);
        assert!(layout.panes.is_empty());
        assert_eq!(layout.focused, 0);
    }

    #[test]
    fn normalise_fixes_bad_ratios_duplicates_and_focus() {
        let mut layout = Layout {
            split: Split::Vertical,
            panes: vec![
                Pane { room: room("a") },
                Pane { room: room("b") },
                Pane { room: room("a") },
                Pane { room: room("c") },
                Pane { room: room("d") },
                Pane { room: room("e") },
            ],
            ratios: vec![f32::NAN, -1.0, 0.5, 0.0],
            focused: 99,
            minimized: Vec::new(),
        };
        layout.normalise();
        // The duplicate "/rooms/a" is dropped and the sixth pane truncated away.
        assert_eq!(layout.panes.len(), 3);
        let mut rooms: Vec<_> = layout.panes.iter().map(|pane| pane.room.clone()).collect();
        rooms.dedup();
        assert_eq!(rooms.len(), layout.panes.len());
        assert_eq!(layout.panes[0].room, room("a"));
        assert!(ratios_ok(&layout));
        assert_eq!(layout.focused, layout.panes.len() - 1);
        // A layout whose ratios are all unusable gets equal shares.
        let mut broken = Layout::single(room("a"));
        broken.open(room("b"), 1);
        broken.ratios = vec![f32::INFINITY, f32::NEG_INFINITY];
        broken.normalise();
        assert!(ratios_ok(&broken));
        for ratio in &broken.ratios {
            assert!((ratio - 0.5).abs() < 1e-6);
        }
        // One tiny share is raised to MIN_RATIO at the others' expense.
        let mut tiny = Layout::single(room("a"));
        tiny.open(room("b"), 1);
        tiny.ratios = vec![0.01, 0.99];
        tiny.normalise();
        assert!((tiny.ratios[0] - MIN_RATIO).abs() < 1e-6);
        assert!(ratios_ok(&tiny));
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("layout.toml");
        let mut layout = layout_of(&["a", "b", "c"]);
        layout.split = Split::Vertical;
        layout.drag_divider(0, 0.1);
        assert!(layout.minimize(1));
        layout.focus(1);
        save(&path, &layout).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded, layout);
        // Overwrite in place and no temp file is left behind.
        let next = Layout::single(room("only"));
        save(&path, &next).unwrap();
        assert_eq!(load(&path).unwrap(), next);
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("layout.toml")]);
    }

    #[test]
    fn old_layout_is_copied_only_while_the_new_one_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("state").join("layout.toml");
        let new = dir.path().join("config").join("layout.toml");
        assert_eq!(load_or_adopt(&new, Some(&old)), None);
        assert!(!new.exists());

        let first = layout_of(&["a", "b"]);
        save(&old, &first).unwrap();
        let original = std::fs::read(&old).unwrap();
        assert_eq!(load_or_adopt(&new, Some(&old)), Some(first.clone()));
        assert_eq!(std::fs::read(&new).unwrap(), original);
        assert_eq!(std::fs::read(&old).unwrap(), original);

        save(&old, &Layout::single(room("later"))).unwrap();
        assert_eq!(load_or_adopt(&new, Some(&old)), Some(first));
    }

    #[test]
    fn load_an_old_layout_without_minimized_panes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.toml");
        std::fs::write(
            &path,
            r#"split = "Vertical"
ratios = [0.6, 0.4]
focused = 1
[[panes]]
room = "/rooms/a"
[[panes]]
room = "/rooms/b"
"#,
        )
        .unwrap();
        let layout = load(&path).unwrap();
        assert_eq!(layout.split, Split::Vertical);
        assert_eq!(layout.panes, layout_of(&["a", "b"]).panes);
        assert_eq!(layout.ratios, vec![0.6, 0.4]);
        assert_eq!(layout.focused, 1);
        assert!(layout.minimized.is_empty());
    }

    #[test]
    fn retain_rooms_drops_a_missing_minimized_room_after_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.toml");
        let mut layout = layout_of(&["a", "b", "c", "d"]);
        assert!(layout.minimize(1));
        assert!(layout.minimize(1));
        save(&path, &layout).unwrap();
        let mut loaded = load(&path).unwrap();
        loaded.retain_rooms(|path| path != room("b"));
        assert_eq!(loaded.minimized.len(), 1);
        assert!(!loaded.restore(&room("b")));
        assert!(loaded.restore(&room("c")));
        assert_eq!(loaded.panes, layout_of(&["a", "c", "d"]).panes);
    }

    #[test]
    fn load_repairs_a_hand_edited_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.toml");
        // Wrong types and out-of-range values parse, then normalise fixes them.
        std::fs::write(
            &path,
            "split = \"Vertical\"\npanes = [\n  { room = \"/rooms/a\" },\n  { room = \"/rooms/a\" },\n]\nratios = [0.9, 0.9]\nfocused = 7\n",
        )
        .unwrap();
        let layout = load(&path).unwrap();
        assert_eq!(layout.panes.len(), 1);
        assert_eq!(layout.ratios, vec![1.0]);
        assert_eq!(layout.focused, 0);
        assert_eq!(layout.split, Split::Vertical);
    }

    #[test]
    fn load_of_garbage_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.toml");
        assert_eq!(load(&path), None);
        for bad in [
            "not toml at all [[[",
            "split = \"diagonal\"\npanes = []\nratios = []\nfocused = 0\n",
            "panes = [{ room = 3 }]\n",
            "split = \"Horizontal\"\npanes = []\nratios = []\nfocused = 0\n",
        ] {
            std::fs::write(&path, bad).unwrap();
            assert_eq!(load(&path), None, "{bad}");
        }
        // A folder where the file should be is unreadable too.
        let folder = dir.path().join("as-dir");
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(load(&folder), None);
    }
}

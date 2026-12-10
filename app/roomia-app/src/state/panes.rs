//! The centre region's pane layout: several rooms side by side (or stacked), each with a share
//! of the space and one of them focused. Pure state — no GPUI — kept in `layout.toml`.
//!
//! A missing, unreadable or hand-mangled file never crashes the app: [`load`] returns `None`
//! or a [`Layout`] repaired by [`Layout::normalise`], and the caller falls back to its default.
// Not wired into a view yet (the centre view lands in the next task).
#![allow(dead_code)]

use std::{
    io::Write,
    path::{Path, PathBuf},
};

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

/// The whole centre region: the panes, their shares of the space and the focused one.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Layout {
    pub split: Split,
    /// 1..=MAX_PANES panes, each room at most once.
    pub panes: Vec<Pane>,
    /// Same length as `panes`, each >= MIN_RATIO, summing to 1.0.
    pub ratios: Vec<f32>,
    /// Index into `panes`.
    pub focused: usize,
}

/// The most panes the centre region shows.
pub const MAX_PANES: usize = 4;
/// The smallest share of the space a pane may have.
pub const MIN_RATIO: f32 = 0.15;

impl Layout {
    /// A layout with the one room filling the region.
    pub fn single(room: PathBuf) -> Self {
        Self {
            split: Split::Horizontal,
            panes: vec![Pane { room }],
            ratios: vec![1.0],
            focused: 0,
        }
    }

    /// Opens `room` in a new pane at `at` and focuses it. A room that is already open is only
    /// focused. Returns false when MAX_PANES panes are already open. Ratios are equalised.
    pub fn open(&mut self, room: PathBuf, at: usize) -> bool {
        if let Some(index) = self.panes.iter().position(|pane| pane.room == room) {
            self.focused = index;
            return true;
        }
        if self.panes.len() >= MAX_PANES {
            return false;
        }
        let at = at.min(self.panes.len());
        self.panes.insert(at, Pane { room });
        let share = 1.0 / self.panes.len() as f32;
        self.ratios = vec![share; self.panes.len()];
        self.focused = at;
        true
    }

    /// Closes the pane at `index`, giving its share to its neighbours. Never closes the last
    /// pane. Returns false for a bad index or the last pane.
    pub fn close(&mut self, index: usize) -> bool {
        if self.panes.len() <= 1 || index >= self.panes.len() {
            return false;
        }
        let share = self.ratios.get(index).copied().unwrap_or(0.0);
        if index < self.ratios.len() {
            self.ratios.remove(index);
        }
        self.panes.remove(index);
        // The closed pane's share goes half to each neighbour; a lone neighbour takes it all.
        let mut neighbours = Vec::new();
        if index > 0 {
            neighbours.push(index - 1);
        }
        if index < self.panes.len() {
            neighbours.push(index);
        }
        let each = share / neighbours.len().max(1) as f32;
        for neighbour in neighbours {
            if let Some(ratio) = self.ratios.get_mut(neighbour) {
                *ratio += each;
            }
        }
        self.focused = match self.focused.cmp(&index) {
            std::cmp::Ordering::Less => self.focused,
            std::cmp::Ordering::Equal => index.min(self.panes.len().saturating_sub(1)),
            std::cmp::Ordering::Greater => self.focused - 1,
        };
        self.normalise();
        true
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

    /// Shows `room` in the focused pane — what clicking a room in the sidebar does. A room that
    /// is already open in another pane is only focused there instead.
    pub fn replace_focused(&mut self, room: PathBuf) {
        if let Some(index) = self.panes.iter().position(|pane| pane.room == room) {
            self.focused = index;
            return;
        }
        if self.panes.is_empty() {
            self.panes.push(Pane { room });
            self.ratios = vec![1.0];
            self.focused = 0;
            return;
        }
        let index = self.focused.min(self.panes.len() - 1);
        self.panes[index].room = room;
    }

    /// Drops the panes whose room no longer exists. When none are left the layout is empty and
    /// the caller falls back to [`Layout::single`].
    pub fn retain_rooms(&mut self, exists: impl Fn(&Path) -> bool) {
        let old_ratios = std::mem::take(&mut self.ratios);
        let mut panes = Vec::new();
        let mut ratios = Vec::new();
        for (index, pane) in self.panes.drain(..).enumerate() {
            if exists(&pane.room) {
                panes.push(pane);
                ratios.push(old_ratios.get(index).copied().unwrap_or(f32::NAN));
            }
        }
        self.panes = panes;
        self.ratios = ratios;
        self.normalise();
    }

    /// Repairs the layout in place: truncates to MAX_PANES, drops duplicate rooms, fixes the
    /// ratios' length, NaN, negatives and sum, enforces MIN_RATIO and clamps the focus.
    pub fn normalise(&mut self) {
        self.panes.truncate(MAX_PANES);
        let mut seen = std::collections::HashSet::new();
        self.panes.retain(|pane| seen.insert(pane.room.clone()));
        let count = self.panes.len();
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

/// Reads `layout.toml` and repairs whatever it holds. `None` when the file is missing,
/// unreadable or not a layout at all — the caller uses its default.
pub fn load(path: &Path) -> Option<Layout> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut layout: Layout = toml::from_str(&text).ok()?;
    layout.normalise();
    (!layout.panes.is_empty()).then_some(layout)
}

/// Writes `layout` to `path` atomically: a temp file in the same folder, then rename.
pub fn save(path: &Path, layout: &Layout) -> std::io::Result<()> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(dir)?;
    let body = toml::to_string(layout).map_err(std::io::Error::other)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".layout-")
        .suffix(".tmp")
        .tempfile_in(dir)?;
    temp.write_all(b"# roomia's pane layout; safe to delete.\n")?;
    temp.write_all(body.as_bytes())?;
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
        layout.focus(2);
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

//! The raised chairs dock of the Leader tab: how tall it is, which chair it opens with and how
//! the keyboard moves through the rail. Pure state, no GPUI. Which conversation is open belongs
//! to the chat controller; a conversation is named by room and job id, never by chair number,
//! because another job can take the chair.

use std::path::{Path, PathBuf};

/// The smallest share of the area below the top cards a resized dock may have.
pub const MIN_SHARE: f32 = 0.46;
/// The largest one.
pub const MAX_SHARE: f32 = 0.88;

/// An occupied chair of the rail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seat {
    pub room: PathBuf,
    pub job_id: String,
}

impl Seat {
    fn is(&self, (room, job_id): (&Path, &str)) -> bool {
        self.room == room && self.job_id == job_id
    }
}

#[derive(Debug, Default)]
pub struct ChairDock {
    /// `None` until it is resized: the dock takes all the room and the leader is only a strip.
    share: Option<f32>,
    /// The conversation shown last, which raising without a choice opens again.
    last: Option<Seat>,
}

impl ChairDock {
    pub fn share(&self) -> Option<f32> {
        self.share
    }

    /// Sizes the dock so its top is at `pointer`, in an area from `top` that is `height` tall.
    /// Returns whether the size changed.
    pub fn drag_to(&mut self, pointer: f32, top: f32, height: f32) -> bool {
        if height <= 0.0 {
            return false;
        }
        let share = ((top + height - pointer) / height).clamp(MIN_SHARE, MAX_SHARE);
        self.share.replace(share) != Some(share)
    }

    pub fn remember(&mut self, room: &Path, job_id: &str) {
        self.last = Some(Seat {
            room: room.to_owned(),
            job_id: job_id.to_owned(),
        });
    }

    /// The seat to open when the dock is raised without choosing one: the last one shown while
    /// it is still seated, else the first.
    pub fn pick<'a>(&self, seats: &'a [Seat]) -> Option<&'a Seat> {
        seats
            .iter()
            .find(|seat| self.last.as_ref() == Some(*seat))
            .or_else(|| seats.first())
    }
}

/// The seat after or before `current`, wrapping around. A conversation whose job lost its chair
/// steps to the first or the last one.
pub fn step<'a>(seats: &'a [Seat], current: (&Path, &str), forward: bool) -> Option<&'a Seat> {
    let count = seats.len();
    let next = match seats.iter().position(|seat| seat.is(current)) {
        Some(at) if forward => (at + 1) % count,
        Some(at) => (at + count - 1) % count,
        None if forward => 0,
        None => count.checked_sub(1)?,
    };
    seats.get(next)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockKey {
    Raise,
    Lower,
    Previous,
    Next,
}

/// What an unmodified key asks of the dock. Lowered, only `c` is taken. Escape is not here: an
/// open dropdown or dialog takes it first.
pub fn dock_key(key: &str, raised: bool) -> Option<DockKey> {
    match (key, raised) {
        ("c", false) => Some(DockKey::Raise),
        ("c", true) => Some(DockKey::Lower),
        ("up" | "left", true) => Some(DockKey::Previous),
        ("down" | "right", true) => Some(DockKey::Next),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seats(ids: &[&str]) -> Vec<Seat> {
        ids.iter()
            .map(|id| Seat {
                room: "/room".into(),
                job_id: (*id).into(),
            })
            .collect()
    }

    #[test]
    fn dragging_sizes_the_dock_within_its_limits() {
        let mut dock = ChairDock::default();
        assert_eq!(dock.share(), None);
        assert!(dock.drag_to(300.0, 100.0, 500.0));
        assert_eq!(dock.share(), Some(0.6));
        assert!(!dock.drag_to(300.0, 100.0, 500.0));
        dock.drag_to(0.0, 100.0, 500.0);
        assert_eq!(dock.share(), Some(MAX_SHARE));
        dock.drag_to(590.0, 100.0, 500.0);
        assert_eq!(dock.share(), Some(MIN_SHARE));
        assert!(!dock.drag_to(300.0, 100.0, 0.0));
    }

    #[test]
    fn raising_returns_to_the_last_conversation_while_it_is_seated() {
        let mut dock = ChairDock::default();
        let all = seats(&["a", "b"]);
        assert_eq!(dock.pick(&all), Some(&all[0]));
        assert_eq!(dock.pick(&[]), None);
        dock.remember(Path::new("/room"), "b");
        assert_eq!(dock.pick(&all), Some(&all[1]));
        assert_eq!(dock.pick(&all[..1]), Some(&all[0]));
        // The same job id in another room is another conversation.
        dock.remember(Path::new("/other"), "b");
        assert_eq!(dock.pick(&all), Some(&all[0]));
    }

    #[test]
    fn the_arrows_walk_the_rail_and_wrap() {
        let all = seats(&["a", "b", "c"]);
        let room = Path::new("/room");
        let id = |seat: Option<&Seat>| seat.map(|seat| seat.job_id.clone());
        assert_eq!(id(step(&all, (room, "a"), true)), Some("b".into()));
        assert_eq!(id(step(&all, (room, "c"), true)), Some("a".into()));
        assert_eq!(id(step(&all, (room, "a"), false)), Some("c".into()));
        assert_eq!(id(step(&all, (room, "gone"), true)), Some("a".into()));
        assert_eq!(id(step(&all, (room, "gone"), false)), Some("c".into()));
        assert_eq!(step(&[], (room, "a"), true), None);
        assert_eq!(step(&[], (room, "a"), false), None);
    }

    #[test]
    fn only_c_is_taken_while_the_dock_is_down() {
        assert_eq!(dock_key("c", false), Some(DockKey::Raise));
        assert_eq!(dock_key("down", false), None);
        assert_eq!(dock_key("c", true), Some(DockKey::Lower));
        assert_eq!(dock_key("up", true), Some(DockKey::Previous));
        assert_eq!(dock_key("right", true), Some(DockKey::Next));
        assert_eq!(dock_key("x", true), None);
    }
}

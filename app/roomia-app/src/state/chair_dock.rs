//! The raised chairs dock of the Leader tab: how tall it is, which chair it opens with and how
//! the keyboard moves through the rail. Pure state, no GPUI. Which conversation is open belongs
//! to the chat controller; a conversation is named by room and job id, never by chair number,
//! because another job can take the chair.

use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
};

use super::chat::ChatState;

/// Conversations whose view is remembered after they close; the oldest goes first.
const VIEWS_KEPT: usize = 16;

/// How a conversation was left, so that opening it again shows the same place.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeptView {
    pub expanded: HashSet<String>,
    /// Pixels from the top; used only when `follow` is false.
    pub scroll: f32,
    pub follow: bool,
    pub new_messages: bool,
    /// The newest row then, to tell whether something arrived since.
    pub last_row: Option<String>,
}

impl KeptView {
    /// How a conversation is left. `earlier` is the window of earlier pages shown over `live`,
    /// which takes the fold toggles while it is up. `scroll` counts pixels from the top.
    pub fn leave(live: &ChatState, earlier: Option<&ChatState>, scroll: f32) -> Self {
        Self {
            expanded: earlier.unwrap_or(live).expanded().clone(),
            scroll,
            // Earlier pages are not kept, so their scroll position means nothing later.
            follow: live.follow_tail || earlier.is_some(),
            new_messages: live.new_messages,
            last_row: live.last_row(),
        }
    }

    /// Puts the folds and the follow state on the new state of the same conversation.
    pub fn open(&self, state: &mut ChatState) {
        state.set_expanded(self.expanded.clone());
        state.follow_tail = self.follow;
    }

    /// Once the rows are there: the scroll position to go back to, `None` to follow the end.
    /// Rows drawn before the log was read may all fit, which looks like the end; that does not
    /// make the conversation follow it.
    pub fn place(&self, state: &mut ChatState) -> Option<f32> {
        if self.follow {
            return None;
        }
        state.follow_tail = false;
        state.scroll = self.scroll;
        state.new_messages = self.new_messages || state.last_row() != self.last_row;
        Some(self.scroll)
    }
}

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
    /// The views of closed conversations, oldest first.
    views: VecDeque<(Seat, KeptView)>,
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

    /// Keeps the view of a conversation that is closing.
    pub fn keep(&mut self, room: &Path, job_id: &str, view: KeptView) {
        self.views.retain(|(seat, _)| !seat.is((room, job_id)));
        if self.views.len() == VIEWS_KEPT {
            self.views.pop_front();
        }
        let seat = Seat {
            room: room.to_owned(),
            job_id: job_id.to_owned(),
        };
        self.views.push_back((seat, view));
    }

    pub fn kept(&self, room: &Path, job_id: &str) -> Option<&KeptView> {
        self.views
            .iter()
            .find(|(seat, _)| seat.is((room, job_id)))
            .map(|(_, view)| view)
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
    use crate::state::leader_chat::Earlier;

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

    fn state(job_id: &str) -> ChatState {
        ChatState::new("/room", job_id, "chairs")
    }

    #[test]
    fn a_conversation_comes_back_as_it_was_left() {
        let mut dock = ChairDock::default();
        let room = Path::new("/room");
        let mut live = state("a");
        live.toggle("fold");
        live.set_scroll(120.0, false);
        dock.keep(room, "a", KeptView::leave(&live, None, 120.0));
        dock.keep(room, "b", KeptView::leave(&state("b"), None, 0.0));

        let view = dock.kept(room, "a").unwrap().clone();
        let mut back = state("a");
        view.open(&mut back);
        assert!(back.is_expanded("fold") && !back.follow_tail);
        // Rows that all fit before the log was read must not lose the place.
        back.set_scroll(0.0, true);
        assert_eq!(view.place(&mut back), Some(120.0));
        assert!(!back.follow_tail && !back.new_messages);
        assert_eq!(back.scroll, 120.0);
    }

    #[test]
    fn folds_toggled_among_earlier_pages_are_kept() {
        let mut live = state("a");
        live.set_scroll(40.0, false);
        let mut earlier = live.prepend(Earlier {
            items: Vec::new(),
            before: 0,
        });
        earlier.toggle("old");
        let view = KeptView::leave(&live, Some(&earlier), 40.0);
        assert!(view.expanded.contains("old") && view.follow);
        assert_eq!(view.place(&mut state("a")), None);
    }

    #[test]
    fn a_replacement_job_inherits_nothing() {
        let mut dock = ChairDock::default();
        let room = Path::new("/room");
        let mut live = state("former");
        live.toggle("fold");
        dock.keep(room, "former", KeptView::leave(&live, None, 9.0));
        dock.remember(room, "former");
        assert_eq!(dock.kept(room, "replacement"), None);
        let all = seats(&["other", "replacement"]);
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

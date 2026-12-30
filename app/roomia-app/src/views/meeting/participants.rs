//! The participant cards of the live meeting on screen, shown where the job chairs are.

use std::{cell::RefCell, collections::HashSet, path::Path, sync::Arc};

use chrono::{DateTime, Utc};
use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    PathBuilder, StatefulInteractiveElement, Styled, canvas, div, point, prelude::FluentBuilder,
    px,
};
use roomia_core::meeting::{
    Meeting, Speaker, Status,
    events::{Event, EventKind, FinishAction, HandAction},
    hands::{Hand, HandState},
    rounds::Phase,
};
use roomia_i18n::t;

use super::{
    super::super::{
        RoomiaApp, hsla,
        widgets::{Icon, agent_icon, button, card, card_head, icon, wrapped_tip},
    },
    Composers, participant,
};
use crate::{state::icon_style, theme::Color};

const CARD_MIN_WIDTH: f32 = 182.0;
const MAX_PARTICIPANT_CACHE_ENTRIES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Activity {
    Typing,
    Listening,
    Thinking,
    Researching,
    Speaking,
    Waiting,
}

impl Activity {
    fn label(self) -> &'static str {
        match self {
            Self::Typing => t("meeting.activity_typing", "typing"),
            Self::Listening => t("meeting.activity_listening", "listening"),
            Self::Thinking => t("meeting.activity_thinking", "thinking"),
            Self::Researching => t("meeting.activity_researching", "researching"),
            Self::Speaking => t("meeting.activity_speaking", "speaking"),
            Self::Waiting => t("meeting.activity_waiting", "waiting"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EventSig {
    sequence: u64,
    id: String,
}

impl EventSig {
    fn of(event: &Event) -> Self {
        Self {
            sequence: event.sequence,
            id: event.id.clone(),
        }
    }

    fn matches(&self, event: &Event) -> bool {
        self.sequence == event.sequence && self.id == event.id
    }
}

/// Shared single-pass summary of a meeting's events for every participant card, cached across
/// renders and updated incrementally on append-only event growth.
#[derive(Clone, Debug)]
struct ParticipantSnapshot {
    id: String,
    created: DateTime<Utc>,
    status: Status,
    round: u32,
    max_round_seen: u32,
    event_count: usize,
    first_event: Option<EventSig>,
    last_event: Option<EventSig>,
    opened: bool,
    spoken: Vec<u8>,
    finish: Option<Phase>,
    hands: Vec<Hand>,
    pending_checks: HashSet<String>,
    orphan_check_results: HashSet<String>,
    pending_priority: bool,
    last_speaker: Option<Speaker>,
}

impl ParticipantSnapshot {
    fn build(meeting: &Meeting) -> (Self, usize) {
        let events = meeting.events();
        let mut snapshot = Self {
            id: meeting.id().to_owned(),
            created: meeting.created(),
            status: meeting.status(),
            round: meeting.round(),
            max_round_seen: 0,
            event_count: events.len(),
            first_event: events.first().map(EventSig::of),
            last_event: events.last().map(EventSig::of),
            opened: false,
            spoken: Vec::new(),
            finish: None,
            hands: Vec::new(),
            pending_checks: HashSet::new(),
            orphan_check_results: HashSet::new(),
            pending_priority: false,
            last_speaker: None,
        };
        for event in events {
            snapshot.apply_event(event, snapshot.round);
        }
        (snapshot, events.len())
    }

    fn same_identity(&self, meeting: &Meeting) -> bool {
        self.id == meeting.id() && self.created == meeting.created()
    }

    fn exact_match(&self, meeting: &Meeting) -> bool {
        let events = meeting.events();
        self.round == meeting.round()
            && self.event_count == events.len()
            && sig_matches(&self.first_event, events.first())
            && sig_matches(&self.last_event, events.last())
    }

    fn can_extend(&self, meeting: &Meeting) -> bool {
        let events = meeting.events();
        if events.len() < self.event_count {
            return false;
        }
        if meeting.round() != self.round && meeting.round() <= self.max_round_seen {
            return false;
        }
        if self.event_count > 0 {
            let first_ok = self
                .first_event
                .as_ref()
                .zip(events.first())
                .is_some_and(|(sig, ev)| sig.matches(ev));
            let last_ok = self
                .last_event
                .as_ref()
                .zip(events.get(self.event_count - 1))
                .is_some_and(|(sig, ev)| sig.matches(ev));
            if !first_ok || !last_ok {
                return false;
            }
        }
        true
    }

    fn extend(&mut self, meeting: &Meeting) -> usize {
        let events = meeting.events();
        self.status = meeting.status();
        if meeting.round() != self.round {
            self.round = meeting.round();
            self.opened = false;
            self.spoken.clear();
            self.finish = None;
        }
        let delta = &events[self.event_count..];
        for event in delta {
            self.apply_event(event, self.round);
        }
        self.event_count = events.len();
        self.first_event = events.first().map(EventSig::of);
        self.last_event = events.last().map(EventSig::of);
        delta.len()
    }

    fn apply_event(&mut self, event: &Event, target_round: u32) {
        self.max_round_seen = self.max_round_seen.max(event.round);

        if event.round == target_round {
            match event.kind {
                EventKind::Speaker {
                    speaker: Speaker::Leader,
                    ..
                } => self.opened = true,
                EventKind::Speaker {
                    speaker: Speaker::Guest(seat),
                    ..
                }
                | EventKind::Skip { seat, .. } => {
                    if !self.spoken.contains(&seat) {
                        self.spoken.push(seat);
                    }
                    if self.finish == Some(Phase::Guest(seat)) {
                        self.finish = None;
                    }
                }
                EventKind::Finish { seat, action } => {
                    self.finish = match action {
                        FinishAction::Request => Some(Phase::FinishRequested(seat)),
                        FinishAction::Allow => Some(Phase::Guest(seat)),
                        FinishAction::Decline => None,
                    };
                }
                _ => {}
            }
        }

        apply_hand(&mut self.hands, &event.kind);

        match &event.kind {
            EventKind::CheckRequest { .. } => {
                if !self.orphan_check_results.remove(&event.id) {
                    self.pending_checks.insert(event.id.clone());
                }
            }
            EventKind::CheckResult { request_id, .. } => {
                if !self.pending_checks.remove(request_id) {
                    self.orphan_check_results.insert(request_id.clone());
                }
            }
            EventKind::Priority { .. } => {
                self.pending_priority = true;
            }
            EventKind::Speaker { speaker, .. } => {
                self.last_speaker = Some(*speaker);
                if *speaker == Speaker::Leader {
                    self.pending_priority = false;
                }
            }
            EventKind::Decision {
                speaker: Speaker::Leader,
                ..
            } => {
                self.pending_priority = false;
            }
            _ => {}
        }
    }

    fn phase(&self, meeting: &Meeting) -> Option<Phase> {
        if self.status != Status::Running {
            return None;
        }
        let turns_phase = if !self.opened {
            Phase::Opening
        } else if let Some(finish) = self.finish {
            finish
        } else {
            meeting
                .setup()
                .guests
                .iter()
                .find(|guest| !self.spoken.contains(&guest.seat))
                .map_or(Phase::Complete, |guest| Phase::Guest(guest.seat))
        };
        match turns_phase {
            Phase::Complete => Some(
                self.hands
                    .iter()
                    .find(|hand| hand.state == HandState::Admitted)
                    .map_or(Phase::Complete, |hand| Phase::Guest(hand.seat)),
            ),
            phase => Some(phase),
        }
    }

    fn has_pending_checks(&self) -> bool {
        !self.pending_checks.is_empty()
    }

    fn has_pending_priority(&self) -> bool {
        self.pending_priority
    }

    fn hand_reason(&self, seat: u8) -> Option<&str> {
        self.hands
            .iter()
            .find(|hand| hand.seat == seat)
            .map(|hand| hand.reason.as_str())
    }

    /// What an agent in the meeting is doing, looked up from this snapshot without scanning events.
    fn activity(&self, meeting: &Meeting, speaker: Speaker) -> Activity {
        let leader = speaker == Speaker::Leader;
        if self.has_pending_checks() {
            return if leader {
                Activity::Researching
            } else {
                Activity::Waiting
            };
        }
        let phase = self.phase(meeting);
        let reviewing = phase == Some(Phase::Complete)
            && self
                .hands
                .iter()
                .any(|hand| hand.state == HandState::Raised);
        if reviewing || self.has_pending_priority() {
            return if leader {
                Activity::Thinking
            } else {
                Activity::Waiting
            };
        }
        let next = match phase {
            Some(Phase::Opening | Phase::FinishRequested(_)) => leader,
            Some(Phase::Guest(seat)) => speaker == Speaker::Guest(seat),
            Some(Phase::Complete) | None => false,
        };
        if next {
            Activity::Thinking
        } else if self.last_speaker == Some(speaker) {
            Activity::Speaking
        } else {
            Activity::Waiting
        }
    }
}

fn sig_matches(sig: &Option<EventSig>, event: Option<&Event>) -> bool {
    match (sig, event) {
        (None, None) => true,
        (Some(sig), Some(event)) => sig.matches(event),
        _ => false,
    }
}

fn apply_hand(hands: &mut Vec<Hand>, kind: &EventKind) {
    match kind {
        EventKind::Hand {
            seat,
            action,
            reason,
        } => {
            let held = hands
                .iter()
                .position(|hand| hand.seat == *seat)
                .map(|index| hands.remove(index));
            let state = match action {
                HandAction::Raise => HandState::Raised,
                HandAction::Admit => HandState::Admitted,
                HandAction::Defer => HandState::Deferred,
                HandAction::Decline | HandAction::Withdraw => return,
            };
            let reason = match held {
                _ if *action == HandAction::Raise => reason.clone(),
                Some(hand) => hand.reason,
                None => return,
            };
            hands.push(Hand {
                seat: *seat,
                reason,
                state,
            });
        }
        EventKind::Speaker {
            speaker: Speaker::Guest(seat),
            ..
        }
        | EventKind::Skip { seat, .. } => {
            hands.retain(|hand| hand.seat != *seat || hand.state != HandState::Admitted);
        }
        _ => {}
    }
}

#[derive(Default)]
struct ParticipantCache {
    entries: Vec<Arc<ParticipantSnapshot>>,
}

impl ParticipantCache {
    fn get_or_update(&mut self, meeting: &Meeting) -> (Arc<ParticipantSnapshot>, usize) {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|entry| entry.same_identity(meeting))
        {
            let mut entry = self.entries.remove(pos);
            let scanned = if entry.exact_match(meeting) {
                if entry.status != meeting.status() {
                    Arc::make_mut(&mut entry).status = meeting.status();
                }
                0
            } else if entry.can_extend(meeting) {
                Arc::make_mut(&mut entry).extend(meeting)
            } else {
                let (rebuilt, scanned) = ParticipantSnapshot::build(meeting);
                entry = Arc::new(rebuilt);
                scanned
            };
            let snapshot = Arc::clone(&entry);
            self.entries.push(entry);
            return (snapshot, scanned);
        }
        let (rebuilt, scanned) = ParticipantSnapshot::build(meeting);
        let entry = Arc::new(rebuilt);
        if self.entries.len() >= MAX_PARTICIPANT_CACHE_ENTRIES {
            self.entries.remove(0);
        }
        let snapshot = Arc::clone(&entry);
        self.entries.push(entry);
        (snapshot, scanned)
    }
}

thread_local! {
    static PARTICIPANT_CACHE: RefCell<ParticipantCache> = RefCell::new(ParticipantCache::default());
}

fn snapshot(meeting: &Meeting) -> Arc<ParticipantSnapshot> {
    PARTICIPANT_CACHE.with(|cache| cache.borrow_mut().get_or_update(meeting).0)
}

impl RoomiaApp {
    /// The cards of the running meeting that the Planning view of `room` shows, if it shows one.
    pub(in crate::views) fn meeting_participants(
        &self,
        room: &Path,
        tint: Color,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if !self.shows_planning(room) {
            return None;
        }
        let meeting = self.meetings.tab(room)?.selected_meeting()?;
        if meeting.status() != Status::Running {
            return None;
        }
        let theme = &self.theme;
        let snapshot = snapshot(meeting);
        let joined = meeting.person_joined();
        let guests = meeting.setup().guests.iter();
        let speakers = std::iter::once(Speaker::Leader)
            .chain(guests.map(|guest| Speaker::Guest(guest.seat)))
            .chain(joined.then_some(Speaker::Person));
        let cards = speakers
            .enumerate()
            .map(|(index, speaker)| {
                self.participant_card(room, meeting, &snapshot, index, speaker, cx)
            })
            .collect::<Vec<_>>();

        let key = (room.to_owned(), meeting.id().to_owned());
        let label = if joined {
            t("meeting.participants_leave", "Leave seat")
        } else {
            t("meeting.participants_join", "Join meeting")
        };
        let seat = button(theme, "meeting-seat", label, false).on_click(cx.listener(
            move |this, _, _, cx| {
                this.seat_person(&key, !joined, cx);
            },
        ));
        let head = card_head(
            theme,
            t("meeting.participants", "Participants"),
            t(
                "meeting.participants_hint",
                "Choose a role to read its instructions",
            ),
        )
        .child(seat);
        let body = div()
            .id("meeting-participants")
            .w_full()
            .min_w_0()
            .flex()
            .gap(px(10.))
            .overflow_x_scroll()
            .children(cards);
        Some(card(theme, tint, head, body).flex_none())
    }

    fn participant_card(
        &self,
        room: &Path,
        meeting: &Meeting,
        snapshot: &ParticipantSnapshot,
        index: usize,
        speaker: Speaker,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let person = participant(meeting, speaker);
        let seat = person.as_ref().and_then(|p| p.seat);
        let badge = match seat {
            Some(seat) => {
                let program = self
                    .meetings
                    .catalog(room)
                    .and_then(|catalog| catalog.find(&seat.account, seat.model.as_deref()))
                    .map_or(seat.account.as_str(), |entry| entry.program.as_str());
                agent_icon(
                    icon_style::icon(theme, &seat.account, program),
                    19.,
                    theme.tint(program),
                )
                .into_any_element()
            }
            None => icon(Icon::Person, 19., c.highlight).into_any_element(),
        };
        let name = person
            .as_ref()
            .map_or(t("leader_chat.you", "You"), |p| p.name);
        let role = person
            .as_ref()
            .map_or(t("meeting.participants_person_role", "Participant"), |p| {
                p.role
            });
        let doing = if speaker == Speaker::Person {
            let key = (room.to_owned(), meeting.id().to_owned());
            let typing = cx.try_global::<Composers>().is_some_and(|composers| {
                composers
                    .0
                    .get(&key)
                    .is_some_and(|composer| !composer.input.text().is_empty())
            });
            if typing {
                Activity::Typing
            } else {
                Activity::Listening
            }
        } else {
            snapshot.activity(meeting, speaker)
        };
        let runs_on = match seat {
            Some(seat) => {
                let model = seat
                    .model
                    .as_deref()
                    .unwrap_or(t("meeting.setup_default_model", "Default"));
                let effort = seat
                    .effort
                    .map_or(t("meeting.setup_default_effort", "Default"), |e| e.name());
                t("meeting.chat_model", "{model} · {effort} effort")
                    .replace("{model}", model)
                    .replace("{effort}", effort)
            }
            None => t("meeting.chat_priority", "Priority").to_owned(),
        };
        let reason = match speaker {
            Speaker::Guest(n) => snapshot.hand_reason(n).map(str::to_owned),
            _ => None,
        };
        let color = match doing {
            Activity::Speaking => c.teal,
            Activity::Waiting => c.muted,
            _ => c.blue,
        };
        // The person has no instructions to open.
        let target = person
            .is_some()
            .then(|| (room.to_owned(), meeting.id().to_owned(), speaker));
        div()
            .id(("meeting-participant", index))
            .flex_1()
            .min_w(px(CARD_MIN_WIDTH))
            .flex()
            .flex_col()
            .gap(px(4.))
            .px(px(14.))
            .py(px(10.))
            .rounded(px(9.))
            .bg(hsla(c.raised))
            .border_1()
            .border_color(hsla(c.line))
            .whitespace_nowrap()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .min_w_0()
                    .child(badge)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::BOLD)
                            .text_color(hsla(c.text))
                            .child(name.to_owned()),
                    )
                    .when(reason.is_some(), |el| el.child(raised_hand(c.warn))),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(13.))
                    .text_color(hsla(c.cyan))
                    .child(role.to_owned()),
            )
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .min_w_0()
                    .text_size(px(11.5))
                    .child(
                        div()
                            .flex_none()
                            .text_color(hsla(color))
                            .child(doing.label()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(c.faint))
                            .child(runs_on),
                    ),
            )
            .when_some(reason, |el, reason| {
                el.tooltip(wrapped_tip(
                    t("meeting.participants_hand", "Hand raised: {reason}")
                        .replace("{reason}", &reason)
                        .into(),
                    theme.clone(),
                    self.fonts.ui.clone(),
                    theme.sizes.chair_tooltip_width,
                ))
            })
            .when_some(target, |el, target| {
                el.cursor_pointer()
                    .hover(|style| style.bg(hsla(c.hover)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.meetings.role = Some(target.clone());
                        cx.notify();
                    }))
            })
            .into_any_element()
    }
}

/// The mockup's raised hand, drawn on its 24 unit grid.
fn raised_hand(color: Color) -> impl IntoElement {
    let size = 16.0;
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let unit = size / 24.;
            let o = |x: f32, y: f32| bounds.origin + point(px(x * unit), px(y * unit));
            let mut p = PathBuilder::stroke(px(1.7 * unit));
            // Four fingers, then the palm and the thumb.
            for (x, top, bottom) in [(6., 5., 13.), (9., 3., 11.), (12., 4., 11.), (15., 6., 11.)] {
                p.move_to(o(x, bottom));
                p.line_to(o(x, top));
                p.curve_to(o(x + 3., top), o(x + 1.5, top - 2.));
                p.line_to(o(x + 3., bottom));
            }
            p.move_to(o(18., 11.));
            p.line_to(o(18., 14.));
            p.curve_to(o(12., 22.), o(18., 22.));
            p.curve_to(o(6., 19.), o(8., 22.));
            p.line_to(o(2., 13.));
            p.curve_to(o(4., 11.), o(2., 11.));
            p.line_to(o(6., 13.));
            if let Ok(path) = p.build() {
                window.paint_path(path, hsla(color));
            }
        },
    )
    .size(px(size))
    .flex_none()
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use roomia_core::meeting::{Actor, Guest, NewTurn, Seat, Setup, TurnKind, hands::HandDecision};

    use super::*;

    fn seat(account: &str) -> Seat {
        Seat {
            account: account.into(),
            model: None,
            effort: None,
        }
    }

    fn guest(number: u8) -> Guest {
        Guest {
            seat: number,
            runs_on: seat("codex"),
            role: format!("Role {number}"),
            instructions: String::new(),
            can_edit: false,
        }
    }

    fn say(meeting: &mut Meeting, id: &str, speaker: Speaker, at: DateTime<Utc>) {
        meeting
            .speak(
                id,
                NewTurn {
                    speaker,
                    kind: TurnKind::Message,
                    text: format!("Message {id}"),
                    job: None,
                    edited: false,
                },
                at,
            )
            .unwrap();
    }

    /// Reference calculation directly calling `Meeting`'s uncached methods for test verification.
    fn reference_activity(meeting: &Meeting, speaker: Speaker) -> Activity {
        let leader = speaker == Speaker::Leader;
        let phase = meeting.phase();
        if meeting.has_pending_checks() {
            return if leader {
                Activity::Researching
            } else {
                Activity::Waiting
            };
        }
        let reviewing = phase == Some(Phase::Complete)
            && meeting
                .hands()
                .iter()
                .any(|hand| hand.state == HandState::Raised);
        if reviewing || meeting.has_pending_priority() {
            return if leader {
                Activity::Thinking
            } else {
                Activity::Waiting
            };
        }
        let next = match phase {
            Some(Phase::Opening | Phase::FinishRequested(_)) => leader,
            Some(Phase::Guest(seat)) => speaker == Speaker::Guest(seat),
            Some(Phase::Complete) | None => false,
        };
        let last = meeting
            .events()
            .iter()
            .rev()
            .find_map(|event| match event.kind {
                EventKind::Speaker { speaker, .. } => Some(speaker),
                _ => None,
            });
        if next {
            Activity::Thinking
        } else if last == Some(speaker) {
            Activity::Speaking
        } else {
            Activity::Waiting
        }
    }

    fn assert_matches_meeting(snapshot: &ParticipantSnapshot, meeting: &Meeting) {
        assert_eq!(snapshot.phase(meeting), meeting.phase());
        assert_eq!(snapshot.has_pending_checks(), meeting.has_pending_checks());
        assert_eq!(
            snapshot.has_pending_priority(),
            meeting.has_pending_priority()
        );
        let hands = meeting.hands();
        for seat in 1..=3u8 {
            let expected = hands
                .iter()
                .find(|hand| hand.seat == seat)
                .map(|hand| hand.reason.as_str());
            assert_eq!(snapshot.hand_reason(seat), expected);
        }
        for speaker in [
            Speaker::Leader,
            Speaker::Guest(1),
            Speaker::Guest(2),
            Speaker::Guest(3),
        ] {
            assert_eq!(
                snapshot.activity(meeting, speaker),
                reference_activity(meeting, speaker),
                "mismatch for {speaker:?}"
            );
        }
    }

    #[test]
    fn long_meeting_snapshot_matches_core_and_avoids_rebuilding_per_participant() {
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path();
        let base_time = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let created = Meeting::create(room, "Scale", "Participants", base_time).unwrap();
        let id = created.id().to_owned();

        let (meeting, ()) = Meeting::update(room, &id, base_time, |m| {
            m.set_leader(seat("claude"))?;
            m.set_setup(Setup {
                guests: vec![guest(1), guest(2), guest(3)],
                ..Setup::default()
            })?;
            m.start(Actor::Person, base_time)?;

            let mut t = base_time;
            for round in 1..=650u32 {
                if round > 1 {
                    m.open_round(Actor::Leader, round, t)?;
                }
                t += TimeDelta::seconds(1);
                say(m, &format!("r{round}-l"), Speaker::Leader, t);
                if round % 50 == 0 {
                    t += TimeDelta::seconds(1);
                    m.record_priority_input(
                        Actor::Person,
                        &format!("r{round}-p"),
                        "Check invariants",
                        t,
                    )?;
                    t += TimeDelta::seconds(1);
                    say(m, &format!("r{round}-l2"), Speaker::Leader, t);
                }
                t += TimeDelta::seconds(1);
                say(m, &format!("r{round}-g1"), Speaker::Guest(1), t);
                if round % 40 == 0 {
                    t += TimeDelta::seconds(1);
                    let req = format!("r{round}-chk");
                    m.request_check(&req, 1, "cargo check", t)?;
                    t += TimeDelta::seconds(1);
                    m.record_check_result(
                        Actor::Leader,
                        &format!("r{round}-res"),
                        &req,
                        "ok",
                        Some(0),
                        t,
                    )?;
                }
                t += TimeDelta::seconds(1);
                if round % 30 == 0 {
                    m.skip_guest(&format!("r{round}-skip2"), 2, "Timed out", t)?;
                } else {
                    say(m, &format!("r{round}-g2"), Speaker::Guest(2), t);
                }
                t += TimeDelta::seconds(1);
                say(m, &format!("r{round}-g3"), Speaker::Guest(3), t);
                if round % 25 == 0 {
                    t += TimeDelta::seconds(1);
                    m.raise_hand(&format!("r{round}-h1"), 1, "Follow-up", t)?;
                    t += TimeDelta::seconds(1);
                    let action = if round % 50 == 0 {
                        HandAction::Admit
                    } else {
                        HandAction::Decline
                    };
                    m.decide_hands(
                        Actor::Leader,
                        &format!("r{round}-hd"),
                        &[HandDecision {
                            seat: 1,
                            action,
                            note: String::new(),
                        }],
                        t,
                    )?;
                    if action == HandAction::Admit {
                        t += TimeDelta::seconds(1);
                        say(m, &format!("r{round}-g1-extra"), Speaker::Guest(1), t);
                    }
                }
            }
            // Leave a deferred hand from the last round so historical hand state persists.
            t += TimeDelta::seconds(1);
            m.raise_hand("deferred-g2", 2, "Carry to next round", t)?;
            m.decide_hands(
                Actor::Leader,
                "defer-g2",
                &[HandDecision {
                    seat: 2,
                    action: HandAction::Defer,
                    note: String::new(),
                }],
                t,
            )?;
            Ok(())
        })
        .unwrap();

        assert!(meeting.events().len() >= 2_700);

        // Single pass builds the shared snapshot for all participants once.
        let mut cache = ParticipantCache::default();
        let (snap, scanned) = cache.get_or_update(&meeting);
        assert_eq!(scanned, meeting.events().len());
        assert_matches_meeting(&snap, &meeting);
        assert_eq!(snap.hand_reason(2), Some("Carry to next round"));

        // Re-rendering without changes scans zero events.
        let (snap_again, scanned_again) = cache.get_or_update(&meeting);
        assert_eq!(scanned_again, 0);
        assert_matches_meeting(&snap_again, &meeting);

        // Open a new round and exercise incremental updates across checks, priority, finish, hands.
        let mut t = base_time + TimeDelta::seconds(20_000);
        let (m2, ()) = Meeting::update(room, &id, t, |m| {
            m.open_round(Actor::Leader, 651, t)?;
            Ok(())
        })
        .unwrap();
        let (snap2, scanned2) = cache.get_or_update(&m2);
        assert_eq!(scanned2, 0);
        assert_eq!(snap2.activity(&m2, Speaker::Leader), Activity::Thinking);
        assert_matches_meeting(&snap2, &m2);

        // Leader opens round 651 and guest 1 requests a check (Leader -> Researching).
        t += TimeDelta::seconds(1);
        let (m3, ()) = Meeting::update(room, &id, t, |m| {
            say(m, "r651-l", Speaker::Leader, t);
            m.request_check("r651-chk", 1, "git status", t)?;
            Ok(())
        })
        .unwrap();
        let (snap3, scanned3) = cache.get_or_update(&m3);
        assert_eq!(scanned3, 2);
        assert_eq!(snap3.activity(&m3, Speaker::Leader), Activity::Researching);
        assert_eq!(snap3.activity(&m3, Speaker::Guest(1)), Activity::Waiting);
        assert_matches_meeting(&snap3, &m3);

        // Leader answers check and person sends priority input (Leader -> Thinking).
        t += TimeDelta::seconds(1);
        let (m4, ()) = Meeting::update(room, &id, t, |m| {
            m.record_check_result(Actor::Leader, "r651-res", "r651-chk", "clean", Some(0), t)?;
            m.record_priority_input(Actor::Person, "r651-p", "Focus on latency", t)?;
            Ok(())
        })
        .unwrap();
        let (snap4, scanned4) = cache.get_or_update(&m4);
        assert_eq!(scanned4, 2);
        assert_eq!(snap4.activity(&m4, Speaker::Leader), Activity::Thinking);
        assert_matches_meeting(&snap4, &m4);

        // Leader addresses priority, guest 1 speaks and requests finish (Leader -> Thinking).
        t += TimeDelta::seconds(1);
        let (m5, ()) = Meeting::update(room, &id, t, |m| {
            say(m, "r651-l-ans", Speaker::Leader, t);
            say(m, "r651-g1", Speaker::Guest(1), t);
            m.request_finish("r651-g1-fin", 1, t)?;
            Ok(())
        })
        .unwrap();
        let (snap5, scanned5) = cache.get_or_update(&m5);
        assert_eq!(scanned5, 3);
        assert_eq!(snap5.phase(&m5), Some(Phase::FinishRequested(1)));
        assert_matches_meeting(&snap5, &m5);
    }
}

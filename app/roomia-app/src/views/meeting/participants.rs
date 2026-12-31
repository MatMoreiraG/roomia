//! The participant cards of the live meeting on screen, shown where the job chairs are.

use std::path::Path;

use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    PathBuilder, StatefulInteractiveElement, Styled, canvas, div, point, prelude::FluentBuilder,
    px,
};
use roomia_core::meeting::{
    Meeting, Speaker, Status,
    events::EventKind,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Activity {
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

/// Meeting state read once per render from [`Meeting`] and shared across every participant card.
pub(super) struct MeetingActivity {
    phase: Option<Phase>,
    pending_checks: bool,
    pending_priority: bool,
    reviewing: bool,
    last_speaker: Option<Speaker>,
    hands: Vec<Hand>,
}

impl MeetingActivity {
    pub(super) fn read(meeting: &Meeting) -> Self {
        let phase = meeting.phase();
        let hands = meeting.hands();
        let reviewing = phase == Some(Phase::Complete)
            && hands.iter().any(|hand| hand.state == HandState::Raised);
        let last_speaker = meeting
            .events()
            .iter()
            .rev()
            .find_map(|event| match event.kind {
                EventKind::Speaker { speaker, .. } => Some(speaker),
                _ => None,
            });
        Self {
            phase,
            pending_checks: meeting.has_pending_checks(),
            pending_priority: meeting.has_pending_priority(),
            reviewing,
            last_speaker,
            hands,
        }
    }

    pub(super) fn hand_reason(&self, seat: u8) -> Option<&str> {
        self.hands
            .iter()
            .find(|hand| hand.seat == seat)
            .map(|hand| hand.reason.as_str())
    }
}

/// What an agent in the meeting is doing, as far as the meeting's record tells.
pub(super) fn activity(state: &MeetingActivity, speaker: Speaker) -> Activity {
    let leader = speaker == Speaker::Leader;
    if state.pending_checks {
        return if leader {
            Activity::Researching
        } else {
            Activity::Waiting
        };
    }
    if state.reviewing || state.pending_priority {
        return if leader {
            Activity::Thinking
        } else {
            Activity::Waiting
        };
    }
    let next = match state.phase {
        Some(Phase::Opening | Phase::FinishRequested(_)) => leader,
        Some(Phase::Guest(seat)) => speaker == Speaker::Guest(seat),
        Some(Phase::Complete) | None => false,
    };
    if next {
        Activity::Thinking
    } else if state.last_speaker == Some(speaker) {
        Activity::Speaking
    } else {
        Activity::Waiting
    }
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
        let state = MeetingActivity::read(meeting);
        let joined = meeting.person_joined();
        let guests = meeting.setup().guests.iter();
        let speakers = std::iter::once(Speaker::Leader)
            .chain(guests.map(|guest| Speaker::Guest(guest.seat)))
            .chain(joined.then_some(Speaker::Person));
        let cards = speakers
            .enumerate()
            .map(|(index, speaker)| {
                self.participant_card(room, meeting, &state, index, speaker, cx)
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
        state: &MeetingActivity,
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
            activity(state, speaker)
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
            Speaker::Guest(n) => state.hand_reason(n).map(str::to_owned),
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

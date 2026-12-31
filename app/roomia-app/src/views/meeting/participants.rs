//! The participant cards of the meeting or setup on screen, shown where the job chairs are.

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, LineCap, LineJoin,
    ParentElement, PathBuilder, PathStyle, StatefulInteractiveElement, StrokeOptions, Styled,
    canvas, div, linear_color_stop, linear_gradient, point, prelude::FluentBuilder, px,
};
use roomia_core::{
    adapter::Effort,
    meeting::{
        Guest, Meeting, Seat, Speaker, Status,
        events::EventKind,
        hands::{Hand, HandState},
        rounds::Phase,
    },
    models::display_name,
};
use roomia_i18n::t;

use super::{
    super::super::{
        RoomiaApp, hsla,
        widgets::{Icon, agent_icon, icon, pressable, wrapped_tip},
    },
    Composers, participant,
};
use crate::{
    state::{
        icon_style,
        meeting::{ActiveView, SetupDraft},
    },
    theme::Color,
    views::motion::mix,
};

const CARD_MIN_WIDTH: f32 = 182.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Activity {
    Typing,
    Listening,
    Thinking,
    Researching,
    Speaking,
    Waiting,
    Working,
    /// The meeting has not started.
    Ready,
    /// The meeting is over.
    Ended,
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
            Self::Working => t("meeting.activity_working", "working"),
            Self::Ready => t("meeting.activity_ready", "ready"),
            Self::Ended => t("meeting.activity_ended", "ended"),
        }
    }
}

fn effort_name(effort: Effort) -> &'static str {
    match effort {
        Effort::Low => t("meeting.setup_effort_low", "Low"),
        Effort::Medium => t("meeting.setup_effort_medium", "Medium"),
        Effort::High => t("meeting.setup_effort_high", "High"),
        Effort::Xhigh => t("meeting.setup_effort_xhigh", "Xhigh"),
        Effort::Max => t("meeting.setup_effort_max", "Max"),
        Effort::Ultra => t("meeting.setup_effort_ultra", "Ultra"),
    }
}

/// Meeting state read once per render from [`Meeting`] and shared across every participant card.
pub(super) struct MeetingActivity {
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

/// What an agent in the meeting is doing, from measured records only: a pending check or
/// priority input, a raised hand after the last round, or the speaker of the latest turn.
/// Anything else is `Working`; the meeting's phase no longer implies a state.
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
    if state.last_speaker == Some(speaker) {
        Activity::Speaking
    } else {
        Activity::Working
    }
}

impl RoomiaApp {
    /// The cards of the meeting or setup that the Planning view of `room` shows, if it shows one.
    pub(in crate::views) fn meeting_participants(
        &self,
        room: &Path,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if !self.shows_planning(room) {
            return None;
        }
        // The seat button's meeting and whether the person holds the seat; only while running.
        let mut seat_button = None;
        let cards = match self.meetings.tab(room)?.active_view() {
            ActiveView::Overview => return None,
            ActiveView::Setup { draft, .. } => draft_cards(draft),
            // Only the live view has the role dialog.
            ActiveView::Live { meeting, .. } => {
                if meeting.status() == Status::Running {
                    let key = (room.to_owned(), meeting.id().to_owned());
                    seat_button = Some((key, meeting.person_joined()));
                }
                meeting_cards(room, meeting, true, cx)
            }
            ActiveView::Archive { meeting, .. } => meeting_cards(room, meeting, false, cx),
        };
        let theme = &self.theme;
        let c = &theme.colors;
        let count = cards.len();
        let opens_roles = cards.iter().any(|card| card.target.is_some());
        let cards = cards
            .into_iter()
            .enumerate()
            .map(|(index, card)| self.participant_card(room, index, card, cx))
            .collect::<Vec<_>>();

        let seat = seat_button.map(|(key, joined)| {
            let label = if joined {
                t("meeting.participants_leave", "Leave seat")
            } else {
                t("meeting.participants_join", "Join meeting")
            };
            pressable(
                div()
                    .id("meeting-seat")
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(5.))
                    .px(px(7.))
                    .py(px(5.))
                    .whitespace_nowrap()
                    .rounded(px(theme.radii.button))
                    .text_size(px(theme.sizes.text_small))
                    .text_color(hsla(c.blue)),
                theme,
                theme.radii.button,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.seat_person(&key, !joined, cx);
            }))
            .child(label)
        });
        let header = div()
            .flex_none()
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(5.))
            .min_h(px(43.))
            .text_size(px(theme.sizes.text))
            .child(header_chair(c.text))
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .child(t("meeting.participants", "Participants")),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(theme.sizes.text_small))
                    .text_color(hsla(c.muted))
                    .child(count.to_string()),
            )
            .child(div().flex_1().min_w_0())
            .when(opens_roles, |header| {
                header.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(theme.sizes.text_small))
                        .text_color(hsla(c.muted))
                        .child(t(
                            "meeting.participants_hint",
                            "Choose a role to read its instructions",
                        )),
                )
            })
            .children(seat);
        let body = div()
            .id("meeting-participants")
            .w_full()
            .min_w_0()
            .flex()
            .gap(px(10.))
            .pt(px(2.))
            .overflow_x_scroll()
            .children(cards);
        Some(
            div()
                .flex_none()
                .min_w_0()
                .flex()
                .flex_col()
                .border_t_1()
                .border_color(hsla(c.line))
                .child(header)
                .child(body),
        )
    }

    fn participant_card(
        &self,
        room: &Path,
        index: usize,
        card: Card<'_>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let lower = mix(c.raised, c.base, 0.4);
        let Card {
            speaker,
            name,
            role,
            seat,
            doing,
            reason,
            target,
        } = card;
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
        let runs_on = match seat {
            Some(seat) => {
                let model = seat.model.as_deref().map_or_else(
                    || t("meeting.setup_default_model", "Default").to_owned(),
                    display_name,
                );
                let effort = seat.effort.map_or_else(
                    || t("meeting.setup_default_effort", "Default").to_owned(),
                    |effort| effort_name(effort).to_owned(),
                );
                t("meeting.participants_model", "{model} · {effort}")
                    .replace("{model}", &model)
                    .replace("{effort}", &effort)
            }
            None if speaker == Speaker::Person => {
                t("meeting.chat_priority", "Priority").to_owned()
            }
            // A draft whose room has no leader yet.
            None => String::new(),
        };
        let color = match doing {
            Activity::Speaking => c.teal,
            Activity::Waiting => c.muted,
            _ => c.blue,
        };
        div()
            .id(("meeting-participant", index))
            .relative()
            .flex_1()
            .min_w(px(CARD_MIN_WIDTH))
            .flex()
            .flex_col()
            .gap(px(4.))
            .px(px(14.))
            .pt(px(12.))
            .pb(px(10.))
            .rounded(px(9.))
            .bg(linear_gradient(
                145.0,
                linear_color_stop(hsla(c.raised), 0.0),
                linear_color_stop(hsla(lower), 1.0),
            ))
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
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.ink))
                            .child(name.to_owned()),
                    )
                    .when(reason.is_some(), |el| el.child(raised_hand(c.warn))),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(13.))
                    .text_color(hsla(c.muted))
                    .child(role.to_owned()),
            )
            .child(
                div()
                    .flex()
                    .justify_between()
                    .gap(px(6.))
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
                            .text_color(hsla(c.muted))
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
                    .hover(|style| {
                        style
                            .bg(hsla(c.hover))
                            .border_color(hsla(c.accent_2))
                            .top(px(-2.))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.meetings.role = Some(target.clone());
                        cx.notify();
                    }))
            })
            .into_any_element()
    }
}

/// What one participant card shows, from a persisted meeting or a setup draft.
struct Card<'a> {
    speaker: Speaker,
    name: &'a str,
    role: &'a str,
    seat: Option<&'a Seat>,
    doing: Activity,
    /// Why the hand is raised; only while running.
    reason: Option<String>,
    /// The role dialog a click opens, where the view on screen has one.
    target: Option<(PathBuf, String, Speaker)>,
}

/// The leader, the guests and, when seated, the person.
fn speakers(guests: &[Guest], joined: bool) -> impl Iterator<Item = Speaker> + '_ {
    std::iter::once(Speaker::Leader)
        .chain(guests.iter().map(|guest| Speaker::Guest(guest.seat)))
        .chain(joined.then_some(Speaker::Person))
}

fn draft_cards(draft: &SetupDraft) -> Vec<Card<'_>> {
    speakers(&draft.guests, draft.include_person)
        .map(|speaker| {
            let (name, role, seat) = match speaker {
                Speaker::Leader => {
                    let role = t("meeting.setup_leader", "Leader");
                    let seat = draft.leader.as_ref();
                    (seat.map_or(role, |s| &s.account), role, seat)
                }
                Speaker::Guest(n) => match draft.guest(n) {
                    Some(guest) => (
                        guest.runs_on.account.as_str(),
                        guest.role.as_str(),
                        Some(&guest.runs_on),
                    ),
                    None => ("", "", None),
                },
                _ => (
                    t("leader_chat.you", "You"),
                    t("meeting.participants_person_role", "Participant"),
                    None,
                ),
            };
            Card {
                speaker,
                name,
                role,
                seat,
                doing: Activity::Ready,
                reason: None,
                target: None,
            }
        })
        .collect()
}

fn meeting_cards<'a>(
    room: &Path,
    meeting: &'a Meeting,
    opens_roles: bool,
    cx: &Context<RoomiaApp>,
) -> Vec<Card<'a>> {
    let state = MeetingActivity::read(meeting);
    // The status every card shows outside a run.
    let idle = match meeting.status() {
        Status::Draft | Status::Proposed => Some(Activity::Ready),
        Status::Running => None,
        Status::Concluded | Status::Archived => Some(Activity::Ended),
    };
    speakers(&meeting.setup().guests, meeting.person_joined())
        .map(|speaker| {
            let person = participant(meeting, speaker);
            let doing = idle.unwrap_or_else(|| {
                if speaker != Speaker::Person {
                    return activity(&state, speaker);
                }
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
            });
            let reason = match speaker {
                Speaker::Guest(n) if idle.is_none() => state.hand_reason(n).map(str::to_owned),
                _ => None,
            };
            // The person has no instructions to open.
            let target = (opens_roles && person.is_some())
                .then(|| (room.to_owned(), meeting.id().to_owned(), speaker));
            Card {
                speaker,
                name: person
                    .as_ref()
                    .map_or(t("leader_chat.you", "You"), |p| p.name),
                role: person
                    .as_ref()
                    .map_or(t("meeting.participants_person_role", "Participant"), |p| {
                        p.role
                    }),
                seat: person.as_ref().and_then(|p| p.seat),
                doing,
                reason,
                target,
            }
        })
        .collect()
}

/// The mockup's `chair` icon at the dock header's 17px (`design.js`, 24 unit box, stroke 1.7).
fn header_chair(color: Color) -> impl IntoElement {
    let size = 17.0;
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let unit = size / 24.;
            let o = |x: f32, y: f32| bounds.origin + point(px(x * unit), px(y * unit));
            let width = 1.7 * unit;
            let mut p =
                PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
                    line_width: width,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    miter_limit: 4.,
                }));
            p.move_to(o(6., 13.));
            p.line_to(o(6., 6.));
            p.curve_to(o(9., 3.), o(6., 3.));
            p.line_to(o(15., 3.));
            p.curve_to(o(18., 6.), o(18., 3.));
            p.line_to(o(18., 13.));
            p.move_to(o(5., 13.));
            p.line_to(o(19., 13.));
            let seat_radius = point(px(2. * unit), px(2. * unit));
            p.arc_to(seat_radius, px(0.), false, true, o(19., 17.));
            p.line_to(o(5., 17.));
            p.arc_to(seat_radius, px(0.), false, true, o(5., 13.));
            p.close();
            p.move_to(o(6., 17.));
            p.line_to(o(6., 21.));
            p.move_to(o(18., 17.));
            p.line_to(o(18., 21.));
            if let Ok(path) = p.build() {
                window.paint_path(path, hsla(color));
            }
        },
    )
    .size(px(size))
    .flex_none()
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

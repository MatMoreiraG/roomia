//! The discussion shared by running meetings and saved conversations. A running meeting adds the
//! person's priority message box under it.
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Local, Utc};
use gpui::{
    AnyElement, App, Context, Div, FocusHandle, FontWeight, Global, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ParentElement, RenderOnce, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px, relative,
};
use roomia_core::meeting::{
    Actor, Guest, Meeting, Seat, Speaker, Status, Turn, TurnKind,
    events::{EventKind, HandAction},
};
use roomia_i18n::t;

use super::super::{
    RoomiaApp, hsla,
    widgets::{Icon, button, chat, icon, modal_backdrop, modal_card, modal_title},
};
use crate::{
    state::{
        chat::ChatAuthor,
        line_input::{self, LineInput, Outcome},
    },
    theme::{Color, Theme},
};

// A child of this module, so `meeting/mod.rs` does not list it.
#[path = "participants.rs"]
mod participants;

/// The person's message box of one meeting.
struct Composer {
    input: LineInput,
    focus: FocusHandle,
    /// A message is being written to the meeting file; the draft is locked meanwhile.
    sending: bool,
    /// The event ID and text of the last attempt, so a retry is not recorded twice.
    attempt: Option<(String, String)>,
    error: Option<String>,
}

/// Message boxes by room and meeting ID, kept while the Planning view is closed.
#[derive(Default)]
struct Composers(HashMap<(PathBuf, String), Composer>);

impl Global for Composers {}

/// The draft text, with a cursor while its box has the keyboard.
#[derive(IntoElement)]
struct Draft {
    before: String,
    after: String,
    focus: FocusHandle,
    placeholder: &'static str,
    ink: Color,
    faint: Color,
}

impl RenderOnce for Draft {
    fn render(self, window: &mut Window, _: &mut App) -> impl IntoElement {
        let empty = self.before.is_empty() && self.after.is_empty();
        let (text, color) = if self.focus.is_focused(window) {
            (format!("{}▏{}", self.before, self.after), self.ink)
        } else if empty {
            (self.placeholder.to_owned(), self.faint)
        } else {
            (self.before + &self.after, self.ink)
        };
        div().min_w_0().text_color(hsla(color)).child(text)
    }
}

struct Message<'a> {
    round: u32,
    speaker: Speaker,
    at: DateTime<Utc>,
    text: &'a str,
    tag: Option<&'static str>,
}

impl<'a> From<&'a Turn> for Message<'a> {
    fn from(turn: &'a Turn) -> Self {
        Self {
            round: turn.round,
            speaker: turn.speaker,
            at: turn.at,
            text: &turn.text,
            tag: tag(turn.kind),
        }
    }
}

fn tag(kind: TurnKind) -> Option<&'static str> {
    Some(match kind {
        TurnKind::Message => return None,
        TurnKind::CheckRequest => t("meeting.chat_check", "Check requested"),
        TurnKind::CommandResult => t("meeting.chat_result", "Command result"),
        TurnKind::HandsReviewed => t("meeting.chat_hands", "Hands reviewed"),
        TurnKind::Decision => t("meeting.chat_decision", "Decision"),
    })
}

// speak records both a turn and an event. Keep each utterance once, including repeated
// identical messages, and interleave event-only input and checks with legacy turns.
fn discussion(meeting: &Meeting) -> Vec<Message<'_>> {
    let mut messages = Vec::new();
    let mut turns = meeting.turns();
    let mut admitted = HashSet::new();
    let mut priority = false;
    for event in meeting.events() {
        let (speaker, text, mut label) = match &event.kind {
            EventKind::Hand { seat, action, .. } => {
                if *action == HandAction::Admit {
                    admitted.insert(*seat);
                } else {
                    admitted.remove(seat);
                }
                continue;
            }
            EventKind::Skip { seat, .. } => {
                admitted.remove(seat);
                continue;
            }
            EventKind::Speaker { speaker, text } => {
                let extra = matches!(speaker, Speaker::Guest(n) if admitted.remove(n));
                (
                    *speaker,
                    text,
                    extra.then(|| t("meeting.chat_extra", "Extra turn")),
                )
            }
            EventKind::Priority { text } => {
                priority = true;
                (
                    Speaker::Person,
                    text,
                    Some(t("meeting.chat_priority", "Priority")),
                )
            }
            EventKind::CheckRequest { speaker, command } => {
                (*speaker, command, tag(TurnKind::CheckRequest))
            }
            EventKind::CheckResult { output, .. } => {
                (Speaker::Leader, output, tag(TurnKind::CommandResult))
            }
            EventKind::Decision { speaker, text } => (*speaker, text, tag(TurnKind::Decision)),
            _ => continue,
        };
        if priority
            && speaker == Speaker::Leader
            && matches!(
                event.kind,
                EventKind::Speaker { .. } | EventKind::Decision { .. }
            )
        {
            priority = false;
            label = label.or_else(|| Some(t("meeting.chat_noted", "Priority noted")));
        }
        let earlier = turns.iter().take_while(|turn| turn.at < event.at).count();
        messages.extend(turns[..earlier].iter().map(Message::from));
        turns = &turns[earlier..];
        if matches!(event.kind, EventKind::Speaker { .. })
            && let Some(index) = turns
                .iter()
                .take_while(|turn| turn.at == event.at)
                .position(|turn| {
                    turn.kind == TurnKind::Message
                        && turn.round == event.round
                        && turn.speaker == speaker
                        && turn.text == *text
                })
        {
            messages.extend(turns[..index].iter().map(Message::from));
            turns = &turns[index + 1..];
        }
        messages.push(Message {
            round: event.round,
            speaker,
            at: event.at,
            text,
            tag: label,
        });
    }
    messages.extend(turns.iter().map(Message::from));
    messages
}

#[derive(IntoElement)]
struct Column(Div);

impl RenderOnce for Column {
    fn render(self, window: &mut Window, _: &mut App) -> impl IntoElement {
        let width = (f32::from(window.viewport_size().width) * 0.62).clamp(660., 960.);
        self.0.w(relative(0.96)).max_w(px(width)).mx_auto()
    }
}

fn round_rule(theme: &Theme, round: u32) -> Div {
    let c = &theme.colors;
    div()
        .flex_none()
        .flex()
        .items_center()
        .mt(px(4.))
        .gap(px(10.))
        .text_color(hsla(c.highlight))
        .text_size(px(12.))
        .child(t("meeting.round", "Round {n}").replace("{n}", &round.to_string()))
        .child(div().flex_1().h(px(1.)).bg(hsla(c.line)))
}

struct Participant<'a> {
    name: &'a str,
    role: &'a str,
    seat: Option<&'a Seat>,
    guest: Option<&'a Guest>,
}

fn ensure_composer(key: &(PathBuf, String), cx: &mut Context<RoomiaApp>) {
    let exists = cx
        .try_global::<Composers>()
        .is_some_and(|composers| composers.0.contains_key(key));
    if !exists {
        let composer = Composer {
            input: LineInput::default(),
            focus: cx.focus_handle(),
            sending: false,
            attempt: None,
            error: None,
        };
        cx.default_global::<Composers>()
            .0
            .insert(key.clone(), composer);
    }
}

fn participant(meeting: &Meeting, speaker: Speaker) -> Option<Participant<'_>> {
    match speaker {
        Speaker::Leader => {
            let role = t("meeting.setup_leader", "Leader");
            Some(Participant {
                name: meeting.leader().map_or(role, |s| &s.account),
                role,
                seat: meeting.leader(),
                guest: None,
            })
        }
        Speaker::Guest(n) => {
            let guest = meeting.setup().guests.iter().find(|g| g.seat == n)?;
            Some(Participant {
                name: &guest.runs_on.account,
                role: &guest.role,
                seat: Some(&guest.runs_on),
                guest: Some(guest),
            })
        }
        _ => None,
    }
}

impl RoomiaApp {
    pub(super) fn planning_conversation(
        &self,
        room: &Path,
        meeting: &Meeting,
        title: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let c = &self.theme.colors;
        let mut column = div().flex().flex_col().gap(px(12.)).py(px(14.)).px(px(3.));
        let mut round = None;
        for (index, message) in discussion(meeting).into_iter().enumerate() {
            if round != Some(message.round) {
                round = Some(message.round);
                column = column.child(round_rule(&self.theme, message.round));
            }
            column = column.child(self.discussion_row(room, meeting, index, message, cx));
        }
        if meeting.round() > 0 && round != Some(meeting.round()) {
            column = column.child(round_rule(&self.theme, meeting.round()));
        }
        let mut pane = div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .min_h(px(36.))
                    .py(px(4.))
                    .border_b_1()
                    .border_color(hsla(c.line))
                    .text_color(hsla(c.text))
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(title.to_owned()),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!(
                        "discussion-{}-{}",
                        room.display(),
                        meeting.id()
                    )))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(Column(column)),
            );
        if meeting.status() == Status::Running {
            pane = pane.child(self.meeting_composer(room, meeting, cx));
        }
        if let Some((path, id, speaker)) = &self.meetings.role
            && path == room
            && id == meeting.id()
            && let Some(person) = participant(meeting, *speaker)
        {
            pane = pane.child(self.role_dialog(meeting, *speaker, person, cx));
        }
        pane.into_any_element()
    }

    fn meeting_composer(&self, room: &Path, meeting: &Meeting, cx: &mut Context<Self>) -> Column {
        let key = (room.to_owned(), meeting.id().to_owned());
        ensure_composer(&key, cx);
        let composer = &cx.global::<Composers>().0[&key];
        let (before, after) = composer.input.split();
        let blank = composer.input.text().trim().is_empty();
        let sending = composer.sending;
        let error = composer.error.clone();
        let focus = composer.focus.clone();
        let theme = &self.theme;
        let c = &theme.colors;
        let placeholder = if meeting.person_joined() {
            t("meeting.composer_placeholder", "Message the meeting…")
        } else {
            t("meeting.composer_join", "Send a message to join…")
        };
        let label = if sending {
            t("meeting.composer_sending", "Sending…")
        } else {
            t("meeting.composer_send", "Send")
        };
        let send_key = key.clone();
        let click_focus = focus.clone();
        let send = button(theme, "meeting-send", label, !blank && !sending).on_click(cx.listener(
            move |this, _, _, cx| {
                this.send_priority(&send_key, cx);
            },
        ));
        let field = div()
            .id("meeting-composer")
            .track_focus(&focus)
            .flex()
            .flex_col()
            .gap(px(6.))
            .my(px(8.))
            .p(px(10.))
            .bg(hsla(c.raised))
            .border_1()
            .border_color(hsla(c.line))
            .focus(|style| style.border_color(hsla(c.accent_2)))
            .rounded(px(9.))
            .cursor_text()
            .child(Draft {
                before,
                after,
                focus: focus.clone(),
                placeholder,
                ink: c.ink,
                faint: c.faint,
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.))
                    .child(icon(Icon::Person, 13., c.muted))
                    .child(t("leader_chat.you", "You"))
                    .child(
                        div()
                            .text_color(hsla(c.faint))
                            .child(t("meeting.chat_priority", "Priority")),
                    )
                    .child(div().flex_1())
                    .child(send),
            )
            .when_some(error, |el, error| {
                el.child(
                    div()
                        .text_size(px(12.))
                        .text_color(hsla(c.bad))
                        .child(error),
                )
            })
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                click_focus.focus(window, cx);
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                this.composer_key(&key, event, cx);
            }));
        Column(div().flex_none().child(field))
    }

    fn composer_key(
        &mut self,
        key: &(PathBuf, String),
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) {
        let m = &event.keystroke.modifiers;
        let name = event.keystroke.key.as_str();
        let paste = (m.control || m.platform) && name == "v";
        // Escape and the other shortcuts stay with the app.
        if name == "escape" || ((m.control || m.platform) && !paste) {
            return;
        }
        let pasted = paste
            .then(|| cx.read_from_clipboard().and_then(|item| item.text()))
            .flatten();
        cx.stop_propagation();
        let Some(composer) = cx.default_global::<Composers>().0.get_mut(key) else {
            return;
        };
        if composer.sending {
            return;
        }
        if paste {
            for ch in pasted.unwrap_or_default().chars() {
                let ch = match ch {
                    '\n' | '\r' | '\t' => ' ',
                    ch if ch.is_control() => continue,
                    ch => ch,
                };
                let mut buffer = [0u8; 4];
                let text = ch.encode_utf8(&mut buffer);
                composer.input.key(text, Some(text));
            }
        } else {
            let typed =
                line_input::typed(event.keystroke.key_char.as_deref(), m.control, m.platform);
            if composer.input.key(name, typed) == Outcome::Submit {
                self.send_priority(key, cx);
                return;
            }
        }
        cx.notify();
    }

    /// Writes the draft as a priority message. The draft is cleared only once it is saved.
    fn send_priority(&mut self, key: &(PathBuf, String), cx: &mut Context<Self>) {
        let Some(composer) = cx.default_global::<Composers>().0.get_mut(key) else {
            return;
        };
        let text = composer.input.text().trim().to_owned();
        if composer.sending || text.is_empty() {
            return;
        }
        let event = match &composer.attempt {
            Some((id, attempted)) if *attempted == text => id.clone(),
            _ => format!("priority-{}", Utc::now().timestamp_micros()),
        };
        composer.attempt = Some((event.clone(), text.clone()));
        composer.sending = true;
        composer.error = None;
        self.change_meeting(key, true, cx, move |meeting, now| {
            meeting.record_priority_input(Actor::Person, &event, &text, now)?;
            Ok(())
        });
    }

    /// Seats the person in the meeting, or unseats them.
    fn seat_person(&mut self, key: &(PathBuf, String), join: bool, cx: &mut Context<Self>) {
        ensure_composer(key, cx);
        self.change_meeting(key, false, cx, move |meeting, _| {
            if join {
                meeting.join_person(Actor::Person)?;
            } else {
                meeting.leave_person(Actor::Person)?;
            }
            Ok(())
        });
    }

    /// Saves `change` in the background, so the meeting goes on meanwhile. A failure shows in the
    /// message box. `sends_draft` says the change is the draft's message.
    fn change_meeting(
        &mut self,
        key: &(PathBuf, String),
        sends_draft: bool,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Meeting, DateTime<Utc>) -> anyhow::Result<()> + Send + 'static,
    ) {
        let key = key.clone();
        let (room, id) = key.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let now = Utc::now();
                    Meeting::update(&room, &id, now, |meeting| change(meeting, now))
                        .map(drop)
                        .map_err(|error| format!("{error:#}"))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let saved = result.is_ok();
                if let Some(composer) = cx.default_global::<Composers>().0.get_mut(&key) {
                    if sends_draft {
                        composer.sending = false;
                        if saved {
                            composer.input = LineInput::default();
                            composer.attempt = None;
                        }
                    }
                    composer.error = result.err();
                }
                if saved {
                    this.refresh_planning(&key.0, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn discussion_row(
        &self,
        room: &Path,
        meeting: &Meeting,
        index: usize,
        message: Message<'_>,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let speaker = message.speaker;
        let author = match speaker {
            Speaker::Person => ChatAuthor::You,
            Speaker::Roomia => ChatAuthor::Roomia,
            Speaker::Leader => ChatAuthor::Leader,
            Speaker::Guest(_) => ChatAuthor::Agent,
        };
        let person = participant(meeting, speaker);
        let agent = person.as_ref().and_then(|p| p.seat).map(|seat| {
            let program = self
                .meetings
                .catalog(room)
                .and_then(|catalog| catalog.find(&seat.account, seat.model.as_deref()))
                .map_or(seat.account.as_str(), |entry| entry.program.as_str());
            (seat.account.as_str(), program)
        });
        let badge = if speaker == Speaker::Person {
            div()
                .flex_none()
                .size(px(29.))
                .flex()
                .items_center()
                .justify_center()
                .bg(hsla(c.wash))
                .rounded_full()
                .child(icon(Icon::Person, 21., c.highlight))
                .into_any_element()
        } else {
            chat::avatar(theme, author, agent, 29., 21.)
        };
        let mut sender = div()
            .flex()
            .items_center()
            .flex_wrap()
            .min_h(px(25.))
            .gap(px(9.))
            .text_size(px(14.))
            .text_color(hsla(c.text));
        let name = div().font_weight(FontWeight::BOLD);
        if let Some(person) = person {
            let target = (room.to_owned(), meeting.id().to_owned(), speaker);
            sender = sender.child(
                div()
                    .id(("meeting-role", index))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(9.))
                    .cursor_pointer()
                    .hover(|style| style.underline())
                    .child(name.child(person.name.to_owned()))
                    .child(
                        div()
                            .py(px(2.))
                            .text_color(hsla(c.cyan))
                            .text_size(px(12.))
                            .child(person.role.to_owned()),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.meetings.role = Some(target.clone());
                        cx.notify();
                    })),
            );
        } else {
            let label = match speaker {
                Speaker::Person => t("leader_chat.you", "You").to_owned(),
                Speaker::Guest(n) => t("meeting.setup_guest_default_role", "Guest {n}")
                    .replace("{n}", &n.to_string()),
                _ => "roomia".to_owned(),
            };
            sender = sender.child(name.child(label));
        }
        sender = sender
            .when_some(message.tag, |el, label| {
                el.child(
                    div()
                        .text_size(px(12.))
                        .text_color(hsla(c.teal))
                        .child(label),
                )
            })
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(hsla(c.faint))
                    .child(message.at.with_timezone(&Local).format("%H:%M").to_string()),
            );
        let size = theme.sizes.text * if speaker == Speaker::Roomia { 0.95 } else { 1. };
        let body = div()
            .min_w_0()
            .text_size(px(size))
            .line_height(px(size * 1.58))
            .text_color(hsla(c.ink))
            .when(speaker == Speaker::Person, |el| {
                el.self_start()
                    .max_w_full()
                    .px(px(15.))
                    .py(px(10.))
                    .bg(hsla(c.wash))
                    .rounded(px(9.))
                    .rounded_tl(px(3.))
            })
            .when(speaker == Speaker::Roomia, |el| {
                el.px(px(14.))
                    .py(px(9.))
                    .bg(hsla(c.quiet))
                    .rounded(px(9.))
                    .text_color(hsla(c.muted))
            })
            .child(message.text.to_owned());
        chat::message_row(badge, sender, body, 11., 4.).flex_none()
    }

    fn role_dialog(
        &self,
        meeting: &Meeting,
        speaker: Speaker,
        person: Participant<'_>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let (subtitle, brief) = if let Some(guest) = person.guest {
            let leader = meeting
                .leader()
                .map_or(t("meeting.setup_leader", "Leader"), |s| s.account.as_str());
            (
                t(
                    "meeting.chat_instructions",
                    "Instructions from {leader} · before the first turn",
                )
                .replace("{leader}", leader),
                guest.instructions.as_str(),
            )
        } else {
            (
                t("meeting.chat_chair", "Meeting chair").to_owned(),
                t(
                    "meeting.chat_brief",
                    "Chair every round. Hear each guest, decide on raised hands together and run any requested commands.",
                ),
            )
        };
        let mut card = modal_card(theme, 420.)
            .max_w(relative(0.7))
            .max_h(relative(0.9))
            .gap(px(8.))
            .bg(hsla(c.raised))
            .id("meeting-role-card")
            .overflow_y_scroll()
            .text_size(px(12.))
            .line_height(px(18.))
            .child(modal_title(
                theme,
                format!("{} · {}", person.name, person.role),
            ))
            .child(subtitle)
            .child(
                div()
                    .text_color(hsla(c.text))
                    .text_size(px(14.))
                    .line_height(px(21.))
                    .child(brief.to_owned()),
            );
        if let Some(seat) = person.seat {
            let model = seat
                .model
                .as_deref()
                .unwrap_or(t("meeting.setup_default_model", "Default"));
            let effort = seat
                .effort
                .map_or(t("meeting.setup_default_effort", "Default"), |e| e.name());
            let mut info = t("meeting.chat_model", "{model} · {effort} effort")
                .replace("{model}", model)
                .replace("{effort}", effort);
            if let Some(usage) = meeting.token_usage().of(speaker).and_then(|s| s.exact()) {
                let count = usage.input_tokens.saturating_add(usage.output_tokens);
                let tokens = if count == 1 {
                    t("meeting.chat_tokens_one", "{count} token")
                } else {
                    t("meeting.chat_tokens_many", "{count} tokens")
                };
                info.push_str(" · ");
                info.push_str(&tokens.replace("{count}", &count.to_string()));
            }
            card = card.child(info);
        }
        if person.guest.is_some() {
            card = card.child(t(
                "meeting.chat_commands",
                "Only the leader can run commands or tests.",
            ));
        }
        let close = button(
            theme,
            "meeting-role-close",
            t("meeting.chat_close", "Close"),
            false,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.meetings.role = None;
            cx.notify();
        }));
        modal_backdrop(theme, "meeting-role-backdrop")
            .bg(hsla(c.scrim))
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.meetings.role = None;
                    cx.notify();
                    cx.stop_propagation();
                }),
            )
            .child(
                card.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(close),
            )
            .into_any_element()
    }
}

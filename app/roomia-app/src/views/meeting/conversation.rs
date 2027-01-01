//! The discussion shared by running meetings and saved conversations. A running meeting adds its
//! round bar and the person's priority message box under it, and End and live Minutes above it.
//! The person conducts no turn.
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use chrono::{DateTime, Local, Utc};
use gpui::{
    AnyElement, App, AppContext, Context, Div, Entity, FontWeight, Global, InteractiveElement,
    IntoElement, MouseButton, ParentElement, RenderOnce, ScrollHandle, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Window, div, point, prelude::FluentBuilder, px, relative,
};
use roomia_core::{
    adapter::Effort,
    meeting::{
        Actor, Guest, Meeting, Seat, Speaker, Status, Turn, TurnKind,
        events::{EventKind, FinishAction, HandAction},
        hands::HandState,
        priority::NextAction,
        rounds::Phase,
    },
    models::display_name,
};
use roomia_i18n::t;

use super::super::{
    RoomiaApp, hsla, motion,
    widgets::{
        Fonts, Icon, button, chat,
        composer::{Composer as Editor, ComposerEvent},
        icon, modal_backdrop, modal_card, modal_title,
    },
};
use crate::{
    state::{chat::ChatAuthor, line_input::LineInput, meeting::ActiveView, memory::thousands},
    theme::{Color, Theme},
};

// A child of this module, so `meeting/mod.rs` does not list it.
#[path = "participants.rs"]
mod participants;

/// The reading column of the discussion, its floor and its message box.
const READ_WIDTH: f32 = 810.;
const INITIAL_WINDOW_ROWS: usize = 200;
const EARLIER_WINDOW_STEP: usize = 200;

/// Bounded tail window over discussion messages, expanding backward on "Show earlier".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DiscussionWindow {
    limit: usize,
    total: usize,
}

impl Default for DiscussionWindow {
    fn default() -> Self {
        Self {
            limit: INITIAL_WINDOW_ROWS,
            total: 0,
        }
    }
}

impl DiscussionWindow {
    fn sync(&mut self, total: usize, at_bottom: bool) {
        if !at_bottom && total > self.total && self.total > self.limit {
            self.limit = self.limit.saturating_add(total - self.total);
        }
        self.total = total;
        if at_bottom && self.limit > INITIAL_WINDOW_ROWS && total > INITIAL_WINDOW_ROWS {
            self.limit = INITIAL_WINDOW_ROWS;
        }
    }

    /// Returns `(start_index, hidden_count)` for the current window.
    fn slice(self) -> (usize, usize) {
        let start = self.total.saturating_sub(self.limit);
        (start, start)
    }

    fn show_earlier(&mut self) -> bool {
        if self.limit >= self.total {
            return false;
        }
        self.limit = self
            .limit
            .saturating_add(EARLIER_WINDOW_STEP)
            .min(self.total);
        true
    }
}

/// The person's message box and discussion viewport state of one meeting.
struct Composer {
    /// A copy of the editor's text, which says whether the person is typing.
    input: LineInput,
    editor: Entity<Editor>,
    /// A message is being written to the meeting file; it cannot be sent again meanwhile.
    sending: bool,
    /// The event ID and text of the last attempt, so a retry is not recorded twice.
    attempt: Option<(String, String)>,
    error: Option<String>,
    window: DiscussionWindow,
    scroll: ScrollHandle,
    /// Saved `(max_y, offset_y)` while prepending earlier rows so reading position stays put.
    anchor: Option<(f32, f32)>,
    opened_at_tail: bool,
    entered_at: Option<Instant>,
    /// The live minutes show in place of the discussion.
    minutes: bool,
    /// The guest spending dialog is open.
    spending: bool,
}

/// Message boxes by room and meeting ID, kept while the Planning view is closed.
#[derive(Default)]
struct Composers(HashMap<(PathBuf, String), Composer>);

impl Global for Composers {}

struct Message<'a> {
    round: u32,
    speaker: Speaker,
    at: DateTime<Utc>,
    text: Cow<'a, str>,
    tag: Option<String>,
}

impl<'a> From<&'a Turn> for Message<'a> {
    fn from(turn: &'a Turn) -> Self {
        Self {
            round: turn.round,
            speaker: turn.speaker,
            at: turn.at,
            text: Cow::Borrowed(&turn.text),
            tag: tag(turn.kind).map(str::to_owned),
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

pub(super) fn guest_name(meeting: &Meeting, seat: u8) -> String {
    meeting
        .setup()
        .guests
        .iter()
        .find(|guest| guest.seat == seat)
        .map_or_else(
            || t("meeting.setup_guest_default_role", "Guest {n}").replace("{n}", &seat.to_string()),
            |guest| guest.runs_on.account.clone(),
        )
}

/// A token count with its unit.
fn token_count(count: u64) -> String {
    if count == 1 {
        t("meeting.chat_tokens_one", "{count} token")
    } else {
        t("meeting.chat_tokens_many", "{count} tokens")
    }
    .replace("{count}", &thousands(count))
}

/// A spending as text, with the calls that have no reading named. Nothing is estimated.
fn spent(known: Option<u64>, unavailable: usize) -> String {
    match (known, unavailable) {
        (known, 0) => token_count(known.unwrap_or(0)),
        (Some(count), unavailable) => format!(
            "{} · {}",
            token_count(count),
            t("meeting.spending_unavailable_count", "{count} unavailable")
                .replace("{count}", &unavailable.to_string())
        ),
        (None, _) => t("meeting.spending_unavailable", "Unavailable").to_owned(),
    }
}

/// The known tokens and the unread calls of all guests together.
fn guest_total(meeting: &Meeting) -> (Option<u64>, usize) {
    let mut total = (None::<u64>, 0);
    for (speaker, spending) in meeting.token_usage().participants {
        if matches!(speaker, Speaker::Guest(_)) {
            if let Some(usage) = spending.known {
                let count = usage.input_tokens.saturating_add(usage.output_tokens);
                total.0 = Some(total.0.unwrap_or(0).saturating_add(count));
            }
            total.1 += spending.unavailable;
        }
    }
    total
}

/// A small unboxed button of the header, with its icon if it has one.
fn tiny(
    theme: &Theme,
    id: &'static str,
    glyph: Option<(Icon, f32)>,
    label: impl Into<SharedString>,
    color: Color,
) -> Stateful<Div> {
    let hover = theme.colors.hover;
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .gap(px(5.))
        .px(px(7.))
        .py(px(5.))
        .rounded(px(theme.radii.button))
        .cursor_pointer()
        .whitespace_nowrap()
        .text_size(px(theme.sizes.text_small))
        .font_weight(FontWeight::NORMAL)
        .text_color(hsla(color))
        .hover(move |s| s.bg(hsla(hover)))
        .when_some(glyph, |el, (glyph, size)| {
            el.child(icon(glyph, size, color))
        })
        .child(label.into())
}

/// One guest's line in a hand review.
fn verdict(meeting: &Meeting, seat: u8, action: HandAction, note: &str) -> String {
    let line = match action {
        HandAction::Admit => t("meeting.hand_admitted", "{name}: extra turn admitted"),
        HandAction::Defer => t("meeting.hand_deferred", "{name}: deferred"),
        _ => t("meeting.hand_declined", "{name}: declined"),
    }
    .replace("{name}", &guest_name(meeting, seat));
    if note.trim().is_empty() {
        line
    } else {
        format!("{line} · {}", note.trim())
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

fn check_tag(exit_code: Option<i32>) -> String {
    match exit_code {
        Some(0) => t("meeting.check_passed", "Check passed").to_owned(),
        Some(code) => t("meeting.check_failed", "Check failed · exit {code}")
            .replace("{code}", &code.to_string()),
        None => t("meeting.check_no_exit", "Command result · no exit code").to_owned(),
    }
}

// speak records both a turn and an event. Keep each utterance once, including repeated
// identical messages, and interleave event-only input and checks with legacy turns.
fn discussion(meeting: &Meeting) -> Vec<Message<'_>> {
    let mut messages: Vec<Message<'_>> = Vec::new();
    let mut turns = meeting.turns();
    let mut admitted = HashSet::new();
    let mut commands = HashMap::new();
    // The batch of the last hand review and its row, so one review reads as one entry.
    let mut review: Option<(&str, usize)> = None;
    let mut priority = false;
    for event in meeting.events() {
        let mut batch = None;
        let (speaker, text, mut label): (Speaker, Cow<'_, str>, Option<String>) = match &event.kind
        {
            EventKind::Hand {
                seat,
                action,
                reason,
            } => {
                if *action == HandAction::Admit {
                    admitted.insert(*seat);
                } else {
                    admitted.remove(seat);
                }
                match action {
                    HandAction::Raise => (
                        Speaker::Guest(*seat),
                        Cow::Borrowed(reason.as_str()),
                        Some(t("meeting.hand_raised", "Hand raised").to_owned()),
                    ),
                    HandAction::Withdraw => (
                        Speaker::Guest(*seat),
                        Cow::Borrowed(t("meeting.hand_lowered", "Hand lowered")),
                        None,
                    ),
                    HandAction::Admit | HandAction::Defer | HandAction::Decline => {
                        // `decide_hands` names the events of a batch `{id}#{seat}`.
                        batch = event.id.rsplit_once('#').map(|(id, _)| id);
                        (
                            Speaker::Leader,
                            Cow::Owned(verdict(meeting, *seat, *action, reason)),
                            tag(TurnKind::HandsReviewed).map(str::to_owned),
                        )
                    }
                }
            }
            EventKind::Skip { seat, reason } => {
                admitted.remove(seat);
                (
                    Speaker::Roomia,
                    Cow::Owned(format!("{}: {reason}", guest_name(meeting, *seat))),
                    Some(t("meeting.turn_skipped", "Turn skipped").to_owned()),
                )
            }
            EventKind::Finish { seat, action } => {
                let (speaker, text) = match action {
                    FinishAction::Request => (
                        Speaker::Guest(*seat),
                        t("meeting.finish_request", "{name} asks to go on."),
                    ),
                    FinishAction::Allow => (
                        Speaker::Leader,
                        t("meeting.finish_allowed", "{name} may go on."),
                    ),
                    FinishAction::Decline => (
                        Speaker::Leader,
                        t(
                            "meeting.finish_declined",
                            "The floor passes on from {name}.",
                        ),
                    ),
                };
                (
                    speaker,
                    Cow::Owned(text.replace("{name}", &guest_name(meeting, *seat))),
                    None,
                )
            }
            EventKind::Speaker { speaker, text } => {
                let extra = matches!(speaker, Speaker::Guest(n) if admitted.remove(n));
                (
                    *speaker,
                    Cow::Borrowed(text.as_str()),
                    extra.then(|| t("meeting.chat_extra", "Extra turn").to_owned()),
                )
            }
            EventKind::Priority { text } => {
                priority = true;
                (
                    Speaker::Person,
                    Cow::Borrowed(text.as_str()),
                    Some(t("meeting.chat_priority", "Priority").to_owned()),
                )
            }
            EventKind::CheckRequest { speaker, command } => {
                commands.insert(event.id.as_str(), command.as_str());
                (
                    *speaker,
                    Cow::Borrowed(command.as_str()),
                    tag(TurnKind::CheckRequest).map(str::to_owned),
                )
            }
            EventKind::CheckResult {
                request_id,
                output,
                exit_code,
            } => {
                let text = match commands.get(request_id.as_str()) {
                    Some(command) if output.is_empty() => Cow::Owned(format!("$ {command}")),
                    Some(command) => Cow::Owned(format!("$ {command}\n{output}")),
                    None => Cow::Borrowed(output.as_str()),
                };
                (Speaker::Leader, text, Some(check_tag(*exit_code)))
            }
            EventKind::Decision { speaker, text } => (
                *speaker,
                Cow::Borrowed(text.as_str()),
                tag(TurnKind::Decision).map(str::to_owned),
            ),
            EventKind::Pass { seat } => {
                admitted.remove(seat);
                continue;
            }
            EventKind::Usage { .. } => continue,
        };
        if priority
            && speaker == Speaker::Leader
            && matches!(
                event.kind,
                EventKind::Speaker { .. } | EventKind::Decision { .. }
            )
        {
            priority = false;
            label = label.or_else(|| Some(t("meeting.chat_noted", "Priority noted").to_owned()));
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
                        && turn.text == text
                })
        {
            messages.extend(turns[..index].iter().map(Message::from));
            turns = &turns[index + 1..];
        }
        if let Some(id) = batch
            && let Some((last, row)) = review
            && last == id
            && row + 1 == messages.len()
        {
            let lines = messages[row].text.to_mut();
            lines.push('\n');
            lines.push_str(&text);
            continue;
        }
        review = batch.map(|id| (id, messages.len()));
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
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.0.w(relative(0.96)).max_w(px(READ_WIDTH)).mx_auto()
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

fn ensure_composer(
    key: &(PathBuf, String),
    theme: &Arc<Theme>,
    fonts: &Fonts,
    cx: &mut Context<RoomiaApp>,
) {
    let exists = cx
        .try_global::<Composers>()
        .is_some_and(|composers| composers.0.contains_key(key));
    if !exists {
        let editor = cx.new(|cx| {
            let mut editor = Editor::new(theme.clone(), fonts.clone(), cx);
            editor.set_meeting(cx);
            editor
        });
        let subscribed = key.clone();
        cx.subscribe(&editor, move |app, editor, event, cx| match event {
            ComposerEvent::Changed => {
                let input = LineInput::new(editor.read(cx).text());
                if let Some(composer) = cx.default_global::<Composers>().0.get_mut(&subscribed) {
                    composer.input = input;
                    cx.notify();
                }
            }
            ComposerEvent::Send(text) => app.send_priority(&subscribed, text, cx),
        })
        .detach();
        let composer = Composer {
            input: LineInput::default(),
            editor,
            sending: false,
            attempt: None,
            error: None,
            window: DiscussionWindow::default(),
            scroll: ScrollHandle::new(),
            anchor: None,
            opened_at_tail: false,
            entered_at: None,
            minutes: false,
            spending: false,
        };
        cx.default_global::<Composers>()
            .0
            .insert(key.clone(), composer);
    }
}

fn participant(meeting: &Meeting, speaker: Speaker) -> Option<Participant<'_>> {
    agent_participant(meeting.leader(), &meeting.setup().guests, speaker)
}

fn agent_participant<'a>(
    leader: Option<&'a Seat>,
    guests: &'a [Guest],
    speaker: Speaker,
) -> Option<Participant<'a>> {
    match speaker {
        Speaker::Leader => {
            let role = t("meeting.setup_leader", "Leader");
            Some(Participant {
                name: leader.map_or(role, |s| &s.account),
                role,
                seat: leader,
                guest: None,
            })
        }
        Speaker::Guest(n) => {
            let guest = guests.iter().find(|g| g.seat == n)?;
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
        let key = (room.to_owned(), meeting.id().to_owned());
        ensure_composer(&key, &self.theme, &self.fonts, cx);
        let messages = discussion(meeting);
        let (window, scroll, anchor, should_scroll_bottom, minutes, entered_at) = {
            let composer = cx.default_global::<Composers>().0.get_mut(&key).unwrap();
            // The minutes do not move the discussion's handle, so they keep the window as it is.
            let at_bottom = !composer.minutes
                && (!composer.opened_at_tail
                    || chat::at_bottom(
                        f32::from(composer.scroll.offset().y),
                        f32::from(composer.scroll.max_offset().y),
                    ));
            if !at_bottom || composer.anchor.is_some() || messages.len() < composer.window.total {
                composer.entered_at = None;
            } else if composer.opened_at_tail && messages.len() > composer.window.total {
                composer.entered_at = Some(Instant::now());
            }
            composer.opened_at_tail = true;
            let anchor = composer.anchor.take();
            composer
                .window
                .sync(messages.len(), anchor.is_none() && at_bottom);
            (
                composer.window,
                composer.scroll.clone(),
                anchor,
                anchor.is_none() && at_bottom,
                composer.minutes,
                composer.entered_at,
            )
        };
        let (start, hidden) = window.slice();
        let mut column = div().flex().flex_col().gap(px(12.)).py(px(14.)).px(px(3.));
        if minutes {
            column = self.live_minutes_head(column, meeting, &key, cx);
        }
        if hidden > 0 {
            let show_key = key.clone();
            let label = t("meeting.chat_show_earlier", "Show earlier ({count})")
                .replace("{count}", &thousands(hidden as u64));
            column = column.child(
                div().w_full().flex().justify_center().child(
                    div()
                        .id("meeting-show-earlier")
                        .px(px(self.theme.sizes.pad))
                        .py(px(self.theme.sizes.tiny))
                        .rounded(px(self.theme.radii.pill))
                        .cursor_pointer()
                        .text_size(px(self.theme.sizes.text_small))
                        .text_color(hsla(c.muted))
                        .border_1()
                        .border_color(hsla(c.line))
                        .hover(|s| s.bg(hsla(c.hover)))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            if let Some(composer) =
                                cx.default_global::<Composers>().0.get_mut(&show_key)
                                && composer.window.show_earlier()
                            {
                                composer.anchor = Some((
                                    f32::from(composer.scroll.max_offset().y),
                                    f32::from(composer.scroll.offset().y),
                                ));
                                cx.notify();
                            }
                        }))
                        .child(label),
                ),
            );
        }
        let mut round = None;
        for (offset, message) in messages[start..].iter().enumerate() {
            if round != Some(message.round) {
                round = Some(message.round);
                column = column.child(round_rule(&self.theme, message.round));
            }
            let index = start + offset;
            let mut row = self.discussion_row(room, meeting, index, message, cx);
            if index + 1 == messages.len()
                && let Some(at) = entered_at
                && !cx.reduce_motion()
                && motion::moving()
            {
                row = chat::entrance(row, at, motion::cue("message"), self.theme.backdrop(c.base));
            }
            column = column.child(row);
        }
        if meeting.round() > 0 && round != Some(meeting.round()) {
            column = column.child(round_rule(&self.theme, meeting.round()));
        }
        let running = meeting.status() == Status::Running;
        if running && !minutes {
            column = column.children(self.hand_review(room, meeting));
        }
        let toggle_key = key.clone();
        let (glyph, label) = if minutes {
            (
                Some((Icon::Chat, 13.)),
                t("meeting.live_conversation", "Conversation"),
            )
        } else {
            (Some((Icon::Book, 14.)), t("meeting.minutes", "Minutes"))
        };
        let toggle = tiny(&self.theme, "meeting-live-minutes", glyph, label, c.muted);
        let toggle = toggle.on_click(cx.listener(move |_, _, _, cx| {
            if let Some(composer) = cx.default_global::<Composers>().0.get_mut(&toggle_key) {
                composer.minutes = !composer.minutes;
                cx.notify();
            }
        }));
        let mut header = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .min_h(px(36.))
            .py(px(4.))
            .border_b_1()
            .border_color(hsla(c.line))
            .text_color(hsla(c.text))
            .text_size(px(13.))
            .font_weight(FontWeight::MEDIUM)
            .child(
                div()
                    .when(!minutes, |el| el.flex_1())
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(title.to_owned()),
            );
        if minutes {
            let position = if running {
                t("meeting.live_position", "Live · Round {n}")
            } else {
                t("meeting.ended_position", "Ended · Round {n}")
            };
            header = header
                .child(
                    div()
                        .flex_none()
                        .text_size(px(self.theme.sizes.text_small))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(hsla(c.muted))
                        .child(position.replace("{n}", &meeting.round().to_string())),
                )
                .child(div().flex_1());
        } else {
            header = header.child(self.guest_spending_button(meeting, &key, cx));
        }
        header = header.child(toggle);
        if running && !minutes {
            let end_key = key.clone();
            let end = tiny(
                &self.theme,
                "meeting-end",
                Some((Icon::Stop, 14.)),
                t("meeting.live_end", "End"),
                c.bad,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.end_meeting(&end_key, cx);
            }));
            header = header.child(end);
        }
        let mut pane = div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header);
        if minutes {
            pane = pane.child(
                div()
                    .id(SharedString::from(format!(
                        "live-minutes-{}-{}",
                        room.display(),
                        meeting.id()
                    )))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(Column(column)),
            );
        } else {
            pane = pane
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
                        .track_scroll(&scroll)
                        .child(Column(column)),
                )
                .when(should_scroll_bottom, |el| {
                    let scroll = scroll.clone();
                    el.on_children_prepainted(move |_, _, _| {
                        scroll.scroll_to_bottom();
                    })
                })
                .when_some(anchor, |el, (prev_max, prev_offset)| {
                    let scroll = scroll.clone();
                    el.on_children_prepainted(move |_, _, _| {
                        let delta = (f32::from(scroll.max_offset().y) - prev_max).max(0.0);
                        scroll.set_offset(point(px(0.), px(prev_offset - delta)));
                    })
                });
        }
        if running {
            if !minutes {
                pane = pane.child(self.meeting_floor(meeting));
            }
            pane = pane.child(self.meeting_composer(room, meeting, cx));
        }
        if cx.global::<Composers>().0[&key].spending {
            pane = pane.child(self.spending_dialog(meeting, &key, cx));
        }
        pane.into_any_element()
    }

    /// What the guests spent, opening the dialog that splits it by guest.
    fn guest_spending_button(
        &self,
        meeting: &Meeting,
        key: &(PathBuf, String),
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (known, unavailable) = guest_total(meeting);
        let key = key.clone();
        tiny(
            &self.theme,
            "meeting-guest-spending",
            Some((Icon::Token, 14.)),
            t("meeting.live_guests", "Guests · {tokens}")
                .replace("{tokens}", &spent(known, unavailable)),
            self.theme.colors.teal,
        )
        .on_click(cx.listener(move |_, _, _, cx| {
            if let Some(composer) = cx.default_global::<Composers>().0.get_mut(&key) {
                composer.spending = true;
                cx.notify();
            }
        }))
    }

    /// The top of the live minutes, above the transcript.
    fn live_minutes_head(
        &self,
        column: Div,
        meeting: &Meeting,
        key: &(PathBuf, String),
        cx: &mut Context<Self>,
    ) -> Div {
        let c = &self.theme.colors;
        let text_size = self.theme.sizes.text;
        let heading = |size: f32, label: &'static str| {
            div()
                .text_size(px(size))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hsla(c.ink))
                .child(label)
        };
        let section = || {
            div()
                .flex()
                .flex_col()
                .gap(px(5.))
                .text_size(px(text_size))
                .line_height(px(text_size * 1.5))
                .text_color(hsla(c.text))
        };
        let decision = meeting
            .plan()
            .map(|plan| plan.decision.as_str())
            .or_else(|| {
                meeting
                    .events()
                    .iter()
                    .rev()
                    .find_map(|event| match &event.kind {
                        EventKind::Decision { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
            })
            .or_else(|| {
                meeting
                    .turns()
                    .iter()
                    .rev()
                    .find(|turn| turn.kind == TurnKind::Decision)
                    .map(|turn| turn.text.as_str())
            });
        let mut column = column
            .child(heading(
                17.,
                t("meeting.live_minutes_title", "Meeting minutes"),
            ))
            .child(
                section()
                    .child(heading(
                        15.,
                        if decision.is_some() {
                            t("meeting.chat_decision", "Decision")
                        } else {
                            t("meeting.open_question", "Open question")
                        },
                    ))
                    .child(
                        decision
                            .unwrap_or_else(|| {
                                t(
                                    "meeting.no_decision",
                                    "No decision yet. Complete a round to settle the proposal.",
                                )
                            })
                            .to_owned(),
                    )
                    .when(meeting.incomplete(), |el| {
                        el.child(
                            div()
                                .text_size(px(self.theme.sizes.text_small))
                                .text_color(hsla(c.warn))
                                .child(t("meeting.ended_early", "The last round ended early.")),
                        )
                    }),
            );
        let priority = meeting.priority_inputs();
        if !priority.is_empty() {
            column = column.child(priority.into_iter().fold(
                section().child(heading(15., t("meeting.you_priority", "You · Priority"))),
                |el, input| {
                    el.child(
                        div()
                            .px(px(10.))
                            .py(px(5.))
                            .border_l_2()
                            .border_color(hsla(c.accent_2))
                            .child(input.text),
                    )
                },
            ));
        }
        let checked = meeting
            .events()
            .iter()
            .any(|event| matches!(event.kind, EventKind::CheckResult { .. }));
        column.child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(
                    self.guest_spending_button(meeting, key, cx)
                        .bg(hsla(c.raised))
                        .border_1()
                        .border_color(hsla(c.line)),
                )
                .child(
                    div()
                        .text_size(px(self.theme.sizes.text_small))
                        .text_color(hsla(c.muted))
                        .child(if checked {
                            t("meeting.check_recorded", "Leader’s check recorded")
                        } else {
                            t("meeting.check_missing", "No command result yet")
                        }),
                ),
        )
    }

    fn spending_dialog(
        &self,
        meeting: &Meeting,
        key: &(PathBuf, String),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let usage = meeting.token_usage();
        let of = |speaker: Speaker| {
            let spending = usage.of(speaker).copied().unwrap_or_default();
            let known = spending
                .known
                .map(|u| u.input_tokens.saturating_add(u.output_tokens));
            spent(known, spending.unavailable)
        };
        let row = |name: String, value: String| {
            div()
                .flex()
                .justify_between()
                .gap(px(theme.sizes.pad))
                .child(div().min_w_0().child(name))
                .child(div().flex_none().child(value))
        };
        let mut card = modal_card(theme, 420.)
            .max_w(relative(0.7))
            .max_h(relative(0.9))
            .gap(px(8.))
            .id("meeting-spending-card")
            .overflow_y_scroll()
            .child(modal_title(
                theme,
                t("meeting.live_spending_title", "Guest spending"),
            ));
        for guest in &meeting.setup().guests {
            card = card.child(row(
                guest.runs_on.account.clone(),
                of(Speaker::Guest(guest.seat)),
            ));
        }
        let (known, unavailable) = guest_total(meeting);
        let leader = meeting
            .leader()
            .map_or(t("meeting.setup_leader", "Leader"), |s| s.account.as_str());
        card = card
            .child(row(
                t("meeting.live_guest_total", "Guest total").to_owned(),
                spent(known, unavailable),
            ))
            .child(
                div()
                    .text_size(px(theme.sizes.text_small))
                    .text_color(hsla(c.muted))
                    .child(
                        t(
                            "meeting.live_leader_account",
                            "{leader} uses a separate account · {tokens}",
                        )
                        .replace("{leader}", leader)
                        .replace("{tokens}", &of(Speaker::Leader)),
                    ),
            );
        let close_key = key.clone();
        let backdrop_key = key.clone();
        let close = button(
            theme,
            "meeting-spending-close",
            t("meeting.chat_close", "Close"),
            false,
        )
        .on_click(cx.listener(move |_, _, _, cx| {
            if let Some(composer) = cx.default_global::<Composers>().0.get_mut(&close_key) {
                composer.spending = false;
                cx.notify();
            }
        }));
        modal_backdrop(theme, "meeting-spending-backdrop")
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, _, cx| {
                    if let Some(composer) =
                        cx.default_global::<Composers>().0.get_mut(&backdrop_key)
                    {
                        composer.spending = false;
                        cx.notify();
                    }
                    cx.stop_propagation();
                }),
            )
            .child(
                card.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(close),
            )
            .into_any_element()
    }

    /// The raised hands the leader is deciding on, one row each; `None` outside a review.
    fn hand_review(&self, room: &Path, meeting: &Meeting) -> Option<Div> {
        // Keep the decisions visible while an admitted guest has the floor.
        let hands = meeting.hands();
        if hands.is_empty()
            || (!hands.iter().any(|hand| hand.state == HandState::Admitted)
                && meeting.phase() != Some(Phase::Complete))
        {
            return None;
        }
        let theme = &self.theme;
        let c = &theme.colors;
        let leader = participant(meeting, Speaker::Leader)
            .map_or(t("meeting.setup_leader", "Leader"), |person| person.name);
        let header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .text_color(hsla(c.warn))
            .child(icon(Icon::Hand, 16., c.warn))
            .child(
                div().font_weight(FontWeight::BOLD).child(
                    t("meeting.hands_review_title", "{name} reviews all hands")
                        .replace("{name}", leader),
                ),
            )
            .child(
                div().text_color(hsla(c.muted)).child(
                    t("meeting.hands_round_complete", "Round {n} complete")
                        .replace("{n}", &meeting.round().to_string()),
                ),
            );
        let card = div()
            .flex_none()
            .flex()
            .flex_col()
            .px(px(14.))
            .py(px(10.))
            .rounded(px(theme.radii.card))
            .bg(hsla(c.quiet))
            .text_size(px(13.))
            .text_color(hsla(c.text))
            .child(header);
        // Hands carry a reason but no topic id. Only identical requests can be
        // matched to an admitted request without guessing what the leader meant.
        let admitted: HashSet<_> = hands
            .iter()
            .filter(|hand| hand.state == HandState::Admitted)
            .map(|hand| hand.reason.trim())
            .collect();
        Some(hands.iter().fold(card, |card, hand| {
            let person = participant(meeting, Speaker::Guest(hand.seat));
            let agent = person
                .as_ref()
                .and_then(|p| p.seat)
                .map(|seat| self.seat_agent(room, seat));
            let name = person.map_or_else(
                || guest_name(meeting, hand.seat),
                |person| person.name.to_owned(),
            );
            let covered =
                hand.state != HandState::Admitted && admitted.contains(hand.reason.trim());
            let verdict = match hand.state {
                _ if covered => Some(t("meeting.hands_state_covered", "Covered")),
                HandState::Admitted => Some(t("meeting.hands_state_admitted", "Admitted")),
                HandState::Deferred => Some(t("meeting.hands_state_held", "Held")),
                HandState::Raised => None,
            };
            card.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .mt(px(7.))
                    .pt(px(6.))
                    .border_t_1()
                    .border_color(hsla(c.line))
                    .child(chat::avatar(theme, ChatAuthor::Agent, agent, 17., 17.))
                    .child(div().flex_none().font_weight(FontWeight::BOLD).child(name))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .line_clamp(2)
                            .child(hand.reason.clone()),
                    )
                    .when(covered, |el| {
                        el.child(
                            div()
                                .text_color(hsla(c.muted))
                                .child(t("meeting.hands_lower", "Lower if covered")),
                        )
                    })
                    .when_some(verdict, |el, verdict| {
                        el.child(div().flex_none().text_color(hsla(c.muted)).child(verdict))
                    }),
            )
        }))
    }

    /// The account and program that draw a seat's mark.
    fn seat_agent<'a>(&'a self, room: &Path, seat: &'a Seat) -> (&'a str, &'a str) {
        let program = self
            .meetings
            .catalog(room)
            .and_then(|catalog| catalog.find(&seat.account, seat.model.as_deref()))
            .map_or(seat.account.as_str(), |entry| entry.program.as_str());
        (seat.account.as_str(), program)
    }

    /// The round bar: the round, what the meeting does next and the raised hands.
    fn meeting_floor(&self, meeting: &Meeting) -> Column {
        let c = &self.theme.colors;
        let name = |speaker: Speaker| {
            participant(meeting, speaker).map_or_else(
                || match speaker {
                    Speaker::Leader => t("meeting.setup_leader", "Leader").to_owned(),
                    Speaker::Guest(seat) => t("meeting.setup_guest_default_role", "Guest {n}")
                        .replace("{n}", &seat.to_string()),
                    Speaker::Person => t("leader_chat.you", "You").to_owned(),
                    Speaker::Roomia => "roomia".to_owned(),
                },
                |person| person.name.to_owned(),
            )
        };
        let hands = meeting.hands();
        let (state, reviewing) = match meeting.next_step() {
            Some(NextAction::Priority(_)) => (
                t("meeting.round_state_next", "{name} is next")
                    .replace("{name}", &name(Speaker::Leader)),
                false,
            ),
            Some(NextAction::Planned(_)) if meeting.has_pending_checks() => (
                t("meeting.round_state_check", "Leader is running a check").to_owned(),
                false,
            ),
            Some(NextAction::Planned(phase)) => match phase {
                Phase::Opening => (
                    t("meeting.round_state_next", "{name} is next")
                        .replace("{name}", &name(Speaker::Leader)),
                    false,
                ),
                Phase::Guest(seat) => (
                    t("meeting.round_state_next", "{name} is next")
                        .replace("{name}", &name(Speaker::Guest(seat))),
                    false,
                ),
                Phase::FinishRequested(seat) => (
                    t("meeting.round_state_finishing", "{name} is finishing")
                        .replace("{name}", &name(Speaker::Guest(seat))),
                    false,
                ),
                Phase::Complete if !meeting.hands_for_review().is_empty() => (
                    t(
                        "meeting.round_state_review",
                        "Leader is deciding on raised hands",
                    )
                    .to_owned(),
                    true,
                ),
                Phase::Complete => (
                    t("meeting.round_state_complete", "Round complete").to_owned(),
                    false,
                ),
            },
            None => (
                t("meeting.round_state_complete", "Round complete").to_owned(),
                false,
            ),
        };
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .w_full()
            .gap(px(8.))
            .border_t_1()
            .border_color(hsla(c.line))
            .py(px(7.))
            .text_size(px(13.))
            .child(
                div()
                    .font_weight(FontWeight::BOLD)
                    .text_color(hsla(c.ink))
                    .child(
                        t("meeting.round", "Round {n}")
                            .replace("{n}", &meeting.round().to_string()),
                    ),
            )
            .child(div().text_color(hsla(c.muted)).child(state));
        if !hands.is_empty() && !reviewing {
            row = row.child(div().flex_1()).child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(3.))
                    .text_color(hsla(c.warn))
                    .child(icon(Icon::Hand, 16., c.warn))
                    .child(hands.len().to_string()),
            );
        }
        Column(row)
    }

    /// Ends the meeting at its current position; the refresh then shows its minutes.
    fn end_meeting(&mut self, key: &(PathBuf, String), cx: &mut Context<Self>) {
        ensure_composer(key, &self.theme, &self.fonts, cx);
        self.change_meeting(key, None, cx, |meeting, now| {
            // A second click finds the meeting already over.
            if meeting.status() == Status::Running {
                meeting.conclude_rounds(Actor::Person, now)?;
            }
            Ok(())
        });
    }

    fn meeting_composer(&self, room: &Path, meeting: &Meeting, cx: &mut Context<Self>) -> Column {
        let key = (room.to_owned(), meeting.id().to_owned());
        ensure_composer(&key, &self.theme, &self.fonts, cx);
        let composer = &cx.global::<Composers>().0[&key];
        let error = composer.error.clone();
        let editor = composer.editor.clone();
        let placeholder = if meeting.person_joined() {
            t("meeting.composer_placeholder", "Message the meeting…")
        } else {
            t("meeting.composer_join", "Send a message to join…")
        };
        editor.update(cx, |editor, cx| {
            editor.set_theme(self.theme.clone(), self.fonts.clone(), cx);
            editor.set_placeholder(placeholder, cx);
        });
        let bad = self.theme.colors.bad;
        Column(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(4.))
                .mb(px(14.))
                .child(editor)
                .when_some(error, |el, error| {
                    el.child(div().text_size(px(12.)).text_color(hsla(bad)).child(error))
                }),
        )
    }

    /// Writes `text` as a priority message. The draft is cleared only once it is saved.
    fn send_priority(&mut self, key: &(PathBuf, String), text: &str, cx: &mut Context<Self>) {
        let Some(composer) = cx.default_global::<Composers>().0.get_mut(key) else {
            return;
        };
        let text = text.trim().to_owned();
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
        let editor = composer.editor.clone();
        editor.update(cx, |editor, cx| {
            let label = t("meeting.composer_sending", "Sending…").to_owned();
            editor.set_queued_label(Some(label), cx);
        });
        let sent = Some(text.clone());
        self.change_meeting(key, sent, cx, move |meeting, now| {
            meeting.record_priority_input(Actor::Person, &event, &text, now)?;
            Ok(())
        });
    }

    /// Seats the person in the meeting, or unseats them.
    fn seat_person(&mut self, key: &(PathBuf, String), join: bool, cx: &mut Context<Self>) {
        ensure_composer(key, &self.theme, &self.fonts, cx);
        self.change_meeting(key, None, cx, move |meeting, _| {
            if join {
                meeting.join_person(Actor::Person)?;
            } else {
                meeting.leave_person(Actor::Person)?;
            }
            Ok(())
        });
    }

    /// Saves `change` in the background, so the meeting goes on meanwhile. A failure shows in the
    /// message box. `sent` is the draft's message when the change sends it.
    fn change_meeting(
        &mut self,
        key: &(PathBuf, String),
        sent: Option<String>,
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
                let mut editor = None;
                if let Some(composer) = cx.default_global::<Composers>().0.get_mut(&key) {
                    if sent.is_some() {
                        composer.sending = false;
                        editor = Some(composer.editor.clone());
                        if saved {
                            composer.attempt = None;
                        }
                    }
                    composer.error = result.err();
                }
                if let (Some(editor), Some(sent)) = (editor, sent) {
                    editor.update(cx, |editor, cx| {
                        editor.set_queued_label(None, cx);
                        if saved {
                            editor.clear_sent(&sent, cx);
                        }
                    });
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
        message: &Message<'_>,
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
        let agent = person
            .as_ref()
            .and_then(|p| p.seat)
            .map(|seat| self.seat_agent(room, seat));
        let mut sender = div()
            .flex()
            .items_center()
            .flex_wrap()
            .min_h(px(29.))
            .gap(px(9.))
            .text_size(px(14.))
            .text_color(hsla(c.text));
        let name = div()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(hsla(c.ink));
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
                    .child(name.child(person.name.to_owned()))
                    .child(
                        div()
                            .id(("meeting-role-link", index))
                            .py(px(2.))
                            .text_color(hsla(c.cyan))
                            .text_size(px(12.))
                            .hover(|style| style.underline())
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
            .when_some(message.tag.clone(), |el, label| {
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
        let size = 16. * if speaker == Speaker::Roomia { 0.95 } else { 1. };
        let line = if speaker == Speaker::Leader {
            1.58
        } else {
            1.5
        };
        let radius = theme.radii.card;
        let body = div()
            .min_w_0()
            .text_size(px(size))
            .line_height(px(size * line))
            .text_color(hsla(c.ink))
            .rounded(px(radius))
            .map(|el| match speaker {
                Speaker::Person => el
                    .max_w(relative(0.84))
                    .px(px(18.))
                    .py(px(13.))
                    .bg(hsla(c.accent_2.mix(c.base, 0.24)))
                    .rounded_br(px(3.)),
                Speaker::Roomia => el
                    .px(px(14.))
                    .py(px(9.))
                    .bg(hsla(c.quiet))
                    .text_color(hsla(c.muted)),
                Speaker::Leader | Speaker::Guest(_) => el
                    .px(px(19.))
                    .py(px(16.))
                    .bg(hsla(c.raised))
                    .rounded_tl(px(4.)),
            })
            .child(message.text.to_string());
        // The person's own messages stand on the right, without an avatar.
        if speaker == Speaker::Person {
            return div()
                .w_full()
                .flex_none()
                .flex()
                .flex_col()
                .items_end()
                .gap(px(5.))
                .child(sender)
                .child(body);
        }
        let badge = div()
            .flex_none()
            .size(px(30.))
            .rounded_full()
            .bg(hsla(c.sidebar))
            .child(chat::avatar(theme, author, agent, 30., 22.));
        chat::message_row(badge, sender, body, 11., 4.).flex_none()
    }

    pub(super) fn planning_role(&self, room: &Path, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (path, id, speaker) = self.meetings.role.as_ref()?;
        if path != room {
            return None;
        }
        let (meeting, leader, guests) = match self.meetings.tab(room)?.active_view() {
            ActiveView::Setup { slot, draft, .. } if slot == id.as_str() => {
                (None, draft.leader.as_ref(), &draft.guests)
            }
            ActiveView::Live { meeting, .. } | ActiveView::Archive { meeting, .. }
                if meeting.id() == id.as_str() =>
            {
                (Some(meeting), meeting.leader(), &meeting.setup().guests)
            }
            _ => return None,
        };
        let person = match speaker {
            Speaker::Person => Participant {
                name: t("leader_chat.you", "You"),
                role: t("meeting.participants_person_role", "Participant"),
                seat: None,
                guest: None,
            },
            _ => agent_participant(leader, guests, *speaker)?,
        };
        Some(self.role_dialog(meeting, leader, *speaker, person, cx))
    }

    fn role_dialog(
        &self,
        meeting: Option<&Meeting>,
        leader: Option<&Seat>,
        speaker: Speaker,
        person: Participant<'_>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let (subtitle, brief) = if speaker == Speaker::Person {
            (
                t("meeting.priority_seat", "Priority seat").to_owned(),
                t(
                    "meeting.priority_brief",
                    "You can speak at any time. Your messages take priority and go straight into the minutes.",
                ),
            )
        } else if let Some(guest) = person.guest {
            let leader = leader.map_or(t("meeting.setup_leader", "Leader"), |s| s.account.as_str());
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
            let model = seat.model.as_deref().map_or_else(
                || t("meeting.setup_default_model", "Default").to_owned(),
                display_name,
            );
            let effort = seat.effort.map_or_else(
                || t("meeting.setup_default_effort", "Default").to_owned(),
                |effort| effort_name(effort).to_owned(),
            );
            let mut info = t("meeting.chat_model", "{model} · {effort} effort")
                .replace("{model}", &model)
                .replace("{effort}", &effort);
            if let Some(meeting) = meeting
                && let Some(usage) = meeting.token_usage().of(speaker).and_then(|s| s.exact())
            {
                let count = usage.input_tokens.saturating_add(usage.output_tokens);
                let tokens = if count == 1 {
                    t("meeting.chat_tokens_one", "{count} token")
                } else {
                    t("meeting.chat_tokens_many", "{count} tokens")
                };
                info.push_str(" · ");
                info.push_str(&tokens.replace("{count}", &thousands(count)));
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

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use roomia_core::meeting::{NewTurn, Setup, hands::HandDecision};

    use super::{
        participants::{Activity, MeetingActivity, activity},
        *,
    };

    #[test]
    fn long_meeting_bounds_discussion_window_and_shares_participant_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let start = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let id = Meeting::create(dir.path(), "Long", "Scale", start)
            .unwrap()
            .id()
            .to_owned();
        let seat = |a: &str| Seat {
            account: a.into(),
            model: None,
            effort: None,
        };
        let say = |m: &mut Meeting, ev: &str, speaker: Speaker, at| {
            m.speak(
                ev,
                NewTurn {
                    speaker,
                    kind: TurnKind::Message,
                    text: format!("Msg {ev}"),
                    job: None,
                    edited: false,
                },
                at,
            )
            .unwrap();
        };

        let (meeting, ()) = Meeting::update(dir.path(), &id, start, |m| {
            m.set_leader(seat("claude"))?;
            m.set_setup(Setup {
                guests: (1..=3)
                    .map(|n| Guest {
                        seat: n,
                        runs_on: seat("codex"),
                        role: format!("Role {n}"),
                        instructions: String::new(),
                        can_edit: false,
                    })
                    .collect(),
                ..Setup::default()
            })?;
            m.start(Actor::Person, start)?;
            let mut t = start;
            for round in 1..=650u32 {
                if round > 1 {
                    m.open_round(Actor::Leader, round, t)?;
                }
                t += TimeDelta::seconds(1);
                say(m, &format!("r{round}-l"), Speaker::Leader, t);
                for g in 1..=3u8 {
                    t += TimeDelta::seconds(1);
                    say(m, &format!("r{round}-g{g}"), Speaker::Guest(g), t);
                }
            }
            t += TimeDelta::seconds(1);
            m.raise_hand("h2", 2, "Follow-up", t)?;
            m.decide_hands(
                Actor::Leader,
                "hd2",
                &[HandDecision {
                    seat: 2,
                    action: HandAction::Defer,
                    note: String::new(),
                }],
                t,
            )?;
            m.open_round(Actor::Leader, 651, t)?;
            t += TimeDelta::seconds(1);
            say(m, "r651-l", Speaker::Leader, t);
            Ok(())
        })
        .unwrap();

        assert!(meeting.events().len() >= 2_600);

        let state = MeetingActivity::read(&meeting);
        assert_eq!(activity(&state, Speaker::Leader), Activity::Speaking);
        assert_eq!(activity(&state, Speaker::Guest(1)), Activity::Working);
        assert_eq!(activity(&state, Speaker::Guest(2)), Activity::Working);
        assert_eq!(state.hand_reason(2), Some("Follow-up"));
        assert_eq!(state.hand_reason(1), None);

        let messages = discussion(&meeting);
        assert!(messages.len() >= 2_600);
        let mut window = DiscussionWindow::default();
        window.sync(messages.len(), true);
        let (start_ix, hidden) = window.slice();
        assert_eq!(messages.len() - start_ix, INITIAL_WINDOW_ROWS);
        assert_eq!(hidden, messages.len() - INITIAL_WINDOW_ROWS);
        assert_eq!(messages[start_ix..].last().unwrap().text, "Msg r651-l");

        assert!(window.show_earlier());
        let (after_earlier, hidden_after) = window.slice();
        assert_eq!(hidden_after, hidden - EARLIER_WINDOW_STEP);
        assert_eq!(after_earlier, start_ix - EARLIER_WINDOW_STEP);

        // New arrivals while scrolled up preserve the top of the window.
        window.sync(messages.len() + 5, false);
        assert_eq!(window.slice().0, after_earlier);

        // Expanding to the start leaves no hidden rows.
        while window.show_earlier() {}
        assert_eq!(window.slice(), (0, 0));
    }
}

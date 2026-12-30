//! The chat view of a leader pane: a read-only mirror of the leader's Claude Code conversation,
//! read from the transcript the session's status line reported. The CLI keeps running in its
//! terminal, hidden while chat is shown. Reads run on the background executor, only while a
//! chat view is on screen.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
};

use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, LineCap, LineJoin, ParentElement,
    PathBuilder, PathStyle, ScrollHandle, StatefulInteractiveElement, StrokeOptions, Styled, Task,
    Window, canvas, div, point, prelude::FluentBuilder, px,
};
use roomia_core::{chat::transcript::Unsupported, settings::LeaderViewMode};

use super::{
    RoomiaApp, Tab, hsla,
    widgets::{
        chat::{ChatCtx, ChatEvent, Emit, chat_body, hide_content_toggle, report_scroll},
        wrapped_tip,
    },
};
use crate::state::{
    Details,
    chat::ChatState,
    leader_chat::{CHAT_PROGRAM, LEADER_JOB, TailRead, TranscriptTail, view_mode},
};
use crate::theme::Color;

/// Base beat of the transcript read, before the hardware throttling of `poll_every`.
const POLL_MS: u64 = 500;

/// The chat of one pane.
struct Follow {
    state: ChatState,
    scroll: ScrollHandle,
    /// The transcript the session reported, `None` until it has.
    path: Option<PathBuf>,
    /// The reader of `path`. Only the background executor locks it.
    tail: Option<Arc<Mutex<TranscriptTail>>>,
    /// Tells this reader apart from an earlier one of the same room.
    generation: u64,
    /// The start of a long transcript was not read.
    truncated: bool,
}

/// The chat views of the leader panes.
#[derive(Default)]
pub(super) struct LeaderChats {
    /// The panes whose chat is on screen, by room.
    panes: HashMap<PathBuf, Follow>,
    /// The header button's choice, by room. It lasts until the app closes.
    chosen: HashMap<PathBuf, LeaderViewMode>,
    /// The transcript each pane's session last reported.
    transcripts: HashMap<PathBuf, PathBuf>,
    /// The panes that went back to their terminal, by room: the transcript that could not be
    /// shown and why. It holds until the session reports another one or the user asks again,
    /// so the view does not flip back and forth.
    fallbacks: HashMap<PathBuf, (PathBuf, Unsupported)>,
    /// Window width at the last render, for the bubble widths.
    window_width: f32,
    next_generation: u64,
    /// The reading task is alive.
    running: bool,
    task: Option<Task<()>>,
}

impl LeaderChats {
    /// Drops what belonged to the former session of the pane of `room`.
    pub(super) fn forget(&mut self, room: &Path) {
        self.panes.remove(room);
        self.transcripts.remove(room);
        self.fallbacks.remove(room);
    }

    pub(super) fn set_hide_content(&mut self, hide: bool) {
        for follow in self.panes.values_mut() {
            follow.state.hide_content = hide;
        }
    }

    /// The readers to run in one beat.
    fn jobs(&self) -> Vec<(PathBuf, u64, Arc<Mutex<TranscriptTail>>)> {
        self.panes
            .iter()
            .filter_map(|(room, follow)| {
                let tail = follow.tail.clone()?;
                Some((room.clone(), follow.generation, tail))
            })
            .collect()
    }
}

impl RoomiaApp {
    /// Whether the pane of `room` shows the chat view instead of its terminal.
    pub(super) fn shows_leader_chat(&self, room: &Path) -> bool {
        !self.shows_planning(room)
            && self.wants_leader_chat(room)
            && self.leader_chat_fallback(room).is_none()
    }

    /// Why the pane of `room` cannot show the chat of its current transcript.
    fn leader_chat_fallback(&self, room: &Path) -> Option<Unsupported> {
        let (path, reason) = self.leader_chats.fallbacks.get(room)?;
        (self.leader_chats.transcripts.get(room) == Some(path)).then_some(*reason)
    }

    /// The line over a terminal that stands in for the chat.
    pub(super) fn leader_chat_fallback_line(&self, room: &Path) -> Option<AnyElement> {
        let reason = self
            .leader_chat_fallback(room)
            .filter(|_| self.wants_leader_chat(room))?;
        let s = &self.theme.sizes;
        Some(
            div()
                .flex_none()
                .px(px(s.pad))
                .py(px(s.tiny))
                .text_size(px(s.text_small))
                .text_color(hsla(self.theme.colors.warn))
                .child(words::fallback(reason))
                .into_any_element(),
        )
    }

    /// Whether the pane of `room` is set to the chat view.
    fn wants_leader_chat(&self, room: &Path) -> bool {
        let Some(pane) = self.leaders.get(room) else {
            return false;
        };
        let of_room = match self.pane_details(room) {
            Some(Details::Ready(details)) => details.leader_view,
            _ => None,
        };
        view_mode(
            &pane.program,
            self.leader_chats.chosen.get(room).copied(),
            of_room,
            &self.settings.leader.view,
        ) == LeaderViewMode::Chat
    }

    /// Matches the readers to the chat views on screen. Returns whether any remains.
    fn sync_leader_chats(&mut self) -> bool {
        for (room, pane) in &self.leaders {
            if let Some(path) = pane.status.as_ref().and_then(|s| s.transcript.as_ref())
                && self.leader_chats.transcripts.get(room) != Some(path)
            {
                self.leader_chats
                    .transcripts
                    .insert(room.clone(), path.clone());
            }
        }
        self.leader_chats
            .transcripts
            .retain(|room, _| self.leaders.contains_key(room));
        // The chair chat covers the panes.
        let wanted: Vec<PathBuf> = if self.shown_tab() == Tab::Leader && self.chat.is_none() {
            self.visible_pane_rooms()
                .into_iter()
                .filter(|room| self.shows_leader_chat(room))
                .collect()
        } else {
            Vec::new()
        };
        // Back to the terminal: it takes the keyboard again.
        if let Some(room) = self.shell.selected()
            && self.leader_chats.panes.contains_key(room)
            && !self.shows_leader_chat(room)
        {
            self.focus_pending = true;
        }
        self.leader_chats
            .panes
            .retain(|room, _| wanted.contains(room));
        for room in wanted {
            let path = self.leader_chats.transcripts.get(&room);
            let followed = self.leader_chats.panes.get(&room);
            if followed.is_some_and(|follow| follow.path.as_ref() == path) {
                continue;
            }
            self.leader_chats.next_generation += 1;
            let follow = Follow {
                state: self.previews.new_state(&room, LEADER_JOB, ""),
                scroll: ScrollHandle::new(),
                path: path.cloned(),
                tail: path.map(|path| Arc::new(Mutex::new(TranscriptTail::new(path)))),
                generation: self.leader_chats.next_generation,
                truncated: false,
            };
            let selected = self.shell.selected() == Some(room.as_path());
            if self.leader_chats.panes.insert(room, follow).is_none() && selected {
                // The terminal left the screen: the keyboard leaves it too.
                self.focus_pending = true;
            }
        }
        !self.leader_chats.panes.is_empty()
    }

    /// Starts the reading task when a chat view is on screen and none runs; called on render.
    /// No chat view means nothing is read.
    pub(super) fn drive_leader_chats(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.leader_chats.window_width = f32::from(window.viewport_size().width);
        if !self.sync_leader_chats() || self.leader_chats.running {
            return;
        }
        self.leader_chats.running = true;
        self.leader_chats.task = Some(cx.spawn(async move |this, cx| {
            let mut first = true;
            loop {
                if !first {
                    let Ok(every) = this.read_with(cx, |app, _| app.poll_every(POLL_MS)) else {
                        return;
                    };
                    cx.background_executor().timer(every).await;
                }
                first = false;
                let jobs = this.update(cx, |app, _| {
                    let any = app.sync_leader_chats();
                    app.leader_chats.running = any;
                    any.then(|| app.leader_chats.jobs())
                });
                let Ok(Some(jobs)) = jobs else {
                    return;
                };
                for (room, generation, tail) in jobs {
                    let read = cx
                        .background_executor()
                        .spawn(async move {
                            tail.lock()
                                .unwrap_or_else(|poison| poison.into_inner())
                                .read()
                        })
                        .await;
                    let applied = this.update(cx, |app, cx| {
                        if app.apply_leader_read(&room, generation, read) {
                            cx.notify();
                        }
                    });
                    if applied.is_err() {
                        return;
                    }
                }
            }
        }));
    }

    /// Applies one read, unless its reader is gone. Returns whether the view changed.
    fn apply_leader_read(&mut self, room: &Path, generation: u64, read: TailRead) -> bool {
        let live = self.leader_state(room) == Some(true);
        let Some(follow) = self
            .leader_chats
            .panes
            .get_mut(room)
            .filter(|follow| follow.generation == generation)
        else {
            return false;
        };
        if let Some(reason) = read.fallback {
            // A reader without a path never runs.
            let Some(path) = follow.path.clone() else {
                return false;
            };
            self.leader_chats
                .fallbacks
                .insert(room.to_owned(), (path, reason));
            return true;
        }
        let before = follow.truncated;
        if read.outcome.reset {
            follow.truncated = false;
        }
        follow.truncated |= read.skipped;
        let mut changed = follow.state.apply(read.outcome);
        // An ended leader thinks no more.
        changed |= follow.state.drop_thinking(live);
        changed || before != follow.truncated
    }

    /// The chat view of the pane of `room`, `None` while it shows the terminal.
    pub(super) fn leader_chat_body(
        &self,
        room: &Path,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pane = self.leaders.get(room)?;
        let follow = self.leader_chats.panes.get(room)?;
        if !self.shows_leader_chat(room) {
            return None;
        }
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let sidebar = if self.sidebar_open {
            s.sidebar_width
        } else {
            0.0
        };
        let pane_width =
            (self.leader_chats.window_width - sidebar).max(0.0) * self.pane_share(room);
        // Less the margins of the canvas, the pane and the chat box.
        let width =
            pane_width - 2.0 * (s.gap + s.tiny) - 2.0 * (s.pad_small + s.tiny) - 2.0 * s.pad_small;
        let this = cx.entity().downgrade();
        let key = room.to_owned();
        let emit: Emit = Rc::new(move |event, _, app| {
            let _ = this.update(app, |app, cx| app.leader_chat_event(&key, event, cx));
        });
        let ctx = ChatCtx {
            theme,
            fonts: &self.fonts,
            usable_width: width.max(0.0),
            agent_name: &pane.launch.account,
            prompt_name: Some(words::you()),
            frame: self.motion_frame.clone(),
            emit,
        };
        let note = |text: &'static str| {
            div()
                .flex_none()
                .px(px(s.pad))
                .py(px(s.tiny))
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(text)
        };
        let bar = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .py(px(s.tiny))
            .border_b_1()
            .border_color(hsla(c.line))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(words::read_only()),
            )
            .child(hide_content_toggle(&ctx, follow.state.hide_content));
        let body = if follow.path.is_none() {
            note(words::waiting()).into_any_element()
        } else if !follow.state.is_empty() {
            chat_body(&ctx, &follow.state, &follow.scroll)
        } else {
            note(words::empty()).into_any_element()
        };
        Some(
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(bar)
                .when(follow.truncated, |el| el.child(note(words::older_hidden())))
                .child(body)
                .into_any_element(),
        )
    }

    fn leader_chat_event(&mut self, room: &Path, event: ChatEvent, cx: &mut Context<Self>) {
        if event == ChatEvent::ToggleHideContent {
            self.toggle_hide_content();
            cx.notify();
            return;
        }
        if let ChatEvent::Open(target) = event {
            self.open_tag(room, target, cx);
            return;
        }
        let Some(follow) = self.leader_chats.panes.get_mut(room) else {
            return;
        };
        match event {
            ChatEvent::ToggleRow(id) => {
                follow.state.toggle(&id);
                cx.notify();
            }
            ChatEvent::ScrollToBottom => {
                follow.state.follow();
                follow.scroll.scroll_to_bottom();
                cx.notify();
            }
            ChatEvent::Scrolled => {
                let before = (follow.state.follow_tail, follow.state.new_messages);
                report_scroll(&mut follow.state, &follow.scroll);
                if before != (follow.state.follow_tail, follow.state.new_messages) {
                    cx.notify();
                }
            }
            // Nothing else is drawn in a read-only view.
            _ => {}
        }
    }

    /// The pane header's segmented switch between the chat and the terminal view, with the
    /// divider that sets it apart from Planning. Sizes are those of `.seg` in the mockup.
    pub(super) fn leader_view_button(
        &self,
        room: &Path,
        program: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let c = &self.theme.colors;
        let supported = program == CHAT_PROGRAM;
        // Neither is selected while Planning is on screen.
        let shown = (!self.shows_planning(room)).then(|| {
            if supported && self.shows_leader_chat(room) {
                LeaderViewMode::Chat
            } else {
                LeaderViewMode::Terminal
            }
        });
        let chat_tip = if supported {
            words::show_chat()
        } else {
            words::claude_only()
        };
        let chat = self.leader_view_segment(
            room,
            LeaderViewMode::Chat,
            chat_tip,
            shown == Some(LeaderViewMode::Chat),
            supported,
            cx,
        );
        let terminal = self.leader_view_segment(
            room,
            LeaderViewMode::Terminal,
            words::show_terminal(),
            shown == Some(LeaderViewMode::Terminal),
            true,
            cx,
        );
        div()
            .flex_none()
            .flex()
            .items_center()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .p(px(3.))
                    .rounded(px(SEG_RADIUS))
                    .bg(hsla(c.sidebar))
                    .child(chat)
                    .child(terminal),
            )
            .child(div().w(px(1.)).h(px(16.)).mx(px(2.)).bg(hsla(c.line)))
            .into_any_element()
    }

    fn leader_view_segment(
        &self,
        room: &Path,
        mode: LeaderViewMode,
        tip: &'static str,
        selected: bool,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        // `--ink` and `--quiet` of the mockup.
        let ink = mix(c.text, c.accent_3, 0.73);
        let quiet = c.text.alpha(0.06);
        let hover = c.hover;
        let id = match mode {
            LeaderViewMode::Chat => "leader-view-chat",
            LeaderViewMode::Terminal => "leader-view-terminal",
        };
        let room = room.to_owned();
        div()
            .id(id)
            .flex_none()
            .px(px(10.))
            .py(px(4.))
            .rounded(px(SEG_RADIUS * 0.72))
            .text_color(hsla(if selected { ink } else { c.muted }))
            .when(selected, |el| el.bg(hsla(hover)))
            .when(!enabled, |el| el.opacity(0.65))
            .when(enabled, |el| {
                el.cursor_pointer()
                    .when(!selected, |el| {
                        el.hover(move |style| style.text_color(hsla(ink)).bg(hsla(quiet)))
                    })
                    .active(move |style| style.bg(hsla(hover)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_leader_view(&room, mode, window, cx);
                    }))
            })
            .tooltip(wrapped_tip(
                tip.into(),
                theme.clone(),
                self.fonts.ui.clone(),
                theme.sizes.chair_tooltip_width,
            ))
            .child(view_glyph(mode))
            .into_any_element()
    }

    /// Shows the terminal of the pane of `room`, where the person has to act.
    pub(super) fn show_leader_terminal(&mut self, room: &Path, cx: &mut Context<Self>) {
        self.leader_chats
            .chosen
            .insert(room.to_owned(), LeaderViewMode::Terminal);
        if self.shell.selected() == Some(room) {
            self.focus_pending = true;
        }
        cx.notify();
    }

    fn set_leader_view(
        &mut self,
        room: &Path,
        next: LeaderViewMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.leave_planning(room);
        self.leader_chats.chosen.insert(room.to_owned(), next);
        // Asking for the chat again reads the transcript anew.
        if next == LeaderViewMode::Chat {
            self.leader_chats.fallbacks.remove(room);
        }
        if self.shell.selected() == Some(room) {
            self.focus_leader_pane(window, cx);
        }
        cx.notify();
    }
}

/// `--r` of the mockup: the corner of the segmented switch.
const SEG_RADIUS: f32 = 9.0;
/// Side of the switch's icons.
const SEG_ICON: f32 = 15.0;

/// `color-mix(in srgb, a share, b)` for opaque colours.
fn mix(a: Color, b: Color, share: f32) -> Color {
    let channel =
        |a: u8, b: u8| (f32::from(a) * share + f32::from(b) * (1.0 - share)).round() as u8;
    Color {
        r: channel(a.r, b.r),
        g: channel(a.g, b.g),
        b: channel(a.b, b.b),
        a: 1.0,
    }
}

/// The mockup's `chat` and `terminal` icons (`design.js`, 24 unit box, stroke 1.7), drawn in the
/// text colour of the button so they follow its hover.
fn view_glyph(mode: LeaderViewMode) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let unit = SEG_ICON / 24.0;
            let o = |x: f32, y: f32| bounds.origin + point(px(x * unit), px(y * unit));
            let width = 1.7 * unit;
            let mut p =
                PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
                    line_width: width,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    miter_limit: 4.,
                }));
            match mode {
                LeaderViewMode::Chat => {
                    p.move_to(o(6., 4.));
                    p.line_to(o(18., 4.));
                    p.curve_to(o(21., 7.), o(21., 4.));
                    p.line_to(o(21., 16.));
                    p.curve_to(o(18., 18.), o(21., 18.));
                    p.line_to(o(9., 18.));
                    p.line_to(o(4., 21.));
                    p.line_to(o(4., 7.));
                    p.curve_to(o(6., 4.), o(4., 4.));
                    p.move_to(o(8., 9.));
                    p.line_to(o(17., 9.));
                    p.move_to(o(8., 13.));
                    p.line_to(o(13., 13.));
                }
                LeaderViewMode::Terminal => {
                    p.move_to(o(3., 4.));
                    p.line_to(o(21., 4.));
                    p.line_to(o(21., 20.));
                    p.line_to(o(3., 20.));
                    p.line_to(o(3., 4.));
                    p.move_to(o(7., 9.));
                    p.line_to(o(10., 12.));
                    p.line_to(o(7., 15.));
                    p.move_to(o(13., 15.));
                    p.line_to(o(17., 15.));
                }
            }
            if let Ok(path) = p.build() {
                let color = window.text_style().color;
                window.paint_path(path, color);
            }
        },
    )
    .size(px(SEG_ICON))
    .flex_none()
}

mod words {
    use roomia_core::chat::transcript::Unsupported;
    use roomia_i18n::t;

    pub fn fallback(reason: Unsupported) -> String {
        let reason = match reason {
            Unsupported::Unreadable => t(
                "leader_chat.unreadable",
                "The conversation transcript cannot be read",
            ),
            Unsupported::Malformed => t(
                "leader_chat.fallback.malformed",
                "A transcript record is damaged",
            ),
            Unsupported::TooLarge => t(
                "leader_chat.fallback.too_large",
                "A transcript record is too large to read",
            ),
            Unsupported::TooLong => t(
                "leader_chat.fallback.too_long",
                "A message is too long to show in full",
            ),
            Unsupported::UnknownRecord => t(
                "leader_chat.fallback.unknown_record",
                "The transcript has a record the chat does not know",
            ),
            Unsupported::UnknownContent => t(
                "leader_chat.fallback.unknown_content",
                "A message has content the chat does not know",
            ),
            Unsupported::Mismatch => t(
                "leader_chat.fallback.mismatch",
                "A message would not match the original",
            ),
            Unsupported::Interactive => t(
                "leader_chat.fallback.interactive",
                "Claude Code asked something only the terminal shows",
            ),
            Unsupported::ShellCommand => t(
                "leader_chat.fallback.shell_command",
                "A ! command was run, which the chat does not show",
            ),
            Unsupported::Attachment => t(
                "leader_chat.fallback.attachment",
                "A message has an attachment the chat cannot show",
            ),
        };
        t("leader_chat.fallback", "Showing the terminal. {reason}.").replace("{reason}", reason)
    }

    pub fn read_only() -> &'static str {
        t(
            "leader_chat.read_only",
            "Read-only mirror. The CLI runs in its terminal: type and answer its prompts there.",
        )
    }
    pub fn waiting() -> &'static str {
        t(
            "leader_chat.waiting",
            "Waiting for Claude Code to report this session. The chat needs `roomia statusline` as its status line.",
        )
    }
    pub fn empty() -> &'static str {
        t("leader_chat.empty", "No messages yet")
    }
    pub fn older_hidden() -> &'static str {
        t("leader_chat.older_hidden", "Older messages are not shown")
    }
    pub fn you() -> &'static str {
        t("leader_chat.you", "You")
    }
    pub fn show_chat() -> &'static str {
        t("leader_chat.show_chat", "Show as chat")
    }
    pub fn show_terminal() -> &'static str {
        t("leader_chat.show_terminal", "Show the terminal")
    }
    pub fn claude_only() -> &'static str {
        t(
            "leader_chat.claude_only",
            "The chat view works only with Claude Code in this version",
        )
    }
}

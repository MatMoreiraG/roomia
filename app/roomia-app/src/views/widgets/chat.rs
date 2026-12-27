//! Drawing of the chair chat: bubbles, collapsed command and file rows, the thinking dots, the
//! scroll container and the header. Stateless helpers over `ChatState` and the theme; clicks
//! come out as [`ChatEvent`]s through the `emit` callback of [`ChatCtx`].

use std::{
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, App, Bounds, ClickEvent, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, canvas,
    div, fill, point, prelude::FluentBuilder, px, size,
};

use super::{Fonts, hsla};
use crate::{
    state::chat::{ChatRow, ChatState},
    theme::{Color, Theme},
    views::{MotionFrame, motion},
};
use roomia_core::chat::{ChatItem, ChatKind, CommandStatus, FileOp};

mod words {
    use roomia_i18n::t;

    pub fn who_leader() -> &'static str {
        t("widget_chat.who_leader", "Task")
    }
    pub fn thinking() -> &'static str {
        t("widget_chat.thinking", "thinking")
    }
    pub fn unexpected() -> &'static str {
        t("widget_chat.unexpected", "• unexpected")
    }
    pub fn exit_code(code: &str) -> String {
        t("widget_chat.exit_code", "exit {code}").replace("{code}", code)
    }
    pub fn load_earlier() -> &'static str {
        t("widget_chat.load_earlier", "Load earlier")
    }
    pub fn new_messages() -> &'static str {
        t("widget_chat.new_messages", "New messages")
    }
    pub fn hide_content() -> &'static str {
        t("widget_chat.hide_content", "Hide content")
    }
    pub fn stop_job() -> &'static str {
        t("widget_chat.stop_job", "Stop job")
    }
    pub fn status_requested() -> &'static str {
        t("widget_chat.status.requested", "requested")
    }
    pub fn status_running() -> &'static str {
        t("widget_chat.status.running", "running")
    }
    pub fn status_completed() -> &'static str {
        t("widget_chat.status.completed", "completed")
    }
    pub fn status_failed() -> &'static str {
        t("widget_chat.status.failed", "failed")
    }
    pub fn status_denied() -> &'static str {
        t("widget_chat.status.denied", "denied")
    }
    pub fn status_unknown() -> &'static str {
        t("widget_chat.status.unknown", "unknown")
    }
}

/// Below this usable width bubbles take the full width and carry a small label.
pub const COMPACT_BELOW: f32 = 480.0;
/// Number of typing dots.
pub const DOTS: usize = 3;
/// Pixels from the end within which the view counts as at the bottom.
pub const BOTTOM_SLACK: f32 = 2.0;

/// What a click in the chat asks for. The owner of the view handles it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatEvent {
    /// Expand or collapse the row with this id (`ChatState::toggle`).
    ToggleRow(String),
    /// Jump to the end and follow again (`ChatState::follow`).
    ScrollToBottom,
    /// Read the log content before the first item.
    LoadEarlier,
    /// Open the diff of a file change (the path). Not drawn yet; reserved.
    #[allow(dead_code)]
    OpenDiff(String),
    Back,
    StopJob,
    ToggleHideContent,
    /// The user scrolled the list; call [`report_scroll`].
    Scrolled,
}

pub type Emit = Rc<dyn Fn(ChatEvent, &mut Window, &mut App)>;

/// What the helpers need besides the state.
#[derive(Clone)]
pub struct ChatCtx<'a> {
    pub theme: &'a Theme,
    pub fonts: &'a Fonts,
    /// Width of the chat area in pixels.
    pub usable_width: f32,
    /// Name of the agent shown on compact bubbles.
    pub agent_name: &'a str,
    /// Name shown on compact prompt bubbles; "Task" when `None`.
    pub prompt_name: Option<&'a str>,
    pub frame: Rc<MotionFrame>,
    pub emit: Emit,
}

impl ChatCtx<'_> {
    fn compact(&self) -> bool {
        is_compact(self.usable_width)
    }

    fn click(&self, event: ChatEvent) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        let emit = self.emit.clone();
        move |_, window, cx| emit(event.clone(), window, cx)
    }
}

// ---- logic ----

pub fn is_compact(usable_width: f32) -> bool {
    usable_width < COMPACT_BELOW
}

/// Width of a bubble: the theme's width, or the whole width when compact.
pub fn bubble_width(theme: &Theme, usable_width: f32) -> f32 {
    if is_compact(usable_width) {
        usable_width
    } else {
        theme.chat.bubble_width(usable_width)
    }
}

pub fn status_glyph(status: CommandStatus) -> &'static str {
    match status {
        CommandStatus::Requested => "○",
        CommandStatus::Running => "▶",
        CommandStatus::Completed => "✓",
        CommandStatus::Failed => "✗",
        CommandStatus::Denied => "⊘",
        CommandStatus::Unknown => "?",
    }
}

pub fn status_label(status: CommandStatus) -> &'static str {
    match status {
        CommandStatus::Requested => words::status_requested(),
        CommandStatus::Running => words::status_running(),
        CommandStatus::Completed => words::status_completed(),
        CommandStatus::Failed => words::status_failed(),
        CommandStatus::Denied => words::status_denied(),
        CommandStatus::Unknown => words::status_unknown(),
    }
}

pub fn op_glyph(op: FileOp) -> &'static str {
    match op {
        FileOp::Add => "+",
        FileOp::Modify => "~",
        FileOp::Delete => "−",
    }
}

/// `+n -m` for the counts that are known.
pub fn diff_stat(additions: Option<u64>, deletions: Option<u64>) -> String {
    let mut parts = Vec::new();
    if let Some(n) = additions {
        parts.push(format!("+{n}"));
    }
    if let Some(m) = deletions {
        parts.push(format!("-{m}"));
    }
    parts.join(" ")
}

/// Index of the lit dot after `elapsed`.
pub fn dot_index(elapsed: Duration, dot_ms: u64) -> usize {
    let step = dot_ms.max(1) as u128;
    ((elapsed.as_millis() / step) % DOTS as u128) as usize
}

/// Time until the lit dot moves on.
pub fn until_next_dot(elapsed: Duration, dot_ms: u64) -> Duration {
    let step = dot_ms.max(1) as u128;
    let left = step - elapsed.as_millis() % step;
    Duration::from_millis(left as u64)
}

/// Whether the view shows the end of the content: `offset_y` is the scroll offset (zero or
/// negative) and `max_y` the most it can scroll.
pub fn at_bottom(offset_y: f32, max_y: f32) -> bool {
    max_y <= 0.0 || -offset_y >= max_y - BOTTOM_SLACK
}

/// Feeds the scroll container's position into the state. Call when [`ChatEvent::Scrolled`]
/// arrives.
pub fn report_scroll(state: &mut ChatState, handle: &ScrollHandle) {
    let offset = f32::from(handle.offset().y);
    let max = f32::from(handle.max_offset().y);
    state.set_scroll(-offset, at_bottom(offset, max));
}

/// `1:05`, `1:02:03`.
pub fn format_elapsed(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

// ---- rows ----

fn text_div(_ctx: &ChatCtx, size_px: f32, color: Color) -> Div {
    div().text_size(px(size_px)).text_color(hsla(color))
}

/// A message bubble; leader on the right, agent on the left.
pub fn bubble(ctx: &ChatCtx, leader: bool, text: &str, final_: bool) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let width = bubble_width(theme, ctx.usable_width);
    let fill_color = if leader {
        theme.leader_bubble()
    } else {
        theme.agent_bubble()
    };
    let who = if leader {
        ctx.prompt_name.unwrap_or(words::who_leader())
    } else {
        ctx.agent_name
    };
    let body = div()
        .w(px(width))
        .max_w_full()
        .flex()
        .flex_col()
        .gap(px(theme.sizes.tiny))
        .px(px(theme.sizes.pad))
        .py(px(theme.sizes.pad_small))
        .rounded(px(theme.radii.button))
        .bg(hsla(fill_color))
        .border_1()
        .border_color(hsla(if final_ { c.accent } else { c.line_soft }))
        .when(ctx.compact(), |el| {
            el.child(text_div(ctx, theme.sizes.text_small, c.muted).child(who.to_owned()))
        })
        .child(
            text_div(ctx, theme.sizes.text_label, theme.bubble_text())
                .line_height(px(theme.chat.line_height))
                .child(SharedString::from(text.to_owned())),
        );
    div()
        .w_full()
        .flex()
        .when(leader, |el| el.justify_end())
        .child(body)
        .into_any_element()
}

/// The parts of the collapsed one-line form of a command or file change.
struct Line {
    glyph: &'static str,
    text: String,
    meta: String,
    deviation: bool,
    /// Tint for rows that stand out: `Some(true)` bad, `Some(false)` warn.
    alert: Option<bool>,
}

fn line_of(item: &ChatItem) -> Option<Line> {
    match &item.kind {
        ChatKind::Command {
            command,
            status,
            exit_code,
            deviation,
        } => {
            let mut meta = status_label(*status).to_owned();
            if let Some(code) = exit_code {
                meta.push_str(&format!(" · {}", words::exit_code(&code.to_string())));
            }
            Some(Line {
                glyph: status_glyph(*status),
                text: command.lines().next().unwrap_or("").to_owned(),
                meta,
                deviation: *deviation,
                alert: match (status, deviation) {
                    (CommandStatus::Denied, _) => Some(true),
                    (_, true) => Some(false),
                    _ => None,
                },
            })
        }
        ChatKind::FileChange {
            path,
            op,
            additions,
            deletions,
        } => Some(Line {
            glyph: op_glyph(*op),
            text: path.clone(),
            meta: diff_stat(*additions, *deletions),
            deviation: false,
            alert: None,
        }),
        _ => None,
    }
}

/// A command or file row opens on click to show its full text.
fn line_toggles(item: &ChatItem) -> bool {
    matches!(
        item.kind,
        ChatKind::Command { .. } | ChatKind::FileChange { .. }
    )
}

/// A collapsed command or file row. `expanded` shows the full command in mono.
fn item_line(ctx: &ChatCtx, id: &str, item: &ChatItem, expanded: bool) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let Some(line) = line_of(item) else {
        return div().into_any_element();
    };
    let tone = match line.alert {
        Some(true) => c.bad,
        Some(false) => c.warn,
        None => c.muted,
    };
    let full = match &item.kind {
        ChatKind::Command { command, .. } if expanded => Some(command.clone()),
        ChatKind::FileChange { path, .. } if expanded => Some(path.clone()),
        _ => None,
    };
    let head = div()
        .flex()
        .items_center()
        .gap(px(theme.sizes.icon_gap))
        .child(div().flex_none().child(line.glyph))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(SharedString::from(line.text)),
        )
        .when(!line.meta.is_empty(), |el| {
            el.child(
                div()
                    .flex_none()
                    .text_size(px(theme.sizes.text_small))
                    .text_color(hsla(c.faint))
                    .child(SharedString::from(line.meta)),
            )
        })
        .when(line.deviation, |el| {
            el.child(
                div()
                    .flex_none()
                    .text_size(px(theme.sizes.text_small))
                    .text_color(hsla(c.warn))
                    .child(words::unexpected()),
            )
        });
    let stand_out = line.alert.is_some();
    div()
        .id(SharedString::from(format!("chat-item-{id}")))
        .w(px(
            bubble_width(theme, ctx.usable_width).max(ctx.usable_width * 0.9)
        ))
        .max_w_full()
        .flex()
        .flex_col()
        .gap(px(theme.sizes.tiny))
        .px(px(theme.sizes.pad_small))
        .py(px(theme.sizes.tiny))
        .rounded(px(theme.radii.button))
        .text_size(px(theme.sizes.text_small))
        .text_color(hsla(tone))
        .when(stand_out, |el| {
            el.bg(hsla(c.raised)).border_1().border_color(hsla(tone))
        })
        .when(line_toggles(item), |el| {
            el.cursor_pointer()
                .on_click(ctx.click(ChatEvent::ToggleRow(id.to_owned())))
        })
        .child(head)
        .when_some(full, |el, command| {
            el.child(
                div()
                    .font(ctx.fonts.mono.clone())
                    .text_color(hsla(c.text))
                    .whitespace_normal()
                    .child(SharedString::from(command)),
            )
        })
        .into_any_element()
}

/// A folded group such as "3 commands, 2 files"; its items show when expanded.
fn summary_row(
    ctx: &ChatCtx,
    id: &str,
    label: &str,
    expanded: bool,
    items: &[ChatItem],
) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let head = div()
        .id(SharedString::from(format!("chat-group-{id}")))
        .flex()
        .items_center()
        .gap(px(theme.sizes.icon_gap))
        .px(px(theme.sizes.pad_small))
        .py(px(theme.sizes.tiny))
        .rounded(px(theme.radii.button))
        .cursor_pointer()
        .text_size(px(theme.sizes.text_small))
        .text_color(hsla(c.muted))
        .hover(|style| style.bg(hsla(c.hover)))
        .on_click(ctx.click(ChatEvent::ToggleRow(id.to_owned())))
        .child(if expanded { "▾" } else { "▸" })
        .child(SharedString::from(label.to_owned()));
    div()
        .w_full()
        .flex()
        .flex_col()
        .child(head)
        .when(expanded, |el| {
            el.child(
                div()
                    .pl(px(theme.sizes.pad))
                    .flex()
                    .flex_col()
                    .children(items.iter().map(|item| {
                        let id = crate::state::chat::row_id(item);
                        item_line(ctx, &id, item, false)
                    })),
            )
        })
        .into_any_element()
}

/// `thinking` and three dots. The lit dot moves every `dot_ms`; the next repaint is only
/// requested while the dots are on screen and motion is on.
pub fn thinking(ctx: &ChatCtx) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let dot_ms = theme.chat.dot_ms;
    let frame = ctx.frame.clone();
    let diameter = theme.sizes.text_small * 0.5;
    let (lit, dim) = (c.muted, c.faint);
    let dots = canvas(
        move |bounds, window, cx| {
            let visible = !bounds.is_empty()
                && window.is_visible()
                && bounds.intersects(&window.content_mask().bounds);
            let moving = visible && !cx.reduce_motion() && motion::moving();
            if !moving {
                return (None, visible);
            }
            let start = window.use_keyed_state("thinking-start", cx, |_, _| Instant::now());
            let now = Instant::now();
            let elapsed = now.duration_since(*start.read(cx));
            (
                Some((
                    dot_index(elapsed, dot_ms),
                    now + until_next_dot(elapsed, dot_ms),
                )),
                visible,
            )
        },
        move |bounds, (state, visible), window, _| {
            if !visible {
                return;
            }
            let gap = diameter;
            let y = bounds.origin.y + (bounds.size.height - px(diameter)) * 0.5;
            for i in 0..DOTS {
                let color = match state {
                    Some((index, _)) if index == i => lit,
                    None if i == DOTS - 1 => lit,
                    _ => dim,
                };
                let x = bounds.origin.x + px(i as f32 * (diameter + gap));
                let dot = Bounds::new(point(x, y), size(px(diameter), px(diameter)));
                window.paint_quad(fill(dot, hsla(color)).corner_radii(px(diameter * 0.5)));
            }
            if let Some((_, wake)) = state {
                frame.painted(wake);
            }
        },
    )
    .w(px(DOTS as f32 * diameter * 2.0))
    .h(px(theme.sizes.text_small));
    div()
        .flex()
        .items_center()
        .gap(px(theme.sizes.icon_gap))
        .px(px(theme.sizes.pad_small))
        .text_size(px(theme.sizes.text_small))
        .text_color(hsla(c.muted))
        .child(words::thinking())
        .child(dots)
        .into_any_element()
}

/// One row of the chat.
pub fn chat_row(ctx: &ChatCtx, state: &ChatState, row: &ChatRow) -> AnyElement {
    match row {
        ChatRow::Summary {
            id,
            expanded,
            items,
            ..
        } => {
            let label = row.label().unwrap_or_default();
            summary_row(ctx, id, &label, *expanded, items)
        }
        ChatRow::Item { id, item } => match &item.kind {
            ChatKind::LeaderMessage { text } => bubble(ctx, true, text, false),
            ChatKind::AgentMessage { text, final_ } => bubble(ctx, false, text, *final_),
            ChatKind::Thinking => thinking(ctx),
            ChatKind::Command { .. } | ChatKind::FileChange { .. } => {
                // A lone item opens on click to show its full command or path.
                item_line(ctx, id, item, state.is_expanded(id))
            }
            ChatKind::Usage { .. } => div().into_any_element(),
        },
    }
}

/// The scrolling list of rows. It stays pinned to the end while `follow_tail`, and shows
/// "Load earlier" at the top and a "New messages" button over the bottom when `new_messages`.
/// Only the newest thinking marker animates; earlier ones are drawn static.
pub fn chat_body(ctx: &ChatCtx, state: &ChatState, scroll: &ScrollHandle) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let rows = state.rows();
    let thinking_at = if state.is_thinking() {
        rows.iter().rposition(|row| {
            matches!(row, ChatRow::Item { item, .. } if matches!(item.kind, ChatKind::Thinking))
        })
    } else {
        None
    };
    if state.follow_tail {
        scroll.scroll_to_bottom();
    }
    let emit = ctx.emit.clone();
    let list = div()
        .id("chat-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(scroll)
        .on_scroll(move |_, window, cx| emit(ChatEvent::Scrolled, window, cx))
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(theme.sizes.pad_small))
                .p(px(theme.sizes.pad))
                .when(state.earlier_history, |el| {
                    el.child(
                        div().w_full().flex().justify_center().child(
                            div()
                                .id("chat-load-earlier")
                                .px(px(theme.sizes.pad))
                                .py(px(theme.sizes.tiny))
                                .rounded(px(theme.radii.pill))
                                .cursor_pointer()
                                .text_size(px(theme.sizes.text_small))
                                .text_color(hsla(c.muted))
                                .border_1()
                                .border_color(hsla(c.line))
                                .hover(|style| style.bg(hsla(c.hover)))
                                .on_click(ctx.click(ChatEvent::LoadEarlier))
                                .child(words::load_earlier()),
                        ),
                    )
                })
                .children(rows.iter().enumerate().map(|(i, row)| {
                    if matches!(row, ChatRow::Item { item, .. } if matches!(item.kind, ChatKind::Thinking))
                        && thinking_at != Some(i)
                    {
                        div().into_any_element()
                    } else {
                        chat_row(ctx, state, row)
                    }
                })),
        );
    div()
        .relative()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(list)
        .when(state.new_messages, |el| {
            el.child(
                div()
                    .absolute()
                    .bottom(px(theme.sizes.pad))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        super::button(theme, "chat-new-messages", words::new_messages(), true)
                            .on_click(ctx.click(ChatEvent::ScrollToBottom)),
                    ),
            )
        })
        .into_any_element()
}

/// The text of the header.
pub struct HeaderInfo<'a> {
    pub chair: &'a str,
    pub agent: &'a str,
    pub role: &'a str,
    pub elapsed_secs: u64,
}

/// The labelled "Hide content" switch.
pub fn hide_content_toggle(ctx: &ChatCtx, on: bool) -> AnyElement {
    let theme = ctx.theme;
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(theme.sizes.icon_gap))
        .text_size(px(theme.sizes.text_small))
        .text_color(hsla(theme.colors.muted))
        .child(words::hide_content())
        .child(
            super::toggle(theme, "chat-hide-content", on)
                .on_click(ctx.click(ChatEvent::ToggleHideContent)),
        )
        .into_any_element()
}

/// Back arrow, title, elapsed time, "Stop job" and the "Hide content" toggle.
pub fn chat_header(ctx: &ChatCtx, state: &ChatState, info: &HeaderInfo) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let title = [info.chair, info.agent, info.role]
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" · ");
    div()
        .w_full()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(theme.sizes.pad))
        .px(px(theme.sizes.pad))
        .py(px(theme.sizes.pad_small))
        .border_b_1()
        .border_color(hsla(c.line_soft))
        .child(
            div()
                .id("chat-back")
                .flex_none()
                .px(px(theme.sizes.pad_small))
                .rounded(px(theme.radii.button))
                .cursor_pointer()
                .text_size(px(theme.sizes.text_label))
                .text_color(hsla(c.text))
                .hover(|style| style.bg(hsla(c.hover)))
                .on_click(ctx.click(ChatEvent::Back))
                .child("←"),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(theme.sizes.text_label))
                .font_weight(FontWeight::MEDIUM)
                .text_color(hsla(c.text))
                .child(SharedString::from(title)),
        )
        .child(
            div()
                .flex_none()
                .font(ctx.fonts.mono.clone())
                .text_size(px(theme.sizes.text_small))
                .text_color(hsla(c.faint))
                .child(SharedString::from(format_elapsed(info.elapsed_secs))),
        )
        .child(hide_content_toggle(ctx, state.hide_content))
        .child(
            super::button(theme, "chat-stop-job", words::stop_job(), false)
                .on_click(ctx.click(ChatEvent::StopJob)),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bubble_width_compact_and_wide() {
        let theme = Theme::default();
        assert_eq!(bubble_width(&theme, 400.0), 400.0);
        assert_eq!(bubble_width(&theme, 479.0), 479.0);
        assert_eq!(bubble_width(&theme, 600.0), 480.0);
        assert_eq!(bubble_width(&theme, 2000.0), theme.chat.bubble_max_width);
    }

    #[test]
    fn glyphs_and_labels_cover_every_status() {
        use CommandStatus::*;
        let all = [Requested, Running, Completed, Failed, Denied, Unknown];
        let labels: Vec<_> = all.iter().map(|s| status_label(*s)).collect();
        assert_eq!(
            labels,
            [
                "requested",
                "running",
                "completed",
                "failed",
                "denied",
                "unknown"
            ]
        );
        let mut glyphs: Vec<_> = all.iter().map(|s| status_glyph(*s)).collect();
        glyphs.sort();
        glyphs.dedup();
        assert_eq!(glyphs.len(), all.len());
    }

    #[test]
    fn diff_stat_shows_known_counts() {
        assert_eq!(diff_stat(Some(3), Some(1)), "+3 -1");
        assert_eq!(diff_stat(Some(3), None), "+3");
        assert_eq!(diff_stat(None, None), "");
    }

    #[test]
    fn dot_index_advances_and_wraps() {
        let ms = Duration::from_millis;
        assert_eq!(dot_index(ms(0), 350), 0);
        assert_eq!(dot_index(ms(349), 350), 0);
        assert_eq!(dot_index(ms(350), 350), 1);
        assert_eq!(dot_index(ms(1050), 350), 0);
        assert_eq!(dot_index(ms(5), 0), 2);
        assert_eq!(until_next_dot(ms(100), 350), ms(250));
        assert_eq!(until_next_dot(ms(350), 350), ms(350));
    }

    #[test]
    fn bottom_detection() {
        assert!(at_bottom(0.0, 0.0));
        assert!(at_bottom(-100.0, 100.0));
        assert!(at_bottom(-99.0, 100.0));
        assert!(!at_bottom(-50.0, 100.0));
    }

    #[test]
    fn elapsed_format() {
        assert_eq!(format_elapsed(65), "1:05");
        assert_eq!(format_elapsed(3723), "1:02:03");
    }
}

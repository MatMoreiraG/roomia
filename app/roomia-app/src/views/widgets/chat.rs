//! Drawing of the chair chat: message rows, activity folds, command and file rows, thinking
//! particles, scroll container and header. Stateless over `ChatState` and theme, except for the text
//! selection of each message; clicks emit [`ChatEvent`]s via [`ChatCtx`].

use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, App, Bounds, ClickEvent, FontWeight, InteractiveElement, IntoElement,
    ParentElement, RenderOnce, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    Window, canvas, div, fill, point, prelude::FluentBuilder, px, size,
};

use super::{
    Fonts, Icon, agent_icon,
    chat_activity::{ActivityEmit, ActivityEvent, ActivityExpansion, activity_fold},
    chat_links::{LinkContext, LinkTarget, resolve_message},
    chat_prose::ChatProse,
    hsla, icon,
};
use crate::{
    state::{
        chat::{AuthoredItem, ChatAuthor, ChatRow, ChatState, MASK, entry_key, row_id},
        chat_activity::{FoldedRow, fold_items},
        icon_style,
        leader_chat::LEADER_JOB,
    },
    theme::Theme,
    views::{MotionFrame, motion},
};
use roomia_core::{
    chat::{ChatItem, ChatKind, CommandStatus, FileOp},
    view::PromptPartView,
};

mod words {
    use roomia_i18n::t;

    pub fn leader() -> &'static str {
        t("widget_chat.leader", "Leader")
    }
    pub fn added_context() -> &'static str {
        t("widget_chat.added_context", "Added context")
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

/// Below this usable width messages take the full width and carry a smaller avatar.
pub const COMPACT_BELOW: f32 = 480.0;
/// Number of thinking particles.
pub const DOTS: usize = 3;
/// Time between repaints while the particles move.
const PARTICLE_FRAME: Duration = Duration::from_millis(33);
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
    Back,
    StopJob,
    ToggleHideContent,
    /// The user scrolled the list; call [`report_scroll`].
    Scrolled,
    /// A tag under a message: show the task or file it names.
    Open(LinkTarget),
}

pub type Emit = Rc<dyn Fn(ChatEvent, &mut Window, &mut App)>;

/// What the helpers need besides the state.
#[derive(Clone)]
pub struct ChatCtx<'a> {
    pub theme: &'a Theme,
    pub fonts: &'a Fonts,
    /// Width of the chat area in pixels.
    pub usable_width: f32,
    /// Name of the agent shown on its messages.
    pub agent_name: &'a str,
    /// Name shown on the person's own prompts; "Leader" when `None`.
    pub prompt_name: Option<&'a str>,
    pub frame: Rc<MotionFrame>,
    pub emit: Emit,
}

impl ChatCtx<'_> {
    fn compact(&self) -> bool {
        is_compact(self.usable_width)
    }

    pub(in crate::views) fn click(
        &self,
        event: ChatEvent,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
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

/// The lift and scale of a particle at `phase` (0 to 1) of its bounce: the mockup's `beats`
/// keyframes, eased between each pair.
pub fn beat(phase: f32) -> (f32, f32) {
    let (from, to, start, end) = match phase {
        p if p < 0.3 => (0.0, 0.3, 0.0, 1.0),
        p if p < 0.65 => (0.3, 0.65, 1.0, 0.0),
        _ => return (0.0, 1.0),
    };
    let eased = motion::bezier(motion::EASE_IN_OUT, (phase - from) / (to - from));
    let amount = start + (end - start) * eased;
    (-4.0 * amount, 1.0 + 0.35 * amount)
}

/// Whether the view shows the end of the content: `offset_y` is the scroll offset (zero or
/// negative) and `max_y` the most it can scroll.
pub fn at_bottom(offset_y: f32, max_y: f32) -> bool {
    max_y <= 0.0 || -offset_y >= max_y - BOTTOM_SLACK
}

/// Feeds the scroll container's position into the state; call on [`ChatEvent::Scrolled`].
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

/// What the message rows share, built once per draw.
struct Rich {
    theme: Arc<Theme>,
    /// The session's jobs and the files the transcript itself shows as changed.
    links: LinkContext,
    /// The sections added to each job's prompt; `None` parts while content is hidden.
    additions: HashMap<String, Option<Vec<PromptPartView>>>,
}

impl Rich {
    fn new(theme: &Theme, state: &ChatState) -> Self {
        let mut tasks = HashSet::new();
        let mut files = HashSet::new();
        let mut additions = HashMap::new();
        for row in state.authored_items() {
            match row {
                AuthoredItem::Item(item) => {
                    if let ChatKind::FileChange { path, .. } = item.kind {
                        files.insert(path);
                    }
                    if item.job_id != LEADER_JOB {
                        tasks.insert(item.job_id);
                    }
                }
                AuthoredItem::Additions { job_id, parts } => {
                    additions.insert(job_id, parts);
                }
            }
        }
        Self {
            theme: Arc::new(theme.clone()),
            links: LinkContext::new(tasks, files),
            additions,
        }
    }
}

/// The text of one message. Its selection lives as long as the row is drawn.
#[derive(IntoElement)]
struct Prose {
    key: SharedString,
    text: String,
    theme: Arc<Theme>,
    fonts: Fonts,
}

impl RenderOnce for Prose {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            key,
            text,
            theme,
            fonts,
        } = self;
        let prose =
            window.use_keyed_state(key, cx, |_, cx| ChatProse::new(&text, theme, fonts, cx));
        prose.update(cx, |prose, cx| prose.set_text(&text, cx));
        prose
    }
}

pub(in crate::views) fn avatar(
    theme: &Theme,
    author: ChatAuthor,
    agent: Option<(&str, &str)>,
    size_px: f32,
    glyph: f32,
) -> AnyElement {
    let c = &theme.colors;
    let slot = div()
        .flex_none()
        .size(px(size_px))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full();
    if let Some((account, program)) = agent {
        let drawn = icon_style::icon(theme, account, program);
        return slot
            .child(agent_icon(drawn, glyph, c.text))
            .into_any_element();
    }
    match author {
        ChatAuthor::You => {
            slot.bg(hsla(theme.leader_bubble()))
                .child(icon(Icon::Person, glyph, c.accent_2))
        }
        ChatAuthor::Roomia => slot.child(icon(Icon::Memory, glyph, c.muted)),
        ChatAuthor::Leader | ChatAuthor::Agent => slot.child(icon(Icon::Chat, glyph, c.muted)),
    }
    .into_any_element()
}

/// The avatar beside the sender line and, under it, `body`.
fn chat_message_row(ctx: &ChatCtx, author: ChatAuthor, body: impl IntoElement) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let s = &theme.sizes;
    let size_px = s.text_label * if ctx.compact() { 1.7 } else { 2.1 };
    let (name, small) = match author {
        ChatAuthor::You => (ctx.prompt_name.unwrap_or(words::leader()), None),
        ChatAuthor::Leader => (
            words::leader(),
            ctx.prompt_name.is_some().then_some(ctx.agent_name),
        ),
        ChatAuthor::Roomia => ("roomia", Some(words::added_context())),
        ChatAuthor::Agent => (ctx.agent_name, None),
    };
    let sender = div()
        .h(px(size_px))
        .flex()
        .items_center()
        .gap(px(s.pad_small))
        .child(
            div()
                .text_size(px(s.text_label))
                .font_weight(FontWeight::BOLD)
                .text_color(hsla(theme.bubble_text()))
                .child(SharedString::from(name.to_owned())),
        )
        .when_some(small, |el, small| {
            el.child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(SharedString::from(small.to_owned())),
            )
        });
    let program = match author {
        ChatAuthor::Agent => true,
        ChatAuthor::Leader => ctx.prompt_name.is_some(),
        ChatAuthor::You | ChatAuthor::Roomia => false,
    };
    let badge = avatar(
        theme,
        author,
        program.then_some((ctx.agent_name, ctx.agent_name)),
        size_px,
        size_px * 0.6,
    );
    message_row(badge, sender, body, s.pad, s.tiny).into_any_element()
}

/// Shared avatar column and stacked sender and message, with gaps set by the surface.
pub(in crate::views) fn message_row(
    badge: impl IntoElement,
    sender: impl IntoElement,
    body: impl IntoElement,
    column_gap: f32,
    row_gap: f32,
) -> gpui::Div {
    div()
        .w_full()
        .flex()
        .items_start()
        .gap(px(column_gap))
        .child(badge)
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(row_gap))
                .child(sender)
                .child(body),
        )
}

/// The tag under a message for a task or file it names.
fn link_tag(ctx: &ChatCtx, id: String, target: LinkTarget) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let s = &theme.sizes;
    let open = ctx.click(ChatEvent::Open(target.clone()));
    let (glyph, label) = match target {
        LinkTarget::Task { id } => (Icon::Jobs, id),
        LinkTarget::File { path, line, .. } => (
            Icon::File,
            match line {
                Some(line) => format!("{path}:{line}"),
                None => path,
            },
        ),
    };
    div()
        .id(SharedString::from(id))
        .cursor_pointer()
        .hover(|style| style.bg(hsla(c.hover)))
        .on_click(open)
        .max_w_full()
        .flex()
        .items_center()
        .gap(px(s.icon_gap))
        .px(px(s.pad_small))
        .py(px(s.tiny))
        .rounded(px(theme.radii.button))
        .bg(hsla(c.raised))
        .font(ctx.fonts.mono.clone())
        .text_size(px(s.text_small))
        .text_color(hsla(c.accent))
        .child(icon(glyph, s.icon_small, c.accent))
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(SharedString::from(label)),
        )
        .into_any_element()
}

/// A prompt or reply: the person's own on a tinted bubble, the others as plain prose.
fn message(ctx: &ChatCtx, rich: &Rich, key: String, item: &ChatItem, text: &str) -> AnyElement {
    let theme = ctx.theme;
    let s = &theme.sizes;
    let author = AuthoredItem::Item(item.clone()).author();
    let mut targets = Vec::new();
    for span in resolve_message(text, &rich.links) {
        for (_, target) in span.links() {
            if !targets.contains(target) {
                targets.push(target.clone());
            }
        }
    }
    let tag_key = format!("{}-{}", item.job_id, row_id(item));
    let prose = Prose {
        key: key.into(),
        text: text.to_owned(),
        theme: rich.theme.clone(),
        fonts: ctx.fonts.clone(),
    };
    let own = author == ChatAuthor::You;
    // The person's bubble fits its text; other prose keeps the theme's width.
    let bubble = div()
        .when(!own, |el| el.w_full())
        .when(own, |el| {
            el.self_start()
                .max_w_full()
                .px(px(15.))
                .py(px(10.))
                .rounded(px(theme.radii.card))
                .rounded_tl(px(3.))
                .bg(hsla(theme.colors.wash))
        })
        .child(prose);
    let body =
        div()
            .when(own, |el| el.w_full())
            .when(!own, |el| el.w(px(bubble_width(theme, ctx.usable_width))))
            .max_w_full()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .child(bubble)
            .when(!targets.is_empty(), |el| {
                el.child(div().w_full().flex().flex_wrap().gap(px(s.tiny)).children(
                    targets.into_iter().enumerate().map(|(n, target)| {
                        link_tag(ctx, format!("chat-tag-{tag_key}-{n}"), target)
                    }),
                ))
            });
    chat_message_row(ctx, author, body)
}

/// The sections added around a job's task, by name and author. It starts open; its summary line
/// folds it, kept as `key` among the state's toggled rows.
fn additions_row(
    ctx: &ChatCtx,
    key: String,
    folded: bool,
    parts: Option<&[PromptPartView]>,
) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let s = &theme.sizes;
    let body = div()
        .w(px(bubble_width(theme, ctx.usable_width)))
        .max_w_full()
        .flex()
        .flex_col()
        .px(px(14.))
        .py(px(9.))
        .rounded(px(theme.radii.card))
        .bg(hsla(c.quiet))
        .text_size(px(s.text * 0.95))
        .text_color(hsla(c.muted));
    let body = match parts {
        None => body.child(MASK),
        Some(parts) => {
            let names = parts
                .iter()
                .map(|part| part.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let summary = div()
                .id(SharedString::from(format!("chat-{key}")))
                .flex()
                .items_center()
                .gap(px(s.icon_gap))
                .cursor_pointer()
                .text_size(px(s.text_label))
                .font_weight(FontWeight::MEDIUM)
                .text_color(hsla(c.text))
                .on_click(ctx.click(ChatEvent::ToggleRow(key)))
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(SharedString::from(names)),
                )
                .child(div().flex_none().child(if folded { "▸" } else { "▾" }));
            body.child(summary).when(!folded, |el| {
                el.child(
                    div()
                        .mt(px(6.))
                        .flex()
                        .flex_col()
                        .children(parts.iter().map(|part| {
                            SharedString::from(format!("{} · {}", part.name, part.author))
                        })),
                )
            })
        }
    };
    chat_message_row(ctx, ChatAuthor::Roomia, body)
}

/// A run of commands and file changes, folded.
fn fold_rows(ctx: &ChatCtx, state: &ChatState, items: &[ChatItem]) -> AnyElement {
    let emit = ctx.emit.clone();
    let toggle: ActivityEmit = Rc::new(move |event, window, cx| {
        let id = match event {
            ActivityEvent::ToggleBlock(id) => id,
            ActivityEvent::ToggleEntry(id) => entry_key(&id),
        };
        emit(ChatEvent::ToggleRow(id), window, cx)
    });
    div()
        .w_full()
        .flex()
        .flex_col()
        .children(fold_items(items).into_iter().filter_map(|row| {
            let FoldedRow::Activity(block) = row else {
                return None;
            };
            let open: HashSet<String> = block
                .entries
                .iter()
                .map(|entry| entry.id())
                .filter(|id| state.is_expanded(&entry_key(id)))
                .map(str::to_owned)
                .collect();
            Some(activity_fold(
                ctx.theme,
                ctx.fonts,
                &block,
                ActivityExpansion {
                    block_open: state.is_expanded(&block.id),
                    open_entries: &open,
                },
                &toggle,
            ))
        }))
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
        .when(expanded && !stand_out, |el| {
            el.rounded_none()
                .px(px(12.))
                .py(px(6.))
                .bg(hsla(c.quiet))
                .border_l_2()
                .border_color(hsla(c.accent_2))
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

/// Three bouncing particles and `thinking`. One bounce takes `DOTS * dot_ms`, each particle a
/// third ahead of the one before; repaints are only requested while they are on screen and
/// motion is on.
pub fn thinking(ctx: &ChatCtx) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let period = Duration::from_millis(theme.chat.dot_ms.max(1) * DOTS as u64);
    let frame = ctx.frame.clone();
    let colors = [c.accent_2, c.cyan, c.purple];
    let particles = canvas(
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
            let phase = (elapsed.as_secs_f32() / period.as_secs_f32()).fract();
            (Some((phase, now + PARTICLE_FRAME)), visible)
        },
        move |bounds, (state, visible), window, _| {
            if !visible {
                return;
            }
            let middle = bounds.origin.y + bounds.size.height * 0.5;
            for (i, color) in colors.into_iter().enumerate() {
                let (lift, scale) = state.map_or((0.0, 1.0), |(phase, _)| {
                    beat((phase + i as f32 / DOTS as f32).fract())
                });
                let diameter = 4.0 * scale;
                // Spread like CSS `space-between`, each growing about its own centre.
                let x = bounds.origin.x + px(2.0 + i as f32 * 8.5 - diameter * 0.5);
                let y = middle + px(lift - diameter * 0.5);
                let dot = Bounds::new(point(x, y), size(px(diameter), px(diameter)));
                window.paint_quad(fill(dot, hsla(color)).corner_radii(px(diameter * 0.5)));
            }
            if let Some((_, wake)) = state {
                frame.painted(wake);
            }
        },
    )
    .flex_none()
    .w(px(21.))
    .h(px(18.));
    div()
        .flex()
        .items_center()
        .gap(px(7.))
        .px(px(theme.sizes.pad_small))
        .text_size(px(theme.sizes.text_small))
        .text_color(hsla(c.highlight))
        .child(particles)
        .child(words::thinking())
        .into_any_element()
}

/// One row of the chat.
fn chat_row(ctx: &ChatCtx, rich: &Rich, state: &ChatState, row: &ChatRow) -> AnyElement {
    match row {
        ChatRow::Summary { items, .. } => fold_rows(ctx, state, items),
        ChatRow::Item { id, item } => match &item.kind {
            ChatKind::LeaderMessage { text } | ChatKind::AgentMessage { text, .. } => {
                // The theme is part of the key: a new one draws the text anew.
                let key = format!(
                    "chat-prose-{}-{}-{id}-{:?}-{}",
                    state.room.display(),
                    state.job_id,
                    ctx.theme.colors.text,
                    ctx.theme.sizes.text,
                );
                let drawn = message(ctx, rich, key, item, text);
                let added = rich
                    .additions
                    .get(&item.job_id)
                    .filter(|_| *id == format!("task-{}", item.job_id));
                match added {
                    Some(parts) => div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(ctx.theme.sizes.pad_small))
                        .child(drawn)
                        .child({
                            let key = format!("context:{}", item.job_id);
                            let folded = state.is_expanded(&key);
                            additions_row(ctx, key, folded, parts.as_deref())
                        })
                        .into_any_element(),
                    None => drawn,
                }
            }
            ChatKind::Thinking => thinking(ctx),
            ChatKind::Command { .. } | ChatKind::FileChange { .. } => {
                // A lone item opens on click to show its full command or path.
                item_line(ctx, id, item, state.is_expanded(id))
            }
            ChatKind::Usage { .. } => div().into_any_element(),
        },
    }
}

/// The centred reading column of the mockup: 62% of the window kept between 660 and 960 px,
/// never more than 96% of its pane.
#[derive(IntoElement)]
struct ReadingColumn(gpui::Stateful<gpui::Div>);

impl RenderOnce for ReadingColumn {
    fn render(self, window: &mut Window, _: &mut App) -> impl IntoElement {
        let width = (f32::from(window.viewport_size().width) * 0.62).clamp(660., 960.);
        self.0.w(gpui::relative(0.96)).max_w(px(width)).mx_auto()
    }
}

pub fn load_earlier(ctx: &ChatCtx) -> impl IntoElement {
    super::button(
        ctx.theme,
        "leader-load-earlier",
        words::load_earlier(),
        false,
    )
    .on_click(ctx.click(ChatEvent::LoadEarlier))
}

/// The scrolling list of rows. It stays pinned to the end while `follow_tail`, and shows
/// "Load earlier" at the top and a "New messages" button over the bottom when `new_messages`.
/// Only the newest thinking marker animates; earlier ones are drawn static.
pub fn chat_body(ctx: &ChatCtx, state: &ChatState, scroll: &ScrollHandle) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let rows = state.rows();
    let rich = Rich::new(theme, state);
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
    // Track the rows directly for leader history so a prepend can anchor a specific
    // row after layout, even when messages wrap or activity folds change height.
    let leader = state.job_id == LEADER_JOB;
    let list = div()
        .id("chat-scroll")
        .flex_1()
        .min_h_0()
        .when(!leader, |el| el.overflow_y_scroll())
        .when(!leader, |el| el.track_scroll(scroll))
        .when(!leader, |el| el.on_scroll(move |_, window, cx| emit(ChatEvent::Scrolled, window, cx)))
        .child(ReadingColumn(
            div()
                .id("chat-column")
                .when(leader, |el| {
                    let emit = ctx.emit.clone();
                    el
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(scroll)
                        .on_scroll(move |_, window, cx| emit(ChatEvent::Scrolled, window, cx))
                })
                .flex()
                .flex_col()
                .gap(px(theme.sizes.pad_small))
                .py(px(theme.sizes.pad))
                .px(px(3.))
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
                        chat_row(ctx, &rich, state, row)
                    }
                })),
        ));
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
    fn beat_rises_then_rests() {
        assert_eq!(beat(0.0), (0.0, 1.0));
        assert_eq!(beat(0.3), (-4.0, 1.35));
        assert_eq!(beat(0.65), (0.0, 1.0));
        assert_eq!(beat(0.9), (0.0, 1.0));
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

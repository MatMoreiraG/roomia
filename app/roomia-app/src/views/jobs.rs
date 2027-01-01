//! The Jobs tab: the selected room's job history, newest first, and a side panel for one job. It
//! is also the review screen: "Open diff" puts the panel on the left and the job's diff on the
//! right. Rows, details and diffs come from `state::job_read` on background threads; this file
//! only draws.

use std::{
    ops::Range,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use chrono::Utc;
use gpui::{
    AnyElement, ClipboardItem, Context, Div, ElementId, FontWeight, IntoElement, KeyDownEvent,
    LineCap, LineJoin, ListHorizontalSizingBehavior, MouseButton, ParentElement, PathBuilder,
    PathStyle, ScrollStrategy, SharedString, StrokeOptions, Styled, UniformListScrollHandle,
    Window, canvas, deferred, div, point, prelude::*, px, uniform_list,
};

use roomia_core::{
    adapter::capture,
    jobs::{NextStep, ReviewState, Reviewer, Status},
    models::display_name,
    thread::TurnId,
    vault::explain_reply::display_report,
    workspace::hunks::send_back_note,
};

use super::{
    RoomiaApp, Tab, motion, project, widgets,
    widgets::{
        Effect, Icon, agent_icon, button, chat_prose::Prose, disabled, focus_ring, hsla, icon,
        menu_card, no_ligatures, note, pressable,
    },
};
use crate::state::{
    Details,
    dropdown::TopCard,
    icon_style,
    job_read::{self, JobCommand, ReviewCommand},
    jobs::{
        BulkRun, Choice, DiffLoad, Dot, Facet, Fold, JobDetail, LineKind, Loaded, Marks, Stage,
        TagKind, against_estimate, cancellable, deviation_summary, done_and_left, duration,
        gardener_label, kept_checkout, local_time, no_diff_reason, outcome_line, overdue_after,
        prompt_part_line, quota_line, short_time, technical, tokens, verdict_line,
    },
    line_input::{self, LineInput, Outcome},
    merge::{Diff, MergeEntry, QueueState, kind_color},
    open_external::{self, ProcessSpawner},
    room::program_of,
    settings::secs,
};
use crate::theme::{Color, Side, Theme};

// GPUI has no subtree transform. Resize around the centre inside a stable layout slot.
fn scale_box(el: Div, x: f32, y: f32) -> Div {
    el.relative()
        .w(gpui::relative(x))
        .h(gpui::relative(y))
        .left(gpui::relative((1. - x) * 0.5))
        .top(gpui::relative((1. - y) * 0.5))
}

fn job_feedback(el: Div, changed: Option<&Instant>, theme: &Theme) -> Div {
    let Some(at) = changed else { return el };
    let ms = at.elapsed().as_secs_f32() * 1000.;
    let style = widgets::effect();
    let duration = match style {
        Effect::Off => return el,
        Effect::Calm => 135.,
        Effect::Kinetic => 480.,
        Effect::Orbit => 550.,
        Effect::Prism => 670.,
    };
    if ms >= duration {
        return el;
    }
    let t = ms / duration;
    let el = el.relative().overflow_hidden().child(motion::frames());
    match style {
        Effect::Calm => el.opacity(0.66 + 0.34 * motion::bezier(motion::EASE_OUT, t)),
        Effect::Kinetic => {
            let scale = if t < 0.4 {
                1.08 - 0.11 * motion::bezier(motion::EASE_OUT, t / 0.4)
            } else {
                0.97 + 0.03 * motion::bezier(motion::EASE_OUT, (t - 0.4) / 0.6)
            };
            scale_box(el, scale, scale)
        }
        Effect::Orbit => {
            let t = motion::bezier(motion::SPRING, t);
            scale_box(el, 1., (-84_f32.to_radians() * (1. - t)).cos()).opacity(t.min(1.))
        }
        Effect::Prism => el.child(sweep(theme, t)),
        Effect::Off => el,
    }
}

/// Five adjacent diagonal paths reproduce the six CSS stops on a 390% wide plane.
pub(super) fn sweep(theme: &Theme, t: f32) -> Div {
    use gpui::{PathBuilder, canvas, linear_color_stop, linear_gradient, point};
    let wash = theme.colors.wash;
    let clear = wash.alpha(0.);
    let cyan = motion::cyan(&theme.colors).alpha(0.26);
    let opacity = if t < 0.4 {
        motion::bezier(motion::EASE_IN_OUT, t / 0.4)
    } else {
        1. - motion::bezier(motion::EASE_IN_OUT, (t - 0.4) / 0.6)
    };
    let progress = motion::bezier(motion::EASE_IN_OUT, t);
    div()
        .absolute()
        .inset_0()
        .overflow_hidden()
        .opacity(opacity)
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    let w = bounds.size.width;
                    let skew = bounds.size.height * 21_f32.to_radians().tan();
                    let span = w * 3.9 + skew;
                    let x = bounds.left() - w * (2.9 * (1. - progress));
                    let stops = [
                        (0.29, clear),
                        (0.40, wash),
                        (0.47, cyan),
                        (0.48, clear),
                        (0.52, wash),
                        (0.68, clear),
                    ];
                    for pair in stops.windows(2) {
                        let [(a, from), (b, to)] = [pair[0], pair[1]];
                        let l = x + span * a;
                        let r = x + span * b;
                        let mut path = PathBuilder::fill();
                        path.move_to(point(l, bounds.top()));
                        path.line_to(point(r, bounds.top()));
                        path.line_to(point(r - skew, bounds.bottom()));
                        path.line_to(point(l - skew, bounds.bottom()));
                        path.close();
                        if let Ok(path) = path.build() {
                            let inset = f32::from(skew) / f32::from(r - l + skew * 2.);
                            window.paint_path(
                                path,
                                linear_gradient(
                                    111.,
                                    linear_color_stop(hsla(from), inset),
                                    linear_color_stop(hsla(to), 1. - inset),
                                ),
                            );
                        }
                    }
                },
            )
            .size_full(),
        )
}

/// Cover the outside of the iris with the tab background. GPUI clips subtrees
/// only to rectangles, so this is a painted cover, not a hit-test mask.
fn iris(color: Color, progress: f32) -> impl IntoElement {
    gpui::canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            let radius = 1.47 * progress * w.hypot(h) / std::f32::consts::SQRT_2;
            if radius >= (w * 0.85).hypot(h * 0.90) {
                return;
            }
            // Wind the circular hole opposite to a rectangle enclosing the entire circle.
            let center = bounds.origin + gpui::point(px(w * 0.15), px(h * 0.10));
            let extent = px(w.max(h) + radius);
            let mut path = gpui::PathBuilder::fill();
            path.move_to(center + gpui::point(-extent, -extent));
            path.line_to(center + gpui::point(extent, -extent));
            path.line_to(center + gpui::point(extent, extent));
            path.line_to(center + gpui::point(-extent, extent));
            path.close();
            if radius > 0. {
                path.move_to(center + gpui::point(px(radius), px(0.)));
                for i in 1..128 {
                    let (sin, cos) = (std::f32::consts::TAU * i as f32 / 128.).sin_cos();
                    path.line_to(center + gpui::point(px(radius * cos), px(-radius * sin)));
                }
                path.close();
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, hsla(color));
            }
        },
    )
    .absolute()
    .inset_0()
}

fn inspector(panel: Div, id: String, theme: &std::sync::Arc<Theme>) -> AnyElement {
    use gpui::{Animation, AnimationExt};
    let style = widgets::effect();
    let duration = match style {
        Effect::Off => return panel.into_any_element(),
        Effect::Calm => 135,
        Effect::Kinetic => 470,
        Effect::Orbit => 630,
        Effect::Prism => 730,
    };
    let theme = theme.clone();
    panel
        .with_animation(
            SharedString::from(format!("inspector-{id}")),
            Animation::new(std::time::Duration::from_millis(duration)),
            move |el, t| {
                let ease = motion::bezier(motion::EASE_OUT, t);
                match style {
                    Effect::Calm => el.opacity(0.66 + 0.34 * ease),
                    Effect::Kinetic => {
                        let t = motion::bezier(motion::SPRING, t);
                        let scale = 0.96 + 0.04 * t;
                        scale_box(el, scale, scale)
                            .left(gpui::relative(0.09 * (1. - t)))
                            .opacity(t.min(1.))
                    }
                    Effect::Orbit => {
                        let arriving = t < 0.78;
                        let t = if arriving {
                            motion::bezier(motion::EASE_OUT, t / 0.78)
                        } else {
                            1. - motion::bezier(motion::EASE_OUT, (t - 0.78) / 0.22)
                        };
                        let (z, angle) = if arriving {
                            (-360. + 372. * t, -28. + 29. * t)
                        } else {
                            (12. * t, t)
                        };
                        let factor = 1100. / (1100. - z);
                        scale_box(el, factor * f32::cos(angle.to_radians()), factor)
                            .opacity(if arriving { 0.1 + 0.9 * t } else { 1. })
                    }
                    Effect::Prism => {
                        let progress = t * 730. / 670.;
                        el.when(progress < 1., |el| el.child(sweep(&theme, progress)))
                            .when(t < 1., |el| el.child(iris(theme.colors.base, ease)))
                    }
                    Effect::Off => el,
                }
            },
        )
        .into_any_element()
}

/// Most lines shown for a job's task or reply in the detail panel before linking to the chat.
const PREVIEW_LINES: usize = 3;
/// Most characters shown for a job's task or reply in the detail panel.
const PREVIEW_CHARS: usize = 240;

/// Returns up to `max_lines` lines and `max_chars` characters of `text`, plus whether it was cut.
/// Trailing `…` is appended when cut (or when `already_cut` is true).
fn preview_text(
    text: &str,
    max_lines: usize,
    max_chars: usize,
    already_cut: bool,
) -> (String, bool) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return (String::new(), already_cut);
    }
    let mut lines = trimmed.lines();
    let kept: Vec<&str> = lines.by_ref().take(max_lines).collect();
    let mut cut = already_cut || lines.next().is_some();
    let mut joined = kept.join("\n");
    if joined.chars().count() > max_chars {
        cut = true;
        if max_chars == 0 {
            joined.clear();
        } else {
            joined = joined.chars().take(max_chars).collect();
            let trimmed_end = joined.trim_end().len();
            joined.truncate(trimmed_end);
        }
    }
    if cut && !joined.ends_with('…') {
        joined.push('…');
    }
    (joined, cut)
}

/// Small stroked vector icons matching the mockup's 24×24 paths (`design.js`).
#[derive(Clone, Copy)]
enum JobsIcon {
    Down,
    Up,
    Right,
    Check,
}

fn jobs_icon(kind: JobsIcon, size: f32, color: Color) -> impl IntoElement {
    let color = hsla(color);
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
            match kind {
                JobsIcon::Down => {
                    p.move_to(o(6., 9.));
                    p.line_to(o(12., 15.));
                    p.line_to(o(18., 9.));
                }
                JobsIcon::Up => {
                    p.move_to(o(6., 15.));
                    p.line_to(o(12., 9.));
                    p.line_to(o(18., 15.));
                }
                JobsIcon::Right => {
                    p.move_to(o(9., 6.));
                    p.line_to(o(15., 12.));
                    p.line_to(o(9., 18.));
                }
                JobsIcon::Check => {
                    p.move_to(o(4., 12.));
                    p.line_to(o(9., 17.));
                    p.line_to(o(20., 6.));
                }
            }
            if let Ok(path) = p.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(size))
    .flex_none()
}

/// Splits `"History, newest first"` into `("History", Some("Newest first"))` for the toolbar
/// heading hierarchy, falling back to the full string when there is no comma separator.
fn split_heading(heading: &str) -> (&str, Option<String>) {
    let Some((title, rest)) = heading.split_once(", ") else {
        return (heading, None);
    };
    let mut chars = rest.chars();
    let subtitle = match chars.next() {
        Some(first) => {
            let mut out: String = first.to_uppercase().collect();
            out.push_str(chars.as_str());
            Some(out)
        }
        None => None,
    };
    (title, subtitle)
}

/// Space above and below a history row's two lines.
const ROW_PAD: f32 = 14.;
/// Space between a history row's two lines.
const LINE_GAP: f32 = 7.;

/// The height of a history row: its padding, both lines and the separator.
fn row_height(title_size: f32, meta_size: f32) -> f32 {
    2. * ROW_PAD + 1. + LINE_GAP + (title_size + meta_size) * 1.42
}

/// A provider's identity colour, as the Quota card draws it; other programs keep their tint.
fn provider_color(theme: &Theme, program: &str) -> Color {
    let c = &theme.colors;
    match program {
        "claude" => c.coral,
        "codex" => c.teal,
        "agy" | "gemini" => c.blue,
        "opencode" => c.purple,
        _ => theme.tint(program),
    }
}

/// `a/b/c.rs` as `("a/b/", "c.rs")`.
fn split_path(path: &str) -> (&str, &str) {
    path.split_at(path.rfind('/').map_or(0, |slash| slash + 1))
}

/// A review tag, in the panel.
fn tag_chip(theme: &Theme, tag: TagKind) -> Div {
    chip(theme, tag.label(), tag.color(theme))
}

fn chip(theme: &Theme, label: &'static str, color: Color) -> Div {
    div()
        .flex_none()
        .px(px(theme.sizes.tiny))
        .rounded(px(theme.radii.row))
        .bg(hsla(color.alpha(theme.opacity.pill_soft)))
        .text_size(px(theme.sizes.text_small))
        .text_color(hsla(color))
        .child(label)
}

/// A button of the review actions, faint when it cannot be used.
fn review_button(
    theme: &Theme,
    id: &'static str,
    label: &'static str,
    enabled: bool,
) -> gpui::Stateful<Div> {
    button(theme, id, label, false).when(!enabled, |el| disabled(el, theme, false))
}

impl RoomiaApp {
    pub(super) fn jobs_view(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        if self.jobs.diff().is_some() {
            return self.jobs_diff_view(window, cx);
        }
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let message = |text: SharedString, color| {
            div()
                .flex_1()
                .px(px(s.pad))
                .py(px(s.pad_small))
                .text_size(px(s.text_label))
                .text_color(hsla(color))
                .child(text)
                .into_any_element()
        };
        let rows = self.jobs.rows();
        let count = self.jobs.row_list().len();
        let shown = self.jobs.visible_len();
        let body = match (self.shell.selected(), rows) {
            (None, _) => message(text::select_room().into(), c.faint),
            (Some(_), None) => message(text::reading().into(), c.faint),
            (Some(_), Some(Err(error))) => message(error.clone().into(), c.bad),
            (Some(_), Some(Ok(_))) if count == 0 => message(text::empty().into(), c.faint),
            (Some(_), Some(Ok(_))) if shown == 0 => message(text::no_matches().into(), c.faint),
            _ => uniform_list(
                "jobs",
                shown,
                cx.processor(|this, range: Range<usize>, _window: &mut Window, cx| {
                    this.job_rows(range, cx)
                }),
            )
            .track_scroll(&self.jobs_scroll)
            .flex_1()
            .min_h_0()
            .into_any_element(),
        };
        let queue_entry = self.history_merge_queue_entry(cx);
        let has_queue = queue_entry.is_some();
        let heading = match split_heading(text::history_heading()) {
            (title, Some(subtitle)) => div()
                .min_w_0()
                .flex()
                .items_baseline()
                .gap(px(s.pad_small))
                .overflow_hidden()
                .whitespace_nowrap()
                .child(
                    div()
                        .flex_none()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(hsla(c.ink))
                        .child(title),
                )
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(s.text_small))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(hsla(c.muted))
                        .child(subtitle),
                ),
            (title, None) => div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hsla(c.ink))
                .child(title),
        };
        let head = div()
            .relative()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .min_h(px(50.))
            .gap(px(7.))
            .px(px(s.page_pad))
            // The 13px boxed actions (32.5px) must fit in the 50px head.
            .py(px(8.))
            .border_b_1()
            .border_color(hsla(c.line))
            .text_size(px(13.))
            .child(heading)
            .child(div().flex_1())
            .when(count > 0, |el| el.children(self.jobs_actions(cx)))
            .children(queue_entry)
            .when(has_queue && count > 0, |el| {
                el.child(
                    div()
                        .flex_none()
                        .mx(px(5.))
                        .w(px(1.0))
                        .h(px(16.0))
                        .bg(hsla(c.line)),
                )
            })
            .when(count > 0, |el| {
                el.child(
                    div()
                        .flex_none()
                        .whitespace_nowrap()
                        .text_size(px(s.text_small))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(hsla(c.muted))
                        .child(if shown < count {
                            text::count_of(shown, count)
                        } else if count == 1 {
                            text::count_one().to_owned()
                        } else {
                            text::count_many(count)
                        }),
                )
            })
            .children(self.merge_queue_dropdown(cx));
        let list = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            // Inside the list's column, so the panel beside it starts right under the header.
            .when(count > 0, |el| {
                el.children(self.jobs_bulk_choice(cx))
                    .child(self.jobs_filter_row(window, cx))
            })
            .child(body);
        let panel = self.job_panel(window, cx);
        let split = div()
            .flex_1()
            .min_h_0()
            .flex()
            .map(|el| match theme.layout.jobs_panel {
                Side::Right => el.child(list).children(panel),
                Side::Left => el.children(panel).child(list),
            });
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(c.base)))
            .child(head)
            .child(split)
            .into_any_element()
    }

    /// The header's actions on many jobs at once (#255): have a model review every unreviewed
    /// one, or send the leader the overdue ones.
    fn jobs_actions(&self, cx: &mut Context<Self>) -> [gpui::Stateful<Div>; 2] {
        let theme = &self.theme;
        let idle = self.jobs.bulk == BulkRun::Idle;
        let label: SharedString = match self.jobs.bulk {
            BulkRun::Running { count } => text::reviewing(count).into(),
            _ => text::review_all().into(),
        };
        let review = button(theme, "jobs-review-all", label, false).map(|el| {
            if idle {
                el.on_click(cx.listener(|this, _, _, cx| this.open_bulk_review(cx)))
            } else {
                disabled(el, theme, false)
            }
        });
        let after = overdue_after(self.settings.jobs.review_overdue_minutes);
        let overdue = self.jobs.overdue(after, Utc::now());
        let can_send = overdue > 0 && !self.jobs.asking_overdue;
        let send = button(
            theme,
            "jobs-send-overdue",
            text::send_overdue(overdue),
            false,
        )
        .map(|el| {
            if can_send {
                el.on_click(cx.listener(|this, _, _, cx| this.send_overdue(cx)))
            } else {
                disabled(el, theme, false)
            }
        });

        [review, send]
    }

    /// While a reviewer is picked for the bulk review: the choice, what it would read and the
    /// confirmation, over the filters.
    fn jobs_bulk_choice(&self, cx: &mut Context<Self>) -> Option<Div> {
        let BulkRun::Choosing {
            agents,
            agent,
            plan,
        } = &self.jobs.bulk
        else {
            return None;
        };
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let row = || div().flex().flex_wrap().items_center().gap(px(s.small));
        let line = |value: SharedString, color: Color| {
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(color))
                .child(value)
        };
        let bar = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .px(px(s.page_pad))
            .py(px(10.))
            .border_b_1()
            .border_color(hsla(c.line))
            .text_size(px(13.));

        let choices = std::iter::once(None)
            .chain(agents.iter().cloned().map(Some))
            .enumerate()
            .map(|(index, choice)| {
                let picked = choice == *agent;
                let label: SharedString = choice
                    .clone()
                    .map_or_else(|| text::automatic().into(), SharedString::from);
                button(
                    theme,
                    ElementId::NamedInteger("jobs-bulk-agent".into(), index as u64),
                    label,
                    picked,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.pick_bulk_reviewer(choice.clone(), cx);
                }))
            });
        let counted = plan.as_ref().and_then(|plan| plan.as_ref().ok());
        let summary = match plan {
            None => line(text::counting().into(), c.faint),
            Some(Err(error)) => line(error.clone().into(), c.bad),
            Some(Ok(plan)) => line(
                text::bulk_count(plan.jobs.len(), &tokens(plan.tokens)).into(),
                c.text,
            ),
        };
        let can_start = counted.is_some_and(|plan| !plan.jobs.is_empty());
        let start = button(theme, "jobs-bulk-start", text::start_review(), true).map(|el| {
            if can_start {
                el.on_click(cx.listener(|this, _, _, cx| this.start_bulk_review(cx)))
            } else {
                disabled(el, theme, true)
            }
        });
        let cancel = button(theme, "jobs-bulk-cancel", text::cancel(), false).on_click(
            cx.listener(|this, _, _, cx| {
                this.jobs.bulk.close();
                cx.notify();
            }),
        );
        Some(
            bar.child(
                row()
                    .child(line(text::filter_reviewer().into(), c.muted))
                    .children(choices),
            )
            .child(summary)
            .when_some(counted.filter(|plan| plan.skipped > 0), |el, plan| {
                el.child(line(text::bulk_skipped(plan.skipped).into(), c.faint))
            })
            .child(row().child(start).child(cancel)),
        )
    }

    fn open_bulk_review(&mut self, cx: &mut Context<Self>) {
        if self.jobs.bulk.open() {
            self.count_bulk_review(cx);
        }
    }

    fn pick_bulk_reviewer(&mut self, agent: Option<String>, cx: &mut Context<Self>) {
        if self.jobs.bulk.pick(agent) {
            self.count_bulk_review(cx);
        }
    }

    /// Counts, off the UI thread, what the picked reviewer would read.
    fn count_bulk_review(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let BulkRun::Choosing { agent, .. } = &self.jobs.bulk else {
            return;
        };
        let agent = agent.clone();
        cx.spawn(async move |this, cx| {
            let (read_room, read_agent) = (room.clone(), agent.clone());
            let result = cx
                .background_executor()
                .spawn(async move { job_read::bulk_plan(&read_room, read_agent.as_deref()) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.shell.selected() == Some(room.as_path())
                    && app.jobs.bulk.planned(agent.as_deref(), result)
                {
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Runs `roomia merge ai-review` on the counted jobs off the UI thread.
    fn start_bulk_review(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let Some((agent, ids)) = self.jobs.bulk.start() else {
            return;
        };
        let binary = self.roomia.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { job_read::bulk_review(binary, &room, agent.as_deref(), &ids) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.jobs.bulk.finish();
                let message = match result {
                    Ok(done) => {
                        let line = text::bulk_done(done.reviewed, done.failed);
                        match done.why {
                            Some(why) => format!("{line} {why}"),
                            None => line,
                        }
                    }
                    Err(error) => error,
                };
                app.show_toast(message, cx);
                app.read_jobs(cx);
                app.read_selected_room(cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn send_overdue(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        if std::mem::replace(&mut self.jobs.asking_overdue, true) {
            return;
        }
        let minutes = self.settings.jobs.review_overdue_minutes;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { job_read::ask_leader_overdue(&room, minutes) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.jobs.asking_overdue = false;
                let message = match result {
                    Ok(count) => text::sent_overdue(count),
                    Err(error) => error,
                };
                app.show_toast(message, cx);
                app.read_jobs(cx);
                app.read_selected_room(cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// The filters above the history list: state, agent, reviewer and text.
    fn jobs_filter_row(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let focused = self.jobs_filter_focus.is_focused(window);
        let (before, after) = self.jobs.filter_input().split();
        let empty = before.is_empty() && after.is_empty();
        let shown = match (focused, empty) {
            (true, _) => format!("{before}▏{after}"),
            (false, true) => text::filter_placeholder().to_owned(),
            (false, false) => format!("{before}{after}"),
        };
        let input = div()
            .id("jobs-text-filter")
            .track_focus(&self.jobs_filter_focus)
            .flex_none()
            // 16% of the window, as the mockup's `16vw`.
            .w(px(
                (f32::from(window.viewport_size().width) * 0.16).clamp(145., 270.)
            ))
            .h(px(32.))
            .px(px(10.))
            .gap(px(7.))
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .bg(hsla(c.quiet))
            .rounded(px(theme.radii.input))
            .border_1()
            .border_color(hsla(if focused { c.accent_2 } else { c.line }))
            .when(focused, |el| el.shadow(vec![focus_ring(theme)]))
            .cursor_text()
            .text_size(px(13.))
            .font_weight(FontWeight::NORMAL)
            .child(project::search_icon(hsla(c.muted)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_color(hsla(if empty && !focused { c.faint } else { c.text }))
                    .child(shown),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.jobs_filter_focus.focus(window, cx);
                    window.prevent_default();
                    cx.notify();
                }),
            )
            .on_key_down(
                cx.listener(|this, event: &KeyDownEvent, _, cx| this.jobs_filter_key(event, cx)),
            );
        div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .min_h(px(53.))
            .gap(px(7.))
            .px(px(s.page_pad))
            .py(px(10.))
            .border_b_1()
            .border_color(hsla(c.line))
            .child(self.jobs_filter(Facet::State, cx))
            .child(self.jobs_filter(Facet::Agent, cx))
            .child(self.jobs_filter(Facet::Reviewer, cx))
            .child(input)
    }

    /// A filter's button and, while open, its list under it.
    fn jobs_filter(&self, facet: Facet, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let (name, id) = match facet {
            Facet::State => (text::filter_state(), "jobs-filter-state"),
            Facet::Agent => (text::filter_agent(), "jobs-filter-agent"),
            Facet::Reviewer => (text::filter_reviewer(), "jobs-filter-reviewer"),
        };
        let card = TopCard::JobsFilter(facet);
        let open = self.dropdown.open() == Some(card);
        let chosen = self.jobs.chosen(facet);
        let active = !matches!(
            chosen,
            Choice::State(None) | Choice::Agent(None) | Choice::Reviewer(None)
        );
        let choice_mark = |choice: &Choice| -> Option<AnyElement> {
            match choice {
                Choice::State(Some(status)) => Some(
                    div()
                        .flex_none()
                        .size(px(s.status_dot))
                        .rounded_full()
                        .bg(hsla(Dot::of(*status).color(theme)))
                        .into_any_element(),
                ),
                Choice::Agent(Some(agent)) if !agent.is_empty() => {
                    let program = program_of(agent);
                    Some(
                        agent_icon(
                            icon_style::icon(theme, agent, program),
                            14.,
                            provider_color(theme, program),
                        )
                        .into_any_element(),
                    )
                }
                _ => None,
            }
        };
        let trigger = div()
            .id(id)
            .h(px(32.))
            .px(px(10.))
            .flex()
            .items_center()
            .gap(px(6.))
            .whitespace_nowrap()
            .bg(hsla(c.raised))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if open { c.accent_2 } else { c.line }))
            .map(|el| pressable(el, theme, theme.radii.button))
            .text_size(px(13.))
            .font_weight(FontWeight::NORMAL)
            .text_color(hsla(if active { c.ink } else { c.muted }))
            .child(div().text_color(hsla(c.muted)).child(name))
            .child(div().text_color(hsla(c.faint)).child("·"))
            .children(choice_mark(&chosen))
            .child(chosen.label())
            .child(jobs_icon(
                if open { JobsIcon::Up } else { JobsIcon::Down },
                12.,
                c.muted,
            ))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggle_dropdown(card, true, window, cx);
            }));
        div()
            .relative()
            .flex_none()
            .child(trigger)
            .when(open, |el| {
                let choices = self.jobs.choices(facet);
                let list = menu_card(theme, "jobs-filter-menu")
                    .right_auto()
                    .whitespace_nowrap()
                    .children(choices.into_iter().enumerate().map(|(index, choice)| {
                        let picked = choice == chosen;
                        let mark = choice_mark(&choice);
                        div()
                            .id(ElementId::NamedInteger(id.into(), index as u64))
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(s.pad_small))
                            .px(px(s.pad))
                            .py(px(s.small + s.tiny))
                            .rounded(px(theme.radii.button))
                            .text_size(px(13.))
                            .font_weight(FontWeight::NORMAL)
                            .when(picked, |el| {
                                el.bg(hsla(c.hover))
                                    .text_color(hsla(c.ink))
                                    .font_weight(FontWeight::SEMIBOLD)
                            })
                            .when(!picked, |el| {
                                pressable(el.text_color(hsla(c.muted)), theme, theme.radii.button)
                            })
                            .children(mark)
                            .child(div().flex_1().child(choice.label()))
                            .when(picked, |el| {
                                el.child(jobs_icon(JobsIcon::Check, 14., c.ink))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.jobs.choose(choice.clone());
                                this.jobs_scroll
                                    .scroll_to_item_strict(0, ScrollStrategy::Top);
                                this.close_dropdown(cx);
                            }))
                    }));
                // Deferred so the list is above the window's click-away backdrop.
                el.child(deferred(list).with_priority(1))
            })
    }

    /// Keys in the text filter: Enter keeps the text, Escape clears it, and both leave the box.
    fn jobs_filter_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        // Shortcuts go on to the app.
        if stroke.modifiers.control || stroke.modifiers.alt || stroke.modifiers.platform {
            return;
        }
        let typed = line_input::typed(
            stroke.key_char.as_deref(),
            stroke.modifiers.control,
            stroke.modifiers.platform,
        );
        let (outcome, changed) = self.jobs.type_filter(&stroke.key, typed);
        if changed {
            self.jobs_scroll
                .scroll_to_item_strict(0, ScrollStrategy::Top);
        }
        if outcome != Outcome::Edited {
            self.focus_pending = true;
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// The open job's report on the left, in place of the list, and its diff on the right.
    fn jobs_diff_view(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let panel = self.job_panel(window, cx);
        let diff = self.job_diff_pane(window, cx);
        div()
            .track_focus(&self.jobs_diff_focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.close_job_diff(cx);
                    cx.stop_propagation();
                }
            }))
            .flex_1()
            .min_h_0()
            .flex()
            .bg(hsla(theme.backdrop(theme.colors.base)))
            .children(panel)
            .child(diff)
            .into_any_element()
    }

    fn job_diff_pane(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let load = self.jobs.diff();
        let commit = match load {
            Some(DiffLoad::Ready(doc)) => Some(doc.commit.chars().take(12).collect::<String>()),
            _ => None,
        };
        let head = div()
            .h(px(s.pane_head_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .px(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line))
            .child(
                div()
                    .id("job-diff-back")
                    .flex_none()
                    .px(px(s.pad_small))
                    .rounded(px(theme.radii.button))
                    .text_size(px(s.text_label))
                    .map(|el| pressable(el, &theme, theme.radii.button))
                    .child("←")
                    .on_click(cx.listener(|this, _, _, cx| this.close_job_diff(cx))),
            )
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(text::diff_title()),
            )
            .when_some(commit, |el, commit| {
                el.child(
                    div()
                        .font(self.fonts.mono.clone())
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(commit),
                )
            });
        let message = |text: SharedString, color| {
            div()
                .px(px(s.pad))
                .py(px(s.pad_small))
                .text_size(px(s.text_label))
                .text_color(hsla(color))
                .child(text)
                .into_any_element()
        };
        let body = match load {
            Some(DiffLoad::Failed(error)) => message(error.clone().into(), c.bad),
            Some(DiffLoad::Ready(doc)) if doc.is_empty() => {
                message(text::empty_diff().into(), c.faint)
            }
            // Only the rows on screen are built.
            Some(DiffLoad::Ready(doc)) => uniform_list(
                "job-diff",
                doc.len(),
                cx.processor(|this, range: Range<usize>, _window: &mut Window, cx| {
                    this.job_diff_rows(range, cx)
                }),
            )
            .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
            .with_width_from_item(Some(doc.longest))
            .track_scroll(&self.jobs_diff_scroll)
            .flex_1()
            .min_h_0()
            .into_any_element(),
            _ => message(text::reading_diff().into(), c.faint),
        };
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(head)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .py(px(18.))
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .line_height(px(22.))
                    .child(body),
            )
            .children(self.job_line_note(window, cx))
    }

    /// The diff's lines. For a waiting job, the first line of each change has its keep or drop
    /// control after the text, and a click on a line of a hunk writes a note on it (#170). For a
    /// landed job that can be reverted, the control picks the change to revert.
    fn job_diff_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(DiffLoad::Ready(doc)) = self.jobs.diff() else {
            return Vec::new();
        };
        let marks = self.jobs.open().and_then(|id| self.jobs.marks(id));
        let editing = marks.and_then(Marks::editing).map(|(line, _)| line);
        let picks = !doc.landed
            || self.jobs.open().is_some_and(|id| {
                self.jobs.row_list().iter().any(|row| {
                    row.id == id && row.review.as_ref().is_some_and(|review| review.revertible)
                })
            });
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        range
            .filter_map(|ix| doc.line(ix).map(|line| (ix, line)))
            .map(|(ix, (line, kind))| {
                let unit = doc.unit_at(ix);
                let dropped =
                    unit.is_some_and(|unit| marks.is_some_and(|marks| marks.is_dropped(unit.id)));
                let color = match kind {
                    _ if dropped => c.faint,
                    LineKind::File => c.text,
                    LineKind::Hunk => c.accent_2,
                    LineKind::Added => c.diff_added,
                    LineKind::Removed => c.diff_removed,
                    LineKind::Plain => c.muted,
                };
                let takes_note = !doc.landed
                    && unit.is_some()
                    && matches!(kind, LineKind::Added | LineKind::Removed | LineKind::Plain);
                let toggle = doc.unit_from(ix).filter(|_| picks).map(|unit| {
                    let id = unit.id;
                    let label = match (doc.landed, dropped, unit.whole.is_some()) {
                        (false, false, false) => text::drop_change(),
                        (false, false, true) => text::drop_file(),
                        (false, true, false) => text::keep_change(),
                        (false, true, true) => text::keep_file(),
                        (true, false, false) => text::revert_change(),
                        (true, false, true) => text::revert_file(),
                        (true, true, false) => text::unrevert_change(),
                        (true, true, true) => text::unrevert_file(),
                    };
                    div()
                        .id(ElementId::NamedInteger("job-diff-drop".into(), id as u64))
                        .flex_none()
                        .px(px(s.pad_small))
                        .rounded(px(theme.radii.row))
                        .bg(hsla(if dropped {
                            c.warn.alpha(theme.opacity.pill_soft)
                        } else {
                            c.hover
                        }))
                        .text_color(hsla(if dropped { c.warn } else { c.text }))
                        .cursor_pointer()
                        .child(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some((_, marks)) = this.jobs.marked_diff() {
                                marks.toggle_drop(id);
                                cx.notify();
                            }
                        }))
                });
                let noted = marks.is_some_and(|marks| marks.has_note(ix));
                div()
                    .id(ElementId::NamedInteger("job-diff-line".into(), ix as u64))
                    .min_h(px(24.))
                    .h(px(24.))
                    .px(px(5.))
                    .py(px(1.))
                    .when(
                        !dropped && matches!(kind, LineKind::Added | LineKind::Removed),
                        |el| el.bg(hsla(color.alpha(0.10))),
                    )
                    .flex()
                    .items_center()
                    .whitespace_nowrap()
                    .text_color(hsla(color))
                    .child(widgets::diff_number(theme, ix))
                    .when(kind == LineKind::File, |el| {
                        el.font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(takes_note, |el| {
                        el.cursor_pointer()
                            .hover(|style| style.bg(hsla(c.hover)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.note_job_line(ix, window, cx);
                            }))
                    })
                    .when(editing == Some(ix), |el| el.bg(hsla(c.hover)))
                    .child(div().flex_none().child(if line.is_empty() {
                        " ".to_owned()
                    } else {
                        line
                    }))
                    .children(toggle)
                    .when(noted, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .text_color(hsla(c.accent_3))
                                .child(text::noted()),
                        )
                    })
                    .into_any_element()
            })
            .collect()
    }

    /// A click on a line of a waiting job's diff: its note is typed under the diff.
    fn note_job_line(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((doc, marks)) = self.jobs.marked_diff() else {
            return;
        };
        if marks.edit(&doc, ix) {
            self.jobs_line_focus.focus(window, cx);
            cx.notify();
        }
    }

    /// Under a waiting job's diff: how to write a note, or the line's note being typed.
    fn job_line_note(&self, window: &Window, cx: &mut Context<Self>) -> Option<Div> {
        let Some(DiffLoad::Ready(doc)) = self.jobs.diff() else {
            return None;
        };
        if doc.units.is_empty() || doc.landed {
            return None;
        }
        let marks = self.jobs.marks(self.jobs.open()?)?;
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let footer = div()
            .flex_none()
            .h(px(s.button + s.pad))
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .border_t_1()
            .border_color(hsla(c.line))
            .text_size(px(s.text_small));
        let Some((_, place)) = marks.editing() else {
            return Some(
                footer
                    .text_color(hsla(c.faint))
                    .child(text::line_note_hint()),
            );
        };
        let focused = self.jobs_line_focus.is_focused(window);
        let (before, after) = marks.input.split();
        let empty = before.is_empty() && after.is_empty();
        let shown = match (focused, empty) {
            (true, _) => format!("{before}▏{after}"),
            (false, true) => text::line_note_placeholder().to_owned(),
            (false, false) => format!("{before}{after}"),
        };
        let input = div()
            .id("job-line-note")
            .track_focus(&self.jobs_line_focus)
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .px(px(s.pad_small))
            .py(px(s.tiny))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if focused { c.accent } else { c.line }))
            .cursor_text()
            .text_color(hsla(if empty && !focused { c.faint } else { c.text }))
            .child(shown)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.jobs_line_focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .on_key_down(
                cx.listener(|this, event: &KeyDownEvent, _, cx| this.jobs_line_key(event, cx)),
            );
        Some(
            footer
                .child(div().flex_none().text_color(hsla(c.muted)).child(place))
                .child(input),
        )
    }

    /// Keys in the line note: Enter keeps it (an empty one removes it), Escape leaves it as it
    /// was. Neither closes the diff.
    fn jobs_line_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        if stroke.modifiers.control || stroke.modifiers.platform {
            return;
        }
        let typed = line_input::typed(
            stroke.key_char.as_deref(),
            stroke.modifiers.control,
            stroke.modifiers.platform,
        );
        let Some((_, marks)) = self.jobs.marked_diff() else {
            return;
        };
        match marks.input.key(&stroke.key, typed) {
            Outcome::Edited => {}
            Outcome::Submit => {
                marks.save_note();
                self.focus_pending = true;
            }
            Outcome::Cancel => {
                marks.cancel_note();
                self.focus_pending = true;
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn job_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let now = Utc::now();
        let open = self.jobs.open().map(ToOwned::to_owned);
        let (title_size, meta_size) = (s.text_title - 1., s.text_small);
        range
            .filter_map(|ix| self.jobs.visible_row(ix).map(|row| (ix, row)))
            .map(|(ix, row)| {
                let selected = open.as_deref() == Some(row.id.as_str());
                let id = row.id.clone();
                let landed_outside = row.landed_outside || self.outside_entry(&id).is_some();
                let state_color = if landed_outside {
                    c.good
                } else {
                    Dot::of(row.status).color(&theme)
                };
                // State text: provisional or landed, phase for merging jobs, else status label.
                let state_text = row.state_text().into_owned();
                // For merging and provisional jobs, a pill with accent color; otherwise colored
                // status text matching the row's status dot.
                let pill = row.status == Status::Merging || row.stage == Some(Stage::Provisional);
                let state_display = div()
                    .flex_none()
                    .max_w(px(220.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .when(pill, |el| {
                        el.text_color(hsla(c.accent_3))
                            .px(px(s.tiny))
                            .rounded(px(theme.radii.row))
                            .bg(hsla(c.accent.alpha(theme.opacity.pill)))
                    })
                    .when(!pill, |el| el.text_color(hsla(state_color)))
                    .child(state_text);
                // The task title, keeping semibold while secondary lines stay regular weight.
                let first = div()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .text_size(px(title_size))
                    .line_height(px(title_size * 1.42))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.ink))
                            .child(row.title.clone()),
                    )
                    .children(
                        row.gardener
                            .then(|| chip(&theme, gardener_label(), c.faint)),
                    )
                    .when(landed_outside, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .text_size(px(s.text_small))
                                .font_weight(FontWeight::NORMAL)
                                .text_color(hsla(c.good))
                                .child(text::landed_outside()),
                        )
                    });
                let agent_program = program_of(&row.agent);
                let agent_mark = (!row.agent.is_empty()).then(|| {
                    agent_icon(
                        icon_style::icon(&theme, &row.agent, agent_program),
                        14.,
                        provider_color(&theme, agent_program),
                    )
                });
                let agent_display = div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .max_w(px(s.jobs_agent_width + 24.))
                    .overflow_hidden()
                    .children(agent_mark)
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_color(hsla(c.muted))
                            .child(row.agent.clone()),
                    );
                // The outcome, how long and who did it; then when and with which model.
                let second = div()
                    .flex()
                    .items_center()
                    .gap(px(14.))
                    .overflow_hidden()
                    .text_size(px(meta_size))
                    .line_height(px(meta_size * 1.42))
                    .font_weight(FontWeight::NORMAL)
                    .child(
                        div()
                            .flex_none()
                            .font(self.fonts.mono.clone())
                            .text_size(px(meta_size - 1.))
                            .text_color(hsla(c.faint))
                            .font_features(no_ligatures())
                            .child(id.clone()),
                    )
                    .child(state_display)
                    .child(
                        div()
                            .flex_none()
                            .text_color(hsla(c.muted))
                            .child(duration(row.seconds(now))),
                    )
                    .child(agent_display)
                    .child(
                        div()
                            .flex_none()
                            .text_color(hsla(c.faint))
                            .child(short_time(row.started)),
                    )
                    .when(!row.model.is_empty(), |el| {
                        el.child(
                            div()
                                .min_w_0()
                                .max_w(px(s.jobs_model_width))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_color(hsla(c.faint))
                                .child(display_name(&row.model)),
                        )
                    })
                    .children(row.cause.clone().map(|cause| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_color(hsla(c.bad))
                            .child(cause)
                    }));
                let review_labels: Vec<&'static str> =
                    TagKind::list(row.tags()).map(TagKind::label).collect();
                let review_text = (!review_labels.is_empty()).then(|| review_labels.join(" · "));
                let changed = self.job_changes.get(&id);
                let row = div()
                    .id(ElementId::NamedInteger("job".into(), ix as u64))
                    .relative()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(15.))
                    .px(px(s.page_pad))
                    .py(px(ROW_PAD))
                    .border_b_1()
                    .border_color(hsla(c.line))
                    .text_color(hsla(c.muted))
                    .cursor_pointer()
                    .when(selected, |el| {
                        el.bg(hsla(c.wash)).child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .w(px(3.))
                                .bg(hsla(c.accent_2)),
                        )
                    })
                    .when(!selected, |el| pressable(el, &theme, 0.))
                    .child(
                        div()
                            .flex_none()
                            .size(px(s.status_dot))
                            .rounded_full()
                            .bg(hsla(state_color)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(LINE_GAP))
                            .child(first)
                            .child(second),
                    )
                    .when_some(review_text, |el, review| {
                        el.child(
                            div()
                                .flex_none()
                                .whitespace_nowrap()
                                .text_size(px(meta_size))
                                .font_weight(FontWeight::NORMAL)
                                .text_color(hsla(c.muted))
                                .child(review),
                        )
                    })
                    .child(jobs_icon(JobsIcon::Right, 14., c.muted))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_job(&id, cx)));
                // Keep uniform_list's measured row height stable during the stamp.
                div()
                    .relative()
                    .h(px(row_height(title_size, meta_size)))
                    .overflow_hidden()
                    .child(job_feedback(div().size_full().child(row), changed, &theme))
                    .into_any_element()
            })
            .collect()
    }

    fn job_panel(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = self.jobs.open()?.to_owned();
        let theme = self.theme.clone();
        // Beside its diff the report is on the left, where the list was.
        let side = if self.jobs.diff().is_some() {
            Side::Left
        } else {
            theme.layout.jobs_panel
        };
        let s = &theme.sizes;
        let c = &theme.colors;
        let detail = match self.jobs.detail(&id) {
            Some(Loaded::Ready(detail)) => Some(detail.as_ref()),
            _ => None,
        };
        // The row is the fresher of the two; the detail covers a job that left the list.
        let row = self.jobs.row_list().iter().find(|row| row.id == id);
        let status = row
            .map(|row| row.status)
            .or(detail.map(|detail| detail.job.status));
        let now = Utc::now();
        let agent = row
            .map(|row| row.agent.as_str())
            .or(detail.map(|detail| detail.job.agent.as_str()))
            .filter(|agent| !agent.is_empty());
        let spent = row
            .map(|row| row.seconds(now))
            .or(detail.map(|detail| detail.job.elapsed(now)));
        let title = row.map(|row| row.title.clone()).or_else(|| {
            detail.and_then(|detail| {
                let first = detail.job.full_task.trim().lines().next();
                first.map(ToOwned::to_owned)
            })
        });
        let head = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .children(agent.map(|agent| {
                let program = program_of(agent);
                agent_icon(
                    icon_style::icon(&theme, agent, program),
                    18.,
                    provider_color(&theme, program),
                )
            }))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .font_features(no_ligatures())
                    .child(match spent {
                        Some(spent) => format!("{id} · {}", duration(spent)),
                        None => id.clone(),
                    }),
            )
            .child(div().flex_1())
            .child(
                self.icon_button("close-job", Icon::Close, cx)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_job_diff(cx);
                        this.jobs.close();
                        cx.notify();
                    })),
            );
        let body = div()
            .id("job-panel-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(s.small));
        let body = match self.jobs.detail(&id) {
            None | Some(Loaded::Loading) => body.child(note(&theme, text::reading_one())),
            Some(Loaded::Failed(error)) => body.child(
                div()
                    .text_size(px(s.text_label))
                    .text_color(hsla(c.bad))
                    .child(error.clone()),
            ),
            Some(Loaded::Ready(detail)) => self.job_detail(
                body,
                detail,
                status.unwrap_or(detail.job.status),
                window,
                cx,
            ),
        };
        let panel = div()
            .relative()
            .size_full()
            .p(px(21.))
            .text_size(px(13.))
            .flex_none()
            .flex()
            .flex_col()
            .bg(hsla(c.sidebar))
            .map(|el| match side {
                Side::Right => el.border_l_1(),
                Side::Left => el.border_r_1(),
            })
            .border_color(hsla(c.line))
            .child(head)
            .children(title.map(|title| {
                div()
                    .flex_none()
                    .pt(px(18.))
                    .pb(px(8.))
                    .text_size(px(17.))
                    .line_height(px(24.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .child(title)
            }))
            .child(body);
        Some(
            div()
                .w(gpui::relative(0.30))
                .min_w(px(300.))
                .max_w(px(510.))
                .h_full()
                .flex_none()
                .overflow_hidden()
                .child(inspector(panel, id, &theme))
                .into_any_element(),
        )
    }

    fn job_detail(
        &self,
        body: gpui::Stateful<Div>,
        detail: &JobDetail,
        status: roomia_core::jobs::Status,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let job = &detail.job;
        let field = |label: &'static str, value: String| {
            div()
                .flex()
                .gap(px(s.pad_small))
                .text_size(px(s.text_small))
                .child(
                    div()
                        .flex_none()
                        .w(px(s.jobs_duration_width))
                        .text_color(hsla(c.faint))
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(value))
        };
        let section = |title: &'static str| {
            div()
                .text_size(px(s.text_title))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hsla(c.ink))
                .child(title)
        };
        // A heading inside a fold.
        let sub = |title: &'static str| section(title).text_size(px(13.));
        // One part of the report: its heading, 24px below the last part, and what goes under it.
        // The body's own gap makes up the rest of both spaces.
        let block = |title: &'static str| {
            div()
                .flex()
                .flex_col()
                .gap(px(s.small))
                .pt(px(24. - s.small))
                .child(section(title).mb(px(10. - s.small)))
        };
        let text = |value: String| {
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.text))
                .child(value)
        };
        // A part of the agent's report, formatted as chat prose.
        let fonts = self.fonts.clone();
        let prose = |part: &str, value: String| Prose {
            key: format!("job-{}-{part}", job.id).into(),
            text: value,
            theme: theme.clone(),
            fonts: fonts.clone(),
            wave: None,
        };
        let dash = || "–".to_owned();
        let agent = match &job.account {
            Some(account) if account != &job.agent => format!("{} ({account})", job.agent),
            _ => job.agent.clone(),
        };
        let seconds = job.elapsed(Utc::now());
        let now = Instant::now();
        let id = job.id.clone();
        let cancelling = self.jobs.running.as_deref() == Some(id.as_str());

        let mut actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(9.))
            .pt(px(12.))
            .child({
                let id = id.clone();
                button(&theme, "job-open-chat", text::open_chat(), true)
                    .on_click(cx.listener(move |this, _, _, cx| this.open_job_chat(&id, cx)))
            })
            .child({
                let id = id.clone();
                button(&theme, "job-copy-id", text::copy_id(), false).on_click(cx.listener(
                    move |this, _, _, cx| {
                        cx.write_clipboard(
                            gpui::ClipboardKind::Standard,
                            ClipboardItem::new_string(id.clone()),
                        );
                        this.show_toast(text::copied_id().into(), cx);
                    },
                ))
            });
        if cancellable(status) {
            let id = id.clone();
            actions = actions.child(
                button(
                    &theme,
                    "job-cancel",
                    if cancelling {
                        text::cancelling()
                    } else {
                        text::cancel()
                    },
                    false,
                )
                .text_color(hsla(c.bad))
                .on_click(cx.listener(move |this, _, _, cx| this.cancel_job(&id, cx))),
            );
        }
        let diagnostics = detail.log.clone().map(|log| {
            div()
                .flex()
                .items_center()
                .gap(px(s.tiny))
                .child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(text::diagnostics()),
                )
                .child(
                    div()
                        .id("job-open-log")
                        .flex_none()
                        .px(px(s.pad_small))
                        .py(px(s.tiny))
                        .rounded(px(theme.radii.button))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .map(|el| pressable(el, &theme, theme.radii.button))
                        .child(text::open_log())
                        .on_click(cx.listener(move |_, _, _, cx| cx.open_with_system(&log))),
                )
        });

        let review = self
            .jobs
            .row_list()
            .iter()
            .find(|row| row.id == id)
            .and_then(|row| row.review.clone());
        let merge_entry = self.merge_entry(&id);
        // The note and its colour: a bypass warns, a hand landing is muted.
        let merge_note = job
            .landed_outside
            .as_ref()
            .map(|landing| (landing.line(), landing.kind))
            .or_else(|| match &merge_entry?.state {
                QueueState::LandedOutside(line, kind) => Some((line.clone(), *kind)),
                _ => None,
            })
            .map(|(line, kind)| (line, kind_color(kind, &self.theme)));
        let recorded_diff = job
            .landed_outside
            .as_ref()
            .map(|landing| Diff::Ready(landing.files.clone()));
        let diff = recorded_diff
            .as_ref()
            .or(detail.report.changes.as_ref())
            .or_else(|| merge_entry?.diff(&self.merge_diffs));
        let error = if merge_note.is_some() {
            None
        } else {
            job.error.clone()
        };
        let row = self.jobs.row_list().iter().find(|row| row.id == id);
        let landed_outside = job.landed_outside.is_some() || self.outside_entry(&id).is_some();
        let outcome = outcome_line(
            status,
            row.and_then(|row| row.stage),
            landed_outside,
            error.as_deref(),
        );
        // The outcome line has the cause in one line; the whole error is folded under it.
        let saved_note = error
            .as_deref()
            .filter(|error| kept_checkout(error))
            .map(|_| {
                if detail.nothing_to_save {
                    text::nothing_to_save()
                } else {
                    text::work_kept()
                }
            });
        let details = error
            .as_deref()
            .map(|error| technical(error, detail.nothing_to_save))
            .filter(|whole| !outcome.ends_with(whole.as_str()));
        let details_open = self.jobs.expanded(Fold::Error);

        let (done, left) = detail
            .reply
            .as_deref()
            .map(done_and_left)
            .unwrap_or_default();
        // A reply that is not in the report format is shown from its start.
        let reply_preview = detail
            .reply
            .as_deref()
            .filter(|_| done.is_none() && left.is_none())
            .map(|reply| {
                let reply = display_report(reply);
                preview_text(reply, PREVIEW_LINES, PREVIEW_CHARS, detail.reply_cut).0
            });
        // Who did it and how long it took, in sentences.
        let who = (!agent.is_empty()).then(|| match job.model.as_deref() {
            Some(model) => text::report_who_model(&agent, &display_name(model)),
            None => text::report_who(&agent),
        });
        let started = short_time(job.started);
        let spent = duration(seconds);
        let when = if job.finished.is_some() {
            text::report_took(&started, &spent)
        } else if matches!(status, Status::Queued | Status::Waiting) {
            // These count no runtime.
            text::report_not_running(&started)
        } else {
            text::report_so_far(&started, &spent)
        };
        let summary = match who {
            Some(who) => format!("{who} {when}"),
            None => when,
        };
        let task_open = self.jobs.expanded(Fold::Task);
        // The quota fold holds all the technical fields, the quota readings among them.
        let technical_open = self.jobs.expanded(Fold::Quota);
        let fold_head = |button_id: &'static str,
                         title: &'static str,
                         fold: Fold,
                         open: bool,
                         cx: &mut Context<Self>| {
            section(title)
                .flex()
                .items_center()
                .gap(px(6.))
                .pt(px(24. - s.small))
                .id(button_id)
                .cursor_pointer()
                .hover(|style| style.text_color(hsla(c.text)))
                .child(jobs_icon(
                    if open {
                        JobsIcon::Down
                    } else {
                        JobsIcon::Right
                    },
                    12.,
                    c.muted,
                ))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.jobs.toggle_fold(fold);
                    cx.notify();
                }))
        };
        let chat_link = |link_id: &'static str, job_id: String, cx: &mut Context<Self>| {
            div().flex().child(
                div()
                    .id(link_id)
                    .cursor_pointer()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.accent_2))
                    .hover(|style| style.underline())
                    .child(text::see_chat())
                    .on_click(cx.listener(move |this, _, _, cx| this.open_job_chat(&job_id, cx))),
            )
        };

        // State and model in one muted line, red when the job says why it stopped.
        let mut state = outcome;
        if landed_outside {
            state = format!("{state} · {}", text::landed_outside());
        }
        if let Some(model) = job.model.as_deref() {
            state = format!("{state} · {}", display_name(model));
        }
        let body = body
            .child(
                div()
                    .text_color(hsla(if error.is_some() { c.bad } else { c.muted }))
                    .child(state),
            )
            .child(actions)
            .when_some(saved_note, |el, saved| el.child(note(&theme, saved)))
            .when_some(details, |el, details| {
                el.child(fold_head(
                    "job-fold-error",
                    text::section_details(),
                    Fold::Error,
                    details_open,
                    cx,
                ))
                .when(details_open, |el| {
                    el.child(
                        text(details)
                            .text_color(hsla(c.muted))
                            .font(self.fonts.mono.clone()),
                    )
                })
            })
            .when_some(review, |el, review| {
                el.child(
                    block(text::section_review())
                        .child(self.job_review(&id, status, review, window, cx)),
                )
            })
            .when_some(self.jobs.command_error(&id, now), |el, error| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.bad))
                        .child(error.to_owned()),
                )
            })
            .when_some(diff, |el, diff| {
                el.child(block(text::section_changes()).child(self.job_changed_files(diff, cx)))
            })
            // Who did it and when, then what the agent says it did and what came of it.
            .child(
                block(text::section_activity()).child(
                    div()
                        .line_height(px(13. * 1.5))
                        .text_color(hsla(c.text))
                        .child(summary),
                ),
            )
            .when_some(done, |el, done| {
                el.child(block(text::section_done()).child(prose("done", done)))
            })
            .when_some(left, |el, left| {
                el.child(block(text::section_left()).child(prose("left", left)))
            })
            .when_some(reply_preview, |el, reply| {
                el.child(block(text::section_reply()).child(prose("reply", reply)))
            })
            .when(detail.reply.is_some(), |el| {
                el.child(chat_link("job-reply-chat", id.clone(), cx))
            })
            .when(detail.reply.is_none() && !status.pending(), |el| {
                el.child(block(text::section_reply()).child(note(&theme, text::no_reply())))
            })
            .when_some(detail.report.verdict.as_ref(), |el, verdict| {
                el.child(
                    block(text::section_verdict())
                        .child(text(verdict_line(verdict)).text_size(px(13.))),
                )
            })
            .when_some(merge_note, |el, (note, color)| {
                el.child(
                    block(text::section_merge())
                        .child(text(note).text_size(px(13.)).text_color(hsla(color))),
                )
            })
            .when_some(deviation_summary(job), |el, (heading, lines)| {
                el.child(
                    div()
                        .pt(px(24. - s.small))
                        .text_size(px(s.text_small))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(hsla(c.muted))
                        .child(heading),
                )
                .children(lines.into_iter().map(|line| {
                    text(line)
                        .text_color(hsla(c.muted))
                        .font(self.fonts.mono.clone())
                }))
            });
        let body = body.child(fold_head(
            "job-fold-task",
            text::section_task(),
            Fold::Task,
            task_open,
            cx,
        ));
        let body = body.when(task_open, |el| {
            el.child(text(job.full_task.trim().to_owned()))
                .child(chat_link("job-task-chat", id.clone(), cx))
        });
        // The raw fields, for whoever wants them.
        body.child(fold_head(
            "job-fold-technical",
            text::section_technical(),
            Fold::Quota,
            technical_open,
            cx,
        ))
        .when(technical_open, |el| {
            el.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s.small))
                    .children(diagnostics)
                    .child(field(text::field_agent(), agent))
                    .child(field(
                        text::field_model(),
                        job.model.as_deref().map(display_name).unwrap_or_else(dash),
                    ))
                    .child(field(
                        text::field_effort(),
                        job.effort
                            .map(|effort| effort.name().to_owned())
                            .unwrap_or_else(dash),
                    ))
                    .when_some(job.role.clone(), |el, role| {
                        el.child(field(text::field_role(), role))
                    })
                    .child(field(text::field_started(), local_time(job.started)))
                    .child(field(
                        text::field_finished(),
                        job.finished.map(local_time).unwrap_or_else(dash),
                    ))
                    .child(field(
                        text::field_duration(),
                        against_estimate(seconds, job.estimate_minutes),
                    )),
            )
            .when_some(detail.report.cost, |el, cost| {
                el.child(sub(text::section_cost())).child(text(cost.line()))
            })
            .when_some(
                detail
                    .prompt_parts
                    .as_ref()
                    .filter(|parts| !parts.is_empty()),
                |el, parts| {
                    el.child(sub(text::section_prompt()))
                        .children(parts.iter().map(|part| {
                            text(prompt_part_line(part))
                                .text_color(hsla(c.faint))
                                .font(self.fonts.mono.clone())
                        }))
                },
            )
            .when(!job.quota_attempts.is_empty(), |el| {
                el.child(sub(text::section_quota())).children(
                    job.quota_attempts
                        .iter()
                        .map(|attempt| text(quota_line(attempt)).font(self.fonts.mono.clone())),
                )
            })
        })
    }

    /// The review actions of the open job: its tags, Open diff, Mark as reviewed and, for a job
    /// that waits for review, approve, send back and reject.
    fn job_review(
        &self,
        id: &str,
        status: Status,
        review: ReviewState,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let idle = self.jobs.running.is_none();
        // Present only once the diff was on screen: the receipt rule.
        let receipt = self.jobs.receipt(id).map(ToOwned::to_owned);
        let hint = |text: &'static str| {
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(text)
        };
        let row = || div().flex().flex_wrap().items_center().gap(px(s.small));
        // What a model said, which is no party's review.
        let auto_note = review.auto.as_ref().map(|auto| {
            let (line, color) = if auto.cleared {
                let reviewer = auto.reviewer.clone().unwrap_or_default();
                (text::auto_cleared(&reviewer), c.faint)
            } else {
                (text::auto_escalated(&auto.reason), c.warn)
            };
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(color))
                .child(SharedString::from(line))
        });

        let can_open = review.no_diff.is_none();
        let open = review_button(&theme, "job-open-diff", text::open_diff(), can_open)
            .when(can_open, |el| {
                el.on_click(cx.listener(|this, _, window, cx| this.open_job_diff(window, cx)))
            });
        let mark = receipt
            .clone()
            .filter(|_| idle && can_open && !review.tags.user)
            .map(|receipt| ReviewCommand::Mark { receipt });
        let mark = self.command_button(id, "job-mark-reviewed", text::mark_reviewed(), mark, cx);
        let why = review.no_diff.map(no_diff_reason).or_else(|| {
            if review.tags.user {
                Some(text::user_marked())
            } else {
                receipt.is_none().then(text::open_first)
            }
        });

        let mut block = div()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .when(!review.tags.is_empty(), |el| {
                el.child(
                    row().children(TagKind::list(review.tags).map(|tag| tag_chip(&theme, tag))),
                )
            })
            .child(row().child(open).child(div().relative().child(job_feedback(
                div().child(mark),
                self.job_changes.get(id),
                &theme,
            ))))
            .when_some(why, |el, why| el.child(hint(why)));
        if let Some(by) = review.rejected_by.filter(|_| status == Status::Blocked) {
            let chosen = review.next_step;
            let open = idle && matches!(chosen, None | Some(NextStep::Later));
            let mut steps = vec![
                (NextStep::Redo, "job-next-redo", text::next_redo()),
                (
                    NextStep::Stronger,
                    "job-next-stronger",
                    text::next_stronger(),
                ),
                (NextStep::Effort, "job-next-effort", text::next_effort()),
                (NextStep::Later, "job-next-later", text::next_later()),
            ];
            if by == Reviewer::User {
                steps.push((NextStep::Leader, "job-next-leader", text::next_leader()));
            }
            let mut buttons = row();
            for (step, button_id, label) in steps {
                let command = open.then_some(ReviewCommand::Next { step });
                buttons = buttons.child(self.command_button(id, button_id, label, command, cx));
            }
            return block
                .child(hint(text::next_question()))
                .child(buttons)
                .when_some(chosen, |el, step| {
                    el.child(hint(if step == NextStep::Later {
                        text::left_for_later()
                    } else {
                        text::sent_to_leader()
                    }))
                });
        }
        if status != Status::Review {
            // Its own row, after everything that was there, so nothing moves.
            return block
                .when(review.revertible, |el| {
                    // With changes picked on the diff, only those go back; the label says so.
                    let only = self
                        .jobs
                        .marks(id)
                        .map(Marks::to_revert)
                        .unwrap_or_default();
                    let count = only.len();
                    let label = if count == 0 {
                        text::revert()
                    } else {
                        text::revert_chosen()
                    };
                    let command = idle.then_some(ReviewCommand::Revert { only });
                    el.child(row().child(self.command_button(id, "job-revert", label, command, cx)))
                        .when(count > 0, |el| {
                            el.child(
                                div()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.warn))
                                    .child(SharedString::from(text::revert_chosen_note(count))),
                            )
                        })
                })
                .when(review.asked_leader && status == Status::Done, |el| {
                    el.child(hint(text::sent_to_leader()))
                })
                .when_some(auto_note, |el, note| el.child(note));
        }

        let typed = self.jobs.note.text().trim().to_owned();
        let typed = (!typed.is_empty()).then_some(typed);
        // What was picked on the diff counts only while that diff is the one that was shown.
        let marks = receipt.as_ref().and_then(|_| self.jobs.marks(id));
        let dropped = marks.map(Marks::dropped).unwrap_or_default();
        let all_dropped = marks.is_some_and(Marks::drops_everything);
        let line_notes = marks.map(Marks::notes).unwrap_or_default();
        let why = if typed.is_none() {
            Some(if line_notes.is_empty() {
                text::need_note()
            } else {
                text::need_reason()
            })
        } else {
            receipt.is_none().then(text::open_first)
        };
        let dropped_count = dropped.len();
        let note_count = line_notes.len();
        let approve = receipt
            .zip(typed.clone())
            .filter(|_| idle && !all_dropped)
            .map(|(receipt, reason)| ReviewCommand::Approve {
                receipt,
                reason,
                dropped,
            });
        let send_back = (typed.is_some() || !line_notes.is_empty())
            .then(|| send_back_note(typed.as_deref().unwrap_or_default(), &line_notes))
            .filter(|_| idle)
            .map(|note| ReviewCommand::SendBack { note });
        let ask_leader = (idle && !review.asked_leader).then(|| ReviewCommand::AskLeader {
            reason: typed.clone().unwrap_or_default(),
        });
        let reject = typed
            .filter(|_| idle)
            .map(|reason| ReviewCommand::Reject { reason });

        let focused = self.jobs_note_focus.is_focused(window);
        let (before, after) = self.jobs.note.split();
        let empty = before.is_empty() && after.is_empty();
        let shown = match (focused, empty) {
            (true, _) => format!("{before}▏{after}"),
            (false, true) => text::note_placeholder().to_owned(),
            (false, false) => format!("{before}{after}"),
        };
        let input = div()
            .id("job-review-note")
            .track_focus(&self.jobs_note_focus)
            .min_h(px(s.button + s.small))
            .px(px(s.pad_small))
            .py(px(s.tiny))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if focused { c.accent } else { c.line }))
            .cursor_text()
            .text_size(px(s.text_small))
            .text_color(hsla(if empty && !focused { c.faint } else { c.text }))
            .child(shown)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.jobs_note_focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .on_key_down(
                cx.listener(|this, event: &KeyDownEvent, _, cx| this.jobs_note_key(event, cx)),
            );

        block = block.child(input).child(
            row()
                .child(self.command_button(id, "job-approve", text::approve(), approve, cx))
                .child(self.command_button(id, "job-send-back", text::send_back(), send_back, cx))
                .child(self.command_button(id, "job-reject", text::reject(), reject, cx)),
        );
        // Its own row, after everything that was there, so nothing moves.
        block
            .when_some(why, |el, why| el.child(hint(why)))
            .child(row().child(self.command_button(
                id,
                "job-ask-leader",
                text::ask_leader(),
                ask_leader,
                cx,
            )))
            .when(review.asked_leader, |el| {
                el.child(hint(text::sent_to_leader()))
            })
            // What the diff's picks do to these buttons, below them so they stay in place.
            .when(dropped_count > 0, |el| {
                let text: SharedString = if all_dropped {
                    text::all_dropped().into()
                } else {
                    text::dropped_warning(dropped_count).into()
                };
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(text),
                )
            })
            .when(note_count > 0, |el| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(text::line_notes(note_count)),
                )
            })
            .when_some(auto_note, |el, note| el.child(note))
    }

    /// A button that runs `command` on job `id`; without one it is drawn disabled.
    fn command_button(
        &self,
        id: &str,
        button_id: &'static str,
        label: &'static str,
        command: Option<ReviewCommand>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let el = review_button(&self.theme, button_id, label, command.is_some());
        let Some(command) = command else {
            return el;
        };
        let id = id.to_owned();
        el.on_click(cx.listener(move |this, _, _, cx| this.review_job(&id, command.clone(), cx)))
    }

    fn jobs_note_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        // Shortcuts pass, and so does the Escape that closes the diff around the panel.
        if stroke.modifiers.control
            || stroke.modifiers.platform
            || (stroke.key == "escape" && self.jobs.diff().is_some())
        {
            return;
        }
        let typed = line_input::typed(
            stroke.key_char.as_deref(),
            stroke.modifiers.control,
            stroke.modifiers.platform,
        );
        match self.jobs.note.key(&stroke.key, typed) {
            Outcome::Edited | Outcome::Submit => {}
            Outcome::Cancel => {
                self.jobs.note = LineInput::default();
                self.focus_pending = true;
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Shows the open job's diff, read off the UI thread.
    fn open_job_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let Some(id) = self.jobs.open_diff() else {
            return;
        };
        self.jobs_diff_scroll = UniformListScrollHandle::new();
        self.jobs_diff_focus.focus(window, cx);
        cx.spawn(async move |this, cx| {
            let (read_room, read_id) = (room.clone(), id.clone());
            let doc = cx
                .background_executor()
                .spawn(async move { job_read::diff(&read_room, &read_id) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.jobs.set_diff(&room, &id, doc) {
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Back to the list, from the arrow or Escape.
    pub(super) fn close_job_diff(&mut self, cx: &mut Context<Self>) {
        if self.jobs.close_diff() {
            self.focus_pending = true;
            cx.notify();
        }
    }

    /// Runs a review command on the selected room off the UI thread, then reads the room and its
    /// history again. A decision that core took closes the diff.
    fn review_job(&mut self, id: &str, command: ReviewCommand, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let Some(id) = self.jobs.start_command(id) else {
            return;
        };
        let binary = self.roomia.clone();
        let visible_for = secs(self.settings.jobs.cancel_error_visible_s);
        let decides = !matches!(command, ReviewCommand::Mark { .. });
        // These take what was picked on the diff with them.
        let uses_marks = matches!(
            command,
            ReviewCommand::Approve { .. }
                | ReviewCommand::SendBack { .. }
                | ReviewCommand::Reject { .. }
                | ReviewCommand::Revert { .. }
        );
        cx.spawn(async move |this, cx| {
            let (run_room, run_id) = (room.clone(), id.clone());
            let result = cx
                .background_executor()
                .spawn(async move { job_read::review(binary, &run_room, &run_id, command) })
                .await;
            let failed = result.is_err();
            let alive = this.update(cx, |app, cx| {
                app.jobs
                    .finish_command(&id, result, Instant::now(), visible_for);
                if !failed && uses_marks && app.shell.selected() == Some(room.as_path()) {
                    app.jobs.clear_marks(&id);
                }
                if !failed
                    && decides
                    && app.shell.selected() == Some(room.as_path())
                    && app.jobs.open() == Some(id.as_str())
                {
                    app.jobs.note = LineInput::default();
                    app.close_job_diff(cx);
                }
                app.read_jobs(cx);
                app.read_selected_room(cx);
                cx.notify();
            });
            if failed && alive.is_ok() {
                cx.background_executor().timer(visible_for).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();
        cx.notify();
    }

    fn merge_entry(&self, id: &str) -> Option<&MergeEntry> {
        let Some(Details::Ready(details)) = self.shell.details() else {
            return None;
        };
        details.merge.entries.iter().find(|entry| entry.id == id)
    }

    fn outside_entry(&self, id: &str) -> Option<&MergeEntry> {
        self.merge_entry(id)
            .filter(|entry| matches!(entry.state, QueueState::LandedOutside(..)))
    }

    /// The changed files of the sealed job, one clickable row per path with its totals.
    fn job_changed_files(&self, diff: &Diff, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let (s, c) = (&theme.sizes, &theme.colors);
        let files = match diff {
            Diff::Ready(files) => files.as_slice(),
            _ => &[],
        };
        div()
            .flex()
            .flex_col()
            .text_size(px(13.))
            .child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(if matches!(diff, Diff::Failed(_)) {
                        c.bad
                    } else {
                        c.faint
                    }))
                    .child(diff.summary()),
            )
            .children(files.iter().enumerate().map(|(n, file)| {
                let path = file.path.clone();
                let (folder, name) = split_path(&file.path);
                let total = |value: String, color: Color| {
                    div().flex_none().text_color(hsla(color)).child(value)
                };
                let row = div()
                    .id(ElementId::NamedInteger("job-file".into(), n as u64))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .py(px(11.))
                    .border_b_1()
                    .border_color(hsla(c.line))
                    .cursor_pointer()
                    .hover(|style| style.bg(hsla(c.hover)))
                    .child(icon(Icon::File, 14., c.muted))
                    .child(
                        // The folder gives way first, so the file name stays readable.
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .text_color(hsla(c.faint))
                                    .child(folder.to_owned()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(hsla(c.text))
                                    .child(name.to_owned()),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.open_in_editor(&path, cx)));
                match (file.added, file.removed) {
                    (Some(added), Some(removed)) => row
                        .child(total(format!("+{added}"), c.diff_added))
                        .child(total(format!("−{removed}"), c.diff_removed)),
                    _ => row.child(total(text::binary().to_owned(), c.muted)),
                }
            }))
            .when_some(self.open_error.clone(), |el, error| {
                el.child(div().text_color(hsla(c.bad)).child(error))
            })
    }

    /// A click on a changed file: opens it, resolved against the room's workspace folder, with
    /// `editor.command` (the system's default app when it is empty). A failure shows under the
    /// file list.
    pub(super) fn open_in_editor(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some(Details::Ready(details)) = self.shell.details() else {
            return;
        };
        let base = details.workspace.clone();
        let template = self.settings.editor.command.clone();
        let mut spawner = ProcessSpawner {
            system: |path: &Path| cx.open_with_system(path),
        };
        self.open_error = open_external::open(&mut spawner, &template, &base, path).err();
        cx.notify();
    }

    pub(super) fn toggle_job(&mut self, id: &str, cx: &mut Context<Self>) {
        self.open_error = None;
        if let Some(id) = self.jobs.toggle(id) {
            self.read_job_detail(id, cx);
        }
        self.read_merge_diffs(cx);
        cx.notify();
    }

    /// Reads the open job again when its row moved on (a running job finished).
    pub(super) fn refresh_open_job(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.jobs.load_if_needed() {
            crate::crash::event("job finished");
            self.read_job_detail(id, cx);
        }
    }

    fn read_job_detail(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let reply_bytes = self.settings.jobs.reply_preview_kib.saturating_mul(1024);
        cx.spawn(async move |this, cx| {
            let (read_room, read_id) = (room.clone(), id.clone());
            let detail = cx
                .background_executor()
                .spawn(async move { job_read::detail(&read_room, &read_id, reply_bytes) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.jobs.set_detail(&room, &id, detail) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn open_job_chat(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        self.open_chat(room, id.to_owned(), Tab::Jobs, cx);
    }

    fn cancel_job(&mut self, id: &str, cx: &mut Context<Self>) {
        self.run_job_command(JobCommand::Cancel, id, cx);
    }

    /// Runs `roomia job cancel|dismiss ID` on the selected room off the UI thread, with
    /// `jobs.cancel_timeout_s`, then reads the room and its history again. The Jobs panel's
    /// Cancel and the chair tile's X both come here.
    pub(super) fn run_job_command(
        &mut self,
        command: JobCommand,
        id: &str,
        cx: &mut Context<Self>,
    ) {
        self.run_on_job(
            id,
            move |binary, room, id, timeout| job_read::run(binary, room, command, id, timeout),
            cx,
        );
    }

    /// Cancels one waiting turn of job `id`; the other turns and the replies stay.
    pub(super) fn cancel_queued_turn(&mut self, id: &str, turn: TurnId, cx: &mut Context<Self>) {
        self.run_on_job(
            id,
            move |binary, room, id, timeout| {
                let binary = binary.map_err(|error| format!("No roomia binary\n{error}"))?;
                let binary = std::path::absolute(binary).map_err(|error| error.to_string())?;
                capture(cancel_turn_command(&binary, room, id, turn), timeout)
                    .and_then(|output| output.ensure_success("roomia"))
                    .map_err(|error| format!("{error:#}"))
            },
            cx,
        );
    }

    fn run_on_job(
        &mut self,
        id: &str,
        run: impl FnOnce(Result<PathBuf, String>, &Path, &str, Duration) -> Result<(), String>
        + Send
        + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let Some(id) = self.jobs.start_command(id) else {
            return;
        };
        let binary = self.roomia.clone();
        let timeout = secs(self.settings.jobs.cancel_timeout_s);
        let visible_for = secs(self.settings.jobs.cancel_error_visible_s);
        cx.spawn(async move |this, cx| {
            let read_id = id.clone();
            let result = cx
                .background_executor()
                .spawn(async move { run(binary, &room, &read_id, timeout) })
                .await;
            let failed = result.is_err();
            let alive = this.update(cx, |app, cx| {
                app.jobs
                    .finish_command(&id, result, Instant::now(), visible_for);
                app.check_chat_now(&id);
                app.read_jobs(cx);
                app.read_selected_room(cx);
                cx.notify();
            });
            if failed && alive.is_ok() {
                cx.background_executor().timer(visible_for).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();
        cx.notify();
    }
}

/// `roomia --room ROOM jobs cancel JOB TURN`: names one turn of one job's conversation.
pub(super) fn cancel_turn_command(binary: &Path, room: &Path, job: &str, turn: TurnId) -> Command {
    let mut command = Command::new(binary);
    command
        .arg("--room")
        .arg(room)
        .args(["jobs", "cancel", job])
        .arg(turn.0.to_string());
    command
}

mod text {
    use roomia_i18n::t;

    pub fn select_room() -> &'static str {
        t("jobs.select_room", "Select a room to see its jobs.")
    }

    pub fn reading() -> &'static str {
        t("jobs.reading", "Reading jobs...")
    }

    pub fn empty() -> &'static str {
        t("jobs.empty", "No jobs in this room yet.")
    }

    pub fn history_heading() -> &'static str {
        t("jobs.history_heading", "History, newest first")
    }

    pub fn count_one() -> &'static str {
        t("jobs.count_one", "1 job")
    }

    pub fn count_many(count: usize) -> String {
        t("jobs.count_many", "{count} jobs").replace("{count}", &count.to_string())
    }

    pub fn count_of(shown: usize, total: usize) -> String {
        t("jobs.count_of", "{shown} of {total}")
            .replace("{shown}", &shown.to_string())
            .replace("{total}", &total.to_string())
    }

    pub fn no_matches() -> &'static str {
        t("jobs.no_matches", "No job matches the filters.")
    }

    pub fn filter_state() -> &'static str {
        t("jobs.filter.state", "State")
    }

    pub fn filter_agent() -> &'static str {
        t("jobs.filter.agent", "Agent")
    }

    pub fn filter_reviewer() -> &'static str {
        t("jobs.filter.reviewer", "Reviewer")
    }

    pub fn filter_placeholder() -> &'static str {
        t("jobs.filter.text_placeholder", "Filter by title or id")
    }

    pub fn landed_outside() -> &'static str {
        t("jobs.landed_outside", "landed outside")
    }

    pub fn reading_one() -> &'static str {
        t("jobs.reading_one", "Reading job...")
    }

    pub fn open_chat() -> &'static str {
        t("jobs.open_chat", "Open chat")
    }

    pub fn copied_id() -> &'static str {
        t("jobs.copied_id", "Copied")
    }

    pub fn copy_id() -> &'static str {
        t("jobs.copy_id", "Copy id")
    }

    pub fn cancelling() -> &'static str {
        t("jobs.cancelling", "Cancelling…")
    }

    pub fn cancel() -> &'static str {
        t("jobs.cancel", "Cancel")
    }

    pub fn diagnostics() -> &'static str {
        t("jobs.diagnostics", "Diagnostics:")
    }

    pub fn open_log() -> &'static str {
        t("jobs.open_log", "Open log")
    }

    pub fn see_chat() -> &'static str {
        t("jobs.see_chat", "see the chat")
    }

    pub fn field_agent() -> &'static str {
        t("jobs.field.agent", "Agent")
    }

    pub fn field_model() -> &'static str {
        t("jobs.field.model", "Model")
    }

    pub fn field_effort() -> &'static str {
        t("jobs.field.effort", "Effort")
    }

    pub fn field_role() -> &'static str {
        t("jobs.field.role", "Role")
    }

    pub fn field_started() -> &'static str {
        t("jobs.field.started", "Started")
    }

    pub fn field_finished() -> &'static str {
        t("jobs.field.finished", "Finished")
    }

    pub fn field_duration() -> &'static str {
        t("jobs.field.duration", "Duration")
    }

    pub fn section_merge() -> &'static str {
        t("jobs.section.merge", "Merge")
    }

    pub fn section_cost() -> &'static str {
        t("jobs.section.cost", "Cost")
    }

    pub fn section_done() -> &'static str {
        t("jobs.section.done", "Done")
    }

    pub fn section_left() -> &'static str {
        t("jobs.section.left", "Left")
    }

    pub fn section_verdict() -> &'static str {
        t("jobs.section.verdict", "Review verdict")
    }

    pub fn section_changes() -> &'static str {
        t("jobs.section.changes", "Changes")
    }

    // Keys shared with other screens that say the same thing.
    pub fn section_activity() -> &'static str {
        t("plugins.activity", "Activity")
    }

    pub fn binary() -> &'static str {
        t("commits.detail_binary", "binary")
    }

    pub fn section_details() -> &'static str {
        t("jobs.section.details", "Details")
    }

    pub fn nothing_to_save() -> &'static str {
        t(
            "jobs.nothing_to_save",
            "The job changed no files, so there is nothing to save.",
        )
    }

    pub fn work_kept() -> &'static str {
        t(
            "jobs.work_kept",
            "The job's changes are still in its checkout. Details has the steps to recover them.",
        )
    }

    pub fn section_quota() -> &'static str {
        t("jobs.section.quota", "Quota")
    }

    pub fn section_task() -> &'static str {
        t("jobs.section.task", "Task")
    }

    pub fn section_technical() -> &'static str {
        t("jobs.section.technical", "Technical details")
    }

    pub fn report_who(agent: &str) -> String {
        t("jobs.report.who", "{agent} worked on this.").replace("{agent}", agent)
    }

    pub fn report_who_model(agent: &str, model: &str) -> String {
        t(
            "jobs.report.who_model",
            "{agent} worked on this with {model}.",
        )
        .replace("{agent}", agent)
        .replace("{model}", model)
    }

    pub fn report_took(started: &str, duration: &str) -> String {
        t("jobs.report.took", "Started {started}, it took {duration}.")
            .replace("{started}", started)
            .replace("{duration}", duration)
    }

    pub fn report_not_running(started: &str) -> String {
        t(
            "jobs.report.not_running",
            "Asked {started}, not running now.",
        )
        .replace("{started}", started)
    }

    pub fn report_so_far(started: &str, duration: &str) -> String {
        t(
            "jobs.report.so_far",
            "Started {started}, {duration} so far.",
        )
        .replace("{started}", started)
        .replace("{duration}", duration)
    }

    pub fn section_prompt() -> &'static str {
        t("jobs.section.prompt", "Prompt")
    }

    pub fn section_reply() -> &'static str {
        t("jobs.section.reply", "Reply")
    }

    pub fn section_review() -> &'static str {
        t("jobs.section.review", "Review")
    }

    pub fn open_diff() -> &'static str {
        t("jobs.review.open_diff", "Open diff")
    }

    pub fn mark_reviewed() -> &'static str {
        t("jobs.review.mark_reviewed", "Mark as reviewed")
    }

    pub fn approve() -> &'static str {
        t("jobs.review.approve", "Approve")
    }

    pub fn send_back() -> &'static str {
        t("jobs.review.send_back", "Send back")
    }

    pub fn reject() -> &'static str {
        t("jobs.review.reject", "Reject")
    }

    pub fn ask_leader() -> &'static str {
        t("jobs.review.ask_leader", "Send to leader review")
    }

    pub fn revert() -> &'static str {
        t("jobs.review.revert", "Revert")
    }

    pub fn revert_chosen() -> &'static str {
        t("jobs.review.revert_chosen", "Revert chosen changes")
    }

    pub fn revert_chosen_note(count: usize) -> String {
        t(
            "jobs.review.revert_chosen_note",
            "Revert takes back the {count} change(s) picked on the diff, in a new commit. The rest of the job stays.",
        )
        .replace("{count}", &count.to_string())
    }

    pub fn sent_to_leader() -> &'static str {
        t(
            "jobs.review.sent_to_leader",
            "Sent to the leader's mailbox.",
        )
    }

    pub fn next_question() -> &'static str {
        t("jobs.review.next_question", "Rejected. What next?")
    }

    pub fn next_redo() -> &'static str {
        t("jobs.review.next_redo", "Redo with the same agent")
    }

    pub fn next_stronger() -> &'static str {
        t("jobs.review.next_stronger", "Call a more capable agent")
    }

    pub fn next_effort() -> &'static str {
        t("jobs.review.next_effort", "Raise the effort")
    }

    pub fn next_later() -> &'static str {
        t("jobs.review.next_later", "Decide later")
    }

    pub fn next_leader() -> &'static str {
        t("jobs.review.next_leader", "Let the leader decide")
    }

    pub fn left_for_later() -> &'static str {
        t("jobs.review.left_for_later", "Left for later.")
    }

    pub fn user_marked() -> &'static str {
        t("jobs.review.user_marked", "You marked this job reviewed.")
    }

    pub fn open_first() -> &'static str {
        t("jobs.review.open_first", "Open the diff first.")
    }

    pub fn note_placeholder() -> &'static str {
        t("jobs.review.note_placeholder", "Reason or note")
    }

    pub fn need_note() -> &'static str {
        t(
            "jobs.review.need_note",
            "Approve, send back and reject need a reason or note.",
        )
    }

    pub fn need_reason() -> &'static str {
        t(
            "jobs.review.need_reason",
            "Approve and reject need a reason; Send back can go with the line notes alone.",
        )
    }

    pub fn all_dropped() -> &'static str {
        t(
            "jobs.review.all_dropped",
            "Every change is dropped; reject the job instead.",
        )
    }

    pub fn dropped_warning(count: usize) -> String {
        t(
            "jobs.review.dropped_warning",
            "Approve leaves out {count} change(s), saved apart. What is kept may depend on them; the merge gate runs the tests.",
        )
        .replace("{count}", &count.to_string())
    }

    pub fn line_notes(count: usize) -> String {
        t(
            "jobs.review.line_notes",
            "Send back takes {count} line note(s) along.",
        )
        .replace("{count}", &count.to_string())
    }

    pub fn auto_cleared(reviewer: &str) -> String {
        t(
            "jobs.review.auto_cleared",
            "Automatic reviewer ({reviewer}): no problem found. No person has reviewed it.",
        )
        .replace("{reviewer}", reviewer)
    }

    pub fn auto_escalated(reason: &str) -> String {
        t(
            "jobs.review.auto_escalated",
            "Automatic reviewer escalated: {reason}",
        )
        .replace("{reason}", reason)
    }

    pub fn review_all() -> &'static str {
        t("jobs.bulk.review_all", "Review all with AI")
    }

    pub fn reviewing(count: usize) -> String {
        t("jobs.bulk.reviewing", "Reviewing {count} job(s)...")
            .replace("{count}", &count.to_string())
    }

    pub fn automatic() -> &'static str {
        t("jobs.bulk.automatic", "Automatic")
    }

    pub fn counting() -> &'static str {
        t("jobs.bulk.counting", "Counting the unreviewed jobs...")
    }

    pub fn bulk_count(jobs: usize, tokens: &str) -> String {
        t(
            "jobs.bulk.count",
            "{jobs} job(s) to review, about {tokens} tokens.",
        )
        .replace("{jobs}", &jobs.to_string())
        .replace("{tokens}", tokens)
    }

    pub fn bulk_skipped(count: usize) -> String {
        t(
            "jobs.bulk.skipped",
            "{count} left for a person: security sensitive, no reviewer of another provider, or no diff to send.",
        )
        .replace("{count}", &count.to_string())
    }

    pub fn start_review() -> &'static str {
        t("jobs.bulk.start", "Start review")
    }

    pub fn bulk_done(reviewed: usize, failed: usize) -> String {
        t(
            "jobs.bulk.done",
            "Reviewed {reviewed} job(s), {failed} failed.",
        )
        .replace("{reviewed}", &reviewed.to_string())
        .replace("{failed}", &failed.to_string())
    }

    pub fn send_overdue(count: usize) -> String {
        t("jobs.bulk.send_overdue", "Send overdue to leader ({count})")
            .replace("{count}", &count.to_string())
    }

    pub fn sent_overdue(count: usize) -> String {
        t(
            "jobs.bulk.sent_overdue",
            "Sent {count} overdue job(s) to the leader.",
        )
        .replace("{count}", &count.to_string())
    }

    pub fn drop_change() -> &'static str {
        t("jobs.diff.drop", "Drop")
    }

    pub fn keep_change() -> &'static str {
        t("jobs.diff.keep", "Dropped: keep")
    }

    pub fn drop_file() -> &'static str {
        t("jobs.diff.drop_file", "Drop whole file")
    }

    pub fn keep_file() -> &'static str {
        t("jobs.diff.keep_file", "Dropped: keep whole file")
    }

    pub fn revert_change() -> &'static str {
        t("jobs.diff.revert", "Pick to revert")
    }

    pub fn unrevert_change() -> &'static str {
        t("jobs.diff.unrevert", "To revert: keep")
    }

    pub fn revert_file() -> &'static str {
        t("jobs.diff.revert_file", "Pick whole file to revert")
    }

    pub fn unrevert_file() -> &'static str {
        t("jobs.diff.unrevert_file", "To revert: keep whole file")
    }

    pub fn noted() -> &'static str {
        t("jobs.diff.noted", "✎ note")
    }

    pub fn line_note_hint() -> &'static str {
        t(
            "jobs.diff.line_note_hint",
            "Click a line to write a note on it.",
        )
    }

    pub fn line_note_placeholder() -> &'static str {
        t("jobs.diff.line_note_placeholder", "Note on this line")
    }

    pub fn diff_title() -> &'static str {
        t("jobs.diff.title", "Diff")
    }

    pub fn reading_diff() -> &'static str {
        t("jobs.diff.reading", "Reading the diff...")
    }

    pub fn empty_diff() -> &'static str {
        t("jobs.diff.empty", "The diff is empty.")
    }

    pub fn no_reply() -> &'static str {
        t("jobs.no_reply", "No final reply was saved.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_keeps_short_text_unchanged() {
        assert_eq!(
            preview_text("  line one\nline two  ", 3, 240, false),
            ("line one\nline two".to_owned(), false)
        );
        assert_eq!(
            preview_text("  \n  ", 3, 240, false),
            (String::new(), false)
        );
    }

    #[test]
    fn preview_cuts_extra_lines_and_appends_ellipsis() {
        assert_eq!(
            preview_text("one\ntwo\nthree\nfour", 3, 240, false),
            ("one\ntwo\nthree…".to_owned(), true)
        );
        assert_eq!(
            preview_text("one\ntwo\nthree…\nfour", 3, 240, false),
            ("one\ntwo\nthree…".to_owned(), true)
        );
    }

    #[test]
    fn preview_cuts_long_lines_on_char_boundaries() {
        assert_eq!(
            preview_text("café résumé naïve", 3, 5, false),
            ("café…".to_owned(), true)
        );
        assert_eq!(
            preview_text("short", 3, 240, true),
            ("short…".to_owned(), true)
        );
    }

    #[test]
    fn history_rows_are_about_73_pixels_apart() {
        assert!((row_height(14., 12.) - 73.).abs() < 0.5);
    }

    #[test]
    fn split_path_keeps_the_file_name_apart() {
        assert_eq!(
            split_path("app/src/views/jobs.rs"),
            ("app/src/views/", "jobs.rs")
        );
        assert_eq!(split_path("Cargo.toml"), ("", "Cargo.toml"));
    }

    #[test]
    fn split_heading_separates_title_and_subtitle() {
        assert_eq!(
            split_heading("History, newest first"),
            ("History", Some("Newest first".to_owned()))
        );
        assert_eq!(
            split_heading("Histórico, mais recentes primeiro"),
            ("Histórico", Some("Mais recentes primeiro".to_owned()))
        );
        assert_eq!(split_heading("History"), ("History", None));
    }
}

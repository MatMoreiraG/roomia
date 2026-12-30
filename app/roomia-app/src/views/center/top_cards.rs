use super::*;
use crate::{
    state::merge::QueueState,
    views::widgets::{Effect, MenuCard, menu_card, pressable},
};

/// The entries under test or landing, by id.
type Heads = Vec<(String, QueueState)>;

/// The closed queue's last drawn state, to tell when it advances.
struct QueueSeen {
    count: usize,
    heads: Heads,
    /// When it last advanced.
    at: Option<Instant>,
}

/// When the queue keyed `key` last advanced: an entry left it, or another one (or a later step)
/// is under way. The first draw is not an advance.
fn advanced_at(
    key: SharedString,
    count: usize,
    heads: &Heads,
    window: &mut Window,
    cx: &mut gpui::App,
) -> Option<Instant> {
    let seen = window.use_keyed_state(ElementId::Name(key), cx, |_, _| QueueSeen {
        count,
        heads: heads.clone(),
        at: None,
    });
    seen.update(cx, |seen, _| {
        if count < seen.count || (seen.heads != *heads && !heads.is_empty()) {
            seen.at = Some(Instant::now());
        }
        seen.count = count;
        seen.heads.clone_from(heads);
        seen.at
    })
}

/// Whether the motion style draws the advance cues; never with reduced motion.
fn advance_moves() -> bool {
    matches!(
        motion::cue("queue"),
        Effect::Kinetic | Effect::Orbit | Effect::Prism
    )
}

/// The count badge, `highlight` on `wash`; it pops when the queue advances.
fn count_badge(theme: &Theme, key: SharedString, count: usize, heads: Heads) -> Div {
    let (wash, highlight) = (theme.colors.wash, theme.colors.highlight);
    let (pad, radius, text) = (
        theme.sizes.small,
        theme.radii.button,
        theme.sizes.text_small,
    );
    let badge = move |scale: f32| {
        div()
            .px(px(pad * scale))
            .rounded(px(radius * scale))
            .bg(hsla(wash))
            .text_color(hsla(highlight))
            .text_size(px(text * scale))
            .font_weight(FontWeight::SEMIBOLD)
            .child(count.to_string())
    };
    // The hidden copy keeps the layout still while the painted one is scaled.
    div()
        .relative()
        .flex_none()
        .child(badge(1.0).invisible())
        .child(
            canvas(
                move |bounds, window, cx| {
                    let at = advanced_at(key, count, &heads, window, cx);
                    let t = at
                        .filter(|_| advance_moves())
                        .map_or(1.0, |at| motion::eased(at, 0.0, 460.0, motion::EASE_OUT));
                    let scale = if t < 1.0 {
                        window.request_animation_frame();
                        motion::keyframes(&[(0.0, 0.5), (0.5, 1.55), (1.0, 1.0)], t)
                    } else {
                        1.0
                    };
                    let mut painted = badge(scale).into_any_element();
                    let drawn =
                        painted.layout_as_root(gpui::AvailableSpace::min_size(), window, cx);
                    let origin = bounds.center() - point(drawn.width * 0.5, drawn.height * 0.5);
                    painted.prepaint_at(origin, window, cx);
                    painted
                },
                |_, mut painted, window, cx| painted.paint(window, cx),
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        )
}

/// The point at the fraction `t` of the length of the polyline `points`.
fn along(points: &[(f32, f32)], t: f32) -> (f32, f32) {
    let length = |a: (f32, f32), b: (f32, f32)| (b.0 - a.0).hypot(b.1 - a.1);
    let total: f32 = points.windows(2).map(|pair| length(pair[0], pair[1])).sum();
    let mut left = total * t.clamp(0.0, 1.0);
    for pair in points.windows(2) {
        let step = length(pair[0], pair[1]);
        if left <= step && step > 0.0 {
            let part = left / step;
            return (
                pair[0].0 + (pair[1].0 - pair[0].0) * part,
                pair[0].1 + (pair[1].1 - pair[0].1) * part,
            );
        }
        left -= step;
    }
    points.last().copied().unwrap_or_default()
}

/// The mockup's 60x26 merge path: two curves joining into one line. When the queue advances a
/// dot travels each of them.
fn merge_path(
    theme: &Theme,
    seen: Option<(SharedString, usize, Heads)>,
) -> impl IntoElement + use<> {
    let line = theme.colors.strong;
    let dots = [theme.colors.teal, theme.colors.purple];
    canvas(
        move |_, window, cx| {
            seen.and_then(|(key, count, heads)| advanced_at(key, count, &heads, window, cx))
        },
        move |bounds, at, window, _| {
            let place = |(x, y): (f32, f32)| bounds.origin + point(px(x), px(y));
            // The start height of each branch: `M2 y C34 y 18 13 44 13 H58`.
            let branches = [5.0_f32, 21.0];
            for y in branches {
                let mut path = gpui::PathBuilder::stroke(px(1.25));
                path.move_to(place((2.0, y)));
                path.cubic_bezier_to(place((44.0, 13.0)), place((34.0, y)), place((18.0, 13.0)));
                path.line_to(place((58.0, 13.0)));
                if let Ok(path) = path.build() {
                    window.paint_path(path, hsla(line));
                }
            }
            let Some(at) = at.filter(|_| advance_moves()) else {
                return;
            };
            for (i, (y, mut color)) in branches.into_iter().zip(dots).enumerate() {
                let t = motion::eased(at, 110.0 * i as f32, 860.0, motion::EASE_IN_OUT);
                if t >= 1.0 {
                    continue;
                }
                window.request_animation_frame();
                let mut points: Vec<(f32, f32)> = (0..=32)
                    .map(|step| {
                        let u = step as f32 / 32.0;
                        let v = 1.0 - u;
                        let mix = |a: f32, b: f32, c: f32, d: f32| {
                            v * v * v * a
                                + 3.0 * v * v * u * b
                                + 3.0 * v * u * u * c
                                + u * u * u * d
                        };
                        (mix(2.0, 34.0, 18.0, 44.0), mix(y, y, 13.0, 13.0))
                    })
                    .collect();
                points.push((58.0, 13.0));
                let (x, y) = along(&points, t);
                color.a *= motion::keyframes(&[(0.0, 0.0), (0.15, 1.0), (1.0, 1.0)], t);
                let radius = 2.7;
                window.paint_quad(
                    fill(
                        gpui::Bounds {
                            origin: place((x - radius, y - radius)),
                            size: size(px(2.0 * radius), px(2.0 * radius)),
                        },
                        hsla(color),
                    )
                    .corner_radii(px(radius)),
                );
            }
        },
    )
    .w(px(60.0))
    .h(px(26.0))
    .flex_none()
}

/// What the badge and the merge path watch for an advance, per room.
fn merge_seen(details: &RoomDetails) -> Option<(SharedString, usize, Heads)> {
    let merge = &details.merge;
    if merge.error.is_some() {
        return None;
    }
    let heads = merge
        .entries
        .iter()
        .filter(|entry| entry.state.is_head())
        .map(|entry| (entry.id.clone(), entry.state.clone()))
        .collect::<Vec<_>>();
    let key = SharedString::from(format!("merge-advance-{}", details.room.display()));
    Some((key, merge.queued(), heads))
}

impl RoomiaApp {
    /// The compact Merge queue entry for the Jobs History toolbar: uses the same count badge and
    /// advance state as the Leader bar, and toggles the same queue dropdown.
    pub(in crate::views) fn history_merge_queue_entry(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let Some(Details::Ready(details)) = self.shell.details() else {
            return None;
        };
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let merge = &details.merge;
        let seen = merge_seen(details);
        let has_items = merge.has_items();
        let open = self.dropdown.open() == Some(TopCard::MergeQueue);
        // Show the summary line inline when the queue is unreadable, or when there are items
        // outside the queued count (landed outside) so an interactive `0` stays explained.
        let note = if merge.error.is_some() {
            Some((merge.line(), c.bad))
        } else if has_items && merge.queued() == 0 {
            Some((merge.line(), c.muted))
        } else {
            None
        };
        Some(
            div()
                .id("history-merge-queue")
                .flex_none()
                .h(px(s.button + s.small))
                .px(px(s.pad_small))
                .flex()
                .items_center()
                .gap(px(s.small + s.tiny))
                .whitespace_nowrap()
                .rounded(px(theme.radii.button))
                .border_1()
                .border_color(hsla(if open {
                    c.accent
                } else if has_items {
                    c.line
                } else {
                    c.line_soft
                }))
                .text_size(px(s.text_label))
                .when(has_items, |el| pressable(el, &theme, theme.radii.button))
                .child(
                    div()
                        .flex_none()
                        .when(has_items, |el| {
                            el.font_weight(FontWeight::SEMIBOLD)
                                .text_color(hsla(c.text))
                        })
                        .when(!has_items, |el| el.text_color(hsla(c.faint)))
                        .child(words::merge_queue()),
                )
                .when_some(seen, |el, (key, count, heads)| {
                    el.child(count_badge(&theme, key, count, heads))
                })
                .when_some(note, |el, (text, color)| {
                    el.child(
                        div()
                            .max_w(px(220.0))
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_size(px(s.text_small))
                            .text_color(hsla(color))
                            .child(text),
                    )
                })
                .when(has_items, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.faint))
                            .child(if open { "▴" } else { "▾" }),
                    )
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.toggle_dropdown(TopCard::MergeQueue, has_items, window, cx)
                }))
                .into_any_element(),
        )
    }

    /// The Merge queue dropdown, when open, positioned under a `relative` toolbar such as Jobs
    /// History.
    pub(in crate::views) fn merge_queue_dropdown(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.dropdown.open() != Some(TopCard::MergeQueue) {
            return None;
        }
        let Some(Details::Ready(details)) = self.shell.details() else {
            return None;
        };
        let inset = px(self.theme.sizes.pad + self.theme.sizes.small);
        Some(
            deferred(
                self.top_menu(TopCard::MergeQueue, details, cx)
                    .left(inset)
                    .right(inset),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    /// A top bar: one line over a bottom line, and its dropdown under it while open.
    pub(super) fn top_card(&self, which: TopCard, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let details = match self.shell.details() {
            Some(Details::Ready(details)) => Some(&**details),
            _ => None,
        };
        let (name, id) = match which {
            TopCard::MergeQueue => (words::merge_queue(), "top-card-merge"),
            TopCard::SwitchLeader
            | TopCard::Rooms
            | TopCard::VaultActions
            | TopCard::LeadModel(_)
            | TopCard::LeadEffort(_)
            | TopCard::JobsFilter(_)
            | TopCard::Setting(_) => (words::switch_leader(), "switch-leader-card"),
        };
        let merge = details
            .filter(|_| which == TopCard::MergeQueue)
            .map(|details| &details.merge)
            .filter(|merge| merge.error.is_none());
        let seen = details
            .filter(|_| which == TopCard::MergeQueue)
            .and_then(merge_seen);
        let branch = merge.and_then(|merge| merge.branch.clone());
        let (line, line_color, has_items) = match (which, details) {
            (_, None) => (String::new(), c.muted, false),
            (TopCard::MergeQueue, Some(details)) => {
                let merge = &details.merge;
                let color = if merge.error.is_some() {
                    c.bad
                } else {
                    c.muted
                };
                (merge.line(), color, merge.has_items())
            }
            (
                TopCard::SwitchLeader
                | TopCard::Rooms
                | TopCard::VaultActions
                | TopCard::LeadModel(_)
                | TopCard::LeadEffort(_)
                | TopCard::JobsFilter(_)
                | TopCard::Setting(_),
                Some(details),
            ) => (details.name.clone(), c.muted, false),
        };
        let open = self.dropdown.open() == Some(which);
        // A flat bar over a bottom line, not a boxed card.
        let bar = div()
            .id(id)
            .flex_1()
            .min_w_0()
            .h(px(s.top_strip_height()))
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .border_b(px(s.card_border_width))
            .border_color(hsla(c.line))
            .text_size(px(s.text))
            .whitespace_nowrap()
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(name),
            )
            .when_some(seen.clone(), |el, (key, count, heads)| {
                el.child(count_badge(&theme, key, count, heads))
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .text_size(px(s.text_label))
                    .text_color(hsla(line_color))
                    .child(line),
            )
            .when(has_items, |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(if open { "▴" } else { "▾" }),
                )
            })
            .when(which == TopCard::MergeQueue, |el| {
                el.child(merge_path(&theme, seen))
            })
            .when_some(branch, |el, branch| {
                el.child(
                    div()
                        .id("merge-destination")
                        .flex_none()
                        .px(px(s.tiny))
                        .rounded(px(theme.radii.button))
                        .font(self.fonts.mono.clone())
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .cursor_pointer()
                        .hover(|style| style.bg(hsla(c.hover)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            // The bar under it toggles the list; this click only shows the files.
                            cx.stop_propagation();
                            this.show_tab(super::Tab::Project, cx);
                        }))
                        .child(format!("→ {branch}")),
                )
            })
            .when(has_items, |el| el.cursor_pointer())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggle_dropdown(which, has_items, window, cx)
            }));
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .flex()
            .child(bar)
            .when_some(details.filter(|_| open), |el, details| {
                el.child(deferred(self.top_menu(which, details, cx)).with_priority(1))
            })
            .into_any_element()
    }

    pub(in crate::views) fn toggle_dropdown(
        &mut self,
        which: TopCard,
        has_items: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dropdown.toggle(which, has_items);
        if self.dropdown.open().is_some() {
            // Escape reaches the dropdown, not the terminal under it.
            self.menu_focus.focus(window, cx);
        }
        self.read_merge_diffs(cx);
        cx.notify();
    }

    /// While the Merge queue list is open: reads the changed files of each listed job not read
    /// yet, off the UI thread, once per sealed head (`MergeDiffs`).
    pub(in crate::views) fn read_merge_diffs(&mut self, cx: &mut Context<Self>) {
        // The Jobs panel lists the changed files of its open job too.
        let jobs_panel = self.shown_tab() == super::Tab::Jobs && self.jobs.open().is_some();
        if self.dropdown.open() != Some(TopCard::MergeQueue) && !jobs_panel {
            return;
        }
        crate::crash::event("merge queue refresh");
        let Some(Details::Ready(details)) = self.shell.details() else {
            return;
        };
        self.merge_diffs.retain(&details.merge);
        let wanted = self.merge_diffs.start(&details.merge);
        if wanted.is_empty() {
            return;
        }
        let room = details.room.clone();
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_executor()
                .spawn(async move {
                    let room = roomia_core::room::Room::open(&room);
                    wanted
                        .into_iter()
                        .map(|(id, head)| {
                            let files = match &room {
                                Ok(room) => roomia_core::view::job_changes(room, &id, &head)
                                    .map_err(|error| format!("{error:#}")),
                                Err(error) => Err(format!("{error:#}")),
                            };
                            (head, files)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                for (head, files) in read {
                    app.merge_diffs.finish(&head, files);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(in crate::views) fn close_dropdown(&mut self, cx: &mut Context<Self>) {
        self.open_error = None;
        if self.dropdown.close() {
            self.focus_pending = true;
            cx.notify();
        }
    }

    /// While a dropdown is open: an invisible layer over the window that closes it on a click
    /// outside the list or on Escape. The list itself is drawn above it.
    pub(in crate::views) fn menu_backdrop(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.dropdown.open()?;
        Some(
            div()
                .id("top-menu-backdrop")
                .absolute()
                .inset_0()
                .track_focus(&self.menu_focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_dropdown(cx);
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_dropdown(cx)),
                )
                .occlude()
                .into_any_element(),
        )
    }

    /// The open dropdown, under its card and as wide as it.
    fn top_menu(&self, which: TopCard, details: &RoomDetails, cx: &mut Context<Self>) -> MenuCard {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let (head, rows, foot) = match which {
            TopCard::MergeQueue => (
                details.merge.line(),
                merge_rows(&details.merge, &self.merge_diffs, &theme),
                details.merge.other_rooms_line(),
            ),
            TopCard::SwitchLeader
            | TopCard::Rooms
            | TopCard::VaultActions
            | TopCard::LeadModel(_)
            | TopCard::LeadEffort(_)
            | TopCard::JobsFilter(_)
            | TopCard::Setting(_) => (words::switch_leader().to_owned(), Vec::new(), None),
        };
        let caption = |text: String| {
            div()
                .px(px(s.pad))
                .py(px(s.tiny))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(text)
        };
        menu_card(&theme, "top-menu")
            // Each queue entry is several lines, so its list may grow taller than a menu.
            .when(which == TopCard::MergeQueue, |el| {
                el.max_h(px(s.top_menu_max_height * 1.2))
            })
            .child(caption(head))
            .children(
                rows.iter()
                    .enumerate()
                    .map(|(index, row)| self.menu_row(index, row, cx)),
            )
            .when_some(self.open_error.clone(), |el, error| {
                el.child(caption(error).text_color(hsla(c.bad)))
            })
            .when_some(foot, |el, foot| el.child(caption(foot)))
    }

    /// Closes the queue list and shows the job in the Jobs tab's panel.
    pub(in crate::views) fn open_queued_job(&mut self, id: &str, cx: &mut Context<Self>) {
        self.show_tab(super::Tab::Jobs, cx);
        if self.jobs.open() != Some(id) {
            self.toggle_job(id, cx);
        } else {
            self.close_job_diff(cx);
            cx.notify();
        }
    }

    /// A queue entry: dot, id, title, agent mark and model, state, then why it is there and for
    /// how long, its changes and one line per changed file. A click opens the job; a click on a
    /// file opens the file. The dot of the entry under test pulses.
    fn menu_row(
        &self,
        index: usize,
        row: &MenuRow,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let ellipsis = || div().overflow_hidden().whitespace_nowrap().text_ellipsis();
        let dot_size = px(s.status_dot);
        let dot = div().flex_none().size(dot_size);
        let dot = if row.pulse && super::motion::pulsing() {
            let frame = self.motion_frame.clone();
            let period = Duration::from_millis(theme.motion.merge_pulse_ms.max(1)).as_secs_f64();
            let ease = pulsating_between(theme.opacity.free_chair, 1.0);
            let color = hsla(row.color);
            dot.id(ElementId::NamedInteger("merge-pulse".into(), index as u64))
                .child(
                    canvas(
                        |_, window, cx| {
                            let start = window.use_keyed_state("start", cx, |_, _| Instant::now());
                            *start.read(cx)
                        },
                        move |bounds, start, window, _| {
                            if bounds.is_empty()
                                || !bounds.intersects(&window.content_mask().bounds)
                            {
                                return;
                            }
                            let now = Instant::now();
                            let phase = now.duration_since(start).as_secs_f64() % period / period;
                            let mut color = color;
                            color.a *= ease(phase as f32);
                            window.paint_quad(fill(bounds, color).corner_radii(dot_size * 0.5));
                            if window.is_visible() {
                                frame.painted(now + MOTION_FRAME);
                            }
                        },
                    )
                    .size_full(),
                )
                .into_any_element()
        } else {
            dot.rounded_full().bg(hsla(row.color)).into_any_element()
        };
        let detail = |text: String| {
            ellipsis()
                .pl(px(s.status_dot + s.pad_small))
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(text)
        };
        // A changes line with its `+N` green and its `-N` red.
        let detail_diff = |text: &str| {
            let spans = diff_spans(text).into_iter().map(|(run, kind)| {
                let span = div().child(run.to_owned());
                match kind {
                    DiffKind::Added => span.text_color(hsla(c.diff_added)),
                    DiffKind::Removed => span.text_color(hsla(c.diff_removed)),
                    DiffKind::Plain => span,
                }
            });
            detail(String::new()).flex().children(spans)
        };
        let mark = (!row.agent.is_empty()).then(|| {
            let mark = icon_style::icon(theme, &row.agent, &row.program);
            draw_agent_icon(mark, s.icon_small, theme.tint(&row.program))
        });
        let mut why = row.note.clone().unwrap_or_default();
        if let Some(since) = row.since {
            let seconds = (chrono::Utc::now() - since).num_seconds().max(0);
            why.push_str(&format!(" · {} in the queue", duration(seconds)));
        }
        let id = row.lead.clone();
        div()
            .id(SharedString::from(format!("merge-row-{index}")))
            .flex()
            .flex_col()
            .px(px(s.pad))
            .pb(px(s.tiny))
            .cursor_pointer()
            .hover(|style| style.bg(hsla(c.hover)))
            .on_click(cx.listener(move |this, _, _, cx| this.open_queued_job(&id, cx)))
            .when(index > 0, |el| {
                el.border_t_1().border_color(hsla(c.line_soft))
            })
            .child(
                div()
                    .h(px(s.row_height))
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .text_size(px(s.text_label))
                    .child(dot)
                    .child(
                        div()
                            .flex_none()
                            .font(self.fonts.mono.clone())
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.faint))
                            .child(row.lead.clone()),
                    )
                    .child(ellipsis().flex_1().min_w_0().child(row.title.clone()))
                    .child(
                        div()
                            .flex_none()
                            .w(px(s.top_menu_who_width))
                            .flex()
                            .items_center()
                            .gap(px(s.small))
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.muted))
                            .children(mark)
                            .child(ellipsis().min_w_0().child(row.who.clone())),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(s.top_menu_state_width))
                            .text_size(px(s.text_small))
                            .text_color(hsla(row.color))
                            .child(row.label),
                    ),
            )
            // Wraps rather than being cut: it is the reason the entry has not landed.
            .child(
                div()
                    .pl(px(s.status_dot + s.pad_small))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(why),
            )
            .when_some(row.changes.as_deref(), |el, changes| {
                el.child(detail_diff(changes))
            })
            .children(
                row.files
                    .iter()
                    .zip(&row.paths)
                    .enumerate()
                    .map(|(n, (file, path))| {
                        let path = path.clone();
                        detail_diff(file)
                            .font(self.fonts.mono.clone())
                            .text_color(hsla(c.muted))
                            .id(SharedString::from(format!("merge-file-{index}-{n}")))
                            .cursor_pointer()
                            .hover(|style| style.bg(hsla(c.hover)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.open_in_editor(&path, cx);
                            }))
                    }),
            )
    }
}

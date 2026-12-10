//! The Leader tab: the dotted canvas with the operations cards around the leader region. The
//! region holds the selected room's pane: its leader terminal when the user started one here,
//! else the room's real state next to the Start control (`terminal.rs`).

use std::{
    cell::Cell,
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::{
    Animation, AnimationExt, AnyElement, BoxShadow, Context, Div, ElementId, FontWeight,
    IntoElement, KeyDownEvent, MouseButton, ParentElement, SharedString, Styled, Window, canvas,
    deferred, div, ease_in_out, fill, point, prelude::*, pulsating_between, px, size,
};

use super::{
    RoomiaApp, marquee,
    widgets::{
        Icon, agent_icon as draw_agent_icon, button, card, card_head, chair_glyph, hsla, icon,
        note, pill, strip_card, tint_dot, wrapped_tip,
    },
};
use crate::{
    state::{
        Details,
        agent_icon::{self, ChairGlyph},
        chair_x,
        dropdown::{MenuRow, TopCard, merge_rows},
        icon_style,
        job_read::JobCommand,
        jobs::{duration, state_colors},
        leader::{SwitchEvent, SwitchPhase},
        leader_status::{LeaderStatus, Level, Usage},
        merge::{DiffKind, diff_spans},
        plan_label,
        room::{Chair, JobLine, JobState, Leader, RoomDetails, chair_job_text, clock},
    },
    theme::{Color, Theme},
};

impl RoomiaApp {
    pub(super) fn leader_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let dot = hsla(theme.colors.canvas_dot);
        let (step, dot_size) = (s.canvas_step, s.canvas_dot);
        let grid = canvas(
            |_, _, _| (),
            move |bounds, _, window: &mut Window, _| {
                let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                let mut y = step * 0.5;
                while y < h {
                    let mut x = step * 0.5;
                    while x < w {
                        window.paint_quad(
                            fill(
                                gpui::Bounds {
                                    origin: bounds.origin + point(px(x), px(y)),
                                    size: size(px(dot_size), px(dot_size)),
                                },
                                dot,
                            )
                            .corner_radii(px(dot_size * 0.5)),
                        );
                        x += step;
                    }
                    y += step;
                }
            },
        )
        .absolute()
        .size_full();

        // `layout.top_cards`: order and which are shown (`switch_leader` is the pane-head menu).
        let cards: Vec<TopCard> = theme
            .layout
            .top_cards
            .iter()
            .filter_map(|name| match name.as_str() {
                "merge_queue" => Some(TopCard::MergeQueue),
                _ => None,
            })
            .collect();
        let top = (!cards.is_empty()).then(|| {
            div()
                .h(px(s.top_strip_height()))
                .flex_none()
                .flex()
                .gap(px(s.gap))
                .children(cards.into_iter().map(|card| self.top_card(card, cx)))
        });
        let (chairs, row_height) = self.chairs_card(cx);
        let bottom = chairs
            .flex_none()
            .h(px(s.card_height_with_body(row_height)));

        div()
            .flex_1()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .gap(px(s.gap))
            .pt(px(s.gap))
            .px(px(s.gap + s.tiny))
            .pb(px(s.gap + s.tiny))
            .bg(hsla(theme.backdrop(theme.colors.base)))
            .child(grid)
            .children(top)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .p(px(s.pad_small + s.tiny))
                    .rounded(px(theme.radii.region))
                    .border_1()
                    .border_color(hsla(theme.colors.line_soft))
                    .bg(hsla(theme.colors.region))
                    .child(self.pane(cx)),
            )
            .child(bottom)
    }

    /// A top card: one line, and its dropdown under it while open.
    fn top_card(&self, which: TopCard, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let details = match self.shell.details() {
            Some(Details::Ready(details)) => Some(&**details),
            _ => None,
        };
        let (name, id) = match which {
            TopCard::MergeQueue => ("Merge queue", "top-card-merge"),
            TopCard::SwitchLeader | TopCard::Setting(_) => ("Switch leader", "switch-leader-card"),
        };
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
            (TopCard::SwitchLeader | TopCard::Setting(_), Some(details)) => {
                (details.name.clone(), c.muted, false)
            }
        };
        let open = self.dropdown.open() == Some(which);
        let content = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .whitespace_nowrap()
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(name),
            )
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
            });
        let card = strip_card(&theme, c.neutral, content)
            .id(id)
            .when(has_items, |el| el.cursor_pointer())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggle_dropdown(which, has_items, window, cx)
            }));
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .flex()
            .child(card)
            .when_some(details.filter(|_| open), |el, details| {
                el.child(deferred(self.top_menu(which, details, cx)).with_priority(1))
            })
            .into_any_element()
    }

    pub(super) fn toggle_dropdown(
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
    pub(super) fn read_merge_diffs(&mut self, cx: &mut Context<Self>) {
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

    pub(super) fn close_dropdown(&mut self, cx: &mut Context<Self>) {
        self.open_error = None;
        if self.dropdown.close() {
            self.focus_pending = true;
            cx.notify();
        }
    }

    /// While a dropdown is open: an invisible layer over the window that closes it on a click
    /// outside the list or on Escape. The list itself is drawn above it.
    pub(super) fn menu_backdrop(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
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
    fn top_menu(
        &self,
        which: TopCard,
        details: &RoomDetails,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let (head, rows, foot) = match which {
            TopCard::MergeQueue => (
                details.merge.line(),
                merge_rows(&details.merge, &self.merge_diffs, &theme),
                details.merge.other_rooms_line(),
            ),
            TopCard::SwitchLeader | TopCard::Setting(_) => {
                ("Switch leader".to_owned(), Vec::new(), None)
            }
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
        let style = &theme.card;
        div()
            .id("top-menu")
            .absolute()
            .top(gpui::relative(1.))
            .left_0()
            .right_0()
            .mt(px(s.tiny))
            .max_h(px(s.top_menu_max_height))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .py(px(s.tiny))
            .rounded(px(theme.radii.card))
            .border(px(s.card_border_width))
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .when(super::motion::shadow(), |el| {
                el.shadow(vec![
                    BoxShadow::new(px(0.), px(style.shadow_offset), hsla(c.shadow))
                        .blur_radius(px(style.shadow_blur)),
                ])
            })
            .occlude()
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
            .into_any_element()
    }

    /// A queue entry: dot, id, title, agent and model, state, then a note line (why it is
    /// parked), its changes and one line per changed file. The dot of the entry under test
    /// pulses.
    fn menu_row(&self, index: usize, row: &MenuRow, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let ellipsis = || div().overflow_hidden().whitespace_nowrap().text_ellipsis();
        let dot = div()
            .flex_none()
            .size(px(s.status_dot))
            .rounded_full()
            .bg(hsla(row.color));
        let dot = if row.pulse && super::motion::pulsing() {
            dot.with_animation(
                ElementId::NamedInteger("merge-pulse".into(), index as u64),
                Animation::new(Duration::from_millis(theme.motion.merge_pulse_ms))
                    .repeat()
                    .with_easing(pulsating_between(theme.opacity.free_chair, 1.0)),
                |el, t| el.opacity(t),
            )
            .into_any_element()
        } else {
            dot.into_any_element()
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
        div()
            .flex()
            .flex_col()
            .px(px(s.pad))
            .pb(px(s.tiny))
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
                        ellipsis()
                            .flex_none()
                            .w(px(s.top_menu_who_width))
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.muted))
                            .child(row.who.clone()),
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
            .when_some(row.note.clone(), |el, note| el.child(detail(note)))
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
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.open_in_editor(&path, cx)),
                            )
                    }),
            )
    }

    fn pane_tint(&self) -> Color {
        if let Some(pane) = self
            .shell
            .selected()
            .and_then(|room| self.leaders.get(room))
        {
            return self.theme.tint(&pane.program);
        }
        match self.shell.details() {
            Some(Details::Ready(details)) => match &details.leader {
                Leader::Configured { program, .. } => self.theme.tint(program),
                _ => self.theme.colors.neutral,
            },
            _ => self.theme.colors.neutral,
        }
    }

    fn pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let Some(selected) = self.shell.selected() else {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(s.icon_gap))
                .rounded(px(theme.radii.pane))
                .border_1()
                .border_color(hsla(c.line))
                .text_color(hsla(c.faint))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(hsla(c.muted))
                        .child("No room selected"),
                )
                .child("Click a room in the sidebar to see it here.")
                .into_any_element();
        };
        let tint = self.pane_tint();
        let lead = self.leader_state(selected);
        let row = self
            .shell
            .list
            .position(selected)
            .map(|ix| &self.shell.list.rows[ix]);
        let details = self.shell.details();
        let ready = match details {
            Some(Details::Ready(details)) => Some(&**details),
            _ => None,
        };
        let name = ready
            .map(|details| details.name.clone())
            .or_else(|| row.map(|row| row.name.clone()))
            .unwrap_or_else(|| selected.display().to_string());
        let terminal = self.leaders.get(selected);
        let other = ready.and_then(|details| details.existing.first());
        let elsewhere = other.is_some() || row.is_some_and(|row| row.leaders > 0);
        let running = row.is_some_and(|row| row.running) || elsewhere || lead == Some(true);
        let active_account = terminal
            .filter(|pane| pane.live())
            .map(|pane| &pane.launch.account)
            .or_else(|| other.map(|other| &other.record.account));
        let leader: SharedString = active_account
            .or_else(|| terminal.map(|pane| &pane.launch.account))
            .map(|account| account.clone().into())
            .unwrap_or_else(|| match ready.map(|details| &details.leader) {
                Some(Leader::Configured { account, .. }) => account.clone().into(),
                Some(Leader::None) if !elsewhere => "no leader set".into(),
                Some(Leader::Problem(_)) if !elsewhere => "leader setting unreadable".into(),
                _ => "".into(),
            });
        let leader_control = self
            .switching
            .get(selected)
            .zip(terminal)
            .map(|(switch, pane)| {
                self.switching_control(selected, &pane.launch.account, switch.phase, cx)
            })
            .or_else(|| {
                terminal
                    .filter(|pane| pane.live() && self.theme.layout.shows_card("switch_leader"))
                    .and_then(|_| {
                        ready
                            .filter(|details| {
                                details.existing.is_empty() && details.lead_choices.len() > 1
                            })
                            .and_then(|details| {
                                active_account
                                    .map(|current| self.leader_switch_control(details, current, cx))
                            })
                    })
            })
            .unwrap_or_else(|| {
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(hsla(c.muted))
                    .child(leader.clone())
            });
        let folder = ready
            .map(|details| self.short(&details.workspace))
            .unwrap_or_else(|| self.short(selected));

        let style = &theme.card;
        let head = div()
            .h(px(s.pane_head_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .pl(px(s.pad))
            .pr(px(s.pad_small))
            .bg(hsla(tint.alpha(style.pane_head)))
            .border_b_1()
            .border_color(hsla(tint.alpha(style.pane_border * 0.75)))
            .text_size(px(s.text_small))
            .child(tint_dot(&theme, tint, running))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(s.text_label))
                    .child(name),
            )
            .child(leader_control)
            .map(|el| {
                if let Some(pane) = terminal.filter(|pane| pane.live()) {
                    el.child(leader_status(&theme, pane.status.as_ref()))
                } else if elsewhere {
                    el.child(pill(
                        &theme,
                        "leader running elsewhere",
                        c.warn,
                        c.warn.alpha(theme.opacity.pill_soft),
                    ))
                } else if let Some(exit) = terminal.and_then(|pane| pane.exit.as_ref()) {
                    el.child(pill(
                        &theme,
                        format!("leader {}", super::terminal::exit_text(exit)),
                        c.bad,
                        c.bad.alpha(theme.opacity.pill_soft),
                    ))
                } else if !running {
                    el.child(
                        div()
                            .px(px(s.icon_gap))
                            .rounded(px(theme.radii.button))
                            .border_1()
                            .border_color(hsla(c.line))
                            .text_color(hsla(c.faint))
                            .child("no live jobs"),
                    )
                } else {
                    el
                }
            })
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(hsla(c.faint))
                    .child(icon(Icon::Folder, s.icon_small, c.faint))
                    .child(folder),
            );

        let mut last_session = None;
        let mut show_terminal = true;
        if let Some(Details::Ready(details)) = details {
            last_session = details.last_session.as_ref();
            show_terminal = self.switching.contains_key(selected)
                || self.leader_state(selected) == Some(true)
                || details.existing.is_empty();
        }
        let terminal_body = show_terminal
            .then(|| self.terminal_body(selected, last_session, cx))
            .flatten();
        let body: AnyElement = match (terminal_body, details) {
            (Some(terminal), _) => terminal,
            (None, None | Some(Details::Loading)) => note(&theme, "Reading the room...")
                .px(px(s.pad))
                .into_any_element(),
            (None, Some(Details::Failed(error))) => div()
                .p(px(s.pad))
                .text_size(px(s.text_label))
                .text_color(hsla(c.bad))
                .child(error.clone())
                .into_any_element(),
            (None, Some(Details::Ready(details))) => self.room_body(details, cx).into_any_element(),
        };
        let body = div().flex_1().min_h_0().flex().child(body);
        // The room fade runs only while motion is allowed (not Light, not reduce motion).
        let body: AnyElement = if super::motion::moving() {
            body.with_animation(
                ElementId::NamedInteger("pane".into(), self.shell.selection),
                Animation::new(Duration::from_millis(theme.motion.select_ms))
                    .with_easing(ease_in_out),
                |el, t| el.opacity(t),
            )
            .into_any_element()
        } else {
            body.into_any_element()
        };

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .rounded(px(theme.radii.pane))
            .overflow_hidden()
            .border_1()
            .border_color(hsla(tint.alpha(style.pane_border)))
            .bg(hsla(c.card_base))
            .when(super::motion::shadow(), |el| {
                let mut shadows = Vec::with_capacity(2);
                if super::motion::glow() {
                    shadows.push(
                        BoxShadow::new(px(0.), px(0.), hsla(tint.alpha(style.pane_glow)))
                            .blur_radius(px(style.pane_glow_blur)),
                    );
                }
                shadows.push(
                    BoxShadow::new(px(0.), px(style.pane_shadow_offset), hsla(c.shadow))
                        .blur_radius(px(style.pane_shadow_blur)),
                );
                el.shadow(shadows)
            })
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex_none()
                            .h(gpui::relative(style.pane_wash_middle))
                            .bg(gpui::linear_gradient(
                                180.,
                                gpui::linear_color_stop(hsla(tint.alpha(style.pane_wash[0])), 0.),
                                gpui::linear_color_stop(hsla(tint.alpha(style.pane_wash[1])), 1.),
                            )),
                    )
                    .child(div().flex_1().bg(gpui::linear_gradient(
                        180.,
                        gpui::linear_color_stop(hsla(tint.alpha(style.pane_wash[1])), 0.),
                        gpui::linear_color_stop(hsla(tint.alpha(style.pane_wash[2])), 1.),
                    ))),
            )
            .child(head.relative())
            .child(body)
            .into_any_element()
    }

    fn switching_control(
        &self,
        room: &Path,
        current: &str,
        phase: SwitchPhase,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let text = match phase {
            SwitchPhase::TimedOut => "No handoff yet".to_owned(),
            SwitchPhase::Ending => "Switching leader...".to_owned(),
            SwitchPhase::Failed => "Could not switch leader".to_owned(),
            _ => format!("Waiting for {current}'s handoff..."),
        };
        let cancel_room = room.to_owned();
        let switch_room = room.to_owned();
        div()
            .flex()
            .items_center()
            .gap(px(theme.sizes.pad_small))
            .text_color(hsla(theme.colors.muted))
            .child(text)
            .when(phase != SwitchPhase::Ending, |el| {
                el.child(
                    button(theme, "handoff-cancel", "Cancel", false).on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.advance_switch(&cancel_room, SwitchEvent::Cancel, window, cx);
                        },
                    )),
                )
                .child(
                    button(theme, "handoff-switch-now", "Switch now", false).on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.advance_switch(&switch_room, SwitchEvent::SwitchNow, window, cx);
                        },
                    )),
                )
            })
    }

    fn leader_switch_control(
        &self,
        details: &RoomDetails,
        current: &str,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let current = current.to_owned();
        let open = self.dropdown.open() == Some(TopCard::SwitchLeader);
        let mut control = div()
            .relative()
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .child(
                div()
                    .id("switch-leader-trigger")
                    .flex()
                    .items_center()
                    .gap(px(s.tiny))
                    .cursor_pointer()
                    .text_color(hsla(theme.colors.muted))
                    .child(div().font_weight(FontWeight::MEDIUM).child(current.clone()))
                    .child(
                        div()
                            .text_size(px(s.text_small))
                            .text_color(hsla(theme.colors.faint))
                            .child(if open { "▴" } else { "▾" }),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_dropdown(TopCard::SwitchLeader, true, window, cx)
                    })),
            );
        if open {
            control = control
                .child(deferred(self.switch_leader_menu(details, &current, cx)).with_priority(1));
        }
        control
    }

    fn switch_leader_menu(
        &self,
        details: &RoomDetails,
        current: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let style = &theme.card;
        let mut menu = div()
            .id("switch-leader-menu")
            .absolute()
            .top(gpui::relative(1.))
            .left_0()
            .mt(px(s.tiny))
            .min_w(px(s.top_menu_who_width * 2.0))
            .max_h(px(s.top_menu_max_height))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .py(px(s.tiny))
            .rounded(px(theme.radii.card))
            .border(px(s.card_border_width))
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .when(super::motion::shadow(), |el| {
                el.shadow(vec![
                    BoxShadow::new(px(0.), px(style.shadow_offset), hsla(c.shadow))
                        .blur_radius(px(style.shadow_blur)),
                ])
            })
            .occlude()
            .child(
                div()
                    .px(px(s.pad))
                    .py(px(s.tiny))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(format!("Switch leader of {}", details.name)),
            );
        for (index, choice) in details.lead_choices.iter().enumerate() {
            let is_current = choice.account == current;
            let detail = choice.model.as_deref().unwrap_or("provider default");
            let mut row = div()
                .id(gpui::ElementId::NamedInteger(
                    "switch-leader-choice".into(),
                    index as u64,
                ))
                .flex()
                .flex_col()
                .px(px(s.pad))
                .py(px(s.tiny))
                .text_size(px(s.text_label))
                .when(index > 0, |el| {
                    el.border_t_1().border_color(hsla(c.line_soft))
                })
                .when(is_current, |el| el.opacity(theme.opacity.free_chair))
                .when(!is_current, |el| {
                    el.cursor_pointer().hover(|style| style.bg(hsla(c.hover)))
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .child(draw_agent_icon(
                            icon_style::icon(&theme, &choice.account, &choice.program),
                            s.icon_small,
                            theme.tint(&choice.program),
                        ))
                        .child(
                            div()
                                .flex_1()
                                .flex()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(choice.account.clone())
                                .when_some(
                                    plan_label::plan_label(&choice.account, Some(&choice.program)),
                                    |el, plan| {
                                        el.child(
                                            div()
                                                .ml(px(s.tiny))
                                                .flex_none()
                                                .text_color(hsla(c.faint))
                                                .child(format!("· {plan}")),
                                        )
                                    },
                                ),
                        )
                        .when(is_current, |el| {
                            el.child(
                                div()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.faint))
                                    .child("current"),
                            )
                        }),
                )
                .child(
                    div()
                        .pl(px(s.icon_small + s.pad_small))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(detail.to_owned()),
                );
            if !is_current {
                let choice = choice.clone();
                let details = details.clone();
                row = row.on_click(cx.listener(move |this, _, _, cx| {
                    this.switch_leader(&details, &choice, cx);
                }));
            }
            menu = menu.child(row);
        }
        menu = menu.child(
            div()
                .px(px(s.pad))
                .pt(px(s.pad_small))
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .border_t_1()
                .border_color(hsla(c.line_soft))
                .child("The current leader writes the handoff, then the new leader starts with it already read."),
        );
        menu.into_any_element()
    }

    /// Left: the Start control in the leader terminal's place. Right: the room's facts and its
    /// unfinished jobs.
    fn room_body(&self, details: &RoomDetails, cx: &mut Context<Self>) -> Div {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let start = if details.existing.is_empty() {
            self.start_control(details, cx)
        } else {
            self.existing_control(details, cx)
        };

        let leader = match &details.leader {
            Leader::Configured { account, program } => {
                format!("{account} ({program}), from the room settings")
            }
            Leader::None => "none set in the room settings".to_owned(),
            Leader::Problem(problem) => format!("unreadable: {problem}"),
        };
        let skipped = (!details.account_issues.is_empty()).then(|| {
            (
                "Not read",
                details
                    .account_issues
                    .iter()
                    .map(|(account, _)| account.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        });
        let facts = [
            ("Workspace", self.short(&details.workspace)),
            ("Room folder", self.short(&details.room)),
            ("Leader", leader),
            (
                "Profile",
                details.profile.clone().unwrap_or_else(|| "none".to_owned()),
            ),
            (
                "Trusted",
                if details.trusted { "yes" } else { "no" }.to_owned(),
            ),
            (
                "Chairs",
                format!("{} of {} busy", details.chairs_busy, details.chairs_total),
            ),
        ];
        let label_width = s.sidebar_width * 0.36;
        let issues = details
            .account_issues
            .iter()
            .map(|(account, error)| format!("{account}: {error}"))
            .collect::<Vec<_>>()
            .join("\n");
        let facts =
            div()
                .flex()
                .flex_col()
                .gap(px(s.tiny))
                .children(facts.into_iter().chain(skipped).map(|(label, value)| {
                    div()
                        .flex()
                        .gap(px(s.pad_small))
                        .text_size(px(s.text_label))
                        .child(
                            div()
                                .w(px(label_width))
                                .flex_none()
                                .text_color(hsla(c.faint))
                                .child(label),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(value),
                        )
                }));

        let jobs_title = if details.jobs.is_empty() {
            "No unfinished jobs.".to_owned()
        } else {
            format!("Unfinished jobs ({})", details.jobs.len())
        };
        let jobs = div()
            .flex()
            .flex_col()
            .child(
                div()
                    .pt(px(s.pad))
                    .pb(px(s.small))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(jobs_title),
            )
            .children(
                details
                    .jobs
                    .iter()
                    .enumerate()
                    .map(|(i, job)| self.job_row(i, job)),
            );

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .child(start)
            .child(
                div()
                    .id("room-facts")
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_y_scroll()
                    .py(px(s.pad))
                    .pr(px(s.pad + s.tiny))
                    .child(facts)
                    .when(!issues.is_empty(), |el| {
                        el.child(
                            note(&theme, issues)
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.bad)),
                        )
                    })
                    .child(jobs),
            )
    }

    fn job_row(&self, index: usize, job: &JobLine) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let (fg, bg) = state_colors(theme, job.state);
        div()
            .h(px(s.row_height - s.tiny))
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .text_size(px(s.text_label))
            .when(index > 0, |el| {
                el.border_t_1().border_color(hsla(c.line_soft))
            })
            .child(
                div()
                    .flex_none()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(job.id.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(job.task.clone()),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(job.agent.clone()),
            )
            .child(pill(theme, job.state.label(), fg, bg))
            .child(
                div()
                    .flex_none()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(clock(job.elapsed_seconds)),
            )
    }

    fn chairs_card(&self, cx: &mut Context<Self>) -> (Div, f32) {
        let theme = &self.theme;
        let s = &theme.sizes;
        let (meta, body, row_height) = match self.shell.details() {
            Some(Details::Ready(details)) => {
                let mut meta = format!(
                    "{} · {} chairs · {} working",
                    details.name, details.chairs_total, details.chairs_busy
                );
                if details.unread > 0 {
                    meta.push_str(&format!(" · {} unread", details.unread));
                }
                let row_height = if details.chairs.iter().any(|chair| chair.job.is_some()) {
                    s.busy_chair_height()
                } else {
                    s.free_chair_height()
                };
                let body = if details.chairs.is_empty() {
                    self.chairs_note("This room has no chairs configured.")
                } else {
                    let frame_requested = Rc::new(Cell::new(false));
                    div()
                        .id("chairs")
                        .size_full()
                        .overflow_y_scroll()
                        .child(div().flex().flex_wrap().gap(px(s.icon_gap)).children(
                            details.chairs.iter().map(|chair| {
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .min_w(px(s.chair_min_width))
                                    .h(px(row_height))
                                    .child(self.chair(chair, frame_requested.clone(), cx))
                            }),
                        ))
                        .into_any_element()
                };
                (meta, body, row_height)
            }
            _ => {
                let text = if self.shell.selected().is_some() {
                    "Reading the room..."
                } else {
                    "Select a room to see its chairs."
                };
                (String::new(), self.chairs_note(text), s.free_chair_height())
            }
        };
        (
            card(
                theme,
                self.pane_tint(),
                card_head(theme, "Chairs", meta),
                body,
            ),
            row_height,
        )
    }

    fn chairs_note(&self, text: &'static str) -> AnyElement {
        let s = &self.theme.sizes;
        note(&self.theme, text)
            .py(px(s.tiny))
            .line_height(px(s.chair_line_height()))
            .whitespace_nowrap()
            .text_ellipsis()
            .into_any_element()
    }

    fn chair(&self, chair: &Chair, frame_requested: Rc<Cell<bool>>, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let tint = chair
            .job
            .as_ref()
            .map(|job| theme.tint(&job.program))
            .unwrap_or(c.neutral);
        let (glyph, icon_color) = agent_icon::chair_icon(
            chair.job.as_ref().map(|job| job.program.as_str()),
            chair.job.as_ref().map(|job| job.state),
            theme,
        );
        // The colour comes from the chair's state; the glyph follows the theme's icon style.
        let glyph = chair.job.as_ref().map_or(glyph, |job| {
            ChairGlyph::Agent(icon_style::icon(theme, &job.agent, &job.program))
        });
        let base = div()
            .flex_none()
            .flex()
            .flex_col()
            .rounded(px(theme.radii.chair))
            .overflow_hidden()
            .bg(hsla(tint.alpha(theme.card.head)))
            .border(px(s.card_border_width))
            .border_color(hsla(tint.alpha(theme.card.border * 0.9)))
            .text_size(px(s.text_label))
            .line_height(px(s.chair_line_height()))
            .whitespace_nowrap();
        let content = div().flex_1().min_h_0().px(px(s.pad_small)).py(px(s.tiny));
        let Some(job) = &chair.job else {
            return base
                .h(px(s.free_chair_height()))
                .opacity(theme.opacity.free_chair)
                .child(
                    content
                        .flex()
                        .items_center()
                        .gap(px(s.icon_gap))
                        .child(chair_glyph(theme, glyph, s.icon_small, icon_color))
                        .child(format!("chair {}", chair.number))
                        .child(div().flex_1())
                        .child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child("free"),
                        ),
                );
        };
        let (fg, _) = state_colors(theme, job.state);
        let chair_group = SharedString::from(format!("chair-{}", chair.number));
        // A finished job stays until another job takes the chair: its result and final
        // duration replace the clock, and nothing on the tile moves.
        let finished = matches!(job.state, JobState::Finished(_));
        let over = !finished
            && job
                .estimate_minutes
                .is_some_and(|minutes| job.elapsed_seconds as f64 > minutes * 60.0);
        let progress = job
            .estimate_minutes
            .filter(|minutes| !finished && *minutes > 0.0)
            .map(|minutes| (job.elapsed_seconds as f64 / (minutes * 60.0)).clamp(0.0, 1.0) as f32);
        let mut detail = job
            .model
            .clone()
            .or_else(|| job.progress.clone())
            .unwrap_or_default();
        if let Some(effort) = job.effort
            && job.model.is_some()
        {
            detail.push_str(&format!(" · {}", effort.name()));
        }
        if let Some(role) = &job.role {
            if !detail.is_empty() {
                detail.push(' ');
            }
            detail.push_str(&format!("({role})"));
        }
        let running = self.jobs.running.as_deref() == Some(job.id.as_str());
        let command_error = self.jobs.command_error(&job.id, Instant::now());
        let action = chair_x::action(job.state);
        let asking = action == Some(JobCommand::Cancel) && self.chair_prompt.asks(&job.id);
        if running {
            detail = match action {
                Some(JobCommand::Dismiss) => "freeing the chair…".into(),
                _ => "cancelling…".into(),
            };
        } else if let Some(error) = command_error {
            detail = error.lines().next().unwrap_or(error).to_owned();
        }
        // Hidden until the pointer is over the tile; it overlays the right edge, so nothing moves.
        let x = action.filter(|_| !asking && !running).map(|action| {
            let (id, state) = (job.id.clone(), job.state);
            let tip = match action {
                JobCommand::Cancel => "Cancel this job",
                JobCommand::Dismiss => "Clear this result from the chair",
            };
            div()
                .id(SharedString::from(format!("chair-x-{}", job.id)))
                .absolute()
                .top(px(s.tiny))
                .right(px(s.tiny))
                .size(px(s.chair_line_height()))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(theme.radii.button))
                .bg(hsla(c.raised))
                .border_1()
                .border_color(hsla(c.line))
                .cursor_pointer()
                .invisible()
                .group_hover(chair_group.clone(), |style| style.visible())
                .hover(|style| style.bg(hsla(c.hover)))
                .tooltip(wrapped_tip(
                    tip.into(),
                    theme.clone(),
                    self.fonts.ui.clone(),
                    s.chair_tooltip_width,
                ))
                .child(icon(Icon::Close, s.icon_small * 0.8, c.muted))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(command) = this.chair_prompt.press(&id, state) {
                        this.run_job_command(command, &id, cx);
                    }
                    cx.notify();
                }))
        });
        let (job_text, tooltip) = chair_job_text(
            &job.title,
            &job.folder,
            self.home.as_deref(),
            s.chair_folder_chars,
        );
        base.h(px(s.busy_chair_height()))
            .relative()
            .group(chair_group)
            .child(
                content
                    .flex()
                    .flex_col()
                    .justify_center()
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(s.icon_gap))
                            .child(chair_glyph(theme, glyph, s.icon_small, icon_color))
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(job.agent.clone())
                                    .when_some(
                                        plan_label::plan_label(&job.agent, Some(&job.program)),
                                        |el, plan| {
                                            el.child(
                                                div()
                                                    .ml(px(s.tiny))
                                                    .flex_none()
                                                    .text_color(hsla(c.faint))
                                                    .child(format!("· {plan}")),
                                            )
                                        },
                                    ),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .gap(px(s.small))
                                    .text_size(px(s.text_small))
                                    .items_center()
                                    .text_color(hsla(if over { c.warn } else { fg }))
                                    .when(finished, |el| {
                                        el.child(
                                            div()
                                                .size(px(s.tint_dot))
                                                .flex_none()
                                                .rounded_full()
                                                .bg(hsla(fg)),
                                        )
                                    })
                                    .child(job.state.label())
                                    .child(div().font(self.fonts.mono.clone()).child(
                                        if finished {
                                            duration(job.elapsed_seconds)
                                        } else {
                                            clock(job.elapsed_seconds)
                                        },
                                    )),
                            ),
                    )
                    .when(asking, |el| el.child(self.chair_question(job, cx)))
                    .when(!asking, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .h(px(s.chair_line_height()))
                                .pl(px(s.icon_small + s.icon_gap))
                                .font(self.fonts.mono.clone())
                                .text_size(px(s.text_small))
                                .text_color(hsla(if command_error.is_some() {
                                    c.bad
                                } else {
                                    c.faint
                                }))
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(detail),
                        )
                        .child(
                            div().flex_none().pl(px(s.icon_small + s.icon_gap)).child(
                                div()
                                    .id(SharedString::from(format!(
                                        "chair-job-{}-{}",
                                        self.shell.selection, job.id
                                    )))
                                    .overflow_hidden()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.muted))
                                    .tooltip(wrapped_tip(
                                        tooltip.into(),
                                        theme.clone(),
                                        self.fonts.ui.clone(),
                                        s.chair_tooltip_width,
                                    ))
                                    .when(
                                        finished
                                            || !theme.motion.chair_marquee
                                            || !super::motion::moving(),
                                        |el| el.text_ellipsis().child(job_text.clone()),
                                    )
                                    .when(
                                        !finished
                                            && theme.motion.chair_marquee
                                            && super::motion::moving(),
                                        |el| {
                                            el.child(marquee::line(
                                                job_text.into(),
                                                theme,
                                                frame_requested,
                                            ))
                                        },
                                    ),
                            ),
                        )
                    }),
            )
            .when_some(x, |el, x| el.child(x))
            .child(
                div()
                    .flex_none()
                    .h(px(s.progress))
                    .bg(hsla(c.line_soft))
                    .when_some(progress, |el, fraction| {
                        el.child(div().h_full().w(gpui::relative(fraction)).bg(hsla(if over {
                            c.warn
                        } else {
                            c.accent_2
                        })))
                    }),
            )
    }
}

impl RoomiaApp {
    /// "Cancel this job?" with Cancel job / Keep, in the two lines under the agent's name.
    fn chair_question(&self, job: &JobLine, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let small_button = |id: String, label: &'static str, colour: Color| {
            div()
                .id(SharedString::from(id))
                .flex_none()
                .h(px(s.chair_line_height()))
                .px(px(s.small))
                .flex()
                .items_center()
                .rounded(px(theme.radii.button))
                .border_1()
                .border_color(hsla(c.line))
                .cursor_pointer()
                .text_size(px(s.text_small))
                .text_color(hsla(colour))
                .hover(|style| style.bg(hsla(c.hover)))
                .child(label)
        };
        let (id, state) = (job.id.clone(), job.state);
        div()
            .flex_none()
            .pl(px(s.icon_small + s.icon_gap))
            .flex()
            .flex_col()
            .text_size(px(s.text_small))
            .child(
                div()
                    .h(px(s.chair_line_height()))
                    .text_color(hsla(c.text))
                    .child("Cancel this job?"),
            )
            .child(
                div()
                    .flex()
                    .gap(px(s.small))
                    .child(
                        small_button(format!("chair-cancel-{id}"), "Cancel job", c.bad).on_click(
                            cx.listener(move |this, _, _, cx| {
                                if let Some(command) = this.chair_prompt.confirm(&id, state) {
                                    this.run_job_command(command, &id, cx);
                                }
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        small_button(format!("chair-keep-{}", job.id), "Keep", c.text).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.chair_prompt.keep();
                                cx.notify();
                            }),
                        ),
                    ),
            )
    }
}

fn leader_status(theme: &Theme, status: Option<&LeaderStatus>) -> Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    let Some(status) = status else {
        return div().text_color(hsla(c.muted)).child("waiting for data");
    };
    let identity = match (&status.model, &status.effort) {
        (Some(model), Some(effort)) => Some(format!("{model} · {effort}")),
        (model, effort) => model.as_ref().or(effort.as_ref()).cloned(),
    };
    let context = status.context.map(|usage| {
        let colour = hsla(usage_colour(theme, usage));
        let fill = usage.percent.clamp(0, 100) as f32 / 100.0;
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(s.leader_status_gap * 0.6))
            .child("ctx")
            .child(
                div()
                    .w(px(s.leader_context_bar_width))
                    .h(px(s.leader_context_bar_height))
                    .bg(hsla(c.line_soft))
                    .child(div().w(gpui::relative(fill)).h_full().bg(colour)),
            )
            .child(
                div()
                    .text_color(colour)
                    .child(format!("{}%", usage.percent)),
            )
    });
    let five_hour = status.five_hour.map(|usage| {
        div()
            .flex_none()
            .text_color(hsla(usage_colour(theme, usage)))
            .child(format!("5h {}%", usage.percent))
    });
    let parts = [
        identity.map(|text| div().min_w_0().truncate().child(text)),
        context,
        five_hour,
    ];
    let mut line = div()
        .flex()
        .items_center()
        .min_w_0()
        .gap(px(s.leader_status_gap))
        .whitespace_nowrap()
        .text_color(hsla(c.text));
    for (index, part) in parts.into_iter().flatten().enumerate() {
        if index > 0 {
            line = line.child(div().flex_none().text_color(hsla(c.muted)).child("│"));
        }
        line = line.child(part);
    }
    line
}

fn usage_colour(theme: &Theme, usage: Usage) -> Color {
    let c = &theme.colors;
    match usage.level() {
        Level::Green => c.good,
        Level::Amber => c.warn,
        Level::Red => c.leader_status_red,
    }
}

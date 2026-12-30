use super::*;
use crate::views::widgets::menu_card;

impl RoomiaApp {
    /// A top card: one line, and its dropdown under it while open.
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
        let count = merge.map(|merge| merge.queued());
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
            .when_some(count, |el, count| {
                el.child(
                    div()
                        .flex_none()
                        .px(px(s.small))
                        .rounded(px(theme.radii.button))
                        .bg(hsla(c.hover))
                        .text_size(px(s.text_small))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(count.to_string()),
                )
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
            .into_any_element()
    }

    /// Closes the queue list and shows the job in the Jobs tab's panel.
    pub(in crate::views) fn open_queued_job(&mut self, id: &str, cx: &mut Context<Self>) {
        self.show_tab(super::Tab::Jobs, cx);
        if self.jobs.open() != Some(id) {
            self.toggle_job(id, cx);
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

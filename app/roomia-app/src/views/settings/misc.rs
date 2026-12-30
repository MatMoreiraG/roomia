use super::*;

impl SettingsWindow {
    pub(super) fn misc_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        if self.view.sub == SubTab::AgentRouting && self.room.is_none() {
            return div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .bg(hsla(theme.backdrop(c.base)))
                .child(self.file_header(Page::Room, cx))
                .child(self.room_picker(cx))
                .into_any_element();
        }
        let routing = self.misc_tab == MiscTab::Routing;
        let budgets = self.misc_tab == MiscTab::Budgets;
        let mut list = div()
            .id(SharedString::from(format!(
                "misc-rows-{}",
                self.misc_tab.label()
            )))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(s.pad + s.small))
            .py(px(s.pad_small))
            .when(routing, |el| el.flex().flex_col().gap(px(s.small)));
        let data = self.misc_read.as_ref().map(|read| &read.data);
        match data {
            Some(Ok(MiscData::Editable(page))) => {
                let advanced = self.view.sub.is_advanced();
                if budgets {
                    list = list.child(self.budgets_legend());
                }
                if routing && !page.groups.is_empty() {
                    let names: Vec<String> =
                        page.groups.iter().map(|group| group.name.clone()).collect();
                    let all_open = names
                        .iter()
                        .all(|name| self.routing_expanded.contains(name));
                    let any_open = names
                        .iter()
                        .any(|name| self.routing_expanded.contains(name));
                    let expand_btn = button(
                        theme,
                        "routing-expand-all",
                        settings_models::text::expand_all(),
                        false,
                    )
                    .when(all_open, |el| el.opacity(0.5).cursor_default())
                    .when(!all_open, |el| {
                        el.on_click(cx.listener(move |this, _, _, cx| {
                            for name in &names {
                                this.routing_expanded.insert(name.clone());
                            }
                            cx.notify();
                        }))
                    });
                    let collapse_btn = button(
                        theme,
                        "routing-collapse-all",
                        settings_models::text::collapse_all(),
                        false,
                    )
                    .when(!any_open, |el| el.opacity(0.5).cursor_default())
                    .when(any_open, |el| {
                        el.on_click(cx.listener(|this, _, _, cx| {
                            this.routing_expanded.clear();
                            cx.notify();
                        }))
                    });
                    list = list.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(s.small))
                            .pb(px(s.tiny))
                            .child(expand_btn)
                            .child(collapse_btn),
                    );
                    if !advanced {
                        list = list.child(self.routing_table_header());
                    }
                }
                let mut index = 0;
                for (group_index, group) in page.groups.iter().enumerate() {
                    if routing {
                        list = list.child(self.routing_group_card(
                            group_index,
                            index,
                            group,
                            advanced,
                            cx,
                        ));
                        index += group.rows.len();
                        continue;
                    }
                    list = list.child(self.settings_section_header(group.name.clone()));
                    if let Some(note) = &group.note {
                        list = list.child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.warn))
                                .child(note.clone()),
                        );
                    }
                    let mut visible_in_group = 0usize;
                    for row in &group.rows {
                        // The index counts every row, so both sub-tabs keep each row's id.
                        if row.field.advanced == advanced {
                            list = list.child(self.misc_row(index, visible_in_group > 0, row, cx));
                            visible_in_group += 1;
                        }
                        index += 1;
                    }
                    for (win_pos, window) in group.windows.iter().enumerate() {
                        list = list.child(self.budget_window(index, win_pos > 0, window, cx));
                        index += 1;
                    }
                }
                if !page.notices.is_empty() {
                    list = list
                        .child(
                            self.settings_section_header(settings_budgets::text::notices_heading()),
                        )
                        .children(page.notices.iter().map(|notice| {
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.muted))
                                .child(notice.clone())
                        }));
                }
            }
            Some(Ok(MiscData::Trusted(entries))) => {
                if entries.is_empty() {
                    list = list.child(
                        div()
                            .text_size(px(s.text_label))
                            .text_color(hsla(c.muted))
                            .child(words::no_trusted_workspaces()),
                    );
                }
                for (index, path) in entries.iter().enumerate() {
                    let full = path.display().to_string();
                    let short = self.short(path);
                    let to_remove = path.clone();
                    list = list.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(s.pad_small))
                            .py(px(s.pad_small))
                            .border_b_1()
                            .border_color(hsla(c.line_soft))
                            .child(
                                div()
                                    .id(ElementId::NamedInteger(
                                        "trusted-folder-path".into(),
                                        index as u64,
                                    ))
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .font(self.fonts.mono.clone())
                                    .text_size(px(s.text_label))
                                    .text_color(hsla(c.text))
                                    .tooltip(wrapped_tip(
                                        full.into(),
                                        theme.clone(),
                                        self.fonts.mono.clone(),
                                        480.,
                                    ))
                                    .child(short),
                            )
                            .child(
                                button(
                                    theme,
                                    ElementId::NamedInteger(
                                        "trusted-folder-remove".into(),
                                        index as u64,
                                    ),
                                    words::remove(),
                                    false,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.untrust_confirm = Some(to_remove.clone());
                                        this.focus_untrust = true;
                                        cx.notify();
                                    },
                                )),
                            ),
                    );
                }
            }
            None => list = list.child(words::reading()),
            Some(Err(_)) => {}
        }
        let command = match self.misc_tab {
            MiscTab::Names => Some("roomia account rename <id> <name>"),
            MiscTab::Trust => Some("roomia trust"),
            _ => None,
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(c.base)))
            .child(self.file_header(Page::Misc, cx))
            .when_some(command, |el, command| {
                el.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .px(px(s.pad + s.small))
                        .pt(px(s.pad_small))
                        .child(div().font(self.fonts.mono.clone()).child(command)),
                )
            })
            .child(list)
            .into_any_element()
    }

    pub(super) fn misc_row(
        &self,
        index: usize,
        divider: bool,
        row: &MiscRow,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        let marker = row.marker.map(|marker| {
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.warn))
                .child(marker)
        });
        let label: SharedString = if self.misc_tab == MiscTab::Names {
            row.key.clone().into()
        } else {
            row.field.label.into()
        };
        let mut text = self.row_text(label, marker, row.field.restart, row.field.help);
        if let Some(note) = &row.note {
            text = text.child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(note.clone()),
            );
        }
        if let Some((key, error)) = &self.misc_error
            && key == &row.key
        {
            text = text.child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.bad))
                    .child(error.clone()),
            );
        }
        if let Some(menu) = &row.role {
            if let Some(reason) = &menu.row.lowered_reason {
                text = text.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(reason.clone()),
                );
            }
            if !menu.row.senior_on && menu.row.effective == Role::Operator {
                text = text.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(format!(
                            "{} {}.",
                            settings_roles::text::senior_off_note(),
                            settings_roles::text::role_name(menu.row.default_role)
                        )),
                );
            }
            for restriction in &menu.row.restrictions {
                text = text.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(restriction.clone()),
                );
            }
        }
        let control = if row.editable {
            let target = ControlKey::Misc(row.key.clone(), index);
            match &row.role {
                Some(menu) => {
                    let shown = menu.shown_label();
                    self.choice_control(&target, &shown, menu.current_value(), menu.choices(), cx)
                }
                None => self.control(target, row.field, &row.value, cx),
            }
        } else {
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.muted))
                .font(self.fonts.mono.clone())
                .child(
                    row.role
                        .as_ref()
                        .map_or_else(|| row.value.clone(), |menu| menu.shown_label()),
                )
                .into_any_element()
        };
        let reset = (row.editable && row.resettable).then(|| {
            let id = ElementId::NamedInteger("misc-reset".into(), index as u64);
            let action = MiscAction {
                key: row.key.clone(),
                value: None,
            };
            self.reset_link(id)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.run_misc_action(action.clone(), false, cx);
                }))
        });
        let tip = wrapped_tip(
            row.key.clone().into(),
            self.theme.clone(),
            self.fonts.ui.clone(),
            360.,
        );
        let text = div()
            .id(ElementId::Name(format!("settings-key-{}", row.key).into()))
            .flex_1()
            .min_w_0()
            .tooltip(tip)
            .child(text);
        let frame = self.row_frame(divider, text, reset, control);
        if let Some(menu) = &row.role {
            return div()
                .flex()
                .flex_col()
                .child(frame)
                .child(self.role_summaries_card(&menu.row.agent))
                .into_any_element();
        }
        frame
    }

    pub(super) fn run_misc_action(
        &mut self,
        action: MiscAction,
        keep_mine: bool,
        cx: &mut Context<Self>,
    ) {
        if self.view.busy {
            return;
        }
        let Some(current) = self.misc_read.clone() else {
            return;
        };
        if !matches!(&current.data, Ok(MiscData::Editable(_))) {
            return;
        }
        let source = self.misc_source();
        let read_id = self.misc_read_id;
        self.view.busy = true;
        self.view.editing = None;
        self.misc_error = None;
        self.view.status = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let job = action.clone();
            let wanted = source.clone();
            let (result, read, gate) = cx
                .background_executor()
                .spawn(async move {
                    let Ok(MiscData::Editable(page)) = &current.data else {
                        return (Ok(()), None, None);
                    };
                    match job.senior_gate(page, keep_mine) {
                        Ok(Some(held)) => return (Ok(()), None, Some(held)),
                        Ok(None) => {}
                        Err(error) => return (Err(error), None, None),
                    }
                    let result = job.run(page, keep_mine);
                    let read = result.is_ok().then(|| Arc::new(wanted.read()));
                    (result, read, None)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.view.busy = false;
                if let Some((agents, seen)) = gate {
                    app.ask_senior(PendingEdit::Routing(action), agents, seen, cx);
                    return;
                }
                if app.view.page == Page::Misc && app.misc_read_id == read_id {
                    match result {
                        Ok(()) => {
                            if app.budget_draft.as_ref().is_some_and(|draft| {
                                action.key == format!("{}.{}", draft.account, draft.period.key())
                            }) {
                                app.budget_draft = None;
                            }
                            app.misc_read = read;
                            if app.file_problem(Page::Misc).is_none() {
                                app.view.status = Some(Status::Done(action.key));
                            }
                        }
                        Err(error) if custom::changed_on_disk(&error) => {
                            app.view.status = Some(Status::MiscConflict(action));
                        }
                        Err(error) => app.misc_error = Some((action.key, format!("{error:#}"))),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

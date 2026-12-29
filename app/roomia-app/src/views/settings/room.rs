use super::*;

impl SettingsWindow {
    /// Runs a Room page change through roomia-core off the UI thread, then reads the room again
    /// and brings its difference file up to date. `keep_mine` reads the room files again first,
    /// so the change lands on top of an edit made on disk.
    pub(super) fn run_room_action(
        &mut self,
        action: RoomAction,
        keep_mine: bool,
        cx: &mut Context<Self>,
    ) {
        if self.view.busy {
            return;
        }
        let Some(Ok(page)) = &self.room_page else {
            return;
        };
        let room = page.room.clone();
        let seen = (!keep_mine).then(|| page.seen.clone());
        let current = page.profile.clone();
        let selected = self.room.clone();
        self.view.busy = true;
        self.view.switch_to = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let job = action.clone();
            let (ran, read, gate) = cx
                .background_executor()
                .spawn(async move {
                    let edit = PendingEdit::Room(job.clone());
                    let gate = if edit.senior_scope().is_some() {
                        match seen.clone().map_or_else(|| Seen::read(&room), Ok) {
                            Ok(seen) => senior_gate(&room, &seen, &edit),
                            Err(error) => Err(error),
                        }
                    } else {
                        Ok(Vec::new())
                    };
                    let gate = match gate {
                        Ok(agents) if agents.is_empty() => None,
                        Ok(agents) => Some((agents, seen.clone())),
                        Err(error) => {
                            return (Err(error), RoomPage::read(&room, false), None);
                        }
                    };
                    if gate.is_some() {
                        return (Ok(()), RoomPage::read(&room, false), gate);
                    }
                    let ran = job.run(&room, seen, current.as_deref());
                    let read = RoomPage::read(&room, ran.is_ok());
                    (ran, read, None)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.view.busy = false;
                if let Some((agents, seen)) = gate {
                    app.ask_senior(PendingEdit::Room(action), agents, seen, cx);
                    return;
                }
                if app.room == selected {
                    app.room_page = Some(read);
                    if app.view.page == Page::Room {
                        app.view.status = Some(match ran {
                            Ok(()) => Status::Done(action.label()),
                            Err(error) if custom::changed_on_disk(&error) => {
                                Status::RoomConflict(action)
                            }
                            Err(error) => Status::Problem(words::not_saved(&format!("{error:#}"))),
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The Room page: the room's file header, its profile bar and a row per setting.
    pub(super) fn room_page_view(
        &self,
        sub: SubTab,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let page = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(theme.colors.base)))
            .child(self.file_header(Page::Room, cx));
        let page = match &self.room_page {
            Some(Ok(room)) if sub == SubTab::ProfileFile => page
                .child(self.room_bar(room, cx))
                .children(self.switch_dialog(room, cx)),
            Some(Ok(room)) => page.child(self.room_rows(room, sub, window, cx)),
            // The header says why.
            Some(Err(_)) => page,
            None if self.room.is_none() => page.child(self.room_picker(cx)),
            None => page.child(later(&theme, words::reading_room())),
        };
        page.into_any_element()
    }

    /// The Room page with no room selected: a chooser over the main window's rooms. Picking one
    /// selects it in the main window and reads its page here.
    pub(super) fn room_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let mut rows = div().flex().flex_col();
        if self.known.rooms.is_empty() {
            rows = rows.child(
                div()
                    .px(px(s.pad))
                    .py(px(s.tiny))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(words::room_pick_empty()),
            );
        } else {
            for (index, (folder, name)) in self.known.rooms.iter().enumerate() {
                let folder = folder.clone();
                let id = ElementId::NamedInteger("room-pick".into(), index as u64);
                rows = rows.child(
                    div()
                        .id(id)
                        .flex_none()
                        .px(px(s.pad))
                        .py(px(s.tiny))
                        .rounded(px(theme.radii.row))
                        .text_size(px(s.text_label))
                        .cursor_pointer()
                        .text_color(hsla(c.text))
                        .hover(|style| style.bg(hsla(c.hover)))
                        .child(div().min_w_0().child(name.clone()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.pick_room(&folder, cx);
                        })),
                );
            }
        }
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .px(px(s.pad + s.small))
            .py(px(s.pad))
            .child(
                div()
                    .w_full()
                    .max_w(px(520.0))
                    .flex()
                    .flex_col()
                    .gap(px(s.small))
                    .p(px(s.pad))
                    .rounded(px(theme.radii.card))
                    .border_1()
                    .border_color(hsla(c.line_soft))
                    .bg(hsla(c.raised))
                    .child(
                        div()
                            .text_size(px(s.text_label))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .child(words::room_pick_title()),
                    )
                    .when(!self.known.rooms.is_empty(), |el| {
                        el.child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.muted))
                                .child(words::room_pick_hint()),
                        )
                    })
                    .child(
                        div()
                            .id("room-pick-rows")
                            .max_h(px(280.0))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .child(rows),
                    ),
            )
            .into_any_element()
    }

    /// Selects a room picked on the Room page: in the main window, then here.
    fn pick_room(&mut self, folder: &str, cx: &mut Context<Self>) {
        let room = PathBuf::from(folder);
        if let Some(main) = self.main.upgrade() {
            main.update(cx, |app, cx| app.select(room.clone(), cx));
        }
        self.show_room(Some(room), cx);
    }

    /// The Room page's bar: the profile and whether the room differs from it, the profile
    /// dropdown, Reset all and Save as profile.
    fn room_bar(&self, page: &RoomPage, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let card = TopCard::Setting(SettingCard::Fixed(PROFILE_MENU));
        let open = self.dropdown.open() == Some(card);
        let current = match &page.profile {
            Some(name) => name.clone(),
            None => words::no_profile().to_owned(),
        };
        let has_profiles = !page.profiles.is_empty();
        let placeholder = page.profile.is_none();
        let trigger = self
            .menu_trigger("room-profile", current.into(), placeholder, open)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggle_dropdown(card, has_profiles, window, cx)
            }));
        let mut profile = div()
            .relative()
            .w(px(s.top_menu_who_width * 1.2))
            .child(trigger);
        if open {
            profile = profile.child(deferred(self.profile_menu(page, cx)).with_priority(1));
        }
        let reset_all = (page.differs() && page.profile.is_some()).then(|| {
            self.action_button(
                "reset-all",
                words::reset_all(),
                false,
                RoomAction::ResetAll,
                cx,
            )
        });
        let saving = self
            .view
            .editing
            .as_ref()
            .is_some_and(|(key, _)| *key == SAVE_AS);
        let save_as = if saving {
            div()
                .w(px(s.top_menu_who_width * 1.2))
                .child(self.row_control(Page::Room, SAVE_AS_ROW, "", cx))
                .into_any_element()
        } else {
            let start = cx.listener(|this, _: &gpui::ClickEvent, window, cx| {
                this.view.editing = Some((SAVE_AS.into(), LineInput::new("")));
                this.settings_input_focus.focus(window, cx);
                cx.notify();
            });
            button(
                &theme,
                "room-save-as",
                words::save_as_profile_ellipsis(),
                false,
            )
            .on_click(start)
            .into_any_element()
        };
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .px(px(s.pad + s.small))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line_soft))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(s.text_label))
                    .text_color(hsla(c.muted))
                    .child(page.label.clone()),
            )
            .child(profile)
            .children(reset_all)
            .child(save_as)
            .into_any_element()
    }

    /// The profile dropdown's list, including the reason each invalid profile cannot be used.
    fn profile_menu(&self, page: &RoomPage, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        menu_card(&self.theme, "room-profile-menu")
            .children(page.profiles.iter().enumerate().map(|(index, profile)| {
                let chosen = profile.valid && page.profile.as_ref() == Some(&profile.name);
                let name = if profile.valid {
                    profile.name.clone()
                } else {
                    words::profile_invalid(&profile.name)
                };
                let picked = profile.clone();
                let id = ElementId::NamedInteger("room-profile".into(), index as u64);
                div()
                    .id(id)
                    .flex_none()
                    .px(px(s.pad))
                    .py(px(s.tiny))
                    .text_size(px(s.text_label))
                    .cursor_pointer()
                    .when(chosen, |el| el.font_weight(FontWeight::SEMIBOLD))
                    .when(!profile.valid, |el| el.text_color(hsla(c.muted)))
                    .hover(|style| style.bg(hsla(c.hover)))
                    .child(div().child(name))
                    .when_some(profile.reason.clone(), |el, reason| {
                        el.child(div().text_size(px(s.text_small)).child(reason))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.view.pick_profile(&picked, chosen);
                        this.close_dropdown(cx);
                    }))
            }))
            .into_any_element()
    }

    /// Asks how to move the room to the profile picked in the dropdown.
    fn switch_dialog(&self, page: &RoomPage, cx: &mut Context<Self>) -> Option<AnyElement> {
        let name = self.view.switch_to.clone()?;
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let question = match &page.profile {
            Some(current) => words::switch_move_profile(current, &name),
            None => words::switch_put_profile(&name),
        };
        let keep = RoomAction::Keep(name.clone());
        let keep = self.action_button("switch-keep", words::keep_room_values(), false, keep, cx);
        let apply_label = words::apply_profile(&name);
        let apply = RoomAction::Apply(name);
        let apply = self.action_button("switch-apply", apply_label, true, apply, cx);
        let on_cancel = cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
            this.view.switch_to = None;
            cx.notify();
        });
        let cancel = button(&theme, "switch-cancel", words::cancel(), false).on_click(on_cancel);
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(s.pad_small))
                .mx(px(s.pad + s.small))
                .mt(px(s.pad_small))
                .p(px(s.pad))
                .rounded(px(theme.radii.card))
                .border_1()
                .border_color(hsla(c.accent))
                .bg(hsla(c.raised))
                .child(div().text_size(px(s.text_label)).child(question))
                .child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(words::switch_help()),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(s.pad_small))
                        .child(keep)
                        .child(apply)
                        .child(cancel),
                )
                .into_any_element(),
        )
    }

    /// A button that runs a Room page change.
    fn action_button(
        &self,
        id: &'static str,
        label: impl Into<SharedString>,
        primary: bool,
        action: RoomAction,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let on_click = cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
            this.run_room_action(action.clone(), false, cx)
        });
        button(&self.theme, id, label, primary).on_click(on_click)
    }

    /// One row per setting of core's field list, then the room's other settings
    /// (`limits.ACCOUNT.*`, `roles.ROLE.*`...), which are shown here and edited in the file.
    /// Room > Advanced groups them into collapsible sections with a live filter box.
    fn room_rows(
        &self,
        page: &RoomPage,
        sub: SubTab,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        if !sub.is_advanced() {
            let rows: Vec<AnyElement> = page
                .shown_rows()
                .filter(|(_, row)| !fields::is_advanced(&row.key))
                .enumerate()
                .map(|(pos, (index, row))| self.room_setting_row(page, index, pos > 0, row, cx))
                .collect();
            return div()
                .id("settings-rows-Room")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(s.pad + s.small))
                .pb(px(s.pad))
                .children(rows)
                .into_any_element();
        }

        let query = self.room_filter.text();
        let filtering = !query.trim().is_empty();
        let sections = settings_view::group_room_advanced(page, &query);
        let focused = self.room_filter_focus.is_focused(window);
        let (before, after) = self.room_filter.split();

        let filter_box = div()
            .id("room-advanced-filter")
            .flex_1()
            .min_w_0()
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if focused { c.accent } else { c.line }))
            .cursor_text()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(s.text_label))
            .track_focus(&self.room_filter_focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.room_filter_focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                let keystroke = &event.keystroke;
                let typed = line_input::typed(
                    keystroke.key_char.as_deref(),
                    keystroke.modifiers.control,
                    keystroke.modifiers.platform,
                );
                match this.room_filter.key(&keystroke.key, typed) {
                    Outcome::Edited => {}
                    Outcome::Cancel => {
                        this.room_filter = LineInput::new("");
                    }
                    Outcome::Submit => {}
                }
                cx.stop_propagation();
                cx.notify();
            }))
            .map(|el| {
                if focused {
                    el.child(before)
                        .child(div().w(px(1.)).h(px(s.text_label)).bg(hsla(c.accent_2)))
                        .child(after)
                        .child(div().flex_1())
                } else if query.is_empty() {
                    el.child(
                        div()
                            .flex_1()
                            .text_color(hsla(c.faint))
                            .child(words::filter_placeholder()),
                    )
                } else {
                    el.child(
                        div()
                            .flex_1()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_color(hsla(c.text))
                            .child(query.clone()),
                    )
                }
            })
            .when(!query.is_empty(), |el| {
                el.child(
                    div()
                        .id("room-advanced-filter-clear")
                        .flex_none()
                        .px(px(s.tiny))
                        .cursor_pointer()
                        .text_color(hsla(c.muted))
                        .hover(|style| style.text_color(hsla(c.text)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.room_filter = LineInput::new("");
                            cx.notify();
                        }))
                        .child("×"),
                )
            });

        let section_ids: Vec<String> = sections.iter().map(|section| section.id.clone()).collect();
        let all_open = !section_ids.is_empty()
            && section_ids
                .iter()
                .all(|id| self.room_advanced_expanded.contains(id));
        let any_open = section_ids
            .iter()
            .any(|id| self.room_advanced_expanded.contains(id));

        let toolbar = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.small))
            .px(px(s.pad + s.small))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line_soft))
            .child(filter_box)
            .when(!filtering && !section_ids.is_empty(), |el| {
                let ids = section_ids.clone();
                let expand_btn = button(
                    &theme,
                    "room-adv-expand-all",
                    settings_models::text::expand_all(),
                    false,
                )
                .when(all_open, |el| el.opacity(0.5).cursor_default())
                .when(!all_open, |el| {
                    el.on_click(cx.listener(move |this, _, _, cx| {
                        for id in &ids {
                            this.room_advanced_expanded.insert(id.clone());
                        }
                        cx.notify();
                    }))
                });
                let collapse_btn = button(
                    &theme,
                    "room-adv-collapse-all",
                    settings_models::text::collapse_all(),
                    false,
                )
                .when(!any_open, |el| el.opacity(0.5).cursor_default())
                .when(any_open, |el| {
                    el.on_click(cx.listener(|this, _, _, cx| {
                        this.room_advanced_expanded.clear();
                        cx.notify();
                    }))
                });
                el.child(expand_btn).child(collapse_btn)
            });

        let mut list = div()
            .id("settings-rows-Room")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(s.pad + s.small))
            .py(px(s.pad_small))
            .flex()
            .flex_col()
            .gap(px(s.small));

        if sections.is_empty() && filtering {
            list = list.child(
                div()
                    .text_size(px(s.text_label))
                    .text_color(hsla(c.muted))
                    .child(words::filter_no_match()),
            );
        }

        for (sec_index, section) in sections.iter().enumerate() {
            let expanded = filtering || self.room_advanced_expanded.contains(&section.id);
            let sec_id = section.id.clone();
            let header = div()
                .id(ElementId::NamedInteger(
                    "room-adv-section".into(),
                    sec_index as u64,
                ))
                .flex()
                .items_center()
                .gap(px(s.icon_gap))
                .py(px(s.tiny))
                .cursor_pointer()
                .hover(|style| style.text_color(hsla(c.accent_2)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.room_advanced_expanded.remove(&sec_id) {
                        this.room_advanced_expanded.insert(sec_id.clone());
                    }
                    cx.notify();
                }))
                .child(
                    div()
                        .flex_none()
                        .text_color(hsla(c.muted))
                        .child(if expanded { "▾" } else { "▸" }),
                )
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_size(px(s.text_label))
                        .text_color(hsla(c.text))
                        .child(format!("{} ({})", section.label, section.rows.len())),
                )
                .when(section.custom_count > 0, |el| {
                    el.child(
                        div()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.warn))
                            .child(words::routing_custom_count(section.custom_count)),
                    )
                });
            let mut card = div()
                .flex()
                .flex_col()
                .px(px(s.pad_small))
                .py(px(s.tiny))
                .rounded(px(theme.radii.card))
                .border_1()
                .border_color(hsla(c.line_soft))
                .bg(hsla(c.raised.alpha(0.35)))
                .child(header);
            if expanded {
                let mut body = div()
                    .flex()
                    .flex_col()
                    .pl(px(s.pad))
                    .pt(px(s.tiny))
                    .border_t_1()
                    .border_color(hsla(c.line_soft));
                for (pos, (index, row)) in section.rows.iter().enumerate() {
                    body = body.child(self.room_setting_row(page, *index, pos > 0, row, cx));
                }
                card = card.child(body);
            }
            list = list.child(card);
        }

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(toolbar)
            .child(list)
            .into_any_element()
    }

    /// One room setting: its label with `(custom)` after it, a hover with the
    /// profile's value and the last logged change, a Reset when it differs from the profile, and
    /// its control.
    fn room_setting_row(
        &self,
        page: &RoomPage,
        index: usize,
        divider: bool,
        setting: &RoomFieldValue,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let row = setting.field.map(room_row);
        let shown = room_value(setting.value.as_ref());
        let differs = marker(setting).is_some();
        let tag = marker(setting).map(|text| {
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.warn))
                .child(text)
        });
        let (label, help, restart) = match row {
            Some(row) => (SharedString::from(row.label), row.help, row.restart),
            None => (SharedString::from(setting.key.clone()), "", false),
        };
        let mut hover = format!(
            "{}\n{}",
            setting.key,
            match (&page.profile, &setting.profile_default) {
                (None, _) => words::no_profile_to_compare().to_owned(),
                (Some(name), None) => words::profile_does_not_set(name),
                (Some(name), Some(value)) => match room_value(Some(value)) {
                    text if text.is_empty() => words::profile_empty(name),
                    text => words::profile_value(name, &text),
                },
            }
        );
        if let Some(change) = page.last_change.get(&setting.key) {
            hover = format!("{hover}\n{}", words::last_change(change));
        }
        let key = setting.key.clone();
        let id = ElementId::NamedInteger("room-setting".into(), index as u64);
        let tip = wrapped_tip(hover.into(), theme.clone(), self.fonts.ui.clone(), 360.);
        let text = self.row_text(label, tag, restart, help);
        let text = div().id(id).flex_1().min_w_0().tooltip(tip).child(text);
        let reset = (differs && page.profile.is_some()).then(|| {
            let id = ElementId::NamedInteger("room-reset".into(), index as u64);
            let on_click = cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                this.run_room_action(RoomAction::Reset(key.clone()), false, cx)
            });
            self.reset_link(id).on_click(on_click)
        });
        let control = match row {
            Some(row) => self.row_control(Page::Room, row, &shown, cx),
            None => div()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .font(self.fonts.mono.clone())
                .text_size(px(s.text_label))
                .text_color(hsla(c.muted))
                .child(shown)
                .into_any_element(),
        };
        self.row_frame(divider, text, reset, control)
    }
}

/// The Room page's "Save as profile" input, drawn like a text setting.
const SAVE_AS_ROW: Row = Row {
    key: SAVE_AS,
    label: "Save as profile",
    kind: RowKind::Text,
    advanced: false,
    default: "",
    restart: false,
    help: "",
    unit: "",
};

use super::*;

impl SettingsWindow {
    pub(super) fn row_control(
        &self,
        page: Page,
        row: Row,
        value: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.control(ControlKey::Fixed(page, row.key), row, value, cx)
    }

    pub(super) fn control(
        &self,
        target: ControlKey,
        row: Row,
        value: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let key = target.key();
        // The typed controls: a row whose kind has one is drawn by it. Budget cap and ask are
        // saved as a pair, so they keep the text field.
        let paired = matches!(target, ControlKey::Misc(..)) && self.misc_tab == MiscTab::Budgets;
        if let ControlKey::Fixed(page, name) = &target
            && let Some(choices) = self.chooser_choices(*page, name)
        {
            return self.dropdown_row(&target, row, value, choices, cx);
        }
        if !paired {
            match settings_view::row_control(&row) {
                Control::Switch => return self.switch_row(&target, value, cx),
                Control::DropdownOther | Control::Dropdown => {
                    let mut choices = settings_view::row_choices(&row);
                    if row.kind == RowKind::ThemeFile {
                        choices.extend(
                            self.theme_files
                                .iter()
                                .map(|name| Choice::new(name, theme::file_label(name), true)),
                        );
                    }
                    return self.dropdown_row(&target, row, value, choices, cx);
                }
                Control::Checkboxes => return self.checkbox_row(&target, row, value, cx),
                Control::OrderedList => return self.ordered_row(&target, row, value, cx),
                Control::Number { .. } if settings_view::number_state(&row, value).is_some() => {
                    return self.number_row(&target, row, value, cx);
                }
                _ => {}
            }
        }
        match row.kind {
            RowKind::Toggle => {
                let on = value == "true";
                toggle(&theme, SharedString::from(format!("toggle-{key}")), on)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.save_control(&target, Value::Bool(!on), cx)
                    }))
                    .into_any_element()
            }
            RowKind::Choice(options) => {
                // An unset icon style shows the icon job's default.
                let shown = if value.is_empty() {
                    words::default()
                } else {
                    value
                };
                self.choice_control(
                    &target,
                    shown,
                    value,
                    options.iter().map(|&word| (word, word)),
                    cx,
                )
            }
            RowKind::ThemeFile => {
                let shown = if value.is_empty() {
                    DEFAULT_THEME_LABEL
                } else {
                    theme::file_label(value)
                };
                let choices = std::iter::once((DEFAULT_THEME_LABEL, "")).chain(
                    self.theme_files
                        .iter()
                        .map(|name| (theme::file_label(name), name.as_str())),
                );
                self.choice_control(&target, shown, value, choices, cx)
            }
            RowKind::Whole | RowKind::Decimal | RowKind::Text | RowKind::List => {
                self.text_field(&target, row, value, value, cx)
            }
        }
    }

    /// The plain text field a row keeps when its kind has no typed control (and the add box of
    /// an ordered list). `shown` is the text when not editing; `seed` starts the input on click.
    fn text_field(
        &self,
        target: &ControlKey,
        row: Row,
        shown: &str,
        seed: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let key = target.key();
        let editing = self
            .view
            .editing
            .as_ref()
            .filter(|(editing, _)| editing == key)
            .map(|(_, input)| input.split());
        let unit = row.unit;
        let shown = shown.to_owned();
        let seed = seed.to_owned();
        let input_key = key.to_owned();
        let target = target.clone();
        div()
            .id(SharedString::from(format!("input-{key}")))
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if editing.is_some() { c.accent } else { c.line }))
            .cursor_text()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(s.text_label))
            .font(self.fonts.mono.clone())
            .map(|el| match &editing {
                Some((before, after)) => el
                    .child(before.clone())
                    .child(div().w(px(1.)).h(px(s.text_label)).bg(hsla(c.accent_2)))
                    .child(after.clone())
                    .child(div().flex_1()),
                None => el.child(
                    div()
                        .flex_1()
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_color(hsla(if shown.is_empty() { c.faint } else { c.text }))
                        .child(if shown.is_empty() {
                            words::empty().to_owned()
                        } else {
                            shown.clone()
                        }),
                ),
            })
            .when(!unit.is_empty(), |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(unit),
                )
            })
            .when(editing.is_some(), |el| {
                el.track_focus(&self.settings_input_focus)
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    if this
                        .view
                        .editing
                        .as_ref()
                        .is_none_or(|(editing, _)| *editing != input_key)
                    {
                        this.view.editing = Some((input_key.clone(), LineInput::new(&seed)));
                    }
                    this.settings_input_focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                this.settings_input_key(&target, row, event, cx)
            }))
            .into_any_element()
    }

    /// The value a row shows now, for controls that rebuild their state at save time.
    pub(super) fn control_value(&self, target: &ControlKey) -> String {
        match target {
            ControlKey::Fixed(Page::Room, key) => self
                .room_page
                .as_ref()
                .and_then(|page| page.as_ref().ok())
                .and_then(|page| page.rows.iter().find(|setting| setting.key == *key))
                .map_or_else(String::new, |setting| room_value(setting.value.as_ref())),
            ControlKey::Fixed(page, key) => self.row_value(*page, key).0,
            ControlKey::Misc(key, _) => self
                .misc_read
                .as_ref()
                .and_then(|read| match &read.data {
                    Ok(MiscData::Editable(page)) => page
                        .groups
                        .iter()
                        .flat_map(|group| &group.rows)
                        .find(|row| row.key == *key)
                        .map(|row| row.value.clone()),
                    _ => None,
                })
                .unwrap_or_default(),
        }
    }

    /// A boolean row: the switch writes the same `true`/`false` text the toggle did.
    fn switch_row(&self, target: &ControlKey, value: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let on = value == "true";
        let entity = cx.entity().downgrade();
        let target = target.clone();
        settings_controls::switch_control(
            &theme,
            SharedString::from(format!("switch-{}", target.key())),
            on,
            move |SwitchEvent::Toggled, _, cx| {
                let _ = entity.update(cx, |this, cx| {
                    this.save_control(&target, Value::Bool(!on), cx);
                });
            },
        )
        .into_any_element()
    }

    /// The choices roomia knows for a text setting, when it has a chooser.
    fn chooser_choices(&self, page: Page, key: &str) -> Option<Vec<Choice>> {
        let agent = settings_view::model_agent_key(key)
            .map(|agent| self.control_value(&ControlKey::Fixed(page, agent)))
            .unwrap_or_default();
        let app_leader = if page == Page::Room {
            self.settings.posture.leader.as_str()
        } else {
            ""
        };
        if page == Page::Room && key == "leader.view" {
            return Some(settings_view::room_leader_view_choices());
        }
        settings_view::chooser(&self.known, key, &agent, app_leader)
    }

    /// A row with choices (fixed words, the theme file, or what roomia knows): the dropdown with
    /// an Other entry. Other's text types and saves like the row's plain text field.
    fn dropdown_row(
        &self,
        target: &ControlKey,
        row: Row,
        value: &str,
        choices: Vec<Choice>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let key = target.key().to_owned();
        let choices = settings_view::with_unset(&row, value, choices);
        let mut state = DropdownOtherState::new(value, &choices);
        let editing = self
            .view
            .editing
            .as_ref()
            .is_some_and(|(editing, _)| *editing == key);
        if editing {
            // Other picked with its text open: show the typed text in the box.
            state.choose_other();
            if let Some((_, input)) = &self.view.editing {
                state.edit_text(&input.text());
            }
        }
        let open = self.dropdown.open() == Some(target.card());
        let card = target.card();
        let entity = cx.entity().downgrade();
        let typed_target = target.clone();
        let target = target.clone();
        let saved = value.to_owned();
        let event_key = key.clone();
        let on_event = move |event: DropdownEvent, window: &mut Window, cx: &mut gpui::App| {
            // What Other's box shows for the saved value, for when its text opens.
            let other_text = || {
                let mut probe = DropdownOtherState::new(&saved, &choices);
                probe.choose_other();
                probe.value().to_owned()
            };
            match event {
                DropdownEvent::ToggleMenu => {
                    let _ =
                        entity.update(cx, |this, cx| this.toggle_dropdown(card, true, window, cx));
                }
                DropdownEvent::Picked(picked) => {
                    let _ = entity.update(cx, |this, cx| {
                        this.close_dropdown(cx);
                        if this
                            .view
                            .editing
                            .as_ref()
                            .is_some_and(|(editing, _)| *editing == event_key)
                        {
                            this.view.editing = None;
                        }
                        this.save_control(&target, Value::Text(picked), cx);
                    });
                }
                DropdownEvent::PickedOther | DropdownEvent::FocusText => {
                    let _ = entity.update(cx, |this, cx| {
                        this.close_dropdown(cx);
                        if this
                            .view
                            .editing
                            .as_ref()
                            .is_none_or(|(editing, _)| *editing != event_key)
                        {
                            this.view.editing =
                                Some((event_key.clone(), LineInput::new(&other_text())));
                        }
                        this.settings_input_focus.focus(window, cx);
                        cx.notify();
                    });
                }
            }
        };
        let dropdown =
            settings_controls::dropdown_other(&theme, &key, &state, open, editing, on_event);
        div()
            .id(SharedString::from(format!("dropdown-{key}")))
            .when(editing, |el| el.track_focus(&self.settings_input_focus))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                this.settings_input_key(&typed_target, row, event, cx)
            }))
            .child(dropdown)
            .into_any_element()
    }

    /// A list row with a closed set of values: one checkbox per choice, unknown saved values kept
    /// as extra rows. Toggling saves the whole list at once.
    fn checkbox_row(
        &self,
        target: &ControlKey,
        row: Row,
        value: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let key = target.key().to_owned();
        let choices = settings_view::row_choices(&row);
        let state = CheckboxState::new(&settings_view::list_items(value), &choices);
        let expanded = self.view.expanded.get(&key).copied().unwrap_or(true);
        let entity = cx.entity().downgrade();
        let on_header = {
            let entity = entity.clone();
            let key = key.clone();
            move |GroupEvent::Toggled, _: &mut Window, cx: &mut gpui::App| {
                let _ = entity.update(cx, |this, cx| {
                    let open = this.view.expanded.entry(key.clone()).or_insert(true);
                    *open = !*open;
                    cx.notify();
                });
            }
        };
        let on_event = {
            let entity = entity.clone();
            let target = target.clone();
            move |event: CheckboxEvent, _: &mut Window, cx: &mut gpui::App| {
                let CheckboxEvent::Toggled(index) = event;
                let _ = entity.update(cx, |this, cx| {
                    let value = this.control_value(&target);
                    let mut state =
                        CheckboxState::new(&settings_view::list_items(&value), &choices);
                    let Some(value) = state.rows().get(index).map(|row| row.value.clone()) else {
                        return;
                    };
                    state.toggle(&value);
                    this.save_control(&target, Value::List(state.values()), cx);
                });
            }
        };
        settings_controls::checkbox_group(
            &theme, &key, row.label, &state, expanded, on_header, on_event,
        )
        .into_any_element()
    }

    /// A free list row: the items in order, each removable and movable; the text field under it
    /// adds one item on Enter.
    fn ordered_row(
        &self,
        target: &ControlKey,
        row: Row,
        value: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let key = target.key().to_owned();
        let state = OrderedListState::new(&settings_view::list_items(value));
        let entity = cx.entity().downgrade();
        let event_target = target.clone();
        let on_event = move |event: OrderedListEvent, _: &mut Window, cx: &mut gpui::App| {
            let _ = entity.update(cx, |this, cx| {
                let value = this.control_value(&event_target);
                let mut state = OrderedListState::new(&settings_view::list_items(&value));
                match event {
                    OrderedListEvent::MovedUp(index) => state.move_up(index),
                    OrderedListEvent::MovedDown(index) => state.move_down(index),
                    OrderedListEvent::Removed(index) => state.remove(index),
                    OrderedListEvent::Focused(_) => return,
                }
                this.save_control(&event_target, Value::List(state.items().to_vec()), cx);
            });
        };
        let list = settings_controls::ordered_list(&theme, &key, &state, None, on_event);
        let add = self.text_field(target, row, "", "", cx);
        div()
            .flex()
            .flex_col()
            .gap(px(theme.sizes.tiny))
            .child(list)
            .child(add)
            .into_any_element()
    }

    /// A size or duration row: the number field with its unit; the text box inside edits the
    /// shown number and Enter saves it, like the plain field did.
    fn number_row(
        &self,
        target: &ControlKey,
        row: Row,
        value: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let key = target.key().to_owned();
        let Some(state) = settings_view::number_state(&row, value) else {
            return self.text_field(target, row, value, value, cx);
        };
        let editing = self
            .view
            .editing
            .as_ref()
            .is_some_and(|(editing, _)| *editing == key);
        let can_decrement = number_step(&state, false).is_some();
        let can_increment = number_step(&state, true).is_some();
        let seed = state.display_value().to_string();
        let entity = cx.entity().downgrade();
        let event_key = key.clone();
        let event_target = target.clone();
        let target = target.clone();
        let on_event =
            move |event: NumberEvent, window: &mut Window, cx: &mut gpui::App| match event {
                NumberEvent::Decrement | NumberEvent::Increment => {
                    let up = matches!(event, NumberEvent::Increment);
                    let _ = entity.update(cx, |this, cx| {
                        let value = this.control_value(&event_target);
                        if let Some(state) = settings_view::number_state(&row, &value)
                            && let Some(stored) = number_step(&state, up)
                        {
                            this.save_control(&event_target, Value::Whole(stored), cx);
                        }
                    });
                }
                NumberEvent::FocusText => {
                    let _ = entity.update(cx, |this, cx| {
                        if this
                            .view
                            .editing
                            .as_ref()
                            .is_none_or(|(editing, _)| *editing != event_key)
                        {
                            this.view.editing = Some((event_key.clone(), LineInput::new(&seed)));
                        }
                        this.settings_input_focus.focus(window, cx);
                        cx.notify();
                    });
                }
            };
        let field = settings_controls::number_field(
            &theme,
            &key,
            &state,
            editing,
            can_decrement,
            can_increment,
            on_event,
        );
        div()
            .id(SharedString::from(format!("number-{key}")))
            .when(editing, |el| el.track_focus(&self.settings_input_focus))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                this.settings_input_key(&target, row, event, cx)
            }))
            .child(field)
            .into_any_element()
    }

    /// A dropdown's button: the value shown, faint when it is a placeholder, and an arrow.
    pub(super) fn menu_trigger(
        &self,
        id: impl Into<ElementId>,
        text: SharedString,
        placeholder: bool,
        open: bool,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .id(id)
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if open { c.accent } else { c.line }))
            .cursor_pointer()
            .hover(|style| style.bg(hsla(c.hover)))
            .text_size(px(s.text_label))
            .child(
                div()
                    .flex_1()
                    .when(placeholder, |el| el.text_color(hsla(c.faint)))
                    .child(text),
            )
            .child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(if open { "▴" } else { "▾" }),
            )
    }

    pub(super) fn choice_control<'a>(
        &self,
        target: &ControlKey,
        shown: &str,
        current: &str,
        choices: impl Iterator<Item = (&'a str, &'a str)>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = target.key();
        let card = target.card();
        let open = self.dropdown.open() == Some(card);
        let id = SharedString::from(format!("choice-{key}"));
        let trigger = self
            .menu_trigger(
                id,
                shown.to_owned().into(),
                matches!(shown, "default" | "no default") && current.is_empty(),
                open,
            )
            .on_click(
                cx.listener(move |this, _, window, cx| {
                    this.toggle_dropdown(card, true, window, cx)
                }),
            );
        div()
            .relative()
            .child(trigger)
            .when(open, |control| {
                control.child(
                    deferred(self.choice_menu(target, choices, current, cx)).with_priority(1),
                )
            })
            .into_any_element()
    }

    fn choice_menu<'a>(
        &self,
        target: &ControlKey,
        choices: impl Iterator<Item = (&'a str, &'a str)>,
        current: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let key = target.key();
        menu_card(
            &self.theme,
            SharedString::from(format!("choice-menu-{key}")),
        )
        .children(choices.enumerate().map(|(index, (label, value))| {
            let chosen = value == current;
            let value = value.to_owned();
            let target = target.clone();
            div()
                .id(ElementId::NamedInteger(
                    SharedString::from(format!("choice-{key}")),
                    index as u64,
                ))
                .px(px(s.pad))
                .py(px(s.tiny))
                .text_size(px(s.text_label))
                .cursor_pointer()
                .when(chosen, |el| el.font_weight(FontWeight::SEMIBOLD))
                .hover(|style| style.bg(hsla(c.hover)))
                .child(label.to_owned())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.close_dropdown(cx);
                    if !chosen {
                        this.save_control(&target, Value::Text(value.clone()), cx);
                    }
                }))
        }))
        .into_any_element()
    }
}

/// The stored value one shown-unit step from `state`, when it stays in range.
fn number_step(state: &NumberState, up: bool) -> Option<u64> {
    let current = state.display_value();
    let next = if up {
        current.checked_add(1)?
    } else {
        current.checked_sub(1)?
    };
    let mut probe = state.clone();
    probe.parse(&next.to_string()).ok()
}

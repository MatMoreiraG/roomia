use super::*;

impl SettingsWindow {
    pub(super) fn settings_input_key(
        &mut self,
        target: &ControlKey,
        row: Row,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) {
        let Some((key, input)) = &mut self.view.editing else {
            return;
        };
        if key.as_str() != target.key() {
            return;
        }
        let keystroke = &event.keystroke;
        let typed = line_input::typed(
            keystroke.key_char.as_deref(),
            keystroke.modifiers.control,
            keystroke.modifiers.platform,
        );
        match input.key(&keystroke.key, typed) {
            Outcome::Edited => {}
            Outcome::Cancel => self.view.editing = None,
            Outcome::Submit => {
                let Some(text) = self.view.submit() else {
                    // Another save is running; the text stays in the open input for a retry.
                    cx.stop_propagation();
                    cx.notify();
                    return;
                };
                if target.key() == SAVE_AS {
                    let name = text.trim().to_owned();
                    if !name.is_empty() {
                        self.run_room_action(RoomAction::SaveAs(name), false, cx);
                    }
                } else if let ControlKey::Misc(key, _) = target
                    && self.misc_tab == MiscTab::Budgets
                {
                    // Cap and ask are saved as a pair with the window's Save button.
                    self.draft_budget_field(key, text.trim().to_owned());
                } else if settings_view::row_control(&row) == Control::OrderedList {
                    // One new item for an ordered list; a blank or repeated one changes nothing.
                    let value = self.control_value(target);
                    let mut state = OrderedListState::new(&settings_view::list_items(&value));
                    let before = state.items().to_vec();
                    state.push(&text);
                    if state.items() != before.as_slice() {
                        self.save_control(target, Value::List(state.items().to_vec()), cx);
                    }
                } else if let Some(mut state) =
                    settings_view::number_state(&row, &self.control_value(target))
                {
                    match state.parse(&text) {
                        Ok(stored) => self.save_control(target, Value::Whole(stored), cx),
                        Err(problem) => {
                            let key = target.key();
                            self.view.status = Some(Status::Problem(format!("{key}: {problem}")));
                        }
                    }
                } else if let ControlKey::Misc(key, _) = target {
                    match MiscAction::from_text(self.misc_tab, key, row, &text) {
                        Ok(action) => self.run_misc_action(action, false, cx),
                        Err(problem) => {
                            self.misc_error = Some((key.clone(), format!("{problem:#}")))
                        }
                    }
                } else {
                    match Value::parse(row.kind, &text) {
                        Ok(value) => self.save_control(target, value, cx),
                        Err(problem) => {
                            let key = target.key();
                            self.view.status = Some(Status::Problem(format!("{key}: {problem}")));
                        }
                    }
                }
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn save_control(
        &mut self,
        target: &ControlKey,
        value: Value,
        cx: &mut Context<Self>,
    ) {
        // An empty text is the default: the key goes. The Room page's change does that itself.
        let empty = matches!(&value, Value::Text(text) if text.is_empty());
        match target {
            ControlKey::Fixed(page, key) => {
                let change = if empty && *page != Page::Room {
                    Change::Reset
                } else {
                    Change::Set(value)
                };
                self.save_setting(*page, key, change, false, cx);
            }
            ControlKey::Misc(key, _) => self.run_misc_action(
                MiscAction {
                    key: key.clone(),
                    value: (!empty).then(|| value.to_toml_value()),
                },
                false,
                cx,
            ),
        }
    }

    /// Saves one change off the UI thread. `keep_mine` reads the file again first, so the change
    /// lands on top of an edit made on disk.
    pub(super) fn save_setting(
        &mut self,
        page: Page,
        key: &'static str,
        change: Change,
        keep_mine: bool,
        cx: &mut Context<Self>,
    ) {
        if self.view.busy {
            return;
        }
        let label = settings_view::find_row(page, key).map_or(key, |row| row.label);
        // Both `theme_file` and `render.gpu` are settings.json keys shown on another page, so
        // their saves go through the General page's settings.json path.
        let source = if key == THEME_FILE_KEY || key == settings_view::GPU_KEY {
            Page::General
        } else {
            page
        };
        let edit_path = self.theme_path.clone();
        let task = match source {
            Page::General => {
                let file = match (&self.settings_file, &self.settings_path) {
                    (Some(file), _) if !keep_mine => Ok(file.clone()),
                    (_, Some(path)) => Err(path.clone()),
                    _ => {
                        self.view.status =
                            Some(Status::Problem(words::no_config_folder_settings().into()));
                        cx.notify();
                        return;
                    }
                };
                let change = change.clone();
                cx.background_executor().spawn(async move {
                    let file = match file {
                        Ok(file) => Ok(file),
                        Err(path) => SettingsFile::load(&path)
                            .map_err(|error| SaveError::Invalid(format!("{error:#}"))),
                    };
                    Saved::General(file.and_then(|mut file| {
                        match change {
                            Change::Set(value) => file.set(key, value.to_json()),
                            Change::Reset => file.unset(key),
                        }
                        .map(|()| file)
                    }))
                })
            }
            Page::Appearance => {
                if !self.theme_overridden && self.theme_choice != self.settings.theme_file {
                    return;
                }
                let Some(path) = self.theme_path.clone() else {
                    self.view.status =
                        Some(Status::Problem(words::no_config_folder_theme().into()));
                    cx.notify();
                    return;
                };
                let file = self.appearance_file.clone().filter(|_| !keep_mine);
                let change = change.clone();
                cx.background_executor().spawn(async move {
                    let file = match file {
                        Some(file) => Ok(file),
                        None => TomlFile::load(&path)
                            .map_err(|error| SaveError::Invalid(format!("{error:#}"))),
                    };
                    let check = |text: &str| Theme::parse(text).map(drop);
                    Saved::Appearance(file.and_then(|mut file| {
                        match (key, change) {
                            // The Agent icons row is the same style on every agent's key.
                            (ICONS_KEY, Change::Set(Value::Text(style))) => {
                                settings_view::write_icons(&mut file, Some(&style), check)
                            }
                            (ICONS_KEY, Change::Set(_)) => {
                                Err(SaveError::Invalid(words::agent_icons_invalid().to_owned()))
                            }
                            (ICONS_KEY, Change::Reset) => {
                                settings_view::write_icons(&mut file, None, check)
                            }
                            (_, Change::Set(value)) => file.set(key, value.to_toml(), check),
                            (_, Change::Reset) => file.unset(key, check),
                        }
                        .map(|()| file)
                    }))
                })
            }
            Page::Performance => {
                let Some(path) = self.hardware_path.clone() else {
                    self.view.status =
                        Some(Status::Problem(words::no_config_folder_hardware().into()));
                    cx.notify();
                    return;
                };
                let file = self.hardware_file.clone().filter(|_| !keep_mine);
                let change = change.clone();
                cx.background_executor().spawn(async move {
                    let file = match file {
                        Some(file) => Ok(file),
                        None => TomlFile::load(&path)
                            .map_err(|error| SaveError::Invalid(format!("{error:#}"))),
                    };
                    let check = roomia_core::settings::check_hardware_text;
                    Saved::Performance(file.and_then(|mut file| {
                        match change {
                            Change::Set(value) => file.set(key, value.to_toml(), check),
                            Change::Reset => file.unset(key, check),
                        }
                        .map(|()| file)
                    }))
                })
            }
            Page::Room => {
                let action = match change {
                    Change::Set(value) => RoomAction::Set(key, value.to_toml_value()),
                    Change::Reset => RoomAction::Reset(key.to_owned()),
                };
                self.run_room_action(action, keep_mine, cx);
                return;
            }
            Page::Models | Page::Misc | Page::About => return,
        };
        self.view.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let saved = task.await;
            let _ = this.update(cx, |app, cx| {
                let result = match saved {
                    Saved::General(Ok(file)) => {
                        app.apply_settings(Ok(file));
                        Ok(())
                    }
                    Saved::Appearance(Ok(file)) => {
                        if app.theme_path.as_deref() == Some(file.path()) {
                            app.appearance_file = Some(file);
                        }
                        app.file_poll_wake.request();
                        Ok(())
                    }
                    Saved::Performance(Ok(file)) => {
                        app.apply_hardware(crate::state::hardware::parse(file.text()));
                        app.hardware_file = Some(file);
                        Ok(())
                    }
                    Saved::General(Err(error))
                    | Saved::Appearance(Err(error))
                    | Saved::Performance(Err(error)) => Err(error),
                };
                app.view.busy = false;
                if app.view.page == page
                    && (source != Page::Appearance || app.theme_path == edit_path)
                {
                    app.view.status = Some(match result {
                        Ok(()) => Status::Saved(label),
                        Err(SaveError::ChangedOnDisk) => Status::Conflict { page, key, change },
                        Err(error) => Status::Problem(format!("{label}: {error}")),
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// "Keep mine" after a conflict: read the file again and save the waiting change on top.
    pub(super) fn keep_mine(&mut self, cx: &mut Context<Self>) {
        match self.view.status.clone() {
            Some(Status::Conflict { page, key, change }) => {
                self.save_setting(page, key, change, true, cx)
            }
            Some(Status::RoomConflict(action)) => self.run_room_action(action, true, cx),
            Some(Status::MiscConflict(action)) => self.run_misc_action(action, true, cx),
            Some(Status::ModelsConflict(action)) => self.run_model_action(action, true, cx),
            _ => {}
        }
    }

    /// Reads the page's file again now, dropping a waiting change.
    pub(super) fn reload_page(&mut self, page: Page, cx: &mut Context<Self>) {
        if page == Page::About {
            return;
        }
        if page == Page::Misc {
            if !self.view.busy {
                self.read_misc(true, cx);
                cx.notify();
            }
            return;
        }
        if page == Page::Room {
            self.read_room_page(true, cx);
            return;
        }
        if page == Page::Models {
            self.read_models_page(true, cx);
            return;
        }
        if page == Page::Appearance {
            self.refresh_theme_files(cx);
            self.file_poll_wake.request();
            self.view.status = Some(Status::Reloaded);
            cx.notify();
            return;
        }
        let Some(path) = self.page_path(page) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_executor()
                .spawn(async move {
                    match page {
                        Page::General => Reread::General(
                            SettingsFile::load(&path).map_err(|error| format!("{error:#}")),
                        ),
                        Page::Performance => Reread::Performance(
                            TomlFile::load(&path).ok(),
                            crate::state::hardware::load(&path),
                        ),
                        Page::Appearance | Page::Room | Page::Models | Page::Misc | Page::About => {
                            unreachable!("handled above")
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                match read {
                    Reread::General(settings) => app.apply_settings(settings),
                    Reread::Performance(file, config) => {
                        app.hardware_file = file;
                        app.apply_hardware(config);
                    }
                }
                if app.view.page == page {
                    app.view.status = Some(Status::Reloaded);
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// A file read again on Reload.
#[allow(clippy::large_enum_variant)]
enum Reread {
    General(Result<SettingsFile, String>),
    Performance(Option<TomlFile>, HardwareConfig),
}

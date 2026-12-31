use super::*;

impl SettingsWindow {
    /// Reads what the choosers offer, off the UI thread.
    pub(super) fn read_known(&self, cx: &mut Context<Self>) {
        let selected = self.room.clone();
        let settings = (*self.settings).clone();
        cx.spawn(async move |this, cx| {
            let wanted = selected.clone();
            let known = cx
                .background_executor()
                .spawn(async move {
                    let room = selected.as_deref().map(room_folder);
                    Known::read(room.as_deref(), &settings)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.room == wanted {
                    let rooms = std::mem::take(&mut app.known.rooms);
                    app.known = Known { rooms, ..known };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Reads the hidden rooms once the window exists, after the update that opened it ends.
    pub(super) fn load_hidden_rooms(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            this.update(cx, |settings, cx| {
                if let Some(main) = settings.main.upgrade() {
                    settings.hidden_rooms = main.read(cx).hidden_room_labels();
                    settings.known.rooms = main.read(cx).known_room_folders();
                    cx.notify();
                }
            })
            .ok();
        })
    }

    /// Checks settings.json every `poll.files_ms` so saves use a fresh snapshot.
    pub(super) fn watch_files(mut settings: SettingsSource, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let (back, read) = cx
                    .background_executor()
                    .spawn(async move {
                        let read = settings.poll();
                        (settings, read)
                    })
                    .await;
                settings = back;
                let alive = this.update(cx, |app, cx| {
                    if let Some(read) = read {
                        app.apply_settings(read);
                        cx.notify();
                    }
                    (ms(app.settings.poll.files_ms), app.presence.clone())
                });
                let Ok((every, presence)) = alive else {
                    break;
                };
                presence.beat(every, cx.background_executor()).await;
            }
        })
    }

    /// Checks hardware.toml every `poll.files_ms` and applies a change; parsing is lenient, so
    /// a bad file reloads as defaults plus warnings instead of an error.
    pub(super) fn watch_hardware(path: Option<PathBuf>, cx: &mut Context<Self>) -> Task<()> {
        let mut source = HardwareSource::new(path);
        cx.spawn(async move |this, cx| {
            loop {
                let (back, read) = cx
                    .background_executor()
                    .spawn(async move {
                        let read = source.poll();
                        (source, read)
                    })
                    .await;
                source = back;
                let file = source.path().map(Path::to_owned);
                let alive = this.update(cx, |app, cx| {
                    if let Some(config) = read {
                        app.hardware_file =
                            file.as_deref().and_then(|path| TomlFile::load(path).ok());
                        app.apply_hardware(config);
                        cx.notify();
                    }
                    (ms(app.settings.poll.files_ms), app.presence.clone())
                });
                let Ok((every, presence)) = alive else {
                    break;
                };
                presence.beat(every, cx.background_executor()).await;
            }
        })
    }

    /// A new read of hardware.toml; its warnings show on the Performance page.
    pub(super) fn apply_hardware(&mut self, config: HardwareConfig) {
        if config != self.hardware {
            self.hardware = config;
        }
    }

    /// While the Room page is shown, checks the room's files every `poll.files_ms` and reads the
    /// page again when they changed on disk, by hand or by the leader.
    pub(super) fn watch_room(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(((watched, every), presence)) = this.update(cx, |app, _| {
                    (app.room_to_watch(), app.presence.clone())
                }) else {
                    break;
                };
                if let Some((selected, seen)) = watched {
                    let wanted = selected.clone();
                    let read = cx
                        .background_executor()
                        .spawn(async move {
                            let room = room_folder(&selected);
                            let fresh = Seen::read(&room).ok();
                            if fresh.is_some() && fresh == seen {
                                return None;
                            }
                            Some(RoomPage::read(&room, false))
                        })
                        .await;
                    if let Some(read) = read {
                        let _ = this.update(cx, |app, cx| app.watched_read(&wanted, read, cx));
                    }
                }
                presence.beat(every, cx.background_executor()).await;
            }
        })
    }

    pub(super) fn watch_misc(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok((target, every, presence)) = this.update(cx, |app, _| {
                    let target = app
                        .can_read_misc()
                        .then(|| app.misc_read.clone().map(|read| (app.misc_source(), read)))
                        .flatten();
                    (
                        target,
                        ms(app.settings.poll.files_ms),
                        app.presence.clone(),
                    )
                }) else {
                    break;
                };
                if let Some((source, current)) = target {
                    let wanted = source.clone();
                    let before = current.clone();
                    let read = cx
                        .background_executor()
                        .spawn(async move {
                            current.changed(source.tab).then(|| Arc::new(source.read()))
                        })
                        .await;
                    if let Some(read) = read {
                        let _ = this.update(cx, |app, cx| {
                            let same_read = app
                                .misc_read
                                .as_ref()
                                .is_some_and(|now| Arc::ptr_eq(now, &before));
                            if same_read && app.can_read_misc() && app.misc_source() == wanted {
                                if read.data.is_err() {
                                    app.view.status = None;
                                }
                                app.misc_read = Some(read);
                                cx.notify();
                            }
                        });
                    }
                }
                presence.beat(every, cx.background_executor()).await;
            }
        })
    }

    pub(super) fn misc_source(&self) -> MiscSource {
        let room = match self.misc_tab {
            MiscTab::Budgets | MiscTab::Routing => self.room.clone(),
            MiscTab::Names | MiscTab::Trust | MiscTab::Debug => None,
        };
        MiscSource {
            tab: self.misc_tab,
            room,
            theme: self.theme_path.clone(),
        }
    }

    fn can_read_misc(&self) -> bool {
        self.view.page == Page::Misc
            && !self.view.busy
            && self.view.editing.is_none()
            && self.dropdown.open().is_none()
            && !matches!(self.view.status, Some(Status::MiscConflict(_)))
    }

    pub(super) fn read_misc(&mut self, reloaded: bool, cx: &mut Context<Self>) {
        self.misc_read_id += 1;
        self.misc_read = None;
        self.misc_error = None;
        self.view.editing = None;
        self.view.status = None;
        self.dropdown.close();
        let source = self.misc_source();
        let read_id = self.misc_read_id;
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_executor()
                .spawn(async move { Arc::new(source.read()) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.view.page == Page::Misc && app.misc_read_id == read_id {
                    if reloaded && read.data.is_ok() {
                        app.view.status = Some(Status::Reloaded);
                    }
                    app.misc_read = Some(read);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// What the room watcher checks now, and when to check again: the selected room and its
    /// files as the page read them, while the Room page is shown and nothing is saving.
    fn room_to_watch(&self) -> (Option<(PathBuf, Option<Seen>)>, std::time::Duration) {
        let every = ms(self.settings.poll.files_ms);
        if self.view.page != Page::Room || self.view.busy {
            return (None, every);
        }
        let seen = match &self.room_page {
            Some(Ok(page)) => Some(page.seen.clone()),
            _ => None,
        };
        (self.room.clone().map(|room| (room, seen)), every)
    }

    /// A read the room watcher made, applied when its room is still the one shown and nothing
    /// is saving.
    fn watched_read(
        &mut self,
        room: &Path,
        read: Result<RoomPage, String>,
        cx: &mut Context<Self>,
    ) {
        if self.room.as_deref() != Some(room) || self.view.busy {
            return;
        }
        if self.room_page.as_ref() != Some(&read) {
            self.room_page = Some(read);
            cx.notify();
        }
    }

    /// The room selected in the main window, for the Room page. Another room drops the page
    /// shown, and reads the new one when the Room page is open.
    pub fn show_room(&mut self, room: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.room == room {
            return;
        }
        let misc = self.misc_source();
        self.room = room;
        self.room_page = None;
        self.room_filter = LineInput::new("");
        self.models_ui.pin_state = None;
        self.read_known(cx);
        if self.view.page == Page::Room {
            self.view.editing = None;
            self.view.status = None;
            self.view.switch_to = None;
            self.read_room_page(false, cx);
        }
        if self.view.page == Page::Misc && misc != self.misc_source() {
            self.read_misc(false, cx);
        }
        if self.view.page == Page::Models {
            self.read_models_page(false, cx);
        }
        cx.notify();
    }

    /// Reads the Room page off the UI thread; `reloaded` says so in the status line.
    pub(super) fn read_room_page(&mut self, reloaded: bool, cx: &mut Context<Self>) {
        let Some(selected) = self.room.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let wanted = selected.clone();
            let read = cx
                .background_executor()
                .spawn(async move {
                    let room = room_folder(&selected);
                    RoomPage::read(&room, false)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.room.as_ref() != Some(&wanted) {
                    return;
                }
                app.room_page = Some(read);
                if reloaded && app.view.page == Page::Room {
                    app.view.status = Some(Status::Reloaded);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(in crate::views) fn sync_theme(
        &mut self,
        app: &RoomiaApp,
        file: Option<TomlFile>,
        cx: &mut Context<Self>,
    ) {
        if self.theme_path != app.theme_path && self.view.page == Page::Appearance {
            self.view.editing = None;
            if matches!(self.view.status, Some(Status::Conflict { key, .. }) if key != THEME_FILE_KEY)
            {
                self.view.status = None;
            }
            self.dropdown.close();
        }
        self.theme = app.theme.clone();
        self.theme_note = app.theme_note.clone();
        self.fonts = app.fonts.clone();
        self.theme_path.clone_from(&app.theme_path);
        self.theme_choice.clone_from(&app.settings.theme_file);
        self.appearance_file = file;
        cx.notify();
    }

    pub(super) fn refresh_theme_files(&mut self, cx: &mut Context<Self>) {
        let default = theme::default_path();
        cx.spawn(async move |this, cx| {
            let files = cx
                .background_executor()
                .spawn(async move { default.as_deref().map_or_else(Vec::new, theme::theme_files) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.theme_files = files;
                cx.notify();
            });
        })
        .detach();
    }

    /// A new read of settings.json. A bad file keeps the settings in use and shows why.
    pub(in crate::views) fn apply_settings(&mut self, read: Result<SettingsFile, String>) {
        let file = match read {
            Ok(file) => file,
            Err(problem) => {
                if self.settings_problem.as_ref() != Some(&problem) {
                    eprintln!("settings: {problem}");
                }
                self.settings_problem = Some(problem);
                self.settings_file = None;
                return;
            }
        };
        self.settings_problem = None;
        let new = file.settings().clone();
        self.settings_file = Some(file);
        if !self.theme_overridden && new.theme_file != self.settings.theme_file {
            self.file_poll_wake.request();
        }
        if new != *self.settings {
            self.settings = Arc::new(new);
        }
    }
}

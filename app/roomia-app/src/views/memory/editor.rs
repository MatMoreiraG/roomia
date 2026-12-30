use super::*;

impl RoomiaApp {
    pub(super) fn memory_editor_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let Some(editor) = self.memory.editor.as_ref() else {
            return div().flex_1().into_any_element();
        };
        let editor_path = editor.path.clone();
        let text = editor.text.clone();
        let save_label = if self.memory.saving {
            words::saving()
        } else {
            words::save()
        };
        let head = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line))
            .child(
                div()
                    .flex_1()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(editor_path.clone()),
            )
            .child(
                button(&theme, "memory-save", save_label, true)
                    .on_click(cx.listener(move |this, _, _, cx| this.save_memory_note(cx))),
            )
            .child(
                button(&theme, "memory-cancel-edit", words::close(), false).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.memory_input = super::MemoryInput::None;
                        if let Some(relative) = this.memory.close_editor() {
                            this.discard_new_note(relative, cx);
                        }
                        cx.notify();
                    },
                )),
            );
        let text_area = div()
            .id("memory-editor")
            .track_focus(&self.memory_editor_focus)
            .flex_1()
            .min_h_0()
            .m(px(s.pad))
            .p(px(s.pad))
            .rounded(px(theme.radii.pane))
            .border_1()
            .border_color(hsla(c.line))
            .bg(hsla(c.sidebar))
            .text_size(px(s.text))
            .text_color(hsla(c.text))
            .child(text)
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.memory_input = super::MemoryInput::Editor;
                    this.memory_cursor = this
                        .memory
                        .editor
                        .as_ref()
                        .map_or(0, |editor| editor.text.chars().count());
                    this.memory_editor_focus.focus(window, cx);
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.memory_input_key(event, cx);
            }));
        let mut column = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(head)
            .child(text_area);
        if let Some(error) = &self.memory.error {
            column = column.child(
                div()
                    .flex_none()
                    .px(px(s.pad))
                    .pb(px(s.pad_small))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.bad))
                    .child(error.clone()),
            );
        }
        column.into_any_element()
    }

    pub(super) fn memory_input_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let typed = typed(
            keystroke.key_char.as_deref(),
            keystroke.modifiers.control,
            keystroke.modifiers.platform,
        );
        match self.memory_input {
            super::MemoryInput::Search => {
                if self.memory.about_focused && self.memory.view == MemoryView::Bulletin {
                    let mut chars: Vec<char> = self.memory.bulletin_filter.about.chars().collect();
                    edit_chars(&mut chars, &mut self.memory_cursor, &keystroke.key, typed);
                    self.memory.bulletin_filter.about = chars.into_iter().collect();
                } else {
                    let mut chars: Vec<char> = self.memory.search.chars().collect();
                    edit_chars(&mut chars, &mut self.memory_cursor, &keystroke.key, typed);
                    self.memory.search = chars.into_iter().collect();
                    self.memory_scroll = gpui::UniformListScrollHandle::new();
                }
                cx.notify();
            }
            super::MemoryInput::Finder
            | super::MemoryInput::GraphFinder
            | super::MemoryInput::Title => {}
            super::MemoryInput::Editor => {
                let Some(editor) = &mut self.memory.editor else {
                    return;
                };
                let mut chars: Vec<char> = editor.text.chars().collect();
                edit_chars(&mut chars, &mut self.memory_cursor, &keystroke.key, typed);
                editor.text = chars.into_iter().collect();
                cx.notify();
            }
            super::MemoryInput::None => {}
        }
    }

    /// The "New note" title field: Enter creates the note, Escape drops it.
    pub(super) fn memory_title_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let (before, after) = self.memory_title.split();
        let empty = before.is_empty() && after.is_empty();
        let focus = self.memory_title_focus.clone();
        let input = div()
            .id("memory-note-title")
            .track_focus(&self.memory_title_focus)
            .w_full()
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(c.accent))
            .overflow_hidden()
            .whitespace_nowrap()
            .cursor_text()
            .text_size(px(s.text))
            .text_color(hsla(c.text))
            .child(before)
            .child(div().w(px(1.)).h(px(s.text)).bg(hsla(c.accent_2)))
            .child(after)
            .when(empty, |el| {
                el.child(
                    div()
                        .text_color(hsla(c.faint))
                        .child(words::note_title_placeholder()),
                )
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, window, cx| {
                    focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.memory_title_key(event, cx);
            }));
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(480.))
                    .max_w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(input)
                    .child(
                        div()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.faint))
                            .child(words::note_title_hint()),
                    ),
            )
            .into_any_element()
    }

    fn memory_title_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        // Shortcuts pass through to the app.
        if keystroke.modifiers.control || keystroke.modifiers.platform {
            return;
        }
        let typed = typed(
            keystroke.key_char.as_deref(),
            keystroke.modifiers.control,
            keystroke.modifiers.platform,
        );
        match self.memory_title.key(&keystroke.key, typed) {
            Outcome::Edited => {}
            Outcome::Submit => {
                let title = self.memory_title.text();
                self.memory_title = LineInput::default();
                self.memory_input = super::MemoryInput::None;
                self.create_memory_note(title, cx);
            }
            Outcome::Cancel => {
                self.memory_title = LineInput::default();
                self.memory_input = super::MemoryInput::None;
                self.focus_pending = true;
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Removes the empty file "New note" made for a note closed without saving, then reads the
    /// vault again so it leaves the tree.
    fn discard_new_note(&mut self, relative: String, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(ToOwned::to_owned) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(
                    async move { crate::state::memory_read::discard_empty_note(&room, &relative) },
                )
                .await;
            let _ = this.update(cx, |app, cx| match result {
                Ok(true) => app.read_memory(cx),
                Ok(false) => {}
                Err(error) => {
                    app.memory.error = Some(error);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn create_memory_note(&mut self, title: String, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(ToOwned::to_owned) else {
            self.memory.error = Some(words::select_room_before_creating().into());
            cx.notify();
            return;
        };
        self.memory.saving = true;
        let title = title.trim().to_owned();
        let title = (!title.is_empty()).then_some(title);
        let read_room = room.clone();
        let read_title = title.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    crate::state::memory_read::create_user_note(&read_room, read_title.as_deref())
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.memory.saving = false;
                if app.shell.selected() != Some(room.as_path()) {
                    return;
                }
                match result {
                    Ok(path) => {
                        // A titled note opens on its heading; an empty title keeps a blank note.
                        let text = title
                            .as_ref()
                            .map_or_else(String::new, |title| format!("# {title}\n\n"));
                        app.memory.open_new_note(path, text);
                        app.memory_input = super::MemoryInput::Editor;
                        app.memory_cursor = app
                            .memory
                            .editor
                            .as_ref()
                            .map_or(0, |editor| editor.text.chars().count());
                        app.memory_editor_focus_pending = true;
                        app.read_memory(cx);
                    }
                    Err(error) => {
                        app.memory_input = super::MemoryInput::None;
                        app.memory.error = Some(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn save_memory_note(&mut self, cx: &mut Context<Self>) {
        let (Some(room), Some(editor)) = (
            self.shell.selected().map(Path::to_owned),
            self.memory.editor.clone(),
        ) else {
            return;
        };
        if self.memory.saving {
            return;
        }
        self.memory.saving = true;
        let read_room = room.clone();
        cx.spawn(async move |this, cx| {
            let path = editor.path.clone();
            let content = editor.text.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    crate::state::memory_read::save_user_note(&read_room, &path, &content)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.shell.selected() != Some(room.as_path()) {
                    return;
                }
                app.memory.finish_save(result);
                if app.memory.error.is_none() {
                    app.memory.editor = None;
                    app.memory_input = super::MemoryInput::None;
                    app.read_memory(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

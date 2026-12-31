use super::*;
use roomia_core::{
    room::Room,
    vault::{NoteActor, NoteChange, Vault},
};
use roomia_i18n::t;

#[derive(Clone, Copy)]
pub(super) enum NoteAction {
    MarkWrong,
    MarkOutdated,
    Copy,
}

impl NoteAction {
    pub(super) fn available(self, path: &str, writer: Option<&str>) -> bool {
        match self {
            Self::MarkWrong | Self::MarkOutdated => can_comment(path, writer),
            // A root-level name is a basename search in core, which can match a different note.
            Self::Copy => {
                path.ends_with(".md")
                    && !is_wiki(path)
                    && path
                        .split_once('/')
                        .is_some_and(|(folder, _)| folder != "log" && !folder.starts_with('.'))
            }
        }
    }

    fn apply(self, vault: &Vault, path: &str) -> anyhow::Result<String> {
        let vault_gone = || t("memory_read.vault_gone", "The room vault no longer exists.");
        anyhow::ensure!(vault.exists(), "{}", vault_gone());
        let status = match self {
            Self::MarkWrong => "wrong",
            Self::MarkOutdated => "outdated",
            Self::Copy => {
                anyhow::ensure!(
                    self.available(path, None),
                    "{}",
                    words::action_unavailable()
                );
                let copy = vault
                    .copy_note(NoteActor::User, path, None)?
                    .ok_or_else(|| anyhow::anyhow!(vault_gone()))?;
                let relative = copy.strip_prefix(vault.root())?;
                return Ok(t("memory.note_copied", "Copied to {path}.")
                    .replace("{path}", &relative.display().to_string()));
            }
        };
        vault.change_note(
            NoteActor::User,
            path,
            NoteChange::Mark {
                status: status.into(),
                reason: None,
            },
        )?;
        Ok(t("memory.note_marked", "Note marked.").into())
    }
}

impl RoomiaApp {
    pub(super) fn run_memory_note_action(
        &mut self,
        action: NoteAction,
        path: &str,
        cx: &mut Context<Self>,
    ) {
        if self.memory.saving || self.memory.selected_path() != Some(path) {
            return;
        }
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        self.memory.saving = true;
        self.memory.error = None;
        let source = path.to_owned();
        let action_room = room.clone();
        cx.spawn(async move |this, cx| {
            let path = source.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let room = Room::open(&action_room)?;
                    let vault = Vault::at(room.path(), &room.workspace());
                    action.apply(&vault, &path)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.shell.selected() != Some(room.as_path()) {
                    return;
                }
                app.memory.saving = false;
                match result {
                    Ok(message) => {
                        app.read_memory(cx);
                        app.show_toast(message, cx);
                    }
                    Err(error) if app.memory.selected_path() == Some(source.as_str()) => {
                        app.memory.error = Some(
                            t(
                                "memory.note_action_failed",
                                "Could not complete the note action: {error}",
                            )
                            .replace("{error}", &format!("{error:#}")),
                        );
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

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
        if self.memory.saving {
            return;
        }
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
                if app.shell.selected() != Some(room.as_path()) {
                    return;
                }
                app.memory.saving = false;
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

#[cfg(test)]
mod note_action_tests {
    use super::*;
    use roomia_core::vault::note::Note;
    use std::fs;

    #[test]
    fn actions_follow_the_source_note_type() {
        for action in [NoteAction::MarkWrong, NoteAction::MarkOutdated] {
            assert!(action.available("knowledge/notes/source.md", Some("codex")));
            assert!(!action.available("knowledge/source.md", Some("roomia")));
            assert!(!action.available("knowledge/source.md", None));
            assert!(!action.available("user/source.md", None));
            assert!(!action.available("sessions/source.md", Some("codex")));
        }
        let copy = NoteAction::Copy;
        assert!(copy.available("knowledge/source.md", Some("roomia")));
        assert!(copy.available("user/source.md", None));
        assert!(copy.available("sessions/source.md", Some("codex")));
        assert!(!copy.available("log/source.md", Some("codex")));
        assert!(!copy.available("wiki/source.md", Some("roomia")));
        assert!(!copy.available(".trash/source.md", Some("codex")));
        assert!(!copy.available("source.md", None));
    }

    #[test]
    fn actions_persist_against_the_full_vault_path() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let room = temp.path().join(".roomia");
        let vault = Vault::at(&room, temp.path());
        let path = "knowledge/source.md";
        let source = vault.root().join(path);
        let other = vault.root().join("decisions/source.md");
        let original = "---\nwriter: codex\n---\nOriginal prose\n";
        for file in [&source, &other] {
            fs::create_dir_all(file.parent().unwrap())?;
            fs::write(file, original)?;
        }
        let vault = Vault::init(&room, temp.path())?;

        for (action, status) in [
            (NoteAction::MarkWrong, "wrong"),
            (NoteAction::MarkOutdated, "outdated"),
        ] {
            action.apply(&vault, path)?;
            let marked = Note::parse(&fs::read_to_string(&source)?);
            assert_eq!(marked.status(), Some(status));
            assert!(marked.body.contains(&format!("user: marked {status}")));
        }
        let marked = fs::read_to_string(&source)?;
        assert_eq!(fs::read_to_string(other)?, original);

        NoteAction::Copy.apply(&vault, path)?;
        let copy = Note::parse(&fs::read_to_string(
            vault.root().join("user/source-copy.md"),
        )?);
        assert!(copy.belongs_to_user());
        assert_eq!(copy.field("copied_from"), Some(path));
        assert_eq!(copy.body, Note::parse(&marked).body);

        assert!(
            NoteAction::Copy
                .apply(&vault, "knowledge/missing.md")
                .is_err()
        );
        assert!(
            NoteAction::MarkWrong
                .apply(&vault, "user/source-copy.md")
                .is_err()
        );
        assert_eq!(fs::read_to_string(source)?, marked);
        assert_eq!(fs::read_dir(vault.root().join("user"))?.count(), 1);
        Ok(())
    }

    #[test]
    fn actions_fail_when_the_vault_is_gone() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let vault = Vault::at(&temp.path().join(".roomia"), temp.path());
        for action in [
            NoteAction::MarkWrong,
            NoteAction::MarkOutdated,
            NoteAction::Copy,
        ] {
            assert!(action.apply(&vault, "knowledge/source.md").is_err());
        }
        Ok(())
    }
}

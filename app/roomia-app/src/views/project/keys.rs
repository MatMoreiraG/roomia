use super::*;
use crate::state::project_file::CopyError;

impl ProjectView {
    /// The file view's scroll position and page, taken from the list before a key moves the cursor.
    pub(super) fn remember_file_scroll(&mut self) {
        let line = self.code.cell.height;
        let scroll = self.file_scroll.0.borrow();
        let top = -scroll.base_handle.offset().y / px(line);
        let page = scroll.base_handle.bounds().size.height / px(line);
        drop(scroll);
        self.listing.set_file_scroll(top.max(0.) as u32);
        self.listing.set_page((page.floor() as usize).max(1));
    }

    fn scroll_file_x(&mut self, cells: f32) {
        let scroll = self.file_scroll.0.borrow();
        let handle = &scroll.base_handle;
        let offset = handle.offset();
        let max = handle.max_offset().x;
        let x = (offset.x - px(cells * self.code.cell.width)).clamp(-max, px(0.));
        handle.set_offset(point(x, offset.y));
    }

    /// Keys of the "Find a file" box. Up, Down and Enter go on to the tree.
    pub(super) fn on_find_key(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stroke = &event.keystroke;
        let mods = stroke.modifiers;
        match stroke.key.as_str() {
            "up" | "down" => return,
            "enter" => return self.focus(window, cx),
            _ if mods.control || mods.platform || mods.alt => return,
            _ => {}
        }
        let was = self.selected_path();
        let Some(Ok(read)) = &self.read else { return };
        if stroke.key == "escape" {
            self.listing.clear_find(&read.index);
            self.focus.focus(window, cx);
        } else {
            let typed = line_input::typed(stroke.key_char.as_deref(), mods.control, mods.platform);
            self.listing.find_key(&stroke.key, typed, &read.index);
        }
        self.scroll
            .scroll_to_item(self.listing.selected(), ScrollStrategy::Nearest);
        self.follow_selection(was, cx);
        cx.notify();
        cx.stop_propagation();
    }

    fn selected_path(&self) -> Option<String> {
        self.listing
            .selected_child()
            .map(|child| child.path.clone())
    }

    /// After a key in the tree or the filter box: a newly selected row is shown. On a narrow pane
    /// the file would cover the tree, so there Enter or a click opens it.
    fn follow_selection(&mut self, was: Option<String>, cx: &mut Context<Self>) {
        if self.selected_path() != was && !self.narrow {
            self.show_selected(cx);
        } else if self.listing.file().is_none() {
            self.loading = None;
            self.drop_file();
            self.select_preview(cx);
        }
    }

    pub(super) fn on_key(
        &mut self,
        event: &gpui::KeyDownEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Only the Files sub-tab has the listing's keys; Issues and Commits take their own.
        match self.sub {
            ProjectSub::Files => {}
            ProjectSub::Issues => {
                if self.issues.key(&event.keystroke) {
                    cx.notify();
                    cx.stop_propagation();
                }
                return;
            }
            ProjectSub::Commits => {
                if self.commits.key(&event.keystroke, cx) {
                    cx.stop_propagation();
                }
                return;
            }
            ProjectSub::Ci => {
                if self.ci.key(&event.keystroke, &self.repo, cx) {
                    cx.stop_propagation();
                }
                return;
            }
            ProjectSub::Changes => {
                if self.changes.key(&event.keystroke, cx) {
                    cx.stop_propagation();
                }
                return;
            }
            ProjectSub::Prs => {
                let theme = self.theme.clone();
                if self.prs.key(&event.keystroke, &theme, &self.repo, cx) {
                    cx.stop_propagation();
                }
                return;
            }
        }
        let stroke = &event.keystroke;
        if let Some(goto) = &mut self.goto {
            match goto.key(&stroke.key, stroke.key_char.as_deref()) {
                GoToKey::Go(line) => {
                    let lines = self.listing.file().map_or(0, OpenFile::line_count);
                    let line = project_file::clamp_line(line, lines);
                    self.remember_file_scroll();
                    self.listing.set_cursor(line);
                    self.file_scroll
                        .scroll_to_item_strict(line as usize - 1, ScrollStrategy::Center);
                    self.goto = None;
                }
                GoToKey::Cancel => self.goto = None,
                GoToKey::Typing | GoToKey::Ignored => {}
            }
            cx.notify();
            cx.stop_propagation();
            return;
        }
        let mods = stroke.modifiers;
        if stroke.key == "escape" && !mods.modified() {
            if self.listing.clear_selection() {
                cx.notify();
                cx.stop_propagation();
                return;
            }
            if self.listing.file().is_some() && self.claims.is_open() {
                self.clear_claims(cx);
                cx.stop_propagation();
                return;
            }
            if self.listing.file().is_none() && self.preview.claims.is_open() {
                self.clear_preview_claims(cx);
                cx.stop_propagation();
                return;
            }
        }
        let alt_only = mods
            == gpui::Modifiers {
                alt: true,
                ..Default::default()
            };
        let plain = !mods.control && !mods.alt && !mods.platform && !mods.function;
        let in_file = self.listing.keys_in_file();
        if (mods.control || mods.platform)
            && !mods.alt
            && !mods.shift
            && stroke.key == "c"
            && self.listing.selection().is_some()
        {
            self.copy_selection(cx);
            cx.stop_propagation();
            return;
        }
        let shift_only = mods
            == gpui::Modifiers {
                shift: true,
                ..Default::default()
            };
        if in_file && shift_only && matches!(stroke.key.as_str(), "up" | "down") {
            self.remember_file_scroll();
            let cursor = self.listing.cursor();
            let line = if stroke.key == "up" {
                cursor.saturating_sub(1)
            } else {
                cursor + 1
            };
            self.listing.extend_selection(line);
            self.file_scroll
                .scroll_to_item(self.listing.cursor() as usize - 1, ScrollStrategy::Nearest);
            cx.notify();
            cx.stop_propagation();
            return;
        }
        if in_file && !mods.modified() {
            let step = match stroke.key.as_str() {
                "left" => Some(-4.),
                "right" => Some(4.),
                _ => None,
            };
            if let Some(cells) = step {
                self.scroll_file_x(cells);
                cx.notify();
                cx.stop_propagation();
                return;
            }
        }
        let typed = stroke
            .key_char
            .as_deref()
            .filter(|_| plain)
            .and_then(|text| text.chars().next().filter(|_| text.chars().count() == 1));
        let key = match (stroke.key.as_str(), alt_only, mods.modified()) {
            ("up", true, true) => Key::AltUp,
            ("left", true, true) => Key::AltLeft,
            ("left", false, false) => Key::Left,
            ("right", false, false) => Key::Right,
            ("up", false, false) => Key::Up,
            ("down", false, false) => Key::Down,
            ("pageup", false, false) => Key::PageUp,
            ("pagedown", false, false) => Key::PageDown,
            ("home", false, false) => Key::Home,
            ("end", false, false) => Key::End,
            ("enter", false, false) => Key::Enter,
            ("backspace", false, false) => Key::Backspace,
            ("escape", false, false) => Key::Esc,
            // Shift alone is allowed: `C` is Copy path:line.
            _ => match typed {
                Some(ch @ ('o' | 'c' | 'C' | 'l' | 'b')) => Key::Char(ch),
                _ => return,
            },
        };
        self.notice = None;
        // The listing stays on screen beside a file; the file's page is the one its keys use.
        self.remember_scroll();
        if in_file {
            self.remember_file_scroll();
        }
        let Some(Ok(read)) = &self.read else { return };
        let before = self.listing.cursor();
        let was = self
            .listing
            .selected_child()
            .map(|child| child.path.clone());
        let action = self.listing.key(key, &read.index);
        match action {
            Action::None => return,
            Action::Redraw => {
                if self.listing.keys_in_file() {
                    if self.listing.cursor() != before {
                        self.file_scroll.scroll_to_item(
                            self.listing.cursor() as usize - 1,
                            ScrollStrategy::Nearest,
                        );
                    }
                } else {
                    // A moved selection, or a closed file whose tree stayed on screen.
                    self.scroll
                        .scroll_to_item(self.listing.selected(), ScrollStrategy::Nearest);
                    self.follow_selection(was, cx);
                }
            }
            Action::LoadFile(path) => self.open_file(path, cx),
            Action::OpenInEditor { path, line } => self.open_in_editor(&path, line, cx),
            Action::GoToLine => self.goto = Some(GoTo::default()),
            Action::CopyLine(line) => {
                let text = self
                    .data
                    .as_ref()
                    .and_then(|data| data.line(line as usize - 1))
                    .map(str::to_owned);
                if let Some(text) = text {
                    self.copying = None;
                    cx.write_clipboard(
                        gpui::ClipboardKind::Standard,
                        ClipboardItem::new_string(text),
                    );
                    self.notice = Some(words::copied_line(line));
                }
            }
            Action::CopyPathLine { path, line } => {
                self.copying = None;
                cx.write_clipboard(
                    gpui::ClipboardKind::Standard,
                    ClipboardItem::new_string(format!("{path}:{line}")),
                );
                self.notice = Some(words::copied_path_line(&path, line));
            }
            Action::SetBlame(on) => self.apply_blame(on, cx),
            Action::GoToFile => {}
        }
        cx.notify();
        cx.stop_propagation();
    }

    /// Copies the selected lines, whole even where the view cuts a long one.
    pub(super) fn copy_selection(&mut self, cx: &mut Context<Self>) {
        let Some((first, last)) = self.listing.selection() else {
            return;
        };
        let Some(data) = &self.data else { return };
        let Some(text) = data.lines_text(first as usize - 1, last as usize - 1) else {
            return;
        };
        self.copying = None;
        // A decoding replacement is not what the file holds.
        self.notice = Some(if data.lossy && text.contains('\u{fffd}') {
            words::copy_not_utf8().to_owned()
        } else {
            cx.write_clipboard(
                gpui::ClipboardKind::Standard,
                ClipboardItem::new_string(text.to_owned()),
            );
            if first == last {
                words::copied_line(first)
            } else {
                words::copied_lines(first, last)
            }
        });
        cx.notify();
    }

    /// Copies the complete file, read again off the UI thread: the views hold only a part of a
    /// large one. A newer copy drops this one.
    pub(super) fn copy_file(&mut self, path: String, cx: &mut Context<Self>) {
        let ProjectSource::Workspace(root) = &self.source else {
            return;
        };
        let root = root.clone();
        let limit = self.limits.max_bytes;
        self.notice = None;
        self.copying = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { project_file::read_for_copy(&root, &path, limit) })
                .await;
            this.update(cx, |view, cx| {
                view.copying = None;
                view.notice = Some(match result {
                    Ok(text) => {
                        let size = project_file::human_bytes(text.len() as u64);
                        cx.write_clipboard(
                            gpui::ClipboardKind::Standard,
                            ClipboardItem::new_string(text),
                        );
                        words::copied_file(&size)
                    }
                    Err(CopyError::Read(error)) => error,
                    Err(CopyError::Binary) => words::copy_binary().to_owned(),
                    Err(CopyError::NotUtf8) => words::copy_not_utf8().to_owned(),
                    Err(CopyError::TooLarge { bytes, limit }) => words::copy_too_large(
                        &project_file::human_bytes(bytes),
                        &project_file::human_bytes(limit),
                    ),
                });
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// `project_editor`, else `editor.command`, else a found GUI editor, at `line`. Started without
    /// a shell and not waited on. No editor, or a failure, shows one line in the file bar.
    pub(super) fn open_in_editor(&mut self, path: &str, line: u32, cx: &mut Context<Self>) {
        let ProjectSource::Workspace(base) = &self.source else {
            return;
        };
        let Some(template) = editor::chosen(&self.project_editor, &self.editor, || {
            editor::default_editor()
        }) else {
            self.notice = Some(editor::HINT.to_owned());
            return;
        };
        let result = open_external::resolve_in(base, path).and_then(|file| {
            let argv = editor::command(&template, &file, line as usize);
            let Some((program, args)) = argv.split_first() else {
                return Err(open_external::Template::parse(&template)
                    .err()
                    .unwrap_or_else(|| editor::HINT.to_owned()));
            };
            ProcessSpawner {
                system: |path: &Path| cx.open_with_system(path),
            }
            .spawn(program, args)
        });
        self.notice = result.err();
    }
}

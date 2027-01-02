use super::*;

impl RoomiaApp {
    /// "What this affects", above "Linked from" on a file note: who uses the file, its tests,
    /// and the decisions, rules and problems about it. `None` for any other note.
    pub(super) fn memory_affects_section(
        &self,
        selected: &MemoryNote,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if selected.note.kind() != Some(Kind::File) {
            return None;
        }
        if let Some(request) = self.memory.request_affects(&selected.path, Instant::now()) {
            Self::load_affects(request, cx);
        }
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let line = |text: String, color: Color| {
            div()
                .flex_none()
                .min_w_0()
                .whitespace_normal()
                .text_color(hsla(color))
                .child(text)
                .into_any_element()
        };
        let heading = |text: String| {
            div()
                .flex_none()
                .min_w_0()
                .whitespace_normal()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hsla(c.muted))
                .child(text)
                .into_any_element()
        };
        let section = div()
            .flex_none()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .pt(px(s.pad_small))
            .border_t_1()
            .border_color(hsla(c.line))
            .text_size(px(s.text_small));
        let found = match self.memory.affects_view(&selected.path) {
            AffectsView::Nothing => return None,
            AffectsView::Ready(found) => found,
            AffectsView::Reading => {
                return Some(
                    section
                        .child(heading(words::affects_title().to_owned()))
                        .child(line(words::affects_reading().to_owned(), c.faint))
                        .into_any_element(),
                );
            }
            AffectsView::Failed(error) => {
                return Some(
                    section
                        .child(heading(words::affects_title().to_owned()))
                        .child(line(words::affects_failed(&error), c.bad))
                        .into_any_element(),
                );
            }
        };

        let mut rows = vec![heading(words::affects_title_of(&found.file))];
        let look = match &found.look {
            Look::Fresh => None,
            Look::Untied => Some((words::affects_untied().to_owned(), c.faint)),
            Look::Little { lines } => Some((words::affects_little(*lines), c.muted)),
            Look::Changed { path, lines } => Some((
                words::affects_needs_look(&words::affects_changed(path, *lines)),
                c.warn,
            )),
            Look::Gone { path } => {
                Some((words::affects_needs_look(&words::affects_gone(path)), c.bad))
            }
            Look::Unknown { path } => Some((
                words::affects_needs_look(&words::affects_unknown(path)),
                c.warn,
            )),
        };
        if let Some((text, color)) = look {
            rows.push(line(text, color));
        }

        rows.push(heading(words::affects_used_by().to_owned()));
        for user in &found.users {
            rows.push(affects_row(
                "affects-user",
                user.file.clone(),
                user.note.clone(),
                &theme,
                cx,
            ));
        }
        if found.users.is_empty() {
            rows.push(line(words::affects_none_found().to_owned(), c.faint));
        }
        if found.further > 0 {
            rows.push(line(words::affects_further(found.further), c.muted));
        }

        rows.push(heading(words::affects_tests().to_owned()));
        if found.tested_inside {
            rows.push(line(words::affects_inside().to_owned(), c.text));
        }
        for test in &found.tests {
            rows.push(affects_row(
                "affects-test",
                test.file.clone(),
                test.note.clone(),
                &theme,
                cx,
            ));
        }
        if !found.tested_inside && found.tests.is_empty() {
            rows.push(line(words::affects_none_found().to_owned(), c.faint));
        }
        if found.commands.is_empty() {
            rows.push(line(words::affects_no_command().to_owned(), c.faint));
        } else {
            for command in &found.commands {
                rows.push(line(words::affects_command(command), c.muted));
            }
            if !found.trusted {
                rows.push(line(words::affects_untrusted().to_owned(), c.warn));
            }
        }

        rows.push(heading(words::affects_decisions().to_owned()));
        for (id, title, notes) in [
            ("affects-tied", words::affects_tied(), &found.tied),
            (
                "affects-rule",
                words::affects_room_rules(),
                &found.room_rules,
            ),
        ] {
            if notes.is_empty() {
                rows.push(line(words::affects_none(title), c.faint));
                continue;
            }
            rows.push(line(title.to_owned(), c.muted));
            for path in notes {
                let label = self
                    .memory
                    .notes()
                    .iter()
                    .find(|note| note.path == *path)
                    .map_or_else(|| path.clone(), note_title);
                rows.push(affects_row(id, label, Some(path.clone()), &theme, cx));
            }
        }
        Some(section.children(rows).into_any_element())
    }

    /// Reads what a file note's file affects off the UI thread.
    fn load_affects(request: AffectsRequest, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let (room, path) = (request.room.clone(), request.path.clone());
            let found = cx
                .background_executor()
                .spawn(async move { memory_read::affects(&room, &path) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.memory.finish_affects(&request, found);
                cx.notify();
            });
        })
        .detach();
    }
}

/// One row of "What this affects". Opens `note` on a click; plain text for a file with none.
fn affects_row(
    kind: &str,
    label: String,
    note: Option<String>,
    theme: &crate::theme::Theme,
    cx: &mut Context<RoomiaApp>,
) -> AnyElement {
    let s = &theme.sizes;
    let c = &theme.colors;
    let row = div().flex_none().min_w_0().pl(px(s.pad_small));
    let Some(path) = note else {
        return row.text_color(hsla(c.text)).child(label).into_any_element();
    };
    let hover = c.text;
    row.id(SharedString::from(format!("{kind}-{path}")))
        .flex()
        .items_center()
        .gap(px(8.))
        .py(px(s.tiny))
        .cursor_pointer()
        .text_color(hsla(c.blue))
        .hover(move |style| style.text_color(hsla(hover)))
        .child(icon(Icon::Memory, 15., c.blue))
        .child(div().min_w_0().child(label))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.memory.open_link(&path);
            this.memory_input = super::MemoryInput::None;
            cx.notify();
        }))
        .into_any_element()
}

use super::editor::NoteAction;
use super::*;

impl RoomiaApp {
    pub(super) fn memory_note_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let Some((selected, links)) = self.memory.selected().zip(self.memory.note_links()) else {
            return div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .justify_center()
                .child(note_message(&theme, words::select_or_create()))
                .into_any_element();
        };
        // The snapshot keeps stubs (plan H13): the body is read from disk now, once, and kept in
        // the tab's small cache until an edit or the cache's limit drops it.
        let loaded = match self.memory.body(&selected.path) {
            BodyView::Loaded(loaded) => loaded,
            BodyView::Reading => {
                if let Some(request) = self.memory.request_body(&selected.path) {
                    Self::load_note_body(request, cx);
                }
                return div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(note_message(&theme, words::reading_note()))
                    .into_any_element();
            }
            BodyView::Failed(error) => {
                return div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(note_message(&theme, &error))
                    .into_any_element();
            }
        };
        let can_back = self.memory.can_go_back();
        let backlinks = links.to(&selected.path);
        let status = selected.note.status();
        // A wiki page is not a note: nothing checks it, and there is nothing to mark on it.
        let page = is_wiki(&selected.path);
        let mark = (!page)
            .then(|| staleness_mark(selected.state, !loaded.note.paths().is_empty()))
            .flatten();
        let show_unverified = is_unverified(selected);
        let mut actions = div().flex().flex_wrap().gap(px(8.)).when(!page, |el| {
            el.children(
                [NoteAction::MarkWrong, NoteAction::MarkOutdated]
                    .into_iter()
                    .filter(|action| action.available(&selected.path, loaded.note.writer()))
                    .map(|action| self.note_action_button(action, &selected.path, &theme, cx)),
            )
            .child(self.comment_button(selected, &theme, cx))
            .when(
                NoteAction::Copy.available(&selected.path, loaded.note.writer()),
                |el| {
                    el.child(self.note_action_button(NoteAction::Copy, &selected.path, &theme, cx))
                },
            )
        });
        if selected.path.starts_with("user/") {
            let editable = Arc::clone(&loaded);
            let path = selected.path.clone();
            actions = actions.child(
                button(&theme, "memory-edit", words::edit_note(), false).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.memory_input = super::MemoryInput::Editor;
                        this.memory_cursor = editable.note.body.chars().count();
                        this.memory
                            .begin_edit(path.clone(), editable.note.body.clone(), false);
                        this.memory_editor_focus.focus(window, cx);
                        cx.notify();
                    },
                )),
            );
        }
        actions = actions.child(
            button(
                &theme,
                "memory-show-graph",
                roomia_i18n::t("memory.show_graph", "Show in graph"),
                false,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.memory.set_view(MemoryView::Graph);
                this.memory.graph.focus_on_entry = this.memory.selected_path().map(str::to_owned);
                cx.notify();
            })),
        );
        let title = note_title(selected);
        let mut reader_theme = (*theme).clone();
        reader_theme.colors.accent_2 = c.blue;
        reader_theme.colors.text = c.muted;
        let body = linked_body(
            &loaded.blocks[repeated_title_blocks(&loaded.blocks, &title)..],
            &Reader {
                links,
                notes: self.memory.notes(),
                theme: &reader_theme,
                mono: &self.fonts.mono,
                ui: &self.fonts.ui,
                code_links: page && self.tabs().contains(&super::Tab::Project),
            },
            cx,
        );
        let size = s.text + 2.;
        let fonts = cx.text_system();
        let ch = fonts.layout_width(fonts.resolve_font(&self.fonts.read), px(size), '0');
        let body = div()
            .font(self.fonts.read.clone())
            .flex_none()
            .w_full()
            .min_w_0()
            .max_w(ch * 72.)
            .mt(px(8.))
            .mb(px(18.))
            .child(body);
        let linked_from = if backlinks.is_empty() {
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(words::no_backlinks())
                .into_any_element()
        } else {
            div()
                .flex_none()
                .min_w_0()
                .flex()
                .flex_col()
                .items_start()
                .children(backlinks.iter().filter_map(|&index| {
                    self.memory.notes().get(index).map(|backlink| {
                        let path = backlink.path.clone();
                        div()
                            .id(SharedString::from(format!("backlink-{path}")))
                            .flex_none()
                            .max_w_full()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .px(px(9.))
                            .py(px(6.))
                            .rounded(px(theme.radii.button))
                            .text_size(px(14.))
                            .map(|el| pressable(el, &theme, theme.radii.button))
                            .text_color(hsla(c.blue))
                            .child(icon(Icon::Memory, 15., c.blue))
                            .child(div().min_w_0().child(note_title(backlink)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.memory.open_link(&path);
                                this.memory_input = super::MemoryInput::None;
                                cx.notify();
                            }))
                            .into_any_element()
                    })
                }))
                .into_any_element()
        };
        let body_el = div()
            .id("memory-note-body")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(21.))
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .when(can_back, |el| {
                        el.child(
                            button(&theme, "memory-back", words::back(), false).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.memory.go_back();
                                    this.memory_input = super::MemoryInput::None;
                                    cx.notify();
                                }),
                            ),
                        )
                    })
                    .flex_wrap()
                    .child(icon(Icon::Folder, 16., c.text))
                    // A floor, so the actions wrap below the path instead of crushing it.
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(120.))
                            .truncate()
                            .text_size(px(14.))
                            .child(breadcrumb(&selected.path, words::view_notes())),
                    )
                    .child(actions),
            )
            .when_some(self.memory.error.as_ref(), |el, error| {
                el.child(
                    div()
                        .flex_none()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.bad))
                        .child(error.clone()),
                )
            })
            .when_some(
                self.memory_comment_view(&selected.path, cx),
                |el, comment| el.child(comment),
            )
            .child(
                div()
                    .flex_none()
                    .mt(px(20.))
                    .mb(px(8.))
                    .text_size(px(24.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .child(title),
            )
            .child(NoteDetails {
                theme: theme.clone(),
                path: selected.path.clone(),
                status: status.map(|status| (status.to_owned(), is_proposed(selected))),
                mark,
                unverified: show_unverified,
                metadata: note_metadata(selected),
            })
            .child(body)
            .when_some(self.memory_affects_section(selected, cx), |el, section| {
                el.child(section)
            })
            .child(
                div()
                    .flex_none()
                    .mt(px(24.))
                    .mb(px(10.))
                    .text_size(px(15.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .child(words::linked_from()),
            )
            .child(linked_from);
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(body_el)
            .into_any_element()
    }

    /// Reads and parses one note's body off the UI thread for the note view.
    pub(super) fn load_note_body(request: BodyRequest, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let (root, path) = (request.root.clone(), request.path.clone());
            let loaded = cx
                .background_executor()
                .spawn(async move { note_body::load(&root, &path) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.memory.finish_body(&request, loaded);
                cx.notify();
            });
        })
        .detach();
    }

    fn note_action_button(
        &self,
        action: NoteAction,
        path: &str,
        theme: &crate::theme::Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let (id, label) = match action {
            NoteAction::MarkWrong => ("memory-mark-wrong", words::mark_wrong()),
            NoteAction::MarkOutdated => ("memory-mark-outdated", words::mark_outdated()),
            NoteAction::Copy => ("memory-copy-to-user", words::copy_to_user_note()),
        };
        let button = button(theme, id, label, false);
        if self.memory.saving {
            return button.text_color(hsla(theme.colors.faint));
        }
        let path = path.to_owned();
        button.on_click(cx.listener(move |this, _, _, cx| {
            this.run_memory_note_action(action, &path, cx);
        }))
    }

    fn comment_button(
        &self,
        note: &MemoryNote,
        theme: &crate::theme::Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        if !can_comment(&note.path, note.note.writer()) {
            return button(theme, "memory-comment", words::comment(), false)
                .text_color(hsla(theme.colors.faint))
                .tooltip(tip(
                    words::comment_unavailable().into(),
                    std::sync::Arc::new(theme.clone()),
                    self.fonts.ui.clone(),
                ));
        }
        let path = note.path.clone();
        button(theme, "memory-comment", words::comment(), false).on_click(cx.listener(
            move |this, _, window, cx| {
                this.memory.open_comment(&path);
                this.memory_input = super::MemoryInput::None;
                this.memory_editor_focus.focus(window, cx);
                cx.notify();
            },
        ))
    }

    /// The comment box of the note at `path`, or what became of its comment.
    fn memory_comment_view(&self, path: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
        let comment = self
            .memory
            .comment
            .as_ref()
            .filter(|comment| comment.path == path)?;
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let close = button(&theme, "memory-comment-close", words::close(), false).on_click(
            cx.listener(|this, _, _, cx| {
                this.memory.comment = None;
                cx.notify();
            }),
        );
        let column = div()
            .flex_none()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .mt(px(s.pad_small))
            .text_size(px(s.text_small));
        if let CommentStatus::Saved(text) = &comment.status {
            return Some(
                column
                    .child(
                        div()
                            .whitespace_normal()
                            .text_color(hsla(c.good))
                            .child(words::comment_saved(text)),
                    )
                    .child(div().flex().child(close))
                    .into_any_element(),
            );
        }
        let saving = comment.saving();
        let (before, after) = comment.input.split();
        let empty = before.is_empty() && after.is_empty();
        let input = div()
            .id("memory-comment-input")
            .track_focus(&self.memory_editor_focus)
            .w_full()
            .min_h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .flex_wrap()
            .items_center()
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(c.accent))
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
                        .child(words::comment_placeholder()),
                )
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.memory_input = super::MemoryInput::None;
                    this.memory_editor_focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.memory_comment_key(event, cx);
            }));
        let save_label = if saving {
            words::saving()
        } else {
            words::save()
        };
        let save = button(&theme, "memory-comment-save", save_label, true)
            .on_click(cx.listener(|this, _, _, cx| this.save_memory_comment(cx)));
        Some(
            column
                .child(input)
                .child(
                    div()
                        .flex()
                        .gap(px(s.small))
                        .child(save)
                        .when(!saving, |el| el.child(close)),
                )
                .when_some(
                    match &comment.status {
                        CommentStatus::Failed(error) => Some(words::comment_failed(error)),
                        _ => None,
                    },
                    |el, error| {
                        el.child(
                            div()
                                .whitespace_normal()
                                .text_color(hsla(c.bad))
                                .child(error),
                        )
                    },
                )
                .into_any_element(),
        )
    }

    fn memory_comment_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        // Shortcuts pass through to the app.
        if keystroke.modifiers.control || keystroke.modifiers.platform {
            return;
        }
        let Some(comment) = &mut self.memory.comment else {
            return;
        };
        // The text being saved stays as it was sent.
        if !comment.saving() {
            let typed = typed(keystroke.key_char.as_deref(), false, false);
            match comment.input.key(&keystroke.key, typed) {
                Outcome::Edited => {}
                Outcome::Submit => self.save_memory_comment(cx),
                Outcome::Cancel => {
                    self.memory.comment = None;
                    self.focus_pending = true;
                }
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn save_memory_comment(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(ToOwned::to_owned) else {
            return;
        };
        let Some(comment) = &mut self.memory.comment else {
            return;
        };
        let Some(text) = comment.submit() else {
            return;
        };
        let path = comment.path.clone();
        cx.spawn(async move |this, cx| {
            let (save_room, save_path) = (room.clone(), path.clone());
            let result = cx
                .background_executor()
                .spawn(async move { memory_read::comment_note(&save_room, &save_path, &text) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.shell.selected() != Some(room.as_path()) {
                    return;
                }
                let saved = result.is_ok();
                app.memory.finish_comment(&path, result);
                if saved {
                    app.read_memory(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

/// The note's warnings, and behind "Details" its metadata and provenance.
#[derive(gpui::IntoElement)]
struct NoteDetails {
    theme: Arc<crate::theme::Theme>,
    path: String,
    /// The note's `status` field, and whether it is a proposal.
    status: Option<(String, bool)>,
    mark: Option<StalenessMark>,
    unverified: bool,
    metadata: String,
}

impl gpui::RenderOnce for NoteDetails {
    fn render(self, window: &mut Window, cx: &mut gpui::App) -> impl IntoElement {
        let key = SharedString::from(format!("memory-details-{}", self.path));
        let state = window.use_keyed_state(key, cx, |_, _| false);
        let open = *state.read(cx);
        let theme = self.theme;
        let c = &theme.colors;
        let mark_pill = |mark: StalenessMark| {
            let color = mark.color(&theme);
            pill(
                &theme,
                mark.text(),
                color,
                color.alpha(theme.opacity.pill_soft),
            )
        };
        let toggle = pressable(
            div()
                .id("memory-note-details")
                .flex_none()
                .flex()
                .items_center()
                .gap(px(4.))
                .px(px(6.))
                .py(px(2.))
                .rounded(px(theme.radii.button))
                .text_size(px(12.))
                .text_color(hsla(c.muted)),
            &theme,
            theme.radii.button,
        )
        .child(crate::views::widgets::disclosure(&theme, open))
        .child(roomia_i18n::t("memory.note_details", "Details"))
        .on_click(move |_, _, cx| {
            state.update(cx, |value, cx| {
                *value = !open;
                cx.notify();
            });
        });
        let warnings = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(theme.sizes.small))
            .when_some(self.status, |row, (status, proposed)| {
                let (text, background) = if proposed {
                    (c.accent_2, c.accent.alpha(theme.opacity.pill_soft))
                } else {
                    (c.muted, c.raised)
                };
                row.child(pill(&theme, status, text, background))
            })
            .when_some(self.mark.filter(|mark| mark.actionable()), |row, mark| {
                row.child(mark_pill(mark))
            })
            .when(self.unverified, |row| {
                row.child(pill(
                    &theme,
                    words::unverified(),
                    c.warn,
                    c.warn.alpha(theme.opacity.pill_soft),
                ))
            })
            .child(toggle);
        div()
            .flex_none()
            .min_w_0()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(theme.sizes.small))
            .child(warnings)
            .when(open, |el| {
                el.when_some(self.mark.filter(|mark| !mark.actionable()), |el, mark| {
                    el.child(mark_pill(mark))
                })
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_size(px(12.))
                        .text_color(hsla(c.muted))
                        .child(self.metadata),
                )
            })
    }
}

/// The folder of the note at `path`, then the view's name.
fn breadcrumb(path: &str, view: &str) -> String {
    match path.rsplit_once('/') {
        Some((dir, _)) => format!("{dir} / {view}"),
        None => view.to_owned(),
    }
}

/// How many leading blocks only say the title again: a first level-1 heading with its text.
fn repeated_title_blocks(blocks: &[Block], title: &str) -> usize {
    let Some(Block::Heading { level: 1, spans }) = blocks.first() else {
        return 0;
    };
    let heading: String = spans
        .iter()
        .map(|span| match span {
            Span::Text(text) | Span::Code(text) => text.as_str(),
            Span::Wikilink { label, .. } => label.as_str(),
        })
        .collect();
    usize::from(heading.trim() == title.trim())
}

fn note_metadata(note: &MemoryNote) -> String {
    let mut fields = Vec::new();
    for field in ["type", "writer", "created", "checked"] {
        if let Some(value) = note.note.field(field) {
            let value = if field == "checked"
                && value.len() > 8
                && value.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                &value[..8]
            } else {
                value
            };
            fields.push(format!("{field}: {value}"));
        }
    }
    let paths = note.note.frontmatter.as_ref().and_then(|front| {
        match front.get("paths").or_else(|| front.get("path"))? {
            Value::Text(path) => Some(path.clone()),
            Value::List(paths) if !paths.is_empty() => Some(paths.join(", ")),
            Value::List(_) => None,
        }
    });
    fields.push(paths.map_or_else(|| note.path.clone(), |paths| format!("paths: {paths}")));
    fields.join("  ·  ")
}

fn staleness_color(state: Staleness, theme: &crate::theme::Theme) -> Color {
    match state {
        Staleness::Fresh => theme.colors.good,
        Staleness::Drift => theme.colors.muted,
        Staleness::Unknown => theme.colors.faint,
        Staleness::MaybeOutdated | Staleness::AnchorLost => theme.colors.warn,
    }
}

/// What the note view says about whether the note still holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StalenessMark {
    MaybeOutdated,
    AnchorLost,
    Unknown,
    /// No `paths`: core counts such a note as fresh, but nothing ever checks it.
    NotTiedToCode,
}

impl StalenessMark {
    /// Whether the reader has something to fix, so the mark stays in sight.
    fn actionable(self) -> bool {
        matches!(self, Self::MaybeOutdated | Self::AnchorLost)
    }

    fn text(self) -> &'static str {
        match self {
            Self::MaybeOutdated => Staleness::MaybeOutdated.label(),
            Self::AnchorLost => words::anchor_lost(),
            Self::Unknown => words::staleness_unknown(),
            Self::NotTiedToCode => words::not_tied_to_code(),
        }
    }

    fn color(self, theme: &crate::theme::Theme) -> Color {
        match self {
            Self::MaybeOutdated => staleness_color(Staleness::MaybeOutdated, theme),
            Self::AnchorLost => staleness_color(Staleness::AnchorLost, theme),
            // `faint`, the list's color for unknown, is too weak for a mark with a reason.
            Self::Unknown | Self::NotTiedToCode => theme.colors.muted,
        }
    }
}

/// The mark for a note in `state`; `has_paths` is whether its `paths` names any code.
fn staleness_mark(state: Staleness, has_paths: bool) -> Option<StalenessMark> {
    if !has_paths {
        return Some(StalenessMark::NotTiedToCode);
    }
    match state {
        Staleness::Fresh | Staleness::Drift => None,
        Staleness::Unknown => Some(StalenessMark::Unknown),
        Staleness::MaybeOutdated => Some(StalenessMark::MaybeOutdated),
        Staleness::AnchorLost => Some(StalenessMark::AnchorLost),
    }
}

#[cfg(test)]
mod staleness_mark_tests {
    use super::{Staleness, StalenessMark, breadcrumb, repeated_title_blocks, staleness_mark};

    #[test]
    fn only_marks_that_need_a_fix_stay_in_sight() {
        assert!(StalenessMark::MaybeOutdated.actionable());
        assert!(StalenessMark::AnchorLost.actionable());
        assert!(!StalenessMark::Unknown.actionable());
        assert!(!StalenessMark::NotTiedToCode.actionable());
    }

    #[test]
    fn a_root_note_has_no_leading_slash() {
        assert_eq!(breadcrumb("Start.md", "Notes"), "Notes");
        assert_eq!(breadcrumb("a/b/c.md", "Notes"), "a/b / Notes");
    }

    #[test]
    fn only_a_first_heading_that_repeats_the_title_is_skipped() {
        let parse = crate::state::note_blocks::parse;
        assert_eq!(repeated_title_blocks(&parse("# Title\n\nText"), "Title"), 1);
        assert_eq!(repeated_title_blocks(&parse("# Other\n\nText"), "Title"), 0);
        assert_eq!(repeated_title_blocks(&parse("## Title"), "Title"), 0);
        assert_eq!(repeated_title_blocks(&parse("Title"), "Title"), 0);
        assert_eq!(repeated_title_blocks(&[], "Title"), 0);
    }

    #[test]
    fn anchor_lost_and_unknown_are_marked_with_their_reason() {
        let lost = staleness_mark(Staleness::AnchorLost, true);
        assert_eq!(lost, Some(StalenessMark::AnchorLost));
        assert!(lost.is_some_and(|mark| mark.text().contains(':')));
        let unknown = staleness_mark(Staleness::Unknown, true);
        assert_eq!(unknown, Some(StalenessMark::Unknown));
        assert!(unknown.is_some_and(|mark| mark.text().contains(':')));
        assert_eq!(
            staleness_mark(Staleness::MaybeOutdated, true),
            Some(StalenessMark::MaybeOutdated)
        );
    }

    #[test]
    fn a_note_without_paths_is_marked_whatever_its_state() {
        for state in [Staleness::Fresh, Staleness::Unknown] {
            assert_eq!(
                staleness_mark(state, false),
                Some(StalenessMark::NotTiedToCode)
            );
        }
    }

    #[test]
    fn a_checked_note_that_holds_has_no_mark() {
        assert_eq!(staleness_mark(Staleness::Fresh, true), None);
        assert_eq!(staleness_mark(Staleness::Drift, true), None);
    }
}

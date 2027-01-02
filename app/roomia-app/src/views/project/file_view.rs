use super::*;

impl ProjectView {
    // ---- the file view ----

    fn blame_gutter(&self, line: u32, width: f32, now: DateTime<Utc>) -> gpui::Stateful<Div> {
        let c = &self.theme.colors;
        let gutter = div()
            .id(("project-blame", line as usize))
            .flex()
            .flex_none()
            .items_center()
            .w(px(width))
            .h_full()
            .overflow_hidden()
            .gap(px(10.))
            .pl(px(10.))
            .text_color(hsla(c.muted))
            .text_size(px(12.));
        let Some((hunk, commit)) = self.listing.blame().map().and_then(|map| map.line(line)) else {
            return gutter;
        };
        let age = now.timestamp().saturating_sub(commit.author_time);
        let author = blame_label(commit, self.attribution.get(&commit.sha));
        let uncommitted = commit.is_uncommitted();
        let color = if uncommitted {
            c.warn
        } else {
            self.attribution
                .get(&commit.sha)
                .map_or(c.faint, |who| who.color(&self.theme))
        };
        gutter
            .border_l_2()
            .border_color(hsla(color))
            .tooltip(crate::views::widgets::wrapped_tip(
                format!("{author} · {} · {}", commit.summary, relative_age(age)).into(),
                self.theme.clone(),
                self.code.font.clone(),
                width,
            ))
            .when(hunk_starts_at(hunk, line), |el| {
                el.child(
                    div()
                        .flex_none()
                        .w(px(130.))
                        .font_weight(FontWeight::MEDIUM)
                        .truncate()
                        .text_color(hsla(c.ink))
                        .child(author),
                )
                .when(!uncommitted, |el| {
                    el.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(c.muted))
                            .child(commit.summary.clone()),
                    )
                    // A long age widens the column and takes the room from the summary.
                    .child(
                        div()
                            .flex_none()
                            .min_w(px(72.))
                            .whitespace_nowrap()
                            .text_right()
                            .child(relative_age(age)),
                    )
                })
            })
    }

    /// The rows of lines `range` (0-based): blame gutter, number, and highlighted text. Only these lines
    /// are lexed and shaped, so the cost does not depend on the size of the file.
    fn code_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(data) = &self.data else {
            return Vec::new();
        };
        // The list measures line 0 on every frame: that single row never moves the window.
        let single = range.len() <= 1;
        if !single && !self.tokens.covers(&range) {
            let first = range.start.saturating_sub(TOKEN_MARGIN);
            let count = range.end + TOKEN_MARGIN - first;
            self.tokens = TokenWindow {
                first,
                rows: data.tokens(first, count),
            };
        }
        let theme = &self.theme;
        let c = &theme.colors;
        let cell = self.code.cell;
        let number_w = 46.;
        let blame_on = self.listing.blame_on();
        let gutter_w = 340.;
        let row_w =
            number_w + data.max_cols as f32 * cell.width + if blame_on { gutter_w } else { 0. };
        let pinned = self.listing.pinned_job();
        let now = Utc::now();
        let colors: [Hsla; 8] = [
            TokenClass::Plain,
            TokenClass::Keyword,
            TokenClass::Type,
            TokenClass::String,
            TokenClass::Number,
            TokenClass::Attribute,
            TokenClass::Comment,
            TokenClass::Punctuation,
        ]
        .map(|class| hsla(class_color(class, theme)));
        let cursor = self.listing.cursor() as usize - 1;
        let selection = self.listing.selection();
        range
            .filter_map(|ix| data.line(ix).map(|line| (ix, line)))
            .map(|(ix, line)| {
                let lexed;
                let tokens: &[Token] = if single {
                    lexed = data.tokens(ix, 1);
                    lexed.first().map_or(&[], Vec::as_slice)
                } else {
                    self.tokens.row(ix)
                };
                let row = project_file::row_spans(line, tokens);
                let highlights = row
                    .spans
                    .iter()
                    .filter(|span| span.class != TokenClass::Plain)
                    .map(|span| {
                        (
                            span.range.clone(),
                            HighlightStyle {
                                color: Some(colors[span.class as usize]),
                                ..Default::default()
                            },
                        )
                    })
                    .collect::<Vec<_>>();
                let here = ix == cursor;
                let number = ix as u32 + 1;
                let pinned = pinned.is_some_and(|job| {
                    self.listing
                        .blame()
                        .map()
                        .and_then(|map| map.line(number))
                        .and_then(|(_, commit)| self.attribution.get(&commit.sha))
                        .and_then(|attribution| attribution.origin.job_id())
                        == Some(job)
                });
                let selected =
                    selection.is_some_and(|(first, last)| (first..=last).contains(&number));
                div()
                    .id(("project-line", ix))
                    .flex()
                    .flex_none()
                    .items_center()
                    .h(px(cell.height))
                    .w(px(row_w))
                    .whitespace_nowrap()
                    .when(here, |el| el.bg(hsla(c.raised)))
                    .when(pinned, |el| {
                        el.bg(hsla(c.accent.fade(if here { 0.22 } else { 0.12 })))
                    })
                    .when(selected, |el| {
                        el.bg(hsla(c.accent.fade(if here { 0.3 } else { 0.22 })))
                    })
                    .when(blame_on, |el| {
                        el.child(self.blame_gutter(number, gutter_w, now))
                    })
                    .child(
                        div()
                            .flex_none()
                            .w(px(number_w))
                            .pr(px(16.))
                            .text_size(px(theme.sizes.time))
                            .text_right()
                            .text_color(hsla(if here { c.ink } else { c.muted }))
                            .child(SharedString::from(number.to_string())),
                    )
                    .child(StyledText::new(row.text).with_highlights(highlights))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |view, event: &MouseDownEvent, window, cx| {
                            view.focus(window, cx);
                            view.listing.set_tree_keys(false);
                            view.remember_file_scroll();
                            view.listing.press_line(number, event.modifiers.shift);
                            cx.notify();
                        }),
                    )
                    .on_mouse_move(cx.listener(move |view, event: &MouseMoveEvent, _, cx| {
                        let held = event.pressed_button == Some(MouseButton::Left);
                        if view.listing.drag_to(number, held) {
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |view, event: &ClickEvent, window, cx| {
                        view.focus(window, cx);
                        view.listing.set_tree_keys(false);
                        view.remember_file_scroll();
                        // Shift only selects: the press already did it.
                        if event.modifiers().shift {
                            return cx.notify();
                        }
                        view.listing.set_cursor(number);
                        if view.listing.blame_on() {
                            view.listing.show_card(number);
                        }
                        if let Some(path) = view.listing.file().map(|file| file.path().to_owned()) {
                            view.load_claims(path, number as usize, cx);
                        }
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect()
    }

    fn blame_toggle(&self, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .flex()
            .flex_none()
            .p(px(3.))
            .gap(px(2.))
            .bg(hsla(c.sidebar))
            .rounded(px(theme.radii.card))
            .children(
                [(false, words::mode_code()), (true, words::mode_blame())].map(|(on, label)| {
                    let active = self.listing.blame_on() == on;
                    crate::views::widgets::pressable(
                        div().id(("project-blame-mode", usize::from(on))),
                        theme,
                        theme.radii.button,
                    )
                    .rounded(px(theme.radii.button))
                    .flex()
                    .items_center()
                    .px(px(10.))
                    .py(px(4.))
                    .text_size(px(s.text_small))
                    .text_color(hsla(if active { c.ink } else { c.muted }))
                    .when(active, |el| el.bg(hsla(c.hover)))
                    .child(label)
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.focus(window, cx);
                        if let Action::SetBlame(on) = view.listing.set_blame(on) {
                            view.apply_blame(on, cx);
                            cx.notify();
                        }
                    }))
                }),
            )
    }

    /// The top line of the file pane: the file's name, what it is, and the buttons.
    pub(super) fn file_bar(&self, file: &OpenFile, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let size = |bytes: u64| project_file::human_bytes(bytes);
        let mut facts = match file {
            OpenFile::Text { lines, .. } => vec![
                words::lines_count(&project_file::grouped(*lines as usize)),
                size(self.data.as_ref().map_or(0, |data| data.bytes)),
            ],
            OpenFile::TooLarge {
                bytes, shown_lines, ..
            } => vec![words::large_file(
                &size(*bytes),
                &project_file::grouped(*shown_lines as usize),
            )],
            OpenFile::Binary { bytes, .. } => {
                vec![words::binary_file().to_owned(), size(*bytes)]
            }
            OpenFile::Image { bytes, .. } => {
                let mut facts = vec![words::image_file().to_owned(), size(*bytes)];
                facts.extend(
                    self.image_size
                        .map(|(width, height)| format!("{width} × {height} px")),
                );
                facts
            }
        };
        if let Some(data) = &self.data {
            facts.push(data.language_name().to_owned());
            if let Some(reason) = data.plain_reason {
                facts.push(words::shown_plain(reason));
            }
            if data.lossy {
                facts.push(words::not_utf8().to_owned());
            }
        }
        let name = file
            .path()
            .rsplit('/')
            .next()
            .unwrap_or(file.path())
            .to_owned();
        let path = file.path().to_owned();
        let line = self.listing.cursor().max(1);
        div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .text_size(px(s.text_small))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .when(self.narrow, |el| {
                        el.child(
                            button(theme, "project-back", words::back_to_files(), false)
                                .flex_none()
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.focus(window, cx);
                                    view.loading = None;
                                    view.notice = None;
                                    view.listing.close_file();
                                    view.drop_file();
                                    cx.notify();
                                })),
                        )
                    })
                    .child(icon(Icon::File, s.icon, c.muted))
                    .child(
                        div()
                            .text_size(px(s.text))
                            .font_weight(FontWeight::SEMIBOLD)
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(c.ink))
                            .child(name),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(c.muted))
                            .child(facts.join(" · ")),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .children(self.notice.clone().map(|notice| {
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(c.warn))
                            .child(notice)
                    }))
                    .when(file.can_blame() && !self.listing.removed(), |el| {
                        el.child(self.blame_toggle(cx))
                    })
                    .when(self.listing.selection().is_some(), |el| {
                        el.child(
                            button(
                                theme,
                                "project-copy-selection",
                                words::copy_selection(),
                                false,
                            )
                            .on_click(cx.listener(
                                |view, _, window, cx| {
                                    view.focus(window, cx);
                                    view.copy_selection(cx);
                                },
                            )),
                        )
                    })
                    .when(!self.listing.removed(), |el| {
                        let path = file.path().to_owned();
                        el.child(
                            button(theme, "project-copy-file", words::copy_file(), false).on_click(
                                cx.listener(move |view, _, _, cx| view.copy_file(path.clone(), cx)),
                            ),
                        )
                    })
                    .child(
                        button(theme, "project-open-editor", words::open_in_editor(), false)
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.open_in_editor(&path, line, cx);
                                cx.notify();
                            })),
                    ),
            )
    }

    fn blame_card(&self, cx: &mut Context<Self>) -> Option<Div> {
        let line = self.listing.card()?;
        let (_, commit) = self.listing.blame().map()?.line(line)?;
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let attribution = self.attribution.get(&commit.sha);
        let title = blame_label(commit, attribution);
        let card = div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_t_1()
            .border_color(hsla(c.line))
            .bg(hsla(c.raised))
            .text_size(px(s.text_small));
        if commit.is_uncommitted() {
            return Some(card.child(title));
        }
        let date = DateTime::from_timestamp(commit.author_time, 0).map_or_else(
            || words::unknown_date().to_owned(),
            |date| {
                date.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            },
        );
        let pin = attribution
            .and_then(|attribution| attribution.origin.job_id())
            .map(|job| {
                let pinned = self.listing.pinned_job() == Some(job);
                let job = (!pinned).then(|| job.to_owned());
                button(
                    theme,
                    "project-pin-job",
                    if pinned {
                        words::unpin_job()
                    } else {
                        words::pin_job()
                    },
                    pinned,
                )
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.focus(window, cx);
                    view.listing.pin_job(job.clone());
                    cx.notify();
                }))
            });
        Some(
            card.child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().truncate().child(title))
                    .child(div().truncate().child(commit.summary.clone()))
                    .child(
                        div()
                            .truncate()
                            .text_color(hsla(c.muted))
                            .child(format!("{} · {date}", commit.sha)),
                    ),
            )
            .children(pin),
        )
    }

    pub(super) fn file_body(&mut self, file: &OpenFile, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        if self.listing.removed() {
            return self.message(words::file_removed()).into_any_element();
        }
        match file {
            OpenFile::Text { lines: 0, .. } => self.message(words::file_empty()).into_any_element(),
            OpenFile::Text { .. } | OpenFile::TooLarge { .. } => {
                let lines = file.line_count() as usize;
                let cell = self.code.cell;
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .font(self.code.font.clone())
                    .text_size(px(cell.font_size))
                    .line_height(px(cell.height))
                    .text_color(hsla(c.text))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|view, _, _, _| view.listing.release_line()),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|view, _, _, _| view.listing.release_line()),
                    )
                    .children(match self.listing.blame() {
                        BlameState::Loading(_) => Some(self.message(words::blaming())),
                        BlameState::Failed(reason) => {
                            Some(self.message(reason.clone()).text_color(hsla(c.warn)))
                        }
                        _ => None,
                    })
                    .child(
                        uniform_list(
                            "project-lines",
                            lines,
                            cx.processor(|view, range, _, cx| view.code_rows(range, cx)),
                        )
                        .with_horizontal_sizing_behavior(
                            ListHorizontalSizingBehavior::Unconstrained,
                        )
                        .track_scroll(&self.file_scroll)
                        .flex_1()
                        .min_h_0(),
                    )
                    .children(self.goto.as_ref().map(|goto| {
                        div()
                            .flex_none()
                            .h(px(s.bar_height))
                            .flex()
                            .items_center()
                            .gap(px(s.pad_small))
                            .px(px(s.pad))
                            .border_t_1()
                            .border_color(hsla(c.line))
                            .bg(hsla(c.raised))
                            .child(
                                div()
                                    .text_color(hsla(c.faint))
                                    .child(words::go_to_line(lines)),
                            )
                            .child(
                                div()
                                    .text_color(hsla(c.text))
                                    .child(format!("{}▏", goto.text())),
                            )
                    }))
                    .children(self.blame_card(cx))
                    .children(render_claims_panel(
                        &self.claims,
                        &theme,
                        &self.code.font,
                        "project-claims",
                        |view, window, cx| {
                            view.focus(window, cx);
                            view.clear_claims(cx);
                        },
                        cx,
                    ))
                    .into_any_element()
            }
            OpenFile::Binary { bytes, path } => {
                let reveal = self.reveal_path(path);
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(s.pad))
                    .child(
                        div()
                            .text_color(hsla(c.muted))
                            .child(words::binary_file_size(&project_file::human_bytes(*bytes))),
                    )
                    .children(reveal.map(|target| {
                        button(&theme, "project-reveal", words::show_in_folder(), false)
                            .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&target)))
                    }))
                    .into_any_element()
            }
            OpenFile::Image { .. } => {
                let fallback = {
                    let faint = hsla(c.faint);
                    move || {
                        div()
                            .text_color(faint)
                            .child(words::image_failed())
                            .into_any_element()
                    }
                };
                let drawn = self.image.draw(|| OpenImageCache::new(cx));
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .p(px(s.pad))
                    .bg(hsla(c.canvas_dot))
                    .children(drawn.map(|(path, cache)| {
                        img(path.to_path_buf())
                            .image_cache(cache)
                            .object_fit(ObjectFit::Contain)
                            .w_full()
                            .h_full()
                            .with_fallback(fallback)
                    }))
                    .into_any_element()
            }
        }
    }

    /// The real path of `relative` for "Show in folder".
    fn reveal_path(&self, relative: &str) -> Option<PathBuf> {
        match &self.source {
            ProjectSource::Workspace(root) => {
                crate::state::open_external::resolve_in(root, relative).ok()
            }
            _ => None,
        }
    }
}

/// Use the terminal family with the Project reader's typography.
const CODE_SIZE: f32 = 13.;
const CODE_LEADING: f32 = 1.75;

pub(super) struct Code {
    pub(super) font: Font,
    pub(super) cell: CellMetrics,
    pub(super) key: Vec<String>,
}

impl Code {
    pub(super) fn new(theme: &Theme, cx: &App) -> Self {
        let t = &theme.terminal;
        let installed: Vec<String> = cx
            .text_system()
            .all_font_names()
            .into_iter()
            .map(|name| name.to_lowercase())
            .collect();
        let family = t
            .font
            .iter()
            .find(|family| installed.contains(&family.to_lowercase()))
            .unwrap_or(&t.font[0]);
        let font = terminal_font(family, cx);
        Self {
            cell: CellMetrics {
                // Terminal measurement rounds to a whole pixel. Keep scrolling in sync with the reader.
                height: CODE_SIZE * CODE_LEADING,
                ..CellMetrics::measure(&font, CODE_SIZE, CODE_LEADING, cx)
            },
            font,
            key: Self::key(theme),
        }
    }

    pub(super) fn key(theme: &Theme) -> Vec<String> {
        theme.terminal.font.clone()
    }
}

/// Lexer tokens kept for the lines around the viewport, so a scroll by a few lines lexes nothing.
#[derive(Default)]
pub(super) struct TokenWindow {
    first: usize,
    rows: Vec<Vec<Token>>,
}

/// Lines lexed beyond the visible range on each side.
const TOKEN_MARGIN: usize = 64;

impl TokenWindow {
    fn covers(&self, range: &Range<usize>) -> bool {
        self.first <= range.start && range.end <= self.first + self.rows.len()
    }

    fn row(&self, line: usize) -> &[Token] {
        line.checked_sub(self.first)
            .and_then(|at| self.rows.get(at))
            .map_or(&[], Vec::as_slice)
    }
}

/// The image cache of one open image file. An `img` without a cache leaves the decoded image in
/// GPUI's asset system and its tiles in the atlas until the app ends; releasing this entity frees
/// both.
#[derive(Default)]
pub(super) struct OpenImageCache(Option<ImageCacheItem>);

impl OpenImageCache {
    fn new(cx: &mut App) -> Entity<Self> {
        let cache = cx.new(|_| Self::default());
        cx.observe_release(&cache, |cache, cx| {
            if let Some(Ok(image)) = cache.0.take().and_then(|item| item.get()) {
                cx.drop_image(image, None);
            }
        })
        .detach();
        cache
    }

    /// Size of the decoded frames; `None` while loading and after a failed load.
    pub(super) fn decoded_bytes(&self) -> Option<u64> {
        let image = self.0.as_ref()?.get()?.ok()?;
        let frames = (0..image.frame_count()).filter_map(|frame| image.as_bytes(frame));
        Some(frames.map(|bytes| bytes.len() as u64).sum())
    }
}

impl ImageCache for OpenImageCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        self.0
            .get_or_insert_with(|| ImageCacheItem::new(resource, cx))
            .use_image(window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_window_covers_only_the_lines_it_lexed() {
        let window = TokenWindow {
            first: 10,
            rows: vec![Vec::new(); 5],
        };
        assert!(window.covers(&(10..15)));
        assert!(window.covers(&(12..13)));
        assert!(!window.covers(&(9..12)));
        assert!(!window.covers(&(14..16)));
        assert!(window.row(9).is_empty() && window.row(40).is_empty());
    }
}

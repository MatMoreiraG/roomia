use super::*;

/// Fixed row height so GPUI's `uniform_list` measures and lays out every Bulletin row evenly.
const BULLETIN_ROW_HEIGHT: f32 = 42.;
/// Single-line summary box height inside a Bulletin row.
const BULLETIN_SUMMARY_HEIGHT: f32 = 20.;

fn bulletin_visible_range(range: Range<usize>, len: usize) -> Range<usize> {
    let start = range.start.min(len);
    let end = range.end.min(len).max(start);
    start..end
}

impl RoomiaApp {
    pub(super) fn memory_bulletin_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let all_entries = self.memory.all_bulletin_entries();
        let entries = self.memory.bulletin_entries();
        let agents = self.memory.bulletin_agents();
        let outcomes = self.memory.bulletin_outcomes();
        let filter = &self.memory.bulletin_filter;
        let about = filter.about.clone();
        let about_focused =
            self.memory_input == super::MemoryInput::Search && self.memory.about_focused;

        let about_input = div()
            .id("memory-bulletin-about")
            .when(self.memory.about_focused, |el| {
                el.track_focus(&self.memory_search_focus)
            })
            .flex_1()
            .min_w(px(160.0))
            .px(px(s.pad_small))
            .h(px(s.button + s.small))
            .flex()
            .items_center()
            .border_1()
            .border_color(hsla(if about_focused { c.accent } else { c.line }))
            .rounded(px(theme.radii.button))
            .text_size(px(13.))
            .text_color(hsla(if about.is_empty() { c.faint } else { c.text }))
            .child(if about.is_empty() {
                words::filter_about_placeholder().to_owned()
            } else {
                about
            })
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.memory.about_focused = true;
                    this.memory_input = super::MemoryInput::Search;
                    this.memory_cursor = this.memory.bulletin_filter.about.chars().count();
                    this.memory_search_focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.memory_input_key(event, cx);
            }));

        let agent_chips = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s.tiny))
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(hsla(c.muted))
                    .pr(px(s.tiny))
                    .child(words::agent_label()),
            )
            .child(
                button(
                    &theme,
                    "memory-bulletin-agent-all",
                    words::all(),
                    filter.agent.is_none(),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.memory.bulletin_filter.agent = None;
                    cx.notify();
                })),
            )
            .children(agents.iter().enumerate().map(|(i, agent)| {
                let active = filter
                    .agent
                    .as_deref()
                    .is_some_and(|wanted| wanted.eq_ignore_ascii_case(agent));
                let target = agent.clone();
                button(
                    &theme,
                    ElementId::NamedInteger("memory-bulletin-agent".into(), i as u64),
                    agent,
                    active,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if active {
                        this.memory.bulletin_filter.agent = None;
                    } else {
                        this.memory.bulletin_filter.agent = Some(target.clone());
                    }
                    cx.notify();
                }))
            }));

        let outcome_chips = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s.tiny))
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(hsla(c.muted))
                    .pr(px(s.tiny))
                    .child(words::outcome_label()),
            )
            .child(
                button(
                    &theme,
                    "memory-bulletin-outcome-all",
                    words::all(),
                    filter.outcome.is_none(),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.memory.bulletin_filter.outcome = None;
                    cx.notify();
                })),
            )
            .children(outcomes.iter().enumerate().map(|(i, outcome)| {
                let active = filter
                    .outcome
                    .as_deref()
                    .is_some_and(|wanted| wanted.eq_ignore_ascii_case(outcome));
                let target = outcome.clone();
                button(
                    &theme,
                    ElementId::NamedInteger("memory-bulletin-outcome".into(), i as u64),
                    outcome,
                    active,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if active {
                        this.memory.bulletin_filter.outcome = None;
                    } else {
                        this.memory.bulletin_filter.outcome = Some(target.clone());
                    }
                    cx.notify();
                }))
            }));

        let filters_bar = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .pb(px(11.))
            .border_b_1()
            .border_color(hsla(c.line))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.small))
                    .child(about_input)
                    .when(filter.is_active(), |el| {
                        el.child(
                            button(&theme, "memory-bulletin-clear", words::clear(), false)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.memory.bulletin_filter.clear();
                                    this.memory_cursor = 0;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(agent_chips)
            .child(outcome_chips);

        let content = if all_entries.is_empty() {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(note_message(&theme, words::no_sessions()))
                .into_any_element()
        } else if entries.is_empty() {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(note_message(&theme, words::no_matching_sessions()))
                .into_any_element()
        } else {
            uniform_list(
                "memory-bulletin-list",
                entries.len(),
                cx.processor(|this, range: Range<usize>, _window: &mut Window, cx| {
                    this.memory_bulletin_rows(range, cx)
                }),
            )
            .flex_1()
            .min_h_0()
            .w_full()
            .into_any_element()
        };

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .p(px(21.))
            .child(
                div()
                    .flex_none()
                    .text_size(px(21.))
                    .font_weight(FontWeight::BOLD)
                    .mb(px(14.))
                    .child(words::view_bulletin()),
            )
            .child(filters_bar)
            .child(content)
            .into_any_element()
    }

    fn memory_bulletin_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let entries = self.memory.bulletin_entries();
        let notes = self.memory.notes();
        let links = self.memory.note_links();
        let range = bulletin_visible_range(range, entries.len());
        entries[range]
            .iter()
            .map(|entry| {
                let target = entry.target();
                let tone = if entry.is_leader {
                    c.accent
                } else {
                    outcome_color(outcome_tone(&entry.outcome), &theme)
                };
                let outcome_label = if entry.outcome.is_empty() {
                    "—".to_owned()
                } else {
                    entry.outcome.clone()
                };
                let summary_el =
                    linked_inline(&entry.summary, entry.index, links, notes, &theme, cx);
                div()
                    .id(ElementId::NamedInteger(
                        "memory-bulletin-row".into(),
                        entry.index as u64,
                    ))
                    .h(px(BULLETIN_ROW_HEIGHT))
                    .w_full()
                    .flex_none()
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(13.))
                    .border_b_1()
                    .border_color(hsla(c.line))
                    .cursor_pointer()
                    .hover(|style| style.bg(hsla(c.hover)))
                    .child(
                        div()
                            .flex_none()
                            .w(px(86.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(13.))
                            .text_color(hsla(c.faint))
                            .child(entry.date.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(90.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(13.))
                            .text_color(hsla(c.muted))
                            .child(if entry.agent.is_empty() {
                                "—".to_owned()
                            } else {
                                entry.agent.clone()
                            }),
                    )
                    .child(pill(
                        &theme,
                        outcome_label,
                        tone,
                        tone.alpha(theme.opacity.pill_soft),
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(BULLETIN_SUMMARY_HEIGHT))
                            .line_height(px(BULLETIN_SUMMARY_HEIGHT))
                            .overflow_hidden()
                            .text_size(px(13.))
                            .text_color(hsla(c.text))
                            .child(summary_el),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_bulletin_target(target.clone(), cx);
                    }))
                    .into_any_element()
            })
            .collect()
    }

    fn open_bulletin_target(&mut self, target: memory::BulletinTarget, cx: &mut Context<Self>) {
        self.memory_input = super::MemoryInput::None;
        match target {
            memory::BulletinTarget::Job(id) => {
                self.jobs.close_diff();
                self.open_queued_job(&id, cx);
                cx.notify();
            }
            memory::BulletinTarget::Note(path) => {
                self.memory.open_link(&path);
                cx.notify();
            }
        }
    }
}

fn outcome_color(tone: OutcomeTone, theme: &crate::theme::Theme) -> Color {
    match tone {
        OutcomeTone::Good => theme.colors.good,
        OutcomeTone::Warn => theme.colors.warn,
        OutcomeTone::Bad => theme.colors.bad,
        OutcomeTone::Neutral => theme.colors.faint,
    }
}

#[cfg(test)]
mod tests {
    use super::bulletin_visible_range;

    #[test]
    #[allow(clippy::reversed_empty_ranges)] // A reversed range is one of the cases.
    fn visible_range_clamps_to_entry_count() {
        assert_eq!(bulletin_visible_range(0..5, 0), 0..0);
        assert_eq!(bulletin_visible_range(3..8, 0), 0..0);
        assert_eq!(bulletin_visible_range(10..25, 100), 10..25);
        assert_eq!(bulletin_visible_range(8..20, 12), 8..12);
        assert_eq!(bulletin_visible_range(20..30, 12), 12..12);
        assert_eq!(bulletin_visible_range(10..5, 12), 10..10);
    }
}

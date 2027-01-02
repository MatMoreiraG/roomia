use roomia_i18n::t;

use super::super::widgets::{agent_icon, wrapped_tip};
use super::*;
use crate::state::{icon_style, room::program_of};

/// Fixed row height so GPUI's `uniform_list` measures and lays out every Bulletin row evenly.
const BULLETIN_ROW_HEIGHT: f32 = 42.;
/// Single-line summary box height inside a Bulletin row.
const BULLETIN_SUMMARY_HEIGHT: f32 = 20.;
/// Height of the heading line; the Filter button fits in it so the rows start where the mockup's do.
const BULLETIN_HEADING_HEIGHT: f32 = 24.;
/// Widest the hover detail of a row grows before its text wraps.
const BULLETIN_DETAIL_WIDTH: f32 = 520.;

fn filter_label() -> &'static str {
    t("memory.bulletin_filter", "Filter")
}

fn about_chip(term: &str) -> String {
    t("memory.bulletin_about_chip", "About: {term}").replace("{term}", term)
}

fn bulletin_visible_range(range: Range<usize>, len: usize) -> Range<usize> {
    let start = range.start.min(len);
    let end = range.end.min(len).max(start);
    start..end
}

/// A summary without its Markdown markup, on one line. `[[wiki links]]` stay for
/// [`linked_inline`]; underscores stay because file and symbol names use them.
fn readable_summary(text: &str) -> String {
    let mut rest = text.trim_start_matches(['#', '>', ' ']);
    rest = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .unwrap_or(rest);
    let plain = rest.replace("**", "").replace('`', "");
    let mut out = String::with_capacity(plain.len());
    let mut rest = plain.as_str();
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let tail = &rest[open..];
        if tail.starts_with("[[") {
            let end = tail.find("]]").map_or(tail.len(), |end| end + 2);
            out.push_str(&tail[..end]);
            rest = &tail[end..];
            continue;
        }
        let link = tail.find("](").and_then(|middle| {
            let label = &tail[1..middle];
            let close = tail[middle..].find(')')?;
            (!label.contains('[')).then_some((label, middle + close + 1))
        });
        match link {
            Some((label, end)) => {
                out.push_str(label);
                rest = &tail[end..];
            }
            None => {
                out.push('[');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The raw outcome as a row shows it: `timed_out` reads "Timed out".
fn state_label(outcome: &str) -> String {
    let words = outcome.trim().replace(['_', '-'], " ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "—".to_owned(),
    }
}

/// What a row's hover detail says: date, raw outcome, source and the full summary.
fn entry_detail(date: &str, outcome: &str, path: &str, summary: &str) -> String {
    let labelled = format!("{} {outcome}", words::outcome_label());
    let outcome = (!outcome.is_empty()).then_some(labelled);
    [Some(date.to_owned()), outcome, Some(path.to_owned())]
        .into_iter()
        .flatten()
        .filter(|line| !line.is_empty())
        .chain([String::new(), summary.to_owned()])
        .collect::<Vec<_>>()
        .join("\n")
}

/// The mockup's colour for a provider's role, as in the Quota panel.
fn provider_color(theme: &crate::theme::Theme, program: &str) -> Color {
    let c = &theme.colors;
    match program {
        "claude" => c.coral,
        "codex" => c.teal,
        "agy" | "gemini" => c.blue,
        "opencode" => c.purple,
        _ => theme.tint(program),
    }
}

impl RoomiaApp {
    pub(super) fn memory_bulletin_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let all_entries = self.memory.all_bulletin_entries();
        let entries = self.memory.bulletin_entries();
        let filter = &self.memory.bulletin_filter;
        // The filter panel is open while its "about" input owns the search focus.
        let open = self.memory.about_focused;

        let toggle = button(&theme, "memory-bulletin-filters", filter_label(), false)
            .h(px(BULLETIN_HEADING_HEIGHT))
            .py(px(0.))
            .text_size(px(13.))
            .when(open, |el| el.bg(hsla(c.hover)).text_color(hsla(c.ink)))
            .on_click(cx.listener(move |this, _, window, cx| {
                if open {
                    this.memory.about_focused = false;
                    this.memory_input = super::MemoryInput::None;
                } else {
                    this.memory.about_focused = true;
                    this.memory_input = super::MemoryInput::Search;
                    this.memory_cursor = this.memory.bulletin_filter.about.chars().count();
                    this.memory_search_focus.focus(window, cx);
                }
                cx.notify();
            }));

        let heading = div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.gap))
            .h(px(BULLETIN_HEADING_HEIGHT))
            .child(
                div()
                    .line_height(px(BULLETIN_HEADING_HEIGHT))
                    .text_size(px(s.h2))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .child(words::view_bulletin()),
            )
            .child(toggle);

        let filters = if open {
            Some(self.memory_bulletin_filters(cx))
        } else if filter.is_active() {
            Some(self.memory_bulletin_active_filters(cx))
        } else {
            None
        };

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
            .p(px(s.page_pad))
            .child(heading)
            .children(filters.map(|panel| panel.mt(px(s.small))))
            .child(content)
            .into_any_element()
    }

    /// The opened filter panel: the "about" search and the agent and outcome choices.
    fn memory_bulletin_filters(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let agents = self.memory.bulletin_agents();
        let outcomes = self.memory.bulletin_outcomes();
        let filter = &self.memory.bulletin_filter;
        let about = filter.about.clone();
        let about_focused =
            self.memory_input == super::MemoryInput::Search && self.memory.about_focused;

        let about_input = div()
            .id("memory-bulletin-about")
            .track_focus(&self.memory_search_focus)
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

        div()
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
            .child(outcome_chips)
    }

    /// The filters in force while the panel is closed, each removed by a click.
    fn memory_bulletin_active_filters(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let filter = &self.memory.bulletin_filter;
        let chip = |id: &'static str, text: String| {
            button(&theme, id, format!("{text} ×"), false).text_size(px(s.text_small))
        };
        let about = filter.about.trim();

        div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s.tiny))
            .pb(px(s.small))
            .children(filter.agent.as_ref().map(|agent| {
                chip(
                    "memory-bulletin-remove-agent",
                    format!("{} {agent}", words::agent_label()),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.memory.bulletin_filter.agent = None;
                    cx.notify();
                }))
            }))
            .children(filter.outcome.as_ref().map(|outcome| {
                chip(
                    "memory-bulletin-remove-outcome",
                    format!("{} {outcome}", words::outcome_label()),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.memory.bulletin_filter.outcome = None;
                    cx.notify();
                }))
            }))
            .children((!about.is_empty()).then(|| {
                chip("memory-bulletin-remove-about", about_chip(about)).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.memory.bulletin_filter.about.clear();
                        this.memory_cursor = 0;
                        cx.notify();
                    },
                ))
            }))
    }

    fn memory_bulletin_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let font = self.fonts.ui.clone();
        let entries = self.memory.bulletin_entries();
        let notes = self.memory.notes();
        let links = self.memory.note_links();
        let range = bulletin_visible_range(range, entries.len());
        entries[range]
            .iter()
            .map(|entry| {
                let target = entry.target();
                let tone = match outcome_tone(&entry.outcome) {
                    tone @ (OutcomeTone::Warn | OutcomeTone::Bad) => outcome_color(tone, &theme),
                    OutcomeTone::Good | OutcomeTone::Neutral => c.muted,
                };
                let program = program_of(&entry.agent);
                let summary = readable_summary(&entry.summary);
                let summary_el = if summary.contains("[[") {
                    linked_inline(&summary, entry.index, links, notes, &theme, cx)
                } else {
                    div().truncate().child(summary).into_any_element()
                };
                let detail = entry_detail(&entry.date, &entry.outcome, &entry.path, &entry.summary);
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
                    .gap(px(9.))
                    .rounded(px(theme.radii.row))
                    .border_b_1()
                    .border_color(hsla(c.line))
                    .cursor_pointer()
                    .hover(|style| style.bg(hsla(c.hover)))
                    .tooltip(wrapped_tip(
                        detail.into(),
                        theme.clone(),
                        font.clone(),
                        BULLETIN_DETAIL_WIDTH,
                    ))
                    .child(agent_icon(
                        icon_style::icon(&theme, &entry.agent, program),
                        18.,
                        provider_color(&theme, program),
                    ))
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(120.))
                            .truncate()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.muted))
                            .child(if entry.agent.is_empty() {
                                "—".to_owned()
                            } else {
                                entry.agent.clone()
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(BULLETIN_SUMMARY_HEIGHT))
                            .line_height(px(BULLETIN_SUMMARY_HEIGHT))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(13.))
                            .text_color(hsla(c.muted))
                            .child(summary_el),
                    )
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(160.))
                            .truncate()
                            .text_size(px(13.))
                            .text_color(hsla(tone))
                            .child(state_label(&entry.outcome)),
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
    use super::{bulletin_visible_range, entry_detail, readable_summary, state_label};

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

    #[test]
    fn summaries_lose_markup_and_keep_wiki_links_and_names() {
        assert_eq!(
            readable_summary("## **Fixed** `my_fn` in [the guide](docs/a.md)\nnow"),
            "Fixed my_fn in the guide now"
        );
        assert_eq!(
            readable_summary("- See [[notes/Camera|camera]] and [1]"),
            "See [[notes/Camera|camera]] and [1]"
        );
        assert_eq!(readable_summary("open [[broken"), "open [[broken");
    }

    #[test]
    fn states_read_as_words() {
        assert_eq!(state_label("timed_out"), "Timed out");
        assert_eq!(state_label("landed"), "Landed");
        assert_eq!(state_label(""), "—");
    }

    #[test]
    fn row_detail_keeps_date_outcome_source_and_full_text() {
        let detail = entry_detail("2026-12-09", "done", "sessions/a.md", "**All** of it");
        assert!(detail.starts_with("2026-12-09\n"));
        assert!(detail.contains("done\nsessions/a.md\n\n**All** of it"));
        assert_eq!(entry_detail("", "", "a.md", "text"), "a.md\n\ntext");
    }
}

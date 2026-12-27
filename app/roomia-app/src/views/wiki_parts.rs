//! The Memory tab's wiki parts screen: pick parts and an agent, with a running token total.

use std::path::Path;

use chrono::Utc;
use gpui::{
    AnyElement, Context, ElementId, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Styled, div, prelude::*, px,
};
use roomia_core::vault::{
    garden::ReviewAgent,
    parts::{Part, ROOT_PART, State},
};

use super::{
    RoomiaApp,
    memory::words as memory_words,
    room_menu::check_box,
    widgets::{button, hsla, toggle},
};
use crate::{
    state::{
        memory::{MemoryView, thousands},
        memory_read,
        wiki_parts::{WikiRead, age},
    },
    theme::Color,
};

mod words {
    use roomia_i18n::t;

    pub fn title() -> &'static str {
        t("wiki_parts.title", "Wiki parts")
    }
    pub fn switch_label() -> &'static str {
        t("wiki_parts.switch_label", "Wiki for this room")
    }
    pub fn off() -> &'static str {
        t("wiki_parts.off", "The wiki is off. Memory keeps working.")
    }
    pub fn listing() -> &'static str {
        t("wiki_parts.listing", "Listing the parts (no agent is called)...")
    }
    pub fn no_parts() -> &'static str {
        t("wiki_parts.no_parts", "No source to explain in this project.")
    }
    pub fn root_files() -> &'static str {
        t("wiki_parts.root_files", "Files at the root")
    }
    pub fn tokens(tokens: &str) -> String {
        t("wiki_parts.tokens", "~{tokens} tokens").replace("{tokens}", tokens)
    }
    pub fn up_to_date() -> &'static str {
        t("wiki_parts.up_to_date", "up to date")
    }
    pub fn never_done() -> &'static str {
        t("wiki_parts.never_done", "never done")
    }
    pub fn total(count: &str, tokens: &str) -> String {
        t("wiki_parts.total", "Checked: {count} parts, ~{tokens} tokens")
            .replace("{count}", count)
            .replace("{tokens}", tokens)
    }
    pub fn no_agent() -> &'static str {
        t("wiki_parts.no_agent", "No installed, enabled agent")
    }
    pub fn generate() -> &'static str {
        t("wiki_parts.generate", "Generate")
    }
    pub fn generate_unavailable() -> &'static str {
        t(
            "wiki_parts.generate_unavailable",
            "Generating is not available yet: the command does not exist.",
        )
    }
}

impl RoomiaApp {
    /// The header button: opens the screen and reads it again, or goes back to the notes.
    pub(super) fn toggle_wiki_parts(&mut self, cx: &mut Context<Self>) {
        if self.memory.view == MemoryView::Wiki {
            self.memory.set_view(MemoryView::Notes);
            cx.notify();
            return;
        }
        if self.shell.selected().is_none() {
            return;
        }
        self.memory.set_view(MemoryView::Wiki);
        self.read_wiki_parts(None, cx);
    }

    /// Reads the screen on a background thread, first writing the wiki setting when `turn` asks
    /// for it. No agent is called.
    fn read_wiki_parts(&mut self, turn: Option<bool>, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let request = self.memory.wiki.start();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    turn.map_or(Ok(()), |on| memory_read::set_wiki(&room, on))
                        .and_then(|()| memory_read::wiki_parts(&room))
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.memory.wiki.finish(request, result);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn wiki_parts_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let read = self.memory.wiki.read();
        let on = match read {
            Some(Ok(WikiRead::On { .. })) => Some(true),
            Some(Ok(WikiRead::Off)) => Some(false),
            _ => None,
        };
        let header = div()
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
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(words::title()),
            )
            .when_some(on, |el, on| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(words::switch_label()),
                )
                .child(
                    toggle(&theme, "memory-wiki-switch", on).on_click(
                        cx.listener(move |this, _, _, cx| this.read_wiki_parts(Some(!on), cx)),
                    ),
                )
            });
        let column = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header);
        let message = |text: &str, color: Color| {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .px(px(s.pad))
                .text_size(px(s.text_small))
                .text_color(hsla(color))
                .child(text.to_owned())
        };
        match read {
            None => column.child(message(words::listing(), c.faint)),
            Some(Err(error)) => column.child(message(error, c.bad)),
            Some(Ok(WikiRead::Off)) => column.child(message(words::off(), c.faint)),
            Some(Ok(WikiRead::On { listing, agents })) => column
                .child(if listing.parts.is_empty() {
                    message(words::no_parts(), c.faint).into_any_element()
                } else {
                    self.wiki_part_rows(&listing.parts, cx)
                })
                .child(self.wiki_footer(listing.parts.len(), agents, cx)),
        }
        .into_any_element()
    }

    fn wiki_part_rows(&self, parts: &[Part], cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let now = Utc::now();
        div()
            .id("memory-wiki-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .children(parts.iter().enumerate().map(|(index, part)| {
                let name = part.name.clone();
                let label = if part.name == ROOT_PART {
                    words::root_files().to_owned()
                } else {
                    part.name.clone()
                };
                let (state, color) = match part.state {
                    State::NeverDone => (words::never_done().to_owned(), c.faint),
                    State::UpToDate => (words::up_to_date().to_owned(), c.good),
                    State::OutOfDate { since } => (age(since, now), c.warn),
                };
                div()
                    .id(ElementId::NamedInteger(
                        "memory-wiki-part".into(),
                        index as u64,
                    ))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .px(px(s.pad))
                    .py(px(s.tiny))
                    .text_size(px(s.text_small))
                    .cursor_pointer()
                    .hover(|style| style.bg(hsla(c.hover)))
                    .child(check_box(
                        &theme,
                        Some(self.memory.wiki.is_chosen(&part.name)),
                    ))
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .child(
                        div()
                            .flex_none()
                            .text_color(hsla(c.muted))
                            .child(words::tokens(&thousands(part.tokens))),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(s.button * 4.0))
                            .flex()
                            .justify_end()
                            .text_color(hsla(color))
                            .child(state),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.memory.wiki.toggle(&name);
                        cx.notify();
                    }))
            }))
            .into_any_element()
    }

    /// The running total, the agent pick and the Generate button, disabled until there is a
    /// command for it to run.
    fn wiki_footer(
        &self,
        all: usize,
        agents: &[ReviewAgent],
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let (count, tokens) = self.memory.wiki.total();
        let picks = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s.tiny))
            .child(
                div()
                    .pr(px(s.tiny))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(memory_words::agent_label()),
            )
            .children(agents.iter().enumerate().map(|(index, agent)| {
                let mut label = if agent.quota_left {
                    agent.agent.clone()
                } else {
                    memory_words::agent_no_quota(&agent.agent)
                };
                if agent.leader {
                    label.push_str(memory_words::agent_leader_suffix());
                }
                let name = agent.agent.clone();
                button(
                    &theme,
                    ElementId::NamedInteger("memory-wiki-agent".into(), index as u64),
                    label,
                    self.memory.wiki.agent() == Some(agent.agent.as_str()),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.memory.wiki.pick_agent(&name);
                    cx.notify();
                }))
            }))
            .when(agents.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(words::no_agent()),
                )
            });
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_t_1()
            .border_color(hsla(c.line))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(words::total(&format!("{count}/{all}"), &thousands(tokens))),
            )
            .child(picks)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(
                        button(&theme, "memory-wiki-generate", words::generate(), false)
                            .cursor_default()
                            .text_color(hsla(c.faint)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.faint))
                            .child(words::generate_unavailable()),
                    ),
            )
    }
}

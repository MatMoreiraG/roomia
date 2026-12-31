//! The Memory tab's wiki parts screen: pick parts and an agent, with a running token total,
//! and generate their pages.

use std::{
    path::Path,
    sync::{Arc, Mutex},
};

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
    memory::{NOTE_REFRESH_POLL, words as memory_words},
    room_menu::check_box,
    widgets::{button, hsla, toggle},
};
use crate::{
    state::{
        memory::{MemoryView, thousands},
        memory_read,
        wiki_parts::{ExplainDone, WikiChange, WikiRead, age, coverage},
    },
    theme::Color,
};

mod words {
    use roomia_i18n::t;

    pub fn title() -> &'static str {
        t("wiki_parts.title", "Wiki parts")
    }
    pub fn auto_update() -> &'static str {
        t(
            "wiki_parts.auto_update",
            "Update after each landed job (spends quota)",
        )
    }
    pub fn switch_label() -> &'static str {
        t("wiki_parts.switch_label", "Wiki for this room")
    }
    pub fn off() -> &'static str {
        t("wiki_parts.off", "The wiki is off. Memory keeps working.")
    }
    pub fn listing() -> &'static str {
        t(
            "wiki_parts.listing",
            "Listing the parts (no agent is called)...",
        )
    }
    pub fn no_parts() -> &'static str {
        t(
            "wiki_parts.no_parts",
            "No source to explain in this project.",
        )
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
    pub fn coverage(done: &str, total: &str) -> String {
        t("wiki_parts.coverage", "Explained: {done}/{total} parts")
            .replace("{done}", done)
            .replace("{total}", total)
    }
    pub fn total(count: &str, tokens: &str) -> String {
        t(
            "wiki_parts.total",
            "Checked: {count} parts, ~{tokens} tokens",
        )
        .replace("{count}", count)
        .replace("{tokens}", tokens)
    }
    pub fn no_agent() -> &'static str {
        t("wiki_parts.no_agent", "No installed, enabled agent")
    }
    pub fn generate() -> &'static str {
        t("wiki_parts.generate", "Generate")
    }
    pub fn stop() -> &'static str {
        t("wiki_parts.stop", "Stop")
    }
    pub fn pick_first() -> &'static str {
        t("wiki_parts.pick_first", "Check parts and pick an agent.")
    }
    pub fn starting() -> &'static str {
        t("wiki_parts.starting", "Starting...")
    }
    pub fn calling(number: usize, total: usize) -> String {
        t("wiki_parts.calling", "Call {number} of {total}...")
            .replace("{number}", &number.to_string())
            .replace("{total}", &total.to_string())
    }
    pub fn stopping() -> &'static str {
        t("wiki_parts.stopping", "Stopping after the current call...")
    }
    pub fn running_elsewhere() -> &'static str {
        t(
            "wiki_parts.running_elsewhere",
            "Generate is running in another room.",
        )
    }
    pub fn done(made: usize, pages: usize, claims: usize) -> String {
        t(
            "wiki_parts.done",
            "Done: {made} calls, {pages} pages, {claims} claims.",
        )
        .replace("{made}", &made.to_string())
        .replace("{pages}", &pages.to_string())
        .replace("{claims}", &claims.to_string())
    }
    pub fn stopped(made: usize, pages: usize, claims: usize, left: usize) -> String {
        t(
            "wiki_parts.stopped",
            "Stopped: {made} calls, {pages} pages, {claims} claims; {left} calls left.",
        )
        .replace("{made}", &made.to_string())
        .replace("{pages}", &pages.to_string())
        .replace("{claims}", &claims.to_string())
        .replace("{left}", &left.to_string())
    }
}

/// Where the thread of a run leaves how it ended.
type ExplainOutcome = Arc<Mutex<Option<Result<ExplainDone, String>>>>;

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
    fn read_wiki_parts(&mut self, turn: Option<WikiChange>, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let request = self.memory.wiki.start();
        let turned = matches!(turn, Some(WikiChange::Wiki(_)));
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    turn.map_or(Ok(()), |change| memory_read::set_wiki(&room, &change))
                        .and_then(|()| memory_read::wiki_parts(&room))
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.memory.wiki.finish(request, result);
                if turned {
                    // The pages join or leave the tree, the search and the graph now.
                    app.read_memory(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Picks the writer and saves it for the room, so automatic updates use it too.
    fn pick_wiki_agent(&mut self, name: &str, cx: &mut Context<Self>) {
        self.memory.wiki.pick_agent(name);
        self.save_wiki_writer(WikiChange::Agent(name.to_owned()), cx);
    }

    /// Picks the writer's model and saves both for the room.
    fn pick_wiki_model(&mut self, model: Option<String>, cx: &mut Context<Self>) {
        self.memory.wiki.pick_model(model.clone());
        if let Some(agent) = self.memory.wiki.agent().map(str::to_owned) {
            self.save_wiki_writer(WikiChange::Model { agent, model }, cx);
        }
    }

    fn save_wiki_writer(&mut self, change: WikiChange, cx: &mut Context<Self>) {
        if let Some(room) = self.shell.selected().map(Path::to_owned) {
            cx.background_executor()
                .spawn(async move {
                    if let Err(error) = memory_read::set_wiki(&room, &change) {
                        eprintln!("Warning: could not save the wiki agent: {error}");
                    }
                })
                .detach();
        }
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
                    toggle(&theme, "memory-wiki-switch", on).on_click(cx.listener(
                        move |this, _, _, cx| this.read_wiki_parts(Some(WikiChange::Wiki(!on)), cx),
                    )),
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
            Some(Ok(WikiRead::On {
                listing,
                agents,
                auto_update,
                ..
            })) => {
                let auto = *auto_update;
                let auto_row = div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .px(px(s.pad))
                    .py(px(s.pad_small))
                    .border_b_1()
                    .border_color(hsla(c.line))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(div().flex_1().min_w_0().child(words::auto_update()))
                    .child(
                        toggle(&theme, "memory-wiki-auto", auto).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.read_wiki_parts(Some(WikiChange::AutoUpdate(!auto)), cx)
                            },
                        )),
                    );
                let column = column.child(auto_row);
                // With nothing to explain the footer's buttons would do nothing: the reason
                // stands alone.
                if listing.parts.is_empty() {
                    column.child(message(words::no_parts(), c.faint))
                } else {
                    column
                        .child(self.wiki_part_rows(&listing.parts, cx))
                        .child(self.wiki_footer(&listing.parts, agents, cx))
                }
            }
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

    /// Generate: `roomia vault explain --apply` for the checked parts on a background thread,
    /// its progress drawn each second, the screen and the notes read again at the end.
    fn generate_wiki(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let Some(request) = self.memory.wiki.start_run(&room) else {
            return;
        };
        let binary = self.roomia.clone();
        cx.spawn(async move |this, cx| {
            let outcome: ExplainOutcome = Arc::default();
            let run_outcome = outcome.clone();
            cx.background_executor()
                .spawn(async move {
                    let result = memory_read::run_explain(binary, &room, &request);
                    if let Ok(mut slot) = run_outcome.lock() {
                        *slot = Some(result);
                    }
                })
                .detach();
            let Ok(presence) = this.read_with(cx, |app, _| app.presence.clone()) else {
                return;
            };
            loop {
                presence
                    .beat(NOTE_REFRESH_POLL, cx.background_executor())
                    .await;
                let ended = outcome.lock().ok().and_then(|mut slot| slot.take());
                let alive = this.update(cx, |app, cx| {
                    cx.notify();
                    let Some(result) = ended else {
                        return true;
                    };
                    if app.memory.wiki.finish_run(result, app.shell.selected()) {
                        if app.memory.view == MemoryView::Wiki {
                            app.read_wiki_parts(None, cx);
                        }
                        app.read_memory(cx);
                    }
                    false
                });
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// The Generate button, or Stop while a run of this room goes, and what became of it.
    fn wiki_run_row(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let wiki = &self.memory.wiki;
        let (action, note, color) = match wiki.run() {
            Some((room, control)) if Some(room) == self.shell.selected() => {
                let stop = button(&theme, "memory-wiki-stop", words::stop(), false);
                if control.stopped() {
                    let stop = stop.cursor_default().text_color(hsla(c.faint));
                    (stop, words::stopping().to_owned(), c.muted)
                } else {
                    let stop = stop.on_click(cx.listener(|this, _, _, cx| {
                        this.memory.wiki.stop_run();
                        cx.notify();
                    }));
                    let note = control.call().map_or_else(
                        || words::starting().to_owned(),
                        |(number, total)| words::calling(number, total),
                    );
                    (stop, note, c.muted)
                }
            }
            run => {
                let generate = button(&theme, "memory-wiki-generate", words::generate(), false);
                let ready = run.is_none() && wiki.total().0 > 0 && wiki.agent().is_some();
                let generate = if ready {
                    generate.on_click(cx.listener(|this, _, _, cx| this.generate_wiki(cx)))
                } else {
                    generate.cursor_default().text_color(hsla(c.faint))
                };
                let (note, color) = match wiki.ended() {
                    _ if run.is_some() => (words::running_elsewhere().to_owned(), c.faint),
                    Some(Ok(done)) if done.stopped => (
                        words::stopped(done.made, done.pages, done.claims, done.left),
                        c.warn,
                    ),
                    Some(Ok(done)) => (words::done(done.made, done.pages, done.claims), c.good),
                    Some(Err(error)) => (error.clone(), c.bad),
                    None if ready => (String::new(), c.faint),
                    None => (words::pick_first().to_owned(), c.faint),
                };
                (generate, note, color)
            }
        };
        div()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .child(action)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(s.text_small))
                    .text_color(hsla(color))
                    .child(note),
            )
    }

    /// The coverage, the running total, the agent pick and Generate.
    fn wiki_footer(
        &self,
        parts: &[Part],
        agents: &[ReviewAgent],
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let (count, tokens) = self.memory.wiki.total();
        let (done, eligible) = coverage(parts);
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
                .on_click(cx.listener(move |this, _, _, cx| this.pick_wiki_agent(&name, cx)))
            }))
            .when(agents.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(words::no_agent()),
                )
            });
        let models = agents
            .iter()
            .find(|agent| self.memory.wiki.agent() == Some(agent.agent.as_str()))
            .map(|agent| {
                self.model_picks(
                    "memory-wiki-model",
                    agent,
                    self.memory.wiki.model(),
                    Self::pick_wiki_model,
                    cx,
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
                    .flex()
                    .items_center()
                    .gap(px(s.tiny))
                    .font_weight(FontWeight::SEMIBOLD)
                    .when(eligible > 0, |el| {
                        el.child(words::coverage(&done.to_string(), &eligible.to_string()))
                    })
                    .child(
                        div()
                            .font_weight(FontWeight::NORMAL)
                            .text_color(hsla(c.muted))
                            .child(words::total(
                                &format!("{count}/{eligible}"),
                                &thousands(tokens),
                            )),
                    ),
            )
            .child(picks)
            .when_some(models, |el, models| el.child(models))
            .child(self.wiki_run_row(cx))
    }
}

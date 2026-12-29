//! The review threads of one pull request, each with its own reply draft. A draft is dropped only
//! after GitHub confirms the reply. `gh` runs on background threads.

use std::{collections::HashMap, sync::Arc};

use gpui::{
    AnyElement, Context, FocusHandle, FontWeight, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, ParentElement, Render, Styled, Task, Window, div, prelude::*, px,
};
use roomia_core::github::{Github, ReviewThread};

use crate::{
    state::line_input::{self, LineInput, Outcome},
    theme::Theme,
    views::widgets::{button, hsla},
};

mod words {
    use roomia_i18n::t;

    pub fn could_not_load(error: &str) -> String {
        t(
            "pull_threads.could_not_load",
            "Could not read the review threads: {error}",
        )
        .replace("{error}", error)
    }
    pub fn empty() -> &'static str {
        t(
            "pull_threads.empty",
            "This pull request has no review threads.",
        )
    }
    pub fn loading() -> &'static str {
        t("pull_threads.loading", "Reading review threads…")
    }
    pub fn refresh() -> &'static str {
        t("pull_threads.refresh", "Refresh")
    }
    pub fn reply() -> &'static str {
        t("pull_threads.reply", "Reply")
    }
    pub fn reply_failed(error: &str) -> String {
        t(
            "pull_threads.reply_failed",
            "The reply was not confirmed: {error}. Your draft is kept. Check the thread after it refreshes before sending again.",
        )
        .replace("{error}", error)
    }
    pub fn reply_placeholder() -> &'static str {
        t(
            "pull_threads.reply_placeholder",
            "Write a reply. Enter sends.",
        )
    }
    pub fn send() -> &'static str {
        t("pull_threads.send", "Send")
    }
    pub fn sending() -> &'static str {
        t("pull_threads.sending", "Sending…")
    }
    pub fn unknown_author() -> &'static str {
        t("pull_threads.unknown_author", "Unknown author")
    }
}

#[derive(Default)]
struct Reply {
    input: LineInput,
    sending: bool,
    /// A send failed and may still have landed: no retry until the threads are read again.
    stale: bool,
    error: Option<String>,
}

/// Reply drafts by the root comment of their thread.
#[derive(Default)]
struct Drafts(HashMap<u64, Reply>);

impl Drafts {
    /// The text is frozen while it is being sent, so success cannot discard later typing.
    fn key(&mut self, root: u64, key: &str, typed: Option<&str>) -> Outcome {
        let reply = self.0.entry(root).or_default();
        if !reply.sending {
            reply.input.key(key, typed)
        } else if key == "escape" {
            Outcome::Cancel
        } else {
            Outcome::Edited
        }
    }

    /// The body to send, or `None` when there is nothing to send or it may not be sent now.
    fn begin_send(&mut self, root: u64) -> Option<String> {
        let reply = self.0.get_mut(&root)?;
        let body = reply.input.text();
        if reply.sending || reply.stale || body.trim().is_empty() {
            return None;
        }
        reply.sending = true;
        reply.error = None;
        Some(body)
    }

    fn finish(&mut self, root: u64, result: Result<(), String>) {
        match result {
            Ok(()) => {
                self.0.remove(&root);
            }
            Err(error) => {
                let reply = self.0.entry(root).or_default();
                reply.sending = false;
                reply.stale = true;
                reply.error = Some(error);
            }
        }
    }

    fn refreshed(&mut self) {
        for reply in self.0.values_mut() {
            reply.stale = false;
        }
    }
}

pub(super) struct PullThreads {
    theme: Arc<Theme>,
    github: Github,
    number: u64,
    /// The last successful read, kept on screen when a later one fails.
    threads: Option<Vec<ReviewThread>>,
    load_error: Option<String>,
    loading: Option<Task<()>>,
    drafts: Drafts,
    /// The thread whose reply box takes the keys.
    open: Option<u64>,
    focus: FocusHandle,
}

impl PullThreads {
    pub(super) fn new(
        theme: Arc<Theme>,
        github: Github,
        number: u64,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            theme,
            github,
            number,
            threads: None,
            load_error: None,
            loading: None,
            drafts: Drafts::default(),
            open: None,
            focus: cx.focus_handle(),
        };
        view.load(cx);
        view
    }

    /// Replaces any read in flight, so an older answer never counts as a refresh.
    fn load(&mut self, cx: &mut Context<Self>) {
        let github = self.github.clone();
        let number = self.number;
        self.loading = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { github.review_threads(number) })
                .await;
            this.update(cx, |view, cx| {
                view.loading = None;
                match result {
                    Ok(threads) => {
                        view.threads = Some(threads);
                        view.load_error = None;
                        view.drafts.refreshed();
                    }
                    Err(error) => view.load_error = Some(format!("{error:#}")),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn send(&mut self, root: u64, cx: &mut Context<Self>) {
        let Some(body) = self.drafts.begin_send(root) else {
            return;
        };
        let github = self.github.clone();
        let number = self.number;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { github.reply_to_review(number, root, &body) })
                .await
                .map_err(|error| format!("{error:#}"));
            this.update(cx, |view, cx| {
                view.drafts.finish(root, result);
                // Shows the posted reply, or whether a failed send landed anyway.
                view.load(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        let mods = stroke.modifiers;
        // Shortcuts go on to the app.
        if mods.control || mods.alt || mods.platform {
            return;
        }
        let Some(root) = self.open else { return };
        let typed = line_input::typed(stroke.key_char.as_deref(), mods.control, mods.platform);
        match self.drafts.key(root, &stroke.key, typed) {
            Outcome::Submit => self.send(root, cx),
            // Closes the box; a draft with text stays.
            Outcome::Cancel => self.open = None,
            Outcome::Edited => {}
        }
        cx.notify();
        cx.stop_propagation();
    }

    fn reply_area(&self, root: u64, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let open = self.open == Some(root);
        let reply = self.drafts.0.get(&root);
        let (before, after) = reply.map(|reply| reply.input.split()).unwrap_or_default();
        let empty = before.is_empty() && after.is_empty();
        let sending = reply.is_some_and(|reply| reply.sending);
        let error = reply.and_then(|reply| reply.error.as_deref());
        let focus = self.focus.clone();
        let choose = cx.listener(move |view: &mut Self, _: &MouseDownEvent, window, cx| {
            view.open = Some(root);
            focus.focus(window, cx);
            window.prevent_default();
            cx.notify();
        });
        if !open && empty && error.is_none() {
            return div()
                .flex()
                .child(
                    button(theme, ("pull-thread-reply", root), words::reply(), false)
                        .on_mouse_down(MouseButton::Left, choose),
                )
                .into_any_element();
        }
        let text = if open {
            format!("{before}│{after}")
        } else {
            format!("{before}{after}")
        };
        let input = div()
            .id(("pull-thread-input", root))
            .flex_1()
            .min_w_0()
            .p(px(s.pad_small))
            .border_1()
            .border_color(hsla(if open { c.accent } else { c.line }))
            .rounded(px(theme.radii.button))
            .when(open, |el| {
                el.track_focus(&self.focus)
                    .on_key_down(cx.listener(Self::on_key))
            })
            .on_mouse_down(MouseButton::Left, choose)
            .child(text)
            .when(empty, |el| {
                el.child(
                    div()
                        .text_color(hsla(c.faint))
                        .child(words::reply_placeholder()),
                )
            });
        let label = if sending {
            words::sending()
        } else {
            words::send()
        };
        div()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .children(error.map(|error| {
                div()
                    .text_color(hsla(c.warn))
                    .child(words::reply_failed(error))
            }))
            .child(
                div().flex().gap(px(s.pad_small)).child(input).child(
                    button(theme, ("pull-thread-send", root), label, true)
                        .on_click(cx.listener(move |view, _, _, cx| view.send(root, cx))),
                ),
            )
            .into_any_element()
    }
}

impl Render for PullThreads {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let note = |text: &'static str| div().text_color(hsla(c.faint)).child(text);
        let cards: Vec<AnyElement> = self
            .threads
            .iter()
            .flatten()
            .map(|thread| {
                let place = thread.comments.first().map(|first| match first.line {
                    Some(line) => format!("{}:{line}", first.path),
                    None => first.path.clone(),
                });
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(px(s.pad_small))
                    .pb(px(s.pad_small))
                    .border_b_1()
                    .border_color(hsla(c.line_soft))
                    .children(
                        place.map(|place| div().font_weight(FontWeight::SEMIBOLD).child(place)),
                    )
                    .children(thread.comments.iter().map(|comment| {
                        let author = comment
                            .user
                            .as_ref()
                            .map_or(words::unknown_author(), |user| user.login.as_str());
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.faint))
                                    .child(format!("{author} · {}", comment.created_at)),
                            )
                            .child(comment.body.clone())
                    }))
                    .child(self.reply_area(thread.root, cx))
                    .into_any_element()
            })
            .collect();
        div()
            .id("pull-threads")
            .overflow_y_scroll()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .p(px(s.pad))
            .text_color(hsla(c.text))
            .child(
                div().flex().child(
                    button(&theme, "pull-threads-refresh", words::refresh(), false)
                        .on_click(cx.listener(|view, _, _, cx| view.load(cx))),
                ),
            )
            .when(self.loading.is_some(), |el| {
                el.child(note(words::loading()))
            })
            .children(self.load_error.as_deref().map(|error| {
                div()
                    .text_color(hsla(c.warn))
                    .child(words::could_not_load(error))
            }))
            .when(self.threads.as_ref().is_some_and(Vec::is_empty), |el| {
                el.child(note(words::empty()))
            })
            .children(cards)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_survives_a_failed_send_and_waits_for_a_refresh() {
        let mut drafts = Drafts::default();
        drafts.key(1, "o", Some("o"));
        drafts.key(1, "k", Some("k"));
        assert_eq!(drafts.begin_send(1).as_deref(), Some("ok"));
        // One send at a time, and the text is frozen meanwhile.
        assert_eq!(drafts.begin_send(1), None);
        drafts.key(1, "x", Some("x"));
        drafts.finish(1, Err("could not reach GitHub".into()));
        assert_eq!(drafts.0[&1].input.text(), "ok");
        assert!(drafts.0[&1].error.is_some());
        assert_eq!(drafts.begin_send(1), None);
        drafts.refreshed();
        assert_eq!(drafts.begin_send(1).as_deref(), Some("ok"));
        drafts.finish(1, Ok(()));
        assert!(drafts.0.is_empty());
    }

    #[test]
    fn blank_drafts_are_not_sent_and_threads_keep_their_own() {
        let mut drafts = Drafts::default();
        drafts.key(1, "space", None);
        drafts.key(2, "a", Some("a"));
        assert_eq!(drafts.begin_send(1), None);
        assert_eq!(drafts.begin_send(3), None);
        assert_eq!(drafts.begin_send(2).as_deref(), Some("a"));
    }
}

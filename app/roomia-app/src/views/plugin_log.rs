//! Activity panel for one installed plugin.

use std::{path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result};
use gpui::{Context, Div, FontWeight, Window, div, prelude::*, px};
use roomia_plugin::{broker, manifest::Manifest};

use super::widgets::{button, hsla, note};
use crate::{
    state::plugin_log::{self, ActivityLog, Outcome, Row, Verification},
    theme::Theme,
};

/// User-facing strings for the plugin activity log panel, routed through `roomia_i18n::t`.
mod words {
    use roomia_i18n::t;

    pub fn unreadable_lines(count: &dyn std::fmt::Display) -> String {
        t("plugin_log.unreadable_lines", "Unreadable lines: {count}")
            .replace("{count}", &count.to_string())
    }
    pub fn no_activity() -> &'static str {
        t("plugin_log.no_activity", "No activity yet")
    }
    pub fn newer() -> &'static str {
        t("plugin_log.newer", "Newer")
    }
    pub fn load_older() -> &'static str {
        t("plugin_log.load_older", "Load older")
    }
    pub fn verifying() -> &'static str {
        t("plugin_log.verifying", "Verifying…")
    }
    pub fn verify_log() -> &'static str {
        t("plugin_log.verify_log", "Verify log")
    }
    pub fn title(name: &str) -> String {
        t("plugin_log.title", "Activity · {name}").replace("{name}", name)
    }
    pub fn ok() -> &'static str {
        t("plugin_log.ok", "OK")
    }
    pub fn bad_seq(seq: &dyn std::fmt::Display) -> String {
        t("plugin_log.bad_seq", "First bad seq: {seq}").replace("{seq}", &seq.to_string())
    }
    pub fn bad_anchor(n: &dyn std::fmt::Display) -> String {
        t("plugin_log.bad_anchor", "Bad anchor: {n}").replace("{n}", &n.to_string())
    }
    pub fn reading() -> &'static str {
        t("plugin_log.reading", "Reading activity…")
    }
    pub fn outcome_allowed() -> &'static str {
        t("plugin_log.outcome_allowed", "allowed")
    }
    pub fn outcome_denied() -> &'static str {
        t("plugin_log.outcome_denied", "denied")
    }
    pub fn outcome_error() -> &'static str {
        t("plugin_log.outcome_error", "error")
    }
    pub fn missing_log_dir() -> &'static str {
        t(
            "plugin_log.missing_log_dir",
            "Could not locate the plugin log",
        )
    }
}

pub(super) struct ActivityPanel {
    id: String,
    name: String,
    theme: Arc<Theme>,
    log: Option<Result<ActivityLog>>,
    verifying: bool,
    verification: Option<Result<Verification>>,
}

impl ActivityPanel {
    pub(super) fn new(manifest: &Manifest, theme: Arc<Theme>, cx: &mut Context<Self>) -> Self {
        let id = manifest.id.clone();
        let read = cx
            .background_executor()
            .spawn(async move { Ok::<_, anyhow::Error>(plugin_log::read(&log_dir()?, &id)?) });
        cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |panel, cx| {
                panel.log = Some(result);
                cx.notify();
            });
        })
        .detach();
        Self {
            id: manifest.id.clone(),
            name: manifest.name.clone(),
            theme,
            log: None,
            verifying: false,
            verification: None,
        }
    }

    pub(super) fn sync_theme(&mut self, theme: Arc<Theme>, cx: &mut Context<Self>) {
        self.theme = theme;
        cx.notify();
    }

    fn verify(&mut self, cx: &mut Context<Self>) {
        if self.verifying {
            return;
        }
        self.verifying = true;
        self.verification = None;
        cx.notify();
        let id = self.id.clone();
        let verify = cx
            .background_executor()
            .spawn(async move { Ok::<_, anyhow::Error>(plugin_log::verify(&log_dir()?, &id)?) });
        cx.spawn(async move |this, cx| {
            let result = verify.await;
            let _ = this.update(cx, |panel, cx| {
                panel.verification = Some(result);
                panel.verifying = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn records(&self, log: &ActivityLog, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .when(log.unreadable_lines > 0, |el| {
                el.child(
                    div()
                        .text_color(hsla(theme.colors.bad))
                        .child(words::unreadable_lines(&log.unreadable_lines)),
                )
            })
            .when(log.page().is_empty(), |el| {
                el.child(note(theme, words::no_activity()))
            })
            .child(
                div()
                    .id(("plugin-activity-records", log.page_index()))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(log.page().iter().map(|row| record(theme, row))),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(s.pad_small))
                    .when(log.has_newer(), |el| {
                        el.child(
                            button(theme, "plugin-activity-newer", words::newer(), false).on_click(
                                cx.listener(|this, _, _, cx| {
                                    if let Some(Ok(log)) = &mut this.log {
                                        log.load_newer();
                                        cx.notify();
                                    }
                                }),
                            ),
                        )
                    })
                    .when(log.has_older(), |el| {
                        el.child(
                            button(theme, "plugin-activity-older", words::load_older(), false)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(Ok(log)) = &mut this.log {
                                        log.load_older();
                                        cx.notify();
                                    }
                                })),
                        )
                    }),
            )
    }
}

impl Render for ActivityPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let verify_label = if self.verifying {
            words::verifying()
        } else {
            words::verify_log()
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .p(px(s.pad))
            .gap(px(s.pad_small))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(s.pad_small))
                    .child(
                        div()
                            .min_w_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(s.text_title))
                            .child(words::title(&self.name)),
                    )
                    .child(
                        button(theme, "plugin-verify-log", verify_label, false)
                            .when(!self.verifying, |el| {
                                el.on_click(cx.listener(|this, _, _, cx| this.verify(cx)))
                            }),
                    ),
            )
            .when_some(self.verification.as_ref(), |el, result| {
                let (message, color) = match result {
                    Ok(Verification::Ok) => (words::ok().into(), c.good),
                    Ok(Verification::BadSeq(seq)) => (words::bad_seq(seq), c.bad),
                    Ok(Verification::BadAnchor(n)) => (words::bad_anchor(n), c.bad),
                    Err(error) => (error.to_string(), c.bad),
                };
                el.child(div().text_color(hsla(color)).child(message))
            })
            .child(match &self.log {
                None => note(theme, words::reading()),
                Some(Err(error)) => div().text_color(hsla(c.bad)).child(error.to_string()),
                Some(Ok(log)) => self.records(log, cx),
            })
    }
}

fn record(theme: &Theme, row: &Row) -> Div {
    let s = &theme.sizes;
    let c = &theme.colors;
    let (outcome, color) = match row.outcome {
        Outcome::Allowed => (words::outcome_allowed(), c.good),
        Outcome::Denied => (words::outcome_denied(), c.warn),
        Outcome::Error => (words::outcome_error(), c.bad),
    };
    div()
        .flex()
        .items_center()
        .gap(px(s.pad_small))
        .py(px(s.small))
        .border_b(px(s.card_border_width))
        .border_color(hsla(c.line))
        .child(
            div()
                .flex_none()
                .text_size(px(s.text_small))
                .text_color(hsla(c.muted))
                .child(row.at.clone()),
        )
        .child(div().flex_1().min_w_0().child(row.call.clone()).when_some(
            row.host.clone(),
            |el, host| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(host),
                )
            },
        ))
        .child(div().flex_none().text_color(hsla(color)).child(outcome))
}

fn log_dir() -> Result<PathBuf> {
    broker::default_log_dir().context(words::missing_log_dir())
}

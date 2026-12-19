//! Consent dialog for a staged custom plugin.

use gpui::{Context, Div, FocusHandle, FontWeight, KeyDownEvent, Stateful, div, prelude::*, px};
use roomia_plugin::manifest::Manifest;

use super::{
    plugins::PluginsWindow,
    widgets::{button, hsla, toggle},
};
use crate::{
    state::plugins::{InstallReview, PermissionRow},
    theme::Theme,
};

pub(super) fn dialog(
    review: &InstallReview,
    focus: &FocusHandle,
    busy: bool,
    theme: &Theme,
    cx: &mut Context<PluginsWindow>,
) -> Stateful<Div> {
    let s = &theme.sizes;
    let c = &theme.colors;
    let manifest = review.manifest();
    let author = if manifest.authors.is_empty() {
        text::unknown_author().to_string()
    } else {
        manifest.authors.join(", ")
    };
    let (dangerous, common) = review
        .permissions
        .split_at(review.permissions.partition_point(|row| row.dangerous));
    let details = div()
        .flex()
        .flex_col()
        .gap(px(s.small))
        .text_size(px(s.text_small))
        .text_color(hsla(c.muted))
        .child(format!("{} · {}", manifest.id, manifest.version))
        .child(text::author(&author))
        .children(
            review
                .source_url()
                .map(|url| div().child(text::source_url(&url))),
        )
        .children(
            manifest
                .source
                .as_ref()
                .map(|url| div().child(text::repository(url))),
        )
        .child(text::pinned_commit(review.commit()))
        .children(
            manifest
                .module_sha256
                .as_ref()
                .map(|hash| div().child(text::module_sha256(hash))),
        );
    let body =
        div()
            .id("plugin-install-details")
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s.pad_small))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(s.text_title))
                            .child(manifest.name.clone()),
                    )
                    .child(details)
                    .child(div().text_color(hsla(c.warn)).child(text::unverified()))
                    .when(!dangerous.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .p(px(s.pad_small))
                                .rounded(px(theme.radii.row))
                                .bg(hsla(c.warn.fade(theme.opacity.pill_soft)))
                                .child(
                                    div()
                                        .text_color(hsla(c.warn))
                                        .child(text::dangerous_permissions()),
                                )
                                .children(dangerous.iter().enumerate().map(|(index, row)| {
                                    permission(manifest, row, index, theme, cx)
                                })),
                        )
                    })
                    .when(!common.is_empty(), |el| {
                        el.child(div().child(text::common_permissions())).children(
                            common.iter().enumerate().map(|(index, row)| {
                                permission(manifest, row, index + dangerous.len(), theme, cx)
                            }),
                        )
                    })
                    .when(review.permissions.is_empty(), |el| {
                        el.child(
                            div()
                                .text_color(hsla(c.muted))
                                .child(text::no_permissions()),
                        )
                    }),
            );
    let card = div()
        .w(px(s.dialog_width))
        .max_w_full()
        .max_h_full()
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(px(s.pad_small))
        .p(px(s.pad))
        .rounded(px(theme.radii.card))
        .border_1()
        .border_color(hsla(c.line))
        .bg(hsla(c.card_base))
        .child(body)
        .child(
            div()
                .flex()
                .flex_none()
                .justify_end()
                .gap(px(s.pad_small))
                .child(
                    button(theme, "cancel-plugin-install", text::cancel(), false).on_click(
                        cx.listener(|this, _, window, cx| this.cancel_install(window, cx)),
                    ),
                )
                .child(
                    button(theme, "confirm-plugin-install", text::install(), true)
                        .when(busy, |el| {
                            el.cursor_default().opacity(theme.opacity.stopped)
                        })
                        .when(!busy, |el| {
                            el.on_click(
                                cx.listener(|this, _, window, cx| this.install_plugin(window, cx)),
                            )
                        }),
                ),
        );
    div()
        .id("plugin-install-dialog")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .p(px(s.pad))
        .bg(hsla(c.shadow))
        .occlude()
        .track_focus(focus)
        .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            cx.stop_propagation();
            if event.keystroke.key == "escape" {
                this.cancel_install(window, cx);
            }
        }))
        .child(card)
}

fn permission(
    manifest: &Manifest,
    row: &PermissionRow,
    index: usize,
    theme: &Theme,
    cx: &mut Context<PluginsWindow>,
) -> Div {
    let s = &theme.sizes;
    let c = &theme.colors;
    let disabled = row.unavailable.is_some();
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(s.pad_small))
        .py(px(s.small))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(hsla(if row.dangerous { c.warn } else { c.text }))
                .child(row.name.clone())
                .children(
                    scope(manifest, &row.name)
                        .into_iter()
                        .chain(row.unavailable.map(str::to_owned))
                        .map(|detail| {
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.muted))
                                .child(detail)
                        }),
                ),
        )
        .child(
            toggle(theme, ("install-permission", index), row.granted)
                .when(disabled, |el| {
                    el.cursor_default()
                        .opacity(theme.opacity.stopped)
                        .hover(|style| style.border_color(hsla(c.line)))
                })
                .when(!disabled, |el| {
                    el.on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.toggle_install_permission(index, cx)
                        }),
                    )
                }),
        )
}

fn scope(manifest: &Manifest, name: &str) -> Option<String> {
    let permissions = &manifest.permissions;
    match name {
        "net" => permissions.net.as_ref().map(|net| {
            text::scope_net(
                &net.hosts.join(", "),
                net.requests_per_minute,
                net.megabytes_per_day,
            )
        }),
        "notes" => permissions
            .notes
            .as_ref()
            .map(|notes| notes.folders.join(", ")),
        "jobs" => permissions
            .jobs
            .as_ref()
            .map(|jobs| text::scope_jobs(&jobs.agents.join(", "), jobs.max_per_day)),
        "files" => permissions
            .files
            .as_ref()
            .map(|files| files.paths.join(", ")),
        "secrets" => manifest
            .secrets
            .as_ref()
            .map(|secrets| secrets.names.keys().cloned().collect::<Vec<_>>().join(", ")),
        _ => None,
    }
}

mod text {
    use roomia_i18n::t;

    pub fn unknown_author() -> &'static str {
        t("plugin_install.unknown_author", "Unknown")
    }

    pub fn author(author: &str) -> String {
        t("plugin_install.author", "Author {author}").replace("{author}", author)
    }

    pub fn source_url(url: &str) -> String {
        t("plugin_install.source_url", "Source URL {url}").replace("{url}", url)
    }

    pub fn repository(url: &str) -> String {
        t("plugin_install.repository", "Repository {url}").replace("{url}", url)
    }

    pub fn pinned_commit(commit: &str) -> String {
        t("plugin_install.pinned_commit", "Pinned commit {commit}").replace("{commit}", commit)
    }

    pub fn module_sha256(hash: &str) -> String {
        t("plugin_install.module_sha256", "Module SHA-256 {hash}").replace("{hash}", hash)
    }

    pub fn unverified() -> &'static str {
        t("plugin_install.unverified", "Unverified plugin")
    }

    pub fn dangerous_permissions() -> &'static str {
        t(
            "plugin_install.dangerous_permissions",
            "Dangerous permissions",
        )
    }

    pub fn common_permissions() -> &'static str {
        t("plugin_install.common_permissions", "Common permissions")
    }

    pub fn no_permissions() -> &'static str {
        t("plugin_install.no_permissions", "No permissions requested")
    }

    pub fn cancel() -> &'static str {
        t("plugin_install.cancel", "Cancel")
    }

    pub fn install() -> &'static str {
        t("plugin_install.install", "Install")
    }

    pub fn scope_net(hosts: &str, rpm: u64, mb: u64) -> String {
        t(
            "plugin_install.scope_net",
            "HTTPS to {hosts} · {rpm} requests/min · {mb} MiB/day",
        )
        .replace("{hosts}", hosts)
        .replace("{rpm}", &rpm.to_string())
        .replace("{mb}", &mb.to_string())
    }

    pub fn scope_jobs(agents: &str, max_per_day: u64) -> String {
        t(
            "plugin_install.scope_jobs",
            "{agents} · {max_per_day} jobs/day",
        )
        .replace("{agents}", agents)
        .replace("{max_per_day}", &max_per_day.to_string())
    }
}

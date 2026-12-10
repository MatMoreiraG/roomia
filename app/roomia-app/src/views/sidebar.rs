//! The retractable sidebar: rooms, account quotas and a shortcut to the vault.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use gpui::{
    Animation, AnimationExt, AnyElement, Context, ElementId, FontWeight, IntoElement,
    ParentElement, PathPromptOptions, SharedString, Styled, Task, Window, div, ease_in_out,
    prelude::*, px, uniform_list,
};
use roomia_core::{
    instances,
    names::Names,
    quota::{Budgets, Window as QuotaWindow},
    route::Settings,
    view::Mode,
};

use super::{
    RoomiaApp,
    center::RoomPaneDrag,
    widgets::{Icon, card, card_head, hsla, icon, tip},
};
use crate::{
    state::{
        free_tokens::format_tokens, memory::VaultPreview, new_room, room_usage::usage_by_room,
    },
    theme::Side,
};

#[derive(Default)]
pub(super) struct SidebarState {
    usage: HashMap<PathBuf, SharedString>,
    creating: bool,
    creation_error: Option<SharedString>,
}

impl RoomiaApp {
    pub(super) fn watch_room_usage(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok((open, rooms, every)) = this.read_with(cx, |app, _| {
                    let rooms = app
                        .shell
                        .entries()
                        .iter()
                        .filter(|entry| entry.exists && app.sidebar_open)
                        .map(|entry| entry.room.clone())
                        .collect::<Vec<_>>();
                    let interval = if rooms.is_empty() {
                        app.settings.poll.registry_ms
                    } else {
                        30_000
                    };
                    (app.sidebar_open, rooms, app.poll_every(interval))
                }) else {
                    break;
                };
                if open {
                    let usage = cx
                        .background_executor()
                        .spawn(async move {
                            rooms
                                .into_iter()
                                .filter_map(|room| {
                                    room_usage_label(&room).map(|usage| (room, usage))
                                })
                                .collect()
                        })
                        .await;
                    if this
                        .update(cx, |app, cx| {
                            if app.sidebar_state.usage != usage {
                                app.sidebar_state.usage = usage;
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                cx.background_executor().timer(every).await;
            }
        })
    }

    fn pick_room_folder(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_state.creating {
            return;
        }
        self.sidebar_state.creating = true;
        self.sidebar_state.creation_error = None;
        cx.notify();
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select folder".into()),
        });
        cx.spawn(async move |this, cx| {
            let error = match picked.await {
                Ok(Ok(paths)) => match paths.and_then(|paths| paths.into_iter().next()) {
                    Some(folder) => cx
                        .background_executor()
                        .spawn(async move { new_room::create_room(&folder) })
                        .await
                        .err()
                        .map(|error| error.to_string()),
                    None => None,
                },
                Ok(Err(error)) => Some(error.to_string()),
                Err(error) => Some(format!("Folder picker closed unexpectedly ({error})")),
            };
            // Creation registers the room, which the regular registry poll picks up.
            let _ = this.update(cx, |app, cx| {
                app.sidebar_state.creating = false;
                app.sidebar_state.creation_error = error.map(Into::into);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let width = s.sidebar_width;

        let head = div()
            .h(px(s.bar_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .pl(px(s.pad + s.tiny))
            .pr(px(s.pad_small))
            .child(
                div()
                    .size(px(s.icon + s.tiny))
                    .rounded(px(theme.radii.logo))
                    .bg(hsla(c.accent))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .size(px(s.status_dot))
                            .rounded(px(theme.radii.logo * 0.4))
                            .bg(hsla(c.accent_3)),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("roomia"),
            )
            .child(
                self.icon_button("close-sidebar", Icon::Side, cx)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
            );

        let list = &self.shell.list;
        let missing = list.missing;
        let show_missing = self.shell.show_missing;
        let missing_action = |label| {
            div()
                .id("toggle-missing")
                .cursor_pointer()
                .text_color(hsla(c.accent_2))
                .hover(|style| style.text_color(hsla(c.text)))
                .child(label)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.shell.toggle_missing();
                    cx.notify();
                }))
        };
        let summary: SharedString = if self.shell.index_loaded() {
            list.summary().into()
        } else {
            "reading...".into()
        };
        let label = div()
            .flex()
            .flex_none()
            .justify_between()
            .px(px(s.pad + s.small))
            .pt(px(s.pad_small + s.tiny))
            .pb(px(s.small))
            .text_size(px(s.text_small))
            .text_color(hsla(c.faint))
            .child(
                div().flex().gap(px(s.small)).child("Rooms").child(
                    div()
                        .id("new-room")
                        .whitespace_nowrap()
                        .text_color(hsla(c.accent_2))
                        .child(if self.sidebar_state.creating {
                            "Opening…"
                        } else {
                            "New room"
                        })
                        .when(!self.sidebar_state.creating, |el| {
                            el.cursor_pointer()
                                .hover(|style| style.text_color(hsla(c.text)))
                                .on_click(cx.listener(|this, _, _, cx| this.pick_room_folder(cx)))
                        }),
                ),
            )
            .child(
                div()
                    .flex()
                    .gap(px(s.small))
                    .child(summary)
                    .when(missing > 0 && show_missing, |el| {
                        el.child(missing_action("Hide"))
                    }),
            );

        let footer = (missing > 0 && !show_missing).then(|| {
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_x(px(s.small))
                .px(px(s.pad + s.small))
                .py(px(s.pad_small))
                .border_t_1()
                .border_color(hsla(c.line))
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                // One line at any width: the text gives way (ellipsis), "Show" keeps its size.
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(format!("{missing} rooms with missing folders hidden.")),
                )
                .child(missing_action("Show").flex_none().whitespace_nowrap())
        });

        let count = list.rows.len();
        // Reserve two room rows so a short window shrinks Quota first.
        let usage_height = if self.sidebar_state.usage.is_empty() {
            0.
        } else {
            s.quota_line_height
        };
        let min_rows_height = px(2.0 * (s.row_height + usage_height + s.tiny));
        let rows: AnyElement = if let Some(error) = self.shell.index_error() {
            div()
                .flex_1()
                .min_h(min_rows_height)
                .overflow_hidden()
                .px(px(s.pad + s.small))
                .text_size(px(s.text_small))
                .text_color(hsla(c.bad))
                .child(error.to_owned())
                .into_any_element()
        } else if self.shell.index_loaded() && count == 0 {
            div()
                .flex_1()
                .min_h(min_rows_height)
                .overflow_hidden()
                .px(px(s.pad + s.small))
                .text_size(px(s.text_label))
                .text_color(hsla(c.faint))
                .child("No rooms yet.")
                .into_any_element()
        } else {
            uniform_list(
                "rooms",
                count,
                cx.processor(move |this, range: Range<usize>, _window: &mut Window, cx| {
                    this.room_rows(range, usage_height, cx)
                }),
            )
            .track_scroll(&self.list_scroll)
            .flex_1()
            .min_h(min_rows_height)
            .px(px(s.pad_small))
            .py(px(s.tiny))
            .into_any_element()
        };

        let mode = self.memory.preview;
        let arrow = div()
            .id("sidebar-memory-mode")
            .flex_none()
            .size(px(s.button))
            .rounded(px(theme.radii.button))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_color(hsla(c.faint))
            .hover(|style| style.bg(hsla(c.hover)).text_color(hsla(c.text)))
            .child("›")
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            // The arrow switches the mode; it must not also open the Memory tab.
            .on_click(cx.listener(|this, _, _, cx| {
                this.memory.cycle_preview();
                cx.stop_propagation();
                cx.notify();
            }));
        let preview = match mode {
            VaultPreview::Graph => self.vault_preview_graph(),
            VaultPreview::LastNote => self.vault_preview_last_note(cx),
        };
        let memory = card(
            &theme,
            c.neutral,
            card_head(&theme, "Room vault", mode.label()).child(arrow),
            div()
                .size_full()
                .rounded(px(theme.radii.button))
                .overflow_hidden()
                .child(preview),
        )
        .id("sidebar-memory")
        .flex_none()
        .h(px(s.memory_card_height))
        .m(px(s.pad_small))
        .cursor_pointer()
        .on_click(cx.listener(|this, _, _, cx| {
            this.tab = super::Tab::Memory;
            this.read_memory(cx);
            cx.notify();
        }));

        let quota = theme.layout.quota_card.then(|| {
            self.quota_card(cx)
                .flex_initial()
                .h(px(s.quota_card_height))
                .min_h(px(s.quota_card_min_height.min(s.quota_card_height)))
                .max_h(gpui::relative(s.quota_max_height_fraction))
                .mx(px(s.pad_small))
                .mt(px(s.pad_small))
        });
        let inner = div()
            .w(px(width))
            .h_full()
            .flex()
            .flex_col()
            .child(head)
            .child(label)
            .when_some(self.sidebar_state.creation_error.clone(), |el, error| {
                el.child(
                    div()
                        .id("new-room-error")
                        .flex_none()
                        .px(px(s.pad + s.small))
                        .pb(px(s.small))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.bad))
                        .tooltip(tip(error.clone(), theme.clone(), self.fonts.ui.clone()))
                        .child(error),
                )
            })
            .child(rows)
            .children(footer)
            .children(quota)
            .child(memory)
            .child(self.settings_entry(cx));

        let open = self.sidebar_open;
        let right = theme.layout.sidebar_side == Side::Right;
        let border = move |el: gpui::Div| {
            if right {
                el.border_l_1()
            } else {
                el.border_r_1()
            }
        };
        let shell = div()
            .h_full()
            .flex_none()
            .overflow_hidden()
            .bg(hsla(theme.backdrop(c.sidebar)))
            .border_color(hsla(c.line))
            .child(inner);
        let young = self
            .sidebar_toggled_at
            .map(|at| at.elapsed().as_millis() as u64);
        if !slide_plays(young, theme.motion.sidebar_ms, super::motion::moving()) {
            return shell
                .w(px(if open { width } else { 0. }))
                .when(open, border)
                .into_any_element();
        }
        shell
            .with_animation(
                ElementId::NamedInteger("sidebar".into(), self.sidebar_moves),
                Animation::new(Duration::from_millis(theme.motion.sidebar_ms))
                    .with_easing(ease_in_out),
                move |el, t| {
                    let shown = if open { t } else { 1. - t };
                    el.w(px(width * shown)).when(shown > 0., border)
                },
            )
            .into_any_element()
    }

    /// The sidebar foot: the gear that opens the Settings window.
    fn settings_entry(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        // A closed window's handle fails to update; the gear then opens a fresh one.
        let open = match self.settings_window {
            Some(window) => window.update(cx, |_, _, _| ()).is_ok(),
            None => false,
        };
        div()
            .id("open-settings")
            .flex_none()
            .h(px(s.row_height))
            .mx(px(s.pad_small))
            .mb(px(s.pad_small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .rounded(px(theme.radii.row))
            .cursor_pointer()
            .text_size(px(s.text_label))
            .text_color(hsla(if open { c.text } else { c.faint }))
            .when(open, |el| el.bg(hsla(c.raised)))
            .when(!open, |el| {
                el.hover(|style| style.bg(hsla(c.hover)).text_color(hsla(c.text)))
            })
            .child(icon(
                Icon::Gear,
                s.icon,
                if open { c.text } else { c.faint },
            ))
            .child("Settings")
            .on_click(cx.listener(|this, _, _, cx| this.toggle_settings(cx)))
    }

    fn room_rows(
        &mut self,
        range: Range<usize>,
        usage_height: f32,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let selected = self.shell.selected().map(ToOwned::to_owned);
        let selection = self.shell.selection;
        range
            .filter_map(|ix| self.shell.list.rows.get(ix).cloned().map(|row| (ix, row)))
            .map(|(ix, row)| {
                let is_selected = selected.as_deref() == Some(row.path.as_path());
                // A leader running in this window counts as running too.
                let lead = self.leader_state(&row.path);
                let running = row.running || lead == Some(true);
                let text = if running { c.text } else { c.faint };
                let usage = self
                    .sidebar_state
                    .usage
                    .get(&row.path)
                    .filter(|_| row.exists);
                let title: SharedString = match usage {
                    Some(usage) => format!("{}\n{usage}", row.path.display()),
                    None => row.path.display().to_string(),
                }
                .into();
                let path = row.path.clone();
                let dot = div()
                    .size(px(s.status_dot))
                    .rounded_full()
                    .flex_none()
                    .when(running, |el| {
                        el.bg(hsla(c.good)).shadow(vec![
                            gpui::BoxShadow::new(
                                px(0.),
                                px(0.),
                                hsla(c.good.alpha(theme.opacity.dot_glow)),
                            )
                            .blur_radius(px(s.status_dot)),
                        ])
                    })
                    .when(!running, |el| el.border_1().border_color(hsla(c.faint)));
                let name = div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_baseline()
                    .gap(px(s.icon_gap))
                    .overflow_hidden()
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .when(running, |el| el.font_weight(FontWeight::SEMIBOLD))
                            .when(!running, |el| el.opacity(theme.opacity.stopped))
                            .child(row.name.clone()),
                    )
                    .when_some(row.hint.clone(), |el, hint| {
                        el.child(
                            div()
                                .flex_none()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(hint),
                        )
                    });
                let count = row.note(lead);
                let mark_height = s.row_height * 0.43;
                let element = div()
                    .id(ElementId::NamedInteger("room".into(), ix as u64))
                    .relative()
                    .h(px(s.row_height + usage_height))
                    .flex()
                    .flex_col()
                    .rounded(px(theme.radii.row))
                    .cursor_pointer()
                    .text_color(hsla(text))
                    .when(!row.exists, |el| el.opacity(theme.opacity.missing))
                    .when(!is_selected, |el| el.hover(|style| style.bg(hsla(c.hover))))
                    .tooltip(tip(title, theme.clone(), self.fonts.mono.clone()))
                    .child(
                        div()
                            .h(px(s.row_height))
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(s.pad_small))
                            .pl(px(s.pad))
                            .pr(px(s.pad_small))
                            .child(dot)
                            .child(name)
                            .when_some(count, |el, count| {
                                el.child(
                                    div()
                                        .flex_none()
                                        .font(self.fonts.mono.clone())
                                        .text_size(px(s.text_small))
                                        .text_color(hsla(c.faint))
                                        .child(count),
                                )
                            }),
                    )
                    .when_some(usage, |el, usage| {
                        el.child(
                            div()
                                .id("room-quota")
                                .h(px(usage_height))
                                .ml(px(s.pad + s.status_dot + s.pad_small))
                                .mr(px(s.pad_small))
                                .overflow_x_scroll()
                                .whitespace_nowrap()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(usage.clone()),
                        )
                    })
                    .when(row.exists, |el| {
                        el.on_drag(
                            RoomPaneDrag {
                                room: row.path.clone(),
                                label: row.name.clone(),
                            },
                            |drag, _, _, cx| cx.new(|_| drag.clone()),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.select(path.clone(), cx)));
                if !is_selected {
                    return element.into_any_element();
                }
                // The selected row: raised background and the accent marker grow in.
                let raised = c.raised;
                let accent = c.accent_2;
                let top = (s.row_height - mark_height) / 2.;
                if !super::motion::moving() {
                    return element
                        .bg(hsla(raised))
                        .child(
                            div()
                                .absolute()
                                .left(px(s.marker))
                                .top(px(top))
                                .w(px(s.marker))
                                .h(px(mark_height))
                                .rounded(px(s.tiny))
                                .bg(hsla(accent)),
                        )
                        .into_any_element();
                }
                element
                    .child(
                        div()
                            .absolute()
                            .left(px(s.marker))
                            .top(px(top))
                            .w(px(s.marker))
                            .h(px(mark_height))
                            .rounded(px(s.tiny))
                            .bg(hsla(accent))
                            .with_animation(
                                ElementId::NamedInteger("mark".into(), selection),
                                Animation::new(Duration::from_millis(theme.motion.select_ms))
                                    .with_easing(ease_in_out),
                                move |el, t| {
                                    el.h(px(mark_height * t))
                                        .top(px(top + mark_height * (1. - t) / 2.))
                                },
                            ),
                    )
                    .with_animation(
                        ElementId::NamedInteger("selected".into(), selection),
                        Animation::new(Duration::from_millis(theme.motion.select_ms))
                            .with_easing(ease_in_out),
                        move |el, t| el.bg(hsla(raised.alpha(raised.a * t))),
                    )
                    .into_any_element()
            })
            .collect()
    }
}

fn room_usage_label(room: &Path) -> Option<SharedString> {
    let settings = Settings::load(room).ok()?;
    let accounts = instances::quota_instances_or_skip(room, &settings, &mut Vec::new());
    let budgets = Budgets::load(Some(room));
    let names = Names::load();
    let now = Utc::now();
    let mut seen = HashSet::new();
    let mut labels = Vec::new();
    for account in accounts {
        if !seen.insert(account.quota_key()) {
            continue;
        }
        let quota = account.quota_in(room, &settings, &budgets, Mode::ReadOnly);
        let windows = &quota.windows;
        if !windows
            .iter()
            .any(|window| window.is_five_hour() || window.is_weekly())
        {
            continue;
        }
        let five_hour = window_start(
            windows.iter().filter(|window| window.is_five_hour()),
            TimeDelta::hours(5),
            now,
        );
        let weekly = window_start(
            windows.iter().filter(|window| window.is_weekly()),
            TimeDelta::weeks(1),
            now,
        );
        let account = names.show(&quota.agent);
        let (five_hour_tokens, weekly_tokens) = if five_hour.is_some() || weekly.is_some() {
            let usage = usage_by_room(
                &[room.to_owned()],
                account,
                five_hour.unwrap_or(DateTime::<Utc>::MAX_UTC),
                weekly.unwrap_or(DateTime::<Utc>::MAX_UTC),
            );
            (
                five_hour.map(|_| usage[0].five_hour_tokens),
                weekly.map(|_| usage[0].weekly_tokens),
            )
        } else {
            (None, None)
        };
        labels.push(format_usage(account, five_hour_tokens, weekly_tokens));
    }
    (!labels.is_empty()).then(|| labels.join("  ·  ").into())
}

/// An account-wide figure needs one start, even when the provider has separate model windows.
fn window_start<'a>(
    windows: impl Iterator<Item = &'a QuotaWindow>,
    duration: TimeDelta,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let mut reset_at = None;
    for window in windows {
        let reset = window.resets_at.filter(|reset| *reset > now)?;
        if reset_at.is_some_and(|previous| previous != reset) {
            return None;
        }
        reset_at = Some(reset);
    }
    reset_at?
        .checked_sub_signed(duration)
        .filter(|start| *start <= now)
}

fn format_usage(account: &str, five_hour: Option<u64>, weekly: Option<u64>) -> String {
    let five_hour = five_hour.map_or_else(|| "—".to_owned(), format_tokens);
    let weekly = weekly.map_or_else(|| "—".to_owned(), format_tokens);
    format!("{account}  5 h {five_hour} / week {weekly} tok")
}

/// Whether the sidebar slide plays this frame: motion is on and the sidebar really opened or
/// closed `young_ms` ago, within the slide's own length. When motion turns back on long after
/// the last toggle, the slide must not replay, so it stays off.
fn slide_plays(young_ms: Option<u64>, slide_ms: u64, moving: bool) -> bool {
    moving && young_ms.is_some_and(|ms| ms <= slide_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_slide_plays_only_just_after_a_real_toggle() {
        assert!(slide_plays(Some(0), 180, true));
        assert!(slide_plays(Some(180), 180, true));
        assert!(!slide_plays(None, 180, true));
        assert!(!slide_plays(Some(5_000), 180, true));
        assert!(!slide_plays(Some(0), 180, false));
    }

    #[test]
    fn usage_labels_name_the_account_and_distinguish_zero_from_an_unknown_window() {
        assert_eq!(
            format_usage("work", Some(1_200), Some(2_000_000)),
            "work  5 h 1.2k / week 2.0M tok"
        );
        assert_eq!(
            format_usage("work", None, Some(0)),
            "work  5 h — / week 0 tok"
        );
    }

    #[test]
    fn only_a_current_shared_reset_defines_the_account_window() {
        let now = "2026-12-10T12:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let duration = TimeDelta::hours(5);
        let window = |resets_at| QuotaWindow {
            name: "5 h".into(),
            used: roomia_core::quota::Reading::Unknown,
            resets_at,
            read_at: None,
            credits: None,
        };
        let current = window(Some(now + TimeDelta::hours(3)));
        let other = window(Some(now + TimeDelta::hours(4)));
        let expired = window(Some(now));
        let unknown = window(None);
        assert_eq!(
            window_start([&current, &current].into_iter(), duration, now),
            Some(now - TimeDelta::hours(2))
        );
        assert_eq!(
            window_start([&current, &other].into_iter(), duration, now),
            None
        );
        assert_eq!(window_start([&expired].into_iter(), duration, now), None);
        assert_eq!(window_start([&unknown].into_iter(), duration, now), None);
    }
}

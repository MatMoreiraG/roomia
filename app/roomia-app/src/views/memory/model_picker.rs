//! A model selector: one closed control that opens a filter and a height-bounded list grouped
//! by provider. Click or Enter, Space, Up or Down opens it; typing filters; Up, Down, Home and
//! End move; Enter picks; Escape, Tab or a click outside closes.

use std::{ops::Range, rc::Rc, sync::Arc};

use gpui::{
    AnyElement, App, ClickEvent, ElementId, FocusHandle, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, RenderOnce, ScrollStrategy, SharedString,
    StatefulInteractiveElement, Styled, UniformListScrollHandle, Window, div, prelude::*, px,
    uniform_list,
};

use crate::{state::line_input::typed, theme::Theme, views::widgets::hsla};

/// The most rows the open list shows before it scrolls.
const VISIBLE_ROWS: usize = 8;

mod words {
    use roomia_i18n::t;

    pub fn filter() -> &'static str {
        t("model_picker.filter", "Type to filter models")
    }
    pub fn no_match() -> &'static str {
        t("model_picker.no_match", "No matching model")
    }
    pub fn none_listed() -> &'static str {
        t("model_picker.none_listed", "No models listed")
    }
    pub fn unavailable() -> &'static str {
        t("model_picker.unavailable", "Unavailable")
    }
}

/// One model the selector offers. An unavailable one stays listed and cannot be picked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelOption {
    pub id: String,
    pub available: bool,
}

/// Called with the picked model; `None` is the default.
type OnPick = Rc<dyn Fn(Option<String>, &mut Window, &mut App)>;

#[derive(IntoElement)]
pub struct ModelPicker {
    id: ElementId,
    theme: Arc<Theme>,
    options: Vec<ModelOption>,
    /// The group of the ids that name no provider (`provider/model`).
    provider: String,
    selected: Option<String>,
    default_label: &'static str,
    on_pick: OnPick,
}

impl ModelPicker {
    pub fn new(
        id: impl Into<ElementId>,
        theme: Arc<Theme>,
        provider: impl Into<String>,
        options: Vec<ModelOption>,
        selected: Option<&str>,
        default_label: &'static str,
        on_pick: impl Fn(Option<String>, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            theme,
            options,
            provider: provider.into(),
            selected: selected.map(str::to_owned),
            default_label,
            on_pick: Rc::new(on_pick),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    Default,
    Provider(String),
    /// A place in the options.
    Model(usize),
}

/// The provider of `id` and its name under that provider.
fn split<'a>(id: &'a str, fallback: &'a str) -> (&'a str, &'a str) {
    id.split_once('/').unwrap_or((fallback, id))
}

/// The list for `query`: the default, then each provider's header and models, providers in the
/// order they first appear. Every word of the query must occur in the provider or the id.
fn rows(options: &[ModelOption], fallback: &str, default_label: &str, query: &str) -> Vec<Row> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let matches = |text: String| {
        let text = text.to_lowercase();
        words.iter().all(|word| text.contains(word))
    };
    let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
    for (index, option) in options.iter().enumerate() {
        let provider = split(&option.id, fallback).0;
        if !matches(format!("{provider} {}", option.id)) {
            continue;
        }
        match groups.iter_mut().find(|group| group.0 == provider) {
            Some(group) => group.1.push(index),
            None => groups.push((provider, vec![index])),
        }
    }
    let mut rows = Vec::new();
    if matches(default_label.to_owned()) {
        rows.push(Row::Default);
    }
    for (provider, models) in groups {
        rows.push(Row::Provider(provider.to_owned()));
        rows.extend(models.into_iter().map(Row::Model));
    }
    rows
}

fn pickable(row: &Row, options: &[ModelOption]) -> bool {
    match row {
        Row::Default => true,
        Row::Provider(_) => false,
        Row::Model(index) => options[*index].available,
    }
}

/// The next pickable row after `from` (before it when not `forward`), wrapping around. Without
/// `from`, the first or the last.
fn step(
    rows: &[Row],
    options: &[ModelOption],
    from: Option<usize>,
    forward: bool,
) -> Option<usize> {
    let len = rows.len();
    let start = from.unwrap_or(if forward { len.saturating_sub(1) } else { 0 });
    (1..=len)
        .map(|by| (start + if forward { by } else { len - by }) % len)
        .find(|&at| pickable(&rows[at], options))
}

/// The row of `selected`.
fn row_of(rows: &[Row], options: &[ModelOption], selected: Option<&str>) -> Option<usize> {
    rows.iter().position(|row| match row {
        Row::Default => selected.is_none(),
        Row::Provider(_) => false,
        Row::Model(index) => Some(options[*index].id.as_str()) == selected,
    })
}

struct PickerState {
    focus: FocusHandle,
    open: bool,
    query: String,
    /// The highlighted row of the open list.
    cursor: Option<usize>,
    scroll: UniformListScrollHandle,
}

impl PickerState {
    fn open(&mut self, options: &[ModelOption], rows: &[Row], selected: Option<&str>) {
        self.open = true;
        self.cursor = row_of(rows, options, selected)
            .filter(|&at| pickable(&rows[at], options))
            .or_else(|| step(rows, options, None, true));
        self.scroll = UniformListScrollHandle::new();
        if let Some(at) = self.cursor {
            self.scroll.scroll_to_item(at, ScrollStrategy::Center);
        }
    }

    fn close(&mut self) {
        self.open = false;
        self.query.clear();
    }

    fn highlight(&mut self, at: Option<usize>) {
        self.cursor = at;
        if let Some(at) = at {
            self.scroll.scroll_to_item(at, ScrollStrategy::Nearest);
        }
    }
}

impl RenderOnce for ModelPicker {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            theme,
            options,
            provider,
            selected,
            default_label,
            on_pick,
        } = self;
        let c = &theme.colors;
        let s = &theme.sizes;
        let state = window.use_keyed_state(id.clone(), cx, |_, cx| PickerState {
            focus: cx.focus_handle().tab_stop(true),
            open: false,
            query: String::new(),
            cursor: None,
            scroll: UniformListScrollHandle::new(),
        });
        let (focus, open, query, cursor, scroll) = {
            let state = state.read(cx);
            (
                state.focus.clone(),
                state.open,
                state.query.clone(),
                state.cursor,
                state.scroll.clone(),
            )
        };
        let focused = focus.is_focused(window);
        let gone = selected.as_deref().is_some_and(|selected| {
            options
                .iter()
                .any(|option| option.id == selected && !option.available)
        });
        let options = Rc::new(options);
        let rows = Rc::new(if open {
            rows(&options, &provider, default_label, &query)
        } else {
            Vec::new()
        });
        // The list may have changed since the cursor was placed.
        let cursor = cursor.filter(|&at| rows.get(at).is_some_and(|row| pickable(row, &options)));

        let shown = selected.clone().unwrap_or_else(|| default_label.to_owned());
        let toggle = {
            let state = state.clone();
            let options = options.clone();
            let provider = provider.clone();
            let selected = selected.clone();
            move |window: &mut Window, cx: &mut App| {
                state.update(cx, |state, cx| {
                    if state.open {
                        state.close();
                    } else {
                        let rows = self::rows(&options, &provider, default_label, "");
                        state.open(&options, &rows, selected.as_deref());
                        state.focus.focus(window, cx);
                    }
                    cx.notify();
                });
            }
        };
        let trigger = div()
            .id("model-picker-trigger")
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if open || focused { c.accent } else { c.line }))
            .bg(hsla(c.raised))
            .cursor_pointer()
            .text_size(px(s.text_small))
            .text_color(hsla(c.text))
            .hover(|style| style.bg(hsla(c.hover)))
            .child(div().flex_1().min_w_0().truncate().child(shown))
            .when(gone, |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_color(hsla(c.warn))
                        .child(words::unavailable()),
                )
            })
            .child(div().flex_none().text_color(hsla(c.muted)).child("▾"))
            .on_click({
                let toggle = toggle.clone();
                move |event: &ClickEvent, window, cx| {
                    // Keys are handled below; a keyboard click would toggle twice.
                    if matches!(event, ClickEvent::Mouse(_)) {
                        toggle(window, cx);
                    }
                }
            });

        let keys = {
            let state = state.clone();
            let options = options.clone();
            let rows = rows.clone();
            let provider = provider.clone();
            let on_pick = on_pick.clone();
            move |event: &KeyDownEvent, window: &mut Window, cx: &mut App| {
                let keystroke = &event.keystroke;
                let mods = &keystroke.modifiers;
                if mods.control || mods.alt || mods.platform {
                    return;
                }
                let key = keystroke.key.as_str();
                if !open {
                    if matches!(key, "enter" | "space" | "up" | "down") {
                        cx.stop_propagation();
                        if !event.is_held {
                            toggle(window, cx);
                        }
                    }
                    return;
                }
                // Tab moves on as usual; every other key stays in the open selector, so Escape
                // does not also close the dialog around it.
                if key != "tab" {
                    cx.stop_propagation();
                }
                let picked = (key == "enter" && !event.is_held)
                    .then(|| cursor.and_then(|at| rows.get(at)))
                    .flatten()
                    .map(|row| match row {
                        Row::Model(index) => Some(options[*index].id.clone()),
                        _ => None,
                    });
                state.update(cx, |state, cx| {
                    match key {
                        "escape" | "tab" => state.close(),
                        "enter" => {
                            if picked.is_some() {
                                state.close();
                            }
                        }
                        "up" => state.highlight(step(&rows, &options, cursor, false)),
                        "down" => state.highlight(step(&rows, &options, cursor, true)),
                        "home" => state.highlight(step(&rows, &options, None, true)),
                        "end" => state.highlight(step(&rows, &options, None, false)),
                        key => {
                            let before = state.query.clone();
                            if key == "backspace" {
                                state.query.pop();
                            } else if key == "space" {
                                state.query.push(' ');
                            } else if let Some(text) =
                                typed(keystroke.key_char.as_deref(), false, false)
                            {
                                state.query.extend(text.chars().filter(|c| !c.is_control()));
                            }
                            if state.query != before {
                                let rows =
                                    self::rows(&options, &provider, default_label, &state.query);
                                // The first model that matches, else the default.
                                let first = rows
                                    .iter()
                                    .position(|row| {
                                        matches!(row, Row::Model(_)) && pickable(row, &options)
                                    })
                                    .or_else(|| step(&rows, &options, None, true));
                                state.highlight(first);
                            }
                        }
                    }
                    cx.notify();
                });
                if let Some(model) = picked {
                    on_pick(model, window, cx);
                }
            }
        };

        let panel = open.then(|| {
            let note = |text: &'static str| {
                div()
                    .px(px(s.pad_small))
                    .py(px(s.tiny))
                    .text_color(hsla(c.faint))
                    .child(text)
            };
            let count = rows.len();
            let height = row_height(&theme) * count.min(VISIBLE_ROWS) as f32;
            let list = {
                let theme = theme.clone();
                let state = state.clone();
                let options = options.clone();
                let rows = rows.clone();
                let selected = selected.clone();
                let provider = provider.clone();
                uniform_list(
                    "model-picker-list",
                    count,
                    move |range: Range<usize>, _, _| {
                        range
                            .map(|at| {
                                list_row(
                                    &theme,
                                    at,
                                    &rows[at],
                                    &options,
                                    &provider,
                                    selected.as_deref(),
                                    default_label,
                                    cursor == Some(at),
                                    &state,
                                    &on_pick,
                                )
                            })
                            .collect::<Vec<_>>()
                    },
                )
                .track_scroll(&scroll)
                .h(px(height))
            };
            div()
                .id("model-picker-panel")
                .flex()
                .flex_col()
                .p(px(s.tiny))
                .rounded(px(theme.radii.row))
                .border_1()
                .border_color(hsla(c.line))
                .bg(hsla(c.card_base))
                .text_size(px(s.text_small))
                .occlude()
                .child(
                    div()
                        .px(px(s.pad_small))
                        .py(px(s.tiny))
                        .truncate()
                        .border_b_1()
                        .border_color(hsla(c.line))
                        .text_color(hsla(if query.is_empty() { c.faint } else { c.text }))
                        .child(if query.is_empty() {
                            SharedString::from(words::filter())
                        } else {
                            SharedString::from(query.clone())
                        }),
                )
                .when(count > 0, |el| el.child(list))
                .when(options.is_empty(), |el| {
                    el.child(note(words::none_listed()))
                })
                .when(count == 0 && !options.is_empty(), |el| {
                    el.child(note(words::no_match()))
                })
        });

        div()
            .id(id)
            .track_focus(&focus)
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .on_key_down(keys)
            .when(open, |el| {
                el.on_mouse_down_out(move |_, _, cx| {
                    state.update(cx, |state, cx| {
                        state.close();
                        cx.notify();
                    });
                })
            })
            .child(trigger)
            .children(panel)
    }
}

fn row_height(theme: &Theme) -> f32 {
    theme.sizes.button + theme.sizes.tiny
}

#[allow(clippy::too_many_arguments)]
fn list_row(
    theme: &Theme,
    at: usize,
    row: &Row,
    options: &[ModelOption],
    fallback: &str,
    selected: Option<&str>,
    default_label: &'static str,
    highlighted: bool,
    state: &gpui::Entity<PickerState>,
    on_pick: &OnPick,
) -> AnyElement {
    let c = &theme.colors;
    let s = &theme.sizes;
    let line = div()
        .id(ElementId::NamedInteger(
            "model-picker-row".into(),
            at as u64,
        ))
        .w_full()
        .h(px(row_height(theme)))
        .px(px(s.pad_small))
        .flex()
        .items_center()
        .gap(px(s.icon_gap));
    let (label, model): (SharedString, Option<String>) = match row {
        Row::Provider(name) => {
            return line
                .text_color(hsla(c.faint))
                .child(div().min_w_0().truncate().child(name.clone()))
                .into_any_element();
        }
        Row::Default => (default_label.into(), None),
        Row::Model(index) => {
            let id = &options[*index].id;
            (split(id, fallback).1.to_owned().into(), Some(id.clone()))
        }
    };
    let available = pickable(row, options);
    let is_selected = model.as_deref() == selected;
    line.rounded(px(theme.radii.button))
        .text_color(hsla(if available { c.text } else { c.faint }))
        .when(highlighted, |el| {
            el.bg(hsla(c.hover)).text_color(hsla(c.ink))
        })
        .child(div().flex_1().min_w_0().truncate().child(label))
        .when(!available, |el| {
            el.child(div().flex_none().child(words::unavailable()))
        })
        .when(is_selected, |el| el.child(div().flex_none().child("✓")))
        .when(available, |el| {
            let state = state.clone();
            let on_pick = on_pick.clone();
            el.cursor_pointer()
                .when(!highlighted, |el| el.hover(|style| style.bg(hsla(c.quiet))))
                .on_click(move |_, window, cx| {
                    state.update(cx, |state, cx| {
                        state.close();
                        cx.notify();
                    });
                    on_pick(model.clone(), window, cx);
                })
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{ModelOption, Row, rows, step};

    fn options(ids: &[&str]) -> Vec<ModelOption> {
        ids.iter()
            .map(|id| ModelOption {
                id: (*id).to_owned(),
                available: true,
            })
            .collect()
    }

    #[test]
    fn rows_group_by_provider_and_filter_by_every_word() {
        let options = options(&["a/one", "b/two", "a/three", "bare"]);
        let header = |name: &str| Row::Provider(name.to_owned());
        assert_eq!(
            rows(&options, "cli", "CLI default", ""),
            [
                Row::Default,
                header("a"),
                Row::Model(0),
                Row::Model(2),
                header("b"),
                Row::Model(1),
                header("cli"),
                Row::Model(3),
            ]
        );
        assert_eq!(
            rows(&options, "cli", "CLI default", "A thr"),
            [header("a"), Row::Model(2)]
        );
        assert_eq!(rows(&options, "cli", "CLI default", "none"), []);
    }

    #[test]
    fn steps_skip_headers_and_unavailable_models_and_wrap() {
        let mut options = options(&["a/one", "a/two"]);
        options[0].available = false;
        let rows = rows(&options, "cli", "CLI default", "");
        // Default, header, unavailable, two.
        assert_eq!(step(&rows, &options, None, true), Some(0));
        assert_eq!(step(&rows, &options, None, false), Some(3));
        assert_eq!(step(&rows, &options, Some(0), true), Some(3));
        assert_eq!(step(&rows, &options, Some(3), true), Some(0));
        assert_eq!(step(&rows, &options, Some(0), false), Some(3));
        assert_eq!(step(&[], &options, None, true), None);
    }
}

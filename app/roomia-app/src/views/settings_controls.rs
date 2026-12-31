//! GPUI drawing for typed settings controls (switch, dropdown with Other, checkboxes, ordered
//! list, number, collapsible group header).
//!
//! Helpers are stateless: they take state from `state::settings_controls` plus plain flags such
//! as "is the menu open", draw from the theme, and report through a callback receiving a small
//! event enum; the caller owns state, applies the event and re-renders. Nothing here is wired
//! into the settings window yet. Keyboard: Enter or Space activates; Up/Down move focus in a
//! list; Shift+Up/Down move the focused item; Delete/Backspace removes it. Key handlers sit on
//! the control's element, so the caller must give that element keyboard focus.

use std::rc::Rc;

use gpui::{
    App, ClickEvent, Div, ElementId, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, Window, deferred,
    div, prelude::FluentBuilder, px,
};

use super::widgets::{disclosure, hsla, menu_card, toggle};
use crate::state::settings_controls::{
    CheckboxState, DropdownOtherState, NumberState, OrderedListState, Unit,
};
use crate::theme::Theme;

/// A shared event callback.
type Sink<E> = Rc<dyn Fn(E, &mut Window, &mut App)>;

fn sink<E: 'static>(f: impl Fn(E, &mut Window, &mut App) + 'static) -> Sink<E> {
    Rc::new(f)
}

// ---------------------------------------------------------------------------------------------
// Pure logic: events, key mapping, labels.
// ---------------------------------------------------------------------------------------------

/// True for the keys that activate a control: Enter and Space.
pub fn is_activate_key(key: &str) -> bool {
    matches!(key, "enter" | "space")
}

/// A switch was flipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchEvent {
    Toggled,
}

/// A collapsible header was clicked or activated by the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupEvent {
    Toggled,
}

/// What happened in a dropdown with an Other entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DropdownEvent {
    /// The button was activated: open or close the menu.
    ToggleMenu,
    /// A listed choice was picked (its value).
    Picked(String),
    /// The Other entry was picked.
    PickedOther,
    /// The Other text field was clicked: focus it for typing.
    FocusText,
}

/// What happened in a checkbox group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckboxEvent {
    /// The row at this index (in `CheckboxState::rows`) was toggled.
    Toggled(usize),
}

/// What happened in an ordered list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderedListEvent {
    MovedUp(usize),
    MovedDown(usize),
    Removed(usize),
    /// Arrow keys moved the focus to this item.
    Focused(usize),
}

/// What happened in a number field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NumberEvent {
    /// The minus button: one less in the shown unit.
    Decrement,
    /// The plus button: one more in the shown unit.
    Increment,
    /// The value text was clicked: focus it for typing.
    FocusText,
}

/// The ordered-list event a key press means for the item at `index` of `len`, or `None`.
/// Plain arrows move the focus, Shift+arrows move the item, Delete and Backspace remove it.
pub fn list_key_event(
    key: &str,
    shift: bool,
    index: usize,
    len: usize,
) -> Option<OrderedListEvent> {
    if index >= len {
        return None;
    }
    match (key, shift) {
        ("up", false) => (index > 0).then(|| OrderedListEvent::Focused(index - 1)),
        ("down", false) => (index + 1 < len).then(|| OrderedListEvent::Focused(index + 1)),
        ("up", true) => (index > 0).then_some(OrderedListEvent::MovedUp(index)),
        ("down", true) => (index + 1 < len).then_some(OrderedListEvent::MovedDown(index)),
        ("delete" | "backspace", _) => Some(OrderedListEvent::Removed(index)),
        _ => None,
    }
}

/// `1 minute`, `5 minutes`: the unit label made singular when the count is one.
pub fn number_label(count: u64, unit: Unit) -> String {
    let label = unit.label();
    if count == 1 {
        let singular = label.strip_suffix('s').unwrap_or(label);
        format!("{count} {singular}")
    } else {
        format!("{count} {label}")
    }
}

/// The header text of a collapsible group: `Title (2 of 5)` when counts are known.
pub fn group_title(title: &str, selected: Option<(usize, usize)>) -> String {
    match selected {
        Some((on, all)) => format!("{title} ({on} of {all})"),
        None => title.to_string(),
    }
}

// ---------------------------------------------------------------------------------------------
// Small drawing pieces.
// ---------------------------------------------------------------------------------------------

/// Makes the element report `event` on click or Enter/Space.
fn activatable<E: Clone + 'static>(
    el: Stateful<Div>,
    event: E,
    on_event: &Sink<E>,
) -> Stateful<Div> {
    let key_sink = on_event.clone();
    let key_event = event.clone();
    let click = on_event.clone();
    el.on_key_down(move |key: &KeyDownEvent, window, cx| {
        if is_activate_key(&key.keystroke.key) {
            key_sink(key_event.clone(), window, cx);
        }
    })
    .on_click(move |_: &ClickEvent, window, cx| click(event.clone(), window, cx))
}

/// A small square glyph button (the steppers and the list's up, down and remove).
fn icon_button(
    theme: &Theme,
    id: impl Into<ElementId>,
    glyph: &'static str,
    enabled: bool,
) -> Stateful<Div> {
    let c = &theme.colors;
    let s = &theme.sizes;
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(s.button + s.small))
        .rounded(px(theme.radii.button))
        .border_1()
        .border_color(hsla(c.line))
        .text_size(px(s.text_label))
        .text_color(hsla(if enabled { c.text } else { c.faint }))
        .when(enabled, |el| {
            el.cursor_pointer().hover(|style| style.bg(hsla(c.hover)))
        })
        .child(glyph)
}

/// A text box that shows `text` (or a faint placeholder), with the accent border while editing.
fn text_box(theme: &Theme, id: impl Into<ElementId>, text: &str, editing: bool) -> Stateful<Div> {
    let c = &theme.colors;
    let s = &theme.sizes;
    div()
        .id(id)
        .h(px(s.button + s.small))
        .px(px(s.pad_small))
        .flex()
        .items_center()
        .rounded(px(theme.radii.button))
        .border_1()
        .border_color(hsla(if editing { c.accent } else { c.line }))
        .cursor_text()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_size(px(s.text_label))
        .text_color(hsla(if text.is_empty() { c.faint } else { c.text }))
        .child(if text.is_empty() {
            "(empty)".to_string()
        } else {
            text.to_string()
        })
}

/// A checkbox square, filled with the accent and a tick when `checked`.
fn check_box(theme: &Theme, checked: bool) -> Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(s.button * 0.6))
        .rounded(px(theme.radii.button * 0.5))
        .border_1()
        .border_color(hsla(if checked { c.accent_2 } else { c.line }))
        .bg(hsla(if checked { c.accent } else { c.raised }))
        .text_size(px(s.text_small))
        .text_color(hsla(c.button_text))
        .when(checked, |el| el.child("✓"))
}

/// One row of a dropdown menu around `content`, filled and ticked when selected.
pub(super) fn menu_row(
    theme: &Theme,
    id: impl Into<ElementId>,
    content: impl IntoElement,
    selected: bool,
) -> Stateful<Div> {
    let c = &theme.colors;
    let s = &theme.sizes;
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .gap(px(s.icon_gap))
        .px(px(9.))
        .py(px(6.))
        .rounded(px(theme.radii.button))
        .cursor_pointer()
        .text_size(px(13.))
        .map(|el| {
            if selected {
                el.bg(hsla(c.hover)).text_color(hsla(c.ink))
            } else {
                el.text_color(hsla(c.text))
                    .hover(|style| style.bg(hsla(c.quiet)))
            }
        })
        .child(div().flex_1().min_w_0().child(content))
        .when(selected, |el| el.child(div().flex_none().child("✓")))
}

// ---------------------------------------------------------------------------------------------
// The controls.
// ---------------------------------------------------------------------------------------------

/// A switch for a bool. Click, Enter or Space reports `SwitchEvent::Toggled`.
pub fn switch_control(
    theme: &Theme,
    id: impl Into<ElementId>,
    on: bool,
    on_event: impl Fn(SwitchEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    activatable(toggle(theme, id, on), SwitchEvent::Toggled, &sink(on_event))
}

/// A collapsible group header: an arrow, the title and an optional `(on of all)` count. Click,
/// Enter or Space reports `GroupEvent::Toggled`.
pub fn group_header(
    theme: &Theme,
    id: impl Into<ElementId>,
    title: &str,
    selected: Option<(usize, usize)>,
    expanded: bool,
    on_event: impl Fn(GroupEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let c = &theme.colors;
    let s = &theme.sizes;
    let header = div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(s.icon_gap))
        .py(px(s.tiny))
        .cursor_pointer()
        .text_size(px(s.text_label))
        .font_weight(FontWeight::MEDIUM)
        .text_color(hsla(c.text))
        .hover(|style| style.text_color(hsla(c.accent_2)))
        .child(disclosure(theme, expanded))
        .child(group_title(title, selected));
    activatable(header, GroupEvent::Toggled, &sink(on_event))
}

/// A dropdown with an Other entry. `open` says whether the menu is showing. The button shows the
/// current choice (or "Other..."); the menu lists the available choices and Other; when Other is
/// picked a text box with the saved text shows under the button (`editing` gives it the accent
/// border).
pub fn dropdown_other(
    theme: &Theme,
    id: &str,
    state: &DropdownOtherState,
    open: bool,
    editing: bool,
    on_event: impl Fn(DropdownEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    let on_event = sink(on_event);
    let shown = if state.is_other() {
        "Other...".to_string()
    } else {
        state
            .listed()
            .into_iter()
            .find(|choice| choice.value == state.value())
            .map_or_else(|| state.value().to_string(), |choice| choice.label.clone())
    };
    let button = div()
        .id(SharedString::from(format!("{id}-button")))
        .h(px(s.button + s.small))
        .px(px(s.pad_small))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(s.icon_gap))
        .rounded(px(theme.radii.button))
        .border_1()
        .border_color(hsla(if open { c.accent } else { c.line }))
        .bg(hsla(c.raised))
        .cursor_pointer()
        .text_size(px(13.))
        .text_color(hsla(c.text))
        .hover(|style| style.bg(hsla(c.hover)))
        .child(shown)
        .child(div().text_color(hsla(c.muted)).child("▾"));
    let button = activatable(button, DropdownEvent::ToggleMenu, &on_event);

    let mut menu = menu_card(theme, SharedString::from(format!("{id}-menu")));
    for (index, choice) in state.listed().into_iter().enumerate() {
        if !choice.available {
            continue;
        }
        let selected = !state.is_other() && choice.value == state.value();
        let row = menu_row(
            theme,
            SharedString::from(format!("{id}-choice-{index}")),
            choice.label.clone(),
            selected,
        );
        menu = menu.child(activatable(
            row,
            DropdownEvent::Picked(choice.value.clone()),
            &on_event,
        ));
    }
    let other = menu_row(
        theme,
        SharedString::from(format!("{id}-other")),
        "Other...",
        state.is_other(),
    );
    menu = menu.child(activatable(other, DropdownEvent::PickedOther, &on_event));

    div()
        .flex()
        .flex_col()
        .gap(px(s.tiny))
        .child(
            div()
                .relative()
                .child(button)
                // Deferred so the list's hitboxes land after the window's click-away backdrop,
                // which would otherwise occlude them (`menu_card` alone is not enough).
                .when(open, |el| el.child(deferred(menu).with_priority(1))),
        )
        .when(state.is_other(), |el| {
            let field = text_box(
                theme,
                SharedString::from(format!("{id}-text")),
                state.value(),
                editing,
            );
            let click = on_event.clone();
            el.child(field.on_click(move |_: &ClickEvent, window, cx| {
                click(DropdownEvent::FocusText, window, cx)
            }))
        })
}

/// A checkbox group under a collapsible header. Rows that cannot be picked now are dimmed and
/// ignore clicks unless already checked (so a missing saved choice can still be unticked).
pub fn checkbox_group(
    theme: &Theme,
    id: &str,
    title: &str,
    state: &CheckboxState,
    expanded: bool,
    on_header: impl Fn(GroupEvent, &mut Window, &mut App) + 'static,
    on_event: impl Fn(CheckboxEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    let on_event = sink(on_event);
    let rows = state.rows();
    let on = rows.iter().filter(|row| row.checked).count();
    let mut body = div().flex().flex_col().pl(px(s.pad)).gap(px(s.tiny));
    for (index, row) in rows.iter().enumerate() {
        let enabled = row.available || row.checked;
        let label = if row.unknown {
            format!("{} (not listed)", row.label)
        } else {
            row.label.clone()
        };
        let line = div()
            .id(SharedString::from(format!("{id}-row-{index}")))
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .py(px(s.tiny))
            .text_size(px(s.text_label))
            .text_color(hsla(if enabled { c.text } else { c.faint }))
            .child(check_box(theme, row.checked))
            .child(label);
        body = body.child(if enabled {
            activatable(
                line.cursor_pointer(),
                CheckboxEvent::Toggled(index),
                &on_event,
            )
        } else {
            line
        });
    }
    div()
        .flex()
        .flex_col()
        .child(group_header(
            theme,
            SharedString::from(format!("{id}-header")),
            title,
            Some((on, rows.len())),
            expanded,
            on_header,
        ))
        .when(expanded, |el| el.child(body))
}

/// An ordered list, most preferred first, with move up, move down and remove buttons per item.
/// `focused` is the item the keyboard is on. Keys follow `list_key_event`.
pub fn ordered_list(
    theme: &Theme,
    id: &str,
    state: &OrderedListState,
    focused: Option<usize>,
    on_event: impl Fn(OrderedListEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    let on_event = sink(on_event);
    let items = state.items();
    let len = items.len();
    let mut list = div().flex().flex_col().gap(px(s.tiny));
    for (index, item) in items.iter().enumerate() {
        let button = |name: &str, glyph: &'static str, enabled: bool, event: OrderedListEvent| {
            let b = icon_button(
                theme,
                SharedString::from(format!("{id}-{name}-{index}")),
                glyph,
                enabled,
            );
            if enabled {
                activatable(b, event, &on_event)
            } else {
                b
            }
        };
        let key_sink = on_event.clone();
        let row = div()
            .id(SharedString::from(format!("{id}-item-{index}")))
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .px(px(s.pad_small))
            .py(px(s.tiny))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if focused == Some(index) {
                c.accent
            } else {
                c.line
            }))
            .on_key_down(move |key: &KeyDownEvent, window, cx| {
                let shift = key.keystroke.modifiers.shift;
                if let Some(event) = list_key_event(&key.keystroke.key, shift, index, len) {
                    key_sink(event, window, cx);
                }
            })
            .child(
                div()
                    .flex_none()
                    .w(px(s.pad))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(format!("{}", index + 1)),
            )
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(px(s.text_label))
                    .text_color(hsla(c.text))
                    .child(item.clone()),
            )
            .child(button(
                "up",
                "▲",
                index > 0,
                OrderedListEvent::MovedUp(index),
            ))
            .child(button(
                "down",
                "▼",
                index + 1 < len,
                OrderedListEvent::MovedDown(index),
            ))
            .child(button(
                "remove",
                "×",
                true,
                OrderedListEvent::Removed(index),
            ));
        list = list.child(row);
    }
    list
}

/// A number field: minus and plus buttons around the value with its unit, such as `5 minutes`.
/// `editing` gives the value the accent border; clicking it reports `NumberEvent::FocusText`.
/// The minus button is dimmed at the minimum and the plus button at the maximum, which the
/// caller says through `can_decrement` and `can_increment`.
pub fn number_field(
    theme: &Theme,
    id: &str,
    state: &NumberState,
    editing: bool,
    can_decrement: bool,
    can_increment: bool,
    on_event: impl Fn(NumberEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let s = &theme.sizes;
    let on_event = sink(on_event);
    let step = |name: &str, glyph: &'static str, enabled: bool, event: NumberEvent| {
        let b = icon_button(
            theme,
            SharedString::from(format!("{id}-{name}")),
            glyph,
            enabled,
        );
        if enabled {
            activatable(b, event, &on_event)
        } else {
            b
        }
    };
    let label = number_label(state.display_value(), state.unit());
    let click = on_event.clone();
    let value = text_box(
        theme,
        SharedString::from(format!("{id}-value")),
        &label,
        editing,
    )
    .min_w(px(s.button * 4.))
    .on_click(move |_: &ClickEvent, window, cx| click(NumberEvent::FocusText, window, cx));
    div()
        .flex()
        .items_center()
        .gap(px(s.icon_gap))
        .child(step("minus", "−", can_decrement, NumberEvent::Decrement))
        .child(value)
        .child(step("plus", "+", can_increment, NumberEvent::Increment))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activate_keys_are_enter_and_space() {
        assert!(is_activate_key("enter"));
        assert!(is_activate_key("space"));
        assert!(!is_activate_key("a"));
    }

    #[test]
    fn arrows_move_focus_and_shift_arrows_move_items() {
        assert_eq!(
            list_key_event("down", false, 0, 3),
            Some(OrderedListEvent::Focused(1))
        );
        assert_eq!(
            list_key_event("up", false, 2, 3),
            Some(OrderedListEvent::Focused(1))
        );
        assert_eq!(
            list_key_event("up", true, 2, 3),
            Some(OrderedListEvent::MovedUp(2))
        );
        assert_eq!(
            list_key_event("down", true, 0, 3),
            Some(OrderedListEvent::MovedDown(0))
        );
    }

    #[test]
    fn list_keys_stop_at_the_ends_and_ignore_bad_input() {
        assert_eq!(list_key_event("up", false, 0, 3), None);
        assert_eq!(list_key_event("down", false, 2, 3), None);
        assert_eq!(list_key_event("up", true, 0, 3), None);
        assert_eq!(list_key_event("down", true, 2, 3), None);
        assert_eq!(list_key_event("down", false, 5, 3), None);
        assert_eq!(list_key_event("x", false, 0, 3), None);
        assert_eq!(
            list_key_event("delete", false, 1, 3),
            Some(OrderedListEvent::Removed(1))
        );
    }

    #[test]
    fn number_label_is_singular_for_one() {
        assert_eq!(number_label(1, Unit::Minutes), "1 minute");
        assert_eq!(number_label(5, Unit::Minutes), "5 minutes");
        assert_eq!(number_label(0, Unit::Seconds), "0 seconds");
        assert_eq!(number_label(1, Unit::Hours), "1 hour");
    }

    #[test]
    fn group_title_shows_counts_when_known() {
        assert_eq!(group_title("Tools", Some((2, 5))), "Tools (2 of 5)");
        assert_eq!(group_title("Tools", None), "Tools");
    }
}

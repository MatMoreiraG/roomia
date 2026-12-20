//! Which control edits a setting and the state behind each control, with no GPUI types and no file
//! I/O.
//!
//! The owner's rule, by value type: a switch for a bool; a dropdown for a few fixed choices; a
//! dropdown with an Other entry that turns into a text field when Other is picked; checkboxes for
//! a multi-select; a plain text field only as a last resort; an ordered list for a preferred-first
//! list; a number with a unit. A saved value that the choices do not list is kept and shown, never
//! dropped or rewritten.

use std::collections::BTreeSet;

/// What a setting's value is made of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueKind {
    Bool,
    Number,
    Text,
    TextList,
}

/// One fixed choice. `available: false` means it cannot be picked now (a missing model, say), but
/// it stays listed when it is the saved value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub value: String,
    pub label: String,
    pub available: bool,
}

impl Choice {
    pub fn new(value: &str, label: &str, available: bool) -> Self {
        Self {
            value: value.to_string(),
            label: label.to_string(),
            available,
        }
    }
}

/// The unit a number is stored and shown in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Seconds,
    Minutes,
    Hours,
    /// Stored in milliseconds; shown as they are, since seconds would not be exact.
    Milliseconds,
    Percent,
    Megabytes,
    /// Stored in kibibytes; shown as they are.
    KibiBytes,
    /// Stored in bytes; shown as they are.
    Bytes,
}

impl Unit {
    pub fn label(self) -> &'static str {
        match self {
            Self::Seconds => "seconds",
            Self::Minutes => "minutes",
            Self::Hours => "hours",
            Self::Milliseconds => "milliseconds",
            Self::Percent => "percent",
            Self::Megabytes => "megabytes",
            Self::KibiBytes => "KiB",
            Self::Bytes => "bytes",
        }
    }

    /// How many seconds make one of this unit, for the time units.
    fn seconds(self) -> Option<u64> {
        match self {
            Self::Seconds => Some(1),
            Self::Minutes => Some(60),
            Self::Hours => Some(3600),
            Self::Milliseconds
            | Self::Percent
            | Self::Megabytes
            | Self::KibiBytes
            | Self::Bytes => None,
        }
    }
}

/// The widget for a setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Switch,
    Dropdown,
    DropdownOther,
    Checkboxes,
    OrderedList,
    /// `min` and `max` are in the unit the setting is stored in.
    Number {
        min: u64,
        max: u64,
        unit: Option<Unit>,
    },
    /// Last resort: no fixed choices to offer.
    Text,
}

/// The control for a value with a closed set of choices. See [`pick_control_free`] for a text
/// setting that also accepts a value of the user's own.
// Every settings row allows Other, so callers use `pick_control_free`; this stays for a closed set.
#[allow(dead_code)]
pub fn pick_control(kind: ValueKind, choices: &[Choice]) -> Control {
    pick_control_free(kind, choices, false)
}

/// As [`pick_control`], with `free` saying a text value outside the choices is allowed (the
/// dropdown then gets an Other entry). A number gets the widest range and no unit here; the caller
/// sets them. More than eight choices still make a dropdown: they are fixed choices all the same.
pub fn pick_control_free(kind: ValueKind, choices: &[Choice], free: bool) -> Control {
    match kind {
        ValueKind::Bool => Control::Switch,
        ValueKind::Number => Control::Number {
            min: 0,
            max: u64::MAX,
            unit: None,
        },
        ValueKind::Text if choices.is_empty() => Control::Text,
        ValueKind::Text if free => Control::DropdownOther,
        ValueKind::Text => Control::Dropdown,
        ValueKind::TextList if choices.is_empty() => Control::OrderedList,
        ValueKind::TextList => Control::Checkboxes,
    }
}

fn in_choices(choices: &[Choice], value: &str) -> bool {
    choices.iter().any(|choice| choice.value == value)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Picked {
    Choice(String),
    Other,
}

/// A dropdown with an Other entry. A saved value the choices do not list selects Other and keeps
/// its text, so it is shown as it was saved and written back unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DropdownOtherState {
    choices: Vec<Choice>,
    saved: String,
    picked: Picked,
    text: String,
}

impl DropdownOtherState {
    pub fn new(current: &str, choices: &[Choice]) -> Self {
        let known = in_choices(choices, current);
        Self {
            choices: choices.to_vec(),
            saved: current.to_string(),
            picked: if known {
                Picked::Choice(current.to_string())
            } else {
                Picked::Other
            },
            text: if known {
                String::new()
            } else {
                current.to_string()
            },
        }
    }

    /// The choices to list: the available ones, plus an unavailable one that is the saved value.
    pub fn listed(&self) -> Vec<&Choice> {
        self.choices
            .iter()
            .filter(|choice| choice.available || choice.value == self.saved)
            .collect()
    }

    /// Picks a listed choice. A value that is not listed, or not available, changes nothing.
    // The settings rows save the pick the dropdown reports; nothing calls this yet.
    #[allow(dead_code)]
    pub fn select(&mut self, value: &str) {
        if self.listed().iter().any(|choice| choice.value == value) {
            self.picked = Picked::Choice(value.to_string());
        }
    }

    /// Picks Other. The text typed before (or the saved unknown value) comes back.
    pub fn choose_other(&mut self) {
        self.picked = Picked::Other;
    }

    /// Sets the Other text. Does nothing while a fixed choice is picked.
    pub fn edit_text(&mut self, text: &str) {
        if self.is_other() {
            self.text = text.to_string();
        }
    }

    /// The value to save.
    pub fn value(&self) -> &str {
        match &self.picked {
            Picked::Choice(value) => value,
            Picked::Other => &self.text,
        }
    }

    pub fn is_other(&self) -> bool {
        self.picked == Picked::Other
    }
}

/// One checkbox row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckRow {
    pub value: String,
    pub label: String,
    pub available: bool,
    pub checked: bool,
    /// A saved value the choices do not list, kept as an extra row.
    pub unknown: bool,
}

/// A multi-select. Unknown saved values stay as extra rows after the choices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckboxState {
    rows: Vec<CheckRow>,
}

impl CheckboxState {
    pub fn new(saved: &[String], choices: &[Choice]) -> Self {
        let mut rows: Vec<CheckRow> = choices
            .iter()
            .map(|choice| CheckRow {
                value: choice.value.clone(),
                label: choice.label.clone(),
                available: choice.available,
                checked: saved.contains(&choice.value),
                unknown: false,
            })
            .collect();
        for value in saved {
            if !rows.iter().any(|row| &row.value == value) {
                rows.push(CheckRow {
                    value: value.clone(),
                    label: value.clone(),
                    available: true,
                    checked: true,
                    unknown: true,
                });
            }
        }
        Self { rows }
    }

    /// The rows to show: an unavailable choice only while it is checked.
    pub fn rows(&self) -> Vec<&CheckRow> {
        self.rows
            .iter()
            .filter(|row| row.available || row.checked)
            .collect()
    }

    /// Flips one row. A value with no row, or an unavailable one that is unchecked, changes
    /// nothing.
    pub fn toggle(&mut self, value: &str) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.value == value)
            && (row.available || row.checked)
        {
            row.checked = !row.checked;
        }
    }

    /// The checked values: the choices' order, then the unknown ones.
    pub fn values(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter(|row| row.checked)
            .map(|row| row.value.clone())
            .collect()
    }
}

/// A preferred-first list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OrderedListState {
    items: Vec<String>,
}

impl OrderedListState {
    pub fn new(items: &[String]) -> Self {
        let mut seen = BTreeSet::new();
        Self {
            items: items
                .iter()
                .filter(|item| seen.insert(item.as_str()))
                .cloned()
                .collect(),
        }
    }

    pub fn items(&self) -> &[String] {
        &self.items
    }

    pub fn move_up(&mut self, index: usize) {
        if index > 0 && index < self.items.len() {
            self.items.swap(index, index - 1);
        }
    }

    pub fn move_down(&mut self, index: usize) {
        if index + 1 < self.items.len() {
            self.items.swap(index, index + 1);
        }
    }

    pub fn remove(&mut self, index: usize) {
        if index < self.items.len() {
            self.items.remove(index);
        }
    }

    /// Adds at the end. A blank value or one already in the list changes nothing.
    pub fn push(&mut self, value: &str) {
        let value = value.trim();
        if !value.is_empty() && !self.items.iter().any(|item| item == value) {
            self.items.push(value.to_string());
        }
    }
}

/// A whole number with a unit. Stored in the setting's own unit; shown in the largest unit that
/// divides the stored value exactly, so converting there and back never drifts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NumberState {
    stored: u64,
    stored_unit: Unit,
    shown_unit: Unit,
    min: u64,
    max: u64,
}

impl NumberState {
    pub fn new(stored: u64, unit: Unit, min: u64, max: u64) -> Self {
        let mut state = Self {
            stored,
            stored_unit: unit,
            shown_unit: unit,
            min,
            max,
        };
        state.shown_unit = state.largest_unit(stored);
        state
    }

    /// The largest unit of the same kind that divides `stored` exactly (the stored unit itself
    /// when it is not a time unit or the value is zero).
    fn largest_unit(&self, stored: u64) -> Unit {
        let Some(base) = self.stored_unit.seconds() else {
            return self.stored_unit;
        };
        if stored == 0 {
            return self.stored_unit;
        }
        [Unit::Hours, Unit::Minutes, Unit::Seconds]
            .into_iter()
            .filter_map(|unit| Some((unit, unit.seconds()?)))
            .filter(|(_, size)| *size >= base && size % base == 0)
            .find(|(_, size)| stored.is_multiple_of(size / base))
            .map_or(self.stored_unit, |(unit, _)| unit)
    }

    /// How many stored units make one shown unit.
    fn factor(&self) -> u64 {
        match (self.shown_unit.seconds(), self.stored_unit.seconds()) {
            (Some(shown), Some(base)) if base > 0 => (shown / base).max(1),
            _ => 1,
        }
    }

    /// The stored value.
    // The rows save `parse`'s result; nothing reads the stored value back.
    #[allow(dead_code)]
    pub fn value(&self) -> u64 {
        self.stored
    }

    pub fn unit(&self) -> Unit {
        self.shown_unit
    }

    /// The stored value in the shown unit.
    pub fn display_value(&self) -> u64 {
        self.stored / self.factor()
    }

    /// The text for the field, such as `5 minutes`.
    // The number field draws `display_value` and `unit` itself; nothing formats the whole text.
    #[allow(dead_code)]
    pub fn display(&self) -> String {
        format!("{} {}", self.display_value(), self.shown_unit.label())
    }

    /// Reads what the user typed, in the shown unit. On success the stored value changes and is
    /// returned; on failure nothing changes and the message says what is wrong.
    pub fn parse(&mut self, text: &str) -> Result<u64, String> {
        let text = text.trim();
        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err("Enter a whole number".to_string());
        }
        let shown: u64 = text.parse().map_err(|_| self.range_message())?;
        let stored = shown
            .checked_mul(self.factor())
            .filter(|stored| (self.min..=self.max).contains(stored))
            .ok_or_else(|| self.range_message())?;
        self.stored = stored;
        Ok(stored)
    }

    /// `Use 5 to 60 minutes`, in the shown unit: the lowest whole number that is in range up to
    /// the highest.
    pub fn range_message(&self) -> String {
        let factor = self.factor();
        let low = self.min.div_ceil(factor);
        let high = self.max / factor;
        if low <= high {
            format!("Use {low} to {high} {}", self.shown_unit.label())
        } else {
            format!(
                "Use {} to {} {}",
                self.min,
                self.max,
                self.stored_unit.label()
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choices() -> Vec<Choice> {
        vec![
            Choice::new("a", "A", true),
            Choice::new("b", "B", true),
            Choice::new("gone", "Gone", false),
        ]
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn picks_a_control_by_value_type() {
        let some = choices();
        assert_eq!(pick_control(ValueKind::Bool, &[]), Control::Switch);
        assert_eq!(pick_control(ValueKind::Text, &some), Control::Dropdown);
        assert_eq!(
            pick_control_free(ValueKind::Text, &some, true),
            Control::DropdownOther
        );
        assert_eq!(pick_control(ValueKind::Text, &[]), Control::Text);
        assert_eq!(pick_control_free(ValueKind::Text, &[], true), Control::Text);
        assert_eq!(
            pick_control(ValueKind::TextList, &some),
            Control::Checkboxes
        );
        assert_eq!(pick_control(ValueKind::TextList, &[]), Control::OrderedList);
        assert!(matches!(
            pick_control(ValueKind::Number, &[]),
            Control::Number { .. }
        ));
    }

    #[test]
    fn dropdown_with_a_known_value_selects_it() {
        let state = DropdownOtherState::new("b", &choices());
        assert_eq!(state.value(), "b");
        assert!(!state.is_other());
    }

    #[test]
    fn unknown_saved_value_selects_other_and_is_kept() {
        let mut state = DropdownOtherState::new("custom-1", &choices());
        assert!(state.is_other());
        assert_eq!(state.value(), "custom-1");
        state.select("a");
        assert_eq!(state.value(), "a");
        state.choose_other();
        assert_eq!(state.value(), "custom-1");
        state.edit_text("custom-2");
        assert_eq!(state.value(), "custom-2");
    }

    #[test]
    fn edit_text_is_ignored_while_a_choice_is_picked() {
        let mut state = DropdownOtherState::new("a", &choices());
        state.edit_text("x");
        assert_eq!(state.value(), "a");
        state.choose_other();
        assert_eq!(state.value(), "");
    }

    #[test]
    fn select_ignores_values_not_listed() {
        let mut state = DropdownOtherState::new("a", &choices());
        state.select("nope");
        assert_eq!(state.value(), "a");
        state.select("gone");
        assert_eq!(state.value(), "a");
    }

    #[test]
    fn unavailable_saved_choice_stays_listed_and_selectable() {
        let mut state = DropdownOtherState::new("gone", &choices());
        assert!(!state.is_other());
        assert_eq!(state.value(), "gone");
        assert!(state.listed().iter().any(|choice| choice.value == "gone"));
        state.select("a");
        state.select("gone");
        assert_eq!(state.value(), "gone");
        let other = DropdownOtherState::new("a", &choices());
        assert!(!other.listed().iter().any(|choice| choice.value == "gone"));
    }

    #[test]
    fn checkboxes_follow_the_choices_then_unknown_values() {
        let saved = strings(&["zzz", "b", "yyy"]);
        let mut state = CheckboxState::new(&saved, &choices());
        assert_eq!(state.values(), strings(&["b", "zzz", "yyy"]));
        state.toggle("a");
        assert_eq!(state.values(), strings(&["a", "b", "zzz", "yyy"]));
        state.toggle("zzz");
        assert_eq!(state.values(), strings(&["a", "b", "yyy"]));
        state.toggle("missing");
        assert_eq!(state.values(), strings(&["a", "b", "yyy"]));
    }

    #[test]
    fn unknown_value_row_is_marked_and_unavailable_hidden_until_checked() {
        let state = CheckboxState::new(&strings(&["zzz"]), &choices());
        let rows = state.rows();
        assert!(rows.iter().any(|row| row.value == "zzz" && row.unknown));
        assert!(!rows.iter().any(|row| row.value == "gone"));
        let mut state = CheckboxState::new(&strings(&["gone"]), &choices());
        assert!(state.rows().iter().any(|row| row.value == "gone"));
        state.toggle("gone");
        state.toggle("gone");
        assert!(state.values().is_empty());
    }

    #[test]
    fn ordered_list_moves_and_ignores_bad_indexes() {
        let mut list = OrderedListState::new(&strings(&["a", "b", "c"]));
        list.move_up(0);
        list.move_down(2);
        list.move_up(9);
        list.move_down(9);
        list.remove(9);
        assert_eq!(list.items(), strings(&["a", "b", "c"]));
        list.move_up(2);
        assert_eq!(list.items(), strings(&["a", "c", "b"]));
        list.move_down(0);
        assert_eq!(list.items(), strings(&["c", "a", "b"]));
        list.remove(1);
        assert_eq!(list.items(), strings(&["c", "b"]));
    }

    #[test]
    fn ordered_list_push_skips_duplicates_and_blanks() {
        let mut list = OrderedListState::new(&strings(&["a", "a", "b"]));
        assert_eq!(list.items(), strings(&["a", "b"]));
        list.push("a");
        list.push("  ");
        list.push("c");
        assert_eq!(list.items(), strings(&["a", "b", "c"]));
    }

    #[test]
    fn number_shows_the_largest_exact_unit() {
        let hours = NumberState::new(7200, Unit::Seconds, 0, 100_000);
        assert_eq!((hours.display_value(), hours.unit()), (2, Unit::Hours));
        let minutes = NumberState::new(300, Unit::Seconds, 0, 100_000);
        assert_eq!(minutes.display(), "5 minutes");
        let seconds = NumberState::new(90, Unit::Seconds, 0, 100_000);
        assert_eq!(seconds.display(), "90 seconds");
        let from_minutes = NumberState::new(120, Unit::Minutes, 0, 10_000);
        assert_eq!(from_minutes.display(), "2 hours");
        let percent = NumberState::new(50, Unit::Percent, 0, 100);
        assert_eq!(percent.display(), "50 percent");
        let size = NumberState::new(3600, Unit::Megabytes, 0, 10_000);
        assert_eq!(size.display(), "3600 megabytes");
        let zero = NumberState::new(0, Unit::Seconds, 0, 10);
        assert_eq!(zero.display(), "0 seconds");
    }

    #[test]
    fn number_round_trips_without_drift() {
        for stored in [1, 59, 60, 61, 3600, 3601, 86_400, 123_456] {
            let mut state = NumberState::new(stored, Unit::Seconds, 0, u64::MAX / 2);
            let text = state.display_value().to_string();
            assert_eq!(state.parse(&text), Ok(stored));
            assert_eq!(state.value(), stored);
        }
    }

    #[test]
    fn number_parse_converts_back_to_the_stored_unit() {
        let mut state = NumberState::new(300, Unit::Seconds, 10, 7200);
        assert_eq!(state.parse(" 7 "), Ok(420));
        assert_eq!(state.value(), 420);
    }

    #[test]
    fn number_rejects_out_of_range_and_names_the_range() {
        let mut state = NumberState::new(300, Unit::Seconds, 60, 3600);
        assert_eq!(state.parse("0"), Err("Use 1 to 60 minutes".to_string()));
        assert_eq!(state.parse("61"), Err("Use 1 to 60 minutes".to_string()));
        assert_eq!(state.value(), 300);
        assert_eq!(state.parse("60"), Ok(3600));
    }

    #[test]
    fn number_rejects_text_and_overflow() {
        let mut state = NumberState::new(300, Unit::Seconds, 0, u64::MAX);
        assert!(state.parse("").is_err());
        assert!(state.parse("-5").is_err());
        assert!(state.parse("1.5").is_err());
        assert!(state.parse("abc").is_err());
        assert!(state.parse("99999999999999999999999").is_err());
        assert!(state.parse(&u64::MAX.to_string()).is_err());
        assert_eq!(state.value(), 300);
    }

    #[test]
    fn range_message_falls_back_to_the_stored_unit() {
        let state = NumberState::new(120, Unit::Seconds, 61, 119);
        assert_eq!(state.display(), "2 minutes");
        assert_eq!(state.range_message(), "Use 61 to 119 seconds");
    }
}

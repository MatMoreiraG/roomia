//! The Settings "Default model" dropdown as plain state: which entries it lists, which one is
//! selected, and what picking one means. The view draws it; nothing here knows GPUI.
//!
//! The list is every model `roomia_core::models` knows for the account's agent; a locked one is
//! shown but cannot be picked. When the list is empty (unknown agent) there is no menu and the row
//! keeps its text field.

use roomia_core::models::{ModelChoice, ModelState};

/// One line of the menu.
#[derive(Clone, Debug, PartialEq)]
pub enum ModelEntry {
    /// Clears `call_defaults.<account>.model`.
    NoDefault,
    Model(ModelChoice),
    /// A saved model the list does not have, unconfirmed; kept so it is not dropped.
    Custom(String),
    /// Opens the text field for a model that is not listed.
    Other,
}

impl ModelEntry {
    pub fn locked(&self) -> bool {
        matches!(self, Self::Model(model) if model.state == ModelState::Locked)
    }

    /// Whether the line carries the "unconfirmed" tag.
    pub fn unconfirmed(&self) -> bool {
        match self {
            Self::Model(model) => model.state == ModelState::Unconfirmed,
            Self::Custom(_) => true,
            Self::NoDefault | Self::Other => false,
        }
    }
}

/// What picking a line does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelPick {
    /// Save this text; empty removes the default.
    Save(String),
    /// Show the text input.
    TypeIn,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelMenu {
    entries: Vec<ModelEntry>,
    saved: String,
}

impl ModelMenu {
    /// The menu for a saved value (empty: none) and the agent's models; `None` when the list is
    /// empty, so the row keeps its text field.
    pub fn new(models: &[ModelChoice], saved: &str) -> Option<Self> {
        if models.is_empty() {
            return None;
        }
        let saved = saved.trim().to_owned();
        let mut entries = vec![ModelEntry::NoDefault];
        if !saved.is_empty() && !models.iter().any(|model| model.id == saved) {
            entries.push(ModelEntry::Custom(saved.clone()));
        }
        entries.extend(models.iter().cloned().map(ModelEntry::Model));
        entries.push(ModelEntry::Other);
        Some(Self { entries, saved })
    }

    pub fn entries(&self) -> &[ModelEntry] {
        &self.entries
    }

    /// The saved model as the menu was built with it (empty: none).
    pub fn saved(&self) -> &str {
        &self.saved
    }

    /// The line of the saved value: "no default" when nothing is saved, else its model or the
    /// custom line. Never `Other`.
    pub fn current(&self) -> usize {
        self.entries
            .iter()
            .position(|entry| match entry {
                ModelEntry::NoDefault => self.saved.is_empty(),
                ModelEntry::Model(model) => model.id == self.saved,
                ModelEntry::Custom(id) => *id == self.saved,
                ModelEntry::Other => false,
            })
            .unwrap_or(0)
    }

    /// What the closed dropdown shows, and whether it is a placeholder.
    pub fn shown(&self) -> (String, bool) {
        match &self.entries[self.current()] {
            ModelEntry::NoDefault => ("no default".to_owned(), true),
            entry @ ModelEntry::Model(model) if entry.locked() => {
                (format!("{} (locked)", model.label), false)
            }
            ModelEntry::Model(model) => (model.label.clone(), false),
            ModelEntry::Custom(id) => (format!("{id} (unconfirmed)"), false),
            ModelEntry::Other => ("Other...".to_owned(), false),
        }
    }

    /// The cursor after an arrow key; it skips locked lines and stops at both ends.
    pub fn step(&self, cursor: usize, down: bool) -> usize {
        let open = |index: &usize| !self.entries[*index].locked();
        let next = if down {
            (cursor + 1..self.entries.len()).find(open)
        } else {
            (0..cursor).rev().find(open)
        };
        next.unwrap_or(cursor)
    }

    /// What picking a line does; `None` past the end and for a locked model.
    pub fn pick(&self, index: usize) -> Option<ModelPick> {
        Some(match self.entries.get(index).filter(|e| !e.locked())? {
            ModelEntry::NoDefault => ModelPick::Save(String::new()),
            ModelEntry::Model(model) => ModelPick::Save(model.id.clone()),
            ModelEntry::Custom(id) => ModelPick::Save(id.clone()),
            ModelEntry::Other => ModelPick::TypeIn,
        })
    }
}

#[cfg(test)]
mod tests {
    use roomia_core::models::models_for;

    use super::*;

    #[test]
    fn an_empty_list_has_no_menu_and_keeps_the_text_field() {
        assert_eq!(ModelMenu::new(&[], ""), None);
        assert_eq!(ModelMenu::new(&models_for("nobody", "Pro"), "x"), None);
    }

    #[test]
    fn the_menu_lists_no_default_the_models_and_other() {
        let models = models_for("agy", "AI Pro");
        let menu = ModelMenu::new(&models, "").unwrap();
        let entries = menu.entries();
        assert_eq!(entries.len(), models.len() + 2);
        assert_eq!(entries[0], ModelEntry::NoDefault);
        assert_eq!(entries.last(), Some(&ModelEntry::Other));
        assert!(entries.iter().any(|entry| matches!(
            entry,
            ModelEntry::Model(model) if model.id == "gemini-4-carbon-high"
        )));
        assert_eq!(menu.current(), 0);
        assert_eq!(menu.shown(), ("no default".to_owned(), true));
        assert_eq!(menu.pick(0), Some(ModelPick::Save(String::new())));
        assert_eq!(menu.pick(entries.len() - 1), Some(ModelPick::TypeIn));
        assert_eq!(menu.pick(entries.len()), None);
    }

    #[test]
    fn a_listed_saved_model_is_selected() {
        let models = models_for("agy", "AI Pro");
        let menu = ModelMenu::new(&models, "gemini-4-carbon-high").unwrap();
        assert_eq!(menu.shown(), ("Gemini 4 Carbon (high)".to_owned(), false));
        assert_eq!(
            menu.pick(menu.current()),
            Some(ModelPick::Save("gemini-4-carbon-high".to_owned()))
        );
        assert!(
            !menu
                .entries()
                .iter()
                .any(|e| matches!(e, ModelEntry::Custom(_)))
        );
    }

    #[test]
    fn a_saved_model_missing_from_the_list_is_kept_and_unconfirmed() {
        let models = models_for("agy", "AI Pro");
        let menu = ModelMenu::new(&models, "gemini-3-gone").unwrap();
        assert_eq!(
            menu.entries()[1],
            ModelEntry::Custom("gemini-3-gone".to_owned())
        );
        assert!(menu.entries()[1].unconfirmed());
        assert_eq!(menu.saved(), "gemini-3-gone");
        assert_eq!(menu.current(), 1);
        assert_eq!(
            menu.shown(),
            ("gemini-3-gone (unconfirmed)".to_owned(), false)
        );
        // Picking it again saves the same text.
        assert_eq!(
            menu.pick(1),
            Some(ModelPick::Save("gemini-3-gone".to_owned()))
        );
    }

    fn index_of(menu: &ModelMenu, id: &str) -> usize {
        menu.entries()
            .iter()
            .position(|entry| matches!(entry, ModelEntry::Model(model) if model.id == id))
            .expect(id)
    }

    #[test]
    fn a_locked_row_is_listed_and_not_pickable() {
        let menu = ModelMenu::new(&models_for("agy", "Free"), "gemini-4-carbon-high").unwrap();
        let carbon = index_of(&menu, "gemini-4-carbon-high");
        assert!(menu.entries()[carbon].locked());
        assert_eq!(menu.pick(carbon), None);
        // A saved model the plan now refuses is still shown, not replaced.
        assert_eq!(menu.current(), carbon);
        assert_eq!(
            menu.shown(),
            ("Gemini 4 Carbon (high) (locked)".to_owned(), false)
        );
        let hydrogen = index_of(&menu, "gemini-4-hydrogen-high");
        assert_eq!(
            menu.pick(hydrogen),
            Some(ModelPick::Save("gemini-4-hydrogen-high".to_owned()))
        );
    }

    #[test]
    fn the_keyboard_step_skips_locked_rows() {
        let menu = ModelMenu::new(&models_for("agy", "Free"), "").unwrap();
        let hydrogen = index_of(&menu, "gemini-4-hydrogen-high");
        let other = menu.entries().len() - 1;
        assert_eq!(menu.step(0, true), hydrogen);
        assert_eq!(menu.step(hydrogen, true), other);
        assert_eq!(menu.step(other, false), hydrogen);
        assert_eq!(menu.step(hydrogen, false), 0);
    }

    #[test]
    fn an_id_typed_under_other_is_saved_as_unconfirmed() {
        let models = models_for("agy", "Free");
        let menu = ModelMenu::new(&models, "").unwrap();
        assert_eq!(menu.pick(menu.entries().len() - 1), Some(ModelPick::TypeIn));
        // The page builds the menu again with the typed text as the saved value.
        let menu = ModelMenu::new(&models, "  my-model ").unwrap();
        assert!(menu.entries()[menu.current()].unconfirmed());
        assert_eq!(
            menu.pick(menu.current()),
            Some(ModelPick::Save("my-model".to_owned()))
        );
    }

    #[test]
    fn arrow_keys_stop_at_both_ends() {
        let menu = ModelMenu::new(&models_for("claude", "Pro"), "").unwrap();
        let last = menu.entries().len() - 1;
        assert_eq!(menu.step(0, false), 0);
        assert_eq!(menu.step(0, true), 1);
        assert_eq!(menu.step(last, true), last);
        assert_eq!(menu.step(last, false), last - 1);
    }
}

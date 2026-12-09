//! The Settings "Default model" dropdown as plain state: which entries it lists, which one is
//! selected, and what picking one means. The view draws it; nothing here knows GPUI.
//!
//! The list is `roomia_core::models::models_for` for the account's plan. When that list is empty
//! (unknown agent or plan) there is no menu and the row keeps its text field.

use roomia_core::models::ModelChoice;

/// One line of the menu.
#[derive(Clone, Debug, PartialEq)]
pub enum ModelEntry {
    /// Clears `call_defaults.<account>.model`.
    NoDefault,
    Model(ModelChoice),
    /// A saved model the plan's list does not have; kept so it is not dropped.
    Custom(String),
    /// Opens the text field for a model that is not listed.
    Other,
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
    /// The menu for a saved value (empty: none) and the plan's models; `None` when the list is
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
            ModelEntry::Model(model) => (model.label.clone(), false),
            ModelEntry::Custom(id) => (format!("{id} (custom)"), false),
            ModelEntry::Other => ("Other...".to_owned(), false),
        }
    }

    /// The cursor after an arrow key; it stops at both ends.
    pub fn step(&self, cursor: usize, down: bool) -> usize {
        let last = self.entries.len() - 1;
        if down {
            (cursor + 1).min(last)
        } else {
            cursor.saturating_sub(1)
        }
    }

    pub fn pick(&self, index: usize) -> Option<ModelPick> {
        Some(match self.entries.get(index)? {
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
    fn a_saved_model_outside_the_list_stays_as_custom() {
        let models = models_for("agy", "Free");
        let menu = ModelMenu::new(&models, "gemini-4-carbon-high").unwrap();
        assert_eq!(
            menu.entries()[1],
            ModelEntry::Custom("gemini-4-carbon-high".to_owned())
        );
        assert_eq!(menu.current(), 1);
        assert_eq!(
            menu.shown(),
            ("gemini-4-carbon-high (custom)".to_owned(), false)
        );
        // Picking it again saves the same text.
        assert_eq!(
            menu.pick(1),
            Some(ModelPick::Save("gemini-4-carbon-high".to_owned()))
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

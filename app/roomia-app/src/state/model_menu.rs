//! The Settings "Default model" dropdown as plain state: which entries it lists, which one is
//! selected, and what picking one means. The view draws it; nothing here knows GPUI.
//!
//! The list is every model `roomia_core::models` knows for the account's agent; a locked one is
//! shown but cannot be picked. When the list is empty (unknown agent) there is no menu and the row
//! keeps its text field.

use roomia_core::{
    adapters::opencode::ListedModel,
    models::{Catalog, ModelChoice, ModelState, fit_effort},
};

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
    pub fn opencode(model: &ListedModel) -> Self {
        let (state, reason) = if model.enabled {
            (ModelState::Available, None)
        } else {
            (ModelState::Locked, Some("not enabled for this account"))
        };
        Self::Model(ModelChoice {
            id: format!("{}/{}", model.provider, model.model),
            label: model.model.clone(),
            free: Some(model.free),
            tier: None,
            state,
            reason,
            effort_in_id: false,
            variants: Vec::new(),
        })
    }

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
        if !saved.is_empty() && !models.iter().any(|model| holds(model, &saved)) {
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
                ModelEntry::Model(model) => holds(model, &self.saved),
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
            ModelEntry::Model(model) if model.effort_in_id => {
                let current = self.entries.iter().find_map(|entry| match entry {
                    ModelEntry::Model(model) => selected_effort(model, &self.saved),
                    _ => None,
                });
                let valid: Vec<&str> = model
                    .variants
                    .iter()
                    .map(|(effort, _)| effort.as_str())
                    .collect();
                let effort = fit_effort(current, &valid)?;
                let (_, id) = model.variants.iter().find(|(name, _)| name == effort)?;
                ModelPick::Save(id.clone())
            }
            ModelEntry::Model(model) => ModelPick::Save(model.id.clone()),
            ModelEntry::Custom(id) => ModelPick::Save(id.clone()),
            ModelEntry::Other => ModelPick::TypeIn,
        })
    }
}

/// The effort encoded by the saved model id.
pub fn selected_effort<'a>(model: &'a ModelChoice, saved: &str) -> Option<&'a str> {
    let saved = saved.trim();
    model
        .variants
        .iter()
        .find(|(_, id)| id == saved)
        .map(|(effort, _)| effort.as_str())
}

fn holds(model: &ModelChoice, saved: &str) -> bool {
    (!model.effort_in_id && model.id == saved) || selected_effort(model, saved).is_some()
}

/// The effort dropdown under the model one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortMenu {
    pub efforts: Vec<String>,
    /// The model whose callable id carries the effort.
    pub model: Option<ModelChoice>,
}

impl EffortMenu {
    /// Label and saved value of each line.
    pub fn choices(&self) -> impl Iterator<Item = (&str, &str)> {
        let none = self
            .model
            .as_ref()
            .is_none_or(|model| !model.effort_in_id)
            .then_some(("no default", ""));
        none.into_iter().chain(
            self.efforts
                .iter()
                .map(|effort| (effort.as_str(), effort.as_str())),
        )
    }

    pub fn model_id(&self, effort: &str) -> Option<&str> {
        let model = self.model.as_ref()?;
        if effort.is_empty() && !model.effort_in_id {
            return Some(&model.id);
        }
        model
            .variants
            .iter()
            .find(|(name, _)| name == effort)
            .map(|(_, id)| id.as_str())
    }
}

/// What an account's effort row is for its chosen model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EffortRow {
    /// The agent has no effort setting, or the model takes none.
    Hidden,
    /// roomia does not know the model: the effort stays a text row.
    Text,
    Menu(EffortMenu),
}

impl EffortRow {
    pub fn new(program: &str, model: &str, catalog: &Catalog, models: &[ModelChoice]) -> Self {
        let model = model.trim();
        let composed = models.iter().find(|choice| {
            !choice.variants.is_empty()
                && (selected_effort(choice, model).is_some()
                    || (program != "agy" && choice.id == model))
        });
        let efforts = catalog.efforts_for(program, model);
        if !efforts.is_empty() && (program != "agy" || composed.is_some()) {
            Self::Menu(EffortMenu {
                efforts,
                model: composed.cloned(),
            })
        } else if catalog.takes_no_effort(program, model) {
            Self::Hidden
        } else {
            Self::Text
        }
    }
}

#[cfg(test)]
mod tests {
    use roomia_core::models::models_for_listed;

    use super::*;

    /// The fallback table: `models_for` would read this machine's cached CLI catalog.
    fn models_for(agent: &str, plan: &str) -> Vec<ModelChoice> {
        models_for_listed(agent, plan, &[])
    }

    fn effort_row(program: &str, model: &str) -> EffortRow {
        EffortRow::new(
            program,
            model,
            &Catalog::default(),
            &models_for(program, ""),
        )
    }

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
            ModelEntry::Model(model) if model.id == "gemini-4-carbon"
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
        assert_eq!(menu.shown(), ("Gemini 4 Carbon".to_owned(), false));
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
        let carbon = index_of(&menu, "gemini-4-carbon");
        assert!(menu.entries()[carbon].locked());
        assert_eq!(menu.pick(carbon), None);
        // A saved model the plan now refuses is still shown, not replaced.
        assert_eq!(menu.current(), carbon);
        assert_eq!(menu.shown(), ("Gemini 4 Carbon (locked)".to_owned(), false));
        let hydrogen = index_of(&menu, "gemini-4-hydrogen");
        assert_eq!(
            menu.pick(hydrogen),
            Some(ModelPick::Save("gemini-4-hydrogen-high".to_owned()))
        );
    }

    #[test]
    fn a_disabled_opencode_model_stays_visible_with_its_lock_reason() {
        let mut listed = ListedModel {
            provider: "paid".into(),
            model: "off".into(),
            variants: Vec::new(),
            enabled: false,
            free: false,
        };
        let entry = ModelEntry::opencode(&listed);
        assert!(entry.locked());
        let ModelEntry::Model(choice) = entry else {
            panic!("expected an OpenCode model");
        };
        assert_eq!(choice.label, "off");
        assert_eq!(choice.reason, Some("not enabled for this account"));
        listed.model = "on".into();
        listed.enabled = true;
        let ModelEntry::Model(enabled) = ModelEntry::opencode(&listed) else {
            panic!("expected an OpenCode model");
        };
        let menu = ModelMenu::new(&[choice, enabled], "paid/off").unwrap();
        assert_eq!(menu.pick(menu.current()), None);
        assert_eq!(menu.step(0, true), 2);
        assert_eq!(menu.pick(2), Some(ModelPick::Save("paid/on".into())));
    }

    #[test]
    fn the_keyboard_step_skips_locked_rows() {
        let menu = ModelMenu::new(&models_for("agy", "Free"), "").unwrap();
        let hydrogen = index_of(&menu, "gemini-4-hydrogen");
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
    fn an_agy_pick_keeps_the_effort_when_the_tier_takes_it() {
        let models = models_for("agy", "AI Pro");
        let pick = |saved: &str, id: &str| {
            let menu = ModelMenu::new(&models, saved).unwrap();
            menu.pick(index_of(&menu, id))
        };
        let saves = |id: &str| Some(ModelPick::Save(id.to_owned()));
        assert_eq!(
            pick("gemini-4-neon-low", "gemini-4-carbon"),
            saves("gemini-4-carbon-low")
        );
        assert_eq!(
            pick("gemini-4-neon-xhigh", "gemini-4-carbon"),
            saves("gemini-4-carbon-medium")
        );
        assert_eq!(
            pick("claude-opus-5-5-high", "gemini-4-neon"),
            saves("gemini-4-neon-medium")
        );
        // An id that does not split cleanly stays as it is.
        for id in ["gemini-4-carbon", "gemini-4-carbon-xhigh"] {
            let menu = ModelMenu::new(&models, id).unwrap();
            assert_eq!(
                menu.entries()[menu.current()],
                ModelEntry::Custom(id.into())
            );
        }
    }

    #[test]
    fn the_effort_row_follows_the_agent_and_the_model() {
        for model in ["", "opencode/big-pickle", "my-model"] {
            assert_eq!(effort_row("opencode", model), EffortRow::Hidden);
        }
        assert_eq!(effort_row("claude", "my-model"), EffortRow::Text);
        assert_eq!(
            effort_row("agy", "claude-sonnet-5-5-medium"),
            EffortRow::Hidden
        );
        assert_eq!(
            effort_row("agy", "gemini-pro-orchestrator"),
            EffortRow::Hidden
        );
        let EffortRow::Menu(carbon) = effort_row("agy", "gemini-4-carbon-low") else {
            panic!("carbon has efforts");
        };
        assert_eq!(
            carbon.model.as_ref().map(|model| model.id.as_str()),
            Some("gemini-4-carbon")
        );
        assert_eq!(
            carbon.choices().collect::<Vec<_>>(),
            [("low", "low"), ("medium", "medium"), ("high", "high")]
        );
        let EffortRow::Menu(codex) = effort_row("codex", "") else {
            panic!("codex has efforts");
        };
        assert_eq!(codex.model, None);
        assert_eq!(codex.choices().collect::<Vec<_>>()[0], ("no default", ""));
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

//! The Settings "Default models" rows of OpenCode as plain state: what each row's dropdowns list
//! and the list each edit leaves to save. The view draws it; nothing here knows GPUI.
//!
//! A row is one entry of `call_defaults.opencode.models`, `provider/model[#variant]`, preferred
//! first. With no catalog the saved rows stay as they are: they can only be moved or removed.

use roomia_core::adapters::opencode::ListedModel;

use super::model_menu::ModelEntry;

/// One change to the rows. Rows are counted from 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowEdit {
    Add,
    Remove(usize),
    Up(usize),
    Down(usize),
    Provider(usize, String),
    Model(usize, String),
    /// Empty: no variant.
    Variant(usize, String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelRows {
    rows: Vec<String>,
    /// Sorted by provider, then model.
    catalog: Vec<ListedModel>,
}

/// A row's provider, model and variant (empty: none).
pub fn parts(row: &str) -> (&str, &str, &str) {
    let (id, variant) = row.split_once('#').unwrap_or((row, ""));
    let (provider, model) = id.split_once('/').unwrap_or((id, ""));
    (provider, model, variant)
}

fn entry(provider: &str, model: &str, variant: &str) -> String {
    let mut row = format!("{provider}/{model}");
    if !variant.is_empty() {
        row.push('#');
        row.push_str(variant);
    }
    row
}

impl ModelRows {
    pub fn new(rows: &[String], mut catalog: Vec<ListedModel>) -> Self {
        catalog.sort_by(|a, b| (&a.provider, &a.model).cmp(&(&b.provider, &b.model)));
        Self {
            rows: rows.to_vec(),
            catalog,
        }
    }

    pub fn rows(&self) -> &[String] {
        &self.rows
    }

    /// The catalog could not be read, so the rows are shown as text.
    pub fn offline(&self) -> bool {
        self.catalog.is_empty()
    }

    fn found(&self, provider: &str, model: &str) -> Option<&ListedModel> {
        self.catalog
            .iter()
            .find(|listed| listed.provider == provider && listed.model == model)
    }

    fn listed(&self, row: usize) -> Option<&ListedModel> {
        let (provider, model, _) = parts(self.rows.get(row)?);
        self.found(provider, model)
    }

    /// The providers to pick from; a saved one the catalog lacks stays in the list.
    pub fn providers(&self, row: usize) -> Vec<&str> {
        let mut providers: Vec<&str> = self
            .catalog
            .iter()
            .filter(|listed| listed.enabled)
            .map(|listed| listed.provider.as_str())
            .collect();
        providers.dedup();
        if let Some(saved) = self.rows.get(row).map(|row| parts(row).0)
            && !providers.contains(&saved)
        {
            providers.insert(0, saved);
        }
        providers
    }

    /// The models of the row's provider. A saved one the catalog lacks stays in the list.
    pub fn models(&self, row: usize) -> Vec<ModelEntry> {
        let Some((provider, saved, _)) = self.rows.get(row).map(|row| parts(row)) else {
            return Vec::new();
        };
        let mut models: Vec<ModelEntry> = self
            .catalog
            .iter()
            .filter(|listed| listed.provider == provider)
            .map(ModelEntry::opencode)
            .collect();
        if self.found(provider, saved).is_none() {
            models.insert(0, ModelEntry::Custom(saved.to_owned()));
        }
        models
    }

    /// The variants to pick from, empty when the model has none and none is saved.
    pub fn variants(&self, row: usize) -> Vec<&str> {
        let mut variants: Vec<&str> = self.listed(row).map_or_else(Vec::new, |listed| {
            listed.variants.iter().map(String::as_str).collect()
        });
        if let Some(saved) = self.rows.get(row).map(|row| parts(row).2)
            && !saved.is_empty()
            && !variants.contains(&saved)
        {
            variants.push(saved);
        }
        variants
    }

    pub fn free(&self, row: usize) -> bool {
        self.listed(row).is_some_and(|listed| listed.free)
    }

    pub fn can_add(&self) -> bool {
        self.catalog.iter().any(|listed| listed.enabled)
    }

    /// The model a new row starts with: of a provider no row uses yet, when there is one.
    fn unused(&self) -> Option<&ListedModel> {
        let enabled = || self.catalog.iter().filter(|listed| listed.enabled);
        enabled()
            .find(|listed| {
                self.rows
                    .iter()
                    .all(|row| parts(row).0 != listed.provider.as_str())
            })
            .or_else(|| enabled().next())
    }

    /// The rows after `edit`, or `None` when it changes nothing.
    pub fn apply(&self, edit: &RowEdit) -> Option<Vec<String>> {
        let mut rows = self.rows.clone();
        match edit {
            RowEdit::Add => {
                let listed = self.unused()?;
                rows.push(entry(&listed.provider, &listed.model, ""));
            }
            RowEdit::Remove(row) => {
                rows.get(*row)?;
                rows.remove(*row);
            }
            RowEdit::Up(row) => {
                let above = row.checked_sub(1)?;
                rows.get(*row)?;
                rows.swap(above, *row);
            }
            RowEdit::Down(row) => {
                rows.get(row + 1)?;
                rows.swap(*row, row + 1);
            }
            RowEdit::Provider(row, provider) => {
                let slot = rows.get_mut(*row)?;
                if parts(slot).0 == provider {
                    return None;
                }
                let first = self
                    .catalog
                    .iter()
                    .find(|listed| listed.enabled && listed.provider == *provider)?;
                *slot = entry(provider, &first.model, "");
            }
            RowEdit::Model(row, model) => {
                let slot = rows.get_mut(*row)?;
                let (provider, _, variant) = parts(slot);
                let listed = self
                    .found(provider, model)
                    .filter(|listed| listed.enabled)?;
                let variant = if listed.variants.iter().any(|known| known == variant) {
                    variant
                } else {
                    ""
                };
                *slot = entry(provider, model, variant);
            }
            RowEdit::Variant(row, variant) => {
                if self.listed(*row).is_some_and(|listed| !listed.enabled) {
                    return None;
                }
                if !variant.is_empty() && !self.variants(*row).contains(&variant.as_str()) {
                    return None;
                }
                let slot = rows.get_mut(*row)?;
                let (provider, model, _) = parts(slot);
                *slot = entry(provider, model, variant);
            }
        }
        (rows != self.rows).then_some(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(provider: &str, model: &str, variants: &[&str], free: bool) -> ListedModel {
        ListedModel {
            provider: provider.into(),
            model: model.into(),
            variants: variants.iter().map(|&variant| variant.into()).collect(),
            enabled: true,
            free,
        }
    }

    fn catalog() -> Vec<ListedModel> {
        vec![
            listed("kenari", "glm", &["low", "high"], false),
            listed("cheap", "vendor/small", &[], true),
            listed("kenari", "air", &["high"], false),
            listed("cheap", "big", &["high", "max"], false),
        ]
    }

    fn rows(saved: &[&str]) -> ModelRows {
        let saved: Vec<String> = saved.iter().map(|&row| row.into()).collect();
        ModelRows::new(&saved, catalog())
    }

    #[test]
    fn rows_are_added_removed_and_moved() {
        let one = rows(&["cheap/big"]);
        // A new row takes a provider no row uses yet.
        assert_eq!(
            one.apply(&RowEdit::Add).unwrap(),
            ["cheap/big", "kenari/air"]
        );
        assert_eq!(rows(&[]).apply(&RowEdit::Add).unwrap(), ["cheap/big"]);
        let two = rows(&["cheap/big", "kenari/glm#low"]);
        let swapped = ["kenari/glm#low", "cheap/big"];
        assert_eq!(two.apply(&RowEdit::Up(1)).unwrap(), swapped);
        assert_eq!(two.apply(&RowEdit::Down(0)).unwrap(), swapped);
        assert_eq!(two.apply(&RowEdit::Up(0)), None);
        assert_eq!(two.apply(&RowEdit::Down(1)), None);
        assert_eq!(two.apply(&RowEdit::Remove(0)).unwrap(), ["kenari/glm#low"]);
        assert_eq!(two.apply(&RowEdit::Remove(2)), None);
    }

    #[test]
    fn a_new_provider_resets_the_model_and_a_new_model_keeps_only_a_valid_variant() {
        let one = rows(&["cheap/big#high"]);
        let provider = |name: &str| RowEdit::Provider(0, name.into());
        assert_eq!(one.apply(&provider("kenari")).unwrap(), ["kenari/air"]);
        assert_eq!(one.apply(&provider("cheap")), None);

        let kenari = rows(&["kenari/glm#high"]);
        let model = |name: &str| RowEdit::Model(0, name.into());
        assert_eq!(kenari.apply(&model("air")).unwrap(), ["kenari/air#high"]);
        let low = rows(&["kenari/glm#low"]);
        assert_eq!(low.apply(&model("air")).unwrap(), ["kenari/air"]);

        let variant = |name: &str| RowEdit::Variant(0, name.into());
        assert_eq!(one.apply(&variant("max")).unwrap(), ["cheap/big#max"]);
        assert_eq!(one.apply(&variant("")).unwrap(), ["cheap/big"]);
        assert_eq!(one.apply(&variant("low")), None);
    }

    #[test]
    fn the_dropdowns_list_the_providers_models_and_variants() {
        let two = rows(&["cheap/vendor/small", "gone/old#high"]);
        assert_eq!(two.providers(0), ["cheap", "kenari"]);
        assert_eq!(
            two.models(0),
            [
                ModelEntry::opencode(&listed("cheap", "big", &[], false)),
                ModelEntry::opencode(&listed("cheap", "vendor/small", &[], true)),
            ]
        );
        assert!(two.variants(0).is_empty());
        assert!(two.free(0));
        // A saved model the catalog lacks is kept.
        assert_eq!(two.providers(1), ["gone", "cheap", "kenari"]);
        assert_eq!(two.models(1), [ModelEntry::Custom("old".into())]);
        assert_eq!(two.variants(1), ["high"]);
        assert!(!two.free(1));
    }

    #[test]
    fn disabled_models_are_listed_but_cannot_be_saved_by_row_edits() {
        let mut disabled = listed("kenari", "aaa", &["high"], false);
        disabled.enabled = false;
        let mut models = catalog();
        models.push(disabled.clone());
        let editor = ModelRows::new(&["kenari/glm".into()], models.clone());
        assert_eq!(editor.models(0)[0], ModelEntry::opencode(&disabled));
        assert!(editor.models(0)[0].locked());
        assert_eq!(editor.apply(&RowEdit::Model(0, "aaa".into())), None);

        let editor = ModelRows::new(&["cheap/big".into()], models);
        let expected = ["cheap/big", "kenari/air"];
        assert_eq!(editor.apply(&RowEdit::Add).unwrap(), expected);
        assert_eq!(
            editor
                .apply(&RowEdit::Provider(0, "kenari".into()))
                .unwrap(),
            ["kenari/air"]
        );

        let editor = ModelRows::new(&["kenari/aaa".into()], vec![disabled]);
        assert!(!editor.can_add());
        assert_eq!(editor.apply(&RowEdit::Add), None);
        assert_eq!(editor.apply(&RowEdit::Variant(0, "high".into())), None);
    }

    #[test]
    fn without_a_catalog_the_rows_stay_as_saved() {
        let saved = vec!["a/x".to_owned(), "b/y#low".to_owned()];
        let offline = ModelRows::new(&saved, Vec::new());
        assert!(offline.offline());
        assert_eq!(offline.rows(), saved);
        assert_eq!(offline.apply(&RowEdit::Add), None);
        assert_eq!(offline.apply(&RowEdit::Up(1)).unwrap(), ["b/y#low", "a/x"]);
    }
}

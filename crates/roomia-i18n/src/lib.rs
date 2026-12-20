//! Tiny, file-backed translations for roomia's interface text.
//!
//! English is written where it is shown, as the second argument of [`t`]. A
//! language is one flat TOML file under `lang/` whose keys are the strings the
//! program passes to [`t`]. Call [`select`] to pick or change the active
//! language while the app is open: [`t`] falls back to the English argument
//! for English, an unknown language, or a key the file does not carry.

use std::collections::BTreeSet;
use std::sync::{PoisonError, RwLock};

/// Every language this build knows: its code and its embedded file.
///
/// Adding a language is one new file under `lang/` and one line here.
const LANGUAGES: &[(&str, &str)] = &[("pt-BR", include_str!("../lang/pt-BR.toml"))];

const CODE_COUNT: usize = LANGUAGES.len() + 1;
const CODE_ARRAY: [&str; CODE_COUNT] = {
    let mut codes = [""; CODE_COUNT];
    codes[0] = "en";
    let mut i = 0;
    while i < LANGUAGES.len() {
        codes[i + 1] = LANGUAGES[i].0;
        i += 1;
    }
    codes
};

/// Every language code this build knows, with `"en"` first.
pub const CODES: &[&str] = &CODE_ARRAY;

/// The language selected for this process, or `None` for English.
///
/// Changing the language by hand leaks one `Language` via `Box::leak` so [`t`]
/// can return `&'static str` references without holding the lock; a leak per
/// change made by hand is fine.
static SELECTED: RwLock<Option<&'static Language>> = RwLock::new(None);

/// A language file, or English when the code names no file.
#[derive(Debug)]
pub struct Language {
    code: String,
    table: Option<toml::Table>,
}

impl Language {
    /// Load the file for `code`. An unknown code loads no file, so every
    /// lookup falls back to English.
    #[must_use]
    pub fn for_code(code: &str) -> Self {
        Self {
            code: code.to_owned(),
            table: table(code),
        }
    }

    /// The code this language was loaded for.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// The translation of `key`, or `english` when the file does not carry it.
    #[must_use]
    pub fn get<'a>(&'a self, key: &str, english: &'a str) -> &'a str {
        self.table
            .as_ref()
            .and_then(|table| table.get(key))
            .and_then(toml::Value::as_str)
            .unwrap_or(english)
    }
}

/// Select the language for this process. Does nothing when `code` is already
/// selected. `"en"`, an empty code, and an unknown code all select English.
///
/// Switching to a different non-English language leaks one `Language` via
/// `Box::leak`; a leak per change made by hand is fine.
pub fn select(code: &str) {
    let mut guard = SELECTED.write().unwrap_or_else(PoisonError::into_inner);
    if embedded(code).is_none() {
        *guard = None;
        return;
    }
    if guard.is_some_and(|language| language.code() == code) {
        return;
    }
    let language: &'static Language = Box::leak(Box::new(Language::for_code(code)));
    *guard = Some(language);
}

/// The English text, or its translation when a language was selected and its
/// file has `key`.
#[must_use]
pub fn t<'a>(key: &str, english: &'a str) -> &'a str {
    let selected = *SELECTED.read().unwrap_or_else(PoisonError::into_inner);
    match selected {
        Some(language) => language.get(key, english),
        None => english,
    }
}

/// The keys a language file is missing and the extra keys it carries.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeyReport {
    /// Keys `used` names that the file does not carry.
    pub missing: Vec<String>,
    /// Keys the file carries that `used` does not name.
    pub extra: Vec<String>,
}

impl KeyReport {
    /// True when the file matches `used` exactly.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.missing.is_empty() && self.extra.is_empty()
    }
}

/// Compare the file for `code` with the keys the program uses.
///
/// An unknown code has no file, so every used key is reported missing.
#[must_use]
pub fn key_report(code: &str, used: &[&str]) -> KeyReport {
    let file_keys: BTreeSet<String> = table(code)
        .map(|parsed| parsed.keys().cloned().collect())
        .unwrap_or_default();
    let used_keys: BTreeSet<String> = used.iter().map(|key| (*key).to_owned()).collect();
    KeyReport {
        missing: used_keys.difference(&file_keys).cloned().collect(),
        extra: file_keys.difference(&used_keys).cloned().collect(),
    }
}

/// The embedded text for `code`, if this build knows it.
fn embedded(code: &str) -> Option<&'static str> {
    LANGUAGES
        .iter()
        .find(|(known, _)| *known == code)
        .map(|(_, text)| *text)
}

/// Parse the embedded text for `code` into a flat table.
fn table(code: &str) -> Option<toml::Table> {
    let text = embedded(code)?;
    Some(toml::from_str(text).expect("language file is not valid TOML"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_missing_keys() {
        let parsed = table("pt-BR").expect("pt-BR table");
        let mut used: Vec<&str> = parsed.keys().map(String::as_str).collect();
        used.push("settings.unknown");
        let report = key_report("pt-BR", &used);
        assert_eq!(report.missing, ["settings.unknown"]);
        assert!(report.extra.is_empty(), "extra: {:?}", report.extra);
    }

    #[test]
    fn reports_extra_keys() {
        let parsed = table("pt-BR").expect("pt-BR table");
        let mut keys: Vec<&str> = parsed.keys().map(String::as_str).collect();
        let removed = keys.pop().expect("at least one key in pt-BR");
        let report = key_report("pt-BR", &keys);
        assert!(report.missing.is_empty(), "missing: {:?}", report.missing);
        assert_eq!(report.extra, [removed]);
    }

    #[test]
    fn no_empty_translations_in_pt_br() {
        let parsed = table("pt-BR").expect("pt-BR table");
        assert!(!parsed.is_empty());
        for (key, value) in &parsed {
            let text = value
                .as_str()
                .unwrap_or_else(|| panic!("{key} is not a string"));
            assert!(!text.trim().is_empty(), "{key} has an empty translation");
        }
    }

    #[test]
    fn codes_lists_en_first_then_languages() {
        assert_eq!(CODES.first(), Some(&"en"));
        assert_eq!(CODES.len(), LANGUAGES.len() + 1);
        for (i, (code, _)) in LANGUAGES.iter().enumerate() {
            assert_eq!(CODES[i + 1], *code);
        }
    }

    #[test]
    fn falls_back_to_english_for_an_unknown_language() {
        let language = Language::for_code("xx-YY");
        assert_eq!(language.get("sidebar.settings", "Settings"), "Settings");
    }

    #[test]
    fn falls_back_to_english_for_a_missing_key() {
        let language = Language::for_code("pt-BR");
        assert_eq!(language.get("settings.unknown", "Unknown"), "Unknown");
    }

    #[test]
    fn returns_the_translation_for_a_known_key() {
        let language = Language::for_code("pt-BR");
        assert_eq!(
            language.get("sidebar.settings", "Settings"),
            "Configurações"
        );
    }

    #[test]
    fn selected_language_reaches_t() {
        // The tests share one process; this is the only test that calls `select`.
        select("pt-BR");
        assert_eq!(t("sidebar.settings", "Settings"), "Configurações");
        assert_eq!(t("settings.unknown", "Unknown"), "Unknown");
        select("en");
        assert_eq!(t("sidebar.settings", "Settings"), "Settings");
        select("pt-BR");
        assert_eq!(t("sidebar.settings", "Settings"), "Configurações");
        select("");
        assert_eq!(t("sidebar.settings", "Settings"), "Settings");
        select("xx-YY");
        assert_eq!(t("sidebar.settings", "Settings"), "Settings");
        select("en");
        assert_eq!(t("sidebar.settings", "Settings"), "Settings");
    }
}

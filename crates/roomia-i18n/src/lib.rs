//! Tiny, file-backed translations for roomia's interface text.
//!
//! English is written where it is shown, as the second argument of [`t`]. A
//! language is one flat TOML file under `lang/` whose keys are the strings the
//! program passes to [`t`]. Selecting a language once per process is enough:
//! [`t`] falls back to the English argument for an unknown language or for a
//! key the file does not carry.

use std::collections::BTreeSet;
use std::sync::OnceLock;

/// Every language this build knows: its code and its embedded file.
///
/// Adding a language is one new file under `lang/` and one line here.
const LANGUAGES: &[(&str, &str)] = &[("pt-BR", include_str!("../lang/pt-BR.toml"))];

/// The language selected for this process, if any. Set once by [`select`].
static SELECTED: OnceLock<Language> = OnceLock::new();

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

/// Select the language for this process. The first call wins; later calls are
/// ignored. An unknown code selects English.
pub fn select(code: &str) {
    let _ = SELECTED.set(Language::for_code(code));
}

/// The English text, or its translation when a language was selected and its
/// file has `key`.
#[must_use]
pub fn t<'a>(key: &str, english: &'a str) -> &'a str {
    match SELECTED.get() {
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
    fn falls_back_to_english_for_an_unknown_language() {
        let language = Language::for_code("xx-YY");
        assert_eq!(language.get("settings.title", "Settings"), "Settings");
    }

    #[test]
    fn falls_back_to_english_for_a_missing_key() {
        let language = Language::for_code("pt-BR");
        assert_eq!(language.get("settings.unknown", "Unknown"), "Unknown");
    }

    #[test]
    fn returns_the_translation_for_a_known_key() {
        let language = Language::for_code("pt-BR");
        assert_eq!(language.get("settings.title", "Settings"), "Configurações");
    }

    #[test]
    fn selected_language_reaches_t() {
        // The process selects once; this is the only test that calls `select`.
        select("pt-BR");
        assert_eq!(t("settings.title", "Settings"), "Configurações");
        assert_eq!(t("settings.unknown", "Unknown"), "Unknown");
    }
}

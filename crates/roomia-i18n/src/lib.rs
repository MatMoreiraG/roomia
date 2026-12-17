//! Small translations for roomia's interface text.
//!
//! English is passed to [`t`] as the fallback text. A language is loaded from
//! a flat TOML text given by the caller; this crate never touches the file
//! system.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::RwLock;

/// Loaded languages: language code -> (key -> translated text).
static LANGUAGES: RwLock<BTreeMap<String, BTreeMap<String, String>>> = RwLock::new(BTreeMap::new());

/// The language currently used by [`t`], if one has been loaded.
static CURRENT: RwLock<Option<String>> = RwLock::new(None);

/// Load a language from flat `"key" = "value"` TOML text and make it current.
///
/// Invalid TOML loads an empty language, so lookups fall back to English.
pub fn load_language(code: &str, toml_text: &str) {
    let table: BTreeMap<String, String> = toml::from_str(toml_text).unwrap_or_default();
    LANGUAGES
        .write()
        .unwrap_or_else(|error| error.into_inner())
        .insert(code.to_owned(), table);
    *CURRENT.write().unwrap_or_else(|error| error.into_inner()) = Some(code.to_owned());
}

/// Return the translation of `key` for the current language, or `english`
/// unchanged when no language is loaded or the language lacks `key`.
pub fn t(key: &str, english: &str) -> String {
    let current = CURRENT
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let Some(code) = current else {
        return english.to_owned();
    };
    let languages = LANGUAGES
        .read()
        .unwrap_or_else(|error| error.into_inner());
    languages
        .get(&code)
        .and_then(|table| table.get(key))
        .cloned()
        .unwrap_or_else(|| english.to_owned())
}

/// Keys missing from or extra in a language text compared with English keys.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Report {
    /// English keys the language text does not carry.
    pub missing: Vec<String>,
    /// Keys the language text carries that are not in the English keys.
    pub extra: Vec<String>,
}

/// Compare a flat language text with the keys the program uses.
pub fn check(english_keys: &[&str], toml_text: &str) -> Report {
    let table: BTreeMap<String, String> = toml::from_str(toml_text).unwrap_or_default();
    let known: BTreeSet<&str> = english_keys.iter().copied().collect();

    let mut missing = Vec::new();
    for key in english_keys {
        if !table.contains_key(*key)
            && !missing
                .iter()
                .any(|seen: &String| seen.as_str() == *key)
        {
            missing.push((*key).to_owned());
        }
    }

    let extra = table
        .keys()
        .filter(|key| !known.contains(key.as_str()))
        .cloned()
        .collect();

    Report { missing, extra }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    const PT_BR: &str = include_str!("../langs/pt-BR.toml");

    fn reset() -> std::sync::MutexGuard<'static, ()> {
        let guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        LANGUAGES
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        *CURRENT.write().unwrap_or_else(|error| error.into_inner()) = None;
        guard
    }

    #[test]
    fn falls_back_to_english_without_a_language() {
        let _guard = reset();
        assert_eq!(t("settings.title", "Settings"), "Settings");
    }

    #[test]
    fn uses_the_loaded_translation() {
        let _guard = reset();
        load_language("pt-BR", PT_BR);
        assert_eq!(t("settings.title", "Settings"), "Configurações");
        assert_eq!(t("settings.unknown", "Unknown"), "Unknown");
    }

    #[test]
    fn reports_missing_and_extra_keys() {
        let _guard = reset();
        let report = check(
            &["settings.title", "settings.unknown"],
            "\"settings.title\" = \"Configurações\"\n\"settings.extra\" = \"Extra\"\n",
        );
        assert_eq!(report.missing, ["settings.unknown"]);
        assert_eq!(report.extra, ["settings.extra"]);
    }

    #[test]
    fn switches_language() {
        let _guard = reset();
        load_language("pt-BR", PT_BR);
        assert_eq!(t("settings.title", "Settings"), "Configurações");

        load_language("es", "\"settings.title\" = \"Configuración\"\n");
        assert_eq!(t("settings.title", "Settings"), "Configuración");
        assert_eq!(t("settings.save", "Save"), "Save");
    }
}

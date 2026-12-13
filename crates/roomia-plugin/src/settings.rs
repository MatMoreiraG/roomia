//! User-owned plugin settings with defaults and line-numbered TOML diagnostics.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use roomia_core::toml_diagnostic::{line_of, nearest_key};
use tempfile::NamedTempFile;
use toml_edit::{Document, DocumentMut, Item, Value as Toml};

use crate::{
    broker::frames::Value,
    manifest::{MAX_BYTES, Manifest},
};

pub type Values = BTreeMap<String, Value>;

pub(crate) fn value(item: &Item) -> Option<Value> {
    Some(match item.as_value()? {
        Toml::String(value) => Value::Str(value.value().to_owned()),
        Toml::Integer(value) => Value::Int(*value.value()),
        Toml::Float(value) => Value::Float(*value.value()),
        Toml::Boolean(value) => Value::Boolean(*value.value()),
        Toml::Array(values) => Value::List(
            values
                .iter()
                .map(|value| value.as_str().map(str::to_owned))
                .collect::<Option<_>>()?,
        ),
        _ => return None,
    })
}

pub fn defaults(manifest: &Manifest) -> Result<Values> {
    manifest.settings.iter().flat_map(|table| table.iter()).map(|(key, item)| {
        Ok((key.to_owned(), value(item).with_context(|| {
            format!("invalid default for {key:?}; use a string, integer, float, boolean or list of strings")
        })?))
    }).collect()
}

pub fn print_defaults(manifest: &Manifest) -> Result<String> {
    defaults(manifest)?;
    let mut document = DocumentMut::new();
    if let Some(table) = &manifest.settings {
        for (key, item) in table.iter() {
            document.insert(key, item.clone());
        }
    }
    Ok(document.to_string())
}

pub fn parse(path: &Path, text: &str, defaults: &Values) -> Result<Values> {
    ensure!(
        text.len() <= MAX_BYTES,
        "{}:1: settings exceed 64 KiB",
        path.display()
    );
    let document = Document::parse(text).map_err(|error| {
        let line = error.span().map_or(1, |span| line_of(text, span.start));
        anyhow::anyhow!("{}:{line}: {}", path.display(), error.message())
    })?;
    let mut values = defaults.clone();
    let keys: Vec<_> = defaults.keys().map(String::as_str).collect();
    for (key, item) in document.iter() {
        let line = document
            .as_table()
            .key(key)
            .and_then(|key| key.span())
            .map_or(1, |span| line_of(text, span.start));
        let expected = defaults.get(key).with_context(|| {
            let suggestion = nearest_key(key, &keys)
                .map(|known| format!("; did you mean {known:?}?"))
                .unwrap_or_default();
            format!(
                "{}:{line}: unknown setting {key:?}{suggestion}",
                path.display()
            )
        })?;
        let new = value(item)
            .filter(|new| std::mem::discriminant(new) == std::mem::discriminant(expected))
            .with_context(|| {
                format!(
                    "{}:{line}: setting {key:?} expects {}",
                    path.display(),
                    type_name(expected)
                )
            })?;
        values.insert(key.to_owned(), new);
    }
    Ok(values)
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Str(_) => "a string",
        Value::Int(_) => "an integer",
        Value::Float(_) => "a float",
        Value::Boolean(_) => "a boolean",
        Value::List(_) => "a list of strings",
    }
}

fn read(path: &Path) -> Result<String> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_BYTES,
        "{}:1: settings exceed 64 KiB",
        path.display()
    );
    String::from_utf8(bytes)
        .with_context(|| format!("{}:1: settings must use UTF-8", path.display()))
}

pub fn file_path(config: &Path, manifest: &Manifest) -> PathBuf {
    config.join(format!("{}.toml", manifest.state_key()))
}

/// Create the settings file on first use and validate any existing overrides.
pub fn prepare(config: &Path, manifest: &Manifest) -> Result<PathBuf> {
    let path = file_path(config, manifest);
    if !path.try_exists()? {
        let text = print_defaults(manifest)?;
        std::fs::create_dir_all(config)?;
        let mut temp = NamedTempFile::new_in(config)?;
        temp.write_all(text.as_bytes())?;
        temp.as_file().sync_all()?;
        match temp.persist_noclobber(&path) {
            Ok(_) => {}
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    parse(&path, &read(&path)?, &defaults(manifest)?)?;
    Ok(path)
}

pub(crate) struct Settings {
    path: PathBuf,
    defaults: Values,
    pub(crate) values: Values,
    last_good: String,
}

impl Settings {
    pub(crate) fn new(path: PathBuf, defaults: Values) -> Self {
        Self {
            path,
            values: defaults.clone(),
            defaults,
            last_good: String::new(),
        }
    }

    pub(crate) fn refresh(&mut self) -> Result<bool> {
        let text = read(&self.path)?;
        if self.last_good == text {
            return Ok(false);
        }
        let values = parse(&self.path, &text, &self.defaults)?;
        let changed = self.values != values;
        self.values = values;
        self.last_good = text;
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grants::tests::MANIFEST;

    #[test]
    fn settings_from_another_origin_are_never_loaded() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut manifest = Manifest::parse(
            Path::new("manifest.toml"),
            &format!("{MANIFEST}\n[settings]\ninterval = 60\n"),
        )
        .unwrap();
        let legacy = prepare(dir.path(), &manifest)?;
        std::fs::write(&legacy, "interval = 20\n")?;
        manifest.origin = format!("url-{}", "a".repeat(64));
        let first = prepare(dir.path(), &manifest)?;
        assert_ne!(first, legacy);
        assert_eq!(std::fs::read_to_string(&first)?, print_defaults(&manifest)?);
        std::fs::write(&first, "interval = 40\n")?;
        manifest.origin = format!("url-{}", "b".repeat(64));
        let second = prepare(dir.path(), &manifest)?;
        assert_ne!(second, first);
        assert_eq!(std::fs::read_to_string(second)?, print_defaults(&manifest)?);
        assert_eq!(std::fs::read_to_string(legacy)?, "interval = 20\n");
        Ok(())
    }

    #[test]
    fn defaults_overrides_and_typo_preserve_last_good_values() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let manifest = Manifest::parse(
            Path::new("manifest.toml"),
            &format!("{MANIFEST}\n[settings]\ninterval = 60\nlabels = [\"hello\"]\n"),
        )
        .unwrap();
        let path = prepare(dir.path(), &manifest)?;
        assert_eq!(std::fs::read_to_string(&path)?, print_defaults(&manifest)?);
        let mut settings = Settings::new(path.clone(), defaults(&manifest)?);
        std::fs::write(&path, "interval = 20\n")?;
        assert!(settings.refresh()?);
        assert_eq!(settings.values["interval"], Value::Int(20));
        assert_eq!(settings.values["labels"], Value::List(vec!["hello".into()]));
        std::fs::write(&path, "# edits\ninteravl = 30\n")?;
        let error = settings.refresh().unwrap_err().to_string();
        assert!(error.contains("hello.toml:2: unknown setting"));
        assert!(error.contains("did you mean \"interval\"?"));
        std::fs::write(&path, "# edits\ninterval = 'slow'\n")?;
        assert!(
            settings
                .refresh()
                .unwrap_err()
                .to_string()
                .contains("hello.toml:2: setting \"interval\" expects an integer")
        );
        assert_eq!(settings.values["interval"], Value::Int(20));
        Ok(())
    }
}

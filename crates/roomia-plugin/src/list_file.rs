//! The user's list of installed plugins: a plain TOML file of ids and the sources they were
//! installed from, which `roomia plugin restore` installs from on another machine. It is only a
//! list: it holds no grant and no adoption, so nothing in it replaces a confirmation.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use tempfile::NamedTempFile;
use toml_edit::DocumentMut;

use crate::install::Paths;

/// No plugin ID or state key can spell this name, so it is never a plugin's settings file.
const FILE_NAME: &str = "my_plugins.toml";
const TABLE: &str = "plugins";
const HEADER: &str =
    "# Plugins installed with Roomia. `roomia plugin restore` installs the missing ones.\n";

pub(crate) fn path(paths: &Paths) -> PathBuf {
    paths.config.join(FILE_NAME)
}

/// The listed plugins: ID to source.
pub(crate) fn read(file: &Path) -> Result<BTreeMap<String, String>> {
    let text = fs::read_to_string(file)
        .with_context(|| format!("reading {}", file.display()))?;
    let document: DocumentMut = text
        .parse()
        .with_context(|| format!("invalid plugin list {}", file.display()))?;
    let Some(item) = document.get(TABLE) else {
        return Ok(BTreeMap::new());
    };
    item.as_table_like()
        .with_context(|| format!("[{TABLE}] is not a table in {}", file.display()))?
        .iter()
        .map(|(id, source)| {
            let source = source
                .as_str()
                .with_context(|| format!("the source of {id:?} is not a string"))?;
            Ok((id.to_owned(), source.to_owned()))
        })
        .collect()
}

/// Set (`Some`) or drop (`None`) the entry of `id`. The caller holds the install lock. The plugin
/// is already installed or removed by then, so a failure is a warning, not an error.
pub(crate) fn update(paths: &Paths, id: &str, source: Option<&str>) {
    if let Err(error) = try_update(paths, id, source) {
        eprintln!(
            "warning: could not update the plugin list {}: {error:#}",
            path(paths).display()
        );
    }
}

fn try_update(paths: &Paths, id: &str, source: Option<&str>) -> Result<()> {
    let file = path(paths);
    let text = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if source.is_none() {
                return Ok(());
            }
            HEADER.to_owned()
        }
        Err(error) => return Err(error.into()),
    };
    // A file that does not parse stays as it is: it is the user's to repair.
    let mut document: DocumentMut = text.parse()?;
    // The header of a file without entries is its trailing text; keep it above the table.
    if document.as_table().is_empty() {
        let header = document.trailing().as_str().unwrap_or_default().to_owned();
        document.set_trailing("");
        let mut table = toml_edit::Table::new();
        table.decor_mut().set_prefix(header);
        document.insert(TABLE, toml_edit::Item::Table(table));
    }
    let table = document
        .entry(TABLE)
        .or_insert(toml_edit::table())
        .as_table_like_mut()
        .with_context(|| format!("[{TABLE}] is not a table"))?;
    match source {
        Some(source) => {
            table.insert(id, toml_edit::value(source));
        }
        None => {
            table.remove(id);
        }
    }
    fs::create_dir_all(&paths.config)?;
    let mut temp = NamedTempFile::new_in(&paths.config)?;
    temp.write_all(document.to_string().as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(&file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_users_comments_and_leaves_an_invalid_file_alone() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(temp.path(), &temp.path().join("config"));
        let file = path(&paths);

        try_update(&paths, "absent", None)?;
        assert!(!file.exists());

        try_update(&paths, "hello", Some("/a"))?;
        let text = fs::read_to_string(&file)?;
        assert!(text.starts_with(HEADER), "{text}");
        fs::write(&file, format!("{text}# mine\nother = \"/b\"\n"))?;
        try_update(&paths, "hello", None)?;
        assert!(fs::read_to_string(&file)?.contains("# mine"));
        assert_eq!(
            read(&file)?,
            BTreeMap::from([("other".into(), "/b".into())])
        );

        fs::write(&file, "not toml [")?;
        assert!(try_update(&paths, "hello", Some("/a")).is_err());
        assert_eq!(fs::read_to_string(&file)?, "not toml [");
        Ok(())
    }
}

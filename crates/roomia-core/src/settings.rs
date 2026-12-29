//! The user's general settings: `settings.json` in the roomia config folder
//! (`$XDG_CONFIG_HOME/roomia` or `~/.config/roomia`).
//!
//! The file is strict JSON, with no comments, because a save writes it back with
//! `serde_json::to_string_pretty`. Help text lives in [`FIELDS`], which the app shows next to each
//! setting.
//!
//! - Reading: the text is parsed into a JSON object, each known key is checked against its
//!   [`Field`] (type, range, choices), and the object is then read into [`Settings`], where a
//!   missing key keeps its default. A missing file means every default. Keys this version does not
//!   know are listed by [`SettingsFile::unknown`] and kept on every write.
//! - Writing: [`SettingsFile::set`] and [`SettingsFile::unset`] change one key in the object read
//!   from disk, check the whole result as a read would, and replace the file atomically. When the
//!   file changed on disk since it was read, they refuse with [`SaveError::ChangedOnDisk`] and
//!   write nothing; the caller reloads, then sets the key again if the user wants to keep theirs.
//!
//! On load, any missing `profile`, `posture`, `chairs`, `statusline` and `on_finish` tables
//! are copied from legacy `config.toml` before it is archived as `config.toml.migrated`.
//! Readers use the JSON settings. [`SettingsFile::section_toml`] lets readers share their
//! field handling with room-level TOML overrides.

use roomia_platform::fs::FileLock as _;
use std::{
    collections::{BTreeMap, HashSet},
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{quota::config_root, room::atomic_write};

pub mod toml_file;

pub use toml_file::TomlFile;

pub const FILE_NAME: &str = "settings.json";
const LEGACY_FILE: &str = "config.toml";
const MIGRATED_FILE: &str = "config.toml.migrated";
pub const THEME_FILE_KEY: &str = "theme_file";

mod check;
mod fields;
mod rows;
mod store;
#[cfg(test)]
mod test_support;
mod types;

pub use check::*;
pub use fields::*;
pub use rows::*;
pub use store::*;
pub use types::*;

/// `settings.json` in the roomia config folder.
pub fn path() -> Option<PathBuf> {
    config_root().map(|root| root.join(FILE_NAME))
}

/// The roomia config folder for readers handed a home folder: [`config_root`] (which follows
/// `XDG_CONFIG_HOME`) when `home` is the user's `HOME`, else `home/.config/roomia` (a home given
/// by a test or a caller on purpose).
pub fn config_dir_for(home: &Path) -> PathBuf {
    let real_home = std::env::var_os("HOME").map(PathBuf::from);
    if real_home.as_deref() == Some(home)
        && let Some(root) = config_root()
    {
        return root;
    }
    home.join(".config/roomia")
}

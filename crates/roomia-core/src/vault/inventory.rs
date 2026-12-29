//! Deterministic repository inventory: files, modules, `syn`-parsed Rust items and import edges,
//! large-file outlines, settings, screens, programs and room agents.
//!
//! No model is involved. [`collect`] walks the workspace (via `git ls-files -z` when the
//! workspace root is a git repository, falling back to a directory walk otherwise), builds each
//! crate's module tree from `lib.rs` / `main.rs` through `mod` and `#[path]`, expands `use` and
//! `pub use` trees into file-to-file edges, and extracts settings, screens and programs.
//!
//! Other languages are read through their language spec (`crate::languages`, issue 112): the
//! spec's extensions give a file its `lang`, its `doc_comments` the file doc, its regexes the
//! imports and outline, its `entry_points` the package roots in [`Inventory::packages`] and its
//! `ignore_dirs` extra folders to skip. A file with no spec is listed with its line count and,
//! for code, the imports the generic patterns find and resolve.

// Nothing outside the tests calls the inventory until `roomia vault inventory` (T12) and
// `scaffold.rs` (T16) wire it in.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result};
use bstr::ByteSlice;
use gix_glob::{Pattern, wildmatch};
use serde::{Deserialize, Serialize};
use syn::{
    Attribute, Expr, ExprLit, Fields, ImplItem, Item, ItemEnum, ItemFn, ItemImpl, ItemMacro,
    ItemMod, ItemStruct, ItemTrait, Lit, Meta, UseTree, Visibility, spanned::Spanned,
};

use crate::{
    languages::{LanguageSet, LanguageSpec, doc_above, leading_doc},
    room::atomic_write,
};

use super::project_git;

/// Code files strictly longer than this many lines receive a full item outline.
pub const OUTLINE_MIN_LINES: usize = 900;

/// Files larger than this are listed but not scanned with spec or generic patterns.
const SCAN_MAX_BYTES: usize = 1024 * 1024;
/// Lines longer than this (minified code) are not scanned with patterns.
const SCAN_MAX_LINE: usize = 2_000;

/// Languages from the fixed table that are data or markup: no generic import scan.
const NOT_CODE: &[&str] = &["toml", "markdown", "json", "yaml", "text", "html", "css"];

/// Directory names skipped by default when walking a workspace.
const IGNORED_DIRS: &[&str] = &[".git", "target", "fixtures", "node_modules"];

/// Exact file names treated as lock files and skipped by default.
const IGNORED_LOCK_FILES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "flake.lock",
    "poetry.lock",
    "uv.lock",
    "Gemfile.lock",
];

/// Binary and media extensions skipped by default.
const IGNORED_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "svg", "ico", "bmp", "tiff", "avif", "pdf", "woff",
    "woff2", "ttf", "otf", "eot", "mp3", "mp4", "wav", "ogg", "webm", "zip", "tar", "gz", "xz",
    "7z", "wasm", "exe", "dll", "so", "dylib",
];

/// Options controlling what [`collect`] scans and ignores.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Additional workspace-relative glob or prefix ignore patterns (from `[vault] ignore`).
    pub ignore: Vec<String>,
    /// Optional room directory used to read room accounts from `routing.toml`.
    pub room: Option<PathBuf>,
    /// Optional override for the line count above which files get an outline.
    pub outline_min_lines: Option<usize>,
    /// Language specs to use. `None` loads them: built-in, user and room specs when `room` is
    /// set, built-in only otherwise.
    pub languages: Option<Arc<LanguageSet>>,
}

impl Options {
    /// [`Options::languages`], loaded as described there when `None`.
    pub(super) fn language_set(&self) -> Arc<LanguageSet> {
        self.languages.clone().unwrap_or_else(|| {
            Arc::new(match self.room.as_deref() {
                Some(room) => LanguageSet::load(Some(room)),
                None => LanguageSet::built_in(),
            })
        })
    }
}

/// Complete deterministic inventory of a workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Inventory {
    pub files: Vec<FileEntry>,
    pub modules: Vec<ModuleEntry>,
    pub crates: Vec<CrateEntry>,
    /// Package roots of every language with a spec, from its `entry_points`.
    pub packages: Vec<PackageEntry>,
    pub edges: Vec<ImportEdge>,
    pub parse_failures: Vec<ParseFailure>,
    pub commands: Vec<CommandEntry>,
    pub settings: Vec<SettingTable>,
    pub screens: Vec<ScreenEntry>,
    pub programs: Vec<ProgramEntry>,
    pub agents: Vec<AgentEntry>,
}

/// One inventoried file in the workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileEntry {
    /// Workspace-relative path with `/` separators.
    pub path: String,
    pub lines: usize,
    pub lang: String,
    /// First paragraph of the leading `//!` inner doc comment, if any.
    pub doc: Option<String>,
    /// Package name of the crate owning this file, if any.
    pub crate_name: Option<String>,
    /// Rust module path (e.g. `roomia_core::vault::inventory`), if part of a crate.
    pub module_path: Option<String>,
    /// Public items and impls defined in this file (feeds *Defines*).
    pub defines: Vec<ItemEntry>,
    /// Expanded `use` and `pub use` imports found in this file.
    pub imports: Vec<ImportEntry>,
    /// Other files that import or re-export from this file (feeds *Imported by*).
    pub imported_by: Vec<ImportedByEntry>,
    /// Files of `imported_by` whose imports of this file are all in Rust test-only code
    /// (`#[cfg(test)]`).
    pub test_only_importers: Vec<String>,
    /// `pub use` re-exports in this file that resolve to another file.
    pub reexported_from: Vec<ReexportEntry>,
    /// Full item outline populated when `lines > outline_min_lines`.
    pub outline: Vec<OutlineEntry>,
    /// True when `syn` could not parse the file and a line-scan fallback was used.
    pub syn_failed: bool,
}

/// Kind of a Rust item recorded in `defines` or `outline`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Fn,
    Struct,
    Enum,
    Trait,
    Impl,
    Type,
    Const,
    Static,
    Mod,
    Macro,
    Union,
}

/// One Rust item in a file's *Defines* list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemEntry {
    pub kind: ItemKind,
    pub name: String,
    /// Visibility text (`"pub"`, `"pub(crate)"`, `"pub(super)"`, `"pub(in ...)"`, or `""`).
    pub visibility: String,
    pub signature: String,
    /// First non-empty line of the item's doc comment, if any.
    pub doc: Option<String>,
    /// 1-based inclusive start line.
    pub start_line: usize,
    /// 1-based inclusive end line.
    pub end_line: usize,
}

/// One item heading in a large file's outline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutlineEntry {
    pub kind: ItemKind,
    pub name: String,
    pub visibility: String,
    pub signature: String,
    pub doc: Option<String>,
    /// 1-based inclusive start line.
    pub start_line: usize,
    /// 1-based inclusive end line.
    pub end_line: usize,
}

/// One expanded `use` or `pub use` entry inside a Rust file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportEntry {
    /// Expanded path as written (e.g. `crate::alpha::AlphaItem` or `super::beta_entry`).
    pub path: String,
    /// Resolved workspace-relative target file, if the path points inside the workspace.
    pub target_file: Option<String>,
    /// True when declared with `pub use`.
    pub reexport: bool,
    /// Rename alias (`use a::B as C`), if any.
    pub alias: Option<String>,
    /// True for glob imports (`use a::*`).
    pub glob: bool,
    /// 1-based line number of the `use` statement.
    pub line: usize,
}

/// A directed import edge between two workspace Rust files.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ImportEdge {
    pub from: String,
    pub to: String,
    pub path: String,
    pub reexport: bool,
    pub alias: Option<String>,
    pub glob: bool,
}

/// Reverse import reference stored on the imported file.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ImportedByEntry {
    pub from_file: String,
    pub path: String,
    pub reexport: bool,
}

/// A `pub use` re-export recorded on the re-exporting file.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ReexportEntry {
    pub source_file: String,
    pub path: String,
    pub alias: Option<String>,
    pub glob: bool,
}

/// A Rust file that `syn` failed to parse (reported by lint).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParseFailure {
    pub path: String,
    pub error: String,
}

/// A Cargo package discovered in the workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrateEntry {
    /// Package name from `Cargo.toml` (e.g. `roomia-core`).
    pub name: String,
    /// Rust crate identifier (e.g. `roomia_core`).
    pub ident: String,
    /// Workspace-relative folder containing `Cargo.toml` (`""` for workspace root).
    pub path: String,
    /// Library root file if present.
    pub lib_root: Option<String>,
    /// Binary root files if present.
    pub bin_roots: Vec<String>,
}

/// A folder holding one of a language's `entry_points` (a Cargo crate, an npm package...).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PackageEntry {
    /// Workspace-relative folder (`""` for the workspace root).
    pub path: String,
    /// Language id of the spec that found it.
    pub lang: String,
    /// The spec's `module_label` (`crate`, `package`...).
    pub label: String,
    /// The entry point found, relative to `path`.
    pub entry_point: String,
}

/// A crate or source folder containing inventoried files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleEntry {
    /// Workspace-relative folder path (`""` for workspace root).
    pub path: String,
    /// Owning crate package name, if inside a crate.
    pub crate_name: Option<String>,
    /// True when this folder is a crate root.
    pub is_crate: bool,
    /// Display title per §1.2 (e.g. `roomia-core › vault`).
    pub title: String,
    /// Inventoried files directly inside this folder.
    pub files: Vec<String>,
    /// Direct child module folder paths.
    pub submodules: Vec<String>,
}

/// A CLI command or MCP tool entry (populated by the CLI in T12 and stored in `vault-inventory.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandEntry {
    pub name: String,
    pub surface: String,
    pub about: Option<String>,
    pub source: Option<String>,
    pub cli_equivalent: Option<String>,
    #[serde(default)]
    pub options: Vec<CommandOption>,
    /// The JSON input schema of an MCP tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<serde_json::Value>,
}

/// One flag, argument or schema property of a [`CommandEntry`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOption {
    pub name: String,
    pub help: Option<String>,
}

/// A configuration table extracted from `profiles/standard.toml` or `room.toml` defaults.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingTable {
    /// Logical config file name (e.g. `profiles/standard.toml` or `room.toml`).
    pub file: String,
    /// Table name (e.g. `merge`, `routing.opencode`, or `""` for top-level keys).
    pub table: String,
    /// Workspace-relative source file where the table was parsed from.
    pub source: String,
    pub keys: Vec<SettingKey>,
}

/// One key inside a [`SettingTable`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingKey {
    pub name: String,
    pub default_value: String,
    pub description: Option<String>,
    pub commented: bool,
}

/// Kind of UI screen discovered in the desktop app.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenKind {
    View,
    Tab,
    Dialog,
}

/// A view file, tab or dialog discovered under `app/roomia-app/src/views/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenEntry {
    pub name: String,
    pub kind: ScreenKind,
    pub source: String,
    pub doc: Option<String>,
}

/// An external agent program / adapter discovered from `adapters/*.rs` and `agents/*.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramEntry {
    pub name: String,
    pub adapter_source: Option<String>,
    pub card_path: Option<String>,
    pub summary: Option<String>,
}

/// A room account discovered from `<room>/routing.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEntry {
    pub id: String,
    pub adapter: String,
    pub model: Option<String>,
    pub label: Option<String>,
    pub card_path: Option<String>,
}

/// Loads a previously saved `vault-inventory.json`.
pub fn load(path: &Path) -> Result<Inventory> {
    let bytes =
        fs::read(path).with_context(|| format!("could not read inventory {}", path.display()))?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("could not parse inventory {}", path.display()))
}

/// Saves an [`Inventory`] to `path` as pretty-printed JSON atomically.
pub fn save(path: &Path, inventory: &Inventory) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(inventory)?;
    bytes.push(b'\n');
    atomic_write(path, &bytes)
}
mod collector;
mod discovery;
mod module_tree;
mod modules;
mod rust_items;
mod settings;
mod spans;
mod spec;
mod surfaces;

pub use collector::{collect, preview};
pub(super) use discovery::{Ignored, compile_ignore_patterns, ignored};

use discovery::*;
use module_tree::*;
use modules::*;
use rust_items::*;
use settings::*;
use spans::*;
use spec::*;
use surfaces::*;

// ---------------------------------------------------------------------------
// Path utilities
// ---------------------------------------------------------------------------

fn parent_rel(rel: &str) -> String {
    match rel.rsplit_once('/') {
        Some((parent, _)) => parent.to_owned(),
        None => String::new(),
    }
}

fn join_rel(base: &str, sub: &str) -> String {
    let normalized = sub.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for segment in base.split('/').chain(normalized.split('/')) {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

#[cfg(test)]
mod tests;

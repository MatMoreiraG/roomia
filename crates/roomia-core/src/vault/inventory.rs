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
#![allow(dead_code)]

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

/// Walks `workspace` and produces a deterministic [`Inventory`].
pub fn collect(workspace: &Path, options: &Options) -> Result<Inventory> {
    let outline_min_lines = options.outline_min_lines.unwrap_or(OUTLINE_MIN_LINES);
    let langs = options.languages.clone().unwrap_or_else(|| {
        Arc::new(match options.room.as_deref() {
            Some(room) => LanguageSet::load(Some(room)),
            None => LanguageSet::built_in(),
        })
    });
    let extra_ignores = compile_ignore_patterns(&options.ignore);
    let raw_files = list_workspace_files(workspace, &langs)?;
    let tracked: Vec<String> = raw_files
        .into_iter()
        .filter(|rel| !is_ignored(rel, &extra_ignores, &langs))
        .collect();
    let tracked_set: HashSet<String> = tracked.iter().cloned().collect();
    let file_langs: HashMap<&str, String> = tracked
        .iter()
        .map(|rel| (rel.as_str(), detect_language(rel, &langs)))
        .collect();

    let crates = discover_crates(workspace, &tracked, &tracked_set);
    let packages = discover_packages(&tracked, &langs);

    // Read all Rust files once and parse them with `syn`.
    let mut rust_sources: HashMap<String, String> = HashMap::new();
    let mut parsed_files: HashMap<String, std::result::Result<syn::File, String>> = HashMap::new();
    for rel in &tracked {
        if file_langs[rel.as_str()] == "rust"
            && let Ok(text) = fs::read_to_string(workspace.join(rel))
        {
            let parsed = syn::parse_file(&text).map_err(|err| err.to_string());
            rust_sources.insert(rel.clone(), text);
            parsed_files.insert(rel.clone(), parsed);
        }
    }

    let mod_tree = build_module_tree(&crates, &tracked, &tracked_set, &parsed_files);

    let mut files: Vec<FileEntry> = Vec::with_capacity(tracked.len());
    let mut parse_failures: Vec<ParseFailure> = Vec::new();
    let mut all_edges: BTreeSet<ImportEdge> = BTreeSet::new();
    let mut reverse_edges: BTreeMap<String, BTreeSet<ImportedByEntry>> = BTreeMap::new();
    // Rust imports as `(target, importer)`, by whether test-only code holds them.
    let mut test_uses: BTreeSet<(String, String)> = BTreeSet::new();
    let mut code_uses: BTreeSet<(String, String)> = BTreeSet::new();

    for rel in &tracked {
        let lang = file_langs[rel.as_str()].as_str();
        let spec = langs.get(lang);
        let text = rust_sources.get(rel).map(String::as_str);
        let owned_text;
        let content = match text {
            Some(src) => src,
            None => {
                owned_text = fs::read_to_string(workspace.join(rel)).unwrap_or_default();
                owned_text.as_str()
            }
        };
        let lines = content.lines().count();
        let doc = spec.and_then(|spec| leading_doc(content, &spec.doc_comments));

        let scope = mod_tree.file_scope.get(rel);
        let crate_name = scope
            .map(|s| s.crate_name.clone())
            .or_else(|| owning_crate_name(rel, &crates));
        let module_path = scope.map(|s| s.mod_path.join("::"));

        let mut entry = FileEntry {
            path: rel.clone(),
            lines,
            lang: lang.to_owned(),
            doc,
            crate_name,
            module_path,
            ..FileEntry::default()
        };

        if entry.lang == "rust" {
            let need_outline = lines > outline_min_lines;
            let raw_uses = match parsed_files.get(rel) {
                Some(Ok(ast)) => {
                    let line_index = LineIndex::new(content);
                    let scope_mod = scope.map(|s| s.mod_path.as_slice()).unwrap_or(&[]);
                    let mut ctx = ExtractCtx {
                        source: content,
                        line_index: &line_index,
                        need_outline,
                        defines: Vec::new(),
                        outline: Vec::new(),
                        uses: Vec::new(),
                    };
                    extract_items(&ast.items, scope_mod, &[], &mut ctx);
                    entry.defines = ctx.defines;
                    entry.outline = ctx.outline;
                    if is_test_only(&ast.attrs) {
                        ctx.uses.iter_mut().for_each(|raw| raw.test = true);
                    }
                    ctx.uses
                }
                Some(Err(err)) => {
                    entry.syn_failed = true;
                    parse_failures.push(ParseFailure {
                        path: rel.clone(),
                        error: err.clone(),
                    });
                    let (defines, outline, uses) = fallback_scan_rust(
                        content,
                        scope.map(|s| s.mod_path.as_slice()).unwrap_or(&[]),
                        need_outline,
                    );
                    entry.defines = defines;
                    entry.outline = outline;
                    uses
                }
                None => Vec::new(),
            };

            let mut reexported: BTreeSet<ReexportEntry> = BTreeSet::new();
            for raw in raw_uses {
                let target_file = scope.and_then(|s| {
                    mod_tree.resolve_use(
                        s.target_id,
                        &raw.scope_mod,
                        raw.leading_colon,
                        &raw.segments,
                    )
                });
                let display_path = format_use_path(raw.leading_colon, &raw.segments, raw.glob);

                if let Some(target) = target_file.as_deref()
                    && target != rel
                {
                    let uses = if raw.test {
                        &mut test_uses
                    } else {
                        &mut code_uses
                    };
                    uses.insert((target.to_owned(), rel.clone()));
                    all_edges.insert(ImportEdge {
                        from: rel.clone(),
                        to: target.to_owned(),
                        path: display_path.clone(),
                        reexport: raw.reexport,
                        alias: raw.alias.clone(),
                        glob: raw.glob,
                    });
                    reverse_edges
                        .entry(target.to_owned())
                        .or_default()
                        .insert(ImportedByEntry {
                            from_file: rel.clone(),
                            path: display_path.clone(),
                            reexport: raw.reexport,
                        });
                    if raw.reexport {
                        reexported.insert(ReexportEntry {
                            source_file: target.to_owned(),
                            path: display_path.clone(),
                            alias: raw.alias.clone(),
                            glob: raw.glob,
                        });
                    }
                }

                entry.imports.push(ImportEntry {
                    path: display_path,
                    target_file,
                    reexport: raw.reexport,
                    alias: raw.alias,
                    glob: raw.glob,
                    line: raw.line,
                });
            }
            entry.reexported_from = reexported.into_iter().collect();
        } else if content.len() <= SCAN_MAX_BYTES {
            // Spec-driven (or, without a spec, generic) imports and outline.
            let (exts, roots, found) = match spec {
                Some(spec) => {
                    let (defines, outline, found) =
                        scan_with_spec(content, spec, lines > outline_min_lines);
                    entry.defines = defines;
                    entry.outline = outline;
                    (spec.extensions.clone(), spec.module_roots.clone(), found)
                }
                None if !NOT_CODE.contains(&lang) => {
                    let own_ext = Path::new(rel)
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(str::to_ascii_lowercase);
                    let found = scan_imports(content, langs.generic_imports());
                    (own_ext.into_iter().collect(), Vec::new(), found)
                }
                None => (Vec::new(), Vec::new(), Vec::new()),
            };
            let package = package_for(rel, lang, &packages);
            for (path, line) in found {
                let target_file = resolve_import(rel, &path, &exts, &roots, package, &tracked_set)
                    .filter(|target| target != rel);
                if let Some(target) = target_file.as_deref() {
                    all_edges.insert(ImportEdge {
                        from: rel.clone(),
                        to: target.to_owned(),
                        path: path.clone(),
                        reexport: false,
                        alias: None,
                        glob: false,
                    });
                    reverse_edges
                        .entry(target.to_owned())
                        .or_default()
                        .insert(ImportedByEntry {
                            from_file: rel.clone(),
                            path: path.clone(),
                            reexport: false,
                        });
                } else if spec.is_none() {
                    // Without a spec only imports that resolve are kept.
                    continue;
                }
                entry.imports.push(ImportEntry {
                    path,
                    target_file,
                    reexport: false,
                    alias: None,
                    glob: false,
                    line,
                });
            }
        }

        files.push(entry);
    }

    for file in &mut files {
        if let Some(importers) = reverse_edges.remove(&file.path) {
            file.imported_by = importers.into_iter().collect();
        }
    }
    for (target, from) in test_uses.difference(&code_uses) {
        // `files` follows `tracked`, which is sorted.
        if let Ok(at) = files.binary_search_by(|file| file.path.cmp(target)) {
            files[at].test_only_importers.push(from.clone());
        }
    }

    let listed_packages = one_package_per_root(&packages, &file_langs);
    let modules = build_modules(&files, &crates);
    let settings = collect_settings(workspace);
    let screens = collect_screens(workspace, &parsed_files, &rust_sources);
    let (programs, agents) = collect_programs_and_agents(workspace, options.room.as_deref());

    Ok(Inventory {
        files,
        modules,
        crates,
        packages: listed_packages,
        edges: all_edges.into_iter().collect(),
        parse_failures,
        commands: Vec::new(),
        settings,
        screens,
        programs,
        agents,
    })
}

/// What the inventory reads from one file on its own, for `roomia languages scan`: its `lang`,
/// doc, defines, full outline (whatever its length) and raw imports, unresolved. Rust files go
/// through `syn` as in [`collect`]; other files through their spec, or the generic import
/// patterns when they have none.
pub fn preview(rel: &str, content: &str, langs: &LanguageSet) -> FileEntry {
    let lang = detect_language(rel, langs);
    let spec = langs.get(&lang);
    let mut entry = FileEntry {
        path: rel.to_owned(),
        lines: content.lines().count(),
        doc: spec.and_then(|spec| leading_doc(content, &spec.doc_comments)),
        lang: lang.clone(),
        ..FileEntry::default()
    };
    let raw_imports = if lang == "rust" {
        let uses = match syn::parse_file(content) {
            Ok(ast) => {
                let line_index = LineIndex::new(content);
                let mut ctx = ExtractCtx {
                    source: content,
                    line_index: &line_index,
                    need_outline: true,
                    defines: Vec::new(),
                    outline: Vec::new(),
                    uses: Vec::new(),
                };
                extract_items(&ast.items, &[], &[], &mut ctx);
                entry.defines = ctx.defines;
                entry.outline = ctx.outline;
                ctx.uses
            }
            Err(_) => {
                entry.syn_failed = true;
                let (defines, outline, uses) = fallback_scan_rust(content, &[], true);
                entry.defines = defines;
                entry.outline = outline;
                uses
            }
        };
        uses.into_iter()
            .map(|raw| {
                (
                    format_use_path(raw.leading_colon, &raw.segments, raw.glob),
                    raw.line,
                )
            })
            .collect()
    } else if let Some(spec) = spec {
        let (defines, outline, found) = scan_with_spec(content, spec, true);
        entry.defines = defines;
        entry.outline = outline;
        found
    } else if !NOT_CODE.contains(&lang.as_str()) {
        scan_imports(content, langs.generic_imports())
    } else {
        Vec::new()
    };
    entry.imports = raw_imports
        .into_iter()
        .map(|(path, line)| ImportEntry {
            path,
            target_file: None,
            reexport: false,
            alias: None,
            glob: false,
            line,
        })
        .collect();
    entry
}

// ---------------------------------------------------------------------------
// File discovery and ignore matching
// ---------------------------------------------------------------------------

pub(super) enum IgnoreRule {
    Prefix(String),
    Glob(Pattern),
}

pub(super) fn compile_ignore_patterns(patterns: &[String]) -> Vec<IgnoreRule> {
    let mut rules = Vec::new();
    for raw in patterns {
        let trimmed = raw.trim().trim_start_matches("./").replace('\\', "/");
        if trimmed.is_empty() {
            continue;
        }
        let has_meta = trimmed.contains('*') || trimmed.contains('?') || trimmed.contains('[');
        if has_meta {
            if let Some(pat) = Pattern::from_bytes(trimmed.as_bytes()) {
                rules.push(IgnoreRule::Glob(pat));
            }
        } else {
            rules.push(IgnoreRule::Prefix(trimmed.trim_end_matches('/').to_owned()));
        }
    }
    rules
}

/// Why [`collect`] leaves a path out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ignored<'a> {
    /// A part of the path is a name that is skipped, such as `fixtures`.
    Name(&'a str),
    LockFile,
    /// A binary or media extension.
    Media(&'a str),
    /// A `[vault] ignore` pattern.
    Configured,
}

fn is_ignored(rel: &str, extra: &[IgnoreRule], langs: &LanguageSet) -> bool {
    ignored(rel, extra, langs).is_some()
}

pub(super) fn ignored<'a>(
    rel: &'a str,
    extra: &[IgnoreRule],
    langs: &LanguageSet,
) -> Option<Ignored<'a>> {
    let path = Path::new(rel);
    let components: Vec<Component> = path.components().collect();
    for (index, component) in components.iter().enumerate() {
        if let Component::Normal(name) = component
            && let Some(name) = name.to_str()
            && (IGNORED_DIRS.contains(&name)
                || (index + 1 < components.len() && langs.ignores_dir(name)))
        {
            return Some(Ignored::Name(name));
        }
    }
    if let Some(file_name) = path.file_name().and_then(|n| n.to_str())
        && (IGNORED_LOCK_FILES.contains(&file_name) || file_name.ends_with(".lock"))
    {
        return Some(Ignored::LockFile);
    }
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if IGNORED_EXTENSIONS.contains(&lower.as_str()) {
            return Some(Ignored::Media(ext));
        }
    }
    for rule in extra {
        match rule {
            IgnoreRule::Prefix(prefix) => {
                if rel == prefix || rel.starts_with(&format!("{prefix}/")) {
                    return Some(Ignored::Configured);
                }
            }
            IgnoreRule::Glob(pat) => {
                if pat.matches(
                    rel.as_bytes().as_bstr(),
                    wildmatch::Mode::NO_MATCH_SLASH_LITERAL,
                ) {
                    return Some(Ignored::Configured);
                }
            }
        }
    }
    None
}

fn list_workspace_files(workspace: &Path, langs: &LanguageSet) -> Result<Vec<String>> {
    if workspace.join(".git").exists()
        && let Ok(out) = project_git(workspace).args(["ls-files", "-z"]).output()
        && out.status.success()
    {
        let mut files = Vec::new();
        for chunk in out.stdout.split(|b| *b == 0) {
            if chunk.is_empty() {
                continue;
            }
            let rel = String::from_utf8_lossy(chunk).replace('\\', "/");
            if workspace.join(&rel).is_file() {
                files.push(rel);
            }
        }
        files.sort();
        files.dedup();
        return Ok(files);
    }

    let mut files = Vec::new();
    walk_dir_files(workspace, workspace, langs, &mut files)?;
    files.sort();
    files.dedup();
    Ok(files)
}

fn walk_dir_files(
    root: &Path,
    dir: &Path,
    langs: &LanguageSet,
    out: &mut Vec<String>,
) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            if name.starts_with('.')
                || IGNORED_DIRS.contains(&name.as_ref())
                || langs.ignores_dir(&name)
            {
                continue;
            }
            walk_dir_files(root, &path, langs, out)?;
        } else if file_type.is_file()
            && let Ok(rel) = path.strip_prefix(root)
            && let Some(rel) = rel.to_str()
        {
            out.push(rel.replace('\\', "/"));
        }
    }
    Ok(())
}

/// The id of the spec whose extension `rel` has, else a name from the fixed table below (data
/// and markup formats, and languages without a spec yet), else `unknown`.
fn detect_language(rel: &str, langs: &LanguageSet) -> String {
    match langs.for_path(rel) {
        Some(spec) => spec.id.clone(),
        None => fixed_language(rel).to_owned(),
    }
}

fn fixed_language(rel: &str) -> &'static str {
    let path = Path::new(rel);
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        match name {
            "Dockerfile" => return "dockerfile",
            "Makefile" => return "makefile",
            _ => {}
        }
    }
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("rs") => "rust",
        Some("toml") => "toml",
        Some("md" | "markdown") => "markdown",
        Some("json" | "jsonl") => "json",
        Some("yml" | "yaml") => "yaml",
        Some("sh" | "bash" | "zsh") => "shell",
        Some("html" | "htm") => "html",
        Some("css") => "css",
        Some("js" | "mjs" | "cjs") => "javascript",
        Some("ts" | "tsx") => "typescript",
        Some("txt") => "text",
        _ => "unknown",
    }
}

/// Extracts the first paragraph of leading `//!` (or `/*! ... */`) inner doc comments.
fn extract_inner_doc(source: &str) -> Option<String> {
    use crate::languages::DocMarker;
    let markers = [
        DocMarker::Line("//!".to_owned()),
        DocMarker::Block {
            open: "/*!".to_owned(),
            close: "*/".to_owned(),
        },
    ];
    leading_doc(source, &markers)
}

// ---------------------------------------------------------------------------
// Spec-driven scanning (languages other than Rust)
// ---------------------------------------------------------------------------

/// Defines, outline (when `need_outline`) and raw imports `(path, line)` found with `spec`'s
/// patterns, one line at a time.
fn scan_with_spec(
    content: &str,
    spec: &LanguageSpec,
    need_outline: bool,
) -> (Vec<ItemEntry>, Vec<OutlineEntry>, Vec<(String, usize)>) {
    let lines: Vec<&str> = content.lines().collect();
    let mut found: Vec<(ItemEntry, bool)> = Vec::new();
    if !spec.outline_patterns.is_empty() {
        for (index, line) in lines.iter().enumerate() {
            if line.len() > SCAN_MAX_LINE {
                continue;
            }
            let Some((pattern, caps)) = spec
                .outline_patterns
                .iter()
                .find_map(|pattern| Some((pattern, pattern.regex.captures(line)?)))
            else {
                continue;
            };
            let Some(name) = caps.name("name").map(|m| m.as_str().to_owned()) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            let kind_text = caps
                .name("kind")
                .map(|m| m.as_str())
                .unwrap_or_else(|| caps.get(0).map_or("", |m| m.as_str()));
            let visibility = caps
                .name("vis")
                .map(|m| m.as_str().trim().to_owned())
                .unwrap_or_default();
            let defines = !pattern.has_vis || !visibility.is_empty();
            let mut signature = collapse_ws(line.trim());
            if let Some(stripped) = signature.strip_suffix('{') {
                signature = stripped.trim_end().to_owned();
            }
            if signature.chars().count() > 200 {
                signature = signature.chars().take(200).collect::<String>() + "…";
            }
            found.push((
                ItemEntry {
                    kind: kind_from_word(kind_text),
                    name,
                    visibility,
                    signature,
                    doc: doc_above(&lines, index, &spec.doc_comments),
                    start_line: index + 1,
                    end_line: index + 1,
                },
                defines,
            ));
        }
    }
    // An item runs until the line before the next one, without trailing blank lines.
    let starts: Vec<usize> = found.iter().map(|(item, _)| item.start_line).collect();
    for (at, (item, _)) in found.iter_mut().enumerate() {
        let mut end = starts.get(at + 1).map_or(lines.len(), |next| next - 1);
        while end > item.start_line && lines[end - 1].trim().is_empty() {
            end -= 1;
        }
        item.end_line = end.max(item.start_line);
    }
    let outline = if need_outline {
        found
            .iter()
            .map(|(item, _)| OutlineEntry {
                kind: item.kind,
                name: item.name.clone(),
                visibility: item.visibility.clone(),
                signature: item.signature.clone(),
                doc: item.doc.clone(),
                start_line: item.start_line,
                end_line: item.end_line,
            })
            .collect()
    } else {
        Vec::new()
    };
    let defines = found
        .into_iter()
        .filter_map(|(item, defines)| defines.then_some(item))
        .collect();
    (
        defines,
        outline,
        scan_imports(content, &spec.import_patterns),
    )
}

/// Every `path` capture of `patterns`, one line at a time, as `(path, 1-based line)`.
fn scan_imports(content: &str, patterns: &[regex::Regex]) -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = Vec::new();
    if patterns.is_empty() {
        return out;
    }
    for (index, line) in content.lines().enumerate() {
        if line.len() > SCAN_MAX_LINE {
            continue;
        }
        for pattern in patterns {
            for caps in pattern.captures_iter(line) {
                if let Some(path) = caps.name("path") {
                    let path = path.as_str().trim();
                    if !path.is_empty() && !out.iter().any(|(p, l)| p == path && *l == index + 1) {
                        out.push((path.to_owned(), index + 1));
                    }
                }
            }
        }
    }
    out
}

/// The [`ItemKind`] for the first known keyword in `text` (a `kind` capture or the whole
/// match); [`ItemKind::Fn`] when none is known.
fn kind_from_word(text: &str) -> ItemKind {
    for word in text
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
    {
        let kind = match word.to_ascii_lowercase().as_str() {
            "fn" | "func" | "function" | "def" | "defn" | "method" | "sub" | "proc" => ItemKind::Fn,
            "class" | "struct" | "record" | "object" | "data" => ItemKind::Struct,
            "enum" => ItemKind::Enum,
            "interface" | "trait" | "protocol" => ItemKind::Trait,
            "type" | "typedef" | "typealias" | "alias" => ItemKind::Type,
            "const" | "let" | "var" | "val" | "static" => ItemKind::Const,
            "module" | "mod" | "namespace" | "package" => ItemKind::Mod,
            "macro" | "defmacro" => ItemKind::Macro,
            "union" => ItemKind::Union,
            "impl" | "extension" => ItemKind::Impl,
            _ => continue,
        };
        return kind;
    }
    ItemKind::Fn
}

/// Package roots: folders holding one of a spec's `entry_points`.
fn discover_packages(tracked: &[String], langs: &LanguageSet) -> Vec<PackageEntry> {
    let mut out: BTreeSet<PackageEntry> = BTreeSet::new();
    for spec in langs.specs() {
        for entry in &spec.entry_points {
            for rel in tracked {
                let root = if entry.contains('/') {
                    if rel == entry {
                        Some(String::new())
                    } else {
                        rel.strip_suffix(entry.as_str())
                            .and_then(|head| head.strip_suffix('/'))
                            .map(str::to_owned)
                    }
                } else if rel.rsplit('/').next() == Some(entry.as_str()) {
                    Some(parent_rel(rel))
                } else {
                    None
                };
                if let Some(path) = root {
                    out.insert(PackageEntry {
                        path,
                        lang: spec.id.clone(),
                        label: spec.module_label.clone(),
                        entry_point: entry.clone(),
                    });
                }
            }
        }
    }
    // One entry per folder and language: the first entry point listed wins.
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut packages: Vec<PackageEntry> = Vec::new();
    for spec in langs.specs() {
        for entry in &spec.entry_points {
            for package in out
                .iter()
                .filter(|p| p.lang == spec.id && &p.entry_point == entry)
            {
                if seen.insert((package.path.clone(), package.lang.clone())) {
                    packages.push(package.clone());
                }
            }
        }
    }
    packages.sort();
    packages
}

/// Lists each package root once. When several specs claim a folder (javascript and typescript both
/// list `package.json`), the language with more source files under it wins; a tie goes to
/// typescript, then to the lower language id. `package_for` still sees every claim.
fn one_package_per_root(
    packages: &[PackageEntry],
    file_langs: &HashMap<&str, String>,
) -> Vec<PackageEntry> {
    let count = |p: &PackageEntry| {
        file_langs
            .iter()
            .filter(|(rel, lang)| {
                **lang == p.lang && (p.path.is_empty() || rel.starts_with(&format!("{}/", p.path)))
            })
            .count()
    };
    let mut best: BTreeMap<&str, (&PackageEntry, usize)> = BTreeMap::new();
    for p in packages {
        let n = count(p);
        let wins = match best.get(p.path.as_str()) {
            None => true,
            Some((cur, cur_n)) => {
                (std::cmp::Reverse(n), p.lang != "typescript", &p.lang)
                    < (
                        std::cmp::Reverse(*cur_n),
                        cur.lang != "typescript",
                        &cur.lang,
                    )
            }
        };
        if wins {
            best.insert(p.path.as_str(), (p, n));
        }
    }
    let mut out: Vec<PackageEntry> = best.into_values().map(|(p, _)| p.clone()).collect();
    out.sort();
    out
}

/// The deepest package root of language `lang` holding `rel`.
fn package_for<'a>(rel: &str, lang: &str, packages: &'a [PackageEntry]) -> Option<&'a str> {
    packages
        .iter()
        .filter(|p| {
            p.lang == lang && (p.path.is_empty() || rel.starts_with(&format!("{}/", p.path)))
        })
        .max_by_key(|p| p.path.len())
        .map(|p| p.path.as_str())
}

/// Resolves an import path found by a pattern to a tracked file (see `docs/languages.md`,
/// "How an import becomes an edge").
fn resolve_import(
    from: &str,
    raw: &str,
    exts: &[String],
    roots: &[String],
    package: Option<&str>,
    tracked: &HashSet<String>,
) -> Option<String> {
    let raw = raw.trim();
    let dir = parent_rel(from);
    if raw.is_empty() {
        return None;
    }
    if raw == "." || raw == ".." || raw.starts_with("./") || raw.starts_with("../") {
        return file_for(&join_rel(&dir, raw), exts, tracked);
    }
    if let Some(rest) = raw.strip_prefix('/') {
        return file_for(rest, exts, tracked);
    }
    if raw.starts_with('.') {
        // Dotted relative import: one dot is this folder, each extra dot one folder up.
        let dots = raw.chars().take_while(|c| *c == '.').count();
        let mut base = dir;
        for _ in 1..dots {
            base = parent_rel(&base);
        }
        let rest = raw[dots..].replace('.', "/");
        return file_for(&join_rel(&base, &rest), exts, tracked);
    }

    let mut forms = vec![raw.to_owned()];
    if !raw.contains('/') && (raw.contains('.') || raw.contains("::")) {
        forms.push(raw.replace("::", "/").replace('.', "/"));
    }
    let package = package.unwrap_or("");
    let mut bases: Vec<String> = Vec::new();
    if roots.is_empty() {
        bases.push(package.to_owned());
    }
    for root in roots {
        bases.push(join_rel(package, root));
    }
    if !package.is_empty() {
        for root in roots {
            bases.push(join_rel("", root));
        }
    }
    bases.push(dir);
    let mut tried: HashSet<String> = HashSet::new();
    for base in &bases {
        for form in &forms {
            let candidate = join_rel(base, form);
            if tried.insert(candidate.clone())
                && let Some(found) = file_for(&candidate, exts, tracked)
            {
                return Some(found);
            }
        }
    }
    None
}

/// `base` itself, `base.EXT`, `base` with its extension swapped for each `EXT`, or
/// `base/index.EXT`, `base/__init__.EXT`, `base/mod.EXT`.
fn file_for(base: &str, exts: &[String], tracked: &HashSet<String>) -> Option<String> {
    if base.is_empty() {
        return None;
    }
    if tracked.contains(base) {
        return Some(base.to_owned());
    }
    for ext in exts {
        let candidate = format!("{base}.{ext}");
        if tracked.contains(&candidate) {
            return Some(candidate);
        }
    }
    let name = base.rsplit('/').next().unwrap_or(base);
    if let Some((stem, _)) = name.rsplit_once('.')
        && !stem.is_empty()
    {
        let head = &base[..base.len() - name.len()];
        for ext in exts {
            let candidate = format!("{head}{stem}.{ext}");
            if tracked.contains(&candidate) {
                return Some(candidate);
            }
        }
    }
    for index in ["index", "__init__", "mod"] {
        for ext in exts {
            let candidate = format!("{base}/{index}.{ext}");
            if tracked.contains(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Crate discovery and Rust module tree
// ---------------------------------------------------------------------------

fn discover_crates(
    workspace: &Path,
    tracked: &[String],
    tracked_set: &HashSet<String>,
) -> Vec<CrateEntry> {
    let mut crates = Vec::new();
    for rel in tracked {
        if Path::new(rel).file_name().and_then(|n| n.to_str()) != Some("Cargo.toml") {
            continue;
        }
        let Ok(text) = fs::read_to_string(workspace.join(rel)) else {
            continue;
        };
        let Ok(value) = toml::from_str::<toml::Value>(&text) else {
            continue;
        };
        let Some(pkg_name) = value
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
        else {
            continue;
        };
        let crate_dir = parent_rel(rel);
        let ident = value
            .get("lib")
            .and_then(|l| l.get("name"))
            .and_then(|n| n.as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| pkg_name.replace('-', "_"));

        let lib_candidate = value
            .get("lib")
            .and_then(|l| l.get("path"))
            .and_then(|p| p.as_str())
            .map(|p| join_rel(&crate_dir, p))
            .unwrap_or_else(|| join_rel(&crate_dir, "src/lib.rs"));
        let lib_root = tracked_set
            .contains(&lib_candidate)
            .then_some(lib_candidate);

        let mut bin_roots = BTreeSet::new();
        let default_main = join_rel(&crate_dir, "src/main.rs");
        if tracked_set.contains(&default_main) {
            bin_roots.insert(default_main);
        }
        if let Some(bins) = value.get("bin").and_then(|b| b.as_array()) {
            for bin in bins {
                if let Some(p) = bin.get("path").and_then(|p| p.as_str()) {
                    let joined = join_rel(&crate_dir, p);
                    if tracked_set.contains(&joined) {
                        bin_roots.insert(joined);
                    }
                } else if let Some(name) = bin.get("name").and_then(|n| n.as_str()) {
                    let joined = join_rel(&crate_dir, &format!("src/bin/{name}.rs"));
                    if tracked_set.contains(&joined) {
                        bin_roots.insert(joined);
                    }
                }
            }
        }
        let bin_dir_prefix = join_rel(&crate_dir, "src/bin/");
        for candidate in tracked {
            if let Some(rest) = candidate.strip_prefix(&bin_dir_prefix)
                && !rest.contains('/')
                && rest.ends_with(".rs")
            {
                bin_roots.insert(candidate.clone());
            }
        }

        crates.push(CrateEntry {
            name: pkg_name.to_owned(),
            ident,
            path: crate_dir,
            lib_root,
            bin_roots: bin_roots.into_iter().collect(),
        });
    }

    // Fallback for bare Rust directories without a Cargo.toml.
    if crates.is_empty() {
        let lib_root = ["src/lib.rs", "lib.rs"]
            .into_iter()
            .find(|p| tracked_set.contains(*p))
            .map(str::to_owned);
        let bin_roots: Vec<String> = ["src/main.rs", "main.rs"]
            .into_iter()
            .filter(|p| tracked_set.contains(*p))
            .map(str::to_owned)
            .collect();
        if lib_root.is_some() || !bin_roots.is_empty() {
            let name = workspace
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("crate")
                .to_owned();
            let ident = sanitize_ident(&name);
            crates.push(CrateEntry {
                name,
                ident,
                path: String::new(),
                lib_root,
                bin_roots,
            });
        }
    }

    crates.sort_by(|a, b| a.path.cmp(&b.path).then(a.name.cmp(&b.name)));
    crates
}

fn sanitize_ident(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "crate_root".to_owned()
    } else {
        out
    }
}

fn owning_crate_name(rel: &str, crates: &[CrateEntry]) -> Option<String> {
    crates
        .iter()
        .filter(|c| c.path.is_empty() || rel == c.path || rel.starts_with(&format!("{}/", c.path)))
        .max_by_key(|c| c.path.len())
        .map(|c| c.name.clone())
}

type TargetId = usize;

struct FileScope {
    target_id: TargetId,
    crate_name: String,
    mod_path: Vec<String>,
}

struct ModuleTree {
    /// Per target: `mod_path` (with `mod_path[0]` = target root ident) -> workspace-relative file.
    targets: Vec<HashMap<Vec<String>, String>>,
    /// Maps each crate's Rust library identifier (e.g. `roomia_core`) to its lib `TargetId`.
    lib_crates: HashMap<String, TargetId>,
    /// Workspace-relative file -> its owning target and module path.
    file_scope: HashMap<String, FileScope>,
}

impl ModuleTree {
    fn resolve_use(
        &self,
        target_id: TargetId,
        scope_mod: &[String],
        leading_colon: bool,
        segments: &[String],
    ) -> Option<String> {
        if segments.is_empty() {
            return None;
        }
        let first = segments[0].as_str();

        if leading_colon {
            return self.resolve_external_crate(segments);
        }

        match first {
            "crate" => {
                let root = scope_mod.first()?;
                let mut abs = Vec::with_capacity(segments.len());
                abs.push(root.clone());
                abs.extend_from_slice(&segments[1..]);
                self.lookup_longest(target_id, &abs)
            }
            "self" => {
                if scope_mod.is_empty() {
                    return None;
                }
                let mut abs = scope_mod.to_vec();
                abs.extend_from_slice(&segments[1..]);
                self.lookup_longest(target_id, &abs)
            }
            "super" => {
                let supers = segments
                    .iter()
                    .take_while(|s| s.as_str() == "super")
                    .count();
                if supers >= scope_mod.len() {
                    return None;
                }
                let mut abs = scope_mod[..scope_mod.len() - supers].to_vec();
                abs.extend_from_slice(&segments[supers..]);
                self.lookup_longest(target_id, &abs)
            }
            _ => {
                // 1. Submodule relative to current module (e.g. `use index::Anchor;` in `vault.rs`).
                if !scope_mod.is_empty() {
                    let mut rel_abs = scope_mod.to_vec();
                    rel_abs.extend_from_slice(segments);
                    if let Some(found) =
                        self.lookup_longest_strict_child(target_id, &rel_abs, scope_mod.len())
                    {
                        return Some(found);
                    }
                }
                // 2. Sibling / workspace crate by its Rust ident (e.g. `roomia_core::vault::Vault`).
                if let Some(found) = self.resolve_external_crate(segments) {
                    return Some(found);
                }
                // 3. Top-level module of the current crate target (Rust 2015/root-relative style).
                if let Some(root) = scope_mod.first() {
                    let mut root_abs = Vec::with_capacity(segments.len() + 1);
                    root_abs.push(root.clone());
                    root_abs.extend_from_slice(segments);
                    if let Some(found) = self.lookup_longest_strict_child(target_id, &root_abs, 1) {
                        return Some(found);
                    }
                }
                None
            }
        }
    }

    fn resolve_external_crate(&self, segments: &[String]) -> Option<String> {
        let crate_ident = segments.first()?;
        let &lib_target = self.lib_crates.get(crate_ident)?;
        self.lookup_longest(lib_target, segments)
    }

    fn lookup_longest(&self, target_id: TargetId, abs: &[String]) -> Option<String> {
        let map = self.targets.get(target_id)?;
        for len in (1..=abs.len()).rev() {
            if let Some(file) = map.get(&abs[..len]) {
                return Some(file.clone());
            }
        }
        None
    }

    /// Like [`Self::lookup_longest`], but requires matching strictly deeper than `min_excluded_len`
    /// so an unknown external path like `std::fs::read` does not fall back to the current module.
    fn lookup_longest_strict_child(
        &self,
        target_id: TargetId,
        abs: &[String],
        min_excluded_len: usize,
    ) -> Option<String> {
        let map = self.targets.get(target_id)?;
        for len in (min_excluded_len + 1..=abs.len()).rev() {
            if let Some(file) = map.get(&abs[..len]) {
                return Some(file.clone());
            }
        }
        None
    }
}

fn build_module_tree(
    crates: &[CrateEntry],
    tracked: &[String],
    tracked_set: &HashSet<String>,
    parsed_files: &HashMap<String, std::result::Result<syn::File, String>>,
) -> ModuleTree {
    let mut tree = ModuleTree {
        targets: Vec::new(),
        lib_crates: HashMap::new(),
        file_scope: HashMap::new(),
    };

    for krate in crates {
        if let Some(lib_root) = &krate.lib_root {
            let target_id = tree.targets.len();
            tree.targets.push(HashMap::new());
            tree.lib_crates.insert(krate.ident.clone(), target_id);
            let root_mod = vec![krate.ident.clone()];
            let mut visited = HashSet::new();
            walk_module_file(
                &mut tree,
                target_id,
                &krate.name,
                lib_root,
                &root_mod,
                true,
                tracked_set,
                parsed_files,
                &mut visited,
            );
        }

        for bin_root in &krate.bin_roots {
            let target_id = tree.targets.len();
            tree.targets.push(HashMap::new());
            let bin_ident = if krate.lib_root.is_none() {
                krate.ident.clone()
            } else {
                let stem = Path::new(bin_root)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("main");
                format!("{}_{}", krate.ident, sanitize_ident(stem))
            };
            let root_mod = vec![bin_ident];
            let mut visited = HashSet::new();
            walk_module_file(
                &mut tree,
                target_id,
                &krate.name,
                bin_root,
                &root_mod,
                true,
                tracked_set,
                parsed_files,
                &mut visited,
            );
        }
    }

    // Any remaining Rust files (integration tests, examples, unattached files) still get a target
    // scope so cross-crate imports (e.g. `roomia_core::...`) resolve cleanly.
    for rel in tracked {
        if !rel.ends_with(".rs") || tree.file_scope.contains_key(rel) {
            continue;
        }
        let crate_name = owning_crate_name(rel, crates).unwrap_or_default();
        let target_id = tree.targets.len();
        tree.targets.push(HashMap::new());
        let stem = Path::new(rel)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("file");
        let root_mod = vec![sanitize_ident(stem)];
        tree.targets[target_id].insert(root_mod.clone(), rel.clone());
        tree.file_scope.insert(
            rel.clone(),
            FileScope {
                target_id,
                crate_name,
                mod_path: root_mod,
            },
        );
    }

    tree
}

#[allow(clippy::too_many_arguments)]
fn walk_module_file(
    tree: &mut ModuleTree,
    target_id: TargetId,
    crate_name: &str,
    file_rel: &str,
    mod_path: &[String],
    is_dir_owner: bool,
    tracked_set: &HashSet<String>,
    parsed_files: &HashMap<String, std::result::Result<syn::File, String>>,
    visited: &mut HashSet<String>,
) {
    tree.targets[target_id].insert(mod_path.to_vec(), file_rel.to_owned());
    tree.file_scope
        .entry(file_rel.to_owned())
        .or_insert_with(|| FileScope {
            target_id,
            crate_name: crate_name.to_owned(),
            mod_path: mod_path.to_vec(),
        });

    if !visited.insert(file_rel.to_owned()) {
        return;
    }

    let Some(Ok(ast)) = parsed_files.get(file_rel) else {
        return;
    };

    let current_dir = parent_rel(file_rel);
    let base_dir = if is_dir_owner {
        current_dir.clone()
    } else {
        let stem = Path::new(file_rel)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        join_rel(&current_dir, stem)
    };

    walk_mod_items(
        tree,
        target_id,
        crate_name,
        file_rel,
        &current_dir,
        &base_dir,
        mod_path,
        &ast.items,
        tracked_set,
        parsed_files,
        visited,
    );
}

#[allow(clippy::too_many_arguments)]
fn walk_mod_items(
    tree: &mut ModuleTree,
    target_id: TargetId,
    crate_name: &str,
    file_rel: &str,
    current_dir: &str,
    base_dir: &str,
    mod_path: &[String],
    items: &[Item],
    tracked_set: &HashSet<String>,
    parsed_files: &HashMap<String, std::result::Result<syn::File, String>>,
    visited: &mut HashSet<String>,
) {
    for item in items {
        let Item::Mod(item_mod) = item else {
            continue;
        };
        let mod_name = item_mod.ident.to_string();
        let mut child_mod_path = mod_path.to_vec();
        child_mod_path.push(mod_name.clone());
        let path_attr = extract_path_attr(&item_mod.attrs);

        if let Some((_, inline_items)) = &item_mod.content {
            tree.targets[target_id].insert(child_mod_path.clone(), file_rel.to_owned());
            let next_base = match path_attr {
                Some(custom) => join_rel(base_dir, &custom),
                None => join_rel(base_dir, &mod_name),
            };
            walk_mod_items(
                tree,
                target_id,
                crate_name,
                file_rel,
                current_dir,
                &next_base,
                &child_mod_path,
                inline_items,
                tracked_set,
                parsed_files,
                visited,
            );
            continue;
        }

        let resolved = if let Some(custom) = path_attr {
            let primary = join_rel(base_dir, &custom);
            if tracked_set.contains(&primary) {
                let is_mod_rs =
                    Path::new(&primary).file_name().and_then(|n| n.to_str()) == Some("mod.rs");
                Some((primary, is_mod_rs))
            } else {
                let fallback = join_rel(current_dir, &custom);
                if tracked_set.contains(&fallback) {
                    let is_mod_rs =
                        Path::new(&fallback).file_name().and_then(|n| n.to_str()) == Some("mod.rs");
                    Some((fallback, is_mod_rs))
                } else {
                    None
                }
            }
        } else {
            let direct = join_rel(base_dir, &format!("{mod_name}.rs"));
            let nested = join_rel(base_dir, &format!("{mod_name}/mod.rs"));
            if tracked_set.contains(&direct) {
                Some((direct, false))
            } else if tracked_set.contains(&nested) {
                Some((nested, true))
            } else {
                None
            }
        };

        if let Some((child_file, child_is_dir_owner)) = resolved {
            walk_module_file(
                tree,
                target_id,
                crate_name,
                &child_file,
                &child_mod_path,
                child_is_dir_owner,
                tracked_set,
                parsed_files,
                visited,
            );
        }
    }
}

fn extract_path_attr(attrs: &[Attribute]) -> Option<String> {
    for attr in attrs {
        if !attr.path().is_ident("path") {
            continue;
        }
        if let Meta::NameValue(nv) = &attr.meta
            && let Expr::Lit(ExprLit {
                lit: Lit::Str(lit), ..
            }) = &nv.value
        {
            return Some(lit.value());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Rust item, outline and `use` extraction
// ---------------------------------------------------------------------------

struct RawUse {
    scope_mod: Vec<String>,
    leading_colon: bool,
    segments: Vec<String>,
    reexport: bool,
    alias: Option<String>,
    glob: bool,
    line: usize,
    /// Inside test-only code; the fallback scanner never sets it.
    test: bool,
}

/// Whether `attrs` hold a `cfg` that only a test build meets: `test`, `all(test, ..)`, or an
/// `any` of such. `not(..)` never counts.
fn is_test_only(attrs: &[Attribute]) -> bool {
    fn needs_test(meta: &Meta) -> bool {
        let Meta::List(list) = meta else {
            return meta.path().is_ident("test");
        };
        let Ok(inner) = list
            .parse_args_with(syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated)
        else {
            return false;
        };
        if list.path.is_ident("all") {
            inner.iter().any(needs_test)
        } else {
            list.path.is_ident("any") && !inner.is_empty() && inner.iter().all(needs_test)
        }
    }
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<Meta>()
                .is_ok_and(|meta| needs_test(&meta))
    })
}

struct ExtractCtx<'a> {
    source: &'a str,
    line_index: &'a LineIndex,
    need_outline: bool,
    defines: Vec<ItemEntry>,
    outline: Vec<OutlineEntry>,
    uses: Vec<RawUse>,
}

impl ExtractCtx<'_> {
    fn record_item(&mut self, item: ItemEntry, is_public: bool) {
        if self.need_outline {
            self.outline.push(OutlineEntry {
                kind: item.kind,
                name: item.name.clone(),
                visibility: item.visibility.clone(),
                signature: item.signature.clone(),
                doc: item.doc.clone(),
                start_line: item.start_line,
                end_line: item.end_line,
            });
        }
        if is_public {
            self.defines.push(item);
        }
    }
}

fn extract_items(
    items: &[Item],
    scope_mod: &[String],
    name_prefix: &[String],
    ctx: &mut ExtractCtx,
) {
    for item in items {
        match item {
            Item::Fn(f) => extract_fn(f, name_prefix, ctx),
            Item::Struct(s) => extract_struct(s, name_prefix, ctx),
            Item::Enum(e) => extract_enum(e, name_prefix, ctx),
            Item::Trait(t) => extract_trait(t, name_prefix, ctx),
            Item::Impl(i) => extract_impl(i, name_prefix, ctx),
            Item::Type(t) => {
                let (start_line, end_line) = span_lines(t.span(), ctx.line_index);
                let vis = format_vis(&t.vis);
                let name = qualify_name(name_prefix, &t.ident.to_string());
                let signature = slice_signature(
                    ctx.source,
                    ctx.line_index,
                    t.span(),
                    &format!("{vis} type {}", t.ident),
                );
                ctx.record_item(
                    ItemEntry {
                        kind: ItemKind::Type,
                        name,
                        visibility: vis,
                        signature,
                        doc: extract_outer_doc(&t.attrs),
                        start_line,
                        end_line,
                    },
                    is_public_vis(&t.vis),
                );
            }
            Item::Const(c) => {
                let (start_line, end_line) = span_lines(c.span(), ctx.line_index);
                let vis = format_vis(&c.vis);
                let name = qualify_name(name_prefix, &c.ident.to_string());
                let signature = slice_signature(
                    ctx.source,
                    ctx.line_index,
                    c.span(),
                    &format!("{vis} const {}", c.ident),
                );
                ctx.record_item(
                    ItemEntry {
                        kind: ItemKind::Const,
                        name,
                        visibility: vis,
                        signature,
                        doc: extract_outer_doc(&c.attrs),
                        start_line,
                        end_line,
                    },
                    is_public_vis(&c.vis),
                );
            }
            Item::Static(s) => {
                let (start_line, end_line) = span_lines(s.span(), ctx.line_index);
                let vis = format_vis(&s.vis);
                let name = qualify_name(name_prefix, &s.ident.to_string());
                let signature = slice_signature(
                    ctx.source,
                    ctx.line_index,
                    s.span(),
                    &format!("{vis} static {}", s.ident),
                );
                ctx.record_item(
                    ItemEntry {
                        kind: ItemKind::Static,
                        name,
                        visibility: vis,
                        signature,
                        doc: extract_outer_doc(&s.attrs),
                        start_line,
                        end_line,
                    },
                    is_public_vis(&s.vis),
                );
            }
            Item::Union(u) => {
                let (start_line, end_line) = span_lines(u.span(), ctx.line_index);
                let vis = format_vis(&u.vis);
                let name = qualify_name(name_prefix, &u.ident.to_string());
                let signature = slice_signature(
                    ctx.source,
                    ctx.line_index,
                    u.span(),
                    &format!("{vis} union {}", u.ident),
                );
                ctx.record_item(
                    ItemEntry {
                        kind: ItemKind::Union,
                        name,
                        visibility: vis,
                        signature,
                        doc: extract_outer_doc(&u.attrs),
                        start_line,
                        end_line,
                    },
                    is_public_vis(&u.vis),
                );
            }
            Item::Mod(m) => extract_mod(m, scope_mod, name_prefix, ctx),
            Item::Macro(m) => extract_macro(m, name_prefix, ctx),
            Item::Use(u) => {
                let (line, _) = span_lines(u.span(), ctx.line_index);
                let reexport = is_public_vis(&u.vis);
                let mut prefix = Vec::new();
                let first = ctx.uses.len();
                expand_use_tree(
                    &u.tree,
                    &mut prefix,
                    scope_mod,
                    u.leading_colon.is_some(),
                    reexport,
                    line,
                    &mut ctx.uses,
                );
                if is_test_only(&u.attrs) {
                    ctx.uses[first..].iter_mut().for_each(|raw| raw.test = true);
                }
            }
            _ => {}
        }
    }
}

fn extract_fn(f: &ItemFn, name_prefix: &[String], ctx: &mut ExtractCtx) {
    let (start_line, end_line) = span_lines(f.span(), ctx.line_index);
    let vis = format_vis(&f.vis);
    let name = qualify_name(name_prefix, &f.sig.ident.to_string());
    let fallback = format_with_vis(&vis, &format!("fn {}", f.sig.ident));
    let signature = slice_before_block(
        ctx.source,
        ctx.line_index,
        f.vis.span(),
        f.sig.span(),
        f.block.brace_token.span.open(),
        &fallback,
    );
    ctx.record_item(
        ItemEntry {
            kind: ItemKind::Fn,
            name,
            visibility: vis,
            signature,
            doc: extract_outer_doc(&f.attrs),
            start_line,
            end_line,
        },
        is_public_vis(&f.vis),
    );
}

fn extract_struct(s: &ItemStruct, name_prefix: &[String], ctx: &mut ExtractCtx) {
    let (start_line, end_line) = span_lines(s.span(), ctx.line_index);
    let vis = format_vis(&s.vis);
    let name = qualify_name(name_prefix, &s.ident.to_string());
    let fallback = format_with_vis(&vis, &format!("struct {}", s.ident));
    let signature = match &s.fields {
        Fields::Named(fields) => slice_before_block(
            ctx.source,
            ctx.line_index,
            s.vis.span(),
            s.struct_token.span(),
            fields.brace_token.span.open(),
            &fallback,
        ),
        _ => slice_signature(ctx.source, ctx.line_index, s.span(), &fallback),
    };
    ctx.record_item(
        ItemEntry {
            kind: ItemKind::Struct,
            name,
            visibility: vis,
            signature,
            doc: extract_outer_doc(&s.attrs),
            start_line,
            end_line,
        },
        is_public_vis(&s.vis),
    );
}

fn extract_enum(e: &ItemEnum, name_prefix: &[String], ctx: &mut ExtractCtx) {
    let (start_line, end_line) = span_lines(e.span(), ctx.line_index);
    let vis = format_vis(&e.vis);
    let name = qualify_name(name_prefix, &e.ident.to_string());
    let fallback = format_with_vis(&vis, &format!("enum {}", e.ident));
    let signature = slice_before_block(
        ctx.source,
        ctx.line_index,
        e.vis.span(),
        e.enum_token.span(),
        e.brace_token.span.open(),
        &fallback,
    );
    ctx.record_item(
        ItemEntry {
            kind: ItemKind::Enum,
            name,
            visibility: vis,
            signature,
            doc: extract_outer_doc(&e.attrs),
            start_line,
            end_line,
        },
        is_public_vis(&e.vis),
    );
}

fn extract_trait(t: &ItemTrait, name_prefix: &[String], ctx: &mut ExtractCtx) {
    let (start_line, end_line) = span_lines(t.span(), ctx.line_index);
    let vis = format_vis(&t.vis);
    let name = qualify_name(name_prefix, &t.ident.to_string());
    let fallback = format_with_vis(&vis, &format!("trait {}", t.ident));
    let signature = slice_before_block(
        ctx.source,
        ctx.line_index,
        t.vis.span(),
        t.trait_token.span(),
        t.brace_token.span.open(),
        &fallback,
    );
    ctx.record_item(
        ItemEntry {
            kind: ItemKind::Trait,
            name,
            visibility: vis,
            signature,
            doc: extract_outer_doc(&t.attrs),
            start_line,
            end_line,
        },
        is_public_vis(&t.vis),
    );
}

fn extract_impl(i: &ItemImpl, name_prefix: &[String], ctx: &mut ExtractCtx) {
    let (start_line, end_line) = span_lines(i.span(), ctx.line_index);
    let self_ty = compact_type_name(ctx.source, ctx.line_index, i.self_ty.span());
    let trait_name = i
        .trait_
        .as_ref()
        .map(|(_, path, _)| compact_type_name(ctx.source, ctx.line_index, path.span()));
    let short_name = match &trait_name {
        Some(tr) => format!("{tr} for {self_ty}"),
        None => self_ty.clone(),
    };
    let name = qualify_name(name_prefix, &short_name);
    let fallback = format!("impl {short_name}");
    let signature = slice_before_block(
        ctx.source,
        ctx.line_index,
        i.impl_token.span(),
        i.impl_token.span(),
        i.brace_token.span.open(),
        &fallback,
    );

    let has_pub_item = i.items.iter().any(|member| match member {
        ImplItem::Fn(m) => is_public_vis(&m.vis),
        ImplItem::Const(c) => is_public_vis(&c.vis),
        ImplItem::Type(t) => is_public_vis(&t.vis),
        _ => false,
    });
    let is_public_impl = trait_name.is_some() || has_pub_item;

    ctx.record_item(
        ItemEntry {
            kind: ItemKind::Impl,
            name,
            visibility: String::new(),
            signature,
            doc: extract_outer_doc(&i.attrs),
            start_line,
            end_line,
        },
        is_public_impl,
    );

    let mut method_prefix = name_prefix.to_vec();
    method_prefix.push(self_ty);

    for member in &i.items {
        match member {
            ImplItem::Fn(m) => {
                let (ms, me) = span_lines(m.span(), ctx.line_index);
                let vis = format_vis(&m.vis);
                let mname = qualify_name(&method_prefix, &m.sig.ident.to_string());
                let mfallback = format_with_vis(&vis, &format!("fn {}", m.sig.ident));
                let msig = slice_before_block(
                    ctx.source,
                    ctx.line_index,
                    m.vis.span(),
                    m.sig.span(),
                    m.block.brace_token.span.open(),
                    &mfallback,
                );
                ctx.record_item(
                    ItemEntry {
                        kind: ItemKind::Fn,
                        name: mname,
                        visibility: vis,
                        signature: msig,
                        doc: extract_outer_doc(&m.attrs),
                        start_line: ms,
                        end_line: me,
                    },
                    is_public_vis(&m.vis),
                );
            }
            ImplItem::Const(c) => {
                let (cs, ce) = span_lines(c.span(), ctx.line_index);
                let vis = format_vis(&c.vis);
                let cname = qualify_name(&method_prefix, &c.ident.to_string());
                let csig = slice_signature(
                    ctx.source,
                    ctx.line_index,
                    c.span(),
                    &format!("{vis} const {}", c.ident),
                );
                ctx.record_item(
                    ItemEntry {
                        kind: ItemKind::Const,
                        name: cname,
                        visibility: vis,
                        signature: csig,
                        doc: extract_outer_doc(&c.attrs),
                        start_line: cs,
                        end_line: ce,
                    },
                    is_public_vis(&c.vis),
                );
            }
            ImplItem::Type(t) => {
                let (ts, te) = span_lines(t.span(), ctx.line_index);
                let vis = format_vis(&t.vis);
                let tname = qualify_name(&method_prefix, &t.ident.to_string());
                let tsig = slice_signature(
                    ctx.source,
                    ctx.line_index,
                    t.span(),
                    &format!("{vis} type {}", t.ident),
                );
                ctx.record_item(
                    ItemEntry {
                        kind: ItemKind::Type,
                        name: tname,
                        visibility: vis,
                        signature: tsig,
                        doc: extract_outer_doc(&t.attrs),
                        start_line: ts,
                        end_line: te,
                    },
                    is_public_vis(&t.vis),
                );
            }
            _ => {}
        }
    }
}

fn extract_mod(m: &ItemMod, scope_mod: &[String], name_prefix: &[String], ctx: &mut ExtractCtx) {
    let (start_line, end_line) = span_lines(m.span(), ctx.line_index);
    let vis = format_vis(&m.vis);
    let ident = m.ident.to_string();
    let name = qualify_name(name_prefix, &ident);
    let signature = format_with_vis(&vis, &format!("mod {ident}"));
    ctx.record_item(
        ItemEntry {
            kind: ItemKind::Mod,
            name,
            visibility: vis,
            signature,
            doc: extract_outer_doc(&m.attrs),
            start_line,
            end_line,
        },
        is_public_vis(&m.vis),
    );

    if let Some((_, inline_items)) = &m.content {
        let mut child_scope = scope_mod.to_vec();
        child_scope.push(ident.clone());
        let mut child_prefix = name_prefix.to_vec();
        child_prefix.push(ident);
        let first = ctx.uses.len();
        extract_items(inline_items, &child_scope, &child_prefix, ctx);
        if is_test_only(&m.attrs) {
            ctx.uses[first..].iter_mut().for_each(|raw| raw.test = true);
        }
    }
}

fn extract_macro(m: &ItemMacro, name_prefix: &[String], ctx: &mut ExtractCtx) {
    let Some(ident) = &m.ident else {
        return;
    };
    let (start_line, end_line) = span_lines(m.span(), ctx.line_index);
    let exported = m.attrs.iter().any(|a| a.path().is_ident("macro_export"));
    let vis = if exported { "pub" } else { "" }.to_owned();
    let name = qualify_name(name_prefix, &ident.to_string());
    let signature = format!("macro_rules! {ident}");
    ctx.record_item(
        ItemEntry {
            kind: ItemKind::Macro,
            name,
            visibility: vis,
            signature,
            doc: extract_outer_doc(&m.attrs),
            start_line,
            end_line,
        },
        exported,
    );
}

fn expand_use_tree(
    tree: &UseTree,
    prefix: &mut Vec<String>,
    scope_mod: &[String],
    leading_colon: bool,
    reexport: bool,
    line: usize,
    out: &mut Vec<RawUse>,
) {
    match tree {
        UseTree::Path(p) => {
            prefix.push(p.ident.to_string());
            expand_use_tree(
                &p.tree,
                prefix,
                scope_mod,
                leading_colon,
                reexport,
                line,
                out,
            );
            prefix.pop();
        }
        UseTree::Name(n) => {
            let ident = n.ident.to_string();
            let mut segments = prefix.clone();
            if ident != "self" || segments.is_empty() {
                segments.push(ident);
            }
            out.push(RawUse {
                scope_mod: scope_mod.to_vec(),
                leading_colon,
                segments,
                reexport,
                alias: None,
                glob: false,
                line,
                test: false,
            });
        }
        UseTree::Rename(r) => {
            let ident = r.ident.to_string();
            let mut segments = prefix.clone();
            if ident != "self" || segments.is_empty() {
                segments.push(ident);
            }
            out.push(RawUse {
                scope_mod: scope_mod.to_vec(),
                leading_colon,
                segments,
                reexport,
                alias: Some(r.rename.to_string()),
                glob: false,
                line,
                test: false,
            });
        }
        UseTree::Glob(_) => {
            out.push(RawUse {
                scope_mod: scope_mod.to_vec(),
                leading_colon,
                segments: prefix.clone(),
                reexport,
                alias: None,
                glob: true,
                line,
                test: false,
            });
        }
        UseTree::Group(g) => {
            for item in &g.items {
                expand_use_tree(item, prefix, scope_mod, leading_colon, reexport, line, out);
            }
        }
    }
}

fn format_use_path(leading_colon: bool, segments: &[String], glob: bool) -> String {
    let mut out = String::new();
    if leading_colon {
        out.push_str("::");
    }
    out.push_str(&segments.join("::"));
    if glob {
        if !segments.is_empty() {
            out.push_str("::");
        }
        out.push('*');
    }
    out
}

/// Fallback line scanner used when `syn::parse_file` fails on a Rust file.
fn fallback_scan_rust(
    source: &str,
    scope_mod: &[String],
    need_outline: bool,
) -> (Vec<ItemEntry>, Vec<OutlineEntry>, Vec<RawUse>) {
    let mut defines = Vec::new();
    let mut outline = Vec::new();
    let mut uses = Vec::new();
    let mut pending_doc: Option<String> = None;

    for (idx, raw) in source.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if let Some(doc) = trimmed.strip_prefix("///") {
            let doc = doc.trim();
            if pending_doc.is_none() && !doc.is_empty() {
                pending_doc = Some(doc.to_owned());
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("#[") {
            continue;
        }

        if let Some(rest) = trimmed
            .strip_prefix("pub use ")
            .or_else(|| trimmed.strip_prefix("use "))
        {
            let reexport = trimmed.starts_with("pub use ");
            let body = rest.trim_end_matches(';').trim();
            if !body.contains('{') && !body.is_empty() {
                let leading_colon = body.starts_with("::");
                let body = body.trim_start_matches("::");
                let (path_part, alias) = match body.split_once(" as ") {
                    Some((p, a)) => (p.trim(), Some(a.trim().to_owned())),
                    None => (body, None),
                };
                let glob = path_part.ends_with("::*") || path_part == "*";
                let segments: Vec<String> = path_part
                    .trim_end_matches("::*")
                    .split("::")
                    .filter(|s| !s.is_empty() && *s != "*")
                    .map(str::to_owned)
                    .collect();
                if !segments.is_empty() {
                    uses.push(RawUse {
                        scope_mod: scope_mod.to_vec(),
                        leading_colon,
                        segments,
                        reexport,
                        alias,
                        glob,
                        line: line_no,
                        test: false,
                    });
                }
            }
            pending_doc = None;
            continue;
        }

        let item = parse_fallback_item_line(trimmed, line_no, pending_doc.take());
        if let Some((entry, is_public)) = item {
            if need_outline {
                outline.push(OutlineEntry {
                    kind: entry.kind,
                    name: entry.name.clone(),
                    visibility: entry.visibility.clone(),
                    signature: entry.signature.clone(),
                    doc: entry.doc.clone(),
                    start_line: entry.start_line,
                    end_line: entry.end_line,
                });
            }
            if is_public {
                defines.push(entry);
            }
        }
    }

    (defines, outline, uses)
}

fn parse_fallback_item_line(
    trimmed: &str,
    line_no: usize,
    doc: Option<String>,
) -> Option<(ItemEntry, bool)> {
    let (vis, is_public, rest) = if let Some(rest) = trimmed.strip_prefix("pub ") {
        ("pub", true, rest.trim_start())
    } else if trimmed.starts_with("pub(")
        && let Some(end) = trimmed.find(')')
    {
        (&trimmed[..=end], false, trimmed[end + 1..].trim_start())
    } else {
        ("", false, trimmed)
    };

    let rest = rest
        .strip_prefix("async ")
        .or_else(|| rest.strip_prefix("unsafe "))
        .or_else(|| rest.strip_prefix("const "))
        .unwrap_or(rest);

    let (kind, after) = if let Some(r) = rest.strip_prefix("fn ") {
        (ItemKind::Fn, r)
    } else if let Some(r) = rest.strip_prefix("struct ") {
        (ItemKind::Struct, r)
    } else if let Some(r) = rest.strip_prefix("enum ") {
        (ItemKind::Enum, r)
    } else if let Some(r) = rest.strip_prefix("trait ") {
        (ItemKind::Trait, r)
    } else if let Some(r) = rest.strip_prefix("type ") {
        (ItemKind::Type, r)
    } else if let Some(r) = rest.strip_prefix("const ") {
        (ItemKind::Const, r)
    } else if let Some(r) = rest.strip_prefix("static ") {
        (ItemKind::Static, r)
    } else if let Some(r) = rest.strip_prefix("mod ") {
        (ItemKind::Mod, r)
    } else if let Some(r) = rest.strip_prefix("union ") {
        (ItemKind::Union, r)
    } else {
        let r = rest.strip_prefix("impl ")?;
        (ItemKind::Impl, r)
    };

    let name: String = if kind == ItemKind::Impl {
        after.split('{').next().unwrap_or(after).trim().to_owned()
    } else {
        after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect()
    };
    if name.is_empty() {
        return None;
    }
    let signature = trimmed
        .split('{')
        .next()
        .unwrap_or(trimmed)
        .trim_end_matches(';')
        .trim()
        .to_owned();
    let is_pub = is_public || kind == ItemKind::Impl;
    Some((
        ItemEntry {
            kind,
            name,
            visibility: vis.to_owned(),
            signature,
            doc,
            start_line: line_no,
            end_line: line_no,
        },
        is_pub,
    ))
}

// ---------------------------------------------------------------------------
// Span, line-index and signature helpers
// ---------------------------------------------------------------------------

struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    fn new(source: &str) -> Self {
        let mut starts = vec![0];
        for (idx, b) in source.bytes().enumerate() {
            if b == b'\n' {
                starts.push(idx + 1);
            }
        }
        Self { starts }
    }

    fn byte_offset(&self, source: &str, lc: proc_macro2::LineColumn) -> Option<usize> {
        let line_idx = lc.line.checked_sub(1)?;
        let line_start = *self.starts.get(line_idx)?;
        let line_end = self
            .starts
            .get(line_idx + 1)
            .copied()
            .unwrap_or(source.len());
        let line = &source[line_start..line_end];
        let mut chars = line.char_indices();
        for _ in 0..lc.column {
            chars.next()?;
        }
        let col_bytes = chars.next().map_or(line.len(), |(idx, _)| idx);
        Some(line_start + col_bytes)
    }

    fn span_range(&self, source: &str, span: proc_macro2::Span) -> Option<std::ops::Range<usize>> {
        let start = self.byte_offset(source, span.start())?;
        let end = self.byte_offset(source, span.end())?;
        (start <= end && end <= source.len()).then_some(start..end)
    }
}

fn span_lines(span: proc_macro2::Span, _index: &LineIndex) -> (usize, usize) {
    let start = span.start().line.max(1);
    let end = span.end().line.max(start);
    (start, end)
}

fn slice_before_block(
    source: &str,
    index: &LineIndex,
    vis: proc_macro2::Span,
    kw: proc_macro2::Span,
    open_brace: proc_macro2::Span,
    fallback: &str,
) -> String {
    let start = index
        .span_range(source, vis)
        .filter(|r| !r.is_empty())
        .map(|r| r.start)
        .or_else(|| index.span_range(source, kw).map(|r| r.start));
    let end = index.span_range(source, open_brace).map(|r| r.start);
    if let (Some(start), Some(end)) = (start, end)
        && start < end
    {
        let collapsed = collapse_ws(&source[start..end]);
        if !collapsed.is_empty() {
            return collapsed;
        }
    }
    fallback.to_owned()
}

fn slice_signature(
    source: &str,
    index: &LineIndex,
    span: proc_macro2::Span,
    fallback: &str,
) -> String {
    if let Some(range) = index.span_range(source, span)
        && range.start < range.end
    {
        let raw = &source[range];
        let trimmed = strip_leading_attrs_and_docs(raw);
        let head = trimmed.split('{').next().unwrap_or(trimmed);
        let head = head.trim_end_matches(';').trim();
        let collapsed = collapse_ws(head);
        if !collapsed.is_empty() {
            return collapsed;
        }
    }
    fallback.trim().to_owned()
}

fn strip_leading_attrs_and_docs(raw: &str) -> &str {
    let mut rest = raw;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("///") {
            rest = after.split_once('\n').map_or("", |(_, tail)| tail);
        } else if let Some(after) = rest.strip_prefix("//") {
            rest = after.split_once('\n').map_or("", |(_, tail)| tail);
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = after.split_once("*/").map_or("", |(_, tail)| tail);
        } else if rest.starts_with("#[") {
            if let Some(close) = find_matching_bracket(rest) {
                rest = &rest[close + 1..];
            } else {
                break;
            }
        } else {
            break;
        }
    }
    rest
}

fn find_matching_bracket(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;
    for (idx, ch) in text.char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '[' => depth += 1,
            ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn compact_type_name(source: &str, index: &LineIndex, span: proc_macro2::Span) -> String {
    if let Some(range) = index.span_range(source, span)
        && range.start < range.end
    {
        return collapse_ws(&source[range]);
    }
    "Self".to_owned()
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_public_vis(vis: &Visibility) -> bool {
    matches!(vis, Visibility::Public(_))
}

fn format_vis(vis: &Visibility) -> String {
    match vis {
        Visibility::Public(_) => "pub".to_owned(),
        Visibility::Restricted(r) => {
            let path: Vec<String> = r
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            let inner = path.join("::");
            if r.in_token.is_some() {
                format!("pub(in {inner})")
            } else {
                format!("pub({inner})")
            }
        }
        Visibility::Inherited => String::new(),
    }
}

fn format_with_vis(vis: &str, body: &str) -> String {
    if vis.is_empty() {
        body.to_owned()
    } else {
        format!("{vis} {body}")
    }
}

fn qualify_name(prefix: &[String], name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{}::{name}", prefix.join("::"))
    }
}

/// Extracts the first non-empty line of outer `///` or `#[doc = "..."]` attributes.
fn extract_outer_doc(attrs: &[Attribute]) -> Option<String> {
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if let Meta::NameValue(nv) = &attr.meta
            && let Expr::Lit(ExprLit {
                lit: Lit::Str(lit), ..
            }) = &nv.value
        {
            for line in lit.value().lines() {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Modules (folders with inventoried files + crates)
// ---------------------------------------------------------------------------

fn build_modules(files: &[FileEntry], crates: &[CrateEntry]) -> Vec<ModuleEntry> {
    let crate_dirs: HashMap<&str, &CrateEntry> =
        crates.iter().map(|c| (c.path.as_str(), c)).collect();

    let mut folder_files: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in files {
        let dir = parent_rel(&file.path);
        folder_files.entry(dir).or_default().push(file.path.clone());
    }
    for krate in crates {
        folder_files.entry(krate.path.clone()).or_default();
    }

    // Ensure intermediate folders between a crate root and its nested file folders exist so
    // `submodules` forms an unbroken tree.
    let existing_folders: Vec<String> = folder_files.keys().cloned().collect();
    for folder in existing_folders {
        let mut current = folder;
        loop {
            let parent = parent_rel(&current);
            if parent.is_empty() || folder_files.contains_key(&parent) {
                break;
            }
            if owning_crate_name(&parent, crates).is_some() {
                folder_files.entry(parent.clone()).or_default();
                current = parent;
            } else {
                break;
            }
        }
    }

    let all_folders: BTreeSet<String> = folder_files.keys().cloned().collect();
    let mut modules = Vec::with_capacity(folder_files.len());

    for (folder, mut dir_files) in folder_files {
        dir_files.sort();
        let is_crate = crate_dirs.contains_key(folder.as_str());
        let owner = crates
            .iter()
            .filter(|c| {
                c.path.is_empty() || folder == c.path || folder.starts_with(&format!("{}/", c.path))
            })
            .max_by_key(|c| c.path.len());
        let crate_name = owner.map(|c| c.name.clone());
        let title = module_title(&folder, owner);

        let submodules: Vec<String> = all_folders
            .iter()
            .filter(|candidate| *candidate != &folder && parent_rel(candidate) == folder)
            .cloned()
            .collect();

        modules.push(ModuleEntry {
            path: folder,
            crate_name,
            is_crate,
            title,
            files: dir_files,
            submodules,
        });
    }

    modules
}

fn module_title(folder: &str, owner: Option<&CrateEntry>) -> String {
    let Some(krate) = owner else {
        if folder.is_empty() {
            return "root".to_owned();
        }
        return folder.split('/').collect::<Vec<_>>().join(" › ");
    };

    if folder == krate.path {
        return krate.name.clone();
    }

    let rel = if krate.path.is_empty() {
        folder
    } else {
        folder
            .strip_prefix(&format!("{}/", krate.path))
            .unwrap_or(folder)
    };
    let rel = rel.strip_prefix("src/").unwrap_or(rel);
    let mut parts = vec![krate.name.as_str()];
    parts.extend(rel.split('/').filter(|s| !s.is_empty()));
    parts.join(" › ")
}

// ---------------------------------------------------------------------------
// Settings (`profiles/standard.toml` and `ROOM_DEFAULTS`)
// ---------------------------------------------------------------------------

fn collect_settings(workspace: &Path) -> Vec<SettingTable> {
    let mut tables = Vec::new();

    for candidate in [
        "crates/roomia-core/profiles/standard.toml",
        "profiles/standard.toml",
    ] {
        let full = workspace.join(candidate);
        if let Ok(text) = fs::read_to_string(&full) {
            tables.extend(parse_toml_settings(
                &text,
                "profiles/standard.toml",
                candidate,
            ));
            break;
        }
    }

    for candidate in ["crates/roomia-core/src/roles.rs", "src/roles.rs"] {
        let full = workspace.join(candidate);
        if let Ok(text) = fs::read_to_string(&full)
            && let Some(defaults) = extract_string_const(&text, "ROOM_DEFAULTS")
        {
            tables.extend(parse_toml_settings(&defaults, "room.toml", candidate));
            break;
        }
    }

    tables
}

/// Extracts the value of a `const NAME: &str = ...;` string literal from Rust source via `syn`.
fn extract_string_const(source: &str, const_name: &str) -> Option<String> {
    let ast = syn::parse_file(source).ok()?;
    for item in ast.items {
        if let Item::Const(c) = item
            && c.ident == const_name
            && let Expr::Lit(ExprLit {
                lit: Lit::Str(lit), ..
            }) = *c.expr
        {
            return Some(lit.value());
        }
    }
    None
}

/// Parses active and commented-out TOML tables and keys along with their preceding or inline
/// `#` explanation comments.
fn parse_toml_settings(text: &str, file_label: &str, source: &str) -> Vec<SettingTable> {
    let mut tables: BTreeMap<String, Vec<SettingKey>> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut current_table = String::new();
    let mut pending_comments: Vec<String> = Vec::new();

    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            pending_comments.clear();
            continue;
        }

        if let Some(table_name) = parse_table_header(trimmed) {
            current_table = table_name;
            if !tables.contains_key(&current_table) {
                tables.insert(current_table.clone(), Vec::new());
                order.push(current_table.clone());
            }
            pending_comments.clear();
            continue;
        }

        if let Some(comment_body) = trimmed.strip_prefix('#') {
            let body = comment_body.trim();
            if let Some(table_name) = parse_table_header(body) {
                current_table = table_name;
                if !tables.contains_key(&current_table) {
                    tables.insert(current_table.clone(), Vec::new());
                    order.push(current_table.clone());
                }
                pending_comments.clear();
                continue;
            }
            if let Some((key, val, inline)) = parse_key_value_line(body, true) {
                let description = merge_comment(&pending_comments, inline);
                pending_comments.clear();
                if !tables.contains_key(&current_table) {
                    tables.insert(current_table.clone(), Vec::new());
                    order.push(current_table.clone());
                }
                tables.get_mut(&current_table).unwrap().push(SettingKey {
                    name: key,
                    default_value: val,
                    description,
                    commented: true,
                });
                continue;
            }
            if body.is_empty() {
                pending_comments.clear();
            } else {
                pending_comments.push(body.to_owned());
            }
            continue;
        }

        if let Some((key, val, inline)) = parse_key_value_line(trimmed, false) {
            let description = merge_comment(&pending_comments, inline);
            pending_comments.clear();
            if !tables.contains_key(&current_table) {
                tables.insert(current_table.clone(), Vec::new());
                order.push(current_table.clone());
            }
            tables.get_mut(&current_table).unwrap().push(SettingKey {
                name: key,
                default_value: val,
                description,
                commented: false,
            });
        } else {
            pending_comments.clear();
        }
    }

    order
        .into_iter()
        .filter_map(|table| {
            let keys = tables.remove(&table)?;
            (!keys.is_empty()).then_some(SettingTable {
                file: file_label.to_owned(),
                table,
                source: source.to_owned(),
                keys,
            })
        })
        .collect()
}

fn parse_table_header(line: &str) -> Option<String> {
    if !line.starts_with('[') || line.starts_with("[[") {
        return None;
    }
    let close = line.find(']')?;
    let name = line[1..close].trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return None;
    }
    let after = line[close + 1..].trim();
    if after.is_empty() || after.starts_with('#') {
        Some(name.to_owned())
    } else {
        None
    }
}

fn parse_key_value_line(
    line: &str,
    from_comment: bool,
) -> Option<(String, String, Option<String>)> {
    let (lhs, rhs) = line.split_once('=')?;
    let key = lhs.trim();
    if key.is_empty() {
        return None;
    }
    let valid_bare = key
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        && key.chars().next().is_some_and(|c| c.is_ascii_lowercase());
    let valid_quoted = key.starts_with('"') && key.ends_with('"') && key.len() >= 2;
    if !valid_bare && !valid_quoted {
        return None;
    }
    if from_comment && !lhs.ends_with(' ') && !rhs.starts_with(' ') {
        return None;
    }

    let (val_raw, inline) = split_inline_comment(rhs.trim());
    if val_raw.is_empty() {
        return None;
    }
    if from_comment && !looks_like_toml_value(val_raw) {
        return None;
    }
    let clean_key = key.trim_matches('"').to_owned();
    Some((clean_key, val_raw.to_owned(), inline))
}

fn split_inline_comment(rhs: &str) -> (&str, Option<String>) {
    let mut in_string = false;
    let mut escape = false;
    for (idx, ch) in rhs.char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '#' => {
                let val = rhs[..idx].trim();
                let comment = rhs[idx + 1..].trim();
                let note = (!comment.is_empty()).then(|| comment.to_owned());
                return (val, note);
            }
            _ => {}
        }
    }
    (rhs.trim(), None)
}

fn looks_like_toml_value(val: &str) -> bool {
    val == "true"
        || val == "false"
        || val.starts_with('"')
        || val.starts_with('\'')
        || val.starts_with('[')
        || val.starts_with('{')
        || val
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '_' | '.' | '-'))
            && val.chars().any(|c| c.is_ascii_digit())
}

fn merge_comment(preceding: &[String], inline: Option<String>) -> Option<String> {
    if !preceding.is_empty() {
        Some(preceding.join(" "))
    } else {
        inline
    }
}

// ---------------------------------------------------------------------------
// Screens (`app/roomia-app/src/views/*.rs`, `Tab` labels, `*Dialog` structs)
// ---------------------------------------------------------------------------

fn collect_screens(
    workspace: &Path,
    parsed_files: &HashMap<String, std::result::Result<syn::File, String>>,
    rust_sources: &HashMap<String, String>,
) -> Vec<ScreenEntry> {
    let mut screens = Vec::new();
    let views_rel = if workspace.join("app/roomia-app/src/views").is_dir() {
        "app/roomia-app/src/views"
    } else if workspace.join("src/views").is_dir() {
        "src/views"
    } else {
        return screens;
    };

    let Ok(entries) = fs::read_dir(workspace.join(views_rel)) else {
        return screens;
    };
    let mut view_files: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            name.ends_with(".rs").then(|| format!("{views_rel}/{name}"))
        })
        .collect();
    view_files.sort();

    for rel in view_files {
        let stem = Path::new(&rel)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let owned_src;
        let src = if let Some(cached) = rust_sources.get(&rel) {
            cached.as_str()
        } else {
            owned_src = fs::read_to_string(workspace.join(&rel)).unwrap_or_default();
            owned_src.as_str()
        };

        if stem != "mod" {
            screens.push(ScreenEntry {
                name: humanize_snake(stem),
                kind: ScreenKind::View,
                source: rel.clone(),
                doc: extract_inner_doc(src),
            });
        }

        let owned_ast;
        let ast = match parsed_files.get(&rel) {
            Some(Ok(ast)) => Some(ast),
            Some(Err(_)) => None,
            None => {
                owned_ast = syn::parse_file(src).ok();
                owned_ast.as_ref()
            }
        };

        if let Some(ast) = ast {
            extract_screen_items(ast, &rel, &mut screens);
        }
    }

    screens
}

fn extract_screen_items(ast: &syn::File, rel: &str, screens: &mut Vec<ScreenEntry>) {
    let mut tab_variants: Vec<String> = Vec::new();
    let mut tab_labels: BTreeMap<String, String> = BTreeMap::new();

    for item in &ast.items {
        match item {
            Item::Enum(e) if e.ident == "Tab" => {
                for variant in &e.variants {
                    tab_variants.push(variant.ident.to_string());
                }
            }
            Item::Impl(i) => {
                let is_tab_impl = matches!(
                    &*i.self_ty,
                    syn::Type::Path(tp) if tp.path.segments.last().is_some_and(|s| s.ident == "Tab")
                );
                if is_tab_impl {
                    for member in &i.items {
                        if let ImplItem::Fn(m) = member
                            && m.sig.ident == "label"
                        {
                            extract_match_str_arms(&m.block.stmts, &mut tab_labels);
                        }
                    }
                }
            }
            Item::Struct(s) if s.ident.to_string().ends_with("Dialog") => {
                let ident = s.ident.to_string();
                screens.push(ScreenEntry {
                    name: humanize_camel(&ident),
                    kind: ScreenKind::Dialog,
                    source: format!("{rel}#{ident}"),
                    doc: extract_outer_doc(&s.attrs),
                });
            }
            Item::Enum(e) if e.ident.to_string().ends_with("Dialog") => {
                let ident = e.ident.to_string();
                screens.push(ScreenEntry {
                    name: humanize_camel(&ident),
                    kind: ScreenKind::Dialog,
                    source: format!("{rel}#{ident}"),
                    doc: extract_outer_doc(&e.attrs),
                });
            }
            _ => {}
        }
    }

    for variant in tab_variants {
        let label = tab_labels
            .get(&variant)
            .cloned()
            .unwrap_or_else(|| variant.clone());
        screens.push(ScreenEntry {
            name: format!("{label} tab"),
            kind: ScreenKind::Tab,
            source: format!("{rel}#Tab::{variant}"),
            doc: None,
        });
    }
}

fn extract_match_str_arms(stmts: &[syn::Stmt], out: &mut BTreeMap<String, String>) {
    for stmt in stmts {
        let expr = match stmt {
            syn::Stmt::Expr(e, _) => Some(e),
            _ => None,
        };
        if let Some(Expr::Match(m)) = expr {
            for arm in &m.arms {
                if let Some(variant) = pat_variant_name(&arm.pat)
                    && let Expr::Lit(ExprLit {
                        lit: Lit::Str(lit), ..
                    }) = &*arm.body
                {
                    out.insert(variant, lit.value());
                }
            }
        }
    }
}

fn pat_variant_name(pat: &syn::Pat) -> Option<String> {
    match pat {
        syn::Pat::Path(p) => p.path.segments.last().map(|s| s.ident.to_string()),
        syn::Pat::TupleStruct(p) => p.path.segments.last().map(|s| s.ident.to_string()),
        syn::Pat::Struct(p) => p.path.segments.last().map(|s| s.ident.to_string()),
        syn::Pat::Ident(i) => Some(i.ident.to_string()),
        _ => None,
    }
}

fn humanize_snake(stem: &str) -> String {
    let mut words = stem
        .split('_')
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if let Some(first) = words.first_mut() {
        let mut chars = first.chars();
        if let Some(c) = chars.next() {
            *first = c.to_uppercase().to_string() + chars.as_str();
        }
    }
    words.join(" ")
}

fn humanize_camel(ident: &str) -> String {
    let mut out = String::new();
    for (idx, ch) in ident.chars().enumerate() {
        if idx > 0 && ch.is_ascii_uppercase() {
            out.push(' ');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Programs (`adapters/*.rs`, `agents/*.md`) and room agents (`routing.toml`)
// ---------------------------------------------------------------------------

fn collect_programs_and_agents(
    workspace: &Path,
    room: Option<&Path>,
) -> (Vec<ProgramEntry>, Vec<AgentEntry>) {
    let adapters_rel = [
        "crates/roomia-core/src/adapters",
        "src/adapters",
        "adapters",
    ]
    .into_iter()
    .find(|p| workspace.join(p).is_dir());
    let cards_rel = ["crates/roomia-core/agents", "agents"]
        .into_iter()
        .find(|p| workspace.join(p).is_dir());

    let mut adapter_files: BTreeMap<String, String> = BTreeMap::new();
    if let Some(dir_rel) = adapters_rel
        && let Ok(entries) = fs::read_dir(workspace.join(dir_rel))
    {
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if let Some(stem) = name.strip_suffix(".rs")
                && stem != "mod"
            {
                adapter_files.insert(stem.to_owned(), format!("{dir_rel}/{name}"));
            }
        }
    }

    let mut cards: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    if let Some(dir_rel) = cards_rel
        && let Ok(entries) = fs::read_dir(workspace.join(dir_rel))
    {
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if let Some(stem) = name.strip_suffix(".md") {
                let rel = format!("{dir_rel}/{name}");
                let summary = fs::read_to_string(workspace.join(&rel))
                    .ok()
                    .and_then(|text| extract_card_summary(&text));
                cards.insert(stem.to_owned(), (rel, summary));
            }
        }
    }

    let mut program_names: BTreeSet<String> = adapter_files.keys().cloned().collect();
    for name in cards.keys() {
        if name != "leader" {
            program_names.insert(name.clone());
        }
    }

    let programs: Vec<ProgramEntry> = program_names
        .into_iter()
        .map(|name| {
            let adapter_source = adapter_files.get(&name).cloned();
            let (card_path, summary) = cards
                .get(&name)
                .map(|(p, s)| (Some(p.clone()), s.clone()))
                .unwrap_or((None, None));
            ProgramEntry {
                name,
                adapter_source,
                card_path,
                summary,
            }
        })
        .collect();

    let mut agents = Vec::new();
    if let Some(room_dir) = room
        && let Ok(text) = fs::read_to_string(room_dir.join("routing.toml"))
        && let Ok(value) = toml::from_str::<toml::Value>(&text)
        && let Some(root) = value.as_table()
    {
        for (id, entry) in root {
            let Some(table) = entry.as_table() else {
                continue;
            };
            let adapter = table
                .get("adapter")
                .and_then(|v| v.as_str())
                .unwrap_or(id.as_str())
                .to_owned();
            let model = table
                .get("model")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            let label = table
                .get("label")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            let card_path = cards.get(&adapter).map(|(p, _)| p.clone());
            agents.push(AgentEntry {
                id: id.clone(),
                adapter,
                model,
                label,
                card_path,
            });
        }
    }

    (programs, agents)
}

fn extract_card_summary(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("summary:") {
            let summary = rest.trim();
            if !summary.is_empty() {
                return Some(summary.to_owned());
            }
        }
    }
    None
}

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
mod tests {
    use super::*;
    use std::fmt::Write as _;

    fn fixture_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/vault/fixtures/inventory")
    }

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root above roomia-core")
            .to_path_buf()
    }

    fn has_edge(inv: &Inventory, from: &str, to: &str, reexport: Option<bool>) -> bool {
        inv.edges
            .iter()
            .any(|e| e.from == from && e.to == to && reexport.is_none_or(|flag| e.reexport == flag))
    }

    #[test]
    fn fixture_crate_resolves_grouped_pub_use_super_and_path_edges() {
        let inv = collect(&fixture_root(), &Options::default()).expect("collect fixture");

        assert_eq!(inv.parse_failures, Vec::new());
        assert_eq!(inv.crates.len(), 1);
        assert_eq!(inv.crates[0].name, "sample-crate");
        assert_eq!(inv.crates[0].ident, "sample_crate");
        assert_eq!(inv.crates[0].lib_root.as_deref(), Some("src/lib.rs"));

        // Grouped `pub use alpha::{AlphaItem, alpha_fn};` in lib.rs -> src/alpha.rs
        assert!(has_edge(&inv, "src/lib.rs", "src/alpha.rs", Some(true)));
        // Renamed `pub use alt::AltThing as RenamedAlt;` through `#[path = "custom/alt.rs"]`
        assert!(has_edge(
            &inv,
            "src/lib.rs",
            "src/custom/alt.rs",
            Some(true)
        ));
        let lib_file = inv.files.iter().find(|f| f.path == "src/lib.rs").unwrap();
        assert!(
            lib_file
                .reexported_from
                .iter()
                .any(|r| r.source_file == "src/custom/alt.rs"
                    && r.alias.as_deref() == Some("RenamedAlt"))
        );
        assert!(
            lib_file
                .reexported_from
                .iter()
                .any(|r| r.source_file == "src/alpha.rs")
        );

        // Nested grouped `use crate::{alpha::{AlphaItem, AlphaKind}, alt::AltThing};` in beta/mod.rs
        assert!(has_edge(
            &inv,
            "src/beta/mod.rs",
            "src/alpha.rs",
            Some(false)
        ));
        assert!(has_edge(
            &inv,
            "src/beta/mod.rs",
            "src/custom/alt.rs",
            Some(false)
        ));

        // `super::`, `super::super::`, and glob over `#[path]` in beta/child.rs
        assert!(has_edge(
            &inv,
            "src/beta/child.rs",
            "src/beta/mod.rs",
            Some(false)
        ));
        assert!(has_edge(
            &inv,
            "src/beta/child.rs",
            "src/alpha.rs",
            Some(false)
        ));
        assert!(has_edge(
            &inv,
            "src/beta/child.rs",
            "src/custom/alt.rs",
            Some(false)
        ));

        // Reverse `imported_by` populated on target files
        let alt_file = inv
            .files
            .iter()
            .find(|f| f.path == "src/custom/alt.rs")
            .unwrap();
        assert_eq!(alt_file.module_path.as_deref(), Some("sample_crate::alt"));
        assert!(
            alt_file
                .imported_by
                .iter()
                .any(|i| i.from_file == "src/lib.rs" && i.reexport)
        );
        assert!(
            alt_file
                .imported_by
                .iter()
                .any(|i| i.from_file == "src/beta/mod.rs")
        );
        assert!(
            alt_file
                .imported_by
                .iter()
                .any(|i| i.from_file == "src/beta/child.rs")
        );

        // `syn`-parsed public items (fn, struct, enum, trait, impl) and `//!` doc
        assert_eq!(
            lib_file.doc.as_deref(),
            Some("Sample fixture crate for vault inventory tests.")
        );
        assert!(
            lib_file
                .defines
                .iter()
                .any(|i| i.kind == ItemKind::Trait && i.name == "Runner")
        );
        assert!(
            lib_file
                .defines
                .iter()
                .any(|i| i.kind == ItemKind::Struct && i.name == "App")
        );
        assert!(
            lib_file
                .defines
                .iter()
                .any(|i| i.kind == ItemKind::Impl && i.name == "Runner for App")
        );
        assert!(
            lib_file
                .defines
                .iter()
                .any(|i| i.kind == ItemKind::Fn && i.name == "start")
        );

        let alpha = inv.files.iter().find(|f| f.path == "src/alpha.rs").unwrap();
        assert!(
            alpha
                .defines
                .iter()
                .any(|i| i.kind == ItemKind::Struct && i.name == "AlphaItem")
        );
        assert!(
            alpha
                .defines
                .iter()
                .any(|i| i.kind == ItemKind::Enum && i.name == "AlphaKind")
        );
        assert!(
            alpha
                .defines
                .iter()
                .any(|i| i.kind == ItemKind::Impl && i.name == "AlphaItem")
        );
        assert!(
            alpha
                .defines
                .iter()
                .any(|i| i.kind == ItemKind::Fn && i.name == "AlphaItem::id")
        );
        assert!(
            !alpha
                .defines
                .iter()
                .any(|i| i.name == "AlphaItem::internal")
        );

        // Small files get no outline
        assert!(lib_file.outline.is_empty());
        assert!(alpha.outline.is_empty());
    }

    #[test]
    fn large_file_gets_outline_with_line_numbers() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"big-crate\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();

        let mut big = String::from("//! Large module for outline testing.\n\n");
        big.push_str("/// Top struct.\npub struct Header {\n    pub count: usize,\n}\n\n");
        big.push_str("/// Impl on Header.\nimpl Header {\n    /// Builds a header.\n    pub fn new(count: usize) -> Self {\n        Self { count }\n    }\n}\n\n");
        // Pad to over 1,000 lines with helper functions.
        for i in 0..260 {
            let _ = writeln!(
                big,
                "/// Helper number {i}.\nfn helper_{i}(x: usize) -> usize {{\n    x + {i}\n}}\n"
            );
        }
        big.push_str("/// Tail function after line 1000.\npub fn tail_entry() {}\n");
        assert!(big.lines().count() > 1000);
        fs::write(dir.path().join("src/lib.rs"), &big).unwrap();

        let inv = collect(dir.path(), &Options::default()).expect("collect big crate");
        let lib = inv.files.iter().find(|f| f.path == "src/lib.rs").unwrap();
        assert!(lib.lines > 1000);
        assert!(!lib.outline.is_empty());

        let header = lib
            .outline
            .iter()
            .find(|o| o.kind == ItemKind::Struct && o.name == "Header")
            .expect("Header in outline");
        assert_eq!(header.doc.as_deref(), Some("Top struct."));
        assert!(header.start_line >= 3 && header.start_line <= 4);
        assert!(header.end_line >= header.start_line);
        assert!(header.signature.contains("pub struct Header"));

        let new_fn = lib
            .outline
            .iter()
            .find(|o| o.kind == ItemKind::Fn && o.name == "Header::new")
            .expect("Header::new in outline");
        assert_eq!(new_fn.doc.as_deref(), Some("Builds a header."));
        assert!(
            new_fn
                .signature
                .contains("pub fn new(count: usize) -> Self")
        );

        // Private helpers are included in the outline but not in `defines`.
        assert!(lib.outline.iter().any(|o| o.name == "helper_0"));
        assert!(!lib.defines.iter().any(|d| d.name == "helper_0"));

        let tail = lib
            .outline
            .iter()
            .find(|o| o.kind == ItemKind::Fn && o.name == "tail_entry")
            .expect("tail_entry in outline");
        assert!(tail.start_line > 1000);
        assert_eq!(tail.doc.as_deref(), Some("Tail function after line 1000."));
    }

    #[test]
    fn cross_crate_imports_and_syn_parse_failure_fallback() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("crates/core-lib/src")).unwrap();
        fs::create_dir_all(dir.path().join("crates/cli-app/src")).unwrap();

        fs::write(
            dir.path().join("crates/core-lib/Cargo.toml"),
            "[package]\nname = \"core-lib\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("crates/core-lib/src/lib.rs"),
            "pub mod engine;\npub mod broken;\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("crates/core-lib/src/engine.rs"),
            "pub struct Engine;\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("crates/core-lib/src/broken.rs"),
            "/// Fallback doc.\npub fn still_visible() {\n    let unclosed = (;\n",
        )
        .unwrap();

        fs::write(
            dir.path().join("crates/cli-app/Cargo.toml"),
            "[package]\nname = \"cli-app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("crates/cli-app/src/main.rs"),
            "use core_lib::engine::Engine;\nfn main() { let _ = Engine; }\n",
        )
        .unwrap();

        let inv = collect(dir.path(), &Options::default()).expect("collect multi-crate");
        assert!(has_edge(
            &inv,
            "crates/cli-app/src/main.rs",
            "crates/core-lib/src/engine.rs",
            Some(false)
        ));

        assert_eq!(inv.parse_failures.len(), 1);
        assert_eq!(inv.parse_failures[0].path, "crates/core-lib/src/broken.rs");
        let broken = inv
            .files
            .iter()
            .find(|f| f.path == "crates/core-lib/src/broken.rs")
            .unwrap();
        assert!(broken.syn_failed);
        assert!(
            broken
                .defines
                .iter()
                .any(|d| d.kind == ItemKind::Fn && d.name == "still_visible")
        );
    }

    #[test]
    fn settings_screens_programs_agents_and_ignores() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("profiles")).unwrap();
        fs::create_dir_all(dir.path().join("app/roomia-app/src/views")).unwrap();
        fs::create_dir_all(dir.path().join("adapters")).unwrap();
        fs::create_dir_all(dir.path().join("agents")).unwrap();
        fs::create_dir_all(dir.path().join("target/debug")).unwrap();
        fs::create_dir_all(dir.path().join("generated")).unwrap();

        // Ignored files
        fs::write(dir.path().join("Cargo.lock"), "# lock\n").unwrap();
        fs::write(dir.path().join("logo.png"), "png").unwrap();
        fs::write(dir.path().join("target/debug/out.rs"), "fn x() {}").unwrap();
        fs::write(dir.path().join("generated/skip.rs"), "fn y() {}").unwrap();

        // Settings
        fs::write(
            dir.path().join("profiles/standard.toml"),
            "# Profile description.\ndescription = \"default\"\n\n[merge]\n# Seconds before timeout.\ntest_timeout = \"10m\"\n",
        )
        .unwrap();

        // Screens: view file, Tab enum + labels, *Dialog struct
        fs::write(
            dir.path().join("app/roomia-app/src/views/mod.rs"),
            "enum Tab { Leader, Memory }\nimpl Tab { fn label(self) -> &'static str { match self { Tab::Leader => \"Leader\", Tab::Memory => \"Memory\" } } }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("app/roomia-app/src/views/quota_approval.rs"),
            "//! Quota approval view.\n/// Asks the user before exceeding ask level.\npub struct QuotaApprovalDialog;\n",
        )
        .unwrap();

        // Programs & cards
        fs::write(
            dir.path().join("adapters/claude.rs"),
            "pub struct Claude;\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("agents/claude.md"),
            "summary: Strongest for review work.\n# claude\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("agents/leader.md"),
            "summary: Leader rules.\n",
        )
        .unwrap();

        // Room accounts
        let room = tempfile::tempdir().expect("room tempdir");
        fs::write(
            room.path().join("routing.toml"),
            "[claude2]\nadapter = \"claude\"\nmodel = \"sonnet\"\nlabel = \"Work\"\n",
        )
        .unwrap();

        let opts = Options {
            ignore: vec!["generated/".to_owned()],
            room: Some(room.path().to_path_buf()),
            outline_min_lines: None,
            languages: Some(Arc::new(LanguageSet::built_in())),
        };
        let inv = collect(dir.path(), &opts).expect("collect workspace");

        // Ignored files must not appear.
        assert!(!inv.files.iter().any(|f| f.path == "Cargo.lock"));
        assert!(!inv.files.iter().any(|f| f.path == "logo.png"));
        assert!(!inv.files.iter().any(|f| f.path.starts_with("target/")));
        assert!(!inv.files.iter().any(|f| f.path.starts_with("generated/")));

        // Settings extracted with comments.
        let merge = inv
            .settings
            .iter()
            .find(|t| t.table == "merge")
            .expect("merge table");
        assert_eq!(merge.keys.len(), 1);
        assert_eq!(merge.keys[0].name, "test_timeout");
        assert_eq!(
            merge.keys[0].description.as_deref(),
            Some("Seconds before timeout.")
        );

        // Screens: view, tabs, dialog.
        assert!(
            inv.screens
                .iter()
                .any(|s| s.kind == ScreenKind::Tab && s.name == "Leader tab")
        );
        assert!(
            inv.screens
                .iter()
                .any(|s| s.kind == ScreenKind::Tab && s.name == "Memory tab")
        );
        assert!(
            inv.screens
                .iter()
                .any(|s| s.kind == ScreenKind::Dialog && s.name == "Quota approval dialog")
        );
        assert!(
            inv.screens
                .iter()
                .any(|s| s.kind == ScreenKind::View && s.name == "Quota approval")
        );

        // Programs (leader.md excluded from programs) & room agents.
        assert_eq!(inv.programs.len(), 1);
        assert_eq!(inv.programs[0].name, "claude");
        assert_eq!(
            inv.programs[0].summary.as_deref(),
            Some("Strongest for review work.")
        );
        assert_eq!(inv.agents.len(), 1);
        assert_eq!(inv.agents[0].id, "claude2");
        assert_eq!(inv.agents[0].adapter, "claude");
        assert_eq!(inv.agents[0].model.as_deref(), Some("sonnet"));
        assert_eq!(inv.agents[0].label.as_deref(), Some("Work"));

        // JSON save/load round-trip.
        let json_path = room.path().join("vault-inventory.json");
        save(&json_path, &inv).expect("save inventory");
        let loaded = load(&json_path).expect("load inventory");
        assert_eq!(loaded, inv);
    }

    #[test]
    fn inline_mod_self_use_and_test_super_avoid_self_edges() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("src/nested_dir")).unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"inline-crate\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            r#"pub mod sibling;

#[path = "nested_dir"]
pub mod inline {
    pub mod leaf;
    use super::sibling::{self as sib, Value};
    pub fn use_sib(_: Value) { let _ = sib::make(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::inline::leaf::Leaf;
}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("src/sibling.rs"),
            "pub struct Value;\npub fn make() -> Value { Value }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/nested_dir/leaf.rs"),
            "use super::super::sibling::Value;\npub struct Leaf(pub Value);\n",
        )
        .unwrap();

        let inv = collect(dir.path(), &Options::default()).expect("collect inline crate");
        assert!(inv.parse_failures.is_empty());
        assert!(inv.edges.iter().all(|e| e.from != e.to), "no self-edges");

        // Inline `#[path = "nested_dir"] mod inline { pub mod leaf; }` resolves `leaf`
        let leaf = inv
            .files
            .iter()
            .find(|f| f.path == "src/nested_dir/leaf.rs")
            .expect("leaf file");
        assert_eq!(
            leaf.module_path.as_deref(),
            Some("inline_crate::inline::leaf")
        );

        // `use super::sibling::{self as sib, Value}` inside inline mod resolves to sibling.rs
        assert!(has_edge(&inv, "src/lib.rs", "src/sibling.rs", Some(false)));
        // `use super::inline::leaf::Leaf` inside `mod tests` resolves to nested_dir/leaf.rs
        assert!(has_edge(
            &inv,
            "src/lib.rs",
            "src/nested_dir/leaf.rs",
            Some(false)
        ));
        // `use super::super::sibling::Value` in leaf.rs resolves to sibling.rs
        assert!(has_edge(
            &inv,
            "src/nested_dir/leaf.rs",
            "src/sibling.rs",
            Some(false)
        ));
    }

    #[test]
    fn javascript_files_are_read_through_the_javascript_spec() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("package.json"), "{}\n").unwrap();
        fs::write(dir.path().join("src/util.js"), "export const x = 1;\n").unwrap();
        fs::write(
            dir.path().join("src/index.js"),
            "import express from 'express';\nimport { x } from './util';\n\nexport function main() {}\nexport const VERSION = 1;\nfunction hidden() {}\n",
        )
        .unwrap();
        let options = Options {
            languages: Some(Arc::new(LanguageSet::built_in())),
            ..Options::default()
        };
        let inv = collect(dir.path(), &options).expect("collect js repo");
        let index = file(&inv, "src/index.js");
        assert_eq!(index.lang, "javascript");
        assert!(index.imports.iter().any(|i| i.path == "express"));
        assert!(has_edge(&inv, "src/index.js", "src/util.js", None));
        let names: Vec<&str> = index.defines.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["main", "VERSION"]);
    }

    fn packages_of(files: &[(&str, &str)]) -> Vec<PackageEntry> {
        let dir = tempfile::tempdir().expect("tempdir");
        for (rel, body) in files {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        let options = Options {
            languages: Some(Arc::new(LanguageSet::built_in())),
            ..Options::default()
        };
        collect(dir.path(), &options).expect("collect").packages
    }

    #[test]
    fn a_root_with_ts_and_js_files_is_listed_once_under_the_majority_language() {
        let js_heavy = packages_of(&[
            ("package.json", "{}\n"),
            ("src/a.js", "export const a = 1;\n"),
            ("src/b.js", "export const b = 1;\n"),
            ("src/c.ts", "export const c = 1;\n"),
        ]);
        assert_eq!(js_heavy.len(), 1, "{js_heavy:?}");
        assert_eq!(js_heavy[0].lang, "javascript");
        assert_eq!(js_heavy[0].path, "");

        let ts_heavy = packages_of(&[
            ("package.json", "{}\n"),
            ("src/a.ts", "export const a = 1;\n"),
            ("src/b.ts", "export const b = 1;\n"),
            ("src/c.js", "export const c = 1;\n"),
        ]);
        assert_eq!(ts_heavy.len(), 1, "{ts_heavy:?}");
        assert_eq!(ts_heavy[0].lang, "typescript");

        let tie = packages_of(&[
            ("package.json", "{}\n"),
            ("src/a.ts", "export const a = 1;\n"),
            ("src/b.js", "export const b = 1;\n"),
        ]);
        assert_eq!(tie.len(), 1, "{tie:?}");
        assert_eq!(tie[0].lang, "typescript");
    }

    #[test]
    fn a_plain_js_root_is_listed_once_as_javascript() {
        let packages = packages_of(&[
            ("work/project/package.json", "{}\n"),
            ("work/project/src/index.js", "export const x = 1;\n"),
        ]);
        assert_eq!(packages.len(), 1, "{packages:?}");
        assert_eq!(packages[0].lang, "javascript");
        assert_eq!(packages[0].path, "work/project");
    }

    #[test]
    fn git_repo_uses_ls_files_and_skips_untracked() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"git-crate\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(dir.path().join("src/lib.rs"), "pub fn tracked() {}\n").unwrap();
        fs::write(dir.path().join("src/untracked.rs"), "pub fn ignored() {}\n").unwrap();

        let init = project_git(dir.path())
            .args(["init", "--quiet", "--initial-branch=main"])
            .status()
            .expect("git init");
        assert!(init.success());
        let add = project_git(dir.path())
            .args(["add", "Cargo.toml", "src/lib.rs"])
            .status()
            .expect("git add");
        assert!(add.success());

        let inv = collect(dir.path(), &Options::default()).expect("collect git repo");
        assert!(inv.files.iter().any(|f| f.path == "src/lib.rs"));
        assert!(!inv.files.iter().any(|f| f.path == "src/untracked.rs"));
    }

    fn ts_repo() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/languages/fixtures/ts-repo")
    }

    fn file<'a>(inv: &'a Inventory, path: &str) -> &'a FileEntry {
        inv.files
            .iter()
            .find(|f| f.path == path)
            .unwrap_or_else(|| panic!("{path} not inventoried"))
    }

    #[test]
    fn typescript_repo_is_read_through_its_spec() {
        let options = Options {
            languages: Some(Arc::new(LanguageSet::built_in())),
            ..Options::default()
        };
        let inv = collect(&ts_repo(), &options).expect("collect ts repo");

        // `dist` comes from the typescript spec's ignore_dirs; `.roomia` is hidden.
        assert!(!inv.files.iter().any(|f| f.path.starts_with("dist/")));
        assert!(!inv.files.iter().any(|f| f.path.starts_with(".roomia/")));

        let index = file(&inv, "src/index.ts");
        assert_eq!(index.lang, "typescript");
        assert_eq!(
            index.doc.as_deref(),
            Some("Entry point of the sample package. Wires the store to the helpers.")
        );
        // Relative, directory (index.ts), baseUrl-style (module_roots) and re-export imports.
        assert!(has_edge(&inv, "src/index.ts", "src/util.ts", None));
        assert!(has_edge(&inv, "src/index.ts", "src/types.ts", None));
        assert!(has_edge(&inv, "src/index.ts", "src/models/index.ts", None));
        assert!(has_edge(&inv, "src/index.ts", "src/models/user.ts", None));
        assert!(has_edge(
            &inv,
            "src/models/index.ts",
            "src/models/user.ts",
            None
        ));
        // The closing line of a multi-line import, and a bare path under `src`.
        assert!(has_edge(&inv, "src/models/user.ts", "src/util.ts", None));
        assert!(has_edge(&inv, "src/models/user.ts", "src/types.ts", None));
        // Packages from npm stay unresolved but are listed.
        let express = index
            .imports
            .iter()
            .find(|i| i.path == "express")
            .expect("express import");
        assert_eq!(express.target_file, None);
        assert_eq!(express.line, 12);
        assert!(index.imports.iter().any(|i| i.path == "reflect-metadata"));

        // Exported items are defines; the outline only comes past the line limit.
        let names: Vec<(&str, ItemKind)> = index
            .defines
            .iter()
            .map(|d| (d.name.as_str(), d.kind))
            .collect();
        assert_eq!(
            names,
            [("main", ItemKind::Fn), ("VERSION", ItemKind::Const)]
        );
        let main = &index.defines[0];
        assert_eq!(main.visibility, "export");
        assert_eq!(main.doc.as_deref(), Some("Starts the app."));
        assert_eq!((main.start_line, main.end_line), (18, 21));
        assert!(
            main.signature
                .starts_with("export async function main(id: Id)")
        );
        assert!(index.outline.is_empty());

        let user = file(&inv, "src/models/user.ts");
        let kinds: Vec<(&str, ItemKind)> = user
            .defines
            .iter()
            .map(|d| (d.name.as_str(), d.kind))
            .collect();
        assert_eq!(
            kinds,
            [
                ("User", ItemKind::Trait),
                ("UserStore", ItemKind::Struct),
                ("Role", ItemKind::Enum)
            ]
        );
        assert_eq!(user.doc, None);
        assert!(
            file(&inv, "src/util.ts")
                .imported_by
                .iter()
                .any(|i| i.from_file == "src/models/user.ts")
        );

        // A low outline limit gives every match, exported or not.
        let small = collect(
            &ts_repo(),
            &Options {
                outline_min_lines: Some(3),
                ..options.clone()
            },
        )
        .expect("collect with outline");
        let outline: Vec<&str> = file(&small, "src/util.ts")
            .outline
            .iter()
            .map(|o| o.name.as_str())
            .collect();
        assert_eq!(outline, ["add", "internalOnly"]);

        // Both specs list package.json, yet the root shows once, under the majority language.
        assert_eq!(
            inv.packages,
            vec![PackageEntry {
                path: String::new(),
                lang: "typescript".into(),
                label: "package".into(),
                entry_point: "package.json".into(),
            }]
        );

        // No spec: shell and Ruby fall back to resolved generic imports only.
        assert_eq!(file(&inv, "scripts/build.sh").lang, "shell");
        assert!(has_edge(&inv, "scripts/build.sh", "scripts/env.sh", None));
        let report = file(&inv, "lib/report.rb");
        assert_eq!(report.lang, "ruby");
        assert_eq!(report.doc.as_deref(), Some("Prints a report."));
        assert!(!report.defines.is_empty(), "{:?}", report.defines);
        assert!(has_edge(&inv, "lib/report.rb", "lib/format.rb", None));
        assert!(report.imports.iter().all(|i| i.target_file.is_some()));
        assert_eq!(file(&inv, "package.json").lang, "json");
    }

    #[test]
    fn a_room_language_file_adds_a_language_to_the_inventory() {
        let room = ts_repo().join(".roomia");
        let langs = LanguageSet::from_dirs(None, Some(&room));
        assert_eq!(langs.invalid(), &[]);
        let inv = collect(
            &ts_repo(),
            &Options {
                room: Some(room),
                languages: Some(Arc::new(langs)),
                ..Options::default()
            },
        )
        .expect("collect with ruby");

        let report = file(&inv, "lib/report.rb");
        assert_eq!(report.lang, "ruby");
        assert_eq!(report.doc.as_deref(), Some("Prints a report."));
        let names: Vec<(&str, ItemKind)> = report
            .defines
            .iter()
            .map(|d| (d.name.as_str(), d.kind))
            .collect();
        assert_eq!(
            names,
            [("Report", ItemKind::Struct), ("render", ItemKind::Fn)]
        );
        assert!(has_edge(&inv, "lib/report.rb", "lib/format.rb", None));
        let format = file(&inv, "lib/format.rb");
        assert_eq!(format.defines[0].kind, ItemKind::Mod);
        assert_eq!(format.defines[1].name, "call");
    }

    #[test]
    fn resolve_import_handles_dotted_and_swapped_extensions() {
        let tracked: HashSet<String> = [
            "pkg/a/b.py",
            "pkg/a/__init__.py",
            "pkg/c.py",
            "web/src/x.ts",
            "inc/util.h",
            "inc/main.c",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let py = ["py".to_owned()];
        let roots = [".".to_owned()];
        // `from .b import x` inside pkg/a, `from ..c import y`, absolute dotted `pkg.a.b`.
        assert_eq!(
            resolve_import("pkg/a/m.py", ".b", &py, &roots, None, &tracked).as_deref(),
            Some("pkg/a/b.py")
        );
        assert_eq!(
            resolve_import("pkg/a/m.py", "..c", &py, &roots, None, &tracked).as_deref(),
            Some("pkg/c.py")
        );
        assert_eq!(
            resolve_import("x.py", "pkg.a.b", &py, &roots, None, &tracked).as_deref(),
            Some("pkg/a/b.py")
        );
        assert_eq!(
            resolve_import("x.py", "pkg.a", &py, &roots, None, &tracked).as_deref(),
            Some("pkg/a/__init__.py")
        );
        // ESM style `./x.js` that is really x.ts.
        let ts = ["ts".to_owned()];
        assert_eq!(
            resolve_import("web/src/y.ts", "./x.js", &ts, &[], Some("web"), &tracked).as_deref(),
            Some("web/src/x.ts")
        );
        // A bare file name with its extension stays a file name.
        let c = ["c".to_owned(), "h".to_owned()];
        assert_eq!(
            resolve_import("inc/main.c", "util.h", &c, &[], None, &tracked).as_deref(),
            Some("inc/util.h")
        );
        assert_eq!(
            resolve_import("inc/main.c", "stdio.h", &c, &[], None, &tracked),
            None
        );
    }

    #[test]
    fn collects_roomia_workspace_end_to_end() {
        let inv = collect(&repo_root(), &Options::default()).expect("collect repo");

        assert_eq!(inv.parse_failures, Vec::new());
        assert!(inv.edges.iter().all(|e| e.from != e.to));
        let unique_mods: HashSet<&str> = inv.modules.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(unique_mods.len(), inv.modules.len());

        assert!(inv.crates.iter().any(|c| c.name == "roomia-core"));
        assert!(inv.crates.iter().any(|c| c.name == "roomia-cli"));
        assert!(inv.crates.iter().any(|c| c.name == "roomia-app"));

        // Modules include crate and nested folder titles with ` › `.
        assert!(
            inv.modules
                .iter()
                .any(|m| m.title == "roomia-core" && m.is_crate)
        );
        assert!(inv.modules.iter().any(|m| m.title == "roomia-core › vault"));

        // Real intra-crate and cross-crate edges resolve.
        assert!(has_edge(
            &inv,
            "crates/roomia-core/src/vault.rs",
            "crates/roomia-core/src/vault/index.rs",
            None
        ));
        assert!(inv.edges.iter().any(|e| {
            e.from.starts_with("crates/roomia-cli/") && e.to.starts_with("crates/roomia-core/")
        }));

        // Big files (>900 lines) get outlines.
        let adapter = inv
            .files
            .iter()
            .find(|f| f.path == "crates/roomia-core/src/adapter.rs")
            .expect("adapter.rs present");
        assert!(adapter.lines > OUTLINE_MIN_LINES);
        assert!(!adapter.outline.is_empty());

        // Settings, screens and programs populated from the real repository.
        assert!(
            inv.settings
                .iter()
                .any(|s| s.file == "profiles/standard.toml")
        );
        assert!(
            inv.settings
                .iter()
                .any(|s| s.file == "room.toml" && s.table == "merge")
        );
        assert!(
            inv.screens
                .iter()
                .any(|s| s.kind == ScreenKind::Tab && s.name == "Memory tab")
        );
        assert!(inv.programs.iter().any(|p| p.name == "claude"));
        assert!(inv.programs.iter().any(|p| p.name == "codex"));
    }
}

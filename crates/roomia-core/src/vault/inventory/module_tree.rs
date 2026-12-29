use super::*;

// ---------------------------------------------------------------------------
// Crate discovery and Rust module tree
// ---------------------------------------------------------------------------

pub(super) fn discover_crates(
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

pub(super) fn owning_crate_name(rel: &str, crates: &[CrateEntry]) -> Option<String> {
    crates
        .iter()
        .filter(|c| c.path.is_empty() || rel == c.path || rel.starts_with(&format!("{}/", c.path)))
        .max_by_key(|c| c.path.len())
        .map(|c| c.name.clone())
}

type TargetId = usize;

pub(super) struct FileScope {
    pub(super) target_id: TargetId,
    pub(super) crate_name: String,
    pub(super) mod_path: Vec<String>,
}

pub(super) struct ModuleTree {
    /// Per target: `mod_path` (with `mod_path[0]` = target root ident) -> workspace-relative file.
    targets: Vec<HashMap<Vec<String>, String>>,
    /// Maps each crate's Rust library identifier (e.g. `roomia_core`) to its lib `TargetId`.
    lib_crates: HashMap<String, TargetId>,
    /// Workspace-relative file -> its owning target and module path.
    pub(super) file_scope: HashMap<String, FileScope>,
}

impl ModuleTree {
    pub(super) fn resolve_use(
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

pub(super) fn build_module_tree(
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

use super::*;

// ---------------------------------------------------------------------------
// Spec-driven scanning (languages other than Rust)
// ---------------------------------------------------------------------------

/// Defines, outline (when `need_outline`) and raw imports `(path, line)` found with `spec`'s
/// patterns, one line at a time.
pub(super) fn scan_with_spec(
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
pub(super) fn scan_imports(content: &str, patterns: &[regex::Regex]) -> Vec<(String, usize)> {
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
pub(super) fn discover_packages(tracked: &[String], langs: &LanguageSet) -> Vec<PackageEntry> {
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
pub(super) fn one_package_per_root(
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
pub(super) fn package_for<'a>(
    rel: &str,
    lang: &str,
    packages: &'a [PackageEntry],
) -> Option<&'a str> {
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
pub(super) fn resolve_import(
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

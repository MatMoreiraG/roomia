use super::*;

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

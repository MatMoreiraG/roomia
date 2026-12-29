use super::*;

// ---------------------------------------------------------------------------
// Screens (`app/roomia-app/src/views/*.rs`, `Tab` labels, `*Dialog` structs)
// ---------------------------------------------------------------------------

pub(super) fn collect_screens(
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

pub(super) fn collect_programs_and_agents(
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

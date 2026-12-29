use super::*;

// ---------------------------------------------------------------------------
// Rust item, outline and `use` extraction
// ---------------------------------------------------------------------------

pub(super) struct RawUse {
    pub(super) scope_mod: Vec<String>,
    pub(super) leading_colon: bool,
    pub(super) segments: Vec<String>,
    pub(super) reexport: bool,
    pub(super) alias: Option<String>,
    pub(super) glob: bool,
    pub(super) line: usize,
    /// Inside test-only code; the fallback scanner never sets it.
    pub(super) test: bool,
}

/// Whether `attrs` hold a `cfg` that only a test build meets: `test`, `all(test, ..)`, or an
/// `any` of such. `not(..)` never counts.
pub(super) fn is_test_only(attrs: &[Attribute]) -> bool {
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

pub(super) struct ExtractCtx<'a> {
    pub(super) source: &'a str,
    pub(super) line_index: &'a LineIndex,
    pub(super) need_outline: bool,
    pub(super) defines: Vec<ItemEntry>,
    pub(super) outline: Vec<OutlineEntry>,
    pub(super) uses: Vec<RawUse>,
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

pub(super) fn extract_items(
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

pub(super) fn format_use_path(leading_colon: bool, segments: &[String], glob: bool) -> String {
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
pub(super) fn fallback_scan_rust(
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

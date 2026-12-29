use super::*;

// ---------------------------------------------------------------------------
// Settings (`profiles/standard.toml` and `ROOM_DEFAULTS`)
// ---------------------------------------------------------------------------

pub(super) fn collect_settings(workspace: &Path) -> Vec<SettingTable> {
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

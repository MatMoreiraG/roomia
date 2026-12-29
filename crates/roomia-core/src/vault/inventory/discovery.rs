use super::*;

// ---------------------------------------------------------------------------
// File discovery and ignore matching
// ---------------------------------------------------------------------------

pub(in crate::vault) enum IgnoreRule {
    Prefix(String),
    Glob(Pattern),
}

pub(in crate::vault) fn compile_ignore_patterns(patterns: &[String]) -> Vec<IgnoreRule> {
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
pub(in crate::vault) enum Ignored<'a> {
    /// A part of the path is a name that is skipped, such as `fixtures`.
    Name(&'a str),
    LockFile,
    /// A binary or media extension.
    Media(&'a str),
    /// A `[vault] ignore` pattern.
    Configured,
}

pub(super) fn is_ignored(rel: &str, extra: &[IgnoreRule], langs: &LanguageSet) -> bool {
    ignored(rel, extra, langs).is_some()
}

pub(in crate::vault) fn ignored<'a>(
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

pub(super) fn list_workspace_files(workspace: &Path, langs: &LanguageSet) -> Result<Vec<String>> {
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
pub(super) fn detect_language(rel: &str, langs: &LanguageSet) -> String {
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
pub(super) fn extract_inner_doc(source: &str) -> Option<String> {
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

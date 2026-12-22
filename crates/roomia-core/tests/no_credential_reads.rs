//! Roomia's source must never open files that hold known credentials. A job that
//! reads `~/.credentials.json`, `~/.claude/auth.json`, `~/.netrc` or a private
//! SSH key would hand the agent the user's logins, so no line under `crates/*/src`
//! or `app/*/src` may name those paths. Lines inside `#[cfg(test)] mod` blocks and
//! files named `tests.rs` are test code and are not checked.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

/// Legitimate mentions, as (path suffix, fragment, text the line must hold). `platform/mod.rs`
/// (roomia-core) lists `.netrc` in `SECRET_PATHS`, the set of paths the sandbox refuses to
/// expose to a job; naming the file there is protection, not a read. `accounts.rs` names
/// `.roomia-secret`, where older versions kept a pasted token or key, only to delete it unread.
const ALLOWED: &[(&str, &str, &str)] = &[
    ("platform/mod.rs", ".netrc", ""),
    (
        "roomia-core/src/accounts.rs",
        ".roomia-secret",
        "const OLD_SECRET: &str = \".roomia-secret\";",
    ),
];

/// roomia keeps no pasted token or key either: `claude setup-token` and the file it was saved in
/// are gone.
const FRAGMENTS: &[&str] = &[
    ".credentials.json",
    "auth.json",
    ".netrc",
    ".ssh/id_",
    ".roomia-secret",
    "setup-token",
];

#[test]
fn no_source_reads_known_credential_files() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent() // crates/roomia-core
        .context("roomia-core is not directly under crates/")?
        .parent() // workspace root, where crates/ and app/ live
        .context("roomia-core is not two levels under the workspace root")?
        .to_owned();

    let mut hits: Vec<(String, usize)> = Vec::new();
    for src in crate_src_dirs(&root)? {
        walk(&root, &src, &mut hits)?;
    }

    if hits.is_empty() {
        return Ok(());
    }
    let detail = hits
        .iter()
        .map(|(path, line)| format!("{path}:{line}"))
        .collect::<Vec<_>>()
        .join("\n");
    panic!("credential file fragments in roomia source:\n{detail}");
}

/// Every `src` directory directly under `crates/` and `app/`.
fn crate_src_dirs(root: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for top in ["crates", "app"] {
        let top = root.join(top);
        if !top.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&top)? {
            let src = entry?.path().join("src");
            if src.is_dir() {
                dirs.push(src);
            }
        }
    }
    Ok(dirs)
}

/// Recurse over `path`; check every `.rs` file, skipping test code.
fn walk(root: &Path, path: &Path, hits: &mut Vec<(String, usize)>) -> Result<()> {
    if path.is_dir() {
        for entry in fs::read_dir(path)? {
            walk(root, &entry?.path(), hits)?;
        }
        return Ok(());
    }
    if path.extension().is_none_or(|extension| extension != "rs") {
        return Ok(());
    }
    if path.file_name().is_some_and(|name| name == "tests.rs") {
        return Ok(());
    }
    let relative = path
        .strip_prefix(root)
        .expect("walked paths start at the workspace root")
        .to_string_lossy()
        .replace('\\', "/");
    let text = fs::read_to_string(path)?;
    let mut in_test_module = false;
    let mut depth: i64 = 0;
    let mut opener_indent = 0;
    let mut cfg_pending = false;
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let trimmed = line.trim_start();
        if in_test_module {
            depth += line.matches('{').count() as i64;
            depth -= line.matches('}').count() as i64;
            // Leave when the module's braces close: the `}` at the opener's
            // indentation, or the per-line count reaching zero first.
            if (trimmed == "}" && line.len() - trimmed.len() == opener_indent) || depth <= 0 {
                in_test_module = false;
            }
            continue;
        }
        if cfg_pending {
            if trimmed.starts_with('#') || trimmed.is_empty() {
                continue; // another attribute or a blank line before `mod`
            }
            cfg_pending = false;
            if first_word(trimmed) == "mod" && trimmed.contains('{') {
                in_test_module = true;
                depth = 1;
                opener_indent = line.len() - trimmed.len();
            }
            continue;
        }
        if trimmed.starts_with("#[cfg(") && trimmed.contains("test") {
            cfg_pending = true;
            continue;
        }
        if let Some(fragment) = line_fragment(line)
            && !allowed(&relative, fragment, line)
        {
            hits.push((relative.clone(), number));
        }
    }
    Ok(())
}

fn first_word(line: &str) -> &str {
    line.split_whitespace().next().unwrap_or("")
}

/// The credential path fragment a line names, if any. "keyring" counts only when
/// `get_password` follows it on the same line (`keyring.get_password(...)`).
fn line_fragment(line: &str) -> Option<&'static str> {
    for fragment in FRAGMENTS {
        if line.contains(fragment) {
            return Some(fragment);
        }
    }
    match (line.find("keyring"), line.find("get_password")) {
        (Some(keyring), Some(password)) if keyring < password => {
            Some("keyring followed by get_password")
        }
        _ => None,
    }
}

fn allowed(path: &str, fragment: &str, line: &str) -> bool {
    ALLOWED.iter().any(|(suffix, allowed_fragment, text)| {
        path.ends_with(suffix) && *allowed_fragment == fragment && line.contains(text)
    })
}

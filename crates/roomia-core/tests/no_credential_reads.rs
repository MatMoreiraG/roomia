//! Roomia's source must never open files that hold known credentials. A job that
//! reads `~/.credentials.json`, `~/.claude/auth.json`, `~/.netrc` or a private
//! SSH key would hand the agent the user's logins, so no line under `crates/*/src`
//! or `app/*/src` may name those paths. Nor may one name `secret-tool`, which reads
//! the desktop keyring: a CLI with its login there fetches it itself. Lines inside
//! `#[cfg(test)] mod` blocks and files named `tests.rs` are test code and are not
//! checked.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

/// Legitimate mentions, as (path suffix, fragment, the whole line without its indentation; empty
/// allows any line). `platform/mod.rs` (roomia-core) lists `.netrc` in `SECRET_PATHS`, the set of
/// paths the sandbox refuses to expose to a job; naming the file there is protection, not a read.
///
/// The others are the only way to `.roomia-secret`, where older versions saved a pasted token or
/// key and which the accounts set up with one still use (#340): its name, the one place that
/// opens it (for reading only), the function that returns its value and that function's two
/// callers, the CLI's account environment and the core adapter. Each may appear once, so a new
/// reader, or anything that writes or deletes the file, fails here.
const ALLOWED: &[(&str, &str, &str)] = &[
    ("platform/mod.rs", ".netrc", ""),
    (
        "roomia-core/src/accounts.rs",
        ".roomia-secret",
        "const SAVED_SECRET: &str = \".roomia-secret\";",
    ),
    (
        "roomia-core/src/accounts.rs",
        "SAVED_SECRET",
        "open_nofollow(&dir.join(SAVED_SECRET), OpenOptions::new().read(true))",
    ),
    (
        "roomia-core/src/accounts.rs",
        "open_saved_login",
        "fn open_saved_login(dir: &Path) -> std::io::Result<File> {",
    ),
    (
        "roomia-core/src/accounts.rs",
        "open_saved_login",
        "let mut file = open_saved_login(&account.dir).with_context(|| {",
    ),
    (
        "roomia-core/src/accounts.rs",
        "saved_login_env",
        "pub fn saved_login_env(account: &Account) -> Result<Vec<(String, String)>> {",
    ),
    (
        "roomia-cli/src/account.rs",
        "saved_login_env",
        "env.extend(roomia_core::accounts::saved_login_env(account)?);",
    ),
    (
        "roomia-core/src/adapter/follow_up.rs",
        "saved_login_env",
        "let env = crate::accounts::saved_login_env(&account)?;",
    ),
];

/// roomia offers no way to add a token or key: `claude setup-token` is gone. The names after it
/// lead to the file where older versions saved one.
const FRAGMENTS: &[&str] = &[
    ".credentials.json",
    "auth.json",
    ".netrc",
    ".ssh/id_",
    "setup-token",
    ".roomia-secret",
    "SAVED_SECRET",
    "open_saved_login",
    "saved_login_env",
    "secret-tool",
];

/// The restored readers of the saved token or key, and nothing else, are let through.
#[test]
fn the_saved_login_guard_refuses_new_readers_and_writers() {
    let accounts = "crates/roomia-core/src/accounts.rs";
    let refused = |path: &str, line: &str| {
        let fragment = line_fragment(line).expect("the line names the saved file");
        allowed(path, fragment, line).is_none()
    };
    for (suffix, _, line) in ALLOWED.iter().filter(|(_, _, line)| !line.is_empty()) {
        assert!(!refused(&format!("crates/{suffix}"), line), "{line}");
        assert!(refused("crates/roomia-core/src/jobs.rs", line), "{line}");
    }
    for line in [
        "let path = account.dir.join(\".roomia-secret\");",
        "fs::write(dir.join(SAVED_SECRET), value)?;",
        "fs::remove_file(dir.join(SAVED_SECRET))?;",
        "open_nofollow(&dir.join(SAVED_SECRET), OpenOptions::new().write(true))",
        "let copy = saved_login_env(account)?;",
        "let program = programs::find(\"secret-tool\", &programs::install_dirs())?;",
    ] {
        assert!(refused(accounts, line), "{line}");
    }
}

#[test]
fn no_source_reads_known_credential_files() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent() // crates/roomia-core
        .context("roomia-core is not directly under crates/")?
        .parent() // workspace root, where crates/ and app/ live
        .context("roomia-core is not two levels under the workspace root")?
        .to_owned();

    let mut hits: Vec<(String, usize)> = Vec::new();
    let mut used = vec![0; ALLOWED.len()];
    for src in crate_src_dirs(&root)? {
        walk(&root, &src, &mut hits, &mut used)?;
    }
    for ((path, _, line), count) in ALLOWED.iter().zip(used) {
        assert!(
            line.is_empty() || count == 1,
            "{path} must hold this line once, not {count} times: {line}"
        );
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

/// Recurse over `path`; check every `.rs` file, skipping test code. `used` counts the lines each
/// [`ALLOWED`] entry let through.
fn walk(
    root: &Path,
    path: &Path,
    hits: &mut Vec<(String, usize)>,
    used: &mut [usize],
) -> Result<()> {
    if path.is_dir() {
        for entry in fs::read_dir(path)? {
            walk(root, &entry?.path(), hits, used)?;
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
        if let Some(fragment) = line_fragment(line) {
            match allowed(&relative, fragment, line) {
                Some(entry) => used[entry] += 1,
                None => hits.push((relative.clone(), number)),
            }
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

/// The [`ALLOWED`] entry that lets `line` through, if any.
fn allowed(path: &str, fragment: &str, line: &str) -> Option<usize> {
    ALLOWED.iter().position(|(suffix, allowed_fragment, text)| {
        path.ends_with(suffix)
            && *allowed_fragment == fragment
            && (text.is_empty() || line.trim() == *text)
    })
}

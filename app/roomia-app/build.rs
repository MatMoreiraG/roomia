//! Embeds the build's git facts for the Settings About page: the nearest tag, the short commit and
//! the commit date. Each one is "unknown" when git or the tags are missing; this never fails the
//! build.

use std::{path::Path, process::Command};

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn main() {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into());
    let dir = Path::new(&manifest);
    let facts = [
        ("ROOMIA_GIT_TAG", &["describe", "--tags", "--abbrev=0"][..]),
        ("ROOMIA_GIT_COMMIT", &["rev-parse", "--short", "HEAD"][..]),
        ("ROOMIA_GIT_DATE", &["log", "-1", "--format=%cI"][..]),
    ];
    for (name, args) in facts {
        let value = git(dir, args).unwrap_or_else(|| "unknown".into());
        println!("cargo:rustc-env={name}={value}");
    }
    // Rebuild the facts when HEAD moves or a tag is added; without git, only when this file does.
    println!("cargo:rerun-if-changed=build.rs");
    let resolved = |args: &[&str]| git(dir, args).map(|path| dir.join(path));
    if let Some(head) = resolved(&["rev-parse", "--git-path", "HEAD"]) {
        println!("cargo:rerun-if-changed={}", head.display());
    }
    if let Some(common) = resolved(&["rev-parse", "--git-common-dir"]) {
        for path in ["packed-refs", "refs/tags", "refs/heads"] {
            let path = common.join(path);
            if path.exists() {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
}

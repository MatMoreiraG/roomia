use super::*;
use std::fmt::Write as _;

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/vault/fixtures/inventory")
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root above roomia-core")
        .to_path_buf()
}

fn has_edge(inv: &Inventory, from: &str, to: &str, reexport: Option<bool>) -> bool {
    inv.edges
        .iter()
        .any(|e| e.from == from && e.to == to && reexport.is_none_or(|flag| e.reexport == flag))
}

#[test]
fn fixture_crate_resolves_grouped_pub_use_super_and_path_edges() {
    let inv = collect(&fixture_root(), &Options::default()).expect("collect fixture");

    assert_eq!(inv.parse_failures, Vec::new());
    assert_eq!(inv.crates.len(), 1);
    assert_eq!(inv.crates[0].name, "sample-crate");
    assert_eq!(inv.crates[0].ident, "sample_crate");
    assert_eq!(inv.crates[0].lib_root.as_deref(), Some("src/lib.rs"));

    // Grouped `pub use alpha::{AlphaItem, alpha_fn};` in lib.rs -> src/alpha.rs
    assert!(has_edge(&inv, "src/lib.rs", "src/alpha.rs", Some(true)));
    // Renamed `pub use alt::AltThing as RenamedAlt;` through `#[path = "custom/alt.rs"]`
    assert!(has_edge(
        &inv,
        "src/lib.rs",
        "src/custom/alt.rs",
        Some(true)
    ));
    let lib_file = inv.files.iter().find(|f| f.path == "src/lib.rs").unwrap();
    assert!(
        lib_file
            .reexported_from
            .iter()
            .any(|r| r.source_file == "src/custom/alt.rs"
                && r.alias.as_deref() == Some("RenamedAlt"))
    );
    assert!(
        lib_file
            .reexported_from
            .iter()
            .any(|r| r.source_file == "src/alpha.rs")
    );

    // Nested grouped `use crate::{alpha::{AlphaItem, AlphaKind}, alt::AltThing};` in beta/mod.rs
    assert!(has_edge(
        &inv,
        "src/beta/mod.rs",
        "src/alpha.rs",
        Some(false)
    ));
    assert!(has_edge(
        &inv,
        "src/beta/mod.rs",
        "src/custom/alt.rs",
        Some(false)
    ));

    // `super::`, `super::super::`, and glob over `#[path]` in beta/child.rs
    assert!(has_edge(
        &inv,
        "src/beta/child.rs",
        "src/beta/mod.rs",
        Some(false)
    ));
    assert!(has_edge(
        &inv,
        "src/beta/child.rs",
        "src/alpha.rs",
        Some(false)
    ));
    assert!(has_edge(
        &inv,
        "src/beta/child.rs",
        "src/custom/alt.rs",
        Some(false)
    ));

    // Reverse `imported_by` populated on target files
    let alt_file = inv
        .files
        .iter()
        .find(|f| f.path == "src/custom/alt.rs")
        .unwrap();
    assert_eq!(alt_file.module_path.as_deref(), Some("sample_crate::alt"));
    assert!(
        alt_file
            .imported_by
            .iter()
            .any(|i| i.from_file == "src/lib.rs" && i.reexport)
    );
    assert!(
        alt_file
            .imported_by
            .iter()
            .any(|i| i.from_file == "src/beta/mod.rs")
    );
    assert!(
        alt_file
            .imported_by
            .iter()
            .any(|i| i.from_file == "src/beta/child.rs")
    );

    // `syn`-parsed public items (fn, struct, enum, trait, impl) and `//!` doc
    assert_eq!(
        lib_file.doc.as_deref(),
        Some("Sample fixture crate for vault inventory tests.")
    );
    assert!(
        lib_file
            .defines
            .iter()
            .any(|i| i.kind == ItemKind::Trait && i.name == "Runner")
    );
    assert!(
        lib_file
            .defines
            .iter()
            .any(|i| i.kind == ItemKind::Struct && i.name == "App")
    );
    assert!(
        lib_file
            .defines
            .iter()
            .any(|i| i.kind == ItemKind::Impl && i.name == "Runner for App")
    );
    assert!(
        lib_file
            .defines
            .iter()
            .any(|i| i.kind == ItemKind::Fn && i.name == "start")
    );

    let alpha = inv.files.iter().find(|f| f.path == "src/alpha.rs").unwrap();
    assert!(
        alpha
            .defines
            .iter()
            .any(|i| i.kind == ItemKind::Struct && i.name == "AlphaItem")
    );
    assert!(
        alpha
            .defines
            .iter()
            .any(|i| i.kind == ItemKind::Enum && i.name == "AlphaKind")
    );
    assert!(
        alpha
            .defines
            .iter()
            .any(|i| i.kind == ItemKind::Impl && i.name == "AlphaItem")
    );
    assert!(
        alpha
            .defines
            .iter()
            .any(|i| i.kind == ItemKind::Fn && i.name == "AlphaItem::id")
    );
    assert!(
        !alpha
            .defines
            .iter()
            .any(|i| i.name == "AlphaItem::internal")
    );

    // Small files get no outline
    assert!(lib_file.outline.is_empty());
    assert!(alpha.outline.is_empty());
}

#[test]
fn large_file_gets_outline_with_line_numbers() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"big-crate\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();

    let mut big = String::from("//! Large module for outline testing.\n\n");
    big.push_str("/// Top struct.\npub struct Header {\n    pub count: usize,\n}\n\n");
    big.push_str("/// Impl on Header.\nimpl Header {\n    /// Builds a header.\n    pub fn new(count: usize) -> Self {\n        Self { count }\n    }\n}\n\n");
    // Pad to over 1,000 lines with helper functions.
    for i in 0..260 {
        let _ = writeln!(
            big,
            "/// Helper number {i}.\nfn helper_{i}(x: usize) -> usize {{\n    x + {i}\n}}\n"
        );
    }
    big.push_str("/// Tail function after line 1000.\npub fn tail_entry() {}\n");
    assert!(big.lines().count() > 1000);
    fs::write(dir.path().join("src/lib.rs"), &big).unwrap();

    let inv = collect(dir.path(), &Options::default()).expect("collect big crate");
    let lib = inv.files.iter().find(|f| f.path == "src/lib.rs").unwrap();
    assert!(lib.lines > 1000);
    assert!(!lib.outline.is_empty());

    let header = lib
        .outline
        .iter()
        .find(|o| o.kind == ItemKind::Struct && o.name == "Header")
        .expect("Header in outline");
    assert_eq!(header.doc.as_deref(), Some("Top struct."));
    assert!(header.start_line >= 3 && header.start_line <= 4);
    assert!(header.end_line >= header.start_line);
    assert!(header.signature.contains("pub struct Header"));

    let new_fn = lib
        .outline
        .iter()
        .find(|o| o.kind == ItemKind::Fn && o.name == "Header::new")
        .expect("Header::new in outline");
    assert_eq!(new_fn.doc.as_deref(), Some("Builds a header."));
    assert!(
        new_fn
            .signature
            .contains("pub fn new(count: usize) -> Self")
    );

    // Private helpers are included in the outline but not in `defines`.
    assert!(lib.outline.iter().any(|o| o.name == "helper_0"));
    assert!(!lib.defines.iter().any(|d| d.name == "helper_0"));

    let tail = lib
        .outline
        .iter()
        .find(|o| o.kind == ItemKind::Fn && o.name == "tail_entry")
        .expect("tail_entry in outline");
    assert!(tail.start_line > 1000);
    assert_eq!(tail.doc.as_deref(), Some("Tail function after line 1000."));
}

#[test]
fn cross_crate_imports_and_syn_parse_failure_fallback() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("crates/core-lib/src")).unwrap();
    fs::create_dir_all(dir.path().join("crates/cli-app/src")).unwrap();

    fs::write(
        dir.path().join("crates/core-lib/Cargo.toml"),
        "[package]\nname = \"core-lib\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("crates/core-lib/src/lib.rs"),
        "pub mod engine;\npub mod broken;\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("crates/core-lib/src/engine.rs"),
        "pub struct Engine;\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("crates/core-lib/src/broken.rs"),
        "/// Fallback doc.\npub fn still_visible() {\n    let unclosed = (;\n",
    )
    .unwrap();

    fs::write(
        dir.path().join("crates/cli-app/Cargo.toml"),
        "[package]\nname = \"cli-app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("crates/cli-app/src/main.rs"),
        "use core_lib::engine::Engine;\nfn main() { let _ = Engine; }\n",
    )
    .unwrap();

    let inv = collect(dir.path(), &Options::default()).expect("collect multi-crate");
    assert!(has_edge(
        &inv,
        "crates/cli-app/src/main.rs",
        "crates/core-lib/src/engine.rs",
        Some(false)
    ));

    assert_eq!(inv.parse_failures.len(), 1);
    assert_eq!(inv.parse_failures[0].path, "crates/core-lib/src/broken.rs");
    let broken = inv
        .files
        .iter()
        .find(|f| f.path == "crates/core-lib/src/broken.rs")
        .unwrap();
    assert!(broken.syn_failed);
    assert!(
        broken
            .defines
            .iter()
            .any(|d| d.kind == ItemKind::Fn && d.name == "still_visible")
    );
}

#[test]
fn settings_screens_programs_agents_and_ignores() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("profiles")).unwrap();
    fs::create_dir_all(dir.path().join("app/roomia-app/src/views")).unwrap();
    fs::create_dir_all(dir.path().join("adapters")).unwrap();
    fs::create_dir_all(dir.path().join("agents")).unwrap();
    fs::create_dir_all(dir.path().join("target/debug")).unwrap();
    fs::create_dir_all(dir.path().join("generated")).unwrap();

    // Ignored files
    fs::write(dir.path().join("Cargo.lock"), "# lock\n").unwrap();
    fs::write(dir.path().join("logo.png"), "png").unwrap();
    fs::write(dir.path().join("target/debug/out.rs"), "fn x() {}").unwrap();
    fs::write(dir.path().join("generated/skip.rs"), "fn y() {}").unwrap();

    // Settings
    fs::write(
            dir.path().join("profiles/standard.toml"),
            "# Profile description.\ndescription = \"default\"\n\n[merge]\n# Seconds before timeout.\ntest_timeout = \"10m\"\n",
        )
        .unwrap();

    // Screens: view file, Tab enum + labels, *Dialog struct
    fs::write(
            dir.path().join("app/roomia-app/src/views/mod.rs"),
            "enum Tab { Leader, Memory }\nimpl Tab { fn label(self) -> &'static str { match self { Tab::Leader => \"Leader\", Tab::Memory => \"Memory\" } } }\n",
        )
        .unwrap();
    fs::write(
            dir.path().join("app/roomia-app/src/views/quota_approval.rs"),
            "//! Quota approval view.\n/// Asks the user before exceeding ask level.\npub struct QuotaApprovalDialog;\n",
        )
        .unwrap();

    // Programs & cards
    fs::write(
        dir.path().join("adapters/claude.rs"),
        "pub struct Claude;\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("agents/claude.md"),
        "summary: Strongest for review work.\n# claude\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("agents/leader.md"),
        "summary: Leader rules.\n",
    )
    .unwrap();

    // Room accounts
    let room = tempfile::tempdir().expect("room tempdir");
    fs::write(
        room.path().join("routing.toml"),
        "[claude2]\nadapter = \"claude\"\nmodel = \"sonnet\"\nlabel = \"Work\"\n",
    )
    .unwrap();

    let opts = Options {
        ignore: vec!["generated/".to_owned()],
        room: Some(room.path().to_path_buf()),
        outline_min_lines: None,
        languages: Some(Arc::new(LanguageSet::built_in())),
    };
    let inv = collect(dir.path(), &opts).expect("collect workspace");

    // Ignored files must not appear.
    assert!(!inv.files.iter().any(|f| f.path == "Cargo.lock"));
    assert!(!inv.files.iter().any(|f| f.path == "logo.png"));
    assert!(!inv.files.iter().any(|f| f.path.starts_with("target/")));
    assert!(!inv.files.iter().any(|f| f.path.starts_with("generated/")));

    // Settings extracted with comments.
    let merge = inv
        .settings
        .iter()
        .find(|t| t.table == "merge")
        .expect("merge table");
    assert_eq!(merge.keys.len(), 1);
    assert_eq!(merge.keys[0].name, "test_timeout");
    assert_eq!(
        merge.keys[0].description.as_deref(),
        Some("Seconds before timeout.")
    );

    // Screens: view, tabs, dialog.
    assert!(
        inv.screens
            .iter()
            .any(|s| s.kind == ScreenKind::Tab && s.name == "Leader tab")
    );
    assert!(
        inv.screens
            .iter()
            .any(|s| s.kind == ScreenKind::Tab && s.name == "Memory tab")
    );
    assert!(
        inv.screens
            .iter()
            .any(|s| s.kind == ScreenKind::Dialog && s.name == "Quota approval dialog")
    );
    assert!(
        inv.screens
            .iter()
            .any(|s| s.kind == ScreenKind::View && s.name == "Quota approval")
    );

    // Programs (leader.md excluded from programs) & room agents.
    assert_eq!(inv.programs.len(), 1);
    assert_eq!(inv.programs[0].name, "claude");
    assert_eq!(
        inv.programs[0].summary.as_deref(),
        Some("Strongest for review work.")
    );
    assert_eq!(inv.agents.len(), 1);
    assert_eq!(inv.agents[0].id, "claude2");
    assert_eq!(inv.agents[0].adapter, "claude");
    assert_eq!(inv.agents[0].model.as_deref(), Some("sonnet"));
    assert_eq!(inv.agents[0].label.as_deref(), Some("Work"));

    // JSON save/load round-trip.
    let json_path = room.path().join("vault-inventory.json");
    save(&json_path, &inv).expect("save inventory");
    let loaded = load(&json_path).expect("load inventory");
    assert_eq!(loaded, inv);
}

#[test]
fn inline_mod_self_use_and_test_super_avoid_self_edges() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("src/nested_dir")).unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"inline-crate\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/lib.rs"),
        r#"pub mod sibling;

#[path = "nested_dir"]
pub mod inline {
    pub mod leaf;
    use super::sibling::{self as sib, Value};
    pub fn use_sib(_: Value) { let _ = sib::make(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::inline::leaf::Leaf;
}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("src/sibling.rs"),
        "pub struct Value;\npub fn make() -> Value { Value }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/nested_dir/leaf.rs"),
        "use super::super::sibling::Value;\npub struct Leaf(pub Value);\n",
    )
    .unwrap();

    let inv = collect(dir.path(), &Options::default()).expect("collect inline crate");
    assert!(inv.parse_failures.is_empty());
    assert!(inv.edges.iter().all(|e| e.from != e.to), "no self-edges");

    // Inline `#[path = "nested_dir"] mod inline { pub mod leaf; }` resolves `leaf`
    let leaf = inv
        .files
        .iter()
        .find(|f| f.path == "src/nested_dir/leaf.rs")
        .expect("leaf file");
    assert_eq!(
        leaf.module_path.as_deref(),
        Some("inline_crate::inline::leaf")
    );

    // `use super::sibling::{self as sib, Value}` inside inline mod resolves to sibling.rs
    assert!(has_edge(&inv, "src/lib.rs", "src/sibling.rs", Some(false)));
    // `use super::inline::leaf::Leaf` inside `mod tests` resolves to nested_dir/leaf.rs
    assert!(has_edge(
        &inv,
        "src/lib.rs",
        "src/nested_dir/leaf.rs",
        Some(false)
    ));
    // `use super::super::sibling::Value` in leaf.rs resolves to sibling.rs
    assert!(has_edge(
        &inv,
        "src/nested_dir/leaf.rs",
        "src/sibling.rs",
        Some(false)
    ));
}

#[test]
fn javascript_files_are_read_through_the_javascript_spec() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("package.json"), "{}\n").unwrap();
    fs::write(dir.path().join("src/util.js"), "export const x = 1;\n").unwrap();
    fs::write(
            dir.path().join("src/index.js"),
            "import express from 'express';\nimport { x } from './util';\n\nexport function main() {}\nexport const VERSION = 1;\nfunction hidden() {}\n",
        )
        .unwrap();
    let options = Options {
        languages: Some(Arc::new(LanguageSet::built_in())),
        ..Options::default()
    };
    let inv = collect(dir.path(), &options).expect("collect js repo");
    let index = file(&inv, "src/index.js");
    assert_eq!(index.lang, "javascript");
    assert!(index.imports.iter().any(|i| i.path == "express"));
    assert!(has_edge(&inv, "src/index.js", "src/util.js", None));
    let names: Vec<&str> = index.defines.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["main", "VERSION"]);
}

fn packages_of(files: &[(&str, &str)]) -> Vec<PackageEntry> {
    let dir = tempfile::tempdir().expect("tempdir");
    for (rel, body) in files {
        let path = dir.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    let options = Options {
        languages: Some(Arc::new(LanguageSet::built_in())),
        ..Options::default()
    };
    collect(dir.path(), &options).expect("collect").packages
}

#[test]
fn a_root_with_ts_and_js_files_is_listed_once_under_the_majority_language() {
    let js_heavy = packages_of(&[
        ("package.json", "{}\n"),
        ("src/a.js", "export const a = 1;\n"),
        ("src/b.js", "export const b = 1;\n"),
        ("src/c.ts", "export const c = 1;\n"),
    ]);
    assert_eq!(js_heavy.len(), 1, "{js_heavy:?}");
    assert_eq!(js_heavy[0].lang, "javascript");
    assert_eq!(js_heavy[0].path, "");

    let ts_heavy = packages_of(&[
        ("package.json", "{}\n"),
        ("src/a.ts", "export const a = 1;\n"),
        ("src/b.ts", "export const b = 1;\n"),
        ("src/c.js", "export const c = 1;\n"),
    ]);
    assert_eq!(ts_heavy.len(), 1, "{ts_heavy:?}");
    assert_eq!(ts_heavy[0].lang, "typescript");

    let tie = packages_of(&[
        ("package.json", "{}\n"),
        ("src/a.ts", "export const a = 1;\n"),
        ("src/b.js", "export const b = 1;\n"),
    ]);
    assert_eq!(tie.len(), 1, "{tie:?}");
    assert_eq!(tie[0].lang, "typescript");
}

#[test]
fn a_plain_js_root_is_listed_once_as_javascript() {
    let packages = packages_of(&[
        ("work/project/package.json", "{}\n"),
        ("work/project/src/index.js", "export const x = 1;\n"),
    ]);
    assert_eq!(packages.len(), 1, "{packages:?}");
    assert_eq!(packages[0].lang, "javascript");
    assert_eq!(packages[0].path, "work/project");
}

#[test]
fn git_repo_uses_ls_files_and_skips_untracked() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"git-crate\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(dir.path().join("src/lib.rs"), "pub fn tracked() {}\n").unwrap();
    fs::write(dir.path().join("src/untracked.rs"), "pub fn ignored() {}\n").unwrap();

    let init = project_git(dir.path())
        .args(["init", "--quiet", "--initial-branch=main"])
        .status()
        .expect("git init");
    assert!(init.success());
    let add = project_git(dir.path())
        .args(["add", "Cargo.toml", "src/lib.rs"])
        .status()
        .expect("git add");
    assert!(add.success());

    let inv = collect(dir.path(), &Options::default()).expect("collect git repo");
    assert!(inv.files.iter().any(|f| f.path == "src/lib.rs"));
    assert!(!inv.files.iter().any(|f| f.path == "src/untracked.rs"));
}

fn ts_repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/languages/fixtures/ts-repo")
}

fn file<'a>(inv: &'a Inventory, path: &str) -> &'a FileEntry {
    inv.files
        .iter()
        .find(|f| f.path == path)
        .unwrap_or_else(|| panic!("{path} not inventoried"))
}

#[test]
fn typescript_repo_is_read_through_its_spec() {
    let options = Options {
        languages: Some(Arc::new(LanguageSet::built_in())),
        ..Options::default()
    };
    let inv = collect(&ts_repo(), &options).expect("collect ts repo");

    // `dist` comes from the typescript spec's ignore_dirs; `.roomia` is hidden.
    assert!(!inv.files.iter().any(|f| f.path.starts_with("dist/")));
    assert!(!inv.files.iter().any(|f| f.path.starts_with(".roomia/")));

    let index = file(&inv, "src/index.ts");
    assert_eq!(index.lang, "typescript");
    assert_eq!(
        index.doc.as_deref(),
        Some("Entry point of the sample package. Wires the store to the helpers.")
    );
    // Relative, directory (index.ts), baseUrl-style (module_roots) and re-export imports.
    assert!(has_edge(&inv, "src/index.ts", "src/util.ts", None));
    assert!(has_edge(&inv, "src/index.ts", "src/types.ts", None));
    assert!(has_edge(&inv, "src/index.ts", "src/models/index.ts", None));
    assert!(has_edge(&inv, "src/index.ts", "src/models/user.ts", None));
    assert!(has_edge(
        &inv,
        "src/models/index.ts",
        "src/models/user.ts",
        None
    ));
    // The closing line of a multi-line import, and a bare path under `src`.
    assert!(has_edge(&inv, "src/models/user.ts", "src/util.ts", None));
    assert!(has_edge(&inv, "src/models/user.ts", "src/types.ts", None));
    // Packages from npm stay unresolved but are listed.
    let express = index
        .imports
        .iter()
        .find(|i| i.path == "express")
        .expect("express import");
    assert_eq!(express.target_file, None);
    assert_eq!(express.line, 12);
    assert!(index.imports.iter().any(|i| i.path == "reflect-metadata"));

    // Exported items are defines; the outline only comes past the line limit.
    let names: Vec<(&str, ItemKind)> = index
        .defines
        .iter()
        .map(|d| (d.name.as_str(), d.kind))
        .collect();
    assert_eq!(
        names,
        [("main", ItemKind::Fn), ("VERSION", ItemKind::Const)]
    );
    let main = &index.defines[0];
    assert_eq!(main.visibility, "export");
    assert_eq!(main.doc.as_deref(), Some("Starts the app."));
    assert_eq!((main.start_line, main.end_line), (18, 21));
    assert!(
        main.signature
            .starts_with("export async function main(id: Id)")
    );
    assert!(index.outline.is_empty());

    let user = file(&inv, "src/models/user.ts");
    let kinds: Vec<(&str, ItemKind)> = user
        .defines
        .iter()
        .map(|d| (d.name.as_str(), d.kind))
        .collect();
    assert_eq!(
        kinds,
        [
            ("User", ItemKind::Trait),
            ("UserStore", ItemKind::Struct),
            ("Role", ItemKind::Enum)
        ]
    );
    assert_eq!(user.doc, None);
    assert!(
        file(&inv, "src/util.ts")
            .imported_by
            .iter()
            .any(|i| i.from_file == "src/models/user.ts")
    );

    // A low outline limit gives every match, exported or not.
    let small = collect(
        &ts_repo(),
        &Options {
            outline_min_lines: Some(3),
            ..options.clone()
        },
    )
    .expect("collect with outline");
    let outline: Vec<&str> = file(&small, "src/util.ts")
        .outline
        .iter()
        .map(|o| o.name.as_str())
        .collect();
    assert_eq!(outline, ["add", "internalOnly"]);

    // Both specs list package.json, yet the root shows once, under the majority language.
    assert_eq!(
        inv.packages,
        vec![PackageEntry {
            path: String::new(),
            lang: "typescript".into(),
            label: "package".into(),
            entry_point: "package.json".into(),
        }]
    );

    // No spec: shell and Ruby fall back to resolved generic imports only.
    assert_eq!(file(&inv, "scripts/build.sh").lang, "shell");
    assert!(has_edge(&inv, "scripts/build.sh", "scripts/env.sh", None));
    let report = file(&inv, "lib/report.rb");
    assert_eq!(report.lang, "ruby");
    assert_eq!(report.doc.as_deref(), Some("Prints a report."));
    assert!(!report.defines.is_empty(), "{:?}", report.defines);
    assert!(has_edge(&inv, "lib/report.rb", "lib/format.rb", None));
    assert!(report.imports.iter().all(|i| i.target_file.is_some()));
    assert_eq!(file(&inv, "package.json").lang, "json");
}

#[test]
fn a_room_language_file_adds_a_language_to_the_inventory() {
    let room = ts_repo().join(".roomia");
    let langs = LanguageSet::from_dirs(None, Some(&room));
    assert_eq!(langs.invalid(), &[]);
    let inv = collect(
        &ts_repo(),
        &Options {
            room: Some(room),
            languages: Some(Arc::new(langs)),
            ..Options::default()
        },
    )
    .expect("collect with ruby");

    let report = file(&inv, "lib/report.rb");
    assert_eq!(report.lang, "ruby");
    assert_eq!(report.doc.as_deref(), Some("Prints a report."));
    let names: Vec<(&str, ItemKind)> = report
        .defines
        .iter()
        .map(|d| (d.name.as_str(), d.kind))
        .collect();
    assert_eq!(
        names,
        [("Report", ItemKind::Struct), ("render", ItemKind::Fn)]
    );
    assert!(has_edge(&inv, "lib/report.rb", "lib/format.rb", None));
    let format = file(&inv, "lib/format.rb");
    assert_eq!(format.defines[0].kind, ItemKind::Mod);
    assert_eq!(format.defines[1].name, "call");
}

#[test]
fn resolve_import_handles_dotted_and_swapped_extensions() {
    let tracked: HashSet<String> = [
        "pkg/a/b.py",
        "pkg/a/__init__.py",
        "pkg/c.py",
        "web/src/x.ts",
        "inc/util.h",
        "inc/main.c",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let py = ["py".to_owned()];
    let roots = [".".to_owned()];
    // `from .b import x` inside pkg/a, `from ..c import y`, absolute dotted `pkg.a.b`.
    assert_eq!(
        resolve_import("pkg/a/m.py", ".b", &py, &roots, None, &tracked).as_deref(),
        Some("pkg/a/b.py")
    );
    assert_eq!(
        resolve_import("pkg/a/m.py", "..c", &py, &roots, None, &tracked).as_deref(),
        Some("pkg/c.py")
    );
    assert_eq!(
        resolve_import("x.py", "pkg.a.b", &py, &roots, None, &tracked).as_deref(),
        Some("pkg/a/b.py")
    );
    assert_eq!(
        resolve_import("x.py", "pkg.a", &py, &roots, None, &tracked).as_deref(),
        Some("pkg/a/__init__.py")
    );
    // ESM style `./x.js` that is really x.ts.
    let ts = ["ts".to_owned()];
    assert_eq!(
        resolve_import("web/src/y.ts", "./x.js", &ts, &[], Some("web"), &tracked).as_deref(),
        Some("web/src/x.ts")
    );
    // A bare file name with its extension stays a file name.
    let c = ["c".to_owned(), "h".to_owned()];
    assert_eq!(
        resolve_import("inc/main.c", "util.h", &c, &[], None, &tracked).as_deref(),
        Some("inc/util.h")
    );
    assert_eq!(
        resolve_import("inc/main.c", "stdio.h", &c, &[], None, &tracked),
        None
    );
}

#[test]
fn collects_roomia_workspace_end_to_end() {
    let inv = collect(&repo_root(), &Options::default()).expect("collect repo");

    assert_eq!(inv.parse_failures, Vec::new());
    assert!(inv.edges.iter().all(|e| e.from != e.to));
    let unique_mods: HashSet<&str> = inv.modules.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(unique_mods.len(), inv.modules.len());

    assert!(inv.crates.iter().any(|c| c.name == "roomia-core"));
    assert!(inv.crates.iter().any(|c| c.name == "roomia-cli"));
    assert!(inv.crates.iter().any(|c| c.name == "roomia-app"));

    // Modules include crate and nested folder titles with ` › `.
    assert!(
        inv.modules
            .iter()
            .any(|m| m.title == "roomia-core" && m.is_crate)
    );
    assert!(inv.modules.iter().any(|m| m.title == "roomia-core › vault"));

    // Real intra-crate and cross-crate edges resolve.
    assert!(has_edge(
        &inv,
        "crates/roomia-core/src/vault.rs",
        "crates/roomia-core/src/vault/index.rs",
        None
    ));
    assert!(inv.edges.iter().any(|e| {
        e.from.starts_with("crates/roomia-cli/") && e.to.starts_with("crates/roomia-core/")
    }));

    // Big files (>900 lines) get outlines.
    let adapter = inv
        .files
        .iter()
        .find(|f| f.path == "crates/roomia-core/src/adapter.rs")
        .expect("adapter.rs present");
    assert!(adapter.lines > OUTLINE_MIN_LINES);
    assert!(!adapter.outline.is_empty());

    // Settings, screens and programs populated from the real repository.
    assert!(
        inv.settings
            .iter()
            .any(|s| s.file == "profiles/standard.toml")
    );
    assert!(
        inv.settings
            .iter()
            .any(|s| s.file == "room.toml" && s.table == "merge")
    );
    assert!(
        inv.screens
            .iter()
            .any(|s| s.kind == ScreenKind::Tab && s.name == "Memory tab")
    );
    assert!(inv.programs.iter().any(|p| p.name == "claude"));
    assert!(inv.programs.iter().any(|p| p.name == "codex"));
}

use std::process::Command;

fn git_output(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

// Keep in sync with `roomia_core::stage::CURRENT` in `crates/roomia-core/src/stage.rs`
// (verified by `crates/roomia-cli/tests/status.rs`).
const STAGE_LABEL: &str = "Prototype";

// The facts `roomia update check` compares with the newest release, as the app embeds them.
include!("../roomia-core/build_facts.rs");

fn main() {
    emit_git_facts();
    let version = format!("{} ({STAGE_LABEL})", env!("CARGO_PKG_VERSION"));
    if let (Some(root), Some(head)) = (
        git_output(&["rev-parse", "--show-toplevel"]),
        git_output(&["rev-parse", "--git-path", "HEAD"]),
    ) {
        println!(
            "cargo:rerun-if-changed={}",
            std::path::Path::new(&root).join(head).display()
        );
    }
    if let (Some(root), Some(reference)) = (
        git_output(&["rev-parse", "--show-toplevel"]),
        git_output(&["symbolic-ref", "--quiet", "HEAD"]),
    ) && let Some(path) = git_output(&["rev-parse", "--git-path", &reference])
    {
        println!(
            "cargo:rerun-if-changed={}",
            std::path::Path::new(&root).join(path).display()
        );
    }
    let hash = git_output(&["rev-parse", "--short", "HEAD"]).filter(|hash| !hash.is_empty());
    let version = hash.map_or_else(|| version.to_owned(), |hash| format!("{version} {hash}"));
    println!("cargo:rustc-env=ROOMIA_CLI_VERSION={version}");

    // Windows gives the main thread 1 MiB of stack, and a debug build of the CLI needs more.
    // Ask for the 8 MiB that Linux and macOS give it.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let stack = match std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
            Ok("msvc") => "/STACK:8388608",
            _ => "-Wl,--stack,8388608",
        };
        println!("cargo:rustc-link-arg-bin=roomia={stack}");
    }
}

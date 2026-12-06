# First-contact improvements

- Set workspace packages to `2.4.12-prototype`; inherited version and Rust version in the root and app workspaces and updated both lockfiles.
- Set MSRV to Rust 1.89. Edition 2024 requires 1.85, but Clippy found standard file-locking APIs used by the project that were stabilized in 1.89.
- Set `roomia --version` and `-V` to print `roomia V2p.4.12 (prototype)` with the short Git hash when available; the build script silently omits it when Git is unavailable.
- Missing executables now get a clear install message, including Arch and Debian/Ubuntu bubblewrap commands. Auto-routing with no installed agents lists all seven searched CLIs and points to README.
- Focused route, executable-error and CLI status tests passed; `cargo clippy --workspace --all-targets -- -D warnings` passed. `cargo fmt` was run.
- `cargo test --workspace` could not pass: 47 MCP integration tests failed, mostly because this host cannot create nested bubblewrap namespaces (`ENOSPC`); 62 passed. Some fixtures also expect provider CLIs unavailable here.
- App check was also attempted and stops at an existing unhandled `Kind::Role` match in `app/roomia-app/src/views/approvals.rs`. Project notes/board/minutes and the vault draft were inaccessible due to permission denial, so the requested vault draft report was not written.

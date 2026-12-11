# roomia-git PKGBUILD draft: notes

This folder is a draft. Nothing is published from it. The PKGBUILD builds the
`roomia` CLI and ships the channel plugin directory, from the `main` branch.
It does not build the graphical app in `app/`.

## Dependencies and why each is there

Build (`makedepends`):

- `cargo` and `rust`: the workspace sets `rust-version = "1.89"` and edition
  2024 (`Cargo.toml` at the repo root, `[workspace.package]`).
- `git`: the source is a git clone, and `crates/roomia-cli/build.rs` runs git
  to stamp the version into the binary. It is the only build script in the
  workspace.
- `gcc`/`make` are not listed: `INSTALL.md` says a C toolchain is needed to
  build the dependencies, and makepkg already requires `base-devel`, which
  provides them.

Runtime (`depends`):

- `git`: job checkouts are git worktrees (`INSTALL.md`, "Required"), and the
  core shells out to git throughout (for example
  `crates/roomia-core/src/vault.rs`, `crates/roomia-core/src/merge_queue.rs`).
- `bubblewrap`: headless calls are wrapped in it by default at the fixed path
  `/usr/bin/bwrap` (`INSTALL.md`, "Required";
  `crates/roomia-core/src/platform/linux.rs`, `const BWRAP`). Open question
  for the leader: a trusted room can set the sandbox off, so this could move
  to `optdepends` if a hard dependency feels too strong.

Optional (`optdepends`, never hard dependencies):

- The agent CLIs, one entry each: `claude-code`, `codex`, `opencode`,
  `copilot`, `cursor-agent`, `devin`, `agy`. Roomia finds each on `PATH` by
  the executable name in the table in `INSTALL.md` ("Optional: the agent
  CLIs") and runs it with the user's own login; it reads no credential
  files. At least one leader CLI is needed to do anything (`claude`,
  `codex`, `agy`, `opencode` or `copilot` can lead; `cursor` and `devin`
  only take delegated calls).
- `github-cli` (`gh`): reads the Copilot quota with `gh api
  copilot_internal/user` (`crates/roomia-core/src/quota/copilot.rs`). Without
  it, Copilot quota falls back to a local ledger.
- `wl-clipboard` (`wl-copy`) and `xclip`: copy the handoff text
  (`crates/roomia-cli/src/handoff.rs` tries them in that order).
- The `local` agent also needs a user-provided `llm-local` control command
  (`INSTALL.md`); there is no Arch package for it that I know of, so it is
  not in `optdepends`.

Installed files:

- `/usr/bin/roomia`, from `target/release/roomia` (the `[[bin]] roomia` in
  `crates/roomia-cli/Cargo.toml`; `INSTALL.md` installs it the same way).
- `/usr/share/roomia/channel-plugin/`, the `channel-plugin/` directory
  (marketplace and plugin JSON only). The binary also embeds these files and
  writes its own copy to `~/.local/share/roomia/channel-plugin` at run time
  (`crates/roomia-cli/src/providers/claude_code/channel_plugin.rs`), so this
  shipped copy is for reference or manual installation. Leader: decide
  whether to keep it.
- `/usr/share/licenses/roomia-git/LICENSE` (`GPL-3.0-only`, from `LICENSE`
  and `Cargo.toml`).

## What was left out and why

- The app in `app/`: a separate workspace (excluded in the root `Cargo.toml`)
  using GPUI. Its Wayland/X11/font/Vulkan libraries are listed in the
  desktop-app section of `INSTALL.md` and are not needed by the CLI.
- `pkg-config`, `openssl`, `cmake`: nothing in `Cargo.toml`,
  `crates/*/Cargo.toml` or `Cargo.lock` needs them for the Linux build. The
  `-sys` crates in the lockfile are for other platforms (windows, wasm,
  macOS, Haiku), and `linux-raw-sys` is pure Rust bindings. The `cc` crate in
  the lockfile comes in only through `iana-time-zone-haiku`, which is not
  built on Linux.
- `cargo test` in `check()`: the suite needs no network after `cargo fetch
  --locked` and no agent logins (tests use fake CLIs), and CI runs it
  (`.github/workflows/ci.yml`). It is left out because it roughly doubles
  the compile time and parts of it probe for bubblewrap user namespaces and
  skip or run depending on the host (`INSTALL.md`, "Tests"). Add
  `check() { cargo test --frozen --release --all; }` by hand if wanted.
- `ps`/`procps-ng`: on Linux the process code reads `/proc`; the `ps`
  fallback is `cfg(not(target_os = "linux"))` only.
- `systemd`: `README.md` calls it optional, but I found no systemd use in
  the CLI or core code under `crates/`.
- `scripts/check-doc.sh`: a development doc checker, not part of the install.
- `glibc`/`gcc-libs`: not listed; the Rust binary links base system
  libraries. Check with `namcap`/`ldd` and add them if namcap asks.
- README/INSTALL docs: not installed; the package ships the binary, the
  plugin directory and the LICENSE only.

## What the leader must verify with makepkg

1. The source URL. It should be the output of `git remote get-url origin`
   with no token in it. I had no shell here, so the PKGBUILD uses the public
   clone URL printed in `site/index.html` and `site/copy.toml`
   (`https://github.com/MatMoreiraG/roomia.git`, branch `main`). Confirm
   that matches the remote, and that the repo and branch are public.
2. A full build, preferably in a clean chroot (`archbuild` or plain
   `makepkg -si`): `cargo fetch --locked` in `prepare()` needs network at
   build time; `cargo build --frozen --release` in `build()`; and `pkgver()`
   both with tags (`git describe`) and without (commit count fallback).
   The placeholder `pkgver` gets replaced by `pkgver()` on the first run.
3. The Rust version in the repos must satisfy `rust-version = "1.89"`.
4. `namcap` on the PKGBUILD and on the built package. In particular: check
   that every `optdepends` package name exists and provides the executable
   named in its description (the agent CLI names are my best guess), and
   settle any `glibc`/`gcc-libs` dependency warnings.
5. `pacman -Ql roomia-git` shows only `/usr/bin/roomia`,
   `/usr/share/roomia/channel-plugin/...` and the LICENSE; and
   `pacman -Ql bubblewrap` shows `/usr/bin/bwrap`, the path the code uses.
6. Smoke test the installed binary: `roomia --help` (there is no
   `--version` flag; see `INSTALL.md`), then `roomia init` and `roomia
   quota` in a scratch directory. A real delegated call needs a logged-in
   agent CLI and is not part of the packaging test.
7. Before any AUR upload: add a Maintainer line, generate `.SRCINFO`, and
   decide the open points above (bubblewrap hard or optional, the shipped
   plugin copy, and whether to add `check()`).

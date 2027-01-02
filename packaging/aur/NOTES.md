# roomia AUR packages: notes

This folder is the package source. It is not on the AUR yet: new registrations there are paused. Until then it is built from the repository with `makepkg -si` in this folder (see INSTALL.md).

## What the packages build

One split package (`pkgbase=roomia`), built from the `main` branch, makes two
packages:

- `roomia-cli`, the CLI: `depends=(bubblewrap git)`. It installs
  `/usr/bin/roomia` and `/usr/bin/roomia-plugin-host` from the root workspace
  (`crates/*`), the `/usr/share/roomia/channel-plugin/` directory (the binary
  embeds the same files and writes its own copy at run time, so this copy is
  for reference or manual installation), `README.md` and `INSTALL.md` in
  `/usr/share/doc/roomia-cli/`, and `LICENSE` (`GPL-3.0-only`) in
  `/usr/share/licenses/roomia-cli/`.
- `roomia`, the desktop app: `depends=(roomia-cli fontconfig freetype2 libx11
  libxcb libxkbcommon libxkbcommon-x11 vulkan-icd-loader wayland)`. It installs
  `/usr/bin/roomia-app` from the `app/` workspace (GPUI),
  `/usr/share/applications/roomia-app.desktop` from
  `packaging/roomia-app.desktop`, the icons
  `/usr/share/icons/hicolor/scalable/apps/roomia.svg` from `assets/icon.svg`
  and `/usr/share/icons/hicolor/512x512/apps/roomia.png` from `assets/icon.png`
  (512x512, checked with `file`), and `LICENSE` in
  `/usr/share/licenses/roomia/`.

The binaries go in `/usr/bin` because the app looks for `roomia` next to itself
first, then on `PATH` (`app/roomia-app/src/state/leader.rs`), and both look for
`roomia-plugin-host` the same way. To install only the CLI, build here with
`makepkg -s` and install the `roomia-cli` package file with `pacman -U`; the
build still compiles the app.

The packages conflict with `roomia-cli-git` and `roomia-git`, the names earlier
drafts used.

The names have no `-git` suffix although the source is the `main` branch. The
AUR asks for that suffix on packages built from a branch, so before publishing
either point `source` at a release tag or add the suffix back.

`prepare()` runs `cargo fetch --locked` for both manifests (the app one also
clones GPUI at the revision pinned in `app/Cargo.toml`). `build()` runs
`cargo build --release --locked` for each workspace with its own
`CARGO_TARGET_DIR` under `$srcdir` (`target-cli` and `target-app`), so the
two never share a target dir. There is no `check()`: the merge queue gate and
CI run the tests.

## The update button

The app's About page has a disabled Update button. `ROOMIA_PACKAGE_MANAGER`
names the package manager that built the app: the button's tooltip then reads
"Updates are handled by NAME" instead of "Coming later". `build()` sets it to
`pacman` for the app build (`app/roomia-app/src/state/updates.rs`). The app only
reports the name; it downloads nothing and replaces nothing. A build without
the variable (plain `cargo`, the GPUI development build) keeps "Coming later".

## Dependencies

Runtime (`depends`), per package:

- `roomia-cli`: `git` (job checkouts are git worktrees) and `bubblewrap`
  (roomia calls `/usr/bin/bwrap` and sandboxes headless calls by default;
  `INSTALL.md`; `crates/roomia-core/src/platform/linux.rs`).
- `roomia`: `roomia-cli`, plus `fontconfig`, `freetype2`, `wayland`,
  `libxcb`, `libx11`, `libxkbcommon` (the app libraries from the Arch path in
  `INSTALL.md`, Path A, step 5), `libxkbcommon-x11` (a separate Arch package),
  and `vulkan-icd-loader` (the Vulkan loader, named in the same step; the GPU
  driver is left to the user, since it depends on the card).

Build (`makedepends`):

- `rust>=1.89`: `rust-version` in both `Cargo.toml` files. The Arch `rust`
  package is well past 1.89 and provides `cargo`.
- `git`: the git source, the version stamp in `crates/roomia-cli/build.rs`,
  and the GPUI git dependency.
- `pkgconf`: in the `INSTALL.md` app list.
- `gcc` and `make` come from `base-devel`, which makepkg assumes.
- The app libraries are repeated here: makepkg does not install the `depends`
  of the individual packages before building.

Optional (`optdepends`): the agent CLIs (`claude-code`, `codex`, `opencode`,
`copilot`, `cursor-agent`, `devin`, `agy`), `github-cli` for the Copilot
quota, `wl-clipboard` or `xclip` for copying the handoff text, and
`cargo-nextest` for the merge gate of Rust projects.

## How to test it

- In a clean chroot with devtools: `extra-x86_64-build` from this folder, or
  `makechrootpkg -c -r "$CHROOT"` with a chroot made by `mkarchroot`.
- Or copy `PKGBUILD` to a fresh empty folder and run `makepkg -si` there.
- Then run `namcap PKGBUILD` and `namcap roomia-*.pkg.tar.zst`, check
  `pacman -Ql roomia-cli` and `pacman -Ql roomia`, run `roomia --help`, run an
  installed plugin with `roomia plugin run`, and start `roomia-app` from the
  application menu to see the icon and the desktop entry.

The build needs network in `prepare()`, and the GPUI clone and app build
take a long time.

## How to publish it to the AUR

1. Settle the name first (see "What the packages build").
2. The AUR package lives in its own git repo, named after `pkgbase`:
   `git clone ssh://aur@aur.archlinux.org/roomia.git` (an AUR account with an
   SSH key is needed; cloning a name that does not exist yet creates it on the
   first push).
3. Copy `PKGBUILD` and `.SRCINFO` into that repo. Nothing else is needed: the
   desktop file and icons come from the source clone.
4. Replace the placeholder Maintainer line with the real maintainer.
5. After every change to the PKGBUILD, regenerate the metadata with
   `makepkg --printsrcinfo > .SRCINFO` and commit both files together. The
   AUR rejects a push whose `.SRCINFO` is missing or out of date.
6. `git push` to the AUR remote.

## Not verified

- No makepkg run at all: not `makepkg`, not `makepkg --printsrcinfo`, not
  `namcap`. `.SRCINFO` was written by hand in the makepkg format, so
  regenerate it with `makepkg --printsrcinfo > .SRCINFO` before publishing.
- The Arch app package list. `INSTALL.md` marks it as an unproven
  equivalent of the Ubuntu list CI uses.
- Whether GPUI needs more build tools in a clean chroot (for example a
  shader compiler or `clang`) than the `INSTALL.md` list.
- Whether `rust>=1.89` is satisfied when `rustup` provides `rust` instead of
  the Arch `rust` package, since `rustup` may provide it without a version.
- `vulkan-icd-loader` as a hard dependency; it could move to `optdepends`
  if the GL fallback is enough.
- The `optdepends` package names for the agent CLIs.
- The source URL and that the repo and `main` branch are public.
- The desktop file was not checked with `desktop-file-validate`.

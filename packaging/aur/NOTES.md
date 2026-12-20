# roomia-git AUR packages: notes

This folder is the package source. It is not on the AUR yet: new registrations there are paused. Until then it is built from the repository with `makepkg -si` in this folder (see INSTALL.md).

## What the packages build

One split package (`pkgbase=roomia-git`), built from the `main` branch, makes
two packages:

- `roomia-cli-git`, the CLI: `provides=(roomia-cli)`,
  `conflicts=(roomia-cli)`, `depends=(bubblewrap git)`. It installs
  `/usr/bin/roomia` from the root workspace (`crates/*`), the
  `/usr/share/roomia/channel-plugin/` directory (the binary embeds the same
  files and writes its own copy at run time, so this copy is for reference or
  manual installation), `README.md` and `INSTALL.md` in
  `/usr/share/doc/roomia-cli-git/`, and `LICENSE` (`GPL-3.0-only`) in
  `/usr/share/licenses/roomia-cli-git/`.
- `roomia-git`, the desktop app: `provides=(roomia)`, `conflicts=(roomia)`,
  `depends=(roomia-cli-git fontconfig freetype2 libx11 libxcb libxkbcommon
  vulkan-icd-loader wayland)`. It installs `/usr/bin/roomia-app` from the
  `app/` workspace (GPUI), `/usr/share/applications/roomia-app.desktop` from
  `packaging/roomia-app.desktop`, and the icons
  `/usr/share/icons/hicolor/scalable/apps/roomia.svg` from `assets/icon.svg`
  and `/usr/share/icons/hicolor/512x512/apps/roomia.png` from `assets/icon.png`
  (512x512, checked with `file`).

Both binaries go in `/usr/bin` because the app looks for `roomia` next to
itself first, then on `PATH` (`app/roomia-app/src/state/leader.rs`).
`roomia-git` depends on `roomia-cli-git` so the app always has its leader CLI.
Users who want only the CLI can still build it from the repo with cargo
(`INSTALL.md`).

The names keep the `-git` suffix while the packages build the `main` branch.
When the first tagged release exists, the packages become `roomia-cli` and
`roomia`, built from the tag.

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

- `roomia-cli-git`: `git` (job checkouts are git worktrees) and `bubblewrap`
  (roomia calls `/usr/bin/bwrap` and sandboxes headless calls by default;
  `INSTALL.md`; `crates/roomia-core/src/platform/linux.rs`).
- `roomia-git`: `roomia-cli-git`, plus `fontconfig`, `freetype2`, `wayland`,
  `libxcb`, `libx11`, `libxkbcommon` (the app libraries from the Arch path in
  `INSTALL.md`, Path A, step 5), and `vulkan-icd-loader` (the Vulkan loader,
  named in the same step; the GPU driver is left to the user, since it depends
  on the card).

Build (`makedepends`):

- `rust>=1.89`: `rust-version` in both `Cargo.toml` files. The Arch `rust`
  package is well past 1.89 and provides `cargo`.
- `git`: the git source, the version stamp in `crates/roomia-cli/build.rs`,
  and the GPUI git dependency.
- `pkgconf`: in the `INSTALL.md` app list.
- `gcc` and `make` come from `base-devel`, which makepkg assumes.
- The app libraries are not repeated here: makepkg installs `depends` before
  building, so they are present for the build.

Optional (`optdepends`): the agent CLIs (`claude-code`, `codex`, `opencode`,
`copilot`, `cursor-agent`, `devin`, `agy`), `github-cli` for the Copilot
quota, and `wl-clipboard` or `xclip` for copying the handoff text.

## How to test it

- In a clean chroot with devtools: `extra-x86_64-build` from this folder, or
  `makechrootpkg -c -r "$CHROOT"` with a chroot made by `mkarchroot`.
- Or copy `PKGBUILD` to a fresh empty folder and run `makepkg -si` there.
- Then run `namcap PKGBUILD` and `namcap roomia-cli-git-*.pkg.tar.zst
  roomia-git-*.pkg.tar.zst`, check `pacman -Ql roomia-cli-git` and
  `pacman -Ql roomia-git`, run `roomia --help`, and start `roomia-app` from
  the application menu to see the icon and the desktop entry.

The build needs network in `prepare()`, and the GPUI clone and app build
take a long time.

## How to publish it to the AUR

1. The AUR package lives in its own git repo:
   `git clone ssh://aur@aur.archlinux.org/roomia-git.git` (an AUR account
   with an SSH key is needed; cloning a name that does not exist yet creates
   it on the first push).
2. Copy `PKGBUILD` and `.SRCINFO` into that repo. Nothing else is needed: the
   desktop file and icons come from the source clone.
3. Replace the placeholder Maintainer line with the real maintainer.
4. After every change to the PKGBUILD, regenerate the metadata with
   `makepkg --printsrcinfo > .SRCINFO` and commit both files together. The
   AUR rejects a push whose `.SRCINFO` is missing or out of date.
5. `git push` to the AUR remote.

## Not verified

- No makepkg run at all: not `makepkg`, not `makepkg --printsrcinfo`, not
  `namcap`. `.SRCINFO` was written by hand in the makepkg format, so
  regenerate it with `makepkg --printsrcinfo > .SRCINFO` before publishing.
- The Arch app package list. `INSTALL.md` marks it as an unproven
  equivalent of the Ubuntu list CI uses.
- Whether Arch's `libxkbcommon` includes the `libxkbcommon-x11` library the
  app links (`INSTALL.md` flags the same doubt). If the build or start fails
  on it, check `pacman -Ql libxkbcommon | grep x11` and add the package that
  provides it to `depends`.
- Whether GPUI needs more build tools in a clean chroot (for example a
  shader compiler or `clang`) than the `INSTALL.md` list.
- Whether `rust>=1.89` is satisfied when `rustup` provides `rust` instead of
  the Arch `rust` package, since `rustup` may provide it without a version.
- `vulkan-icd-loader` as a hard dependency; it could move to `optdepends`
  if the GL fallback is enough.
- The `optdepends` package names for the agent CLIs.
- The source URL and that the repo and `main` branch are public.
- The desktop file was not checked with `desktop-file-validate`.

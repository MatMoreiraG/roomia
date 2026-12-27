#!/bin/sh
# Installs roomia and roomwrap, the sandbox roomia needs on macOS. Run it from a clone:
#
#     sh packaging/macos/install.sh
#
# Both go to cargo's bin folder, so roomia finds roomwrap next to itself.
# ROOMWRAP_REV=<40 hex digits> builds another roomwrap commit than the pinned one.
set -eu

# The same commit as packaging/windows/install.ps1; change both together.
rev=${ROOMWRAP_REV:-fc86091779e678534626750c3a45f6cdf8bfdd5f}
repo_url=https://github.com/MatMoreiraG/roomwrap.git

die() {
    echo "install.sh: $*" >&2
    exit 1
}

[ "$(uname -s)" = Darwin ] || die "this script is for macOS; see INSTALL.md"
command -v git >/dev/null 2>&1 || die "git was not found; run: xcode-select --install"
command -v cargo >/dev/null 2>&1 || die "cargo was not found; install Rust with rustup: https://rustup.rs"

# Never a branch or a tag: both can be moved.
case $rev in
    *[!0-9a-f]*) die "ROOMWRAP_REV must be a full commit hash, not '$rev'" ;;
esac
[ "${#rev}" -eq 40 ] || die "ROOMWRAP_REV must be a full commit hash, not '$rev'"

repo=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
[ -f "$repo/crates/roomia-cli/Cargo.toml" ] || die "$repo is not a roomia checkout"

# Chosen here and passed with --root, so both land in the same folder whatever a cargo config says.
root=${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}
bin=$root/bin

echo "Installing roomia..."
cargo install --locked --root "$root" --path "$repo/crates/roomia-cli"
echo "Installing roomwrap ($rev)..."
cargo install --locked --root "$root" --git "$repo_url" --rev "$rev" --force roomwrap

[ -x "$bin/roomia" ] && [ -x "$bin/roomwrap" ] || die "cargo install did not leave roomia and roomwrap in $bin"

found=$(command -v roomia || true)
if [ -z "$found" ]; then
    echo "Warning: $bin is not on PATH. Add it and open a new terminal." >&2
elif [ "$found" != "$bin/roomia" ]; then
    echo "Warning: PATH finds $found before $bin/roomia." >&2
fi

"$bin/roomia" --version
echo 'roomia and roomwrap are installed. See "Path D: macOS" in INSTALL.md for what does not work yet.'

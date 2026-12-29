#!/bin/sh
# Installs roomia, its plugin host, the desktop app and roomwrap, the sandbox roomia needs on
# macOS. Run it from a clone:
#
#     sh packaging/macos/install.sh [--skip-app]
#
# All go to cargo's bin folder, so roomia finds roomwrap next to itself and the app finds roomia
# and roomia-plugin-host next to itself. The app also gets ~/Applications/roomia.app, which only
# starts the installed roomia-app; --skip-app leaves the app and its bundle out.
# ROOMWRAP_REV=<40 hex digits> builds another roomwrap commit than the pinned one.
set -eu

# The same commit as packaging/windows/install.ps1; change both together.
rev=${ROOMWRAP_REV:-fc86091779e678534626750c3a45f6cdf8bfdd5f}
repo_url=https://github.com/MatMoreiraG/roomwrap.git

die() {
    echo "install.sh: $*" >&2
    exit 1
}

skip_app=false
for arg in "$@"; do
    case $arg in
        --skip-app) skip_app=true ;;
        *) die "unknown argument '$arg'; the only one is --skip-app" ;;
    esac
done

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
# Absolute, so the bundle's launcher, which runs from the home folder, finds the same files.
case $root in /*) ;; *) root=$PWD/$root ;; esac
bin=$root/bin

# The app's bundle. Checked before building, so a roomia.app this script did not make stops the
# install before the long build, and is never replaced.
apps=$HOME/Applications
bundle=$apps/roomia.app
id=dev.roomia.app
ours() {
    [ ! -L "$bundle" ] && [ -d "$bundle" ] &&
        [ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$bundle/Contents/Info.plist" 2>/dev/null)" = "$id" ]
}
if [ "$skip_app" = false ] && { [ -e "$bundle" ] || [ -L "$bundle" ]; } && ! ours; then
    die "$bundle exists and was not made by this script; move it away and run again"
fi

echo "Installing roomwrap ($rev)..."
cargo install --locked --root "$root" --git "$repo_url" --rev "$rev" --force roomwrap
echo "Installing roomia..."
cargo install --locked --root "$root" --path "$repo/crates/roomia-cli"
cargo install --locked --root "$root" --path "$repo/crates/roomia-plugin-host"
if [ "$skip_app" = true ]; then
    [ -e "$root/bin/roomia-app" ] &&
        echo "Warning: --skip-app leaves the older roomia-app in $root/bin and $bundle as they were; remove both or run without --skip-app." >&2
else
    echo "Installing the desktop app..."
    cargo install --locked --root "$root" --path "$repo/app/roomia-app"
fi

for name in roomia roomwrap roomia-plugin-host; do
    [ -x "$bin/$name" ] || die "cargo install did not leave $name in $bin"
done

if [ "$skip_app" = false ]; then
    [ -x "$bin/roomia-app" ] || die "cargo install did not leave roomia-app in $bin"
    # A bundle Finder, Launchpad and Spotlight can open. It holds no copy of the app: its one
    # program starts the roomia-app just installed, from the home folder, so the app finds
    # roomia and roomia-plugin-host next to that file.
    # Made next to the old bundle and moved into place, so a failure leaves the old one whole.
    mkdir -p -- "$apps"
    new=$(mktemp -d "$apps/.roomia.app.XXXXXX")
    mkdir -- "$new/Contents" "$new/Contents/MacOS"
    cat >"$new/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key><string>roomia</string>
    <key>CFBundleIdentifier</key><string>$id</string>
    <key>CFBundleName</key><string>roomia</string>
    <key>CFBundlePackageType</key><string>APPL</string>
</dict>
</plist>
PLIST
    # Finder starts apps with a bare PATH, so the launcher goes through the user's login shell,
    # which adds the folders their agent CLIs are in. The path goes in single-quoted, each '
    # written as '\''.
    quoted=$(printf "%s" "$bin/roomia-app" | sed "s/'/'\\\\''/g")
    cat >"$new/Contents/MacOS/roomia" <<LAUNCHER
#!/bin/sh
cd "\$HOME" || exit 1
case \${SHELL:-} in */zsh | */bash) login=\$SHELL ;; *) login=/bin/zsh ;; esac
exec "\$login" -lc 'exec "\$0" "\$@"' '$quoted' "\$@"
LAUNCHER
    chmod 755 "$new" "$new/Contents/MacOS/roomia"
    if [ -e "$bundle" ] || [ -L "$bundle" ]; then
        ours || { rm -rf -- "$new"; die "$bundle changed while installing; move it away and run again"; }
        rm -rf -- "$bundle"
    fi
    mv -- "$new" "$bundle"
    echo "Added roomia to $apps."
fi

found=$(command -v roomia || true)
if [ -z "$found" ]; then
    echo "Warning: $bin is not on PATH. Add it and open a new terminal." >&2
elif [ "$found" != "$bin/roomia" ]; then
    echo "Warning: PATH finds $found before $bin/roomia." >&2
fi

"$bin/roomia" --version
echo 'roomia is installed. See "Path D: macOS" in INSTALL.md for what does not work yet.'

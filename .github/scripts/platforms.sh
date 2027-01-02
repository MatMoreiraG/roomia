#!/usr/bin/env bash
# Decides whether a pull request needs the Windows and macOS jobs.
#
# Reads the changed paths, NUL-separated, on stdin and prints `windows=true|false` and
# `macos=true|false`. The lists below name the only paths that can let a job skip; any other
# path, including ones added later, runs both jobs. A path is listed only when that job neither
# compiles nor reads it, so skipping the job cannot hide a failure there. Text scans of the
# sources give the same answer on every system and still run in the Linux jobs.
#
# Pull requests only: pushes to main (and every other event) run everything before this script
# is consulted. The workflow also runs everything when the list of changes is empty or cannot
# be read.
set -euo pipefail

# Neither Windows nor macOS builds or reads these.
skips_both() {
  case "$1" in
    site/* | docs/* | bench/* | spikes/* | fuzz/*) return 0 ;;
    README.md | INSTALL.md | REFERENCES.md | LICENSE | crates/NOTES.md) return 0 ;;
    packaging/aur/* | packaging/roomia-app.desktop) return 0 ;;
    scripts/plugin-build/* | .github/workflows/plugin-build.yml) return 0 ;;
    # Compiled only under cfg(target_os = "linux").
    crates/roomia-platform/src/linux.rs | crates/roomia-core/src/platform/linux.rs) return 0 ;;
  esac
  return 1
}

# Windows does not build or read these.
skips_windows() {
  case "$1" in
    # cfg(target_os = "macos") and cfg(unix).
    crates/roomia-platform/src/macos.rs | crates/roomia-platform/src/unix.rs) return 0 ;;
  esac
  return 1
}

# macOS does not build or read these.
skips_macos() {
  case "$1" in
    # cfg(windows) only. roomia-core's platform/windows.rs is also built for tests everywhere,
    # so it is not listed.
    crates/roomia-platform/src/windows.rs) return 0 ;;
    # The macOS job builds the roomwrap the installer pins, so a new pin runs it too.
    packaging/windows/install.ps1) return 1 ;;
    # The rest of the installer is checked only in the Windows job.
    packaging/windows/*) return 0 ;;
  esac
  return 1
}

# Whether every system can check the path out. A name Windows or macOS cannot write (a
# reserved device name, a colon, a trailing dot, a long path) fails there at checkout, so such a
# path runs both jobs wherever it is.
portable() {
  local part base
  [ "${#1}" -lt 200 ] || return 1
  [[ "$1" =~ ^[A-Za-z0-9._/-]+$ ]] || return 1
  local IFS=/
  for part in $1; do
    # .gitattributes and .gitmodules change how every system checks files out.
    case "$part" in '' | *. | .gitattributes | .gitmodules) return 1 ;; esac
    base=${part%%.*}
    case "${base^^}" in CON | PRN | AUX | NUL | COM[0-9] | LPT[0-9]) return 1 ;; esac
  done
}

windows=false
macos=false
count=0
while IFS= read -r -d '' path; do
  count=$((count + 1))
  if ! portable "$path"; then
    windows=true
    macos=true
  elif ! skips_both "$path"; then
    skips_windows "$path" || windows=true
    skips_macos "$path" || macos=true
  fi
done

if [ "$count" -eq 0 ]; then
  windows=true
  macos=true
fi

echo "windows=$windows"
echo "macos=$macos"

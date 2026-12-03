#!/bin/sh
# Usage: scripts/check-doc.sh deliverables/docs/<draft>.md...
# Run from the workspace root. Prints every backticked identifier (4+ characters) of a draft
# that never appears as a word in the Rust sources under crates/, and exits 1 if any is missing
# or a draft does not exist. `Type::method` is checked as `method`.
set -eu
[ "$#" -gt 0 ] || { echo "usage: $0 DRAFT.md..." >&2; exit 2; }
[ -d crates ] || { echo "run from the workspace root (no crates/ here)" >&2; exit 2; }
status=0
for f in "$@"; do
  echo "== $f"
  if [ ! -f "$f" ]; then
    echo "  missing draft: $f"
    status=1
    continue
  fi
  missing=$(grep -o '`[A-Za-z_][A-Za-z0-9_:]*' "$f" | tr -d '`' | sed 's/.*:://' | sort -u |
    while read -r id; do
      [ ${#id} -ge 4 ] || continue
      grep -rqw --include='*.rs' -- "$id" crates || echo "  missing: $id"
    done)
  if [ -n "$missing" ]; then
    echo "$missing"
    status=1
  fi
done
exit "$status"

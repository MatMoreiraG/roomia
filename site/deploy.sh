#!/usr/bin/env bash
# Publishes the site to the web server over SSH. Needs no tools on the server but tar.
# Nothing is deleted there: files are overwritten, files that no longer exist stay.
#
#   ROOMIA_SITE_HOST=user@host ROOMIA_SITE_KEY=~/.ssh/key site/deploy.sh
#
# ROOMIA_SITE_ROOT is the folder the web server serves (default /var/www/roomia).
set -euo pipefail

host="${ROOMIA_SITE_HOST:?set ROOMIA_SITE_HOST, for example user@example.org}"
root="${ROOMIA_SITE_ROOT:-/var/www/roomia}"
key="${ROOMIA_SITE_KEY:-}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

ssh_opts=(-o BatchMode=yes)
if [ -n "$key" ]; then
  ssh_opts+=(-i "$key" -o IdentitiesOnly=yes)
fi

"$here/apply-copy.sh" >/dev/null

cd "$here"
tar czf - \
  --exclude='app-memory-graph-2.webp' \
  index.html style.css favicon.svg globe.js \
  changelog.html docs.html faq.html forum.html plugins.html plugins.js robots.txt sitemap.xml assets translations \
  | ssh "${ssh_opts[@]}" "$host" "tar xzf - -C '$root'"

echo "published to $host:$root"

#!/usr/bin/env bash
# Rebuilds the release list in changelog.html from the p<N>.<N>.<N> tags. An annotated tag
# supplies its own text (the first line of its message); older lightweight tags use `say` or the commit subject.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
repo=https://github.com/MatMoreiraG/roomia
declare -A say=(
  [p3.11.0]="Local model setup check and a guide to set it up"
  [p3.10.0]="Sign-in screen with one button per provider"
  [p3.9.0]="New room dialog with a profile picker"
  [p3.8.0]="AUR package and install guide"
  [p3.0.0]="The memory vault becomes the third front"
)
esc() { local s=$1; s=${s//&/\&amp;}; s=${s//</\&lt;}; s=${s//>/\&gt;}; printf '%s' "$s"; }
front() { case $1 in p1) echo "CLI and MCP";; p2) echo "Desktop app";; p3) echo "Memory";; *) echo "Other";; esac; }
items=''
while IFS="|" read -r tag date kind subject; do
  text=${say[$tag]:-$subject}
  [[ $kind == tag && -n $subject ]] && text=$subject
  items+="        <li><a class=\"rel-tag\" href=\"$repo/releases/tag/$tag\">$tag</a><span class=\"rel-front\">$(front "${tag%%.*}")</span><span class=\"rel-text\">$(esc "$text")</span><time datetime=\"$date\">$date</time></li>"$'\n'
done < <(git for-each-ref --sort=-creatordate --sort=-version:refname --format='%(refname:short)|%(creatordate:short)|%(objecttype)|%(contents:subject)' 'refs/tags/p[0-9]*' | sort -t'|' -k2,2r -s)
out=$(awk -v items="$items" '
  /<!-- releases:start -->/ { print; printf "%s", items; skip=1; next }
  /<!-- releases:end -->/ { skip=0 }
  !skip { print }' changelog.html)
printf '%s\n' "$out" > changelog.html

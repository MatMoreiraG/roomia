#!/usr/bin/env bash
# Flat TOML basic strings; plain-text HTML slots. No runtime text loading.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
declare -A copy used
entry='^"([a-z0-9_.-]+)"[[:space:]]*=[[:space:]]*"(.*)"[[:space:]]*$'
fail() { printf '%s\n' "$*" >&2; exit 1; }
while IFS= read -r line || [[ -n $line ]]; do
  [[ $line =~ ^[[:space:]]*(#|$) ]] && continue
  [[ $line =~ $entry ]] || fail "Invalid flat TOML entry: $line"
  key=${BASH_REMATCH[1]} raw=${BASH_REMATCH[2]} value=''
  [[ ! -v copy[$key] ]] || fail "Duplicate key: $key"
  while [[ -n $raw ]]; do
    char=${raw:0:1} raw=${raw:1}
    if [[ $char == \\ ]]; then
      char=${raw:0:1} raw=${raw:1}
      case $char in
        n) char=$'\n';; r) char=$'\r';; t) char=$'\t';;
        b) char=$'\b';; f) char=$'\f';; '"'|'\') ;;
        *) fail "Unsupported escape in $key (use literal UTF-8 for Unicode)";;
      esac
    elif [[ $char == '"' ]]; then
      fail "Unescaped quote in $key"
    fi
    value+=$char
  done
  value=${value//&/\&amp;} value=${value//</\&lt;} value=${value//>/\&gt;}
  copy[$key]=$value
done < copy.toml
rest=$(<index.html) result=''
slot='(<([a-z][a-z0-9]*)[^>]* data-copy="([^"]+)"[^>]*>)([^<]*)(</[a-z][a-z0-9]*>)'
while [[ $rest =~ $slot ]]; do
  whole=${BASH_REMATCH[0]} open=${BASH_REMATCH[1]} tag=${BASH_REMATCH[2]}
  key=${BASH_REMATCH[3]} close=${BASH_REMATCH[5]}
  [[ $close == "</$tag>" ]] || fail "Mismatched tag in $key"
  [[ -v copy[$key] ]] || fail "Missing copy: $key"
  result+=${rest%%"$whole"*}$open${copy[$key]}$close
  rest=${rest#*"$whole"} used[$key]=1
done
for key in "${!copy[@]}"; do
  [[ -v used[$key] ]] || fail "No plain-text HTML slot for $key"
done
# Validate everything before replacing the page; preserve index.html permissions.
tmp=$(mktemp ./index.html.XXXXXX)
trap 'rm -f -- "$tmp"' EXIT
printf '%s\n' "$result$rest" > "$tmp"
cat -- "$tmp" > index.html

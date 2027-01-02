#!/usr/bin/env bash
# Runs fuzz/run.sh on stand-ins for a fuzz target: a crash must fail the run, and must not show.
set -euo pipefail
cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export CARGO_TARGET_DIR=$tmp RUNNER_TEMP=$tmp
bin=$tmp/x86_64-unknown-linux-gnu/release/manifest
mkdir -p "$(dirname "$bin")"

# expect STATUS WORDS SCRIPT: what run.sh returns and says when the target does SCRIPT.
expect() {
  printf '#!/bin/sh\n%s\n' "$3" > "$bin"
  chmod +x "$bin"
  status=0
  said=$(fuzz/run.sh manifest 1 2>&1) || status=$?
  if [ "$status" != "$1" ] || [[ $said != *"result: $2"* ]] || [[ $said == *secret* ]]; then
    printf 'target: %s\nstatus: %s\n%s\n' "$3" "$status" "$said"
    exit 1
  fi
}
line='echo "#12: cov: 3 ft: 4 corp: 5 secret"'
expect 0 'no crash, hang or memory over the limit, but under the 8' "$line"
expect 1 FAILED "$line; echo secret >&2; exit 77"
expect 1 FAILED "$line; echo secret > $tmp/fuzz/timeout-abc; exit 70"
[[ $said == *"exit code 70"*"1 timeout"* ]]
expect 1 FAILED "$line; kill -SEGV \$\$"
expect 1 FAILED 'echo secret'
echo ok

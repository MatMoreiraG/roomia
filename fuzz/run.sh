#!/usr/bin/env bash
# fuzz/run.sh TARGET SECONDS: fuzz one built target on every core and print what the review
# record needs. Fails on a crash, a hang, memory use over 2 GB or a run that measured nothing,
# saying only which of them: the libFuzzer log and the input stay in $RUNNER_TEMP/fuzz.
set -euo pipefail
target=$1 seconds=$2
out=${RUNNER_TEMP:-$(mktemp -d)}/fuzz
mkdir -p "$out/corpus"
status=0
# Every input of `archive` and `log` is written to files, so keep them in memory.
TMPDIR=/dev/shm /usr/bin/time -o "$out/cpu" -f '%U %S' \
  "$(cd fuzz && cargo metadata --no-deps --format-version 1 | jq -r .target_directory)/x86_64-unknown-linux-gnu/release/$target" \
  -fork="$(nproc)" -max_total_time="$seconds" -max_len=65536 -timeout=25 -rss_limit_mb=2048 \
  -ignore_crashes=0 -ignore_timeouts=0 -ignore_ooms=0 -artifact_prefix="$out/" \
  "$out/corpus" "fuzz/corpus/$target" > "$out/log" 2>&1 || status=$?
cpu=$(tail -1 "$out/cpu" | awk '{ printf "%.2f", ($1 + $2) / 3600 }')
last=$(grep -aoE '^#[0-9]+: cov: [0-9]+ ft: [0-9]+ corp: [0-9]+' "$out/log" | tail -1 || true)
counts=$(grep -aoE 'oom/timeout/crash: [0-9]+/[0-9]+/[0-9]+' "$out/log" | tail -1 || true)
kind=$(find "$out" -maxdepth 1 -type f -name '*-*' | sed -E 's|.*/([a-z]+)-.*|\1|' | sort | uniq -c | xargs)
echo "- target: $target"
echo "- commit: $(git rev-parse HEAD)"
echo "- CPU hours: $cpu"
echo "- inputs run, coverage, corpus: ${last:-none}"
echo "- first corpus: $(cat fuzz/corpus/"$target"/* | sha256sum | cut -c1-16)"
if [ "$status" != 0 ] || [ -z "$last" ]; then
  echo "- stopped with: exit code $status, ${counts:-no counts}, kept inputs: ${kind:-none}"
  echo "- result: FAILED, stopped early or ran nothing. The private report has the reason"
  exit 1
fi
if awk "BEGIN { exit $cpu >= 8 }"; then
  echo "- result: no crash, hang or memory over the limit, but under the 8 CPU hours of the gate"
else
  echo "- result: no crash, hang or memory over the limit"
fi

# Phase 1 core

Run from the repo root with Cargo. For builds that keep compiler output under the allowed paths, set
`CARGO_TARGET_DIR=crates/roomia-core/target`.

```sh
cargo run -- init
cargo run -- quota
cargo run -- call codex "Review the board" --model MODEL --timeout 600
cargo run -- open codex
```

Use `--room DIR` to select the room directory. It defaults to `./room`. Headless commands run in that directory
with stdin closed. Each adapter locks its room session for the duration of a call. The room replaces the
session map atomically under a separate lock and serializes cost and minutes appends. Cost entries record the
requested model when supplied. The leader owns the minutes.

Quota percentages show usage. Codex searches rollout files newest by modification time and takes the final
rate-limit record from the first matching file. Claude reads the latest observed rate-limit event from
`claude-rate.json` in the room. agy estimates weekly usage from input and output counts using the spike's rates
and weekly anchor. The reader uses the input count as reported. An active 429 in `agy-quota.json` overrides the
estimate. No reader launches a provider.

Codex uses the exec transport. The app-server, MCP server, UI, and PTY lifecycle are deferred. The open command
prints a shell command for use from the room directory. Linux foreground lookup and group signaling are available
through the platform trait. Tests use synthetic data and don't launch provider CLIs.

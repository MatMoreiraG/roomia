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

Codex uses the exec transport. The app-server, UI, and PTY lifecycle are deferred. The open command
prints a shell command for use from the room directory. Linux foreground lookup and group signaling are available
through the platform trait. Tests use synthetic data and don't launch provider CLIs.

## MCP server

Initialize the room with `roomia --room <dir> init`, then configure the leader to launch
`roomia --room <dir> mcp`. Use absolute paths in client configurations. The server speaks
newline-delimited JSON-RPC over stdio and negotiates the initialize-based MCP revisions
`2024-11-05`, `2025-03-26`, `2025-06-18`, and `2025-11-25`.

- `room_status {n?}` reads the board, last `n` minutes entries in chronological order (default 20),
  installed adapters on PATH, and stored session IDs.
- `call_agent {agent, task, model?}` runs a headless turn in the agent's persistent session, returns the
  reply, session ID, token counts, and elapsed seconds, and appends a summary to the minutes.
  It refuses calls when a 5-hour or weekly reading is at least 95% exact or starts at 95% or higher.
- `quota {agent?}` returns the CLI's quota readings with reset timestamps and age in seconds.
  Omit `agent` to read all adapters.
- `append_minutes {author, text}` records a decision under a single-line author name.
- `write_board {text}` replaces the board.
- `open_command {agent}` returns a shell command to run from the room directory.

The supported agent names are `codex`, `claude`, `agy` and `opencode`. Data results are JSON in MCP text
content. Commands and errors are plain text. `call_agent` can run for minutes and uses the adapter's
600-second process timeout. Allow extra time in the leader's MCP tool timeout for room operations
and any wait for the agent's session lock.

**Claude Code**

```sh
claude mcp add roomia -- <abs path>/roomia --room <dir> mcp
```

Replace the placeholders and quote paths containing spaces. Set `MCP_TOOL_TIMEOUT=660000` in the
leader's environment to allow 11 minutes. [Claude Code environment variables](https://code.claude.com/docs/en/env-vars)

**Codex** in `~/.codex/config.toml`

```toml
[mcp_servers.roomia]
command = "/absolute/path/to/roomia"
args = ["--room", "/absolute/path/to/room", "mcp"]
tool_timeout_sec = 660
```

`tool_timeout_sec` is in seconds. [Codex MCP configuration](https://developers.openai.com/codex/mcp)

**Gemini CLI** in `~/.gemini/settings.json`

```json
{
  "mcpServers": {
    "roomia": {
      "command": "/absolute/path/to/roomia",
      "args": ["--room", "/absolute/path/to/room", "mcp"],
      "timeout": 660000
    }
  }
}
```

Gemini CLI uses `timeout` in milliseconds. [Gemini CLI configuration](https://geminicli.com/docs/reference/configuration/#mcpservers)

For Antigravity CLI (`agy`), use the same `mcpServers` structure in
`~/.gemini/config/mcp_config.json` or `<workspace>/.agents/mcp_config.json`, with
`"timeoutSeconds": 660` as the timeout setting. [Antigravity MCP configuration](https://antigravity.google/docs/mcp#antigravity-cli)

TODO: Add Claude adapter awareness of background sessions before resuming a session headlessly.

## Live test (2026-12-01, by the leader)
- **Codex as leader** (`codex exec -m gpt-6-luna`, server passed with `-c mcp_servers.roomia.*`): room_status →
  call_agent (codex worker, luna) → append_minutes, all completed in 29 s; the worker wrote
  `deliverables/hello.md`, minutes got both entries. Headless Codex needs
  `mcp_servers.roomia.default_tools_approval_mode="approve"` (values: auto, prompt, writes, approve), otherwise:
  "MCP tool call requires approval, but approval policy is never". Also set `tool_timeout_sec` (call_agent is slow).
- **Claude as leader** (`claude -p --mcp-config … --allowedTools mcp__roomia__room_status mcp__roomia__quota`):
  read the room and quotas correctly.
- Follow-ups: quota JSON should say the unit (`used_percent`); the Claude rate-limit cache should be per user
  (account-wide quota), not per room — a new room shows "no rate-limit data".

## OpenCode adapter (free models)

Added after the benchmark showed free models pass well-specified tasks (bench/RESULTS.md, suites v1 and v2), so the
leader can route junior work there and save paid quotas. `opencode run --standalone --format json [--session ID]
[--model provider/model]`; the room dir is also passed as `PWD` because OpenCode reads its project dir from `$PWD`.
Text = all `text` events joined; usage = sum of `step_finish` tokens (reasoning counted as output); an `error` event
becomes the call error. No quota to read: shown as plan "free". No `--auto`, so a permission request outside the room
is not auto-approved (not yet checked whether OpenCode refuses it or waits until the timeout).
Live test 2026-12-01 with `opencode/deepseek-v4.1-flash-free`: two calls kept the same session (it recalled a word
from the first), ~5 s each, costs logged with cache reads.

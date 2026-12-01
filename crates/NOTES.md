# Phase 1 core

Run from the repo root with Cargo. For builds that keep compiler output under the allowed paths, set
`CARGO_TARGET_DIR=crates/roomia-core/target`.

```sh
cargo run -- init
cargo run -- quota
cargo run -- route "Review the architecture" --tier senior
cargo run -- call auto "Format the board"
cargo run -- call codex "Review the board" --model MODEL --timeout 600
cargo run -- open codex
```

Use `--room DIR` to select the room directory. It defaults to `./room`. Headless commands run in that directory
with stdin closed. Each adapter locks its room session for the duration of a call. The room replaces the
session map atomically under a separate lock and serializes cost and minutes appends. Cost entries record the
requested model when supplied. The leader owns the minutes.

Quota percentages show usage. Codex searches rollout files newest by modification time and takes the final
rate-limit record from the first matching file. Claude and agy share account-wide observations across rooms
through `$XDG_CACHE_HOME/roomia` (with `~/.cache/roomia` as the fallback). Each reader compares the shared and
legacy room records by observation time and prefers the shared record on ties. Legacy Claude records can use
`written_at`. File modification time is used when a file has no explicit observation time. Expired Claude
windows show zero usage, as with Codex. agy estimates weekly usage from the reported input and output counts
using the spike's rates and weekly anchor. An active 429 in the newest agy record overrides the estimate.
No quota reader launches a provider.

Codex uses the exec transport. The app-server, UI, and PTY lifecycle are deferred. The open command
prints a shell command for use from the room directory. Linux foreground lookup and group signaling are available
through the platform trait. Tests use synthetic data and don't launch provider CLIs.

## Routing

Edit `routing.toml` in the room to set each adapter's tiers, enabled flag, and weight. Initialization
writes a commented template and preserves edits. Existing rooms can use built-in defaults until the
file is created. The parser supports the template's adapter tables, comments, booleans, decimal
weights, and quoted tier arrays, including multiline arrays and trailing commas.

Routing ranks installed, enabled adapters that match the requested or inferred tier. It uses the
high end of each quota range, skips adapters with at least 90% used in the 5-hour window or 95%
weekly, and sorts by descending weight, then descending weekly headroom per remaining day. When
weekly usage is known but the reset is missing, routing assumes seven days. Unknown weekly usage
gets unlimited headroom, represented by null in the MCP ranking. Complete ties sort by agent name.

`roomia route` and MCP `route` only report a decision. `roomia call auto` calls the first pick.
MCP auto calls retry the next ranked adapter after a junior call error, with at most two attempts.
Senior auto calls make one attempt. Auto failures are recorded in the minutes. An explicitly
requested MCP model is passed unchanged to each attempted adapter.

## MCP server

Initialize the room with `roomia --room <dir> init`, then configure the leader to launch
`roomia --room <dir> mcp`. Use absolute paths in client configurations. The server speaks
newline-delimited JSON-RPC over stdio and negotiates the initialize-based MCP revisions
`2024-11-05`, `2025-03-26`, `2025-06-18`, and `2025-11-25`.

- `room_status {n?}` reads the board, last `n` minutes entries in chronological order (default 20),
  installed adapters on PATH, stored session IDs, and quotas.
- `route {task, tier?}` returns the chosen agent, reason, and ranked candidates.
- `call_agent {task, agent?, tier?, model?}` runs a headless turn in the agent's persistent session, returns the
  reply, session ID, token counts, and elapsed seconds, and appends a summary to the minutes.
  Omitting `agent` or passing `"auto"` uses routing. Named calls retain their quota guard, which
  refuses a 5-hour or weekly reading of at least 95% exact or a range starting at 95% or higher.
- `quota {agent?}` returns the CLI's quota readings with reset timestamps and age in seconds.
  Omit `agent` to read all adapters. This tool and `room_status` use `used_percent` for exact
  readings and `used_percent_low` and `used_percent_high` for ranges, with values from 0 to 100.
- `append_minutes {author, text}` records a decision under a single-line author name.
- `write_board {text}` replaces the board.
- `open_command {agent}` returns a shell command to run from the room directory.

The supported agent names are `codex`, `claude`, `agy`, `opencode` and `local`. Data results are JSON in MCP text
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

## OpenCode adapter (free models)

Added after the benchmark showed free models pass well-specified tasks (bench/RESULTS.md, suites v1 and v2), so the
leader can route junior work there and save paid quotas. `opencode run --standalone --format json [--session ID]
[--model provider/model]`; the room dir is also passed as `PWD` because OpenCode reads its project dir from `$PWD`.
Text = all `text` events joined; usage = sum of `step_finish` tokens (reasoning counted as output); an `error` event
becomes the call error. No quota to read: shown as plan "free". Every headless call merges `permission.external_directory = "deny"` into `OPENCODE_CONFIG_CONTENT`. This denies access through OpenCode file tools. Bubblewrap also restricts direct filesystem writes by shell tools.
Live test 2026-12-01 with `opencode/deepseek-v4.1-flash-free`: two calls kept the same session (it recalled a word
from the first), ~5 s each, costs logged with cache reads.

### OpenCode worker sandbox

Linux headless OpenCode calls require `/usr/bin/bwrap` with working user namespaces by default.
Bubblewrap mounts the host filesystem read-only, provides private device, process and temporary
filesystems, and keeps network access. The room and OpenCode's standard data, cache and state
directories are writable. The routing file is mounted read-only inside the sandbox so the
worker cannot change its sandbox mode. The adapter creates the default routing file in older
rooms that lack it and creates missing data, cache and state directories.
The standard config directory is writable when present. Symlinks within these OpenCode paths are
rejected during setup. Custom XDG locations outside the writable mounts remain read-only.

Set `sandbox = "off"` under `[opencode]` in the room's `routing.toml` to disable bubblewrap.
Use `sandbox = "best-effort"` to allow an unsandboxed call when the setup probe fails, or
`sandbox = "required"` to fail closed. A failed worker call is never rerun without the sandbox.
The OpenCode permission setting applies in all three modes. The sandbox applies to headless workers.
The interactive command printed by `roomia open opencode` is intended for the human operator.
Codex, Claude and agy keep their existing permission systems. Apply the wrapper to agy later if
it turns out to have no sandbox of its own.
Live check 2026-12-01 (deepseek-v4.1-flash-free through `roomia call opencode`): a shell write to `~/.cache/...`
failed with "read-only file system"; a write to `deliverables/` inside the room succeeded.

## Local adapter and backlog worker

`roomia call local` uses OpenCode with the default model `local/local`, the same headless sandbox
settings, and a separate `local` session key. It checks `llm-local ok`, probes
`http://127.0.0.1:8085/health`, and runs `llm-local start` when the server is unhealthy.
Override the executable with `ROOMIA_LOCAL_CTL` or `Config::local_ctl`. During a headless local
call the adapter rechecks the gate about once per second. If the gate closes it kills the
OpenCode process group and asks the helper to stop the server. The helper manages the server
between calls. Routing gives local unlimited headroom, skips it when the gate is closed, and
defaults to junior weight 2. OpenCode remains at weight 3.

```sh
roomia backlog add "Review completed deliverables" --repeat
roomia backlog add "Format the board" --agent auto --verify 'test -s board.md'
roomia worker --max-hours 4
```

The worker processes regular `backlog/*.md` files in ascending filename order. Put any
`agent:`, `verify:`, and `repeat:` headers before a blank line. Files without headers default
to local. `backlog add` supplies timestamped names. Repeats get a fresh timestamp and keep a
stable log file, including when manually named queue entries require an extra sort prefix.
Verification runs in the room with `/bin/sh`, the worker's permissions, and a ten-minute timeout.
A task succeeds when its agent succeeds and any verification exits zero. The outcome includes
the last 40 lines of combined verification output. Each completed run adds a dated minutes
entry and writes the same summary to stderr.

The worker holds an exclusive room lock until exit. Empty queues and local tasks waiting for
power are checked again every 60 seconds. `--once` runs at most one task, exits on an empty
queue, and waits if the next task needs local power. `--max-hours` limits when new tasks can
start. On Linux, SIGINT and SIGTERM stop further work and let an in-flight task finish and
record its outcome. Agent and verification subprocess timeouts kill their process groups.

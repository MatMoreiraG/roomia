# Core notes

- [Routing](#routing)
- [MCP](#mcp)
  - [Claude Code](#claude-code)
  - [Codex](#codex)
  - [Gemini CLI and Antigravity](#gemini-cli-and-antigravity)
    - [Status line](#status-line)
- [Background calls](#background-calls)
- [Call prompts](#call-prompts)
- [Call sessions and cost](#call-sessions-and-cost)
- [OpenCode](#opencode)
- [Local and backlog](#local-and-backlog)

Run from the repo root. Set `CARGO_TARGET_DIR=crates/roomia-core/target` to keep build output there.

```sh
cargo run -- init
cargo run -- quota
cargo run -- route "Review the architecture" --tier senior
cargo run -- call auto "Format the board"
cargo run -- call codex "Review the board" --model MODEL --timeout 600
cargo run -- open codex
```

`--room DIR` defaults to `./room`. Use `init --workspace W` to store a separate project directory in `room.toml`. Headless commands run in the workspace, which defaults to the room, with stdin closed and hold the adapter's session lock. A separate lock protects atomic session-map replacement. Cost and minutes appends are serialized. Costs include the requested model when supplied. The leader owns the minutes.

Quota percentages show usage. Codex takes the final rate-limit record from the newest matching rollout by mtime. Claude and agy limits belong to the account, not the room, so their last readings live in `$XDG_CACHE_HOME/roomia` (or `~/.cache/roomia`). Older rooms kept a copy inside the room; whichever reading is newer wins. Expired Claude and Codex windows show zero. agy estimates weekly use from input/output counts, the spike's rates and the weekly anchor. An active 429 in the newest record overrides the estimate. Readers and synthetic tests launch no provider CLIs.

Codex uses exec. The app-server, UI and PTY lifecycle are deferred. `open` prints a command to run in the workspace. The platform trait provides Linux foreground lookup and group signaling.

## Routing

Init writes a commented `routing.toml` and preserves edits. Rooms without it use built-in defaults. Adapter tables support comments, enabled booleans, decimal weights and quoted tier arrays, including multiline arrays and trailing commas.

Calls use the explicit model first, then the agent model in `routing.toml`, then the adapter default. New rooms set OpenCode to `opencode/deepseek-v4.1-flash-free`, and route output shows the model for each candidate.

Set `args = ["--search"]` or `effort = "high"` under an agent in `routing.toml`. Extra arguments also apply to `open`, so use flags that work in both modes if you use both. The CLI `--effort` and MCP `effort` override the agent setting. Choose `low`, `medium`, `high`, `xhigh`, or `max`. Codex, Claude, and agy pass effort to the CLI. OpenCode and local select a model variant. OpenCode without a selected model keeps its CLI default and records why effort was ignored in `costs.log`. Jobs and cost entries record the requested effort.

Routing only looks at installed, enabled adapters that take the task's tier (given, or guessed from the task text). It skips anything at 90% of its 5 h window or 95% of the week, reading ranges by their high end, then sorts by weight and, for equal weights, by how much weekly quota is left per remaining day. If usage is known but the reset time isn't, it assumes seven days. With no reading at all, free and local models count as unlimited and paid ones go to the end of the list, since an unread quota could be nearly gone (headroom is null in MCP).

`roomia route` and MCP `route` report the pick. `roomia call auto` calls the first. Over MCP, a failed junior call on `auto` is retried once with the next candidate; senior calls aren't retried. Failures are written to the minutes, and an explicit `model` is passed unchanged to every attempt.

## MCP

Run `roomia --room <dir> init`, then register `roomia --room <dir> mcp` with absolute paths. Stdio uses newline-delimited JSON-RPC. Supported revisions are `2024-11-05`, `2025-03-26`, `2025-06-18` and `2025-11-25`, negotiated at initialize.

- `room_status {n?}` returns the workspace path, board, last `n` minutes entries in order (default 20), adapters on PATH, stored session IDs and quotas.
- `route {task, tier?}` returns the pick, reason and ranking.
- `call_agent {task, agent?, tier?, model?, effort?, timeout?, estimate?, background?, continue?}` returns a reply with job ID, session ID and usage, or a background job ID. `estimate` is in minutes. Omit agent or use `"auto"` for routing. Named calls refuse either window at 95% exact or a range starting at 95%.
- `cost {since?, by?}` shows recorded usage by job or agent.
- `quota {agent?}` returns readings, resets and age in seconds. Omit agent for all. This and `room_status` use `used_percent` or `used_percent_low` and `used_percent_high`, from 0 to 100.
- `append_minutes {author, text}` takes a single-line author. `write_board {text}` replaces the board. `open_command {agent}` returns a command to run in the workspace.

Names are `codex`, `claude`, `agy`, `opencode` and `local`. Data is JSON inside MCP text content. Commands and errors are plain text.

### Claude Code

```sh
claude mcp add roomia -- <abs path>/roomia --room <dir> mcp
```

Replace placeholders and quote paths with spaces. Set `MCP_TOOL_TIMEOUT=660000` for 11 min. [Environment variables](https://code.claude.com/docs/en/env-vars)

### Codex

In `~/.codex/config.toml`, set the timeout in seconds.

```toml
[mcp_servers.roomia]
command = "/absolute/path/to/roomia"
args = ["--room", "/absolute/path/to/room", "mcp"]
tool_timeout_sec = 660
```

[Codex MCP configuration](https://developers.openai.com/codex/mcp)

### Gemini CLI and Antigravity

Section 6 of the [Google Antigravity Terms of Service](https://antigravity.google/terms) permits using the unmodified Antigravity CLI headlessly through its supported interface. Keep Antigravity credentials and OAuth tokens inside its runtime. Do not modify or bypass the runtime or use it as a raw model proxy. Do not share one subscription across users.

If you prefer to run Gemini yourself, use MCP `gemini_handoff` or `roomia handoff gemini "Describe the task"`. Open agy and paste the returned line. Roomia tracks the handoff until the result file appears under `deliverables/handoff/`.

In `~/.gemini/settings.json`, set `timeout` in milliseconds.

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

For agy, use the same structure in `~/.gemini/config/mcp_config.json` or `<workspace>/.agents/mcp_config.json` with `"timeoutSeconds": 660`. [Gemini CLI configuration](https://geminicli.com/docs/reference/configuration/#mcpservers), [Antigravity MCP configuration](https://antigravity.google/docs/mcp#antigravity-cli)

On 2026-12-01, `codex exec -m gpt-6-luna` with `-c mcp_servers.roomia.*` ran `room_status`, `call_agent` and `append_minutes` in 29 s. The worker wrote `deliverables/hello.md` and both minutes entries landed. Headless Codex needs `mcp_servers.roomia.default_tools_approval_mode="approve"` (options `auto`, `prompt`, `writes`, `approve`) to avoid "MCP tool call requires approval, but approval policy is never". Set `tool_timeout_sec` for slow calls.

`claude -p --mcp-config … --allowedTools mcp__roomia__room_status mcp__roomia__quota` read both successfully. Claude still needs to check for a background session before headless resume.

#### Status line

Add this to Claude Code’s `settings.json` to show recent room jobs and share the leader’s rate limits with Roomia.

```json
{"statusLine":{"type":"command","command":"roomia statusline","refreshInterval":5}}
```

To append jobs to an existing script, read stdin once with `input=$(cat)`. Pipe `printf '%s\n' "$input"` to the existing renderer and then pipe it again to `roomia statusline`. Remove `exec` from the first renderer so the shell can run both. Use `--no-color` for plain text or `--room PATH` to specify the room explicitly.

The line shows up to four jobs and a `+N` count. Blue means working, orange means past the estimate, green means done, and red means failed or timed out. Set the estimate in minutes with `--estimate` or MCP `estimate`. Roomia falls back to the median of the agent’s last ten successful jobs, then to 80% of the configured timeout when there is one.

Set `keep_prompts` (default 5), `keep_minutes` (default 15), and `icons = "nerd"` or `"text"` under `[statusline]` in `~/.config/roomia/config.toml` or `room.toml`. The room wins per field. Completed jobs stay until either the prompt count or the timer from the first subsequent user prompt runs out. Failed jobs stay until their result is read, and a seen job disappears on the next user prompt. With no prompts, finished jobs stay visible.

The Nerd Font icons are OpenAI U+EC81 for Codex, Claude U+EC82, Google U+F02AD for Gemini, terminal U+F120 for OpenCode, desktop U+F108 for LM Studio, and microchip U+F2DB for llama.cpp. Text mode uses `cx`, `cl`, `gm`, `oc`, `lm`, and `ll`. Set `icon` under any agent to override its symbol. Set `[local] backend = "lmstudio"` in `routing.toml` to identify an LM Studio backend. The default is `"llamacpp"`.

## Background calls

On Linux, use `roomia call codex "Review the board" --background` or pass `background: true` to MCP `call_agent`. The runner survives MCP server exit. Calls to a busy agent wait for its session lock, including background jobs.

Set `mode`, `timeout`, and `hard_timeout` under `[calls]` in `room.toml` or under an agent such as `[codex]` in `routing.toml`. The default mode is `"sync"`. Output resets the idle `timeout`, which defaults to `"10m"` and can be overridden with `--timeout` or MCP `timeout`. The `hard_timeout` defaults to `"60m"` and still applies while the CLI is producing output. The estimate sets the status line color, and the call reply warns when it exceeds either timeout. When the CLI reports a session ID before a timeout, the job keeps it for `--continue`.

In `"auto"` mode, a hard timeout above `[calls].sync_limit` (default `"5m"`) runs in the background. Set `[mcp].max_block` in `room.toml` to move calls above that budget to the background even in sync mode. The budget uses hard timeouts and includes potential retries. Leave time for setup and session lock waits when setting the client’s tool timeout.

Use MCP `job_status {id?}`, `job_result {id}`, and `job_cancel {id}`, or run `roomia jobs`, `roomia job ID`, and `roomia job cancel ID`. Status shows the last 400 characters of progress by default. Set `[mcp].progress_chars` to change the limit for MCP or set it to zero to hide progress text. When a running job has produced no new output since its last status check in the same MCP connection, the reply gives only its elapsed time and reports no new output.

Run `roomia job wait ID [--timeout D]` with a full job ID or a unique prefix. It waits for the result and exits 0 on completion or 1 on failure, cancellation, or timeout. A wait timeout leaves the job running. The room’s `jobs/` directory stores the record, raw output, and completed reply.

## Call prompts

Set `notes` and `reply_lines` under `[calls]` in `room.toml` or per agent in `routing.toml`. The default `notes = "pointer"` adds one line with paths to `crates/NOTES.md`, the board, the minutes, and deliverables. Use `"brief"` to append the board’s Now and Decisions sections, or `"none"` to skip notes. The default `reply_lines = 5` asks for a short reply with details in files. Set it to zero to omit that instruction.

## Call sessions and cost

Calls start a fresh session by default, and each job records its session. Use `--continue` or MCP `continue: true` for the agent’s latest session. Pass a job ID or unique prefix to resume that job’s session with the same agent. Use `false` to force a fresh session. A resumed session gets a notice if its previous request was cancelled or timed out. `roomia open` uses the latest session in `sessions.json`.

Set `session` to `"fresh"` or `"continue"`, `max_context` to a token count (default 120,000, zero disables the cap), and `on_max_context` to `"fresh_summary"` or `"compact"`. Put these under `[calls]` in `room.toml` or override them per agent in `routing.toml`. Above the cap, the default starts fresh with excerpts from the prior task and reply and a Git diff stat. Compact mode keeps the session on Codex and on Claude versions with `--autocompact` at 100,000 tokens or more. Other cases use a fresh summary and record the reason in `costs.log`.

`roomia cost --since 1d --by agent` groups usage by agent. The default groups by job across the full log. The table shows input, cached input, output, the first and last measured prompt sizes, and the number of measured requests. The TOTAL row adds usage and steps across the displayed period. Codex keeps reported cumulative totals in the log and counts their per-call difference. Failed calls contribute usage when the adapter can recover it. Missing context and step counts display as a dash.

## OpenCode

The v1 and v2 benchmarks support routing well-specified junior work to free models (`bench/RESULTS.md`). Run `opencode run --standalone --format json [--session ID] [--model provider/model]` with the workspace as `PWD`. Join `text` events and sum `step_finish` tokens, counting reasoning as output. An `error` event fails the call. Quota shows plan "free". In the 2026-12-01 test, `opencode/deepseek-v4.1-flash-free` recalled a word across two ~5 s calls and logged cache reads.

Headless Linux calls default to `/usr/bin/bwrap` with working user namespaces. The host is read-only. Device, process and temp filesystems are private and network access stays on. The workspace, room and standard OpenCode data, cache, state and existing config directories are writable. Setup creates missing data, cache and state dirs and a default routing file for older rooms. It rejects symlinks in these paths. Custom XDG locations outside the mounts stay read-only. The routing file is read-only inside the sandbox. The live test rejected a shell write to `~/.cache/...` and allowed one in `deliverables/`.

Set `sandbox` under `[opencode]` in `routing.toml` to `"off"`, `"best-effort"` (fall back if setup fails) or `"required"` (fail closed). A failed call is never retried unsandboxed. All modes set `permission.external_directory` in `OPENCODE_CONFIG_CONTENT` to deny external directories except for a separate room. `roomia open opencode` is interactive. Other adapters use their own permissions.

## Local and backlog

`roomia call local` uses OpenCode's sandbox, model `local/local` and a separate `local` session. It checks `llm-local ok` and `http://127.0.0.1:8085/health` before running `llm-local start` if unhealthy. Override the helper with `ROOMIA_LOCAL_CTL` or `Config::local_ctl`. The helper manages the server between calls. During calls the adapter checks the gate about once per second. If it closes, the adapter kills the OpenCode process group and asks the helper to stop the server. Routing skips local when gated and gives it unlimited headroom with junior weight 2 (OpenCode is 3).

```sh
roomia backlog add "Review completed deliverables" --repeat
roomia backlog add "Format the board" --agent auto --verify 'test -s board.md'
roomia worker --max-hours 4
```

The worker holds an exclusive room lock and processes regular `backlog/*.md` files by ascending filename. Put `agent:`, `verify:` and `repeat:` headers before a blank line. No headers defaults to local. `backlog add` timestamps names. Repeats get a fresh timestamp and keep a stable log, even when manual names need a sort prefix.

Verification commands run in the workspace. They use `/bin/sh` under the worker's permissions and have a ten-minute timeout. Success requires agent success and any verification to exit zero. Keep the last 40 combined output lines. Each run writes a dated minutes summary and the same summary to stderr.

Empty queues and local power waits recheck every 60 s. `--once` runs at most one task, exits on an empty queue and waits if the next task needs local power. `--max-hours` limits new starts. On Linux, SIGINT and SIGTERM let the current task finish and record its outcome before exit. Agent and verification timeouts kill the process group.

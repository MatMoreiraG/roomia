# `roomia-core/src/adapters/claude.rs` – Maintainer Overview

## Purpose
The Claude adapter connects Roomia to the **Claude Code** CLI. It builds prompts, runs the CLI in headless or interactive mode, parses the JSON‑stream output, tracks usage metrics, handles quota caching, and surfaces rate‑limit errors.

## Main Flow
1. **Configuration** – `Claude(pub Config)` holds the generic `Config` (args, model, effort, env). The `build_footer` helper creates a build‑scratch message for senior roles.
2. **Command construction** – `Claude::headless_cmd` assembles the CLI command:
   * Adds resume ID, model, effort, compact flag.
   * Adds allowed/disallowed tools based on the caller’s `role` and sandbox requirement.
   * Adds the options of the worker folder before the routing args; without a worker login, only the role's instructions and the ones that leave the user's own `CLAUDE.md` out. See [worker-folders](worker-folders.md).
   * Appends the prompt and `--output-format stream-json`.
3. **Calling** – `Adapter::call` (implemented for `Claude`) invokes `adapter::call` which:
   * Determines sandbox necessity (`adapter::sandbox_required`).
   * Wraps the command with state directories (`state_dirs`).
   * Executes via `run_headless` with process limits.
4. **Event handling** – `run_headless` streams JSON events, feeding each to `on_event` which:
   * Caches rate‑limit events (`cache_rate_event`).
   * Updates usage metrics for the role.
5. **Parsing** – `parse` reads the full stdout, extracts the final `result` event, builds a `Turn` with:
   * `session_id`, `text`, `usage`, `metrics`, `shell_commands`.
   * Cargo verification commands that Claude reports as denied, added to the turn.
6. **Quota handling** – `refresh_quota` performs a minimal “ok” call to force a rate‑limit event, storing it via `cache_rate_event`.
7. **Error mapping** – `finish_output` converts CLI exit status and five‑hour limit rejections into `QuotaRefused` errors.
8. **Interactive mode** – `interactive_cmd` returns a `claude` command with `--resume <id>` for a live session.
9. **Quota reading** – `quota` reads the cached quota via `read_claude_account`.

## Important Types & Functions
- `struct Claude` – wrapper around `Config` implementing `Adapter`.
- `fn leader_session_exists(transcript: Option<&Path>, projects: Option<&Path>, id: &str) -> std::io::Result<bool>` – checks for an existing Claude session.
- `fn build_footer(scratch: BuildScratch, vars: &[&str]) -> String` – helper for senior role prompts.
- `fn refresh_quota(config: &Config) -> Result<()>` – forces a quota refresh.
- `fn supports_compact(room: &Room, limit: u64, config: &Config) -> bool` – detects `--autocompact` support.
- `fn claude_command(room: &Room) -> Command` – base CLI command with `--add-dir`.
- `fn cache_rate_event(cache: &Path, event: &Value) -> Result<()>` – extracts and stores a rate‑limit event.
- `fn result_text(event: &Value) -> Option<&str>` – extracts the result string from a `result` event.
- `fn assistant_text(event: &Value) -> impl Iterator<Item = &str>` – iterator over assistant text blocks.
- `fn parse(bytes: &[u8]) -> Result<Turn>` – parses the whole JSON‑lines stream into a `Turn`.
- `fn run_headless(cmd: Command, limits: ProcessLimits, session: &mut SessionRun, on_event: impl FnMut(&mut SessionRun, &Value, Option<MeasuredUsage>) -> Result<()>) -> Result<Turn>` – executes the CLI and streams events.
- `struct QuotaRefused` – error type for five‑hour quota exhaustion (contains `resets_at` and optional notes).
- `impl Adapter for Claude` – required methods:
  - `fn name(&self) -> &str` – returns "claude".
  - `fn call(&self, room: &Room, prompt: &str) -> Result<Turn>` – main entry point.
  - `fn interactive_cmd(&self, room: &Room) -> Option<Command>` – returns a resumable interactive command.
  - `fn quota(&self, room: &Room) -> Quota` – reads cached quota.

## What It Refuses & Why
`Claude::headless_cmd` turns the role into command-line flags:
- **Read-only roles**: `Edit`, `Write` and `NotebookEdit` go into `--disallowedTools`, so the agent cannot change files.
- **Roles without an unrestricted shell**: `Bash` and `Monitor` are denied too, because Claude's own read-only rules apply even when an allow list is passed.
- **Roles that may not delegate**: `Agent`, `Task` and `mcp__roomia__call_agent` are denied, so a called agent does not start others.
- **Cargo commands** are allowed in advance (`--allowedTools`) only when the call is sandboxed and the role's `preapproves_cargo` is true. Otherwise the flag is left out.

Errors a caller can see:
- `parse` fails when the output has no `result` event or when that event reports an error.
- `QuotaRefused` is returned when the five-hour window rejects the call.
- `refresh_quota` fails when the provider sends no rate-limit event.

## Example Caller
A function that already has a `Config` and an open `Room`:

```rust
fn ask(config: Config, room: &Room) -> Result<()> {
    let claude = Claude(config);
    let turn = claude.call(room, "Summarize src/lib.rs")?;
    println!("{}", turn.text);
    Ok(())
}
```

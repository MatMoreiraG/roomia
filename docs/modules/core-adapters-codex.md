# `adapters::codex`

Purpose: the adapter for the OpenAI Codex CLI. It builds the `codex exec` command line, runs it,
reads its JSON event stream and rollout session files into a `Turn`, and answers quota from the
account's rollouts and cache. `Codex` is a thin wrapper, `pub struct Codex(pub Config)`: every
per-account value (home, config dir, model, effort, extra args) lives in `Config`.

## The parts

- `Model` and `ReasoningLevel`: the account-local model catalog. `model_catalog(dir: &Path) -> Option<Vec<Model>>`
  opens `models_cache.json` under the account directory, drops empty slugs,
  sorts and dedups by slug; an absent or unreadable cache gives no restriction.
- `parse_debug_models(text: &str) -> Option<crate::models::Catalog>`: turns `codex debug models`
  output into picker metadata. It returns `None` if any slug or reasoning effort is not a valid
  model id.
- `LEAD_SESSIONS`: a `crate::leaders::SessionSupport` saying Codex cannot set a session id, can
  resume and fork by id, and shows a picker of this folder's sessions when no id is given.
- `Requests`: accumulates measured usage while a run streams. `observe(&mut self, event: &Value)`
  unwraps `event_msg` payloads and handles `model.request.completed`, `task_complete`/`error`
  (the provider's error text) and `token_count`. `measurement(&self) -> Option<MeasuredUsage>`
  returns values only once a step count is known and the running total has not outrun the final
  total.
- `refresh_quota(config: &Config) -> Result<()>` starts `codex app-server`, writes
  `APP_SERVER_REQUESTS` (initialize, initialized, `account/rateLimits/read`), parses the reply in
  `rate_limits_reply`, and caches the primary and secondary windows present in the reply with `cache_codex_rates`. No model is called and no
  stored credential is read; only the CLI's app-server answers.

## The main flow: `call`

`impl Adapter for Codex` provides `name` (returns `"codex"`), `call`, `interactive_cmd` and
`quota`. The order inside `call`:

1. `Self::sessions(config)` picks the rollout directory: `sessions` in the worker login when the call
   uses one, `config_dir/sessions` when a config dir is set, else `codex_sessions(&home)`.
2. If a resume id was given, `rollout(&sessions, id)` finds its file and the current length is kept
   as the `before` offset, so only records written during this run are counted.
3. `headless_cmd` builds the command (see the refusals below). It adds the options of
   the worker folder before the routing args and `resume`; without a worker login, only the role's
   instructions. See
   [worker-folders](worker-folders.md).
4. `adapter::role_command` wraps it for the sandbox.
5. On Linux, a read-only senior with no extra capabilities is a private review: a
   `review::Supervisor` is built for it; on the first output line (step 6) it gives the sandbox a disposable `$HOME/.codex` with only the resumed session copied in. bubblewrap mounts the account's login and `config.toml` read-only, and roomia never reads either.
6. `adapter::spawn_checked_observed` runs the child. In a private review every output line feeds the supervisor, and the line that
   starts it is consumed. The other lines are parsed as JSON: `session.observe(&event, "thread_id")`, `requests.observe(&event)`, and
   `role.check_usage` on each measured batch.
7. After exit the supervisor `finish`es; its bookkeeping error is kept on the session.
8. `parse` reads all of stdout into a `Turn`. On failure, `failure` looks for a `turn.failed`
   message and a failed status becomes "Codex reported a failed turn: ...". A failed private review
   reports the CLI exit status instead.
9. If the streamed metrics are incomplete, `rollout_requests(&path, offset)` fills `context_start`,
   `context_end`, `steps`, totals and usage from the session file.
10. `explain_failure` attaches the provider error and token counts to a failed `Result`; a
    successful `Turn` gets merged metrics and session totals.

`quota` calls `read_codex_account(&home, config_dir, Utc::now())`.

## What it refuses, and why

- `headless_cmd` uses `--sandbox read-only` when the role's scope is `ReadOnly` and it may not
  `Commit`; otherwise `workspace-write`.
- It adds the notes dir with `--add-dir` only when the role is absent or `room_writable` (#79: an
  extra writable root breaks Codex's own protected mount points in a read-only room).
- A role whose shell is not unrestricted gets `features.shell_tool=false`; a Linux private review
  sets `features.shell_tool=true` because it runs in disposable mounts.
- A role that may not delegate gets `features.multi_agent=false` and `features.multi_agent_v2=false`.
- A read-only call (`Config::read_only`, or a role scoped `ReadOnly` without `Commit`) also gets
  `features.apps=false` and `features.browser_use_external=false`: connected apps and
  account-level MCP tools can send room content to outside services. `allow_connected_apps =
  true` in the agent's routing.toml entry lifts this, and only in a trusted room (#279).
- `review::Supervisor` reads only a regular file with `nlink() == 1` and under `MAX_ROLLOUT`,
  validates the rollout name with `validate_name`, and refuses to replace existing session history.
- It bounds the scratch session tree to depth 3 and 256 entries and refuses a symlinked `sessions` or
  `config.toml` inside the account, because every input path in that tree is untrusted.

## One caller

```rust
fn review_command(
    adapter: &Codex,
    room: &Room,
    session: &SessionRun,
    role: &roomia_core::roles::Resolved,
) -> Command {
    adapter.headless_cmd(room, session, "Review the diff", Some(role))
}
```

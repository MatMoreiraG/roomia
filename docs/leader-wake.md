# Leader wake and idle mail

Two mechanisms get mail to a leader that has finished its turn:

- **Leader mail** (`crates/roomia-core/src/leader_mail.rs`, `mailbox.rs`, #159) is always on.
  Every job and spend event appends one message to `<room state>/mail/leader/`. MCP
  `awaitmail` and `roomia mail await` wait for it; `readmail` and `roomia mail read` return it
  and mark it read. While unread mail gates calls, every MCP tool except `readmail`,
  `job_cancel` and `awaitmail` answers with the mail instead of running. Unread mail that only
  holds provisional results does not gate: the MCP tool runs, returns that mail with its reply
  and marks it read.

- **The wake watcher** (`crates/roomia-core/src/wake.rs`, #301) only runs inside the desktop
  app (`app/roomia-app/src/state/wake.rs`). It delivers the fixed line
  `Mail is waiting in the leader mailbox; run readmail.` to an idle leader's exact session, so
  the leader starts a new turn without anyone typing. The CLI has no watcher: a leader started
  from a terminal learns how to wait from the wake instruction in its startup card
  (`leaders::wake_instruction`, `WakeClass` in `crates/roomia-core/src/leaders.rs`).

## App versus CLI

| | Desktop app | Plain CLI / MCP |
|---|---|---|
| Wake delivery | `WakeHost` ticks every `poll.wake_ms` (default 1000 ms) while a leader pane is live | None. No `wake::Watcher` is ever started |
| Codex | `codex queue --resume --thread <uuid> --message <WAKE_TEXT>` (`wake_codex.rs`) | The leader must run `roomia mail await` or awaitmail itself; the startup card says a background shell does not wake it |
| OpenCode | POST to the launch's private `opencode serve` loopback endpoint (`wake_opencode.rs`) | A finished background shell starts a new turn, so the card tells the leader to wait in a background shell |
| Claude Code | Registered but skipped by `wake::plan`: the finished-job channel owns it | The channel notice says `mail N`; without it, `roomia mail await` in a background shell |
| agy, Copilot | `WakeClass::Recurring`, never delivered by the watcher | Background-shell wait per the card |
| Devin | `WakeClass::CompletionBased`, never delivered | A background subagent whose only task is a foreground wait |
| Other programs | `WakeClass::Unavailable` | The card says to poll `room_status` and inbox instead of waiting |
| Idle notice | `idle, unread mail` pill after `leader.idle_mail_s` quiet seconds | Does not exist |
| Failure surface | `wake pending`, `wake failed`, `wake unavailable` pills and the status-line tooltip | Only the mail gating itself: MCP replies carry the unread mail |

On the command line the only wake-adjacent surface is the mail itself: `roomia mail await`
(exit 0 `mail N`, exit 1 `no mail` after 30 s, exit 2 while another waiter holds
`listening.lock`), `roomia mail read`, and `roomia mail status [--json]` for the watermarks.

## The idle-mail notice (#159)

`IdleMail` in `app/roomia-app/src/state/leader_status.rs` drives a pill on the leader pane.
Each wake poll (`views/mod.rs`) feeds it three readings: the terminal's output counter
(`Session::reads`), whether `state::wake::mail_waiting` holds, and the clock. The pill shows
only when all of these hold:

- `leader.idle_mail_s` is non-zero (default 60 s, `0` turns it off; range 0–3600).
- `leader_mail::gates_calls` is true: unread mail exists and it is not only provisional
  results.
- No `awaitmail` / `roomia mail await` waiter holds `mail/leader/listening.lock`.
- The pane's PTY has printed nothing for the whole delay. The app cannot see turns or open
  tool calls, so quiet output stands for an ended turn; a working CLI keeps drawing, and a
  permission prompt is quiet too, so it raises the notice as well.

Any new output, the mail being read, or the setting being zero resets the quiet timer. The
pill text is `idle, unread mail`; its tooltip tells the user to type in the terminal to ask
the leader to read the mail.

## Leader registration per session and launch

The desktop app owns one `WakeHost` per room with a live leader pane
(`app/roomia-app/src/state/wake.rs`). It loads the persisted registry and delivery records from
`<room state>/wake/` on first use.

A leader registers only once its `leaders::Record` carries a non-empty exact provider
`session_id` — never by guessing the newest session on disk. The registration records:

- Room state directory path.
- Mailbox participant name (`leader`).
- Client program name (`claude`, `codex`, `opencode`, etc.).
- Exact provider session id bound to this launch (`Option<String>`).
- Monotonic launch generation assigned when the leader session started (`u64`, starting at 1
  and incrementing per launch via `Registry::highest_generation + 1`).
- Opaque adapter endpoint: for OpenCode the app-owned loopback URL and an in-memory password
  that is never persisted; for Codex the `CODEX_HOME` the leader was started with.
- `WakeClass` derived from the program (`Persistent` for `claude`, `codex`, `opencode`).
- For Codex only, the `codex_home` folder used at launch.

The app tracks the launch generation on `LeaderPane::wake_generation`. An exact session change
on the same live pane (for example after `/clear` or `/resume` in Codex) updates the
registration in place at the same generation.

### Codex: binding the thread after the first turn

Codex records no session id at launch. The pane stays at `wake pending` (visible in the UI as
`BindState::Pending`) until `wake_codex::find_thread` binds a rollout under the leader's
`CODEX_HOME/sessions/` folder. A rollout binds only when:

- Its `session_meta` is marked interactive (not `source` `exec`/`mcp`, not a subagent object,
  not an `originator` containing `exec`).
- Its `payload.cwd` equals the leader's working directory.
- Its start time (`payload.timestamp`, then the line timestamp, then the
  `rollout-<stamp>-` file name) is not before the leader record's `started`.
- Ids in `jobs::session_ids` are removed as a second guard.

Exactly one candidate must remain: zero leaves the pane pending, and several (for example two
interactive Codex terminals in the same folder) also bind nothing. A leader resumed from
Codex's own session list (`record.picked` true) never binds, because its rollout predates the
launch. Delivery runs `codex queue` with the same `CODEX_HOME` the leader was started with
(`registration.codex_home`, else `ROOMIA_PRIMARY_CODEX_DIR`, else the account's interactive
dir).

### OpenCode: the launch's private server

The app starts a private `opencode serve` on a free loopback port and connects the OpenCode
TUI to it. The TUI creates the session only at the first prompt, so `roomia lead` posts
`{"id": ...}` to `/api/session` beforehand. The registration carries the generated or resumed
`ses_...` id with the app-owned endpoint and an in-memory password. A launch whose private
server failed shows `wake unavailable` with the reason; no registration is created.

### Claude Code: channel-owned

Claude Code registers its recorded session id, but `wake::plan` skips it as channel-owned
(`is_channel_owned` returns true for `claude` and `claude-code`); the finished-job channel
notices announce `mail N`.

## Delivery states: confirmed, requested, consumed, unavailable

The wake watcher persists delivery records in `<room state>/wake/deliveries.json` keyed by
(room, recipient, program, session_id, watermark) with a deterministic SHA-256 `delivery_id`.
Each record has a `DeliveryState`:

- **Pending** (`attempts == 0`): **Queued** — recorded, with no attempt made yet (held while
  the leader listens for mail, or while an older wake is in flight).
- **Pending** (`attempts > 0`): **Requested** — attempted, but the client has not confirmed
  it.
- **Accepted**: **Confirmed** — the client accepted the notice.
- **Consumed**: **Consumed** — the leader read the mail (acknowledged watermark reached or
  passed the record's watermark).
- **Failed**: **Failed** — given up on after retries or permanent failure; the reason is in
  `last_error` and shown as a `wake failed` pill while the mail is still unread.

The app's `WakeHost::delivery` maps these to the pane's `DeliveryStage` enum:
`Queued`, `Requested`, `Confirmed`, `Consumed`, `Failed`.

## Retries, backoff, and coalescing

Pending wake deliveries are persisted before dispatch (`Watcher::tick` writes `Pending`
records to `deliveries.json` before any `Transport::deliver`). Retries back off 5 s, 30 s,
120 s up to 3 retries (`MAX_RETRIES = 3`, `BACKOFF_SECONDS = [5, 30, 120]`).

Wakes are held while the leader listens for mail (`leader_mail::listening`) and for 30 s
after (`LISTENING_GRACE_SECONDS`): the listener drops its lock when mail arrives, before the
leader reads it. The host calls `held_by_listener` on every poll, also without unread mail.

Deliveries coalesce to the highest unread watermark per registration. Newer unread watermarks
stay `Pending` while an older delivery is `Accepted` or ambiguous, until the older one is
consumed or fails.

A `Failed` delivery is final for that launch. A new launch generation starts over with a full
retry budget only if no attempt was accepted or ambiguous (`DeliveryRecord::maybe_sent`).
Records written before these fields existed are never started over.

## What is revoked on close

Every exit or close path revokes the launch generation in the registry:

- `TerminalEvent::Exited` (the leader process ended)
- `close_leader` (user closes the pane)
- `end_and_close` (end room session)
- `confirm_pane_close` / `end_room_session` (confirm dialog)
- `finish_switch` / `end_for_switch` (leader switch)

`WakeHost::revoke_and_remove` marks the generation revoked in `registry.json` (advancing the
generation floor) and drops the cached `Watcher`. The OpenCode server entry is kept until
`revoke_all` (app shutdown) so a late revocation of the former leader cannot drop the next
one's entry.

On app start, `WakeHostHandle::reconcile_rooms` loads each room's persisted
`wake/registry.json` and revokes any active registration whose `(program, session_id)` has no
live leader in `leaders::running_for`.

## OpenCode end to end is still open

The wake watcher delivers to OpenCode by POSTing the fixed `WAKE_TEXT` to the launch's private
`opencode serve` loopback endpoint `/api/session/{ses_...}/synthetic` with a stable
per-delivery message id (`msg_` + alphanumerics of `delivery_id`). A retried delivery replays
the same id and OpenCode returns the original item without a second turn. The private server
password lives only in the app process and the leader's own environment; it is never
persisted. The CLI has no wake watcher, so an OpenCode leader started from a plain terminal
waits with `roomia mail await` in a background shell (a finished background shell starts a new
turn). The end-to-end OpenCode wake path through the desktop app is implemented; the CLI path
relies on the background-shell wait.
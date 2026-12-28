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

## Thread selection

A wake is only ever sent to the exact provider session the launch started — never "the newest
session on disk".

- **Codex** records no session id at launch, so `register_from_record` leaves the pane at
  `wake pending` until `wake_codex::find_thread` binds a rollout under the leader's
  `CODEX_HOME` `sessions/` folder. A rollout binds only when its `session_meta` is marked
  interactive (not `source` `exec`/`mcp`, not a subagent object, not an `originator`
  containing `exec`), its `payload.cwd` equals the leader's working directory, and its start
  (`payload.timestamp`, then the line timestamp, then the `rollout-<stamp>-` file name) is not
  before the leader record's `started`. Ids in `jobs::session_ids` are removed as a second
  guard. Exactly one candidate must remain: zero leaves the pane pending, and several
  (for example two interactive Codex terminals in the same folder) also bind nothing. A
  leader resumed from Codex's own session list (`record.picked`) never binds, because its
  rollout predates the launch. Delivery runs `codex queue` with the same `CODEX_HOME` the
  leader was started with (`registration.codex_home`, else `ROOMIA_PRIMARY_CODEX_DIR`, else
  the account's interactive dir).
- **OpenCode** registers the `ses_...` id the launch generated or resumed, with the app-owned
  loopback endpoint and an in-memory password that is never persisted. The TUI creates the
  session only at the first prompt, so `roomia lead` posts `{"id": ...}` to `/api/session`
  beforehand; a launch whose private server failed shows `wake unavailable` with the reason.
- **Claude Code** registers its recorded session id, but `wake::plan` skips it as
  channel-owned; the tooltip says "if enabled" because the app cannot see whether the job
  channel is on.
- Every other program either has no transport (`EmptyTransports` in tests; in the app,
  `AppTransports` knows only `codex` and `opencode`) or a non-persistent `WakeClass`.

Delivery records live in `<room state>/wake/`: `registry.json` (registration, launch
generation, revocation) and `deliveries.json` (one record per room/recipient/program/
session/watermark, states `Pending`, `Accepted`, `Consumed`, `Failed`). Pending records are
persisted before dispatch; retries back off 5 s, 30 s, 120 s up to 3 retries. Wakes are held
while the leader listens for mail and for 30 s after (`LISTENING_GRACE_SECONDS`), coalesced
to the highest unread watermark per registration, and an accepted Codex or ambiguous Codex
delivery is never re-sent (a second notice would start a second paid turn). A `Failed`
delivery is final for that launch; a new launch generation starts over only if no attempt
was accepted or ambiguous. The pane header shows `wake failed` with the reason while the
mail is still unread.

## Manual real-client test matrix

Run these by hand against real clients; nothing below has been executed by automation. The
"evidence" column names what a person should observe — do not record invented results.

### Idle mail

| # | Setup | Steps | Expected evidence |
|---|---|---|---|
| IM-1 | App leader (any program), `leader.idle_mail_s` at default | Let a job finish so mail arrives while the leader's turn has ended and the terminal stays quiet | After about 60 s the pane shows the `idle, unread mail` pill; it disappears when the leader prints or the mail is read |
| IM-2 | Same | Keep the leader mid-turn (it is drawing output) when mail arrives | No pill while output continues; the pill may appear only after the turn ends and the delay elapses |
| IM-3 | Same | Start `roomia mail await` (or awaitmail) in the leader's own terminal while mail is unread | No pill and no wake delivery while `listening.lock` is held; after the waiter returns `mail N` the pill can appear once the mail is still unread and the terminal is quiet |
| IM-4 | Same | Set `leader.idle_mail_s` to `0` and repeat IM-1 | The pill never shows; mail gating and wakes are unaffected |
| IM-5 | Same | Deliver mail that only carries a provisional result | No pill: `gates_calls` is false for provisional-only mail |
| IM-6 | CLI-only leader (no app window) | Finish a job, then run `roomia mail await` in a second terminal | `mail N` prints and exits 0; there is no pill anywhere — the notice is app-only |
| IM-7 | App leader | Read the mail (`readmail` or `roomia mail read`) while the pill shows | The pill clears on the next poll; `roomia mail status --json` shows `unread: null` |

### Thread selection and delivery (Codex leader in the app)

| # | Setup | Steps | Expected evidence |
|---|---|---|---|
| TS-1 | Fresh `roomia lead codex` launched from the app | Watch the pane before the first prompt completes | `wake pending` pill; no `<room>/wake/registry.json` entry yet |
| TS-2 | Same, after the leader's first turn | Inspect `<room>/wake/registry.json` | One active registration whose `session_id` equals the `id` in the leader rollout's `session_meta` under the account's `CODEX_HOME/sessions/`; `codex_home` records the folder used |
| TS-3 | Same | Finish a job so mail arrives while the leader is idle | Within about `poll.wake_ms` the app runs `codex queue --resume --thread <that uuid>`; `deliveries.json` gains a record that ends `Accepted` then `Consumed` once the leader reads the mail; the Codex thread shows the queued wake line and the leader replies about `mail N` |
| TS-4 | Room with Codex jobs | Run a `codex` job, then start the app leader in the same workspace | The registration's `session_id` is the leader's rollout, never the job's: job rollouts are `source: exec` or listed in `jobs::session_ids` |
| TS-5 | Two interactive Codex terminals on the same folder | Start the leader while another interactive Codex session in the same `cwd` also has a fresh rollout | The pane stays `wake pending` and no registration binds — ambiguity binds nothing |
| TS-6 | Leader resumed via `roomia lead codex --resume` picking from Codex's list | Deliver mail | The pane stays `wake pending` (`record.picked` never binds); mail still gates MCP calls, so the leader must wait with awaitmail |
| TS-7 | Registered Codex leader | Close the leader pane, then deliver mail | The generation is revoked in `registry.json`; no delivery is attempted for the dead session |
| TS-8 | App-launched OpenCode leader | Deliver mail while it is idle | The wake posts to the launch's loopback `/api/session/{ses_...}/synthetic`; `deliveries.json` records the attempt; a launch without the private server shows `wake unavailable` instead of `wake pending` |

For every row, the counter-evidence to check is that nothing was sent to the wrong thread:
`deliveries.json` keys carry the registered `session_id`, and `codex queue` always passes
`--resume --thread <uuid>` for that id only.

## Regression coverage

Automated tests that pin the behavior above:

- `app/roomia-app/src/state/leader_status.rs`: `idle_mail_shows_after_a_quiet_delay_and_output_or_reading_resets_it`.
- `app/roomia-app/src/state/wake.rs`: `mail_waits_until_it_is_read`,
  `host_registers_skips_idle_ticks_revokes_and_reconciles_on_disk`,
  `codex_leader_stays_pending_until_its_rollout_binds_the_thread`,
  `opencode_binds_only_the_app_launch_target_and_never_persists_its_password`,
  `delivery_stage_follows_the_newest_record_of_the_registered_session`.
- `crates/roomia-core/src/wake.rs`: `wake_is_held_while_the_leader_listens_and_shortly_after`,
  `coalesces_unread_watermarks_and_keeps_newer_mail_pending_until_older_is_consumed`,
  `retries_with_backoff_and_gives_up_with_visible_reason`,
  `accepted_codex_wake_is_sent_once_and_only_newer_mail_wakes_again`,
  `ambiguous_codex_wake_is_never_sent_again`,
  `a_new_launch_retries_only_a_failed_wake_that_cannot_have_been_sent`,
  `claude_and_non_persistent_registrations_are_never_delivered_to`,
  `rejects_stale_and_revoked_generations_and_persists_atomically`.
- `crates/roomia-core/src/wake_codex.rs`:
  `find_thread_binds_this_launch_and_never_the_newest_rollout`,
  `find_thread_never_binds_a_job_and_leaves_an_ambiguous_leader_unbound`.
- `crates/roomia-core/src/leader_mail.rs`: `await_reports_the_highest_number_without_reading_mail`,
  `a_second_await_is_refused_and_a_delivery_ends_the_first`,
  `watermark_tracks_unread_and_acknowledged_across_reloads_and_repeated_reads`.
- `crates/roomia-core/src/leaders.rs`: `each_program_has_its_wake_class`,
  `each_program_has_its_waiting_instruction`.

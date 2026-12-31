# Leader token and quota accounting

The leader is the agent CLI you talk to. Roomia measures two separate things about it, and
neither one can be converted into the other:

- **Tokens**: counts read from a Claude Code session transcript.
- **Quota**: the percentage of a provider window that an account has used.

Neither is a bill.

## Leader tokens

### Source

Only the Claude Code status line hook records leader tokens: `roomia statusline` without
`--standalone`, fed Claude Code's JSON on stdin. It needs `session_id`, `transcript_path`, and
either `HOME` or an absolute `XDG_CACHE_HOME`. It records even outside a room.

The hook sums the `usage` of the assistant messages in that transcript:

- `input_tokens`
- `cache_read_input_tokens`
- `cache_creation_input_tokens`
- `output_tokens`

A `message.id` that appears on several lines is counted once, from its first line. `<synthetic>`
messages, malformed lines and entries without `usage` are skipped. Only the file named by
`transcript_path` is read, so usage that Claude Code writes elsewhere is not counted.

### Storage

Totals go to `$XDG_CACHE_HOME/roomia/leader-usage.jsonl`, one line per session: session id,
adapter (`claude`), a path-free account key, a path-free room key, the four counts and the time
of the last record. Prompt text, transcript paths and credentials are not stored.

A session's line is rewritten at most once every 60 seconds, so the newest turns can be missing.
Nothing is updated unless the hook runs again. The file is trimmed to 500 sessions.

## Where the numbers appear

| Place | What it shows | Scope |
| --- | --- | --- |
| `roomia cost` | A `Leader` section: `today` and `7 days` | All recorded sessions, from every room and account |
| `roomia status` | Latest session, its observed quota use, `today`, `7 days` | Sessions recorded for this room |
| `roomia status --json` | The same, in `room.leader_usage` | Sessions recorded for this room |
| App, room info | The same four values | Sessions recorded for this room |
| Delegation estimate | Latest session and its observed quota use | This room and the selected account, for a Claude leader only |

The status line itself prints **no token counts**.

**The input column differs between places.** In `roomia status` and the app, "in" is
`input_tokens` plus `cache_creation_input_tokens`. In `roomia cost`, `input` is `input_tokens`
alone, and cache writes are not shown in any column. `cached` and `cache read` are both
`cache_read_input_tokens`.

**Time windows count whole sessions.** `today` starts at 00:00 UTC and `7 days` is the last 168
hours. Each includes *all* tokens of every session last recorded inside it, including tokens
spent before the window started. A session left open can be recorded again without new tokens.

**A session belongs to one room**: the last room the hook saw it in. Its whole total moves with
it. A session that leaves for a folder without a room keeps its previous room.

The `Leader` section of `roomia cost` ignores `--since` and `--by`, and is not part of the
table's `TOTAL`. That table covers this room's job costs.

## Leader tokens in the app's room total

The `24h · total` line of a room in the app's sidebar adds the leader's sessions to the job
tokens. This is separate from `leader-usage.jsonl` above and needs no status line hook.

### Which sessions

Every session found in the logs whose starting folder is the room's workspace, with or without a
`roomia lead` record:

- **Claude Code**: `projects/*/SESSION.jsonl`, plus `SESSION/subagents/*.jsonl`.
- **Codex**: `sessions/**/rollout-*.jsonl` of interactive sessions.

Logs are read in the primary login's folder and every registered account's folders. Left out are
sessions named by the room's job records or `costs.log`, `claude -p` and SDK sessions,
`codex exec` sessions and Codex subagent sessions.

### When they are counted

`roomia lead` reads the logs before it starts a leader and after the leader exits. The app's
Usage screen and `roomia cost --all-rooms` read them too, for every room they list, so past
sessions count without a new leader. A crashed leader's session is therefore counted at the
latest at the next of these.
Nothing is added while a session of a running leader is open. When a running leader's session id
is unknown (Codex), every log of its program in the workspace written since it started waits.

Each session id has one record, in `$XDG_STATE_HOME/roomia/leader-sessions/` (default
`~/.local/state`), one file per room. A resumed session's longer log replaces the record, and the
record stays after the CLI deletes the log.

A session counts in `24h` with all its tokens when its last log entry is in that window.

### Token kinds

The same as a job's: input, with cache reads and cache writes, plus output (Codex reasoning is
part of its output).

### Limits

- A CLI started without `roomia lead` cannot be told from an ended one. If a leader starts while
  it is open, its tokens so far are counted, and a later catch-up replaces them.
- A session started in a subfolder of the workspace is not counted.
- A branched (forked) session's log repeats the history it came from, which counts twice.
- Rooms that share a workspace each count its sessions.
- **OpenCode is not counted.** It keeps sessions in its own store, not in a log Roomia reads.
  Roomia uses only `opencode stats --json`, which gives totals over a number of days, not per
  session or folder. Its CLI also has `opencode session list` and `opencode export`, which may
  give both; Roomia does not use them and they were not checked.
- `agy`, Copilot, Devin and Cursor leaders are not counted.

## Quota

### What the status line saves and prints

From any folder, the Claude Code hook saves the `rate_limits` it receives for the account the
session runs on. This needs `session_id` and `cost.total_api_duration_ms`. A session's first
report can only fill an empty window. Later readings are accepted after that API duration grows.

The line is printed only inside a room:

- The **Claude Code hook** shows the leader's windows that have a configured share or cap, plus
  limit errors and warnings. A window without a configured limit is not shown.
- **`roomia statusline --standalone`** records no tokens. It shows every known window of the
  leader's account, or the reason there is no reading (`quota unavailable`,
  `leader account unknown`, or an error).
- `quota = false` under `[statusline]` hides the quota part.
- Inside the Roomia app (`ROOMIA_APP` set), the hook records as usual but prints no line.

### Observed quota use of a session

`5 h` and `weekly` here are the **percentage points an account window rose** between the
session's first usable reading and its latest one. They are not tokens, and not a share that the
session is proven to have spent: other work on the same account raises the same number.

A window is left out when Roomia cannot establish its rise, and with neither window the quota
part is not shown (`session_share` in `status --json` holds `null`). For example when:

- there are not two readings at different times in the same period;
- the window has reset;
- the latest reading did not come from this session;
- the history no longer reaches the session's start, or the readings are inconsistent.

A window left out does not mean zero.

## Missing and unsupported sources

- **Other leaders** (Codex, `agy` and the rest): their leader tokens are not recorded in
  `leader-usage.jsonl` (for Codex in the app's room total, see above). Their quota may still be
  readable with `--standalone`. A room can still show an older Claude
  session's tokens while another CLI leads, so check which leader those numbers came from.
- **Claude sessions without the hook**, or whose hook input lacks the fields above: not recorded.
- **No data**: when no session is recorded for the room, `roomia status` and the app omit the
  leader values. `roomia cost` omits its `Leader` section when the file has no entries. Zeros
  there mean no entry falls in that window, not that nothing was spent.
- A transcript that cannot be read, or has no assistant tokens yet, adds nothing. The hook does
  not report the failure.

## Unattributed spend

The leader briefing warns about **spend without job**:

```text
Warning: spend without job: <account> ×<count> (latest: ...). No Roomia job ran then; ...
```

It means an account window rose by at least 2 percentage points between two readings of the same
period, and Roomia found nothing to explain it. Explanations are a job on that account in a
registered room, a leader recorded by `roomia lead` that is still running, or a later reading
that followed leader API activity.

- It is measured in quota points, not tokens or money, and is separate from `leader-usage.jsonl`.
- Possible causes include an agent CLI run directly, other use of the same account, or a leader
  that has exited and left no activity reading. The warning does not identify which.
- Roomia sees a rise only when it has a reading on each side of it. No warning does not prove
  that all spend is accounted for.
- The briefing considers the last 24 hours. Entries are kept in
  `$XDG_CACHE_HOME/roomia/spend-without-job.jsonl`.

Separately, a session recorded outside any room appears in the `Leader` section of
`roomia cost` but in no room's `roomia status`.

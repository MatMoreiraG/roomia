# Core notes

- [Programs](#programs)
  - [Running leaders and their sessions](#running-leaders-and-their-sessions)
- [Routing](#routing)
- [Agent instances](#agent-instances)
- [Roles and folder trust](#roles-and-folder-trust)
- [Job checkouts](#job-checkouts)
- [Goal plans](#goal-plans)
- [Room vault](#room-vault)
- [Workspace locks](#workspace-locks)
- [Room snapshots](#room-snapshots)
- [MCP](#mcp)
  - [Claude Code](#claude-code)
  - [Codex](#codex)
  - [Gemini CLI and Antigravity](#gemini-cli-and-antigravity)
    - [Status line](#status-line)
- [Chairs and background calls](#chairs-and-background-calls)
- [Call prompts](#call-prompts)
- [Call sessions and cost](#call-sessions-and-cost)
- [OpenCode](#opencode)
- [Copilot](#copilot)
- [Cursor](#cursor)
- [Devin](#devin)
- [Local and backlog](#local-and-backlog)
- [Translations](#translations)

Run from the repo root. Set `CARGO_TARGET_DIR=crates/roomia-core/target` to keep build output there.

```sh
cargo run -- init
cargo run -- doctor
cargo run -- quota
cargo run -- route "Review the architecture"
cargo run -- call auto "Format the board" --edit board.md --plan none --reason "standalone: board housekeeping"
cargo run -- call codex "Review the board" --read . --model MODEL --timeout 600 --plan none --reason "standalone: Review the board"
cargo run -- open opencode
```

Profiles (`roomia-core/src/profile.rs` and `profile/`, `roomia-cli/src/profiles.rs`, #67): a profile is one TOML file, `profiles/NAME.toml` in the roomia config folder (`$XDG_CONFIG_HOME/roomia` or `~/.config/roomia`), holding every room setting except quota and the leader: `description`, `agents = [...]` (the agents in the room; each must be installed, built-ins left out are disabled; omitted means every built-in agent, used when installed), the room.toml tables (`[room]`, `[workspace]`, `[calls]`, `[vault]`, `[roles.NAME]`...) and `[routing.AGENT]` tables with routing.toml keys. A registered account such as `claude2` needs no adapter: init takes its adapter and directory from `roomia account`. The room keeps its own `profile` link and `[languages]` approvals and proposals. Profiles also refuse an agent's `config_dir` and legacy `routing.AGENT.limits`, with the reason. A profile may set `[limits]`, `[tests]`, `[posture] leader` and `[workspace] path` for a new room; after that the room owns them (see custom rooms below). roomia ships `standard` (`roomia-core/profiles/standard.toml`), which gives a new room exactly the files it had before profiles. `roomia init [NAME]` (default: `profile.default` in `settings.json`, else `standard`) checks the profile and that its agents are installed before writing anything, then writes room.toml and routing.toml from it with `[profile] name = "NAME"`; on an existing room `init` keeps its files and `init NAME` is refused. The room files stay what every reader uses, and the profile file is never rewritten. `roomia mcp`, `lead` and `worker` run every room configuration reader, load the room's profile and check its agents, and refuse to start with the full list of problems. `roomia profile list` marks the default with `*` and shows invalid profiles with the reason; `roomia profile show [NAME]` prints the profile (itself a valid profile to copy) and fails when it is invalid.

Profile setup, leader changes and custom rooms (#67 part 2):
- `roomia setup` (`profile/setup.rs`) is the install questionnaire: profile name (`mine`), description, agents (pre-selected: the installed ones), chairs, worktrees, calls mode and timeout, `leader.max_unread`, `merge.sandbox_tests` and each agent's model, each with its value pre-selected and, except for trust and permission settings, a 'leader may change' checkbox pre-selected off. A bad answer is explained and asked again; end of input keeps every remaining answer. It writes `profiles/NAME.toml` (never over an existing profile) and, unless `--no-default`, `profile.default` in `settings.json`, keeping the rest of that file. `--yes` or a stdin that is not a terminal accepts every answer; `--ask` asks over piped stdin. `roomia init` without NAME in a terminal, on a first run (no default set, no profile of the user's), runs the questionnaire first.
- `leader_may_change = ["room.chairs", "routing.claude.weight"]` in a profile is the checkbox (`profile/leader.rs`). Each entry must name one setting the profile gives a value. Never offered, and refused in a profile with the reason: quota (`limits`, `accounts`, copilot plan keys), trust (`[sandbox]`, `[protect]`, `merge.sandbox_tests`, an agent's `sandbox`), commit or push permission (role keys other than `max_time`, `max_effort`, `max_tokens`, `hard_max_tokens`; an agent's `role`, `default_role`, `max_role`, `lock_role`, `roles`, `args`; merge keys other than `test_timeout`, `retry_failed_test`, `max_retests`, `excerpt_lines`), `[tests]`, the workspace path, `[posture] leader`, `agents` and `description`. `roomia profile set SETTING VALUE --reason WHY [--by WHO]` and MCP `profile_change {setting, value, reason}` (by `leader (CLIENT)`) write the value to room.toml or routing.toml with toml_edit, run the room's readers over the new file, and append `{at, profile, setting, from, to, reason, by}` to the room's `profile-changes.jsonl`. An unmarked setting is refused with 'SETTING is fixed by profile X'. Called agents (`ROOMIA_ROLE`) are refused.
- `profile/custom.rs` compares the room files with the profile rendered again, setting by setting, leaving out what the room owns (`[profile]`, `[languages]`, `[tests]`, `[limits]`, the workspace path, `[posture] leader`, an agent's `config_dir` and `limits`, and a linked account's `adapter` and `label`), so `reset` and `apply` never rewrite them. A difference in a marked setting keeps the room on its profile; any other makes it `profile X (custom)` and is kept in the room's `profile-custom.toml` (`profile = "X"`, the differing values, `unset = [...]` for settings the room dropped), written when it changes and removed once the room matches. room.toml and routing.toml stay what the room reads; the difference file is roomia's record. It is refreshed by `roomia profile diff`, MCP `room_status` (`profile`: label, custom, differs, leader_may_change, changed_by_leader) and the check before a room starts. `roomia profile diff` prints the label and each difference, with the last logged leader change; `roomia profile reset` (user or leader, not called agents) puts every profile value back, keeping comments and room-owned settings, logs each restored setting and removes the difference file. A profile edited after a room was made shows that room as custom.
- Left open: editing a profile does not yet ask which rooms follow; bounds for a leader setting; migrating an existing room.toml into a profile; changing `agents` as a leader setting.

`--room DIR` defaults to `./room`, or the nearest `.roomia` above the current folder. `roomia init` without `--room` creates `./.roomia` with the current folder as its workspace (an existing `./room` is re-initialized instead). Use `init --workspace W` to store a separate project directory in `room.toml`. Headless commands run in the workspace with stdin closed; one that continues a session holds the named agent's session lock. The workspace defaults to the room. A separate lock protects atomic session-map replacement. Cost and minutes appends are serialized. Costs include the requested model when supplied. The leader owns the minutes.

Use `roomia init --temporary` to mark a room in a scratch or branch checkout. Roomia stores the
mark in the room's `.temporary` file. Rooms under Roomia's job worktree directory are temporary
automatically. The rooms index and the status line's list of other rooms skip temporary rooms by
default. `roomia status --json --all` includes them in the index. A temporary room can still be
opened directly and shows its own jobs. `roomia rooms prune` previews registry entries whose room
folders are missing. `roomia rooms prune --confirm` removes those entries from the registry only.
`roomia rooms add DIR` lists an existing room again, and `roomia rooms delete DIR --forget-only`
removes it from the list. The same command deletes room data with one flag per checkbox of the
app's Delete dialog (`--list-entry`, `--settings`, `--sessions`, `--jobs`, `--vault`) plus
`--yes`; without `--yes` it only prints what would go. The path checks and removal steps are in
`roomia_core::room_data`, which the app calls too. `roomia job cancel --all` cancels the running,
waiting and queued jobs of one room.
Prune and `roomia status --json` first run the room locator's discovery (`RoomPaths`): an enrolled
room found at a new folder keeps its entry and is listed there, and one fenced by an interrupted
rename keeps its entry too. Registering or opening the room at its new folder adopts the move
(the identity binding and registry entry follow it) when the recorded folder is gone and the
directory identity matches.

`roomia rooms rename NAME` (macOS, and Linux with GNU libc) renames the room's project folder inside its parent
through the core rename journal (`room_locator::rename`), which repairs retained checkouts, the
merge queue, the integration checkout, the registry, the workspace binding and trust. The CLI
refuses while a leader of the room runs (`leaders::blocking_for`), sweeps records of exited
leaders, stages the saved leader sessions before the move (`leaders::stage_history_move`) and
moves them after the commit (`commit_history_move`). A saved leader folder outside the project
(the shell's folder) is kept. `roomia rooms recover-rename OPERATION` (hidden) finishes an
interrupted rename and then moves saved sessions left under the original key.
Windows has no rename: the journal holds locks on `<room>` and `<room>/jobs` across the folder move,
and NTFS refuses to move a folder with open handles inside. Core (`rename_with`) and the app refuse
before writing anything. `recover-rename` is not built there, since it takes the same locks.
`roomia rooms relink [--workspace DIR]` verifies the room at its current folder by marker and
directory identity, adopts a move made outside Roomia when the recorded folder is gone and the
directory identity matches, and moves saved sessions left under an earlier key. Adoption updates
the room's identity binding and its registry entry to the new folder; a folder whose old path
still exists (a copy) or whose entry lists a live job is left untouched.

Quota percentages show usage except for agy’s provider display, which shows quota remaining. Codex reads the last rate-limit record in the newest matching rollout under `CODEX_HOME` (default `~/.codex`). Claude status-line readings advance only when that session's `cost.total_api_duration_ms` advances; a first report can seed an empty cache but cannot replace an existing reading, and the cache keeps at most 64 session baselines. Expired Claude and Codex windows show zero. Account quota caches live in `$XDG_CACHE_HOME/roomia` (default `~/.cache/roomia`). Roomia also reads older room-local Claude events and agy refusals.

Delegated calls use one per-account cap for each of the 5 h and weekly windows. Roomia refuses dispatch when current usage or recent job costs would reach a cap. Auto routing skips refused candidates, and the adapter rechecks at dispatch, including for queued and backlog jobs. Roomia polls every 30 s during supported calls and stops the CLI at cap or when the observed rate projects reaching cap before the next poll. It re-reads the budgets and room overrides at each poll. It records the interruption and reports the files left by the job. An agent with unrestricted access under the same OS user can still rearrange its process ancestry, control a terminal, edit user files, or launch the provider directly.

An optional ask level per window (`five_hour_ask`, `weekly_ask`, below the cap) is where the user approves a call (#94, `call_approval.rs`). When usage or recent job costs reach it (the 5 h forecast skipped with `--override-quota-prediction`), a leader's `roomia call`, MCP `call_agent` or plan dispatch is not refused: before the job exists it files a request under `call-approvals/ID.json` in the room (`kind = "quota-ask"`, agent, account, detail, percent, task line, created, expires, `state` pending/approved/denied/expired, `answered_by`) and polls it for 60 s, fixed and not configurable. The Roomia app reads every registered room's requests each second and shows one dialog at a time ("The leader in ROOM wants to launch agent X. This uses account Y at N%") with Approve, Deny and, when more wait, "Apply to all pending"; each request keeps its own 60 s. `roomia approvals` (`list`, `approve ID`, `deny ID`, `answer ID approve|deny`, `policy`) reads and answers the same request files from the user's own terminal (#348, recording `answered_by = "cli"` instead of `"app"`), refusing called jobs and leader sessions (`ensure_user` and `platform::user_terminal`). Approve starts the job as a normal call, and the attempt carries `quota_approved` so dispatch does not refuse it. Deny refuses the call with no job, and no answer refuses the call. A standing policy in settings.json (`approvals.accounts`, by account and card kind, set with `roomia approvals policy ACCOUNT KIND allow|deny|ask`) decides before any request is filed; the text says whether the user DENIED it or NOBODY ANSWERED (noting that the user answers in the leader terminal, the Roomia app or with `roomia approvals answer` in another terminal), says not to repeat the same call and to choose another agent or account, and nothing picks another agent in its place. A leader's MCP connection can also ask inline; no flag of the call answers it. The cap is checked first and never files a request. Work no one waits on (backlog, scheduled or queued jobs, an auto fallback account, or an account that passed its ask level after the call was accepted) is not started at the ask level, and the reason says so; it is a `LimitReached` refusal, so auto may move to another account. The state moves once under the folder lock; a pending request past `expires` reads as expired, so one left by a crashed call is never shown and takes no late answer; requests older than a day are removed when a new one is filed. `kind` is general so a role above the agent's ceiling (#98) can reuse the files, dialog and wait. Known limit: the folder is a plain room folder, so a leader or a job with room writes could write an answer itself.

Claude and Codex record 5 h and weekly readings before and after each attempt. The readings cover the whole account and may include work from other sessions. Roomia uses the 90th percentile when enough comparable attempts have usable readings. A capped window needs a reading from the current quota period that is less than 30 minutes old for Claude or Codex, less than six hours old for agy weekly windows, and less than one hour old for agy 5 h windows. Dispatch refuses calls when Roomia cannot verify the cap. Refresh Claude or Codex by using the account interactively, or agy with `roomia quota agy` (`--refresh --force` after a plan change). A duration estimate can produce a rough warning when job history is sparse. The CLI prints warnings before a blocking call, and MCP starts calls with quota warnings in the background. The sizing override (`--override-quota-prediction` or MCP `override_quota_prediction: true`) skips the 5 h forecast. The weekly forecast and observed caps still apply.

Spend without job (`roomia-core/src/spend.rs`, C7): each briefing adds every delegated (non-leader) account's reading to its history (`burn`, the same files as the leader's) and compares consecutive readings of one window and period from the last 24 h. A rise of at least 2 points while no job in this room or in any registered room with a job event in that day (matched by agent, account or the accounts its quota attempts named), and no running recorded leader of that account, overlapped it (2 minutes of slack), is kept once in `$XDG_CACHE_HOME/roomia/spend-without-job.jsonl` (account, window, provider times, before and after percent; no tokens). The briefing shows one warning line with the count per account and details for up to the three newest rises, ordered by when the rise ended. It only warns, never blocks. `roomia call`, the worker, plans and the garden all create jobs through `calls::call`, so their spend is covered by jobs; what this catches is direct agent CLIs (and another tool's use of the account). Not seen: the leader's own account (its spend is expected), a Claude account whose only new readings come from jobs (a direct `claude -p` shows up inside the next job's attempt instead), rises under 2 points, and a leader of another room that already exited.

The general file is `~/.config/roomia/budgets.toml` (or `$XDG_CONFIG_HOME/roomia/budgets.toml`): one table per account with `weekly_cap` and `five_hour_cap` and the optional `weekly_ask` and `five_hour_ask` approval levels, for example `[claude2]` with `five_hour_ask = 50`, `five_hour_cap = 60` and `weekly_cap = 70`. An ask level needs its window's cap and must be below it. A room override keeps the general ask level while it stays below the override cap, and so does a lower routing cap. Other keys are kept as notes, but an unknown key that looks like a budget key (starting with `weekly`, `five` or `5`, or ending in `_cap` or `_ask`, such as `weekly_cop`) is an error for that account. When `budgets.toml` is absent roomia reads the legacy whitespace file `budgets` (rows `account weekly_cap five_hour_cap`, optional `#` comments, legacy five-column rows read in place for their caps; their old ask columns are not read, so set ask levels in `budgets.toml`); the first write migrates it to `budgets.toml` and moves it to `budgets.bak`. Caps must be integers from 1 to 100. Invalid rows block calls to their accounts. A valid room override replaces the general caps for its account, and a lower legacy routing cap still applies.

`roomia limits` lists effective levels (`5 h ask 50, cap 60 [general]`, or `cap 60` without an ask level) and their source and flags rows that match no account; quota displays and the briefing show `5 h 42% (ask 50, cap 60)`. From a user terminal, use `roomia limits set ACCOUNT --five-hour CAP --weekly CAP` to update a general row, with `--five-hour-ask ASK` and `--weekly-ask ASK` to set ask levels (an omitted one is kept; ask levels are general only). Add `--room` for a room override and `--until` for an expiry. `roomia limits clear --room ACCOUNT` removes the override. To choose the directory explicitly, use `roomia --room DIR limits set`. The override lives in `[limits.ACCOUNT]` in `room.toml` with `five_hour_cap`, `weekly_cap`, and an optional quoted `until`. Legacy threshold keys are ignored. Deadlines accept RFC 3339 or an unambiguous local `YYYY-MM-DDTHH:MM`. The CLI stores them in UTC. A missing deadline means no expiry, an expired deadline restores the general caps, and a malformed override blocks calls to that account. Roomia warns and ignores room overrides until the workspace is trusted. Linux role sandboxes mount `room.toml` and the Roomia configuration directory read-only, with separate writable mounts for selected provider state.

agy reads quota with `agy -p "/usage"` first. The command makes no model call and prints one tab-separated line per pool and window: pool name, window (`Weekly Limit Remaining` or `Five Hour Limit Remaining`), remaining percent and reset time (`tests/fixtures/agy-usage-paid.txt`). Roomia turns remaining into used. The pool's first word is its family, so `Gemini Models` is Gemini and `Claude and GPT models` is Claude. A reset of `1970-01-01T00:00:00Z` means the pool was never used: it reads 0% used with no reset time and no safety margin. Paid plans print both windows, so a family shows `5 h Claude` and `Weekly Claude` side by side (and `5 h Gemini`, `Weekly Gemini`); free and Plus plans may print weekly lines only, and one weekly family stays a plain `Weekly`. If `/usage` fails or prints nothing roomia can parse, it falls back to the `swarm models` probe below, which costs about 1% and sees one window per family, and to refusal-based weekly detection. The refresh intervals and `--refresh --force` are the same for both sources. The five point guard (a live family reading under 5 points left) skips only the paid probe: `/usage` still reads every family then, so one spent family does not leave the others stale. A family the new reading does not name keeps its refusal and the usage recorded since. GPT models map to the Claude family, the pool `/usage` names `Claude and GPT models`. The probe uses its own `swarm models` tool through `agy -p` with low effort. On free and AI Plus plans (`tests/fixtures/agy-quota.json`) resets are days away, so roomia exposes a single `Weekly` window refreshed every six hours without a margin. On paid AI Pro and Ultra plans (`tests/fixtures/agy-quota-paid.json`), resets are within six hours (rolling 5 h windows) and `swarm models` lists every variant and effort level separately (`claude-opus-5-5-{low,medium,high}`, `claude-sonnet-5-5-*`, `gemini-4-{carbon,hydrogen,neon}-{low,medium,high,xhigh}`, `gemini-pro-orchestrator*`). Claude models and Gemini models draw from separate pools with their own remaining percentage and independent rolling reset timestamp (`08:05:52Z` for Claude vs `08:04:08Z` for Gemini in the paid fixture). Variants and effort levels within a family share that family's pool and reset time; higher effort changes the thinking-token spend per call (`cost.rs` budgets 10k, 40k and 80k thinking tokens for low, medium and high/xhigh/max, billed at the output rate) rather than using a separate pool. Models whose ID ends with `-low`, `-medium`, `-high`, `-xhigh` or `-max` carry their effort in the name and refuse `--effort`, so `adapters/agy.rs` drops `--effort` for them.

Roomia groups `swarm models` entries by the model name prefix (`Claude`, `Gemini`, or the prefix itself for any unknown model), takes the lowest remaining percent in each family, and on 5 h windows subtracts `SAFETY_MARGIN` (2 points) because readings are whole percents and entries in one family can differ by a point. Paid 5 h readings use windows named `5 h Claude` and `5 h Gemini`, refreshed hourly (`FIVE_HOUR_READ_INTERVAL`). Routing, cap checks, and `record_agy` usage/429 tracking select the matching family window from the call's model (`gemini-*` -> `5 h Gemini`, `claude-*` -> `5 h Claude`), falling back to the lowest-remaining family when the model is unknown or omitted. A probe costs about 1% of the default model's pool. An explicit CLI or MCP quota query can refresh an absent or expired reading or one past its read interval (six hours weekly, one hour for 5 h); `roomia quota --refresh --force` refreshes immediately under the 5-point guard or retry interval. Roomia also refreshes after eight calls and on a 429, with a ten-minute retry interval after a failed probe. Routing and MCP room status use the cache. Between readings, estimates add 1.0 point per call plus 0.10 per 1,000 extra input tokens and 0.22 per 1,000 output tokens reported by Roomia calls (calibrated on the weekly allowance; uncalibrated on 5 h pools). An expired or missing reading without an active refusal leaves agy eligible when no cap is configured. During a running agy call, the watch only sees readings refreshed from outside the call. It cannot measure that call's spend as it happens. Every displayed reading (CLI table and MCP JSON `age_seconds`/`stale`) carries its age and is flagged stale after one minute (`DISPLAY_STALE`); this affects display only, and routing and refresh warnings keep the 30 minute `STALE_READING`. The quota command displays readings such as `94% (read 17:20)` and estimates such as `~91% (estimated, last read 2 h ago)`.

Codex uses exec. The app-server, UI and PTY lifecycle are deferred. `open` prints a Roomia command for the user to run in their terminal. Interactive `open --run` and `lead` require a verified user terminal and count as the user's own provider use, outside delegated quotas. The platform trait provides Linux foreground lookup and group signaling.

## Programs

Code that only one program needs lives in that program's folder (#83). In the CLI that is
`roomia-cli/src/providers/<program>/`: `claude_code` (status line hook, transcript, `lead`, extra
account setup with `claude-account-settings.json`, the finished-job channel and its
`--claude-channel` flag), `codex` (`lead`, extra account setup), `opencode`, `copilot`, `agy` and `devin`
(`lead`; agy also the Gemini handoff hint on quota refusals). In core it is `adapters/<program>.rs`
for calls and `quota/<program>.rs` for quota readers. Shared files (`lead.rs`, `account.rs`,
`mcp.rs` and `mcp/`, `calls.rs` and `calls/`, `quota.rs`, `statusline.rs`) dispatch by adapter name and stay neutral.

What the code shows per program; "no" means roomia has no code for it, "not verified" means the
code exists but was not run against the real CLI here.

| Program | Status line | Finished-job notice | Extra accounts | Leading roomia |
| --- | --- | --- | --- | --- |
| Claude Code | `roomia statusline` command hook (stdin JSON, saves the leader's rate limits) | MCP channel `notifications/claude/channel` when started by `roomia lead` on 2.1.80 or later; plugin pane is a prototype, not verified | `roomia account add claude`: the CLI's own login only; accounts set up earlier with a saved token or key keep working | `roomia lead`, `--mcp-config`; with job notices the local-scope plugin `roomia@roomia-local` by `--channels` (2.1.341+), else a local-scope entry by `claude mcp add-json` |
| Codex | `roomia statusline --standalone` with `ROOMIA_LEADER` (Codex rollouts); not verified as a footer | no; the `inbox` footer on tool replies, `inbox` and `awaitmail` only. `codex queue --message` (0.167.0) can message an existing session; not used by roomia and not verified live | `roomia account add codex`: the CLI's own login only; accounts set up earlier with a saved key keep working | `roomia lead`, `-c mcp_servers.roomia.*` |
| OpenCode | `--standalone` only; not verified | no | no (`account add` refuses) | `roomia lead`, `OPENCODE_CONFIG_CONTENT`; not verified against the real CLI |
| Copilot | `--standalone` only; not verified | no | no (`account add` refuses) | `roomia lead`, `--additional-mcp-config`; not verified against the real CLI |
| agy | `--standalone` only (agy cache); not verified | no | no (one instance only, Antigravity terms) | `roomia lead` runs `agy mcp add` for `roomia` before starting |
| Devin | not verified | no; a Devin leader waits for mail with the blocking `awaitmail` (or `roomia mail await` in the foreground), because a background shell finishing does not start a new turn in Devin | no (`account add` refuses) | `roomia lead`, `--process-model in-process` (attach MCP with `devin mcp add`; not verified against the real CLI) |
| Cursor, local | not verified | no | no (`account add` refuses) | no (`roomia lead` refuses) |

### Running leaders and their sessions

`roomia lead` no longer replaces itself with the CLI: it starts the CLI as its child and stays as
its parent (`lead.rs`, `run_recorded`). While the CLI runs, a record of it is kept in
`$XDG_STATE_HOME/roomia/leaders/ROOMDIGEST-RUN.json` (`roomia-core/src/leaders.rs`): room,
account, program, the CLI's process id and start time, the `roomia lead` process, a random run id,
the session id when roomia knows it, the folder and the start time. The record is removed when the
CLI exits. The CLI keeps the terminal: it is in the parent's process group, the parent ignores
Ctrl+C and Ctrl+\ (the terminal sends them to both) and passes `SIGHUP` and `SIGTERM` on to it;
signals the parent inherited as ignored stay ignored for the CLI. The exit code is the CLI's, or
128 + the signal that ended it.

- **Identity.** The CLI gets `ROOMIA_LEADER_RUN=RUN` in its environment. A process is the recorded
  leader only when its start time (`/proc/PID/stat` field 22) matches and its environment carries
  that run id, so a reused process id is never taken for the leader. A record whose process is
  gone is stale: readers leave it out (`leaders::running_in`, `running_for`), the next
  `roomia lead` removes it (`leaders::sweep`). A process whose environment cannot be read is
  listed as unverified and never signalled.
- **Ending one** (`leaders::end`, used by the app): `SIGHUP`, 3 s, `SIGTERM`, 3 s, `SIGKILL`, 2 s.
  Before each signal the process is checked again, through a process file descriptor
  (`pidfd_open`) opened before the check and used to send the signal, so a process that takes the
  id in between cannot get it. Only the recorded process is signalled. Takeover requires the
  original process to have exited. Processes still carrying the run id get 3 s to exit, with
  `wl-copy`, `xclip` and `xsel` skipped by executable name. Any other process still running is
  reported by name and PID as `LeftOver`. The app can ask the user to continue once the leader
  has exited.
- **macOS and Windows** (#362). macOS verifies start time and run id like Linux and signals only
  the recorded process, but has no process descriptor: the start time is read again right before
  each signal, which leaves a very small window. Windows does not read environments, so pid and
  creation time alone verify the leader; the check and the end use one open handle. Ending it
  there ends its whole process tree at once (a CLI may run under a `.cmd` shim), apart from the
  app itself and the runners of the room's jobs, and no leftovers are listed. Other systems
  refuse. Processor use is not read on either, so the mid-reply check only has the transcript.
- **Mid-reply check** (`leaders::activity`): busy when the session's transcript (known for Claude
  Code through its status line) changed in the last 15 s, or the leader's process tree used at
  least 10% of the processor over the sample (the app samples 0.8 s). An estimate: a leader
  waiting for its model's first token uses little processor time.
- **Session id.** Where the program takes one, `roomia lead` picks a new UUID and passes it
  (unless the user's own arguments after `--` choose the session). For Claude Code the status line
  (`roomia statusline`, when set up for that account) also reports `session_id` and
  `transcript_path`, so `/clear` and `/resume` inside the session update the record.
- **Chat view** (app, `leader.view` or room.toml `[leader] view`): a read-only mirror of a Claude
  Code leader, read from the reported `transcript_path` alone, and only when it is named
  `<session_id>.jsonl`. No status line record, no chat. The terminal is not drawn meanwhile and
  takes no keys.
- **Last session.** A separate record under `leaders/last/` in the same state directory keeps
  the latest session per room and account. It includes the starting folder and time last used.
  `roomia lead` saves it at launch and updates the time on exit. A Claude Code status report
  updates it when the session changes and can fill it in for a leader started by an older binary.
  The app uses the most recent account's session with the resume support below. For an unknown
  Codex id the app opens Codex's session list.
- **Resume and branch.** `roomia lead ACCOUNT --resume [ID] [--fork]` resumes a session, by id or
  from the program's own list where it has one; each program's module builds its arguments
  (`providers/<program>/lead.rs`, `session`) and refuses what the program cannot do. The facts
  per program are `LEAD_SESSIONS` in `roomia-core/src/adapters/<program>.rs`; a unit test checks
  that both agree.
- **End and take over from a terminal.** `roomia leader stop [--pid PID]` and
  `roomia lead ACCOUNT --take-over` (`roomia-cli/src/desktop.rs`) do what the app does, with
  core's `leaders::end_and_check` (which processes left behind still matter) and
  `wake::revoke_record_on_disk`. Both pass `user_command`, so a job or a leader session is
  refused. A take-over needs the running leader's account and a program that can resume, checked
  before anything is ended; with processes left behind it resumes nothing. `roomia update check`
  (core `updates`) and `roomia crash list|show` (core `crash_reports`) share the app's code too.
- **Rooms index.** `RoomsIndex` entries carry `leaders` (running ones); a room with a running
  leader and no jobs is listed too. `roomia status --json` shows them.
- Only leaders started by `roomia lead` are recorded. A CLI started directly, with roomia only
  in its MCP config, is not seen.

What each program supports, checked on this machine with each CLI's `--help` (versions below) and
its docs where they exist. "Session id" means roomia knows the running session's id.

| Program (version checked) | Session id | Resume | Branch (fork) | What the app offers |
| --- | --- | --- | --- | --- |
| Claude Code 2.1.337 | yes: `--session-id UUID` at start; status line reports changes | `--resume ID` | `--resume ID --fork-session`; the binary requires `--fork-session` when `--session-id` is combined with `--resume`, so roomia also sets the branch's new id | both choices |
| Codex 0.167.0 | no: no option to set it, no verified way to read it from a running session | `codex resume [ID]`; without an id, a list of this folder's sessions | `codex fork [ID]`; same list | both choices; Codex shows its list and the user picks |
| Copilot CLI 1.0.118 | yes: `--session-id UUID` at start | `--resume ID` | no option | resume only; branch shown as not possible |
| OpenCode 2.2.6 (private server: 2.5.0) | with the private server (see "OpenCode leader server"): a new leader gets a `ses_` id that roomia picks and creates through the server's API. Without the server, no | `--session ID`; `--continue` takes the last session | no option (help and CLI docs) | resume when the id was recorded; branch shown as not possible |
| agy 1.5.25 | no option to set it; roomia captures the conversation id on exit | `--conversation ID`; `--continue` takes the most recent | no option | resume only |
| Devin (docs.devin.ai; local CLI unavailable in sandbox) | no option to set it | `--resume ID` | no option | neither; the app says the id is not reported and that there is no branch option |
| Cursor, local | `roomia lead` cannot start them | | | |

`roomia lead agy` captures the conversation id from `~/.gemini/antigravity-cli/conversations/*.db` on exit so the app's "Resume last session" button works for agy as well.

Not verified against the real CLIs (no real agent session was started here): that each program
accepts these arguments in an interactive start as its help says, Claude Code's status line
reaching the record, and the processor threshold on a real idle or replying session. Codex's
running session id might be readable from its open rollout file; not checked, so not used.


## Routing

Init writes a commented `routing.toml` and preserves edits. Rooms without it use built-in defaults. Adapter tables support comments, enabled booleans, integer weights and quoted string arrays, including multiline arrays and trailing commas.

Calls use the explicit model; without one the CLI uses its own, and the local adapter takes `Settings::local_model`. Legacy `model` keys in old `routing.toml` files are ignored.

Model permissions live in `crates/roomia-core/src/settings/types.rs` as `ModelPermission` (`Blocked`, `Ask`, `Direct`), `AccountPermissions` (`models` and `efforts` maps keyed by exact id), and the top-level `Settings.model_permissions` field (stored as `{"model_permissions": {"accounts": {...}}}`, so older versions accept it as an unknown key). `Settings::model_mark` checks the file first, then `builtin_model_mark` (`Direct` for `gpt-6.3-astra` on codex, `claude-sonnet-5-5` and `claude-haiku-5-5` on claude, and `gemini-4-neon` or `gemini-4-neon-*` on agy), and falls back to `Ask`; `Settings::effort_mark` checks the file and falls back to `Ask`. In `crates/roomia-core/src/call_policy.rs`, `model_verdict` returns a `CallVerdict` (`Direct`, `Ask`, `Refuse`) by taking the stricter of the model and effort marks: any `Blocked` refuses, `Direct` needs both marks to be `Direct` (a value the call leaves out is not judged), and anything else asks. Older files' per-account defaults become direct marks when read (`settings/check.rs::convert_old_defaults`).

Set `args = ["--search"]` or `effort = "high"` under an agent in `routing.toml`. Trusted rooms
pass extra arguments to both headless calls and `open`. The CLI `--effort` and MCP `effort` override
the agent setting. Roomia supports `low`, `medium`, `high`, `xhigh`, and `max`, subject to the
model and the role’s ceiling. OpenCode and local select model variants. OpenCode’s bundled free
model and Copilot’s `auto` accept no effort override.

`roomia call` and MCP `call_agent` check model, effort, and role before dispatch. An agent’s
`models = ["model-a", "model-b"]` in `routing.toml` defines its accepted models. Codex also supplies
its selected account’s local model catalog and any effort lists it contains. An explicit model
without a known list proceeds with a job warning. To use a model missing from Codex’s cache, pass
`--allow-unknown-model` or MCP `allow_unknown_model: true`. The room’s `models` list still applies.
The manual card reply includes model choices when known, effort choices and
role, and role policy. Auto calls check the primary pick and skip fallback candidates that reject
the settings.

Routing only looks at installed, enabled adapters; nothing narrows them by difficulty (#373), which a call describes with `category` and `level` for the model menu. An MCP auto call of level 1 or 2 may move to a second agent after any failure, one of level 3 only after a usage limit; the level is the call's, else `menu::guess`. `tiers` in an older routing.toml or profile is read and dropped. It skips accounts at cap, usage at 90% of a 5 h window or OpenCode’s estimated free allowance, and usage at 95% of a weekly window. It reads ranges by their high end, then sorts by weight and uses quota headroom to break ties. If usage is known but the reset time isn't, it assumes seven days. Unknown quota leaves agents eligible when they have no configured cap. On a weight tie, unknown free or local usage ranks first and unknown paid usage ranks last.

Kinds of work: `routes = ["review", "explain"]` under an agent lists what the user picked it for (lowercase letters, digits, `-`, `_`). `roomia route --kind review`, MCP `route` and `call_agent` with `kind`, and `Options.kind` in `calls/options.rs` make auto routing consider only enabled agents listing that kind, ranked as usual. Without a kind, `routes` has no effect. A kind absent from all `routes` lists gives an error suggesting an entry in `routing.toml`. If the kind is configured and every matching agent is unavailable, routing reports that no installed agent is eligible for that kind. The key is `routes`, and the call field is `kind`, because `roles` and `role` already mean permission roles (`lock_role`, the allowed list, `call_agent` `role`); those are unchanged.

`roomia route` and MCP `route` report the pick. `roomia call auto` calls the first. MCP can try the next candidate for a junior call after a spawn failure, quota or power refusal, or a failure without a reply. A successful CLI exit or detected workspace changes normally stop fallback. A structured OpenCode free-limit refusal before work starts permits fallback in both CLI and MCP auto calls, even if OpenCode exits successfully. A reply survives later bookkeeping errors. Failures are written to the minutes, and an explicit `model` is passed unchanged to every attempt.

Agent pin (#178, `crates/roomia-core/src/pin.rs`): `roomia pin AGENT` reserves an agent account for the current room and `roomia pin AGENT --remove` releases it. The owner-side record is `pinned = true` on the agent's `[AGENT]` entry in the room's `routing.toml`; because `routing.toml` is per room, every room also reads a user-wide registry, `pins.json` beside the room registry the chair caps read (`~/.local/state/roomia/pins.json`), written under a lock. The pin holds until the person removes it, whether or not the owner room is open. In any other room the agent stays in lists and `room_status`/`roomia status`, marked `reserved`/`reserved_for` with the reason `reserved for room X` and where to change it, and a call to it is refused with the same words: explicit calls refuse in `authorize_attempt`, auto routing skips a reserved candidate in `choose_agents` and refuses with the reason when every candidate is reserved. The owner room's entry carries `pinned`. A pin whose owner room is no longer in the room registry does not hold, and the status line says so; the owner is found through the identity binding, so a rename keeps the pin. A profile never owns `pinned`, so pinning does not make a profiled room custom.

## Agent instances

Use `roomia account add claude --label "Work"` in an initialized room to create an isolated login and
add it to that room. Use `roomia account link claude2` in other rooms that need the account. Removing the
link from a room keeps the login available for other rooms. Accounts created with older versions can
still be called by name and can be linked to appear in routing, quota and the manual index.

```toml
[claude-review]
adapter = "claude"
model = "haiku"
effort = "low"
role = "intern"

[codex2]
adapter = "codex"
config_dir = "~/.config/roomia/accounts/codex2"
label = "Work"
```

Each instance starts with its adapter's defaults. It has its own model, effort, role, routing weight,
icon, session lock and session history. Extra arguments follow workspace trust. Called instances
cannot delegate. Job records and cost entries include the instance name and, for named instances, the
account name. Continue a job with the same instance or use
`roomia call auto "follow-up" --continue JOB --plan none --reason "follow-up: JOB"` to select it.

Without `config_dir`, an instance shares the adapter's default login. An isolated instance uses an
existing directory. Paths may be absolute, relative to the room, or start with `~/`. Roomia resolves
symlinks and rejects paths that overlap the default Claude or Codex login. `roomia login NAME` opens
the provider CLI with the selected directory in its child environment. OpenCode variants with a separate
directory use separate XDG config, data, state and cache directories. In `hide-secrets` mode, Roomia
masks other instance directories and mounts the selected provider's state for the call.

Account names (`roomia-core/src/names.rs`): every account keeps a stable id (`claude`, `codex` for
the primaries, `claude2`... for the others) that jobs, `costs.log`, session maps and `routing.toml`
record. `roomia account rename ID-OR-NAME NEW` stores a name for it in
`~/.config/roomia/names.json`, once for every room (NEW equal to the id drops it). Output shows the
name (briefing, quota, route, `call_agent`'s `agent`, cost tables, account list, status line); input
accepts the name or the id (calls, quota, `lead`, `ROOMIA_LEADER`, `[posture] leader`, alias, order),
a room instance of that name winning. A name may not be another id or name, and new accounts may
not take one. A name never changes with the role: the briefing shows `claude2 (leader)` and
`claude (primary)` as marks. `~/.SERVICE-NAME` is recognised for the id and the name.

Primary and leader (`account.rs`, `instances::leader`, `lead.rs`): accounts live once per
user in `~/.config/roomia/accounts.json`; rooms choose from them. The primary of a service is its
built-in agent (`claude`, `codex`) on the CLI's default dir (`~/.claude`, `~/.codex`, or
`ROOMIA_PRIMARY_CLAUDE_DIR` / `ROOMIA_PRIMARY_CODEX_DIR` when the main login lives elsewhere). It never
follows the `CLAUDE_CONFIG_DIR` / `CODEX_HOME` roomia inherited: that belongs to the leader's session,
which may be another account, so a built-in call drops that variable and the service's sign-in
variables. `roomia account order claude3 claude2` sets the preference after the primary (default: by
name); `account list` marks `primary`, `#2`... and the briefing shows `claude (primary)` when there are
several. Routing passes instances in that order and breaks ties with it (same adapter only). The
leader's account is found without reading credentials: `ROOMIA_LEADER` (set by `roomia lead`), then
`[posture] leader`, then the session's config dir matched against the primary, each account's dir,
its aliases (`roomia account alias claude2 DIR`) and `~/.SERVICE-NAME` by convention (for example
a wrapper that sets the account's config directory). The status line saves the reading under that account,
so the leader's quota and the briefing agree; an unknown dir is shown as `claude (DIR)`, never as the
primary. Aliases and conventional dirs are masked in sandboxed calls like account dirs. `roomia lead
ACCOUNT [-- ARGS]` starts the CLI as its child (see "Running leaders and their sessions" under Programs) in the account's interactive dir (first alias, else
`~/.SERVICE-NAME`, created 0700; the primary in its default), never the dir jobs use, with
`--mcp-config` for roomia (`-c mcp_servers.roomia.*` for Codex), `ROOMIA_LEADER`, `MCP_TOOL_TIMEOUT`
and, for Claude outside `~/.claude`, `~/.claude/CLAUDE.md` via `--append-system-prompt`. Codex only
prints a note when the dir lacks `AGENTS.md`. In `instances.rs`, `Instance::login_state` checks
Claude and Codex in the account's config directory with `claude auth status` and `codex login status`.
Roomia discards status output and caches only the three-state result and its timestamp for 60 seconds.
Copilot uses a fresh `gh api copilot_internal/user` quota reading, and agy uses its CLI's `/usage`.
OpenCode and local return `Unknown`. Profile checks can report a confirmed logout, while an
unknown result leaves the agent eligible for routing.

Saved tokens and keys (#310, #340): a new account uses only its CLI's own login; `account add` has no
other method. An account set up earlier with a saved token or key (`"auth": "token"` or `"key"` in
`accounts.json`) keeps working, and roomia still reads `.roomia-secret` in its folder for it.
`accounts::saved_login_env` is the only reader: it refuses a symlink or a file others can read, and
returns the CLI's sign-in variables (`CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY`, or
`OPENAI_API_KEY` and `CODEX_API_KEY`). Its two callers are `account::env` in `roomia-cli` and
`checkout_call_config` in `adapter/follow_up.rs`; the value goes only into the child's environment.
`login_state` reports such an account as logged in without running a status command. `roomia account
login NAME` runs the CLI's own login and, once it succeeds, sets `auth` to `login`; the file stays
and is not read again. A login account never reads the file. Nothing in roomia writes or deletes the
file itself (`account remove` deletes the account's whole folder, as for any account).
`tests/no_credential_reads.rs` allows exactly these lines and fails on any new one.

`roomia lead opencode`, `copilot`, `agy` and `devin` start that CLI's primary in its own default dirs and
environment (no `AUTH_VARS` removed, no `CLAUDE_CONFIG_DIR`/`CODEX_HOME`/`MCP_TOOL_TIMEOUT`).
OpenCode gets `mcp.roomia` (`type = "local"`, `command` array, `environment`) merged into
`OPENCODE_CONFIG_CONTENT`, the variable its adapter already uses; Copilot gets
`--additional-mcp-config` with an `mcpServers.roomia` object. For agy, every `lead agy` launch
runs `agy mcp add --env KEY=value ... roomia -- <roomia> --room <room> mcp` (add or update) before
starting agy, refreshing `ROOMIA_LEADER_RUN`. agy writes its own MCP config; roomia never opens
it, since it can hold other servers' keys. If the command fails or agy is missing, the launch stops
and shows the command to run by hand. The agy entry is global, so the most recent launch sets the
room for later agy sessions. The registration tests use a fake agy. Devin runs with `--process-model in-process`, leaves permission mode
to the user's own settings (never passing `dangerous`), and does not edit Devin's `mcp_config.json`
(attach roomia with `devin mcp add`). Every server block (Codex too, as `mcp_servers.roomia.env.ROOMIA_LEADER`)
carries `ROOMIA_LEADER`, since a CLI may start MCP servers with only a few of its variables. Tested with fake executables
(`tests/lead.rs`); the Copilot flag and the OpenCode config keys were not run against the real CLIs
here. Gemini CLI is not a `lead` target: register roomia in `~/.gemini/settings.json` (below) and
set `ROOMIA_LEADER=agy` in that server's `env` if posture should use the agy account.

For Claude Code 2.1.341 or later, `roomia lead` loads the Roomia channel from a local plugin with
`--channels plugin:roomia@roomia-local`, which shows only the small "Channels
(experimental)" banner (checked by hand on 2.1.341; earlier versions were not tried, so they keep
the development flag below). The plugin is `channel-plugin/` in the repository (marketplace
`roomia-local`, plugin `roomia` with MCP server `plugin:roomia:room`), embedded in roomia
(`providers/claude_code/channel_plugin.rs`). Before it starts Claude Code, with the leader's
environment (its `CLAUDE_CONFIG_DIR`) and in the folder the leader starts in, `roomia lead` runs
`claude plugin list --json` and uninstalls any legacy Roomia plugin it finds in local scope for
that project. To install `roomia@roomia-local`, it writes the marketplace into
`$XDG_DATA_HOME/roomia/channel-plugin` (default `~/.local/share/roomia/channel-plugin`), checks
`claude plugin marketplace list --json`, and runs `claude plugin marketplace add DIR` if
`roomia-local` is absent. It then runs `claude plugin install roomia@roomia-local --scope
local` (or `claude plugin enable … --scope local` when it is installed but disabled; an "already"
failure counts as done). If the machine or the organization restricts channels with
`allowedChannelPlugins` in Claude Code's managed settings, add `{ "plugin": "roomia",
"marketplace": "roomia-local" }` to it; otherwise Claude Code prints "plugin roomia@roomia-local is
not on your org's approved…" and does not deliver the channel's job notices (the plugin's tools
still load). Local scope, not user scope: the plugin's server is
`roomia --room ${ROOMIA_CHANNEL_ROOM} mcp --claude-channel`, and in a session that did not set
`ROOMIA_CHANNEL_ROOM` it fails. Claude Code's install writes `enabledPlugins` into the folder's
`.claude/settings.local.json`. The launch sets `ROOMIA_CHANNEL_ROOM`, `ROOMIA_LEADER` and
`ROOMIA_APP_RECORD` (empty outside the app) on Claude Code, puts roomia's own folder first on
`PATH` when the `roomia` found there is another file, passes no `--mcp-config`, and puts
`--channels` last (before a `--`). A local `roomia` entry of ours (below) is then removed. With
notices off, a plugin enabled for the folder is disabled (`claude plugin disable … --scope
local`). If any plugin step fails, `roomia lead` prints one line and goes on with the development
flag below.
`roomia lead` atomically replaces stale embedded files in the local marketplace and Claude's plugin cache.

For Claude Code 2.1.80 up to 2.1.340, or when the plugin fails, `roomia lead` requests the channel
with `--dangerously-load-development-channels server:roomia`; Claude Code then shows a "WARNING:
Loading development channels" screen and asks for confirmation at startup.
That option finds only a server in a project `.mcp.json` or in Claude's local scope; one given
with `--mcp-config` is reported as not configured (seen live on 2.1.337, #82). So before it
starts Claude Code, `roomia lead` runs `claude mcp get roomia` and then
`claude mcp add-json --scope local roomia` with the leader's environment (its `CLAUDE_CONFIG_DIR`)
in the folder the leader starts in. The entry runs `roomia --room ROOM mcp --claude-channel` with
`ROOMIA_LEADER` in its `env`. A local `roomia` entry that runs roomia's MCP server is removed
first, so a stale room or leader is replaced on every launch. Any other `roomia` entry, in any
scope, is left as it is. That launch then passes no `--mcp-config`, so there is one `roomia`
server, and the channel option goes after the other arguments (before a `--`), since it takes
every following non-option word as a server name. If the check, removal or registration fails,
or the `roomia` entry is not roomia, `roomia lead` prints one line and starts as before:
`--mcp-config` without the channel flag. With notices off (setting, flag, or a version before
2.1.80) the same check runs, and a local entry with `--claude-channel` is removed, so a leftover
cannot send notices or name another room. A local roomia entry without that flag is the user's
own and stays. Only `claude mcp` and `claude plugin` commands are used; roomia does not read or
write Claude's config files, and roomia itself writes no project file (the plugin install does,
above). The check costs one `claude mcp get` per launch, which also connects to the configured
server, plus `claude plugin list --json` on the plugin path, after install, and with notices off.
Two leaders started in the same folder with the same config dir share the entry; the later launch's room wins
for any restart of the server. Tested with a fake `claude` (`tests/lead.rs`); the `claude mcp get`
output format is taken from 2.1.x and anything it does not recognize counts as not roomia. The
`claude plugin list --json` and `marketplace list --json` shapes (`id`, `scope`, `projectPath`,
`enabled`; `name`) are assumed, not seen live; anything unrecognized means "not installed", so
the install runs and an "already" failure is accepted.
Once the MCP connection is initialized, Roomia sends one notice for unread background jobs that
finish close together, one event line each (job ID, status, task). The channel reads the room's
event log (`events.jsonl`) after the leader cursor (`leader-inbox.json`), as MCP `inbox` does, and
sends only job events whose result the leader has not read. A notice is not an acknowledgement:
only `inbox` moves the cursor, so each new connection (a reconnect or a restarted server) sends
every unacknowledged unread finish again, once per connection. Use `job_result` to read the results.
Notices are on by default: set `channel = false` under `[on_finish]` in `room.toml` to turn them off,
or pass `roomia lead ACCOUNT --no-job-notifications` to switch them off for one launch. This setting applies at startup.
`[on_finish] verbosity` (`short`, `normal` default, or `full`) sets notice detail (`short` is one line with job ID and state; `full` adds diff stat and check counts).
[Claude Code channels](https://code.claude.com/docs/en/channels-reference#test-during-the-research-preview)

Portable leader identity: any MCP client can name its account with `ROOMIA_LEADER=NAME` in the
roomia server's `env` for one session, or with `[posture] leader = "NAME"` for every session.
The environment takes precedence. NAME can be a built-in adapter (`agy`, `opencode`, `copilot`
and others), a registered account or a room instance. The leader uses its adapter's quota reader even when the room never routes
jobs to that account. With `ROOMIA_LEADER=claude`, `codex` or `opencode`, also set
`ROOMIA_LEADER_DIR` to an existing absolute account directory for the briefing and standalone
status line. For an isolated OpenCode profile, use the directory containing its `config`, `data`,
`state` and `cache` subdirectories. An unregistered directory is shown with its path. agy and
Copilot each use their existing single-account quota source. The briefing reports an unknown
account when a name cannot be resolved and gives quota guidance when a reading is unavailable.

Codex quota and usage fallback read rollouts under the selected directory. When a Codex run fails, roomia reads its rollout (the session file, never `auth.json`) for the provider error in `task_complete.error` (or an `error` event), such as a safety refusal that `codex exec` does not print, and puts it with the tokens used in the failure message; the cost log gets the same token counts. Claude's stream events and
status line readings use a cache keyed by the canonical config directory. Legacy room readings apply
to the default Claude login. `roomia quota` and MCP `quota` show one reading per account, including
the agent names that share it. Automatic routing ranks eligible instances independently. MCP automatic
retries skip other instances of the same adapter unless `[accounts] failover = true` is set in
`room.toml`. Explicit calls stay on the named agent.

Read the bundled cards in `crates/roomia-core/agents/` via `roomia agents --manual [agent]` or MCP
`agent_manual {agent?}`. Instances inherit the adapter's card. The card then adds the user's notes from
`~/.config/roomia/agents/<name>.md` (shared by every room) and the room's notes from `agents/<name>.md`,
in that order, 40 lines in total. `agent_manual {agent: "leader"}` returns the leader card
(`agents/leader.md`, working rules for a leader without private memory); `leader` is not a callable
agent.

Use `roomia lessons add AGENT "text"` or MCP `agent_lesson` to log a one-line judgment of up to 300
characters in `<room>/agents/<name>.lessons.log`. The entry includes its date and the latest completed
job's ID, model, effort, role, wall time, token counts and median comparison when available. Select
an older job with `--job ID` (MCP `job`). The comparison uses up to 30 earlier jobs of the same agent
in this room's `costs.log`. At completion Roomia logs input, output or adapter time at least twice
or at most half the positive median, quota and timeout stops, merge conflicts, tests that pass on
retry, and reports of failed Cargo tests when the merge queue's tests pass.

Set `[lessons] max_lines` in `room.toml` to change the default of 100 entries per agent. At the limit
the next CLI command or MCP tool reply tells the leader once per log. `roomia lessons review AGENT`
and MCP `agent_lesson_review` group entries by case, punctuation and whitespace, show matches in
other agents' active logs, and list the current card and the cost of adding each point. The token
estimate is one token per four bytes including the bullet and newline. The keyword check looks for
the candidate's keywords together on one card line. A review at or above the limit (the point at
which the notice calls the log full) appends the active entries to `<name>.lessons.log.old`, keeping
earlier archives, and resets the log to its header. A blank or broken line in a log is skipped with
a warning and left in the file.

`roomia lessons promote AGENT "text"` appends one bullet to the room notes. Add `--user` to append
to the user notes shared across rooms. The manual card shows notes within its existing line budget.
Older user-wide `<name>.lessons.md` files remain on disk for reference.

## Roles and folder trust

`roomia agents` and `room_status` expose each agent's default role, ceiling, allowed roles,
roles that need approval, and the default role's Git and edit actions. Set the ceiling with
`role = "intern"`, `role = "junior"` or `role = "senior"` in the agent's routing table.
Calls above the ceiling need per-call approval in the app or with `roomia approvals` in the user's own terminal. Calls that ask for senior while
`roles.senior` is off are refused immediately.

`default_role` in `crates/roomia-core/src/roles.rs` now gives `codex`, `claude`, `cursor` and `devin` the `junior` (`Role::Contributor`) ceiling by default, alongside `opencode` and `copilot` (`agy` and `local` stay `intern`), so no adapter gets `senior` by default. `senior_capable` in `roles.rs` still names `codex`, `claude`, `cursor` and `devin`, which keeps the `workspace = shared` handling in `crates/roomia-core/src/route.rs` unchanged.

Init fills new configuration files with commented defaults. `roomia trust [PATH]`, `untrust [PATH]`
and `trust --list` use canonical workspace paths in the external state directory. For `init`, a terminal can
answer the trust prompt. MCP uses form elicitation when the client declares support. A status query
and the first untrusted call reply show the trust command and ignored keys.

Role policy clamps the call's hard timeout to `max_time`, rejects effort over `max_effort`, and checks
`max_tokens` against provider-reported input plus output. Going past `max_tokens` is only reported when
the job also fails, as a large job that works is normal; `hard_max_tokens` stops the job either way. Streams that report individual requests can be
stopped when the reported budget is exceeded. Providers with end-of-call usage can report overages after
the call has incurred them. `session_continue` controls whether a call can resume a provider session.
Calls with a small role token warning threshold (intern: 120,000 weighted tokens, hard cap 360,000) warn the leader before starting; tasks over 1,500 characters get a stronger warning.
Senior gets a shell for building and testing. Intern and junior have no shell. OpenCode also
selects a disabled shell interpreter for those roles.
Restricted child processes skip global and system Git config, clear injected config, and set only
Roomia's hook path and `core.fsmonitor=false`. They also disable paging and optional Git locks and
set the external diff helper to `/bin/false`. [Claude Code permissions](https://code.claude.com/docs/en/permissions#read-only-commands), [OpenCode shell matching](https://opencode.ai/docs/permissions/#scanner), [Git environment](https://git-scm.com/docs/git#_environment_variables)

`delegate` controls Roomia delegation, with additional native subagent controls where supported.
`room_writes` covers the board, minutes and backlog. Roomia itself still records jobs.

Use `roomia call AGENT TASK --read-only --plan none --reason "standalone: review the change"` or pass `read_only: true` to MCP `call_agent` to
review with the selected role's shell permissions. Calls with `kind: "review"` also use this
mode. The Linux sandbox mounts the workspace and room read-only, including deliverables and
Git metadata, and the call runs in the current checkout. If the sandbox is unavailable, the
call is refused. Put findings in the reply.

Hooks and read-only mounts enforce commit restrictions. Between-HEAD changes count as workspace
changes for retry decisions. The edit-scope and protected-file audits use Git status against the
captured HEAD so a leader commit can coexist with a dirty write on the same path. For roles that
can commit, the audits also check net committed changes observed while the call was the sole
active job. A leader commit during such a call can be attributed to the role. Protected-file
hashes can establish a violation for a lone writer even if Git ignores the path or it lies outside
the workspace. When calls overlap, the audit needs workspace evidence that attributes a protected
path to the job. Violations describe conditional path recovery. If the
pre-call file differed from Git’s index, recovery may require the leader's pre-call copy. Job JSON
and cost rows carry the chosen role, including calls made by a detached runner. Claude’s text status
line displays the role inline.

## Job checkouts

Writing jobs run in their own Git checkout by default (`[workspace] worktrees = true`). Roomia
makes a shared clone of the workspace under `$XDG_STATE_HOME/roomia/worktrees/` (Git objects come
from the project through an alternate) and checks out the room branch there. After the agent
finishes, Roomia commits the job's changes (#80: edits to tracked files, plus new files inside the
call's declared `paths`, from MCP, plan tasks or `call --path`, or inside an `access.edit` or
`access.move` folder or equal to a path named there, read from the job record at every seal (#347);
`job_review_diff` ends with the files left out and why; any other untracked file stays in
the checkout, the job ends `blocked` naming it, and the leader commits or deletes it there before
`roomia merge retry`; the merge record's `tests_run` is 0 when no tests ran), releases the chair and the agent lock, and queues the
job in the workspace's merge queue. The queue merges each job onto the current branch (with `[merge] batch`
on, up to four at once when they can share a test run, see Batches below), runs the
`[tests]` commands in a separate integration checkout (sandboxed unless `[merge] sandbox_tests =
false`), and fast-forwards the branch only when they pass. A job that conflicts, fails its tests
(after its fix rounds when `[check]` is on, see Check below) or
meets uncommitted edits to the same paths ends `blocked`, and its checkout stays for recovery
(`roomia worktrees`, `roomia merge retry ID`). Deliverables-only and read-only roles never get a
checkout.

Leader review (`[merge] review`, #350 3f). `leader` (default) holds a job only when it left what it
declared; `always` holds every job that changed something (the old `leader`); `none` holds none.
`Jobs::review_reason` in `jobs/review_policy.rs` is the one place that decides, and its line is kept on the job
as `review_reason` (job result, `job_status`, the waiting outcome). Under `leader` a job that
changed or left out something waits when: it has no `paths` or `access` to compare with; a changed
path, or an untracked file the seal left out (kept deliverables aside), is not covered by `paths`,
`access.edit`, `move` or `shared` (the seal's rule: a folder needs a trailing `/` in `access`); it
has `shell_deviations`; or its role is not intern or junior and it was `shell_free`, had no
`expected_shell`, or its commands were not seen (`shell_seen`: only adapters that report
`shell_commands`, claude and codex; a fix round starts it over). A job that changed nothing never
waits. In every mode a job replayed without a parent that did not land waits (see Start from pending
work). A job that already has a review stays in review. After an approval, the commit of a fix
round (`fix_head`) waits only when what it changed since the approved commit is outside the
declaration; any other new commit waits. A conflict resolution on a job with no review is checked
against the room head it was resolved on. The rule reads every commit the queue takes over, also for
a job that needed no review before (`Step::adopt_head`): when the checkout no longer holds the queued
commit at the job's turn, before a retest or in a recovery, the new commit lands only if the rule
lets it. A checkout that cannot be read then blocks the merge; it never counts as unchanged. The room
head of each resolution is saved in `worktree.json` (`resolutions`) before the resolution starts, so
a recovery or a retry after a crash compares with it too (`Worktree::resolved_on`), and the review
diff starts there. Compared with the starting commit, a resolution that undoes room work shows
nothing. A saved room head counts only while the target branch still holds it (#356). When the branch
was reset below it, landing the resolution would bring the discarded room changes back, so the job
waits for review also when its declaration covers the files, and the diff starts at a commit the
branch holds. An approval of a diff that started at the discarded head no longer counts. The queue
asks again at the job's turn and after the tests. With `review = "none"` a job without a review still
lands.

Reviewed marks (#226, #255, `jobs/reviewed.rs`). The leader and the user each have one mark on a job,
made with the receipt of a diff that party was shown, before or after landing: `roomia merge review ID`
then `roomia merge mark-reviewed ID --receipt R`, MCP `job_review_diff` then `job_mark_reviewed`, or
the app's Jobs tab. An approval sets the approver's mark, and an approved record from before the marks
counts as the leader's. A landed job with no mark reads "not reviewed"; a job that did not run in its
own checkout keeps no diff and gets no tag. A landed job's changed files and diff start at its
recorded `source.base`, or at the newer room commit it took in since (`own_start` in
`workspace/diff.rs`), never just at its fork from the room branch, which would count a pending parent's
files. A send-back drops both marks. `[merge] approver = "user"`
(default `any`) lets only the user approve; the leader can still send back and reject. The CLI is the
user only from the user's own terminal, MCP is always the leader, and the app is the user.

Handoff and next step (#226, `jobs/reviewed.rs`). The user can send a job waiting for review to the
leader's mailbox (app "Send to leader review", `roomia merge ask-leader ID [--reason]`), once per
commit; the job keeps waiting. A rejection's reply lists `next_steps`. For a rejected job the user
picks one (app buttons, `roomia merge next-step ID redo|stronger|effort|later|leader`; `leader` only
when the user rejected, in the app). The choice goes to the leader's mailbox, and the leader places
the call; `later` sends nothing. Roomia starts no call by itself and locks no tool.

Revert (#170, `jobs/reviewed.rs`). `roomia merge revert ID` (the user from their own terminal, or
the leader) and "Revert" in the Jobs tab take back a landed job. The revert is a job of its own
(agent `roomia`, role junior, `paths` the reverted files, `reverts` / `reverted_by` on the records)
with one new commit that reverses only that job's own changes (from `own_start`,
`Worktree::commit_revert`), and it goes through the merge queue and its review rules like any job.
Later changes that overlap it refuse it before any job is made; a conflict that appears in the queue
parks it, and no agent resolves it. History is never rewritten.
`roomia merge revert ID --only 2,3` takes back only those changes, split and numbered as for an
approval in part (below) but on the landed job's own changes, so later work never renumbers them;
`roomia merge review ID` lists them for a landed job too. It replays the change from the landed
commit to its tree without them (`Worktree::revert_target`). The revert job keeps the numbers in
`reverts_only`, and `standing_revert` then names no job, so the rest can still be reverted, one
revert at a time. Naming every change is a full revert. The app only reverts whole jobs.

Nobody answers (#226). `[merge] unanswered_review` is `wait` (default), `land` or `park`, and
`unanswered_after` (unset: at once) how long a review waits first. No daemon applies it
(`Jobs::answer_unanswered`): the leader's MCP server on each reply and in the Claude channel watch,
the app for the selected room and `roomia jobs` from the user's terminal do. `land` writes the
approval with no party's mark, so the job reads "not reviewed"; it never lands a review held for
dropped parents or discarded room changes. `park` frees the chair as a parked merge, and
`roomia merge retry ID` opens the review again.

Automatic reviewer (#226, #170, `jobs/auto_review.rs`). `[merge] auto_review` (off by default) has a
cheap model of another provider than the job's author read the diff of a risky job before a person
does. `Jobs::request_merge_review` runs it, once per sealed commit, and the verdict is kept on the
job (`auto_review`). Risky (`risk`): a path or changed line that looks security sensitive, the merge
queue, the vault, configuration, or more than 300 changed lines or 15 files. These are name and text
matches, so they flag too much and can miss a change. A diff reply (`job_review_diff`) names the
reason as `change_risk`, with `auto_review` on or off; it holds nothing. A security sensitive change is never sent to
the model: it always waits for a review. It clears only with the exact verdict line its prompt asks
for, carrying a token made for that call; anything else escalates, including a quota, role or agent
refusal. Nobody having read a risky commit holds it too.

- A clear verdict lifts no hold of the review rule (`always`, out of the declaration, shell); it only
  says so in `review_reason`. A job the rule would let through lands, tagged `not_reviewed` and
  `auto_cleared` ("model checked, no person"). An escalation waits for review, and
  `unanswered_review = "land"` does not land it. It also applies with `review = "none"`.
- A job waiting on an approval of that commit, one sent back and a revert are not read. A commit that
  changed after an approval is read from the approved one.
- Cost: no call when the prompt (chars / 4, plus 300 for the reply) is over 5% of the input and
  output tokens `costs.log` has for the job, or the job reports none; it escalates instead. The
  agent CLI's own system prompt is not counted.
- Who reads: `auto_review_agent`, with `auto_review_model`, or else the agent with quota left of the
  highest weight. Claude reads with `haiku` unless a model is named. The
  provider is told from the model's name, else the adapter.
- The call is an ordinary one (`adapter::call_reviewer_with`): role `intern`, read only, no shell,
  low effort, its own job in a chair the merging job takes for it, with the usual quota and limit
  checks. Roomia sends only the diff, but a read-only call can still read the workspace.

Review all and overdue (#255, Jobs tab). "Review all with AI" (`Jobs::bulk_review_plan`, then
`roomia merge ai-review --agent A --apply ID...`) has one agent read every unreviewed job, waiting
or landed, after showing the count and estimated tokens. It ignores `auto_review` and the 5% cost
limit, still needs another provider than the author and never sends a security sensitive change.
The verdict is kept like the automatic one (`auto_review`): no party's mark, nothing approved or
landed. A job that landed outside the queue and a revert are left out. "Send overdue to leader"
(`Jobs::ask_leader_overdue`) mails once, in one message, every job with no party's review for
`jobs.review_overdue_minutes` (60), counted from the review request or the job's finish.

Approval in part and line notes (#170, `workspace/hunks.rs`). A waiting job's diff is split into
changes numbered from 1: one per hunk, or a whole file for a new, deleted, binary, mode-changed,
link or type-changed one, and one change for both sides of a rename or of a file swapped with a
folder. Approving with changes dropped (app Jobs tab, `roomia merge review ID` to list them, then
`merge approve --drop 2,3`) builds the kept commit from the two blobs of each file, never with
`git apply`, and approves that commit through the usual merge gate, which is where a kept change
that needed a dropped one fails. Its parent is the job's start (and the room commit of a conflict
resolution), not the reviewed commit, so dropped work never enters room history; the reviewed
commit stays on `roomia/dropped/ID-HEAD` and the dropped part as a patch in the room's `saved/`
folder. A fix round after such an approval is told not to bring the work back and is always
reviewed again. Dropping every change is refused (reject instead). Line notes go with a send-back,
as `FILE:LINE` (`(removed line, old file)` for a deleted line): click a line in the app, or
`merge send-back ID --line FILE:LINE NOTE`. MCP has neither option.

`[merge] on_conflict` can resume the job's session (`same_agent`) or call `resolver_agent` (`resolver`) once in the kept checkout, then rerun the merge gate and park the job with a reason if the call or gate fails or a conflict remains. A merging job holds no chair, so the queue first waits for one (queued jobs leave it the next free one), lends it to the resolver and frees it again. No chair wait has a time limit (#349): a queued job, a conflict resolution and a send-back wait until a chair is free, the job is cancelled or the process is stopped. One wait ends with an error (#359, `Jobs::ensure_chair_can_free`): a leader waits for the job in the foreground (`leader_call` on the record names that process; background, handed-off and unattended work has none) and every chair the job could take is held by a job in review, a blocked job with a session or an open conversation, which only that leader can settle. The error names them. Queued time is not elapsed time, never counts against an estimate or limit and records no overrun; a queued job whose process died is marked failed.

At most eight jobs of a room are unfinished at once (`MAX_UNFINISHED` in `jobs.rs`, #350), because a merging job holds no chair. Running, fixing and merging jobs count, also while they wait for the merge queue or a chair to fix; jobs in leader review, blocked, parked, finished or waiting for a job they started from do not. At the cap a new call stays queued even with a free chair, with the reason as its `phase` in `room_status` and `job_status`, and starts when the count drops. The cap never holds a fix round, an approved review, a send-back, a job that moves to a fallback agent or a conflict resolver (`uncapped` on the queued record), so the count can pass eight for a while.

`[merge] batch` (`crates/roomia-core/src/call_policy.rs`, default `false`) lets queued jobs share a test run and land as one merge commit, see Batches below. With it off every job is tested and lands alone. It is read when a job gets the turn, so a change counts from the next one. A batch that a dead process left behind is recovered in both cases.

`[merge] max_parallel_gates` (`crates/roomia-core/src/call_policy.rs`, `crates/roomia-core/src/admission.rs`) limits how many test gates run at once, counting the integration checkout. It defaults to 2 and refuses 0 (must be at least 1); a gate takes its slot under the ledger lock (`admission::acquire_slot`, one `<pid>.slot` per gate for the whole run) and waits in phase `waiting for a gate slot` when the cap is reached. `[merge] gate_test_threads` (`crates/roomia-core/src/test_runner.rs`) is an optional integer (at least 1, unset by default); when set, gate check commands receive `RUST_TEST_THREADS=N` and `CARGO_BUILD_JOBS=N` unless the command environment already sets them.

Set `worktrees = false` under `[workspace]` in `room.toml` to turn this off for a room; writing
jobs then share the workspace under the locks below, as before. MCP `call_agent {worktree}` and
`roomia call --worktree[=false]` override the room for one call. When a worktree cannot be used
(no Git, the workspace is not the checkout root, a detached HEAD, a branch without commits, a room
directory tracked in Git, submodules or Git LFS) the job uses the shared checkout and lock. The
reply only warns about this when the room or the call asked for worktrees explicitly.

roomia never runs `git init`. `roomia init` and the app's New room refuse a workspace that is not inside a Git repository (`workspace::require_git_repository`) before writing any room file. Windows port: git for Windows is required too, since every chair works in its own worktree.

Before the room's first job checkout, the call shows a disk estimate once: the tracked files at
HEAD and the ignored build directories (`target`, `node_modules`, `.venv`, `venv`, `build`,
`dist`) in the workspace. The CLI prints it before a blocking call starts. MCP runs that call in
the background with the estimate in `warning`, so the leader reads it while the job starts.
`roomia worktrees` repeats it. The room file `.worktree-notice` records that it was shown.

Each checkout starts without build output. On this repository a checkout takes about 0.05 s and
3.7 MiB, and a job that builds pays a cold build of about 35 s and 1.4 GiB in its own `target/`
until its checkout is removed. A shared `CARGO_TARGET_DIR` saves little here, because the
workspace crates rebuild in every new checkout (issue 72 J9 report). Accepted checkouts are
removed; `roomia worktrees --clean` removes merged leftovers. `roomia worktrees remove JOB_ID`
deletes one job's retained checkout, private repository and starting ref after confirmation
(`--yes` skips it), lists commits that never landed, and refuses a running or queued job.

Build caches (#232, `roomia-core/src/workspace/build_cache.rs`): a kept checkout keeps its build
folders only while the job may return to its session there (queued, running, merging, blocked,
failed and waiting for a retry). `build_cache::release` deletes them once `Job::session_ended`
holds: the merge landed, the job is done, it was cancelled with no session, or its finished
result was dismissed (`job_dismiss`). Hooks: the merge queue's `finish` and `recover`, `cancel`
in `jobs/wait.rs` and `dismiss_as` in `jobs/conversation.rs`. A build folder is a real folder named `target` holding
`CACHEDIR.TAG`, `.rustc_info.json` or a `debug`/`release` folder, with no file Git tracks;
symlinks are never followed, `.git`, `node_modules` and the outbox are not searched, and nothing
is deleted while a process's current folder is in the checkout (Linux `/proc`) or a Cargo
`.cargo-lock` is held. The folders move under the jobs lock to `<job dir>/build-trash` and are
deleted after it; the result goes to `jobs/ID.merge.log` (`build cache: ...`), a failure also to
stderr, and never fails the caller. `roomia worktrees --clean` first runs `build_cache::sweep`
over the room's job checkouts (for checkouts left by earlier versions). The integration
checkout's build is kept up to `build_cache::INTEGRATION_BUILD_CAP` (30 GiB, #339): before a
gate's tests, under the checkout's lock, `prune_integration` drops the `incremental` folders of an
oversized build, then the whole build folders if still over; the next gate is then cold. A
`CARGO_TARGET_DIR` outside the checkout is not touched. Sources, commits, saved work and the job
record stay.
Retention: `[workspace] build_retention_days` (default 7, 0 is off) lets `sweep` also release a
job whose record ended (`finished`) that many days ago without being queued or running (blocked,
failed, timed out), through the same `release` checks. Low disk: `workspace::disk_warning` adds a
warning to a call that uses a worktree when `roomia_platform::fs::available_space` of the
worktrees folder is below `workspace::LOW_DISK_BYTES` (10 GiB); no value means no
warning. The app uses the same threshold for the crash folder's volume (#224). Setting the environment variable `ROOMIA_MIN_FREE_DISK=0` turns the warning off; the CLI test fixtures set it because the test disk is smaller than 10 GiB.

App end record (#224, `app/roomia-app/src/crash.rs`): `crash::supervise` runs the window in a
child of `roomia-app` (marked by `ROOMIA_APP_SUPERVISED`) and the parent writes `-end.md` with the
signal or code and the stderr tail, using `process::install_forwarding`. It must be called before
any thread starts. The pid in `app-run.json` is the child's. After a crash or SIGKILL that follows
an NVRM out-of-memory line in the kernel log, the parent restarts the child once on the integrated
card (`ROOMIA_APP_GPU_FALLBACK`).

Check (#88, #350, `roomia-core/src/check.rs`). The merge queue is the only automatic test run: a
finished job is never tested in its own checkout, and nothing lands without passing on the exact
commit that lands. Every writing call's prompt lists the commands the gate will run
(`gate_commands_block` in `adapter/prompt.rs`, the same `plan_with_closure` resolution over the paths
the call declared it may change, capped at 480 tokens), so the agent knows they run
automatically; an unconfigured `[tests]` or an empty plan adds nothing.
`[check] enabled = true` decides what follows when the queue's tests fail;
without it the job ends `blocked`. With it the queue runs its commands with `retry_failed` always
on. Two failures in a row give a digest: per failing command its line, then per failure a test name
(`---- NAME stdout ----`, `test NAME ... FAILED`), a compiler or clippy `error`, or a rustfmt
`Diff in`, each with at most `error_lines` lines, at most 10 failures and 1500 characters.
The merge attempt is discarded and roomia resumes the agent's session with the digest
(`process_and_fix` in `merge_queue/land.rs`, `fix_failed_merge` in `adapter/follow_up.rs` and `fix_round` in `adapter/fix.rs`). The
job has left the queue by then: `Jobs::begin_fix` waits for a chair without a time
limit and gets the next free one before any queued call (`wants_chair_since` on the job record,
longest wait first; a dead process keeps no place). A waiter whose agent is busy, or whose declared
files a running job holds (only where one of the two writes the room checkout, slice 4c), keeps no
chair from the others (`Jobs::ready_waiters`). The agent works in the job's checkout, and `enter_merge` frees the chair and puts the job at
the back of the queue. A call, an approved review, `roomia merge retry` and `merge salvage` all go
through it (the last three by `merge_queue::land`); the recovery of a dead process's entry does
not. The counts live on the job record (`fix_rounds`, `check::Rounds`), so the limits hold across
a retry, a leader review and processes; a leader's send-back starts them again, and a round that
got no chair does not count. With `review = "leader"` a fixed commit of an approved job waits for
review again only when the round changed something outside the declaration (`always` asks again for
any new commit; see Leader review above). A command killed by a signal or for lack of
memory never resumes the agent. Fix rounds take `.AGENT.session.lock` shared: those of several jobs
run side by side, but not beside a call that continues a stored session of that agent. Each fix
round is audited, logged in `costs.log` with the note `check
fix round` and sealed. Limits: `max_resumes` (default 2), `stop_without_progress` (an identical
digest after a round), `token_budget` (the fix rounds' own allowance, `check::fix_allowance`:
the input plus output tokens of all fix rounds of one check stay under the larger of
`FIX_ALLOWANCE_FLOOR` (300k) and the first run's tokens / `FIX_ALLOWANCE_DIVISOR` (2); a round
that starts finishes, and the next starts only while the rounds so far are under it; `false`
means no token limit). The first run never counts against it: the old whole-job budget (median
job tokens times the overrun factor) refused the first round to every job big enough to need
one (4kgbb, thpew, rvkwr, 80j9c), and there is no whole-job ceiling any more, since the first
run's tokens are already spent when the tests start. The stop reason names the limit that
stopped (`max_resumes`, `stop_without_progress`, fix allowance). In the `check` record,
`tokens` is still the whole job, the new `fix_tokens` the rounds alone, and `budget` is now the
fix allowance, not a whole-job budget. Agents that cannot resume headless (local),
roles without `session_continue`, or a missing session id are blocked on the first real
failure. An account whose quota is used up or at its cap, before the round or during it, does not
end the job (#339): `fix_runner` in `adapter/follow_up.rs` hands the round to the best ranked other
enabled agent that may have the job's role and model without an approval and passes the quota checks
of a new call. It starts a session of its own from the job's checkout, and `Jobs::attempt` records
it as the job's agent, so later rounds resume that session. After a refusal by a provider another
account of the same service needs `[accounts] failover`. With no such account the job stays
`blocked` with the reason of each (`NoAccount`), and that round does not count.
A stop ends the job `blocked` with `check` in its result and the digest in its error;
the checkout stays and `roomia merge retry ID` still lands it through the queue, which tests it.
`roomia check [--dir DIR]
[--base REV]` runs the plan for the paths changed in DIR (default the workspace) and exits 0
passed, 1 failed, 2 did not run. Fix rounds run under the same quota share watch as the first round (`FixCall::watch`). Left open: shared
checkout jobs (`worktrees = false`) are not tested. Progress shows as the job's phase (`testing ...`, `fixing round N`).

No change and documentation only (#350): a job whose `base..head` changes no tracked file skips
the merge queue (`finish_unchanged` in `merge_queue/pipeline.rs`: deliverables kept,
checkout removed, `accepted`), unless it left a queue entry behind; so does a job whose fix round
reverted every change. A change of documentation only is tested like any other, unless the room
sets `[merge] skip_docs_tests = true` (#359, default `false`). With it on, such a change
(`documentation_only` in `workspace/candidate.rs`: `*.md`/`*.markdown`, pages and pictures under the root
`docs/`, nothing in `test`, `tests`, `fixtures` or `testdata` folders)
lands `accepted_unverified` with `tests_run` 0 and a reason saying
why. A file whose name is inside an `include_str!`, `include_bytes!` or `include!` of any `*.rs`
file is tested as usual. Reads at run time are not detected. `roomia check` run by hand
ignores the setting and keeps the root command fallback.

Covered folder commands (#359, `drop_covered` in `test_runner/closure.rs`): a `[tests.folders]` or
detected `cargo test` that the planned root `cargo test --workspace` already runs is left out.
The merge record names each one in `skipped` (`folder`, `command`, `reason`), the merge log
and `roomia check` print the same line.

Start from pending work (#350 slice 4a, `Jobs::pin_parents` in `jobs/history.rs`, `pin_parents` and `stack` in `workspace/parents.rs` and
`Worktree::create_with` in `workspace/create.rs`): a fresh call starts its checkout from the room branch
plus the sealed commits of the pending jobs that changed a file it declared it writes (`paths`,
`access.edit`, `access.move`), oldest first. Pending means `review` or `merging` with a sealed checkout;
a blocked or parked job may never land, so it is left out, as are rejected, dismissed and landed
jobs. Reads and the
hot files (`SHARED_FILES`) never make a parent. A pending job that stands on work that is no longer
pending is left out too. When the commits do not merge cleanly the job starts from the room branch
alone, with a warning. The job keeps its parents (`parents`: job, commit, base) on its record and in
`worktree.json`, and `job_status` and `room_status` show them. The start commit is the job's `base`,
so its diff, review, declared-file check and saved patch leave the parents' files out.

A child never lands before its parents. `wait_parents` in `merge_queue/pipeline.rs` holds it before it gets a
queue entry, with the reason as `phase` and `parent_wait` (`waiting for job X: it is blocked`), until
Git shows each pinned commit, or the same file contents, on the room branch, or until every parent
still missing has ended (see the replay below). A job record that says accepted is not enough. The
wait has no time limit: a parent in review, in the queue, running again, blocked or parked keeps it
going, and `roomia job cancel` on the child stops it. The child holds no chair, no files and no place
under `MAX_UNFINISHED` meanwhile, so a parent that was sent back can run again on the same files. It
can be reviewed before its parents land. `candidate_for` and `land_with_deliverables` check the same
again, so a retry or a recovery cannot land pending work either. `continue` still starts from the
room branch. `from_saved` adds no parents, but keeps those of the saved job, because the saved commit
holds their work.

No file wait between own checkouts (#350 slice 4c, `isolated` in `jobs.rs`,
`stays_out_of_room_checkout` in `adapter.rs`): two jobs that write nothing in the room checkout
(own checkout, or read-only) start side by side even when they declare the same files, and a
conflict at merge time goes to `[merge] on_conflict`. The wait of #227 stays when either job
writes the room checkout (worktrees off or unavailable, or a deliverables-only role), because the
workspace lock is shared for senior roles. The job record keeps `isolated`, decided when the job is
queued and cleared if the run falls back to the shared checkout; a fallback does not pause jobs
that already run. Records of older builds have no `isolated` and wait as before.

Replay of a child (#350 slice 4b, `replay_patch` in `merge_queue/pipeline.rs`, `Worktree::replay` in
`workspace/parents.rs`). Once no missing parent can land any more (`Jobs::parent_state`), the child's own
change (`base..head`) is applied to the room head as one new commit, and the checkout moves there:
the room head is its new `base`, it has no parents, and none of their commits is left under it. Files
are matched by path only, never by rename. The old sealed commit stays at `refs/roomia/before-replay`
in the job's private Git folder. The new commit then starts over in `queue_and_run`: same review rule
(declared files), same queue, same tests.

- A parent landed with other contents (its merge outcome names a commit that is on the branch, a hand
  fix included): no review for that alone, but a child that was already approved is reviewed again,
  as for any new commit after an approval.
- A parent landed nothing (rejected, cancelled, dismissed, closed as accepted without a landing,
  failed or timed out, record deleted): the child always waits for leader review, also with
  `review = "none"`, and `review_reason` names the dropped parent. The names are saved in
  `worktree.json` (`dropped`) in the same write as the new base, so a crash cannot skip the review.
- The change does not apply: the child ends `blocked` with the paths, and its checkout, commit and
  parents stay as they were. `on_conflict` is not used. `roomia merge retry` tries again on the room
  head of that moment.

A replay moves the job branch, the pin and `worktree.json`, in that order, with the intent saved
first (`replay` in the record). `PendingMerge::load` finishes or takes back one whose process died
(`Worktree::resume_replay`). Nothing is replayed while the room checkout is on another branch.

Landing, for one job and for a batch (`Worktree::land_members`, #350 slice 6c):

- The last look for a cancel or close and the `git merge --ff-only` run under the jobs lock, which
  every cancel and close takes. One that came first stops the landing, a later one finds the job
  merged.
- That Git command gets the locked `turn.lock` file as its standard input
  (`worktree_git_holding`). When the process that lands is killed, the turn stays locked until Git
  exits, so a recovery never puts a job back that Git is still landing. This holds on Unix, where the
  lock belongs to the open file both share.
- The jobs lock goes free with a killed process while its Git command goes on. A cancel, a
  `merge close` and a `job_dismiss` are therefore refused while the job's entry is `landing` and its
  process lives, someone has the turn (that Git command counts), or the candidate is already on the
  branch (`merge_queue::is_landing`, asked by `Jobs::ensure_not_landing`). This also refuses a cancel
  while a landing waits for the workspace lock.
- Whether a commit landed is read from the job's target branch (`on_branch`), never from `HEAD`: the
  room checkout can be detached on the candidate or on another branch.
- Before the checkout goes, `clean_up_landed` checks that it still holds the commit that landed and
  copies the ignored files of `deliverables/`, and declared files Git ignores, to the room. Declared
  means `paths`, `access.edit` and `access.move`. A checkout with a newer commit, or whose files could
  not be copied, stays, with a warning. Every recovery does the same. Ignored files in a declared
  folder are not copied, because they are mostly build output.
- No lock stops a commit in the checkout, so the cleanup gets the commit that landed and looks at the
  head again before it deletes anything, right before it removes the checkout, and once more before
  it deletes the private Git folder. A newer commit found there keeps the checkout, or at least the
  commits.
- `Jobs::record_merge` marks a merging job done in the same save as its landing. The process of a job
  can die right after its entry went, and no recovery would find it. A job that a status refresh had
  already set to `blocked` as interrupted is marked done too.
- With `[check]` on, that save also holds the job's `check` result (`Jobs::record_queue_run`, #355),
  so no reader and no crash finds a finished job without it. A failed run first reads `blocked`,
  not resumed; `after_queue_test` replaces that, or `begin_fix` removes it for a fix round. A
  recovery ran no tests and saves no `check`.

Batches (#350 slices 5b and 6b, `run_batch` in `merge_queue/group.rs`) form only with `[merge] batch = true`
(off by default). With the turn, the first job looks at the entries right behind it in queue order
(`find_batch`, which changes nothing) and takes up to three of them. Each one joins when: it comes from the same room and targets the same branch, its
process is alive, it holds exactly the commit it was queued with, it does not wait for a review, was
not cancelled or closed, left no untracked files, and merges cleanly on the room head after the ones
before it. The first entry that does not fit ends the batch, so no job is passed over. With nobody
to join, the first job runs alone. A recovery of a dead process's entry never forms a batch.

`workspace::batch_candidate` builds the commit, `Merge roomia chair jobs A and B` (`A and B and C`
for more). Its first parent is the room head, so the branch moves by one commit. Its second parent is
a line on which the jobs were merged one after the other, each with its usual `Merge roomia chair job ID` commit (none for a
first job that starts at the room head), so `attribution.rs` still reads each job from the history.
The commits on that line are not tested on their own. The test commands are those for the changed
paths of all its jobs together, each once. `Worktree::land_batch` checks again under the workspace
lock that every checkout still holds the tested commit, and under the jobs lock that no member was
cancelled or closed.
Every job then gets an outcome with the same `from`, `to` and tests, and `batch` names the others.
The process with the turn records all of them; the process of each other job waits in `wait_turn`,
sees its entry go, and ends its job with the recorded outcome (`Waited::Landed`).

When a member is cancelled, closed or changed, the branch moved, the landing is refused or the test
sandbox cannot start, nothing of the batch lands and each job merges alone in its own turn, so a
conflict, a fix round or a parked merge works as for any single job. Such a job never joins a batch
again: `alone` on the queue entry and `merge_alone` on the job record, which also holds after a fix
round or a retry. A cancel of a waiting job removes its entry at once, except while the batch is
landing: then it is refused, see Landing above.

When a test command of the batch did not pass, nothing lands either, and `Batch::split` reduces the
batch (slice 6b):

- The failure points to one job: that job merges alone behind the others, and the others are tested
  again as a smaller batch (alone when one is left). The name is no proof, so nothing fails yet. The
  named job's own run, on the room head the others left, decides: it lands when it passes, and else
  takes the ordinary path of a failed job (`tests_failed`, fix rounds, digest). Its reason and the
  prompt of its first fix round then name the batch and what pointed to the job (`Blamed::note`). The
  note is not part of the digest, so `stop_without_progress` compares failures only.
- It points to none, also after a timeout or a kill: the first half is tested, then the second. A
  part of one job merges alone.

The split is written on the queue entries, not kept in the process that ran the batch: `part` (only
entries with the same one share a run), `alone`, and `blamed` (the other jobs, their entries and the
reason). `Queue::line` is the order entries are worked on: by sequence number, with a `blamed` entry
right behind the last entry of its batch that is still queued. The process then frees the turn and
waits again (`Batched::Again`), and every next step is an ordinary turn of the job that is first. Each
split makes the parts smaller and a job alone never joins again, so a batch of four ends after at
most three failed shared runs. Jobs started from a member have no queue entry; they wait for it as
for any parent.

Naming the job that broke a batch (#350 slice 6a, `culprit.rs`, `name_culprit` in `merge_queue/group.rs`).
When a test command of a batch fails, every merge log of the batch gets one line: the job the failure
points to and why, or why it points to none. `find_culprit` is a function of the failed commands'
output, the checkout path, the Cargo root of each command's folder (`test_runner::cargo_root`) and,
per job, the files of `base..head` and the tests its diff adds
(`added_tests`: a new `fn` line under `#[test]` or `#[...::test]`). It reads compile errors (every
`-->` and `:::` of a diagnostic, warnings left out), the panic places and names of failing tests and
failing doctests. Relative paths start at the Cargo workspace around the command's folder, absolute
ones must be inside the checkout. A test name fits an added test when it is the module path of its
file, at most one `tests` module and the function name, and the panic is in the same crate and not
in another integration test.

It names a job only when every failure points to that one job. It names none when: two jobs match;
a failure matches no job; a command is not plain `cargo` steps (`make test`, `cd`, `-C`, another
`--manifest-path`), timed out, was killed or ran out of memory; a test program crashed; the output
was cut (line or `failures:` block limit, failing test names that do not match their blocks or the
totals, fewer compile errors than cargo counted); or the first run and its retry disagree. A file
match means the job changed the file, not that its lines broke it: a test in a changed file that
fails because of the other job's library change still names the file's job. That is why the named job
is tested by itself before it fails.

Probes (#339 item g). `culprit::failing_cases` reads the failing nextest cases and doctests of a
failed batch and `Batch::split` leaves them on the queue entries (`probe`): on all of them without a
named job, else only on the named one. The next gate first runs just those tests
(`CommandPlan::probe`). Only when they fail again (twice with retries) does it stop there, with a
failed run. A pass, no match, a build error or a command that does not run through nextest leads to
the full plan, so nothing lands on a probe.

Batch record (#350 slice 5a, `mod batch` in `merge_queue/batch.rs`). The process with the turn saves the
batch as `batch.json` in the queue folder, at most one per workspace: the owner process, the target
branch, the room head it is built on, the candidate commit, the stage, and each member (2 to 4) with
its queue entry, room, job, sealed head, approval time (none when it was queued without a review)
and parents. Each stage is written before its work starts: `building`, `testing`, `landing` (the
branch may move at any time), and `landed` once Git shows the candidate on the branch. The members
keep their queue entries, marked `testing` and `landing` with the candidate, until their landing is
recorded, so `merge close` and the queue view read them as they read a single job.

A record found with the turn free belongs to an owner that stopped. `wait_turn` calls
`batch::recover` before it looks at any entry; with no record that is one failed file read. Recovery
runs no tests and moves no branch:

- `building` or `testing`, or `landing` with the candidate not on the target branch: nothing landed.
  Every member becomes an ordinary `queued` entry again and is tested on its own. A member whose
  entry is gone stays out, because its own process ended that merge. An owner that died while it
  split a failed batch leaves the record in `testing` too, because the record goes only after every
  entry has its mark. One that died later left no record: the entries say how each job goes on.
- `landing` or `landed` with the candidate on the branch: every member not recorded yet is recorded
  as accepted (or `accepted_unverified`) and done, its deliverables are kept, its checkout is removed
  and its entry goes. A checkout with a newer commit than the one that landed is kept, with a warning.
- The record cannot be read, Git gives no answer, or a `landed` candidate is no longer on the
  branch: the merge that found it ends `blocked` with the file and what to do, and so does every
  later merge in the workspace until the record is repaired or moved away. A job record that cannot
  be written stops the queue the same way, and the next merge tries again.

What `run_batch` calls: `Member::new` and `Batch::create`, `start_tests`, `start_landing`, `landed`,
`settle` for each job after its outcome is recorded, `split` after failed tests, and `close`, which
puts the members back to merge alone when the batch did not land for another reason. `start_tests`
refuses a candidate that lacks a member's sealed head. `start_landing` refuses a member that was
cancelled, closed or left the queue, or whose approval changed. A cancel or close after it is refused.
`Worktree::land_batch` still checks for one under the jobs lock, as `land_with_deliverables` does for
a single job. A folder rename is refused while a record exists.

Optional call fields: MCP `call_agent` takes `goal`, `decided` (an array), `limits`, `where` and
`done`; `roomia call` takes the same as `--goal`, `--decided` (repeatable), `--limits`, `--where`
and `--done`. `task` is required only without a `goal`. `jobs::Brief::prompt` appends one labelled
section per supplied field to the free text, so a call with none keeps its prompt byte for byte.
`calls::call` does this first, so routing and checks read the same text as the agent. The job
record keeps the fields as `brief`.

Declared file access (#227, `crates/roomia-core/src/access.rs`): a call can say which workspace
paths it may touch, separate from `paths` (which still only names new files a job checkout may
commit). `roomia call` takes repeatable `--edit`, `--move` and `--read`; MCP `call_agent` takes an
optional `access` object with `edit`, `move` and `read` arrays. Paths are validated like plan
paths (relative inside the workspace, a trailing `/` marks a folder, at most 200 entries); a path
in both `move` and `edit` counts as a move. The job record keeps `access: {edit, move, read,
shared}`; a declared edit of `Cargo.lock`, `crates/NOTES.md`, `docs/themes.md` or any `mod.rs`
lands in `shared` (`SHARED_FILES`), the hot-file class the merge resolves without holding other
jobs back. The receipt and each `room_status` job entry show `access` when one was declared, and
the scheduler holds back conflicting queued jobs only where one writes the room checkout (slice 4c
above), shown as `waiting_on_files`.

A junior or senior call with no entry is refused before any spend (`access::require`, checked in
`calls/checks.rs` `authorize_attempt` on the role after every default and downgrade; a dry run lists it;
intern is exempt; an unqualified fallback is left out). `--continue JOB` and `from_saved` inherit
that job's declaration (as reads for a read-only call); `continue: true` does not. Plan dispatch
declares the task's paths (edits, or reads for a read-only task), garden and review jobs read `.`,
and backlog tasks take `edit:`, `move:` and `read:` headers (`backlog add --edit/--move/--read`;
`add-doc` fills them). The merge queue's resolver, check fix rounds and review revisions reuse
their job and are never checked; a conversation follow-up turn is checked with its job's own access.

## Goal plans

`roomia plan propose GOAL PATH...` and MCP `plan {goal, paths, kind?, max_tasks?}`
(`roomia-core/src/plan.rs`, `roomia-cli/src/plan.rs`) split a goal over the files and folders the
leader names, with no model call and nothing dispatched. Each path is a piece (relative to the
workspace or absolute inside it; `..` may not leave it, a bad path becomes a warning, a missing
one is allowed as a new file). While there are more pieces than `max_tasks` (default: the room's
chairs, at most 32), the two whose folders share the deepest common folder are merged. Tasks
overlap when a path of one equals or contains a path of the other (by component: `src/a.rs` does
not overlap `src/a.rs.bak`); a task runs after every earlier task it overlaps and never with it.
Routing runs once on the goal (kind, quota, `routes`, as `route`); within a stage each task
goes to the ranked agent with the fewest tasks of that stage, agents at their `chairs` cap last,
so disjoint tasks spread over the accounts. The leader's own account is ranked last. Each task
carries the size of its paths (files and bytes, build folders skipped, 20,000 entries per plan)
and minutes from `plan::estimate_minutes` (2 plus 1.5 per path plus 1 per 400 prompt characters, 3 to 90, no tokens), not the agent's median job. Agents the route left out for quota (`Decision.skipped`, for example "claude2 skipped: weekly share used") and agents with an intern ceiling on a task that needs edits or a shell (`needs_write`; review or explain kinds and read-only text are exempt) are named in each task's reason and never picked. A task whose goal rewrites history, renames or moves files or changes a shared module, or whose path sits in `shared` or `common`, moves to the end and lists every other task in `after` (not when all tasks match).
The prompt is the goal, the task's paths, the paths other tasks of its stage hold, and the rule to
report rather than edit outside its part. The plan is saved as `<room>/plans/ID.json` (with the
prompts); MCP replies with the text, the file and the tasks without prompts.

A proposal leaves tasks on `auto` when no agent is eligible. The leader can propose again or
dispatch a task directly by passing `--plan ID:TASK` to `roomia call` or
`"plan": {"id": "ID", "task": N}` to MCP `call_agent`. Direct calls update the saved plan and
write its ID to the job record and vault job note. A task can start once its prerequisites have
landed and it has no associated job. The `plan` field is no longer needed, and `call_agent` no longer lists it, though a call that still passes it works. The `reason` is optional: any text is recorded (its first line, trimmed to 300 characters) on the job record and shown as `reason` in `job_result` and the jobs list; room status also lists those reasons by job ID under
`outside_plan_reasons`. `roomia plan dispatch ID [--task N] [--agent N=AGENT]` and MCP
`plan_dispatch {id, tasks?, agents?}` start each ready task (not started, every earlier overlapping
task landed) as an ordinary background call with `worktree = true`, so it runs in its own checkout
and lands through the merge queue; quota, role, trust and `[leader] max_unread` apply per call. A
refused call is listed under `refused` and stays ready; the others start. Call it again after
earlier tasks land to start the ones ordered after them (a lock under `plans/` keeps a task from
starting twice). It rarely needs to: when a job that is a plan task lands, its runner calls
`plan::advance` (also after `merge retry` and `salvage`), which starts the tasks ordered after it
that are now ready, as an unattended call under the unread-results rule, and logs one `plan` event
for the leader when every task has landed (`plan:ID:landed`). A refused start leaves the task ready
with one `plan:ID:task:N:not-started` event and is retried only when another earlier task lands.
A merge recovered by another process does not trigger it. `roomia plan status ID` and MCP `plan {id}` give one summary line, such as
`Plan ID: all 3 tasks landed.`, and each task's state (proposed, waiting for task N, the job
status, landed, did not land with the reason). A job that finished without a merge record ran in
the shared checkout and counts as landed. Not done: a model call when grouping cannot decide.

## Room vault

The vault lives in `roomia-core/src/vault.rs` and `vault/`. It holds project notes and job
history in its own Git repository. `vault-index.json` stores the anchor index and staleness cache.

- **Layout.** `<room>/vault/` holds `index.md`, `knowledge/` (how, trap), `decisions/`
  (decision, rule), `open/` (issue), `log/` (with `jobs/`), `user/`, `.drafts/` (ignored by the
  vault's git) and `.trash/`. `roomia init` and `roomia vault init` create what is missing and
  makes the vault its own git repository with a first commit by `roomia`. Its git runs with
  `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`, hooks off and its own author, so the
  user's git settings change nothing.
- **Migration** (`vault/scaffold.rs`, `roomia vault migrate [--apply]`, `roomia vault
  rebuild`). `migrate` moves a vault with the old layout to the new one: `knowledge/` (`how`,
  `trap`) to `concepts/` and `problems/`, `open/` (`issue`) to `problems/`, `rule` notes to
  `decisions/` with `scope: room`, `log/jobs/YYYY-MM/<id>.md` to `sessions/YYYY-MM/` and the
  day files `log/DATE.md` to `bulletin/`. Only notes code wrote (`writer` set) move; a moved
  note is named by a slug of its title (lowercase ASCII words joined by `-`, cut on a word
  boundary at about 50 characters, `-2`, `-3`... on a collision) and keeps the full title in
  its `title` field, the old file stem stays an alias, and `[[old/path]]` links (with or
  without `|alias`, `#heading` or both) are rewritten to the new path in every note. Without
  `--apply` it only reports. `rebuild` writes the day pages and agent pages again from the
  session notes. Both make one `roomia` commit with a `Roomia-Kind` trailer, and a second run
  changes nothing.
- **After a landing** (`Vault::after_landing`, called from `record_vault_completion` once per
  job: a checkout job when its merge lands, an in-place job when it stops; `JobVault.landed`
  stops repeats). When the vault has a `Roomia-Kind: scaffold` commit and
  `vault-inventory.json` exists, the inventory is collected again (commands kept: only
  `roomia vault inventory` lists clap commands and MCP tools) and `scaffold::scaffold` runs, so
  regions, stubs, removed and renamed notes follow the code; new stubs are queued. Notes
  anchored at a landed path that `stale.rs` finds `maybe outdated`/`anchor lost` are queued
  (`40 lines of src/a.rs changed`), and so are the person's or leader's `note mark`s since the
  last landing (`vault-marks.json`). The queue is `vault-queue.json` (`vault/garden.rs`,
  types in `route.rs`): one entry per note, priority 0 marked, 1 contradicted, 2 stale, 3
  facts, 4 stub. Each landing re-runs the full inventory (syn over the workspace).
- **Garden** (`vault/garden.rs`, CLI `roomia vault garden [--apply] [--only PATH] [--packet N] [--count N]`).
  Every collective note that is a `stub` or queued is put in a batch: files by source folder
  (≤3,000 source lines, ≤8 notes, the module note last), a file over 900 lines alone as an
  outline (signatures, `//!` doc, bodies of items other files import, ≤2,000 lines), CLI
  commands by top-level subcommand (small ones packed together), MCP tools together, settings by
  file, concepts 10 at a time; queued batches first. Without `--apply` it lists the batches and
  the day's budget; `--packet N` prints batch N's prompt. `--apply` runs one read-only call per
  batch, with `kind = "vault"` (only agents listing `routes = ["vault"]` in
  routing.toml, refused at their ask level since no one waits), `--no-report`, plan `standalone:
  vault garden batch ID`. The reply is `=== note: TITLE ===` blocks (`summary:` line, `## `
  sections) or, for concepts, `=== verdict: TITLE | not a concept ===` / `alias-of: X`. A note is
  filed only if its title is in the batch, the required sections are there and not empty, the
  summary is one line ≤120 characters and not just the name, the words are within the kind's
  bounds (file 60-500, 60-250 under 300 lines; module 80-500; command, setting, screen, program
  40-300; concept 80-600; ≤200 per section; `Related` not counted), every inline-code name is in
  the inventory or `git grep -F` finds it, and no secret. A filed note keeps its regions and
  other region sections (*From sessions*), becomes `written`, `checked: HEAD`, `verified_by: []`,
  `authors += account`, is committed as the account (`Roomia-Kind: garden`), linked and taken off
  the queue. A failing note stays as it was with a `<!-- garden: not filed ... -->` line; the
  failed notes are retried once on another `vault` agent. A verdict moves the concept stub to
  `.trash/` (alias-of first adds its name and aliases to the other note). Each call is a line in
  `vault-garden.jsonl` (tokens, filed, rejected with reasons); the day's sum stops the run at
  `[vault] garden_daily_tokens` (default 0, which turns gardening off). A refresh sends
  `git diff checked..HEAD` instead of the source; a diff over 300 lines is sent in chunks of at
  most 300 lines, one call each, applied in order and committed once (`garden::diff_chunks`,
  `Vault::garden_refresh`), and the plan's token estimate counts every chunk (`BatchCost::calls`). The batches run side by side on `garden.max_parallel` workers
  (settings.json, default 1, 1-8), never more than the room's free chairs (`Jobs::free_chairs`,
  the `occupies_chair` count of `schedule_with`); a batch that fails does not stop the others.
  Done: `garden::auto_batches` picks a batch by itself for each source folder with
  `AUTO_BATCH_NOTES` (8) queued file or module notes, within `garden.max_parallel`, the free
  chairs and the day's tokens; the constant is not a setting yet. `roomia vault garden --auto`
  (`vault::run_auto_batches`) feeds it `garden.max_parallel`, `Jobs::free_chairs`, the day's
  tokens left and `Vault::garden_costs` estimates, then starts each picked batch through the
  same `apply_batches` path `--apply` uses; it does nothing while `garden_daily_tokens` is 0.
  After `after_landing` queues a landing's notes, `record_vault_completion` spawns
  `roomia vault garden --auto` detached (`jobs::kick_auto_garden`, only when
  `garden_daily_tokens` is over 0; output to `vault-garden-auto.log`, a spawn failure only
  warns), so no timer is needed; `run_auto_batches` holds `.vault-garden.lock` for the whole
  pass, so a second landing while one runs starts nothing.
  `--count N` keeps the first N notes in `garden::order_notes` order (`garden::take_notes`; each
  batch keeps its id, `Batch::only` when partly taken). The order, shared with reviews: group 1
  (anchored source committed after the note's last write or review, or under `[vault]
  critical_paths` by vault path or source folder) before group 2, oldest first inside a group
  (later of the note's last vault commit and last review in `vault-reviews.jsonl`), ties stable
  (`Vault::note_ages`: one `git log --name-only` in the vault and one in the project). The app's
  Memory tab button "Refresh notes with AI" (`NoteRefresh` in `state/memory/note_refresh.rs`) computes
  `GardenPlan` off the UI thread (`Vault::garden_costs` measures each note's packet once and
  `GardenPlan::order` holds the order, so `garden_summary(plan, N)` prices any count without
  files), starts at `GardenPlan::fitting_count`. Without a readable inventory the card first
  runs `roomia vault inventory` and `vault scaffold --apply` (`prepare_garden`), and asks before
  doing so when a roomia-written note is past `stub`/`brief`. Run spawns `roomia vault garden --apply
  --count N`, reading `vault-garden.jsonl` each second for progress. Estimates leave out retries
  and reviews. The card also saves `[vault] garden_agent` / `garden_model` (`GardenPick`) and
  passes `--agent A [--model M]`: A must list `routes = ["vault"]`, takes each batch first and is
  the only call that names M. `--auto` reads neither key. The wiki's `[vault] wiki_model` applies
  only with `wiki_agent` (Generate and `explain --auto`).
- **Review of pending notes** (`roomia vault review [--apply] [--count N] [--agent A] [--model
  M]`, `Vault::review_plan`). A gardened `written` note is pending when never reviewed or when
  the note (vault commit) or its source changed after its last review (`garden::review_state`);
  pending notes come in the same order. One read-only job per note on A (`auto` routes `kind =
  "review"`; a model goes with a `model_reason`), filed by `Vault::garden_review` as before
  (`verified_by` at 7+, requeued under 5), now with `tokens` on the `ReviewRecord`; the record is
  written after the `verified_by` commit so a fresh review is not "changed". Review tokens of the
  day count with the garden's against `garden_daily_tokens` for this command only (the garden's
  own budget still reads `vault-garden.jsonl` alone). The Memory tab's "Review pending notes"
  (`NoteReview`) shows the counts, the count stepper, a reviewer pick (`garden::review_agents`:
  installed enabled agents ranked by weight, and quota from disk only. The default is the first
  with quota left), and a live estimate (packet chars / 4 + `REVIEW_OUTPUT_TOKENS` per note);
  Run reads `vault-reviews.jsonl` each second. The sample review after a garden batch is
  unchanged.
- **Outbox** (`vault/outbox.rs`, T29). `Worktree::create` makes `<checkout>/.roomia-outbox/` and
  adds `/.roomia-outbox/` to the file `git rev-parse --git-path info/exclude` names (a worktree's
  `.git` is a file; the line lands in the job's private common Git dir). Right before both
  `seal()` calls in `adapter/checkout.rs` (first seal and each check fix round) `harvest_outbox` moves
  `<Title>.md` files (regular, ≤64 KiB, ≤20) to `<room>/vault/.drafts/<id>/outbox/` and removes
  anything else, so the outbox is empty at seal time even if the exclude line was removed. When the
  job's merge has landed, `record_vault_completion` (`jobs/vault_facts.rs`) calls `ingest_outbox`. A title
  that names a gardened vault note (matched like a garden reply title) rewrites it: the note
  becomes a `=== note: ===` block (frontmatter `summary` → summary line, a leading `# ` title
  dropped) and goes through `garden_ingest` as the job's account. A title that names no vault
  note (file name or alias) files a new one with `Vault::file`, as a job's draft is filed: it
  needs a `type` and a `summary`; the folder comes from the type and the name from the title
  (old types keep their summary slug); writer, job and created are stamped, and `status`,
  `scope` and `verified_by` are dropped. Titles with no letter or digit or that look like a
  path, likely secrets, and titles naming a note the gardener does not write are rejected. The
  outcome is `.drafts/<id>/outbox.json` and the drafts outbox is removed, so a note is filed
  once. Cleanup drops the empty outbox before its `status --ignored` check; one still holding
  notes keeps the worktree. A job that never lands (failed, cancelled, timed out or abandoned)
  still files its filled draft, tagged `not-landed` with a `Not landed:` summary prefix, and the
  job result names the note; an untouched draft is dropped as before, and outbox notes stay in
  `.drafts/`.
`roomia vault init` also installs the room-memory block (`vault/install.rs`) in `CLAUDE.md` and
`AGENTS.md` (and an existing `GEMINI.md`), replacing it by its markers; `--no-instructions` skips it.
- **Notes** (`vault/note.rs`): markdown with an optional `---` block of flat `key: value` lines
  (`[a, b]` or `- item` lists, `#` comments); unknown keys survive a read and write. Fields:
  type, summary (≤120 characters), paths, keys (≤3), scope, kind, supersedes, status, writer,
  job, created, checked. `[[target|alias]]` and `[[target#heading]]` links are read outside code
  blocks. **A file without `writer` is the user's**. Commands that change an authored note leave
  the other frontmatter and prose intact. They can change `status` or `checked` and add stamped
  lines under `## Comments`.
- **Filing** (`Vault::file`): folder by type, the code fields stamped (a `writer` in the draft is
  replaced), status defaulting to `active`, `proposed` or `open`. The name is the summary's first
  six words in lowercase (accents dropped); a taken name, even a user's file, gets `-2`, `-3`...
  Files are created with `create_new` and never renamed.
- **The report** (`call_policy::ReportForm`, `adapter/prompt.rs` `report_form`): in a room with a
  vault, a call's prompt ends with the report suffix: the final reply is the job's report
  (`Done`, `Went wrong`, `Learned`, `Decisions`, `Left`, at most `reply_lines + 3` lines), or the
  two-line form when `requires_short_report(estimate)` is false. With a built-in role
  instructions file the prompt keeps only `Report form: ...` (`ReportForm::selector`) and the
  role file holds the shapes (#384). It replaces the Draft line, the
  verification line and the `Reply in at most N lines` footer. `call_agent` `report: false`,
  `roomia call --no-report` (kept in the job's `prompt.report`) or `[vault] report = false` in
  room.toml keep the old Draft line and footer, and the session note is filed with
  `report: off`. Rooms without a vault always get the old footer.
- **Job history and drafts** (`vault/job.rs`): writing calls in rooms with a vault get a draft
  at `.drafts/<id>/note.md`; only report-off calls are told about it. On completion, Roomia commits the job facts
  in `log/jobs/YYYY-MM/<id>.md` and adds one line to the local day's log. A merge retry updates
  the same entry. Landing files a filled draft and links it from the job note in one commit
  authored by the job's account. The shared checkout files drafts at job end. A retained checkout
  waits for landing or dismissal, which files with the starting commit; a job that ends without
  landing files its filled draft marked `not-landed` instead of keeping it. The draft and its hint
  are discarded when no summary or body was written.
- **`roomia note new TYPE "summary" [--paths PATH ...]`**: the leader files a stamped note
  directly. In a writing job it fills that job's draft. The optional paths accept
  `file#needle`. Without explicit paths, drafts use the job's changed files and the first
  available Git hunk heading for each file. Vault logging, filing and index updates share a
  lock. Job and filing commits include only the files that operation writes.
- **Note changes** (`vault/write.rs`). Use a slug or a vault-relative note path. `roomia note
  comment SLUG "text"` adds a comment. `roomia note ok SLUG` is the explicit revalidation step.
  It records the project commit, or refreshes the anchor baseline in a project without Git.
  Jobs queue both commands in `.drafts/<id>/changes.json`. They take effect at landing, or at
  job end in a shared checkout, under the job account. A job can replace an owned note through
  the same outbox and can supersede a note by filing a new one with `supersedes`.
  `roomia note mark SLUG wrong|outdated [--reason TEXT]` is available to the leader and user.
  `roomia note status SLUG STATUS` uses the active leader's account and accepts `accepted` or
  `rejected` for decisions and rules, and `done` or `dropped` for issues. Outside a job or a
  registered leader session, comments and marks are authored as `user`. `Vault::record_decision`
  in `vault/write.rs` records `DecisionProvenance::Inferred` as `proposed`; repeated summaries
  reuse the existing note, and inferred writes never change an accepted decision. An
  `OwnerConfirmed` record starts as `accepted` or promotes an existing proposal only when its
  body and scope match, changing only its status and preserving the decision note's schema and
  history. A same-summary body or scope mismatch returns a decision conflict without changing the
  stored note. The core also provides user saves, copies with `copied_from`, and deletes into
  `.trash/`.
- **Vault audit** (`vault/audit.rs`). The job boundary and note save paths run `git status`
  inside the vault under its lock. The committed note determines ownership, so removing a
  `writer` field in a dirty edit does not change who owns it. The audit preserves edited text as
  `user/<slug>-copy.md` if the room had no running jobs, or in `<room>/vault-quarantine/` with a
  `vault_edit_quarantined` metric naming the running jobs. It restores the authored note's
  worktree and index entries from the vault's `HEAD`. User-owned notes stay as they are. Job stats
  count only job metric records.
- **Index** (`<room>/vault-index.json`, `vault/index.rs`): per note its anchors (with where a
  rename took them), writer, last writer (author of the last vault commit touching it), `checked`,
  a digest of the file and, without git, the anchors' baselines; plus a staleness cache. Every
  read brings it up to date with the files; only the baselines cannot be rebuilt.
- **Staleness** (`vault/stale.rs`), computed on read and cached under the workspace HEAD plus a
  hash of `git status` and the changed files' contents:
  - `file#needle`: the window runs from the first line containing the needle to the next
    non-blank line at the same or lower indentation (in markdown and text files, to the next
    heading of the same level or the end of the paragraph), at most 60 lines. Window different
    from the one at `checked` → `maybe outdated`; needle or file gone → `anchor lost`.
  - `file` or `folder/` (a path that is a folder now counts as one): changed lines since
    `checked`, committed or not, counted per file as the larger of added and removed, so an
    edited line counts once; new untracked files under a folder count whole. At least
    max(20, 10% of the current lines) → `maybe outdated`, fewer → `drift` (not flagged by the CLI).
  - Renames since `checked` (`git diff -M` against the working tree) are followed; a query by
    the old or the new path finds the note.
  - No `checked` commit, or the file or needle did not exist at `checked` → `unknown`.
  - Without git: `Vault::file` records a SHA-256 and line count per anchor; a note with no
    baseline (written by hand, or index lost) is `unknown`. A needle window that changed is
    `maybe outdated`; a file or folder whose line count moved by less than the threshold is
    `drift`.
- **Claims** (`vault/claims.rs`, new Memory slices 1 and 2; `roomia vault claim`, no screen yet): one
  TOML file per claim, `vault/claims/<slug>.toml`, committed alone under its writer. It holds the
  text, writer, job and date, and per `[[evidence]]` the `file`, `revision` (HEAD when quoted),
  `uncommitted` (the lines were not in that commit), `symbol` (innermost item of
  `inventory::preview`), `line`, `fingerprint` (SHA-256 of the excerpt) and `excerpt`. Not being
  markdown, records are invisible to the note scan, lint, linker and audit.
  - `Vault::quote(file, first, last)` makes evidence. It refuses more than 60 lines, lines without
    words, likely secrets, and lines that appear twice in the same symbol (or twice in a file
    without symbols), because the check could not tell them apart later.
  - `Vault::check_claims` reads the working tree, changes no record and calls no AI. Current: the
    excerpt is there word for word (indentation included), once, in the same symbol, at any line,
    in the same file or where git's renames took it; an unstaged rename counts only when a single
    new file has exactly the content at HEAD. Everything else needs a look, with a `Reason` and
    the original excerpt (`EvidenceCheck::describe`): changed, file gone, now in another file or
    symbol, several copies, file does not parse, record edited by hand.
  - Without git the check goes by text at the same path, so a rename reads as file gone. A
    revision lost to rewritten history only loses the renames.
  - With git, verdicts are remembered in `vault-index.json` (`ClaimCache`) under
    `Project::cache_key`, the roomia version, the language specs and the workspace path, and per
    evidence under a digest of the record plus the quoted file's size and time (git does not report
    ignored files or the inside of a submodule). A repeated check reads no source file; the key
    itself still reads the uncommitted files. Without git nothing is remembered.
  - `Vault::claims_at(file, line)` (`roomia vault claim at FILE:LINE`) checks every claim and
    returns those whose lines are there now, including lines found moved or in another symbol.
    Lines not found for certain lead to no claim.
  - `Vault::stale_claims()` lists every claim that needs a look, with its check. It stores no list
    of its own, so changes made while the app was closed are in it. `after_landing` calls it and
    `jobs/vault_facts.rs` prints the ids; the app does not show it yet.
  - `Vault::select_facts(checkout, task, paths)` (`vault/select.rs`, slice 3.2; `adapter.rs` adds
    its text to every called agent's prompt except conflict resolution, with the job's declared
    paths and own checkout; a failure only warns on the job) picks the facts of one call: claims checked in `checkout`, only current ones, served by a
    path the task or `paths` names or by an item the task names (plain words need backticks).
    Named item first, then file, file name, folder, newest, id; at most 480 tokens
    (`contract::prompt_tokens`), header included; empty when nothing matches. No wiki, no model.
  - Gate C replay (`tests/claims_replay.rs`): quotes claims at first-parent ages and checks them
    later, judged by `git diff`/`git blame`; fails over 1% wrong or under 100 `Current` verdicts.
    `ROOMIA_CLAIMS_REPLAY_REPO=DIR` replays DIR's history instead (read-only `clone --shared`,
    HEAD as tip, broad sampling of every built-in language plus prose files); a named source that
    cannot be replayed or quotes nothing fails instead of skipping. The report names its source.
- **`roomia vault notes PATH`**: PATH is relative to the current folder when that is inside the
  workspace, else to the workspace; an absolute path must be inside it; `.` lists every anchored
  note. A note matches when an anchor is PATH, sits under it, or is a folder covering it. Left
  out: statuses wrong, outdated, superseded, rejected, proposed, done, dropped; notes another
  active note `supersedes` (by file name); `log/`; and notes without paths. Order: room-scoped
  rule, trap, accepted decision or rule, issue, how, the user's notes; then exact anchor before
  folder, fresh or drift before flagged, newest `created`. Lines read
  `- trap knowledge/x.md: summary [maybe outdated]`.
- Tests: `vault/tests.rs` covers Git and plain projects. `roomia-cli/tests/vault.rs` covers
  lookup, initialization, job facts, draft handling and direct filing with temporary projects
  under `/var/tmp`.
- **Job pointers and ranking** (`vault/retrieve.rs`, `adapter.rs`, `jobs/vault_facts.rs`): candidate paths
  come from the plan task (`plan::dispatch`), an optional `paths` field on `call_agent` /
  `Submission`, path tokens extracted from the task text, and files changed by the previous job
  of the same plan. Up to 3 active `scope: room` rules plus up to 5 matched notes (path prefix
  matches ranked by type > exact/needle over folder > fresh over stale > newest `created`, with
  whole-word `keys` filling remaining slots under 5) are injected. With `report: false`, pointers
  are followed by the `Draft:` line; with `report: true`, the report suffix replaces the Draft
  line. Read-only calls get pointers without `Draft:`. Rooms without a vault are untouched.
- **Standing-rule cap:** `roomia note new rule "..." --scope room` sets `status: accepted` and
  refuses a 4th active room-scoped rule. Note status changes also enforce the cap of 3.
- **Metrics and stats** (`vault/metrics.rs`): each completed job appends one JSON line to
  `<room>/vault-metrics.jsonl` (pointer lines, tokens, stale count/share, `shown`, `misses` for
  active notes anchored to changed files that were not shown, `draft_filled`, and `struggle` for
  conflicts, retries, failed tests or >2x estimate). `roomia vault stats` prints totals and
  checks the design thresholds (misses > 10%, stale > 30%, struggling empty drafts > 50%).

## Workspace locks

With worktrees off or unavailable, headless calls with edit or commit permissions use one lock per canonical workspace under `$XDG_STATE_HOME/roomia/workspaces/` (default `~/.local/state/roomia/workspaces/`). Senior roles use `shared` by default and other roles use `exclusive`. Override this per agent with `workspace = "shared"` or `"exclusive"` in `routing.toml`, or change the room defaults under `[workspace]` with `default_junior` and `default_senior`. For a separate project, use `path = "/absolute/project"` inside the table. The original top-level `workspace = "/absolute/project"` still works for rooms without the table.

The resolved edit scope and commit permission determine whether a call needs the lock.
Deliverables-only roles, including the default local intern, use the configured lock because
workspace writers can edit the same `deliverables/` directory. Read-only calls without commit
permission skip the workspace lock, change attribution, and file audit. When they continue a
session they still take their agent's session lock. A failing reader does not list a concurrent writer's files.
A job waiting for a workspace lock keeps its chair. `job_status`, `room_status`, and `roomia jobs`
show `waiting` with the agent and chair holding the lock, including every holder when the lock
is shared. Waiting time is excluded from runtime, estimate overruns, and call timeouts.

Runner fencing (room rename row 7, `room.rs` `RoomFence`, `jobs.rs` `Jobs`): a `Jobs` handle made by `Jobs::new` and a `Room` remember the room's directory identity (device and inode) and UUID. On Linux with glibc, every jobs lock and job save opens the room path again, checks both, and refuses with `RoomMoved` when the path now names another directory or another UUID; `Jobs::lock` then opens and locks `jobs` relative to the checked room handle, and `Room::log_cost` and minutes appends open their file relative to it. A runner that kept an old absolute path therefore cannot write into a new room that reuses the path after a move; the record stays in the moved room, where `job_cancel`, `job_continue` and retries work, and chair and cost totals do not change. A managed rename still defers while a runner, legacy runner (empty `.run` under a BSD flock), handoff, shared-checkout writer, room lock or jobs lock is live, and the error names the holding process (`PID N (program)`, from `/proc/PID/fdinfo` lock lines, `roomia_platform::lock::holders`). Event appends (`events::append_fenced`, from `Jobs::save` and event sync) and a vault opened with `Vault::fenced` (the runner's vault and `record_vault_completion`) check the fence under their lock (`events.jsonl` lock, vault lock) and refuse with `RoomMoved`; the write itself still goes by path, as job saves do. Left open: the check is not handle-relative for those writes, so an external `mv` between the check and the write is not fenced; vault note writes, git commits and the index go by path through the whole `Vault` API (a handle-relative rewrite is a larger change); `Vault::at` without `fenced` (CLI note commands) and the CLI's `events::append` calls in `briefing.rs` and `plan.rs` are unfenced one-shot writers; the registry (`registry::record`, `mark_temporary`) lives in the state directory outside the room, so there is no room handle to open it relative to, and `Jobs::save` records it right after its own fence check.

Shared calls use snapshots at call boundaries. Roomia credits net changes observed while a call was the only active writer. When several calls could have produced a change, a warning names the paths and other jobs. Roomia keeps the last good snapshot if a later capture fails and accounts for jobs that ended during the gap. Background jobs can be cancelled while waiting. `roomia open` prints a command for an interactive session, which runs outside the locks.

## Room snapshots

`roomia status --json` prints an object with `room` (a `RoomView`) and `rooms`
(a `RoomsIndex`, whose `rooms` array contains the registry entries). The index keeps
old entries and lists missing rooms with `exists: false`. Each registry entry also
carries `spend_5h` (#178 first slice): the tokens the room's job-tagged `costs.log`
entries spent in the five hours before the entry's last write, summed by
`registry::spend_5h` through `Room::cost_history` (the reader behind the `cost`
tool) whenever `record` rewrites the entry; `#[serde(default)]` keeps older
entries at 0, and the index passes it through per room. `roomia rooms` lists the same
index one line per room (name, chairs busy of total, `spend_5h` shortened by
`RoomEntry::spend_short`, then the agents seated from `RoomEntry::agents`, joined
with `, `, when any); `--json` prints the index, `--all` adds temporary rooms.
The room view projects stale
jobs in memory, reads cached quota and caps progress reads at 64 KiB per running job.
The command leaves files untouched, starts no processes and opens no sockets.
In `Mode::ReadOnly`, an account or instance that cannot be resolved (for example, its
`config_dir` is gone) is left out of `installed_agents` and `quotas` and listed in
`account_issues` with the reason; the rest of the room still reads. `Mode::Refresh` still fails
on it, so `account_issues` is always empty there.
`RoomView::chair_results` holds the most recently finished job of each chair number (by finish
time, from the chair the record names), for readers that keep a result in its chair until another
job takes it. It is skipped in the JSON output.
MCP `room_status` uses `Mode::Refresh` to persist stale job changes and run live probes.
`accounts::LEAD_SERVICES` lists the CLIs `roomia lead` can start (`lead::LEADERS` in the CLI).

`view::watch_paths` and `view::index_watch_paths` list files, directories and paths to
poll. Watch directories without recursion and watch parents for atomic replacements.
Watch the nearest existing ancestor of a missing path and refresh the watch set when
the path appears. On Linux, watch for creation, moves into the directory and deletion
of job JSON files. Ignore temporary files. A close after writing a `.run` file hints
that a runner exited. Watch running jobs' logs when showing progress.

Poll every five seconds for runner exits, changes to the worker lock and nested Codex
rollouts. Rebuild periodically, every 30 to 60 seconds, for unread expiry, quota resets
and stale readings. The status line reads job files through `statusline_jobs` and
registers pending jobs through `register_pending`.

Chair chat transcript modules (#266) are in place but not wired into any screen yet. `crates/roomia-core/src/chat.rs` parses saved job stream logs line by line into `ChatItem`s with `ChatFamily` parsers for Claude, Codex, agy, Copilot, Cursor and OpenCode/local (plus plain-text fallback), tracks command lifecycle (`Requested`, `Running`, `Completed`, `Failed`, `Denied`, and `Unknown` via `finish` for open commands when the log ends) by updating items that share an `event_id`, reduces thinking blocks to a bare `Thinking` marker, and flags out-of-scope commands with `mark_deviations`. `view::session_history` in `crates/roomia-core/src/view.rs` returns the jobs of a job's exact session up to it, oldest first, read-only. On the app side, `app/roomia-app/src/state/job_read/chat_tail.rs` tails a job log incrementally, `app/roomia-app/src/state/chat.rs` holds chat rows, grouping, scroll/follow state and content masking, `app/roomia-app/src/views/widgets/chat.rs` draws the bubbles and rows, and the `[chat]` section (`ChatTheme`) in `app/roomia-app/src/theme.rs` configures bubble width, fraction, line height, leader fill alpha and typing-dot timing.

## MCP

Run `roomia --room <dir> init`, then register `roomia --room <dir> mcp` with absolute paths. Stdio uses newline-delimited JSON-RPC. Tool calls run concurrently and replies can arrive in any order. Match them by JSON-RPC ID. Supported revisions are `2024-11-05`, `2025-03-26`, `2025-06-18` and `2025-11-25`, negotiated at initialize.

- Server lifetime (issue 245): the server ends only when stdin closes or fails. A panic in one request gets a JSON-RPC -32603 reply and the server goes on (poisoned locks are recovered; the job channel restarts after 5 s). A leader's server (no `ROOMIA_ROLE`) appends to `mcp.log` in the room dir (`mcp.log.old` past 256 KB): `start` with its parent pid and `oom_score_adj`, `exit:` with the reason, each `panic:` and the first `stdout write failed:`. A `start` with no `exit` after it was killed by a signal; check `journalctl -k` for the OOM killer. Claude Code does not restart a stdio server that exited: `/mcp` reconnects it. Test commands (`test_runner/exec.rs`, `OOM_FIRST`) raise their shell's `oom_score_adj` to 500 so the OOM killer takes builds before the leader, the app or this server. A check command that hits `merge.test_timeout` is `CheckRun::TimedOut`, not `Failed`: the digest and the fix-round prompt (`check::timeout_prompt`) say it is not a code failure, and a block sets `GateOutcome.timed_out` so the error adds that `roomia merge retry ID` is safe. The status line adds `roomia tools down, run /mcp` when `server_log::killed` finds the newest leader server killed by a signal (its `start` has no `exit`, and no unfinished server's process is alive), so the user knows the tools are gone.

- Allocator limits (#321, Linux with glibc only): `mcp::serve` first calls `roomia_platform::memory::limit_allocator` (`mallopt` `M_ARENA_MAX` 2, `M_MMAP_THRESHOLD` 131072; not environment variables, so children and gates don't inherit them; a user's `MALLOC_ARENA_MAX` or `MALLOC_MMAP_THRESHOLD_` wins).
- `room_status {n?, compact?, sections?}` returns the workspace path, board, last `n` minutes entries in order (default 20), chairs and queued jobs, adapters on PATH, stored session IDs and quotas. With `compact: true` it returns paths to the board and minutes, active jobs, and up to 10 unread background or handoff finishes from the past day. This includes finishes whose chairs have been reused. Older records without a saved call mode can also appear. With `sections` (`jobs`, `chairs`, `unread`, `queue`; unknown names error), the reply carries only those sections plus always `cap_alerts` and actionable `warnings` (untrusted room, refused caps, role downgrades, blocked/failed job counts), leaving out quota windows, role tables and briefing (#264).
- MCP `job_reply` (`job_result`, sync `call_agent`) deduplicates retained-worktree recovery blocks across structured fields (`merge.recovery`, `workspace_warning`, `warning`, `warnings`) by `(path, advice)` while leaving `error` untouched (#264).
- Event log (`events.rs`): `events.jsonl` in the room dir is append-only, one JSON line per event with a monotonic `seq` and a `key` logged once. `Jobs::save` logs a job's end when it becomes unread by the unread-list rule (finished, blocked, failed, a finished or expired handoff) or when the leader cancels it; the key is the id plus the finish time, so a merge retry that ends again logs again. `Jobs::sync_events` logs what a save missed (records from older binaries, handoff results and dead runners that only reconciling persists). The briefing queues only its three newest spend-without-job rises in the event log. `leader-inbox.json` holds the one cursor of the room (`seq`, the last event delivered to whichever leader); it only moves forward, never for a called agent.
- `roomia inbox` prints the unread count and the first 20 unread events without moving the cursor; `roomia inbox --clear` calls `events::mark_all_delivered` (cursor to the last `seq`, under the log lock, never backward, even with `ROOMIA_ROLE` set) and prints how many events were dropped.
- MCP `inbox {limit?}` (leader only) returns the events after the cursor, oldest first, with one `line` per job event and one per spend account in each page. Job events whose result was already read (`job_result`, `job_dismiss`, own cancel) are listed by ID under `already_delivered`. The cursor moves to `through_seq` only after the reply is written, like `mark_selected_seen`. Delivered is not read: the job stays unread for `max_unread` until `job_result`.
- Leader mail (`leader_mail.rs`, `mailbox.rs`, #159) lives in `mail/leader/` in the room state. MCP `awaitmail` and `roomia mail await` return `mail N` as soon as the highest assigned number exceeds the read mark. On Linux, a waiter uses filesystem notifications and holds `listening.lock` for up to 30 seconds. It returns `no mail` on timeout. The CLI exits 0 for mail, 1 on timeout, and 2 if another waiter holds the lock while the mailbox is empty. MCP `readmail` and `roomia mail read` return the unread envelopes, move them to the log and advance the mark to the highest number they returned. Claude Code channel notices announce `mail N`. With no channel, run `roomia mail await` in a background shell while jobs run. While the leader's mailbox holds unread mail, every MCP tool except `readmail` and `job_cancel` (and `awaitmail`, which returns the mail at once) returns the unread mail with a one-line note instead of running; returning it counts as reading it, and called agents are not blocked.
- Every leader tool reply carries an `inbox` field (`inbox:` line on text replies and errors) while events are unread: the count, up to three of them, the oldest age in minutes, the failed count when present and the last `seq`. It replaced the `owed` notice, which showed only when a new finish joined the batch. A reply that delivers a job result leaves that job out. `roomia jobs` still shows the `owed` line, including a field with `--json`.
- `route {task, kind?, session_hours?, reason?}` returns the pick, reason and ranking. A ranked agent carries a model only when it is local, plus a compact `defaults` object with the effort of routing.toml when set, default role, a different maximum role when relevant, and that role's time limit and token cap. `roomia route` prints the same values without placeholders for unset fields.
- `plan {goal, paths, ...}` proposes a split of a goal into tasks, `plan {id}` reads its state and `plan_dispatch {id, tasks?, agents?}` starts the ready tasks ([Goal plans](#goal-plans)).
- `call_agent {task, plan, agent?, role?, model?, effort?, timeout?, estimate?, background?, continue?, session_hours?, reason?}` returns a chair, job ID, session ID and usage, or a background job's chair, ID and state. Calls run in the background by default and return once the job starts or is queued; `background: false` waits for the result, and an explicit `calls.mode` (room or routing) still wins. `job_continue` goes through the same path and gets the same default. `estimate` is in minutes. Omit agent or use `"auto"` for routing. Named calls refuse either window at 95% exact or a range starting at 95%. Calling the leader's own account does not require a `reason`; instead, the call receipt and warnings carry `"this call spends the leader's own quota"` (#264).
- The marks in `model_permissions` alone decide the model and effort of a call (`call_policy::model_verdict`): a blocked one is refused. An ask mark opens a `Kind::Model` request for user approval. A denial or timeout returns control to the leader. Optional `model_reason` appears on the request and stays with the job. A leader's call that names no model gets the menu (`menu.rs`). It refreshes stale quotas, filters by `category`, `score` out of 10 and available quota, and includes unrated models. A recommendation prefers qualifying rated choices, then free models and the smallest predicted share of quota left. The leader picks. A named model follows the same permission checks. Roomia's own work uses its configured model or the CLI's own. A `timeout` longer than the role's default time limit (`roles.rs`: `15m` for `intern`, `60m` for `junior` and `senior`; no timeout or a timeout at or below the role limit asks for nothing) needs `caps_reason` (CLI `--caps-reason`, MCP `caps_reason`, #218): without it the call is refused before any spend (dry runs included), with it a `Kind::Caps` request waits 60 s for the user's answer in the app or with `roomia approvals` (denial or no answer refuses). An unattended call that passes a timeout above the role limit is refused; roomia's own callers (`plan_dispatch`, gardener, backlog worker) pass no `timeout`, so none of them can hit this. A fallback attempt that would need this approval is left out. The `role` and `caps` reasons of a started job are kept in its `above_default_reasons`. `above_default.<agent>.<kind>` in `settings.json` (kinds `role` and `caps`; the agent's own entry, else its account's; shown with the account's rows under Settings) sets what going above a limit does (#218): `ask` (the default) is the card above, `deny` refuses with no card, `reason` runs on the written reason with no card. No call can raise a role's token cap. `[leader] max_unread = 0` (the default) blocks new calls while any finished job in compact `room_status` is unread. A higher value allows that many unread jobs, including failures. The limit counts all qualifying finishes, even past the 10 shown in compact status. Read the results with `job_result` or the CLI result commands, or clear them with `job_dismiss`.
- Agent cards stay in the leader's context (issue 142, `card_reads.rs`). `[leader] card_read_minutes` (default 30, 0 turns it off, in room.toml and as a profile field) refuses a leader `call_agent` to an agent whose card was last read longer ago, with the error "Read agent_manual for AGENT, then call again." The last read per agent and per leader session is kept in `card-reads.json` in the room dir; the startup cards in the MCP instructions count as a read at session start, and `agent_manual` with an agent name records one. Calls by called agents and `dry_run` calls are not checked; an `auto` call checks the first ranked agent. The leader card has no refusal: `room_status` adds a notice when `agent_manual leader` was not read in the last 60 minutes.
- Settings > Misc > Routing reads models and efforts from `agy models`, `codex debug models`, `devin models`, and OpenCode's `/api/model`. Roomia caches picker results and failed attempts for a day under its usual cache directory. Catalog commands have a 10 s deadline. Missing or failed results use the built-in tables. OpenCode's commands (`serve`, `models`, `stats`) run through `opencode::own_run`: OpenCode starts the MCP servers and plugins of its config, which called agents can write, so they get a call's sandbox (the account's folders writable, registered accounts and the ones the caller lists in `hidden_account_dirs` hidden, network on, an empty working folder) and a private server: `--standalone`, or for the picker `serve` on a free port, which roomia asks with `curl` from outside until the list stops changing, for 10 s at most. A planted config can answer in its place, so 8 MB, 5,000 models, 16 variants of one and ids of 200 characters are the most that is read. Without `curl` or an answer, and always on Windows, where nothing outside reaches a server in the sandbox, only `opencode models` is read: it has no prices in OpenCode 2, and the picker and the prices keep their last values. The user's background service runs outside and would load that config there, so the state folder with its address and password is hidden too, and the run keeps its own. A room's `sandbox = "off"` does not apply: where bwrap or roomwrap can't start, the last list stays and there is no new one, and no usage reading. Its picker data shares `opencode-models.json` with the price and local-provider list. Agy and Devin save effort-specific model IDs, and OpenCode saves `provider/model#variant`. Cursor still reads `agent --list-models`. The menu keeps saved unlisted IDs as custom values and offers "Other..." for a model typed by hand.
- Agy's Gemini 4 tiers are listed by base name, with their efforts from `models::efforts_for`. An id that carries its effort, `<tier>-<effort>`, is recognized by `split_agy_model`.
- `cost {since?, by?}` shows recorded usage and roles by job or agent.
- `backlog_approve {file}` presents the selected queued files and verify commands for human approval. Use `"all"` to select the current queue.
- `quota {agent?, refresh?}` returns readings, UTC and local reset timestamps, seconds until reset, and reading age in seconds. Displays flag readings older than one hour as stale. Omit agent for all. `roomia quota --refresh` (MCP `refresh: true`) makes one minimal paid `claude -p` call per Claude account whose reading is 30 minutes old or more, with no tools, MCP servers, user settings or saved session, in an empty temp directory with a 60 s timeout. Each Codex account that old is asked through `codex app-server` (its own `CODEX_HOME`, `account/rateLimits/read` over stdio, no model call, 20 s timeout) and the reading is cached in `codex-rate.json` under the roomia cache, per account; the reader prefers it when newer than the last session-file event. `roomia quota --refresh --force` skips the 30 minute rule and refreshes every Claude and Codex account now; MCP never forces. Each account prints one line saying refreshed or why not; other agents (except agy, which refreshes on its own) report that refresh is not supported. This and `room_status` use `used_percent` or `used_percent_low` and `used_percent_high`, from 0 to 100.
- `profile_change {setting, value, reason}` changes a setting the room's profile marks 'leader may change' and logs it; see Profiles above.
- `append_minutes {author, text}` takes a single-line author. `write_board {text}` replaces the board. `open_command {agent}` returns a command to run in the workspace.

- Prompts (capability `prompts`): `prompts/list` returns `lead` and `handoff`. `prompts/get lead` returns the same text as the initialize `instructions`. `prompts/get handoff {task?}` returns the instruction to call `gemini_handoff` with the task and show its message verbatim; it has no side effect and creates no job. You can omit the handoff arguments or omit `task` from the arguments object. An unknown prompt name, a non-object handoff arguments value, or a supplied task that is non-string or blank gives JSON-RPC error -32602. The tool descriptions of `call_agent`, `route` and `job_result` each say in one line when to use it versus the others.

- Leader briefing and posture: the initialize `instructions`, `prompts/get lead`, `room_status` (`briefing`) and `roomia briefing [--leader CLI]` end with a short live briefing (about 7 lines, under 100 words). Roomia gathers the setup (`briefing.rs`): every installed account, whether it is free (local, a free plan, an OpenCode `-free` model), each window with usage, cap and reset, and the leader's own account. The leader's adapter comes from the MCP `clientInfo.name` (Claude Code, Codex, Gemini...) and its config dir from the environment the client started roomia with, so the leader is found even when the room never calls it. All rules live in `roomia-core/src/posture.rs` (`assess`): the leader's mode is `conserve` when any of its windows reaches `tight_used` (80% of its cap) or a long window is `ahead_of_pace` (20 points ahead of an even pace), `spend` when a window ends within `spare_within` (15% of its length) with `spare_left` (30%) unused, `unknown` without a reading, else `balanced`. Other accounts go to "Use first" when free or holding spare quota that resets soon, and to "Avoid" at `avoid_used` (90% for 5 h, 95% for longer windows) or a reached cap. Each mode carries a one-line advice; the closing line says a token costs the same on every provider. `posture` in `~/.config/roomia/settings.json` or `room.toml` (room wins per field) sets those thresholds, `stale_minutes` (30), `mode = "auto" | "conserve" | "balanced" | "spend"`, `leader = "ACCOUNT"` when detection picks the wrong account, and replaces any advice with `conserve = "..."` and so on. The briefing is computed when the leader connects or asks; `assess` and `briefing` are pure.

- Delegate-or-do estimate (`roomia-core/src/action_cost.rs`, `burn.rs`): MCP `route` (`cost_estimate`, for the pick and the next candidate), `roomia route [--session-hours H]` (last lines) and `call_agent` when `dry_run: true` or `full_estimate: true` is passed (`cost_estimate`, for the queued agent or the agent that completed a blocking call; omitted when continuing a job by ID) carry at most three lines, computed in code with no model call, for example:
  ```
  claude2 (leader): 5h 40% +12%/h, resets in 3.0 h; week 21% +1.0%/h, cap in 3 d, resets in 4 d; session ~4.0 h left.
  Do it: ~240k tok (median of 3 jobs here, 170k-270k) = 5h ~10%, week <1% (rough).
  Delegate: ~3k of yours (5h <1%, week <1% (rough)); codex ~170k, ~7% of 5h, 90% left; opencode ~300k, free. Your call: weigh these and give a one-line reason.
  ```
  By default, `call_agent` returns a short receipt without `cost_estimate`: job `id`, `chair`, `status`, `label`, effective settings (`agent`, `model`, `role`, `effort`, `estimate`), `inherited` naming the values a continued call took from its job ("model and effort taken from job ID"), a one-line `cost_summary` (`action_cost::summary`, unless a blocking call already recorded its actual `cost_summary`), and every actionable warning (`role_downgraded`, `shell_undeclared`, `warning`, or the refusal error when a cap blocks the call). Line 1 of `cost_estimate`: the leader's windows with the burn per hour from its stored readings (`burn.rs`: each newer reading of the leader's account seen by the status line, the briefing, the posture reminder or an estimate is appended to `$XDG_CACHE_HOME/roomia/readings/ADAPTER-DIGEST.jsonl`, trimmed to the newest 1000; the rate is the rise over the last 3 h of the current period and needs two readings 20 min apart), when it reaches its cap at that rate if before the reset, the reset, and `session_hours` when given. Line 2: the room's median job (last 30 in `costs.log`, any agent, input plus output tokens, the same worth on every provider) as a share of the leader's 5 h window (its reading against the tokens this room logged to its account in the window, at least 20k tokens and 1%; else `FIVE_HOUR_PERCENT_PER_MINUTE` over the median job time, marked "rough") and of its week through the ratio of the two burn rates (left out without both). Line 3: the leader's cost to brief and read (task chars / 4 + 2k) and each agent's own median (or "room median") on its paying account, by the name the user chose. Facts only, no threshold; the closing request for judgement is left out once a `reason` was given. `session_hours` and `reason` (up to two lines and 300 chars in MCP) are kept with the job (`decision`: reason, guess, the leader's windows and the time; shown by `job_status`), also from `roomia call --session-hours H --reason TEXT`, to compare later with what happened. Size: 354 characters for the example above (two delegates, as `route` gives); not run through a real tokenizer, estimated at 90-110 tokens, plus about 20-30 for the leader's `session_hours` and `reason`. `call_agent` names one delegate, so it is shorter.

- Posture reminder (`posture::reminder`, state in the MCP `Connection`): after a tool call, roomia recomputes the leader's posture and adds one line (a `posture` field on object replies, a last line on text and errors) only when the mode changed since the leader last saw it, or when it has not been shown for `remind_minutes` (`[posture]`, default 0 = only on a change). For example `Posture now conserve, was balanced (5h 85% used): dispatch, check and commit only.` The initialize briefing, `prompts/get lead` and `room_status` count as shown; `room_status` gets no reminder. Called agents (`ROOMIA_ROLE`) and raw clients that never sent `initialize` get none.

Names are `codex`, `claude`, `agy`, `opencode` and `local`. Data is JSON inside MCP text content. Commands and errors are plain text.

Roomia sends the leader card followed by each configured agent’s current manual card in the MCP
initialize response. The order matches the manual index: built-in agents in their usual order and
named instances alphabetically. Each card includes available promoted notes and keeps the manual’s
existing note limits. The 64 KiB startup card budget keeps whole cards and reports an omission if
it fills. The instructions are a startup snapshot. Use `agent_manual` for refreshed notes and call
options. `roomia mcp --print-instructions` prints the same standing rules and cards for launchers
and startup hooks. The MCP response also includes the connection’s reporting rules and live briefing.

### Claude Code

```sh
claude mcp add roomia -- <abs path>/roomia --room <dir> mcp
```

Replace placeholders and quote paths with spaces. Set `MCP_TOOL_TIMEOUT=660000` for 11 min. Claude
Code loads MCP server instructions on connect, including for channels. The default
4,096-character limit would cut Roomia’s cards, so `roomia lead claude` raises
`CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH` to at least `131072` for the Claude process. Set the same
variable when starting a manually registered server through Claude. The setting requires Claude Code
2.1.280 or later and applies to the MCP descriptions of all servers in that session.
[Claude Code MCP instruction limits](https://code.claude.com/docs/en/mcp#change-the-description-length-limits)

### Codex

In `~/.codex/config.toml`, set the timeout in seconds.

```toml
[mcp_servers.roomia]
command = "/absolute/path/to/roomia"
args = ["--room", "/absolute/path/to/room", "mcp"]
tool_timeout_sec = 660
```

[Codex MCP configuration](https://learn.chatgpt.com/docs/extend/mcp?surface=cli)

Codex also uses MCP instructions in tool namespace metadata. To inject the cards as developer
context at startup, resume and after compaction, add a `SessionStart` hook to the project’s
Codex configuration and review it in `/hooks`. Use absolute paths to the executable and the room.
The hook prints Roomia’s bounded standing instructions directly into context.
[Codex SessionStart hooks](https://learn.chatgpt.com/docs/hooks#sessionstart)

```toml
[[hooks.SessionStart]]
matcher = "startup|resume|clear|compact|fork"

[[hooks.SessionStart.hooks]]
type = "command"
command = "'/absolute/path/to/roomia' --room '/absolute/path/to/room' mcp --print-instructions"
additionalContextLimit = 0
```

### Gemini CLI and Antigravity

Section 6 of the [Google Antigravity Terms of Service](https://antigravity.google/terms) permits using the unmodified Antigravity CLI headlessly through its supported interface. Keep Antigravity credentials and OAuth tokens inside its runtime; do not modify or bypass the runtime or use it as a raw model proxy. Sharing, pooling, or reselling a subscription across multiple users is prohibited.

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

Gemini CLI appends MCP server instructions to its system instructions.
[Gemini CLI MCP instructions](https://geminicli.com/docs/tools/mcp-server/#instructions)

`roomia lead agy` passes `ROOMIA_CLIENT_CALL_SECONDS=180` to the server with `agy mcp add`.
agy stops a tool call after three minutes. With this limit, `call_agent` and `job_continue`
start jobs in the background even with `background: false` or a sync `calls.mode`. Each receipt
explains the limit and points to `awaitmail`, `readmail` and `job_result`. The server ignores values
of 30 seconds or less. Antigravity’s default MCP mode caches the instructions on disk and puts the
cache directory in the model’s prompt. Roomia passes a private session directory through `--add-dir`
with one `always_on` rule per instruction section. Antigravity injects those rules on each turn,
including after compaction, subject to its shared budget for all active rules. Roomia removes the
directory when the CLI exits.
[Antigravity MCP loading](https://antigravity.google/docs/mcp/#lazy-loading-default),
[Antigravity rule limits](https://antigravity.google/docs/rules/#size-limits-and-token-budgets)

On 2026-12-01, `codex exec -m gpt-6-luna` with `-c mcp_servers.roomia.*` ran `room_status`, `call_agent` and `append_minutes` in 29 s. The worker wrote `deliverables/hello.md` and both minutes entries landed. Headless Codex needs `mcp_servers.roomia.default_tools_approval_mode="approve"` (options `auto`, `prompt`, `writes`, `approve`) to avoid "MCP tool call requires approval, but approval policy is never". Set `tool_timeout_sec` for slow calls.

`claude -p --mcp-config … --allowedTools mcp__roomia__room_status mcp__roomia__quota` read both successfully. Claude still needs to check for a background session before headless resume.

OpenCode 2 includes MCP server instructions in the system prompt when the agent can use the
server’s tools. `roomia lead copilot` adds a private session directory containing an `AGENTS.md`
via `COPILOT_CUSTOM_INSTRUCTIONS_DIRS` and preserves existing instruction directories. This loads
Roomia’s cards up front while Copilot applies its usual MCP server allowlist. Roomia removes the
directory when Copilot exits.
[OpenCode MCP instructions](https://opencode.ai/docs/mcp-servers/#server-instructions),
[Copilot custom instructions](https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-custom-instructions)

#### Status line

Claude Code gets automatic footer updates through its command hook. For other leaders, run
`ROOMIA_LEADER=codex roomia statusline --standalone --no-color` from within the room, or pass
`--room PATH`. Replace `codex` with the leader's adapter or account name, or set `[posture] leader`
in the room. A shell or panel can poll this command for job markers, unread results and the
leader's quota. Standalone mode takes no stdin and uses the adapter's regular quota source, such
as Codex rollouts or the agy cache. Job state is also available through `roomia jobs` and MCP.

The footer counts unread background results in the current room. MCP groups unread notices on active tool replies, showing the `inbox` footer only when the unread events differ from the last footer on that connection, and `job_result` returns failed jobs with their reason and any available output paths.

The desktop app sets `ROOMIA_APP=1` for its `roomia lead` child. When `ROOMIA_APP` is present,
`roomia statusline` leaves stdout empty in hook and standalone mode. It still saves the Claude
hook's rate limits, reading history and reported session, and maintains the room registry as usual.
When the app also passes `ROOMIA_APP_RECORD`, the Claude hook writes the exact stdin bytes to
that path using a temporary file in the same directory and a rename. If the write fails, the
other hook updates still run. Standalone mode takes no stdin. A terminal without `ROOMIA_APP`
gets the usual status line.

Add this to Claude Code’s `settings.json` to show recent room jobs and share the leader’s rate limits with Roomia. Use the `settings.json` of the config dir the leader runs with (`$CLAUDE_CONFIG_DIR/settings.json` for an account made by `roomia account add`). The hook saves readings per account from any folder, including outside a room. Delegated calls and an explicit quota refresh can also supply Claude readings.

```json
{"statusLine":{"type":"command","command":"roomia statusline","refreshInterval":5}}
```

To append jobs to an existing script, read stdin once with `input=$(cat)`. Pipe `printf '%s\n' "$input"` to the existing renderer and then pipe it again to `roomia statusline`. Remove `exec` from the first renderer so the shell can run both. Use `--no-color` for plain text or `--room PATH` to specify the room explicitly.

A custom script can skip its own drawing when `ROOMIA_APP` is present and still forward the
Claude Code JSON to `roomia statusline` so the app's pane head gets the report.

The line shows up to four jobs and a `+N` count. The agent icon accompanies the chair number as `#3`, with `F` for done, `X` for an unsuccessful result and `Q` for a job still standing. A failed job keeps its run time and adds the time since it failed, as in `41s (5s)`. Blue means working, orange means past the estimate, green means done, amber marks a free-limit refusal, and red means failed or timed out. Set the estimate in minutes with `--estimate` or MCP `estimate`. Roomia multiplies it by the agent's leader factor: the median of actual/estimate over the agent's last ten clean jobs with an estimate, kept within 0.1-4 (the leader guesses about 3.5x the real time), once the agent has three such jobs; before that the bare estimate counts. Without an estimate it uses the hierarchical blend chosen by `roomia estimates backtest`: the room's median, shrunk toward the agent's and then the agent+model+effort median, each weighed n/(n+3) in log space, once the room has three clean jobs; before that the median of the agent's last ten clean jobs in the role, then 80% of the configured timeout when there is one. Clean means `done` with a real duration, not SIGKILLed at the gate and not cancelled at merge (`estimates::clean_seconds`, shared with the backtest). The learned overrun factor (p80, `estimates.json`) then raises that base; overruns against a scaled estimate go to its own `scaled` series, which older files load without.

Set `keep_prompts` (default 5), `keep_minutes` (default 15), `quota = false` to hide the leader's quota readings and warnings, `role`, `chair`, `time` and `account` (all default true) to hide those job-line pieces, `model = "auto" | "always" | "never"` (default `"auto"`, with `[statusline.default_models]` mapping an agent to its default) for the model after the time, and `icons = "text"` (the default) or `"nerd"` under `statusline` in `~/.config/roomia/settings.json` or `room.toml`. The room wins per field. Completed jobs stay until either the prompt count or the timer from the first subsequent user prompt runs out. Failed jobs stay until their result is read, and a seen job disappears on the next user prompt. With no prompts, finished jobs stay visible. With `on_finish.report = true` (the default, in `~/.config/roomia/settings.json` or `room.toml`) the MCP instructions tell the leader to report unread finishes together on the next interaction, and a finished job whose result the leader has read leaves the line `leave_after` minutes later (default 2), in both dismiss modes; an unread failure stays. `dismiss = "leader"` (default `"auto"`, the rules above) lets the leader remove finished jobs with the MCP tool `job_dismiss` (about 100-150 tokens per job); finished jobs without a decision stay for `leader_grace` minutes (default 120), then the auto rules apply again. In leader mode the other-room filter and the registry window use the longer of `keep_minutes` and `leader_grace`. Each other room reads its own `dismiss` and `leader_grace` from its own `room.toml` (and the user config); the rest of the settings come from the session's room. A dismissed finished job is hidden even when its record has no `finished` time. MCP restricts `job_dismiss` to the leader or user. In auto mode `job_dismiss` still records the dismissal but returns `effective: false` and a `note`, because the status line ignores it until `dismiss = "leader"` is set.

The line also shows jobs of other rooms, tagged with the room's project name (up to 12 characters), as in `webshop#1`. The name is the workspace from `room.toml`, else the room folder, or its parent when the room folder is `.roomia` or `room`. It shows their running, queued and handoff jobs, plus jobs that finished within `keep_minutes`. The same icon, colour and prompt rules apply, and each room keeps its own chairs, medians, estimates and agent icons. To find these rooms without scanning the disk, every job save maintains one small file per room under `$XDG_STATE_HOME/roomia/rooms/` (default `~/.local/state/roomia/rooms/`). The file holds the room path, the time of the last job event and the pid and start time of each running or queued job. A job save rewrites the file only when that content changes, which in practice means at job start and finish. The bar ignores entries whose room folder is gone, and entries that have no live process and no event within `keep_minutes`. The status line can add live jobs missing from its room’s registry, such as jobs started by an older binary. It reads the current job records under the room’s jobs lock before updating the registry.

The Nerd Font icons are OpenAI U+EC81 for Codex, Claude U+EC82, Google U+F02AD for Gemini, terminal U+F120 for OpenCode, desktop U+F108 for LM Studio, and microchip U+F2DB for llama.cpp. Text mode uses `cx`, `cl`, `gm`, `oc`, `lm`, and `ll`. Set `icon` under any agent to override its symbol. Set `[local] backend = "lmstudio"` in `routing.toml` to identify an LM Studio backend. The default is `"llamacpp"`.

## Chairs and background calls

Set `chairs = 4` under `[room]` in `room.toml` to configure the room's capacity. Individual agent tables in
`routing.toml` accept a positive `chairs` cap, such as `[local]` with `chairs = 1`. The room defaults to
four chairs and agents have no additional cap by default, so an agent can run as many fresh calls at
once as there are free chairs. Only a call that continues a stored session (`continue`) waits: it
starts once no other job of that agent is running in the room, holds the agent's session lock for its
whole run so no other call resumes a session at the same time, and lets fresh calls of the agent start
again as soon as it has picked its session. With `session = "continue"` as the default, calls of that
agent therefore run one at a time as before. Calls take the lowest free chair in arrival order among
eligible jobs. An agent at its cap, or with a continuing call waiting, leaves its next job standing so
other agents can take free chairs; its later jobs never pass that one. Jobs in their own checkout
take no workspace lock. A job keeps its chair while its agent runs, fix rounds included. In the
merge queue it only waits, so it gives the chair to queued jobs (#318; its declared files stay
held) and takes it back afterwards if no other job used it. A review takes it back too, and a send-back waits for a
chair before its agent resumes. MCP `job_review_approve` and `job_review_send_back` record the
decision and return at once (#326): a detached `roomia job-run ID` of their own, named by `pid` in
the record, runs the merge or the revision, and a sent-back job with no free chair waits `queued`.
The CLI commands `roomia merge approve` and `roomia merge send-back` still wait. If that process
dies, the job is `blocked` and `roomia merge retry ID` lands the approved commit or, after a
send-back, asks for a new review. `roomia jobs`, the Claude Code status line, and MCP `room_status` show
the current phase. In a room with worktrees off, the workspace lock still applies after admission.
If a retry changes to a busy agent, the job rejoins the queue.

To cap an agent over all rooms, add a `chairs` object to `~/.config/roomia/settings.json`, such as `"codex": 3` and `"local": 1`. The number is the most jobs of that agent running at once, summed over every room. Each room finds occupied seats in the room registry (`$XDG_STATE_HOME/roomia/rooms/`) and checks the live process and current job record for each seat. Both initial seating and a fallback that claims a capped agent hold the user-wide lock `rooms/.chairs.lock` through publication. A job waits queued while the cap is full. A cancelled background call keeps its room and global seat until the runner has reaped the adapter and recorded completion or the runner is detected dead. Chair caps must be positive whole numbers.

On Linux, use `roomia call codex "Review the board" --background --plan none --reason "standalone: review the board"` or pass `background: true` to MCP
`call_agent`. The runner survives MCP server exit and the reply gives the chair when seated or
`"chair": null` while queued. Cancel a standing job by ID to remove it from the queue. If cancellation
wins before a seated runner loads its plan, the runner releases the chair as soon as it reads the
cancellation. When initial scheduling fails, Roomia stops the background runner and removes the job
record and runner lock file. A synchronous job also removes its record and lock file on scheduling failure.

A running or queued job counts as stale (`failed`, "runner exited without recording a result") when its
runner is dead. On Linux, synchronous calls and background runners hold an open-file-description lock
on `jobs/<id>.run`. Synchronous calls take the lock before publishing their job record and hold it
through completion. A match on both PID and process start time verifies a runner. When PID identity
cannot be verified, for example across PID namespaces or with restricted `/proc` access, the lock
determines liveness. Observers query it without taking it. An unlocked file allows up to five seconds
for the runner to start, and older empty lock files still support the original `flock` check. The room
registry and status line use the same checks. Older Linux jobs without a lock file need a verified
PID and start time. Other platforms use PID liveness for synchronous jobs.

Set `mode`, `timeout`, and `hard_timeout` under `[calls]` in `room.toml` or under an agent such as `[codex]` in `routing.toml`. The default mode is `"sync"` (MCP calls default to background when it is unset; see below). Output resets the idle `timeout`, which defaults to `"10m"` and can be overridden with `--timeout` or MCP `timeout`. The `hard_timeout` defaults to `"60m"` and still applies while the CLI is producing output. The estimate sets the status line color, and the call reply warns when it exceeds either timeout. When the CLI reports a session ID before a timeout, the job keeps it for `--continue`.

For Claude the `result` event ends the job (C1, T45 job `eytp1`): `adapter::spawn_until_final` gives the CLI `RESULT_EXIT_GRACE` (30 s) to exit after it, then kills its process group (a background task it left keeps `claude -p` or its pipes alive) and the job finishes from that result: `done` with its text, or `failed` with "Claude reported a failed turn: TEXT" when `is_error`. The idle and hard limits no longer give `timeout` once the result is seen. The job log gets one line, "roomia: the CLI was still running N s after its result event; stopped its process group and kept the result." Cost, session and the vault note are recorded as for a normal exit. A call with no `result` times out as before. Other adapters still wait for the process.

On macOS, roomwrap runs the command in a process group of its own and cannot catch the SIGKILL that
stops a call. `adapter::kill_groups` therefore kills the groups of the CLI's children that left for a session
of their own first, waits for roomwrap to sweep what the command started (at most a minute), and
then kills the CLI's group (#305). A sweep that takes longer can leave processes running;
bubblewrap's `--die-with-parent` does not have that gap.

Every 2 s, the idle poller compares paths and their modification times in the workspace and the
room's deliverables. A changed timestamp, added file or removed file resets the idle timer. The
scan skips `.git`, `node_modules`, room bookkeeping and symlinks, including symlinked scan roots.
It visits at most 20,000 entries per root. Cargo `target` summaries skip symlinks and use a
separate 20,000-entry budget per scan. Each summary takes the newest non-future mtime from the
first two levels, so silent builds can still register activity.
When a job fails by idle timeout or by a role's hard token cap, the failure text lists up to 10 files
from the workspace tracking report and deliverables modified since the job started (`activity.rs`).

In `"auto"` mode, a hard timeout above `[calls].sync_limit` (default `"5m"`) runs in the background. MCP `call_agent` and `job_continue` default to background when no `calls.mode` or routing `mode` is set; `background: false` opts back into the foreground wait. An MCP continuation (`job_continue`, or `continue` set to a job ID or `true`), conversation turns included, runs in the background even with a sync mode; only `background: false` waits (#400). Set `[mcp].max_block` in `room.toml` to move calls above that budget to the background even in sync mode. The budget uses hard timeouts and includes potential retries. Leave time for setup and session lock waits when setting the client’s tool timeout.

### Conversation mode (#249)

`call_agent` `conversation: true` / `roomia call --conversation` makes a read-only call whose job
keeps its chair after the turn finishes `done` (`Submission::conversation` → `Job.conversation`,
limit and `on_limit` from the agent's `conversation_round_trips`/`conversation_on_limit` routing
settings; the agent needs `conversation = true`). A turn that ends any other way clears the
conversation in `finish_run`. A follow-up is the same call with `continue` naming the job: it
re-runs the agent on the same record with the job's session (`adapter::conversation_turn` →
`Jobs::submit_conversation_turn`, which saves the turn as the job's plan; `roomia job-run` claims it
once and runs it with `adapter::run_conversation_turn`; `adapter::start_conversation_turn` returns the
receipt without waiting, for MCP unless `background: false` and for `--background`, and `job_cancel`
stops the turn), refuses a job holding no conversation,
a write job or one at its limit, and increments `round_trips`. At the limit, `on_limit = "cancel"`
refuses the turn and ends the conversation in `prepare_conversation_turn` (chair freed). `on_limit = "ask"`
files a `Kind::ConversationLimit` card (`calls/approvals.rs` `approve_conversation_limit`, through
`approve_reasoned_card`) that needs `conversation_reason` (CLI `--conversation-reason`, MCP
`conversation_reason`); approved, `Jobs::raise_conversation_limit` adds the agent's
`conversation_round_trips` once and the turn runs. Denied or unanswered
refuses it, unless a standing `approvals.accounts` policy decides; a refused turn leaves the conversation open at its limit.
Before it sends anything, the runner checks the turn as a fresh call: the session
(`resume_eligibility`, with the agent's `max_context`), then `calls/runner.rs`
`check_conversation_turn` (`conversation = true`, model and effort blocks, `authorize_attempt`,
`dispatch_quota`). A refusal there (`TurnRefused`) is recorded as the job's error: the job ends
`limit_hit` for quota and `failed` otherwise, so the conversation ends too. Its session stays, and a
plain `continue` can take it up.

### One door: `[calls] runner` (comms revamp C11)

Where calls start (map before C11):

| Entry point | Code | Path before C11 | Unread lock | `check_quota` (100%) |
|---|---|---|---|---|
| MCP `call_agent` | `mcp/tool_calls.rs` `"call_agent"` → `calls::call` (`mcp: true`) | `start_with` (background) or `run_sync_with` in the MCP server | yes | yes, preflight and in `execute` |
| CLI `roomia call` | `cli/dispatch.rs` `Action::Call` → `calls::call` | `run_sync_with` in the shell, `start_with` with `--background` | no | no (caps and `check_limited` only) |
| `plan_dispatch` (MCP) / `roomia plan dispatch` | `plan.rs` `dispatch` → `calls::call` (`background: Some(true)`) | `start_with` | only from MCP | only from MCP |
| `roomia worker` (backlog) | `cli/dispatch.rs` `Action::Worker` closure → `adapter.call` per routed name | no `calls::call`: `adapter::run_call` makes its own `run_sync` job in the worker process | no | no (the adapter's dispatch checks only) |
| `vault garden` | `vault.rs` `call_garden_job` → `calls::call` (`background: Some(true)`) + `Jobs::wait` | `start_with` (C4) | no | no |
| detached runner | `roomia job-run ID` → `calls::run_job` → `execute` | runs the attempts a `start_with` stored | – | per the stored `mcp` flag |
| review decision (MCP) | `Jobs::hand_off_approval`, `adapter::hand_off_send_back` → `roomia job-run ID` → `Jobs::review_work` | added by #326; runs the approved merge or the send-back | – | no (the adapter's dispatch checks only) |

Other `run_sync` users are not leader calls: the Claude quota probe (`adapters/claude.rs`) and tests.

`[calls] runner = "inline"` (default) keeps that behavior. `runner = "detached"`, or
`ROOMIA_CALLS_RUNNER=detached` in the environment (wins over room.toml; `inline` forces the old
path), sends every call through `calls::call`'s one start, `submit` (`Jobs::start_with`, a detached
`job-run`): a sync call is submit + `Jobs::wait`, which returns the result as the inline path did and
marks it read; if the waiter dies (Bash timeout, closed shell, MCP client gone) the job runs on and
stays unread. In that mode every origin gets the MCP quota check (`strict`: `check_quota` in the
preflight and the stored plan's `strict` flag in `execute`), and every interactive origin (MCP,
`roomia call`, plan dispatch from CLI or MCP) gets the `[leader] max_unread` lock. The worker goes
through `calls::worker_call` (sync, `interactive: false`: no ask card, no unread lock) and rebuilds
its `Turn` with `Turn::from_job_result`; the gardener stays unattended too. A detached sync job is
`background: true`, so its finish is logged in `events.jsonl` and `inbox` lists it under
`already_delivered` once the wait read it. Agent progress goes to the job log, not the caller's
stderr. Run the CLI suite in that mode with `ROOMIA_CALLS_RUNNER=detached cargo test -p roomia-cli`;
the test fixtures pass the variable through their cleared environment.

### Before and after a call (comms revamp C12)

- `roomia_core::contract::of(agent)` is each adapter's capability table (`shell_off`, `read_only`
  native or sandbox-only, `min_role`/`max_role`, `live_quota_guard`, `finish_signal`,
  `fixed_overhead_tokens`), each fact tagged `code`, `verified` or `assumed`. The call preflight
  (`preflight.rs`) checks it first, for routed calls too: Cursor and Devin with a shell-less role, or
  a prompt whose fixed overhead already reaches the role's token cap, are refused before a job
  exists. An explicit agent is also refused when its commands are missing or its cached status says
  logged out.
- `call_agent {dry_run: true}` (CLI `roomia call --dry-run`) runs every check of a real call, collects
  every refusal and every approval it would ask, reads quota from cache only, and returns the
  preflight checks and the contract. No job, card, agent run or spend.
  The contract, `agent_manual` and the "unsupported model" refusal name at most 20 models
  (`models_total` counts them all); the check itself uses the full list.
- `merge_ack {id, note}` (CLI `roomia merge ack ID --note TEXT`, leader only) acknowledges a job that
  landed outside the merge queue: the job record gets `outside_ack {at, note}`, and
  `MergeQueueView.landed_outside` (room_status, the app's Merge queue card and summary) leaves it out;
  it stays in `acknowledged_outside` and in `roomia status --json --all`. A landing whose commit has a
  `Roomia-Leader` mark counts as acknowledged at once; a hand commit ("no Roomia mark") does not.
- `merge_ack {id, note, job?}` (CLI `--job ID`) also closes a job the leader fixed by hand. The
  landing `id` must be a hand landing; `job` (usually the same id) must be known, not dismissed and
  not already accepted, else nothing changes. The job's reply, which is its note in the project log,
  gets a `## Fixed by hand` section with the leader's note and the landing commit's stat and hunks
  against its first parent (200 lines, then `[diff truncated: N more lines not shown]`; "the
  hand-made diff is unavailable" with the recorded files when Git cannot read it). Its merge state
  becomes `accepted` (reason `fixed by hand by the leader: ...`), status `done`, the chair is freed
  and `seen_at` is cleared so it shows once in the unread list (background jobs, as usual). A
  second ack of the same job changes nothing (`already: true`), even after it was dismissed.
- `merge_close {id, reason}` (CLI `roomia merge close ID --reason TEXT`) closes a parked or blocked job as accepted with a reason, without landing anything. Use it when nothing needs to land, for example work already done elsewhere or abandoned, instead of `merge retry`. When a merge process died and left its queue entry, recovery drops the entry of a job closed this way, by `merge_ack` or by `job_dismiss`, also when that happens while the recovery tests it (#343, `jobs::closed_record`). Freeing only the chair (`roomia job dismiss`) keeps the recovery.
- `job_salvage {id}` (CLI `roomia merge salvage ID`) lands a failed, timed-out or limit-hit job's
  kept checkout through the merge queue; its failure result offers `salvage`.
  `job_continue {id, task?}` resumes that job's session as `call_agent` with `continue` set to the
  job and a note saying where it was cut off; other `call_agent` arguments pass through.
- The role git hook only refuses commits in the job's own repositories (`ROOMIA_GIT_SCOPE`, the
  common git dirs of the call's folder and the room workspace), so a test's temporary
  `git init && git commit` works in a senior job.
- `[room] min_free_mem = "4G"`: a queued job takes a chair only while `MemAvailable` is at least that,
  unless no job runs. A gate command killed by SIGKILL reads `oom:` in the merge reason, not
  "a test command failed".
- An agent job takes a chair only when its memory fits (#431, `Jobs::memory_fits`,
  `admission::admit_job`): `MemAvailable` less `[admission] reserve_desktop_mb` and what is
  reserved but not used yet, and memory pressure under its limit; CPU pressure does not count.
  What a running job or gate uses now (the resident memory of its process tree) is already missing
  from `MemAvailable`, so it comes off its reservation, never below zero. Entries of one pid share
  one tree, a process below two reserved pids counts for the nearest
  (`platform::separate_trees_rss_mb`), and a tree that cannot be read takes nothing off. A job
  reserves the
  peak its agent reached in the room (`job|AGENT` in `admission-costs.toml`, from three runs on)
  or 1536 MB. Until then it waits as `waiting for memory: needs N MB`, and later queued jobs wait
  behind it. The ledger `<state>/roomia/admission` is one for all rooms: it holds the jobs and a
  copy of each running gate command, and entries of dead processes are dropped. Gates still
  decide by their room's own ledger, so a `roomia check` never waits for the job it runs in.
  With nothing in the ledger the first job starts. Unreadable memory waits for the running ones;
  an unusable ledger lets one job per room run at a time. `Jobs::save` gives the memory back.
  `[admission] enabled = false` turns it off, and platforms without the readings have no check.
- `[merge] max_parallel_gates = 2` (at least 1; 0 is refused) caps gates running at once, counting the
  integration checkout. A gate takes its slot atomically under the ledger lock (`<pid>.slot`,
  `admission::acquire_slot`) and keeps it for its whole run, so the cap counts gates, not
  commands (issue 268); at the cap it waits ("waiting for a gate slot") with no time limit, and a
  dead holder's slot is freed by the ledger's pid checks. The wait for memory (free memory under
  `GATE_MEM_FLOOR` beside another gate) has no time limit either (#431); a cancel ends it. With no
  gate running it always starts.
- A waiting merge gate goes before `roomia check` runs (#342, `admission.rs`). While it holds or is
  refused it keeps `<room>/admission/<pid>.waiting`, and a `roomia check` gate (`Gate::yields`)
  takes a slot only while the gates ahead of it still fit in slots; during the slot wait the
  cost is unknown, so its commands check memory as before. Running commands go on. A mark of a
  dead process, or one not rewritten for 60 s, is ignored and deleted.
- `[merge] gate_test_threads` (optional integer, at least 1, unset by default) sets
  `RUST_TEST_THREADS` and `CARGO_BUILD_JOBS` on each gate check command unless the command
  environment already sets them.
- Unset, a gate command that starts beside other gates of the room's ledger gets cores divided by
  the gates then running as both variables (#268, `core_share`). A gate already running keeps what
  it started with, and without admission there is no ledger and no share. The user's own
  `RUST_TEST_THREADS` and `CARGO_BUILD_JOBS` pass through and win.
- Gate commands get `CARGO_INCREMENTAL=0` (#339) unless the user's environment or `[tests]` env
  sets the variable.

### Stop at a limit and hand back (comms revamp C13)

- A running job that the cap guard (`ShareReached`), a provider window after work, or the role's
  hard token cap (`HardCapReached`) stops ends `stopped_at_limit`, not `failed`; `limit_hit` keeps
  meaning "refused before any work". The record gets `stop` (kind, account, limit, reading, at,
  before or after) and, for a job checkout, `work` from `Worktree::save_stop`: a local commit on the
  project branch `roomia/job/<id>`, a patch in `<room>/saved/<id>.patch`, files, diff stat, nested
  `.git` folders left out, build state. A secret or personal-data hit commits nothing and lists
  `blocked_by_scan`. Nothing is pushed or merged; the worktree is kept.
- The ask to the leader (facts only, no candidate agents, no advice) is the job's result error and
  the `message` field of `roomia jobs` (indented under the job line, and in `--json`), room_status
  `unread_jobs`, `job_status` and `job_result`. The channel line is `ID: stopped at limit (saved:
  roomia/job/ID)`; the `events.jsonl` event `stopped_at_limit` carries the ask in `text` for
  `inbox`. The notice, `inbox` and `roomia jobs --wait-finish` leave the result unread.
- `call_agent {from_saved: ID}` (CLI `roomia call --from-saved ID`) starts the job checkout from
  `work.commit` and adds "Your checkout starts from the saved work of job ID: files, diff stat."
  to the prompt. It is separate from `continue` (session only) and can be combined with it;
  `job_continue` passes it through. Without `work`, with the branch gone or with
  `worktree: false`, `calls::call` refuses before any card, job or spend ("job ID has no saved
  work"); a dry run lists it as a refusal. The new job records `from_saved`, `chain` (earlier
  jobs, oldest first) and `depth`; if it stops too, its ask ends "This is step N of chain A > B".
  `continue: ID` alone on a job with saved work says in the prompt that the checkout is clean.
  A send-back that times out, fails or is cancelled records no `work` when it ends; the first
  `from_saved` (a dry run too) saves the reviewed commit on `roomia/job/<id>` and records it (#379).
- `roomia job ID --recover` prints the Git steps to recover a kept checkout by hand. A stopped
  job's text no longer carries them; other failures still do.
- The status line paints a stopped job in colour 177 and shows the time since it stopped, like a
  failure.

Use MCP `job_status {id?}`, `job_result {id, note?, full?}`, and `job_cancel {id}`, or run `roomia jobs`, `roomia job 3`,
and `roomia job cancel 3`. Use `3` for the current call, `3F` for the last terminal call and `3X` for
an unsuccessful marker. Seating another job clears that marker. Use the job ID to look up older records
and jobs with no chair. Use `id PREFIX` for a numeric ID prefix or `chair 3` to force a chair lookup.
Status shows the last 400 characters of progress by default. Set `[mcp].progress_chars` to change the
limit for MCP or set it to zero to hide progress text. Repeating a status query without new output
returns the chair, job ID and elapsed time. `roomia jobs --json` includes progress and stable IDs.

Run `roomia job wait 3 [--timeout D]` with a chair, full job ID or unique prefix. It follows the selected
job through completion and exits 0 on success or 1 on failure, cancellation, or timeout. A wait timeout
leaves the job running. The room’s `jobs/` directory stores the record, raw output, and completed reply.
`roomia jobs --wait-finish ID [--timeout D]` waits the same way but prints a compact status and never
marks the result read, so the leader still gets it through `job_result`.

There is no MCP tool that blocks on jobs. A finished job puts a notice in the leader's mailbox: wait
for the channel notice or run `awaitmail` (up to 30 seconds), then `readmail`, and read a result with
`job_result`. Roomia cannot start a model turn in an idle client; the leader sees unread mail on its
next interaction. The optional Claude Code plugin shows a visual toast to the user.

Provisional results (#350 slice 1b): when the agent of a job in its own checkout stops, and again
after each fix round, `adapter/checkout.rs` `record_provisional` copies the reply and the sealed
diff to `jobs/ID.provisional.md` and `.diff` and records `provisional: {at, base, commit}`. Until
the job lands, stops or enters leader review, `job_result` returns them with `provisional: true`
(never marked read, no review receipt), `job_status` shows the paths, and `roomia jobs
--wait-finish ID --provisional` returns. A background job also logs one `provisional` event per
agent run, dropped from `inbox` once the job moves on; the job's own notice still follows. Mail
that only holds provisional results does not hold back the leader's next tool call (#370):
`mcp/tool_calls.rs` `gated_call` runs it and returns the mail with the reply (`unread_mail` on an object,
else at the end of the text), and marks it read only after that reply is written. Jobs in the
shared checkout finish when their agent does, so they have none.

Stage times (#350, `StageTimes` in `jobs/record.rs`, `stages` in a job view): each is written once. `commit_sealed`
is the first seal of the agent's own checkout (`provisional.at` moves and is cleared).
`entered_merge_queue` is the first queue entry. `gate_memory_granted` is when admission first let a
merge gate command start, and stays empty without admission. `test_commands` lists each merge gate
command with `started` and `finished`, one entry per gate run; `roomia check` runs are not in it.
`check_gate_finished` is only read, from records written when a finished job was also tested in its
own checkout.

MCP call and result replies show previews for long agent text, workspace warnings and failures.
Use `job_result {id, full: true}` for the full text and warnings, or read the job files on disk.

## Call prompts

Set `notes` and `reply_lines` under `[calls]` in `room.toml` or per agent in `routing.toml`. The default `notes = "pointer"` adds paths to the board, minutes, and deliverables. Set `[calls].notes_path` to a file relative to the workspace. Without that setting, Roomia uses the first existing file among `NOTES.md`, `crates/NOTES.md`, and `AGENTS.md`. If no notes file is available, the pointer omits it. Use `"brief"` to append the board’s Now and Decisions sections, or `"none"` to skip notes. The default `reply_lines = 5` asks for a short reply with details in files. Set it to zero to omit that instruction. In a room with a vault the report suffix replaces this footer (see Room vault, The report).

## Call sessions and cost

Calls start a fresh session by default, and each job records its session. Use `--continue` or MCP `continue: true` for the agent’s latest session: the session of the call that finished last, or, for a call that logged no cost, the one whose session id was recorded last. Concurrent calls each keep their own session in their job record, and `sessions.json` and the interrupted-call marker are updated under a lock so no call drops another's entry. Pass a job ID or unique prefix to resume that job’s session with the same agent. Use `false` to force a fresh session. A resumed session gets a notice if its previous request was cancelled or timed out. `roomia open` uses the latest session in `sessions.json` for agents that support interactive sessions. For Claude and Codex, `open`, `open --run` and MCP `open_command` refuse because the agent can write to its session folder. Resume with `roomia call AGENT "..." --continue JOB`.

Set `session` to `"fresh"` or `"continue"`, `max_context` to a token count (default 120,000, zero disables the cap), and `on_max_context` to `"fresh_summary"` or `"compact"`. Put these under `[calls]` in `room.toml` or override them per agent in `routing.toml`. Above the cap, the default starts fresh with excerpts from the prior task and reply and a Git diff stat. Compact mode keeps the session on Codex and on Claude versions with `--autocompact` at 100,000 tokens or more. Other cases use a fresh summary and record the reason in `costs.log`.

A call may name a `preset` (`low`, `standard`, `high`; the table is `CALL_PRESETS` in `call_policy.rs`) that sets `max_context`, `reply_lines`, effort and the idle timeout over the room and agent settings; an explicit `--effort` or `--timeout` wins, an effort the agent does not take is left out, and the cost estimate tells presets apart by effort only.

`roomia cost --since 1d --by agent` groups usage by agent. The default groups by job across the full log. The table shows input, cached input, output, the first and last measured prompt sizes, and the number of measured requests. The TOTAL row adds usage and steps across the displayed period. Codex keeps reported cumulative totals in the log and counts their per-call difference. Failed calls contribute usage when the adapter can recover it. Cost and job scans skip corrupt records and warn once per record on stderr during a process. Missing context and step counts display as a dash.

## OpenCode

The v1 and v2 benchmarks, run on one free model (OpenCode/DeepSeek) only, suggest well-specified junior work can go to free models (`bench/RESULTS.md`); other free models are untested. Run `opencode run --standalone --format json [--session ID] [--model provider/model]` with the workspace as `PWD`. Join `text` events and sum `step_finish` tokens, counting reasoning as output. A `provider.free-limit` event records `limit_hit` and a cooldown from `retryAfterMs`. Other error events fail the call. An automatic call can try the next agent if OpenCode produced no reply, tool use, completed step or workspace changes.

During the cooldown, quota shows `limited until HH:MM` and routing skips OpenCode. Roomia samples input, output and reasoning totals with `opencode stats --json --days N` against the selected OpenCode installation. The first hit uses the available day-level stats as a seed. Later hits subtract the total seen at the previous hit, when free use stopped. Roomia keeps the last five positive allowance samples and displays current usage over their median as `~NN% (estimate)`. The estimate uses local totals, which can also include usage of other OpenCode models. After the likely next reset, inferred from observed reset spacing or the first cooldown, usage returns to unknown so a stale estimate cannot indefinitely exclude OpenCode.

An `insufficient balance` error makes the provider unavailable until the next local midnight and takes no capacity sample.

In the 2026-12-01 test, `opencode/deepseek-v4.1-flash-free` recalled a word across two ~5 s calls and logged cache reads.

Headless Linux calls default to `/usr/bin/bwrap` with working user namespaces. The host is read-only. Device, process and temp filesystems are private and network access stays on. The workspace, room and standard OpenCode data, cache, state and existing config directories are writable. Setup creates missing data, cache and state dirs and a default routing file for older rooms. It rejects symlinks in these paths. Custom XDG locations outside the mounts stay read-only. The role determines writable paths; room and routing configs, external approval state and existing protected paths are read-only. Under `[sandbox]` in `room.toml`, `home = "hide-secrets"` (the default) masks common credential paths and any extra paths listed in `hide`. Extra paths can be absolute, home-relative, or start with `~/`. The masked paths (`SECRET_PATHS`, and `extra_secret_paths` for folders moved with `XDG_*`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `COPILOT_HOME` or `ROOMIA_PRIMARY_*_DIR`) include every agent's own state: a call keeps only the folders its adapter declares writable (`local` declares OpenCode's), and a test command sees none, nor any registered account's (`account_dirs`). A room or workspace inside one of these folders, such as `~/.config/opencode`, is refused. `"private"` mounts an empty home and binds back the room, workspace, and OpenCode directories. It masks the same paths as `hide-secrets` wherever they would still show: outside the home, and inside what is bound back (#292). Use a separate project directory when HOME itself is the workspace. `"real"` keeps the ordinary home visible. The rest of the read-only host remains readable, and inherited environment variables and network access remain available.

Set `sandbox` in an agent routing table in a trusted room to `"off"`, `"best-effort"` (runs without the sandbox when its setup fails, but still refuses a layout that would leave a program folder writable, see #307 below) or `"required"` (the default). The native Claude, Codex and agy wrappers keep their own tool sandboxes and bind role-protected paths and Git metadata as needed. Codex gets a separate room as `--add-dir` only when the role sandbox mounts it writable (`Resolved::room_writable`): its own bubblewrap creates mount points such as `.aws` in every writable root, which fails on the read-only room of an isolated checkout (#79). The merge queue blocks a job whose diff only adds files in `.tmp*` folders or paths the room checkout ignores, with no other change. OpenCode also applies role tool rules and limits access to external directories through `OPENCODE_CONFIG_CONTENT`. `roomia open opencode` is interactive.

Linux bubblewrap sandboxes (`crates/roomia-core/src/platform/linux/`, #248) mark inherited descriptors `>= 3` close-on-exec in the child before exec via `roomia_platform::process::close_extra_fds_on_exec`, leaving only stdin, stdout, stderr, `bind_codex_login`'s pinned `O_PATH` `--ro-bind-fd` (which `bwrap` consumes during mount setup) and, for a call with the keyring, the proxy's socket (`--ro-bind-fd`) and `--sync-fd`. Every private `--tmpfs` mount repeats its own `--perms 0700` immediately before `--tmpfs` (or before `--size`).
In `sandbox_command`, `hidden_paths` canonicalizes `required` and `agent_dirs` and omits masks at or under provider `writable_dirs` on purpose; masks on ancestors of `writable_dirs` run before those `--bind` mounts so only the deliberate provider exception is bound inside the empty `tmpfs`.
All remaining hide mounts run last, after role draft, `deliverables` and read-only protection binds, so later binds cannot re-expose hidden paths beneath them.
`sandbox_root` hides the host's `/run` (`private_run`) before every other bind, because a read-only root does not stop a connection to a host Unix socket by path. A CLI that keeps its login in the desktop keyring reaches only the Secret Service, through a filtered bus proxy (`platform::keyring`). Copilot and agy fetch their own login there: roomia never reads it and never runs `secret-tool` (#322, guarded by `tests/no_credential_reads.rs`). Where there is a session bus, a missing `xdg-dbus-proxy` refuses agy calls; Copilot runs without the keyring, with a warning, since its token can come from `secret-tool` or a plain file. Not checked live: that the real Copilot CLI reads and refreshes its login with only the allowed calls. When the sandbox probe fails with the keyring mounts (a `bwrap` without `--ro-bind-fd`), `probe_mounts` probes again without them and the call runs sandboxed without the keyring, with a warning; only a failure without them counts as a sandbox setup failure. A `/var/run` that is a folder of its own, not a link to `/run`, is hidden as well, here and in a Codex review (`review_scratch`).
A session bus socket outside `/run` (named by `DBUS_SESSION_BUS_ADDRESS`, or `bus` in a custom `XDG_RUNTIME_DIR`) gets `/dev/null` mounted over it, after every other bind (`last_mounts`), in test sandboxes and, where it is visible, in a Codex review; the keyring proxy runs outside the sandbox and still reaches it. `valid_mount` refuses `/run`, `/run/user` and what is below it, also through `/var/run` or a link, since binding one brings the raw bus back; `best-effort` stops on this too. Other folders in `/run` stay allowed: desktops mount external disks under `/run/media`.
Limits: an abstract socket (`unix:abstract=`) has no path to mount over and belongs to the network namespace, so it stays reachable wherever the sandbox shares the host's network; a role without network and the test sandbox (`--unshare-net`) do not see it. Only the session bus is masked outside `/run`: other sockets in a custom `XDG_RUNTIME_DIR` stay reachable.
The user's git config can hold tokens, so `platform::git_config` (#292) reads `/etc/gitconfig`, `~/.gitconfig`, the XDG `git/config` and every file they include (inactive `includeIf` too) and, for each one with a secret that shows in the sandbox, mounts a copy without it over the real file, last of all mounts. The copies are memory files given to `bwrap` as `--ro-bind-data`, so every command started with those mounts needs `Copies::attach`. Roles without an unrestricted shell, the Codex review, test sandboxes and roomia's own OpenCode runs (no role) always get the copies. Other roles get them too when the Git gate (below) can add the secrets git needs to reach a remote; else they keep that file as it is, with a notice naming its keys. roomwrap can't show another file in a path's place: there the file is hidden whole for restricted roles, tests and roomia's own runs, and other roles only get the notice. A file inside a workspace the sandbox can write, such as a `~/.gitconfig` linked into a dotfiles repository, stays as it is on every platform and for every role, with the notice (`git_config::writable`): a cleaned copy would show there as a change and could be committed. `home = "real"` skips all of this, except in a Codex review.
Known limit: the cleaned copy is a mount over the file. If a covered file is replaced by a rename on the host while a job runs, which is how `git config` writes, Linux removes the mount inside the sandbox and the real file, secrets included, shows there until the job ends. The next job gets a new copy.
The Git gate (`platform::git_gate`, Linux only, #292) runs in the roomia process, outside the sandbox, on a random port of 127.0.0.1. The cleaned config sends git there: `url.<gate>.insteadOf` for the path of a scoped `http.<url>.extraHeader` or a `url.<base with a login>`, and `http.proxy` for an HTTP proxy with a password. The gate asks for a random login made for each job, which is only in the cleaned config (a memory file), so another user, process or sandbox that finds the port gets nothing. A role without network gets no gate. The gate stops when the pipe end that `bwrap` holds (`--sync-fd`, or inherited by the CLI when the keyring already uses that option) closes with the sandbox.
For a URL, only git's smart HTTP requests pass, a push only for a role that may push. The path is checked against the scope as git does, and `..` or encoded separators are refused. The request goes out through the host's `curl`, with the secret in options sent over a pipe; redirects are not followed but handed back to git, and an answer that isn't git's own content type is dropped, since an error page can repeat the request. For a proxy only `CONNECT` passes and the proxy's answer is not shown; one that doesn't answer within `PROXY_TIMEOUT` (5 minutes) is given up, while an open tunnel has no time limit.
Only URLs below a header's path go to the gate, so for the rest of the host git still asks a credential helper itself. The gate answers 403 where the server said 401, so a file is left as it was when a header other than `Authorization` meets a credential helper that may apply to its host. The same goes for a header whose own path ends in `.git`, or is a known remote's: `insteadOf` compares only the start, so a rewrite for one repository would catch others.
A file stays as it was before the gate, secret readable and with the notice, when it holds a network secret the gate can't add: an `http.extraHeader` for every host (the agent could name its own server), plain `http` URLs, host patterns or a scope with a user name, credential helpers, `core.sshCommand`, `remote.*.url`, SOCKS or HTTPS proxies, and proxies set to NTLM, Digest or Negotiate. No URL is served either when any config file, the workspace's `.git/config` included, sets Git LFS (some servers repeat the login in the LFS answer), an `http.*` key outside `PLAIN_HTTP_KEYS` (such as a certificate or a proxy), or a rewrite or header in another file that would mix with the gate's. Git compares `insteadOf` with a URL as written, so each `https://user@host` found in those files or in the workspace's `.git/config` gets a rewrite of its own, only below the paths a header is for (`named_urls`). The file stays as it was when such a remote can't be covered: it has a password or a token-like user name, is at the very path of a header, or the workspace's config has a rewrite for the host. libgit2 doesn't send the gate's login, so the sandbox gets `CARGO_NET_GIT_FETCH_WITH_CLI=true` when the gate serves URLs; if the user turned that setting off (the variable, or a cargo config above the workspace or in the home folder), it serves none. A cargo config inside the workspace doesn't count, since an agent can write it; the variable overrides it in the sandbox. An agent that can write the workspace's `.git/config` can still cause a file to stay as it was, with the usual notice. Known losses while the gate serves a host: a user name found in neither place (a new clone) misses the `insteadOf`, as does a new clone of a repository at the very path of a header without `.git`, a login for the host in `~/.netrc` is not used below a header's path, other libgit2 programs don't send the login, the old "dumb" HTTP protocol doesn't work, and through a gated proxy plain `http://` URLs don't either.
Agent calls and test commands are refused when a folder roomia runs programs from outside the sandbox (its own, the sandbox tool's, Git's, `programs::helper_dirs`, which adds `~/.local/bin` and the like to `programs::install_dirs`) would be writable inside, holds a writable folder, or could be made or relinked there (#307). `platform::program_folders` reads this from the final mount options (all but the keyring's read-only socket) for bwrap and roomwrap alike, so a later read-only or hiding mount over the folder is accepted. The writable `/` of a native workspace call outside a worktree is not counted: there the provider's own sandbox is what limits writes. The refusal is its own error (`program_folders::Refused`): `sandbox = "best-effort"` stops on it instead of running the call without the sandbox, also when another setup failure comes first and the writable workspace alone calls for the refusal (`refusal_or`). Every other setup failure still falls back. Test commands never fall back: without their sandbox they do not run. `sandbox = "off"` skips the check.

Headless configuration preserves permission objects and converts a string `permission` into a
wildcard rule before applying role restrictions. Other non-object permission values are replaced
with an empty object before the restrictions are applied.

## Copilot

Copilot bills AI credits by token (1 credit = US$ 0.01); the Free account measured 200 a month, Pro 1500, Pro+ 7000, Max 20000. `roomia quota` and routing read the live counter with `gh api copilot_internal/user` (undocumented, uses the gh login; roomia keeps only the plan and quota fields, `premium_interactions` when it has quota, else `chat`). The reading is cached in `$XDG_CACHE_HOME/roomia/copilot-quota.json` and refreshed at most every 5 minutes, even after a failed attempt. The counter lags about a minute, so calls made since the reading are added from the ledger and shown as an estimate. Plan comes from `access_type_sku`, the reset from `quota_reset_date`. An account with overage permitted shows 101%, 102%… from `overage_count`; without overage, an empty counter is `limited` until the reset.

Without gh or the endpoint, quota falls back to the ledger, `$XDG_STATE_HOME/roomia/copilot.jsonl`: one line per call with `time, session, model, premium_requests, nano_aiu, api_ms, exit_code, limit_hit`, taken from the CLI's `result` event (`totalNanoAiu`, else the last `session.usage_checkpoint`). The cap is `monthly_cap`, then the table for an explicit `plan`, then the credits used up to the last limit error of a past month, then 200 (Free). With `plan = "auto"` a month's sum past the cap raises it to the next plan allowance and the quota line says `looks like Pro: 1500 credits/month`. The result is labelled an estimate. A limit error (`exceeded … allowance`, out of credits) is written to the ledger, ends the call with a limit error that lets auto fall back, and marks copilot limited until the next reset even when `overage = true`.

```toml
[copilot]
# plan = "auto"       # auto, free, pro, pro+, max, business, enterprise, custom (local estimate only)
# monthly_cap = 200   # AI credits; overrides the plan table in the local estimate
# pace_credits = 9.6  # credits per day, about two big jobs
# overage = false     # true when you set a budget on GitHub: past 100% keeps counting
```

Pace is credits left divided by days left until the reset (at least one day). Above `pace_credits`, auto routing ranks copilot first for a large task (500 characters or six non-empty lines). At or below it, or for a small task, copilot ranks last, still available if nothing else is. The settings only change preference and display, not permissions. A failed call reports the CLI's last `Error:` line from stderr instead of `CLI exited with code N`. Every field name read from the CLI events and the `gh` response (`totalNanoAiu`, `totalApiDurationMs`, `quota_snapshots.*`) is parsed tolerantly and was not verified against a live run in tests.

## Program code in a CLI's state

`platform::installed_program_mounts`. Several CLIs keep code they run in the same folder as their writable state, and the user and roomia also run them outside the sandbox, so a sandboxed agent writing there would get its code run outside. The sandbox binds read-only, over the writable state: the code folders each CLI keeps there (`STATE_CODE`, by CLI, so a second account's folder or a moved one counts: Grok's `downloads`/`runtime`/`bin`/`bundled`/`versions`, `~/.cursor/extensions`, Devin's `cli/plugins_cache`, agy's `bin`/`builtin`/`plugin_cli_shims`, Copilot's `pkg`/`installed-plugins`, Claude's `local`/`plugins`, OpenCode's `bin`/`node_modules`/`packages` and config `plugin`/`plugins`/`tool`/`tools`); the folder right below a writable folder holding any PATH folder (made empty when missing, also below a link); and the one holding any file on the way from the CLI's name to the file that runs. Devin keeps its program (`cli/_versions/current/bin/devin`) and state it writes (`cli/logs`) in the same `cli` folder, and with `cli` read-only every call failed at start (#341): for a folder in `STATE_MIXED` only the entry one level further down (`cli/_versions`) is read-only, and the folder gets a writable mount of its own, since a mount point can't be renamed and a plain folder could be moved away with the program in it. roomwrap has no mount points, so there the whole `cli` is read-only, wherever Devin is installed, and Devin is expected to fail at start if it keeps its state there. `cli/plugins_cache` also holds a `store.lock`; whether Devin starts without being able to write it was not checked. Copilot's `pkg`, Devin's `cli/plugins_cache` and all of OpenCode's are made empty by their adapters, since those CLIs load them once present; an OpenCode account's state is its four XDG folders below the account folder, not the whole folder. A writable folder in PATH is refused, and so is a link on the way to a program; a link that is one of the code folders (`~/.claude/plugins` under stow and the like) is protected as below. Any failure here is `Refused`, never run unsandboxed in best-effort mode, since the agent may have caused it. Claude's `shell-snapshots`, `session-env`, `jobs`, `daemon` and `ide` are its own per run on Linux (an empty tmpfs) and denied on Windows and macOS (roomwrap can't give an empty folder): a running Claude session sources its shell snapshot before each Bash command, its background service starts the jobs listed there, and `ide` holds the editor's local-server token. Whether Claude's Bash tool still works with the snapshot folder denied was not checked on Windows or macOS. Skipped for a native provider over a writable root (Linux `native_workspace`), where the provider's own sandbox applies. What this costs: installs into those folders fail inside the sandbox (OpenCode's packages for a provider not used before, its ripgrep or language-server downloads, plugin updates, self-updates); run the CLI once outside to install them. Not covered: a listed code folder that is missing and not made by the adapter (Grok's, Claude's `local`/`plugins`, agy's), which the agent can make and fill before a later run binds it; config files that make the CLI run commands (hooks, MCP servers, `daemon.json`: the `~/.claude`/`~/.codex` lockdown); what the CLI's model remembers (memory folders); and a background service of the CLI listening on a socket in its state (Grok's), which a sandboxed call can reach.

## Linked CLI configuration

`platform/links.rs` (#383, #388). Dotfile managers link CLI configuration. On Linux a link is accepted for the Claude and Codex inputs (`cli_inputs`), the `STATE_CODE` folders, `~/.claude.json` and the config folders of OpenCode, Cursor and Devin (`~/.config/...` or `XDG_CONFIG_HOME`) when its target is a file (one hard link) or folder the user owns, outside every writable mount, the workspace, the room, the project and roomia's state, and not around or in a hidden path (an `.md` file may be shared from another CLI's folder). The target is bound with `--ro-bind-fd`. The link itself often sits in a writable folder, and bubblewrap can't mount over a link, so before bubblewrap runs, `Pins` unshares a user and mount namespace, mounts each link on itself (`open_tree` without following, `move_mount`), self-binds the folders above links and targets (a mount point can't be renamed; needed for the writable root of a native provider) and checks link text and target inode again. Bubblewrap copies these mounts and nothing inside can undo them. This needs Linux 5.12 and unprivileged user namespaces; without them, without bubblewrap, and on roomwrap (Windows, macOS) every link is refused, never run unsandboxed. State, data and cache folders (`~/.cursor`, `~/.grok`, `~/.copilot`, `~/.local/share/devin`, OpenCode's data, cache and state) must be real, since the agent writes them; `~/.claude` and `~/.codex` as links are followed as before. The call preflight (check `cli_config`, only when there is a link) and `roomia doctor` report it through `platform::linked_cli_config`, which only reads; the sandbox checks again at launch. A linked config folder is read-only for the agent, unlike a real one; whether OpenCode, Cursor and Devin start with it that way was not checked.

## Cursor

`adapters/cursor.rs`, v1: headless calls only (no `lead`, no `open`, no effort; the quota reader is `quota/cursor.rs`, below). The CLI is `agent` (also `cursor-agent`). A call runs `agent -p --trust --output-format json [--mode ask | --force] [--model ID] [--resume ID] [args] PROMPT` in the call's workdir, so `--trust` covers only that folder (the job's checkout for a writing job). Writing roles add `--force` (without it print mode only proposes edits); a read-only call (`--read-only`, kind `review`, or a role with read-only scope) adds `--mode ask` and runs in roomia's bubblewrap sandbox like Copilot (`native: false`), which mounts the workspace and room read-only. That mount is what stops writes: `tests/mcp.rs` runs a fake `agent` that tries to write in its workdir and the write is refused. `--mode ask` alone was not checked against the real CLI here (running `agent` needed an approval this session did not have), and no CLI `--sandbox` flag is passed because its values were not verified. Intern and junior are refused: the CLI has no headless switch to turn its shell off. The CLI is now Grok Build (`agent` is `~/.grok/bin/agent-host`) and writes folder trust, sessions and its background-service socket under `~/.grok`; with the home read-only a call failed with "Couldn't save folder trust ... Read-only file system" (#253). The sandbox mounts `~/.cursor` (created), `~/.grok` (created) and `~/.config/cursor` (when present) writable for the call; all three are in `SECRET_PATHS`, so other agents' sandboxes hide them. Which `~/.grok` subfolders the CLI needs was not checked, so the folder is writable, login file included, except its program folders (`downloads`, where `agent` ends up through `bin/agent-host`, `runtime`, `bin`, `bundled`, `versions`), which the sandbox binds read-only: see "Program code in a CLI's state" above. `agent-host` is left writable: it holds the background service's socket lock and settings and no program, and with it read-only a call failed with "failed to prepare the directories or socket path for Grok's background service: Read-only file system" (#341; a real call with it writable was not tried yet). The Free plan refuses model `auto`; the card says to pick an id from `agent --list-models`. The default stays `auto`. `CURSOR_API_KEY` is removed from the child environment; roomia never reads the login.

The reply is the `{"type":"result",...}` object (whole stdout or its last JSON line). `is_error: true` or a subtype other than `success` fails the call with `Cursor reported an error: MESSAGE` and still logs the tokens. Usage: input = `inputTokens` + `cacheReadTokens` + `cacheWriteTokens` (assumed exclusive of cache, as Cursor's dashboard lists them apart), cached = `cacheReadTokens`, output = `outputTokens` (which already holds `reasoningTokens`: 27 output for a 26-token reasoning "pong"). Job progress reads the same `result` field as Claude's.

Models: explicit, else the CLI default `auto` (no flag sent). `Choices` checks the id against `agent --list-models` (`id - Label` lines), cached in `$XDG_CACHE_HOME/roomia/cursor-models.json` for a day, keeping a stale list when a refresh fails; `--allow-unknown-model` lets a missing id through. Quota: until a reading exists, one `Usage` window with an unknown reading and no plan, so routing treats it as paid with no reading (last on a weight tie); default weight 1, default role junior (the CLI needs a shell, so every call asks for approval until `role` is raised to senior in routing.toml). `Instance::installed_in` checks that `agent` is on PATH and excludes accounts when `agent status` reports a logout. The status result is cached per account for 60 seconds. The same check informs setup and the profile checks before `init`, `mcp`, `lead` and `worker`, which suggest `agent login` on logout. The free plan's limits are unknown. Not verified live: `--resume` with the result's `session_id`, the sandboxed CLI finding its login (if the login lives in a keyring outside the mounts, a call fails with the CLI's own message), and `--list-models` output beyond the lines quoted above.

Quota (`quota/cursor.rs`, shared cache code in `quota/cli_usage.rs`): `agent usage` makes no model call and prints `Plan: Free`, `Usage: 0%` and `Next reset: December 13, 20:47` (`tests/fixtures/cursor-usage.txt`). Reading is cache-only (`$XDG_CACHE_HOME/roomia/cursor-quota.json`); `roomia quota` and MCP `quota` run the CLI when the reading is older than 10 minutes or its window has reset, `roomia quota --refresh --force` always. A failed or unparsable read is saved with its error, shown as `Cursor quota unknown: ...`, and not tried again for 10 minutes (forced refreshes ignore that). The window is named `Usage`, the plan is the printed one, and the reset has no year or zone, so it is read as local time and the next such moment.

Settled: `Usage: N%` is what is USED, reversing the 2026-12-13 guess that it was what was LEFT (that guess came from a refused call on an account whose login had just been lost). Measured 2026-12-17: after the monthly reset `agent usage` printed `Usage: 2%`, and one small call later it printed `Usage: 3%`, so a small call raised the number and it counts use. The whole choice stays one constant, `USAGE_IS_REMAINING` in `quota/cursor.rs`, now `false`. The Free plan accepts only the model `grok-4.7-medium`. Whether `agent usage` works from any folder, and its exact output on other plans, is unchecked (running `agent` needed an approval this session did not have).

## Devin

`adapters/devin.rs`, v1: headless calls and `LEAD_SESSIONS` for `roomia lead devin` (no `open`, no effort; the quota reader is `quota/devin.rs`, below). `roomia lead devin` (`providers/devin/lead.rs`) passes `--process-model in-process`, leaves permission mode to the user's settings, and relies on `devin mcp add` rather than editing the user's config. A Devin leader waits for mail with the blocking `awaitmail` (or `roomia mail await` in the foreground), because a background shell finishing does not start a new turn in Devin. The CLI is `devin`. A call runs `devin -p PROMPT --respect-workspace-trust false --permission-mode dangerous --process-model in-process --export FILE [--model ID] [--resume ID] [args]` in the call's workdir (`-p` takes the prompt as its value, so it goes first and a leading space keeps a `-` prompt from parsing as a flag). `--process-model in-process` keeps the agent loop inside roomia's bubblewrap sandbox: the default daemon mode would run the tools in the shared background daemon outside it. Every call uses `--permission-mode dangerous`: Devin cannot turn its shell off and `dangerous` approves every tool, so `check_sandbox` in `adapters/devin.rs` refuses the call unless the sandbox is required and the sandbox home is hide-secrets or private (`SandboxMode::Required`, `SandboxHome::HideSecrets` or `SandboxHome::Private`), and `dangerous` never runs outside that enforced sandbox. Read-only calls (`--read-only`, kind `review`, or a read-only role scope) rely on the same sandbox, which mounts the workspace read-only. `DEVIN_SANDBOX` is removed from the child environment: the CLI rejects a non-boolean value before flags apply, and roomia does its own sandboxing.

The reply is stdout's plain text (verified: exactly the reply plus a trailing newline; warnings go to stderr). The session id and token usage come from the `--export` ATIF file the CLI writes after the turn: `session_id` and `final_metrics` (`total_prompt_tokens` -> input, `total_cached_tokens` -> cached, `total_completion_tokens` -> output; whether prompt already includes cached is unverified). The export path is a unique file in `~/.local/share/devin`, which `state_dirs` mounts writable for the sandboxed call (along with `~/.config/devin` when present); both are in `SECRET_PATHS`. A call whose parse fails is checked for quota phrases ("quota exhausted", "usage limit", "usage paused", "rate limit", "resource_exhausted", "too many requests") and fails as `devin::QuotaRefused`, wired like `opencode::FreeLimit` so the job is a limit hit and auto routing skips to the next agent. A call whose parse succeeds is still checked for the CLI's own `Error:` line holding a quota phrase (the live wording from issue #229: `Error: Agent error: Your daily usage quota has been exhausted.`), because a read-only run can print progress, write an export and exit zero before it stops at the limit; that run ends `limit_hit` too, while a normal reply that only names quotas stays a reply. The exact wording of the free plan's own limit is still unobserved.

Models: explicit, else the CLI default (no flag sent). `Choices` checks the id against `devin models` (family slugs in `Name (slug)` headers, `aliases:` lists and member UIDs on indented lines), cached in `$XDG_CACHE_HOME/roomia/devin-models.json` for a day, keeping a stale list when a refresh fails; `--allow-unknown-model` lets a missing id through. Quota: until a reading exists, one `Usage` window with an unknown reading and no plan, so routing treats it as paid with no reading (last on a weight tie); default weight 1, default role junior (the CLI needs a shell, so every call asks for approval until `role` is raised to senior in routing.toml). `Instance::installed_in` checks that `devin` is on PATH and excludes accounts when `devin auth status` reports a logout. The status result is cached per account for 60 seconds. The same check informs setup and the profile checks before `init`, `mcp`, `lead` and `worker`, which suggest `devin auth login` on logout. The free plan's limits are unknown.

Not verified live: `--resume` with the export's `session_id` (sessions are per-directory; a job worktree may not see the session), the sandboxed CLI finding its login (credentials live in the mounted `~/.local/share/devin`, untested under bwrap), `--verbosity` effects on stdout, and the exact quota-error text. `devin list` failed in the probe environment, so it is not used.

Quota (`quota/devin.rs`, shared cache code in `quota/cli_usage.rs`): `devin -p -- "/usage"` fails with "Unknown command"; `/usage` exists only in the interactive screen. So the reader starts `devin --process-model in-process` on a pseudo-terminal (40x120) in `$XDG_CACHE_HOME/roomia/devin-quota-cwd`, never in a workspace, because devin loads project configuration (such as `.devin/mcp_config.json` MCP commands) from the folder it starts in. That folder is checked before each run (a real folder, not a link, mode 0700). Nothing is deleted: a non-empty folder is renamed to `devin-quota-cwd-old-<id>` beside it and a new one is made. Earlier versions found that devin refuses an untrusted folder such as `/tmp`, so it may ask about trust there: a screen that mentions trust gets no input and the read fails with the folder path, and the user can run `devin` there to decide. It types `/usage` once the prompt shows (or after 2 s of silence or 8 s, but only after something is on screen), reads until the `Daily` and `Weekly` lines both parse (20 s limit), then kills the process group and reaps it. ANSI escapes and box characters are stripped first; the last complete `Daily`/`Weekly` line wins on a redrawn screen. Each window is `N% used · resets in 3h 48m`, with the reset counted from the read time; a screen without both lines is an error (`Devin /usage screen not recognised`), never a number. The pty is `nix::pty::openpty` (nix is already a dependency, only its `term` feature was added): `portable-pty` would be a new crate in core for one `openpty`, and `script -qc` cannot set the terminal size. `/usage` is free, but starting devin takes seconds, so `roomia quota` reads it at most every 5 minutes and `--refresh --force` always; the cache is `devin-quota.json`, failures behave as for Cursor. `tests/fixtures/devin-usage.txt` is the screen text from a real session with escape sequences added by hand; the pty code is tested against a fake program, never the real `devin`.

Not verified against a real devin: that it starts with `--process-model in-process` on a pseudo-terminal, that `/usage` is accepted when typed then Enter a moment later (the text and the Enter are written apart so a full-screen UI does not take them as a paste), and that no background devin is left (the flag is what should prevent a daemon; the group kill covers the rest). devin was not installed where this was written.

## Local and backlog

`roomia call local` uses OpenCode's sandbox, model `local/local` and a separate `local` session. The helper command (`llm-local`, overridden by `ROOMIA_LOCAL_CTL` or `Config::local_ctl`) is optional. When it is found (a path, or a name on `PATH`), it decides as before: roomia checks `llm-local ok` and the server before running `llm-local start` if unhealthy, and the helper manages the server between calls. During calls the adapter checks the gate about once per second. If it closes, the adapter kills the OpenCode process group and asks the helper to stop the server. Routing skips local when gated and gives it unlimited headroom with routing weight 2 (OpenCode is 3).

Without the helper, roomia decides itself from two keys in the `[local]` table of `routing.toml`. `url` (no default) is the base URL of an OpenAI-compatible server (`http://host[:port][/path]`, a trailing `/v1` is dropped; `GET /v1/models` must answer 200). Without it, roomia probes with a 1 s timeout each, in order, LM Studio on `127.0.0.1:1234` (`GET /v1/models`), then llama.cpp `llama-server` on `127.0.0.1:8080` and `127.0.0.1:8085` (`GET /health`), and uses the first that answers (`adapters::local::find_server`). The helper path uses the same server for its health check. `power` is `battery_pauses` (default: the local agent is unavailable while `power::current()` reads battery from `/sys/class/power_supply`) or `always`. Non-Linux systems read `Unknown`, which counts as mains. Local is available when `adapters::local::LocalSetup` (`Local::setup`, or the free `local::setup(room)`) is `ready()`: three separate checks, each with a short line, (a) a server answers (kind and URL, or `no local server found (tried LM Studio on :1234, llama.cpp on :8080 and :8085)` / `no local server answers at URL`), (b) `opencode::models_for_local` lists an id starting with `local/` (else ``OpenCode has no `local` provider; see docs/local-models.md``, or a line saying OpenCode is not installed or `opencode models` failed), (c) the power rule passes (else `on battery`). All three are always computed; the status reason is the first failing line in that order. `models_for_local` shares the `opencode-models.json` cache with `opencode::models` but re-reads a list without a `local/` id after 5 minutes instead of a day. `LocalStatus.setup` and `LocalView.setup` carry the checks (`None` when the helper decides); the app's local row shows `Not available: <first failing line>` from it, and falls back to `local_reasons` on the helper's words. The model roomia runs is the first one marked direct for the account `local` in `model_permissions`, else `local/local` (`Settings::local_model`); a `model` key in routing.toml is ignored. User-facing setup steps are in docs/local-models.md; roomia never writes OpenCode's config. Without the helper, roomia never starts or stops a server, and an active call rechecks only power. The lid and GPU temperature rules exist only in the helper.

```sh
roomia backlog add "Review completed deliverables" --repeat
roomia backlog add "Format the board" --agent auto --verify 'test -s board.md'
roomia worker --max-hours 4
```

`roomia worker login ACCOUNT`, `roomia worker logins` and `roomia worker reset ROLE` are about
something else: the login folder that called Claude and Codex agents use and the instructions of each
role (#384). They work on every platform. See
[worker-folders](../docs/modules/worker-folders.md).

The worker holds an exclusive room lock and processes approved regular `backlog/*.md` files by ascending filename. Put `agent:`, `verify:` and `repeat:` headers before a blank line. No headers defaults to local. `backlog add` timestamps names and records the filename and SHA-256 hash under `$XDG_STATE_HOME/roomia/approved/` (default `~/.local/state/roomia/approved/`). `backlog list` marks hand-added or changed files as pending approval. Keep the approval directory outside both the room and the workspace. The worker logs pending versions once and skips them. `backlog approve <file|all>` displays the verify commands before recording approvals. The worker skips verification in untrusted workspaces, including for approved task files. Repeats get a fresh timestamp, keep their approval when unchanged, and use a stable log.

Tasks for writing agents run in their own checkout like other calls. A task whose merge does not
land (conflict, failed tests, parked) is marked failed with the merge reason, and `verify:` runs
only after the job has landed. Approved verification commands run in the workspace under an exclusive workspace lock. They use `/bin/sh` under the worker's permissions and have a ten-minute timeout. Success requires agent success and any verification to exit zero. Keep the last 40 combined output lines. Each run writes a dated minutes summary and the same summary to stderr.

Empty queues and local power waits recheck every 60 s. `--once` runs at most one task, exits when no approved tasks are queued and waits if the next task needs local power. `--max-hours` limits new starts. On Linux, SIGINT and SIGTERM let the current task finish and record its outcome before exit. Agent and verification timeouts kill the process group.

A job is parked instead of queued for landing only when `vault::session::declared_unfinished` finds a declaration in the final reply: a `Left:` text that says in words the work is not done (for example "unfinished", "incomplete", "not done", "could not finish"), unless the text starts with "nothing", "none", "n/a" or "no", or a line starting with `Blocked:`. A plain `Left:` section is only a note, and an empty `Done:` is no signal either (issue 258). `merge_queue::park_unfinished` records a parked outcome "unfinished: <text>" and the job ends blocked with its checkout kept; `roomia merge retry` lands it after review. A reply with no recognizable shape counts as finished.

## Translations

`crates/roomia-i18n` keeps roomia's interface text in English where it is shown: `t(key, english)` returns `english` unless a language was selected for the process and its file has `key`. A language is one flat TOML file of `"key" = "text"` pairs under `lang/`, embedded with `include_str!`; adding one is a new file plus one line in `LANGUAGES`. `select(code)` sets the language once per process and falls back to English for an unknown code. `key_report(code, used)` lists the keys a language file is missing and the extra keys it carries. Sample Settings labels live in `lang/pt-BR.toml`. `catalog` scans `app/roomia-app/src`, `leader_usage.rs`, `room_data.rs` and `updates.rs` directly; `cargo test -p roomia-i18n` fails on conflicting English texts, empty or non-string translations and mismatched placeholders, and only warns on stale keys, so ordinary changes do not regenerate any English catalog file. Before a release, `cargo run -p roomia-i18n --example catalog -- --strict site/translations/en.toml` fails on stale keys and refreshes the published English template.

## Settings window

The window has seven top tabs, each with sub-tabs (`Tab` and `SubTab` in `app/roomia-app/src/state/settings_view/tabs.rs`). Every tab ends in an Advanced sub-tab with the options only a few people change (`Row::advanced`, and `profile::fields::is_advanced` for `room.toml`). Each is listed whether or not its file has the key; Reset removes the key. The window remembers the last sub-tab open in each tab while it stays open. What each sub-tab edits:

- General: App and rooms edits `settings.json` and lists the hidden rooms. Notifications and terminal holds the common `statusline.*` and `on_finish.*` rows. Advanced holds the other `settings.json` rows.
- Room: This room edits `room.toml`. Agent routing edits `routing.toml`. Profile file holds the room's profile bar (the profile, Reset all and Save as profile). Advanced holds the other `room.toml` rows. Neither shows the status line and finish notice keys that General shows (`RoomPage::shown_rows`); `room.toml` still overrides them.
- Agents: Models is the Models and efforts page (below) and edits `settings.json`. Display names edits `names.json`. Advanced holds each agent's other `routing.toml` rows, its `chairs`, `statusline.default_models` and `approvals.accounts` rows of `settings.json`. Signed-in accounts are not listed here: the Accounts button opens Sign in.
- Appearance: Theme has the theme file row and the other common rows of the theme file; Advanced has the rest.
- Performance: Hardware holds the Graphics card row (`settings.json`) and edits `hardware.toml`; Advanced holds the other `hardware.toml` rows.
- Misc: Budgets edits `budgets.toml`. Trusted folders follows. Advanced holds the debug switches of the theme file.
- About: About, and Advanced with `roomia_binary`.

Not there yet: there is no Usage tab (Budgets sits under Misc, though the code comments call it Usage).

Choosers. A text setting roomia can fill (room at start, default profile, leader account, the resolver, reviewer, wiki and note agents and their models) is a dropdown with "Other..." (`chooser` in `state/settings_view/choosers.rs`, filled by `Known::read`). An unset value shows an entry naming its default, and picking it removes the key. Agent routing has no default effort row (#373), and of the role keys only `role`: saving it removes `default_role`, `max_role`, `lock_role` and `roles` from that agent.

Models and efforts (`state/settings_models.rs`, `views/settings_models.rs`). Each registered account gets an expandable block, in alphabetical order, listing every known model and every supported effort. Each model and each effort carries a mark: Blocked, Ask or Direct, saved under `model_permissions` in `settings.json`. A row with no saved mark shows the built-in starting mark (`builtin_model_mark`, see Routing above) with a tip saying it is not set in `settings.json`. A model or effort that is saved in the marks but missing from the current catalog stays listed as Unavailable and can still be edited. The catalog is read in the background when the app starts, at most once an hour (`CATALOG_REFRESH_INTERVAL`), with one refresh running at a time. A failed or empty refresh keeps the last good list for that account, and the page shows how old the list is or the last error.

Roles. In Room > Agent routing each agent has a dropdown named "Highest role without approval". A call asking for a higher role waits for the user's approval in the app or with `roomia approvals` in their own terminal. Below it the page lists the three roles with fixed descriptions (Intern, Junior, Senior), taken from the core's role limits: what the role may edit, whether it has a shell, the time limit, the top effort and the token warning and hard cap. Intern is `Role::Viewer`, Junior `Contributor` and Senior `Operator`. When a senior role would run without a required sandbox, the edit is held and a modal asks first: turn the sandbox on and continue, continue without it, or cancel. Continuing without it asks a second time. The same confirmation exists on the command line: `roomia sandbox status` lists the agents whose senior role can run without a required sandbox and says for each whether it is confirmed, and `roomia sandbox confirm AGENT` prints a notice and asks (`--yes` skips the question, not the notice). It is refused when `ROOMIA_ROLE`, `ROOMIA_JOB` or the leader environment variables are set, so only the user can confirm, and for an agent that does not need it or in an untrusted room. The app also checks the room files once per change for a senior agent without a sandbox and without a confirmation.

Budgets (`state/settings_budgets.rs`). The sub-tab has one row per account and period, 5 h and weekly; an adapter without a window, such as agy without the 5 h one, has no row for it. Each row says where its effective value comes from: `budgets.toml`, this room's `[limits]` with or without an expiry, `routing.toml`, the built-in default (no budget), or "ignored: untrusted room" when `room.toml` has an override the reader skips. The cap and the ask level are saved together as one pair through `BudgetsFile::set_window`, after the pair is checked, so a refused pair leaves the file as it was. A value must be a whole number. A heading lists the keys in the file that the budget reader ignores.

New defaults in `settings.json`: `close.cancel_wait_s` 35, `garden.max_parallel` 1, `posture.remind_minutes` 0 (the reminder repeats only when the stance changes), `statusline.icons` `"text"`, `on_finish.channel` true, `poll.files_ms` 2000 and `poll.memory_ms` 5000. `quota.near_cap_points` has no effect: the quota bars use fixed 50, 80 and 95 percent.

## Chair chat

Clicking a chair tile opens that job's chat in the centre panel, over the tab it came from. The back arrow in the chat header and Esc close it and return to that tab; Esc first closes an open dropdown or modal. While the job is working the chat ends in a thinking marker with three dots (only the newest marker moves, and only while motion is on). Hovering a chair tile shows a balloon with the last three messages, the model, the effort and the role. The header has Stop job and a Hide content switch; the switch is shared by the open chat and every balloon for the session. In the Jobs tab a job's actions include Open chat. Colours, sizes and the dot speed come from the `[chat]` section of the theme, described in docs/themes.md. The files are `state/chat.rs`, `state/job_read/chat_tail.rs`, `views/chat.rs`, `views/widgets/chat.rs` and `views/center/chat_preview.rs`.

## Settings controls

`app/roomia-app/src/state/settings_controls.rs` maps setting value types to typed controls (switch, dropdown with an Other text entry, checkboxes, ordered list, number with unit, and plain text as a last resort) and preserves unknown saved values without dropping them. `app/roomia-app/src/views/settings_controls.rs` provides stateless GPUI drawing helpers and keyboard handling for those controls plus collapsible group headers. Neither module is wired into the settings window yet.

## GPU choice at start-up

`render.gpu` (`integrated`, `discrete` or `auto`) is applied by `gpu::prepare` in app/roomia-app/src/main.rs before GPUI starts. When the effective choice is discrete and a discrete card was picked, `prepare` runs a probe: the app starts itself as `roomia-app --gpu-probe`, a hidden flag that opens one invisible window and prints `GPU_PROBE=<device name>` (or `none`). The child prints the line, flushes stdout and ends with `std::process::exit(0)` from the window-creation callback (`cx.quit()` did not end it). The probe passes when the child exits with success within 8 seconds (a suspended discrete card took 2.6 s to wake on the first start, 0.6 s after) and the adapter it names belongs to the vendor of the card that was asked for (`adapter_matches`: 0x10de needs `nvidia`, 0x8086 needs `intel`, 0x1002 needs `amd` or `radeon`, case-insensitive; any other vendor accepts any name), so a GPUI fallback to another card counts as a failure. If it fails, answers with the wrong vendor (reason `asked NVIDIA, got Intel(R) Graphics (RPL-P)`), times out or cannot start, the app prints one line, `render.gpu=<requested>: discrete probe failed (<reason>), falling back to integrated`, removes the variables it set (the ones the user set stay) and prepares the integrated card instead. The `GPU=` start-up line then ends with `probe failed`. The child never probes again, writes no settings and does not touch the room. The result is not cached, so every start probes again.

## Wake watcher core

`crates/roomia-core/src/wake.rs` (#301) is the session-bound wake watcher core, free of UI types and client commands. A `Registration` records the room path, mailbox recipient (`leader`), program, exact provider `session_id` (`Option<String>`, never resolved to the newest session on disk), monotonic launch `generation` (`u64`), opaque adapter `endpoint`, `WakeClass`, and for Codex the `codex_home` the leader was started with (absent in files written before the field existed, which still load). `Registry` persists registrations atomically under `<room state>/wake/registry.json`, reloads on demand, revokes by launch generation, and rejects any registration whose generation is older than the stored one or already revoked. `DeliveryRecord` is keyed by `(room, recipient, program, session_id, watermark)` with a deterministic SHA-256 `delivery_id`, states `Pending`, `Accepted`, `Consumed` and `Failed`, attempt count and `last_error`, persisted to `<room state>/wake/deliveries.json` before dispatch. `plan` is pure: it skips revoked registrations, non-`Persistent` classes, and Claude Code (`claude`, owned by `roomia mcp --claude-channel`), marks records at or below `watermark.acknowledged` as `Consumed`, coalesces pending deliveries per registration to the highest unread watermark, holds newer unread watermarks `Pending` while an older delivery is in flight until the older one is consumed, and bounds unacknowledged or failed retries to 3 (`5`, `30` and `120` s backoff) before marking `Failed` with a visible reason. `Watcher::tick` runs `plan`, persists pending records, and dispatches the fixed one-line `WAKE_TEXT` (never mail content) through `Transport::deliver`, handling `Transient`, `Ambiguous` and `Permanent` failures. An attempt is dated when `deliver` returns, not when the tick started.

An `Accepted` delivery is re-sent only where that costs nothing. `wake::accepted_is_final` names the programs where each accepted notice starts a turn of its own (`codex`: notices queued mid-turn all run later, one paid turn each), and `plan` never sends an accepted delivery of those again. Unacknowledged, it becomes `Failed` after `ACCEPTED_ONCE_WAIT_SECONDS` (30 min), which only stops it from holding back the wake for newer mail. OpenCode replays the same message id without a second turn, so it keeps the 5, 30 and 120 s retries, waits the same 30 min after the last one, and a later `Transient` or `Ambiguous` replay does not undo the acceptance. An `Ambiguous` Codex delivery may already be queued, so it is never re-sent either and holds newer mail for the same 30 min. `Transient` outcomes are retried for every program.

A `Failed` delivery is final for its launch. When the same session is launched again (a newer generation) with the mail still unread, `plan` starts it over with a full retry budget, but only if no attempt was accepted or ambiguous (`DeliveryRecord.maybe_sent`; `DeliveryRecord.generation` holds the launch last tried). Records written before these fields existed are never started over. `Watcher::failure` returns the leader's newest delivery when it is `Failed` and its mail is still unread, for the app to show.

`Watcher::held_by_listener` holds every wake while the leader listens for mail (`leader_mail::listening`) and for `LISTENING_GRACE_SECONDS` (30 s) after it was last seen listening: the listener drops its lock as soon as mail arrives, before the leader has read it. The host therefore calls it on every poll, also without unread mail. The delivery is still recorded as `Pending` meanwhile.

The app's idle-leader notice (#159, `state::leader_status::IdleMail`) shows a pill on the leader pane when the mail gates calls, no `awaitmail` waiter holds `listening.lock`, and the pane's PTY has printed nothing (`Session::reads` unchanged) for `leader.idle_mail_s` (default 60, 0 off). The app cannot see turns or open tool calls; quiet output stands for an ended turn, since a working CLI keeps drawing. A permission prompt is quiet too, so it also raises the notice.

The command-line transports run their client through `wake::run_bounded`: its own process group (`roomia_platform::process::spawn_group`), whole group killed at the timeout, and at most 1 s to reap the child and 1 s more for the pipe readers, so a grandchild holding stdout cannot block the tick. A client that exits by itself leaves its group alone (it may have started its own background service) and is judged by what it wrote until then.

## Codex wake adapter

`crates/roomia-core/src/wake_codex.rs` (#302) is the first client adapter for the wake watcher core: `CodexTransport` implements `wake::Transport` for `Registration`s whose `program` is `"codex"`. It refuses any other program and any registration without a `session_id` as `Error::Permanent`, then runs `codex queue --resume --thread <uuid> --message <text>` through `std::process::Command` with each value as a separate argv element and no shell. `--resume` is mandatory: measured on codex 0.177, without it the message is only queued and no turn runs, while a pending queued message survives a daemon restart and runs once on the next `--resume`, in order, isolated per thread uuid. The binary path is the `program` field (default `"codex"`) and the wall-clock limit is the `timeout` field (default 20 s), so tests point both at fakes.

A thread exists only in the `CODEX_HOME` it was started in, so delivery sets it as `roomia lead` does (`lead::base`): `Registration.codex_home`, else `ROOMIA_PRIMARY_CODEX_DIR`, else unset, with the inherited `accounts::AUTH_VARS` removed. `wake_codex::codex_home` finds the value at registration: from the running CLI's own environment (checked against its `ROOMIA_LEADER_RUN`), or where that cannot be read, from the account by the rule `roomia lead` uses. `sessions_dir` takes the same home, so the thread is looked up where the wake will be sent.

`find_thread` never binds a leader to a job's thread. It takes only rollouts whose `session_meta` is marked interactive (not `source` `exec` or `mcp`, not a subagent object, not an `originator` with `exec`; with neither field the rollout proves nothing) and drops the ids in `jobs::session_ids` (the room's job records and `sessions.json`). If several rollouts remain it binds none. A leader resumed from Codex's own list (`leaders::Record.picked`, `roomia lead codex --resume` without an id) runs a thread older than its launch, so it is never looked up and stays `wake pending`. The marker values were not checked against a real codex 0.177 rollout.

Error mapping: exit 0 with `Queued message` on stdout is `Ok(Accepted)`; the pre-send refusals are `Error::Permanent`; a spawn failure (binary missing) is `Error::Transient`, since nothing was sent; a non-zero exit is `Error::Transient` carrying the first non-empty stderr line (stdout as fallback), unless stdout already says `Queued message`; that case, a timeout that kills the child's process group, a child whose state cannot be read, or a zero exit without the queue confirmation, is `Error::Ambiguous` because the message may already be queued. The wait is `wake::run_bounded`: `try_wait` in a poll loop with helper threads draining stdout and stderr, so a chatty child cannot fill a pipe. The message text is never logged or printed; reasons carry only the child's own first line.

## OpenCode wake adapter

`crates/roomia-core/src/wake_opencode.rs` (#303) is the OpenCode client adapter for the wake watcher core: `OpenCodeTransport` implements `wake::Transport` for `Registration`s whose `program` is `"opencode"`. It refuses other programs, registrations without a `session_id` (the exact `ses_...` id, never the newest session), and endpoints that are not plain-http loopback URLs (host `127.0.0.1` or `localhost` exactly after `http://`, followed by nothing but an optional numeric port, no userinfo, no `https`) as `Error::Permanent`. Delivery shells out to curl (the `program` field, default `"curl"`) with `-q --noproxy "*" -s -m 15 -o - -w "\n%{http_code}"`, POSTing to `{endpoint}/api/session/{session_id}/synthetic` a JSON body `{"id": ..., "text": ..., "delivery": "queue"}` where the message id is `msg_` plus the ASCII alphanumerics of the wake `delivery_id`. Measured on OpenCode 2.5, the same id replayed to the same session returns the original item with no extra turn even after a server restart, the same id in another session is 409 and an unknown session is 404, so retries are safe.

Auth is HTTP basic with user `opencode`. An in-process host supplies the password with `OpenCodeTransport::with_password`; a standalone transport reads it at deliver time from `OPENCODE_SERVER_PASSWORD`, where unset or empty is `Error::Permanent`. The password reaches curl on stdin through `--config -` as a `user = "opencode:PASSWORD"` line and never appears in argv, logs or error text; the JSON body, which holds no secret, goes in a `--data` argument. Status mapping: 200 or 201 is `Ok(Accepted)`, 401, 404 and 409 are `Error::Permanent`, 5xx and curl exit 7 are `Error::Transient`, curl exit 28 and the `timeout` that kills curl's process group (`wake::run_bounded`) are `Error::Ambiguous`, and a spawn failure is `Error::Transient`. Reason strings carry only the status or curl's own first stderr line, never the response body.

## OpenCode leader server

`roomia lead opencode` starts one `opencode serve --stdio --hostname 127.0.0.1 --port PORT` for that leader (`OpenCodeLeaderServer` in `crates/roomia-cli/src/lead.rs`) and starts the TUI with `--session ID --server URL`. Everything here was measured on OpenCode 2.5.0 with an empty home and no prompt.

The app picks the port (a loopback bind to port 0 that is released again) and the password (`wake_opencode::new_password`), because it also delivers the wakes. It hands them to `roomia lead` in `ROOMIA_OPENCODE_SERVER_PORT` and `ROOMIA_OPENCODE_SERVER_PASSWORD`; without them `roomia lead` picks its own. `lead::base` removes these variables from every CLI. The server and the TUI get the password as `OPENCODE_SERVER_PASSWORD`, and a launch without the server leaves the user's own value of that variable alone. `Config::env_args` in `adapter/config.rs` and `restrict_for` in `adapter/environment.rs` remove it from called agents and catalog checks, since the OpenCode adapter otherwise passes on every `OPENCODE_` variable.

The server, not the TUI, runs the leader's shell commands and MCP servers. So it gets `OPENCODE_CONFIG_CONTENT`, `ROOMIA_LEADER` and `ROOMIA_LEADER_RUN` too.

`--session` may appear only once: OpenCode exits with "Expected: at most 1 value" for a repeated flag. `opencode_session` therefore looks for the session in the resume and in the user's extra arguments first, and only a launch without one gets a new `ses_` id. `--continue`, `--server` and `--standalone` in the extra arguments leave the private server out.

The TUI creates a new session only with the first prompt, and until then the server answers 404, which is a permanent wake failure. `wake_opencode::create_session` therefore posts `{"id": ID}` to `/api/session` before the TUI starts. That costs 0 with zero tokens, and posting the same id again returns the same session.

With `--stdio` the server prints one line `{"url": ...}` once it listens and ends when its stdin closes. The line is the readiness check: a connection test could reach another program that took the port. The closed stdin also ends the server when `roomia lead` is killed, on every platform. Do not replace it with `PR_SET_PDEATHSIG` and `SIGKILL`: OpenCode puts each MCP server in a process group of its own, and only a clean end stops them. That takes up to 5 s when an MCP server does not stop, so `Drop` waits 7 s before it kills the group. `lead::run` ends in `process::exit`, which runs no destructors, so it drops the server by hand.

When the server is not ready within 10 s, ends early or cannot create the session, `report_no_wake` prints the reason and writes it to `ROOMIA_OPENCODE_WAKE_STATUS`, a file in the leader's private status folder, and OpenCode starts with the previous command.

## Wake watcher host

`app/roomia-app/src/state/wake.rs` (#301 slices A and C) hosts one `wake::Watcher` per room that has a live leader pane in the desktop app, wrapped in `WakeHostHandle` for background tasks and exit hooks. Registration runs after `RoomiaApp::launch` and again whenever `leaders::Record.session` appears or changes (detected via `leaders::running_for` matched to the pane's session processes): a leader registers only once its `Record` carries a non-empty exact provider `session_id` (never by guessing the newest session on disk), with the app-owned endpoint for OpenCode and, for Codex, `codex_home` filled in. Because Claude Code and Copilot write `Record.session` at start they register immediately (Claude is skipped by `wake::plan` as channel-owned and Copilot is `WakeClass::Recurring`). A Codex leader registers once `wake_codex::find_thread` binds its rollout after the first turn. An app-launched OpenCode leader stays `wake pending` until the record written by this launch carries its generated or resumed `ses_` id, then registers that id with this launch's loopback endpoint. Each new launch takes `Registry::highest_generation + 1` (starting at `1`) at register time and keeps it on `LeaderPane::wake_generation`; an exact session change on the same live pane updates in place at that generation, and every exit or close path (`TerminalEvent::Exited`, `close_leader`, `end_and_close`, `end_leaders_now`, `confirm_pane_close`/`end_room_session`, and `finish_switch`/`end_for_switch`) revokes it. On app start, `watch_rooms` reconciles persisted `<room>/wake/registry.json` entries against `leaders::running_for`, revoking any active registration whose `(program, session_id)` has no live leader.

`RoomiaApp::watch_wake` in `app/roomia-app/src/views/mod.rs` polls live leader panes across all rooms at `poll.wake_ms` (`crates/roomia-core/src/settings/fields.rs`, default `1000` ms, range `200..=600_000` ms, advanced, live, scaled by `poll_every`). It returns before touching disk when no leader pane is live or nothing watchable is registered, skips `Watcher::tick` when there is no unread mail and no open delivery, and otherwise reads `leader_mail::watermark` on the background executor and calls `Watcher::tick` with `AppTransports`. Codex uses `CodexTransport`; OpenCode uses `OpenCodeTransport` with the endpoint and password from `OpenCodeServers`, and refuses a registration with another endpoint. `OpenCodeServers` has a lock of its own, because a delivery holds the host's lock for up to 30 s and `RoomiaApp::launch` runs on the UI thread. The UI thread sets the entry at every launch and clears it when the leader ends; `revoke_and_remove` leaves it alone, since it runs in the background and may come after the next launch. `EmptyTransports` exists only in tests. After each tick `WakeHost::failure` holds the reason of a wake that was given up on while its mail is unread; the pane header shows it as a `wake failed` pill with the reason in the tooltip, next to `wake pending`. A launch without the private OpenCode server shows `wake unavailable` instead (`LeaderPane::wake_unavailable`), with the reason in the tooltip, and has no wake registration.

The tooltip of the pane's status line names the mechanism by program and, for Codex and OpenCode, the stage of the newest delivery record of the registered session (`WakeHost::delivery`): nothing sent yet, queued, requested (attempted, not confirmed), confirmed (`Accepted`), consumed or failed. The app does not send or track the other programs' wakes. It does not check whether Claude Code's job channel is on, so the tooltip says "if enabled".

## Plugin origin adoption

`crates/roomia-plugin/src/{install.rs,install/,grants.rs,manifest.rs,cli.rs}` (#153 point 3, slice 1) replaces the hard origin-mismatch error with an explicit, confirmed adopt-origin step for storage, settings and grants. Inside `.install.lock`, `Package::install` and `Package::install_with_permissions` return `InstallOutcome::NeedsAdoption(Box<Adoption>)` when the plugin ID is installed under another origin, when a legacy install (`.roomia-pin.toml` without `origin`) adopts its first real origin, or when a local origin (`folder-`/`archive-`, still path-hashed rather than content-hashed) already has state on disk that does not belong to `id`'s current pin. Incompatible `authors` (disjoint non-empty sets, or empty versus non-empty) and target-key state conflicts are refused before any prompt (`Package::check_adoption`, `manifest::authors_compatible`); URL origins require `https`.

The CLI (`cli.rs`) displays old and new origin kind and digest, version, commit and module SHA-256 of both, and what moves (storage records, settings file and grants). Cancel leaves disk byte-identical. Adoption revokes every old grant before applying the confirmed list, and dangerous permissions require explicit re-confirmation even when `module_sha256` is unchanged; legacy adoption writes `adopted_from = "legacy"` (and origin switches write `adopted_from = "<old_origin>"`) into `.roomia-pin.toml` and is one-way. Move order under `.install.lock`: stage the new payload (`.adopt-stage-*`) with the updated pin, refuse if `new_key` already has state, atomically write `plugins/.adopt-origin.toml` (`schema = 1`, `old_key`, `new_key`, and staged payload fields `id`, `version`, `staged`, `by`, `permissions`), rename `plugin-data/<old_key>` to `<new_key>`, rename `plugins/<old_key>.toml` to `<new_key>.toml`, re-key the grants table inside `Grants::update` (`Grants::rekey`; `Grants::revoke_id` still cleans both keys), install the staged payload replacing old-origin versions, and delete `.adopt-origin.toml`. `install::list`, `install`, `adopt`, `remove` and `install::current` replay any existing `.adopt-origin.toml` idempotently under `.install.lock` and delete it. A command that writes plugin state must get the plugin from `install::current`, not `broker::installed`: writing under the old key makes every later replay refuse. Slice 3 is the app adoption dialog: `InstallReview::install` in `app/roomia-app/src/state/plugins.rs` returns `InstallStep::Adopt` on `NeedsAdoption`, and the Plugins window (`views/plugins.rs`, dialog in `views/plugin_adopt.rs`) shows `plugins::adoption_facts` (the CLI's facts). Dangerous permissions start unchecked, common ones carry over from the install review, and `plugins::confirm_adoption` runs only on Confirm; a failure stays in the dialog, and the adoption is spent after it.

`install::remove` deletes everything the plugin owns, under `.install.lock` after replaying any marker: `plugin-data/<key>`, the settings file `<key>.toml`, then the grants and the package folder. The keys are the `state_key()` of the installed versions, matched exactly (`install::removal_plan` builds the `RemovalPlan` the CLI prints, `remove_planned` refuses if it changed since). `roomia plugin remove ID [--yes]` prints counts and paths, asks unless `--yes`, and only prints `Removed plugin ID.` after everything succeeded; `--yes` replaces the terminal and the question but not the refusal inside a Roomia call (`ROOMIA_ROLE`). Data left by an earlier `remove` (which kept it) or by other origins of the same id is not found by it.

Temporary entries made in the plugins folder under `.install.lock` are named `.install-tmp-*` (`locked_temp`) or `.adopt-stage-*`, and `sweep_leftovers` deletes only those. On macOS and Windows `paths.config` is the same folder, and the writers of grants, settings and net quotas keep `.tmp*` files there without that lock.

`my_plugins.toml` in the plugins config folder (`list_file.rs`, #236) lists ID and source (HTTPS URL with its query, or full local path) under `[plugins]`. Install, adoption and `remove` update it, from the CLI and the app; a failed update is only a warning. `roomia plugin restore [FILE]` installs the missing IDs through `install_interactive`, so it asks what a normal install asks; the file holds no grants. A local path must exist on the other machine. Plugins installed before the list existed are not in it, because pins keep only a hash of the source.

A running broker asks `install::OriginWatch` on every import and every 100 ms of a fetch whether its origin was replaced. The adoption marker is read each time. The installed manifests and pins are parsed again only when the inode or change time of the plugin folder, a manifest or a pin differs. A scan is not kept if something changed in the 2 s before it or a version was unreadable, nor on systems without a Unix change time.

## Plugin secrets removed

Roomia never reads or keeps a login, key or token, so plugin secrets (#324) are gone: the module, `roomia plugin secret`, the broker call, the permission, the WIT interface and the host import. `Manifest::parse*` refuses `secrets` in the permissions and a `[secrets]` table with "plugin secrets were removed from Roomia". `Manifest::read_previous` and `install::read_previous` drop the request instead; they serve only removing, upgrading over and replaying the adoption of a package an earlier Roomia installed, which otherwise could not be cleaned up. Never use them to load or run a plugin. `grants.toml` records named `secrets` are skipped on read and dropped on the next write, because failing on them would lose every grant in the file. Old adoption markers may hold `secrets = true` or the `secrets` permission; both are ignored. Keyring entries of service `roomia-plugin-<state_key>` written by earlier versions are left alone.

## Plugin restarts, revocation and leases

`supervise` in `crates/roomia-plugin/src/broker.rs` (#295) runs the plugin runtime and restarts it after a crash, at most `MAX_RESTARTS` (3) times within `RESTART_WINDOW` (10 min). The next crash quarantines the plugin: every grant is revoked (the runtime is already gone), the activity log gets a `quarantine` record, and the returned error says so with the last reason. The CLI prints that error and My plugins shows it. The same `Broker` serves every restart, so the log lock, the session approvals and the refusal cap carry over; the timers do not. The restart count lives for one run only.

Only an error of type `Crash` restarts: end of output, a broken frame, an unexpected response, `HostError::Trap` and `HostError::Limit`. Errors of the broker itself, errors the plugin returned and refused loads are answers and end the run. So do four deaths that say nothing about the plugin: during the final `Shutdown` call, after a signal from outside (HUP, INT or TERM on `bwrap`, or on the runtime inside, which `bwrap` reports as exit code 129, 130 or 143), when `bwrap` could not set up the sandbox (nothing loaded and stderr starts with `bwrap:`), and after the user revoked a permission the plugin had not dealt with yet. That last check compares consent (`Grants::has_consent`), not effective grants, so a lease that runs out does not look like a revoke. The exit status is asked only when the runtime died without an answer (`Crash::died`): a trap, a limit or a broken frame is a crash whatever the status, and a component can import nothing that exits or signals. SIGKILL (137) stays a crash, since the kernel sends it when memory runs out.

A plugin whose ID or module hash is in the verified revocation list does not load (`refuse_revoked`, first thing in `check_launch`). `check_launch` (revocation list reloaded, module SHA-256, origin pin) runs before the first start and before every restart; if it fails, the plugin is not restarted and the run ends with that error. `roomia plugin run` also calls `broker::check_not_revoked` before its consent questions. `CommonCapabilities::block` denies a revoked plugin every capability. An expired lease or a clock that went back denies the dangerous ones only (`Grants::is_granted`), and a grant on an expired lease drops the other dangerous grants, so a renewal does not bring them back.

`build.target` accepts only `wasm32-unknown-unknown`. `Manifest::read_previous` still accepts `wasm32-wasip2`, so a package installed earlier can be removed or replaced, but it is never run.

# roomia-jobs: a Claude Code mod for the room's jobs

Prototype for board item 3. Not installed, no settings touched, not loaded or run by Claude Code yet (see "Status").

Claude Code only: it uses Claude Code's plugin API, and no other program loads it. Other leaders see jobs through `roomia statusline --standalone`, `roomia jobs` and MCP (`crates/NOTES.md`, Programs).

The optional plugin gives Claude Code users a visual cue while the session is idle. The leader
reports unread finishes on its next interaction or while an MCP `awaitmail` request is active.

## What it shows

A pane beside the chat (`/roomia-jobs`, also opened at session start) with one block per job from `roomia jobs --json`:

```
cl c1 Fix the round 2 experiment harness so a round 3 is trustworthy; no agen
████████░░░░ 3m10/25m running          (blue; orange once elapsed > estimate; green done; red failed)
<last 3 lines of the job's progress, shown on hover, or pinned by selecting the row>
```

- Agent icon: text icons (`cl`, `cx`, `gm`, `oc`, `cp`, `ll`, plus the instance number), the same mapping as `crates/roomia-cli/src/statusline.rs:141`, matched on the agent name's prefix.
- Chair `cN`, first task line, bar = `elapsed / (estimate minutes)`; no bar fill when the job has no estimate.
- Toast when a job seen pending turns done/failed/timeout. Not for jobs already over on the first poll or after a reload.
- Status line text: `roomia: N running, M queued` (cleared when none).
- Keyboard select: Tab walks the row Buttons while the pane has the keyboard, Enter toggles the preview.
- Refresh: `$.clock.every(2000)` runs `roomia jobs --json` (`POLL_MS` in `hooks/register.tsx`).

Files: `.claude-plugin/plugin.json`, `hooks/hooks.json`, `hooks/register.tsx`, `types/index.d.ts` (the `$.state` contract). To try it: `claude --plugin-dir <roomia checkout>/plugin` (reloads on save in an interactive session).

## Status

Written against the API types of Claude Code 2.1.334 (`plugin-authoring` skill, `types/claude-code.d.ts`). `claude plugin validate plugin/` passes (checked 2026-12-02, with advisory notes only about marketplace publishing). Not yet done: type-checking with `tsc`, loading it in a session and seeing the pane render. Next step: `claude --plugin-dir plugin/` in a wide terminal (144 columns, or open it with `/roomia-jobs`).

## What the API can do (evidence: `claude-code.d.ts`, line numbers of that file)

| Wanted | Supported | Evidence |
| --- | --- | --- |
| Pane that stays beside the chat and updates | yes: `$.ui.open({id,title})` + a `ui.render` hook on `Pane`; the engine draws it as `dock` beside the transcript (terminal fullscreen from 110 columns) or `inline` above the prompt; a value written with `update($, atom, fn)` redraws its readers | 3267-3297, 15877-15890 |
| Refresh rate | `$.clock.every(ms, fn)`, any period of at least 1 ms; no push from outside, so the mod polls | 4866-4875 |
| Run `roomia` | `$.process.run(argv, {cwd,timeoutMs})`, no shell, 30 s default | 4959-4976 |
| Status line | `$.ui.status(text)`: one plain-text line per plugin under the prompt | 3255-3266 |
| Toast | `$.ui.toast(text, {timeoutMs, place:'bar'})`; also `$.ui.notify` for a native notification | 3206-3241, 20300-20331 |
| Hover | yes, but only as a style/`display` reveal done by the surface | 1269-1348, 19323-19342 |
| Keyboard select | Tab walks `Button`s of a focused pane, `hotkey`, Enter; `onPress` runs a closure | 1569-1603, 15857-15861 |

## Limits

1. **Hover cannot fetch or run anything.** Evidence: "No hook runs and nothing crosses to the plugin" (1332, 19353). The preview on hover is text already polled and drawn hidden (`display:'none'` revealed by `hover:{display:'flex'}`), so it is at most as fresh as the last poll (2 s) and is capped at 400 characters per job. A hover that asks `roomia job ID` for more is impossible; selecting a row (Enter) is the only action that can run code, and it only toggles the same pre-polled text.
2. **The hover reveal is in the flow**, so rows below move when the pointer enters a row. The documented non-moving form is `position:'absolute'` (1337-1348), which the pane clips to its own region; not used here because it would cover the next row.
3. **The pane only appears when the terminal is wide enough.** Unasked it waits undrawn below 144 columns, 110 once the person asked (`/roomia-jobs`), and needs a surface attached (3273-3277). Narrower, it stays undrawn (`isPlaced:false`); the `inline` seat above the prompt is a separate placement the engine picks, not beside the chat. Whether this terminal reaches that is not tested.
4. **Status line is one uncolored text line.** `$.ui.status(text)` takes a string, no props (3266), so the blue/orange/red/green per-job status line of `roomia statusline` (board item 5) cannot be reproduced there, only the counts. The colors work inside the pane (`Text color`, raw `#rrggbb` allowed: `Color = ThemeKey | string`, 2269) but the pane is on screen only when seated. The existing `roomia statusline` stays the way to get the full colored line.
5. **Nerd-font icons are not used.** The mod uses the text icons; the user's `icons`/`icon` settings and `routing.toml` adapter mapping (`statusline.rs:131-176`) are not read, so an instance named differently from its adapter (`[codex2] adapter = 'codex'`) shows `?`. Fixing it needs the room's routing read through `$.fs`, or a `--json` field with the icon from the CLI (a `crates/` change, out of scope).
6. **Estimate and the queue.** `roomia jobs --json` gives `estimate` in minutes and `elapsed` in seconds per job, so the bar works; it lists only the jobs in the room's job list (including queued ones, status `queued`), not the room-wide queue of standing jobs, minutes or quota the board asked for.
7. **Room discovery.** `roomia` runs in the session's folder and finds the room from there; a Claude Code session started elsewhere shows "roomia: ..." with the CLI error, and other rooms are not shown (see `.roomia/deliverables/statusline-other-rooms.md`).
8. **Polling cost.** One process spawn every 2 s per session while the mod is loaded, even with the pane closed (the timer starts at `session.start`); a job that starts and ends between two polls gets no toast. The `roomia jobs` listing also changes job state (it refreshes stale jobs), which was visible while writing this: this chair's own job was listed as `failed` with "stale job: runner exited without recording a result" while still running, so the toast could fire early for a long-running job; that is a CLI behaviour to check, not a mod one.
9. **Permissions and trust.** A mod is code running in the session with `$.process.run`; the user is asked once before mods under the mods folder load, and a mod outside it loads only through `--plugin-dir` / `CLAUDE_CODE_PLUGIN_DIRS`. Nothing here is installed.
10. **Claude Code only.** Codex, Gemini and others have no equivalent; MCP status stays the cross-agent route.

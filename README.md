# roomia — several AI agents working together, in a single room

> **Status:** phase 0 (spikes) done 2026-12-01; phase 1 (core) started: `crates/` (Rust workspace, `roomia` CLI).
> Code is written by Claude. UI: GPUI (Zed-style). Requirement #1: **blazing fast** (like Zed/yazi).
> To start: open Claude in `~/lab/project/` (local folder keeps the old name), in a fresh session.

*"roomia"* = *room* + *IA* (Portuguese for AI). Working name; previously "sala" (Portuguese for *room*).

## The idea
"I want all of you to be able to work together with you leading, sharing the same 'memory', looking at the 'same'
screen, as if you were all in a room together while I'm talking — but without talking to all of you at once, obviously."

A **meeting room**, not a panel of windows:
- The user talks to **one** leader, **whichever CLI the user prefers** (Claude Code, Codex, Gemini via `agy`, OpenCode
  with a free model...). The leader runs the show. No participant is special or required: roomia works with whatever
  subset is installed, even a single CLI, and never assumes Claude Code is there.
- The others (whatever else is installed: another subscription, a free model, a local model, whatever comes next)
  are "in the room": they know what was said and see the same board and the same memory.
- When the leader hands over the floor, the agent does its part **already holding the full context**, no re-explaining.
- One at a time; the leader decides who.

Differentiator: **get the most out of the subscriptions the user already pays for**: see how much is left on each,
send the task to whoever has headroom and is good at it, warn before it runs out. (Agent orchestration by itself is a
crowded space, see `REFERENCES.md`.)

**Goal (v1):** instead of one US$ 100 top-tier plan (e.g. Claude Max), the user pays for **three US$ 20 plans**
(e.g. Claude Pro + ChatGPT Plus + Google AI Pro) **+ free models + an optional local model**, and roomia makes that
combo work as well as the single US$ 100 plan — **a "Max plan" for ~US$ 60**. That's the bar every feature is judged
against. If we can't reach it, roomia still has to bring something else worth using; but this is the starting goal.

## Shared state (the "room")
Workers don't listen live: "being in the room" = **read the minutes and the board before acting**.

```
room/
  minutes.md     ← what the user said + the leader's decisions, in order
  board.md       ← current state: goal, tasks, who does what, what's done
  memory/        ← permanent facts (learnings, preferences, a manual for each agent)
  deliverables/  ← what each agent produced (one file per deliverable)
  costs.log      ← tokens/quota spent per call, per agent
```

Cycle:
1. User talks to the leader → leader writes it in the minutes and updates the board.
2. Leader calls an agent: "read the room; your task is X" → agent writes to `deliverables/`.
3. The app notifies the leader that a deliverable arrived.
4. Leader reviews, decides, updates the board. Whoever comes in next already sees everything.

- The minutes must be **summarized automatically** as they grow: on Gemini input ALSO costs quota (corrected
  2026-12-01: ~0.054%/1K input + ~0.35%/1K output), and most CLIs reread the whole context on every reply.
- **The room is already an Obsidian vault:** all markdown with `[[links]]` + a `.obsidian/` folder. An automatic linking
  pass keeps the graph connected (deliverable → task → decision → minutes → files touched → agent). An in-app graph
  can come later.

## Usage model: ONE terminal; the others are subagents
"the idea is to not need multiple terminals open, because the leader will call them as subagents; but if you open one
(it's kind of minimized), the CLI has to be up to speed on what's going on"
- **Default:** only the leader on screen. The others run headless (`agy -p`, `codex exec`, `claude -p`) when the
  leader calls them.
- **Each worker keeps ONE persistent session** (store the id): `agy --conversation <id>`, `codex exec resume <id>`,
  `claude --resume <id>`. Every headless call continues the same session.
- **Opening a worker's "little window"** = the app opens the interactive CLI RESUMING that session. The user can talk
  to it directly there. Close/minimize = back to headless only.
- **Watch without opening:** a panel shows the live output of headless calls (`stream-json` / `--output-format json`).
- **Opening must be instant, like un-minimizing** (the leader runs out of quota first, so the user needs to jump to
  any other CLI at any moment, without waiting).
  - **Decided 2026-12-01 (phase-0 data): spawn on open, no freezing in the core.** Resuming a session interactively
    takes 0.33 s (claude) and 0.13 s (agy): the app shows the window immediately and the CLI is live in < 0.4 s.
  - Pre-warming (start the TUI in a hidden PTY, `SIGSTOP`, `SIGCONT` on open) works but costs ~300 MB per CLI
    (freezing frees no memory) and goes stale when a headless call runs on the same session. It stays an **optional
    optimization, only for codex** (1.3–2 s to open), capped at 2–3.
  - **One writer per session** (measured 2026-12-01, `spikes/claude-writer/`, `spikes/codex-appserver/`):
    - **Codex:** its app-server daemon holds a writer lock. Headless turns go through a stdio app-server (the stable
      transport); while the user's window is open, turns can go through the TUI's daemon, which only speaks the
      experimental WebSocket transport (isolated in the adapter; if it breaks, the call waits for the window to close).
    - **Claude Code:** a plain `claude --resume` has no lock (a headless turn silently forks the session), but its
      **background sessions** do: the window = `claude --bg --resume <id>` + `claude attach` (history on screen in
      0.2 s); while it runs, headless resume is refused with a clear error; closing = `claude stop`. Status for free
      via `claude agents --json`.
    - **agy and others:** no lock known → roomia enforces it (while the window is open, the leader's tasks wait or go
      to another participant).
- Verified in phase 0: claude, agy and codex all resume interactively a session created headless, with full history,
  and turns typed in the TUI are visible to later headless calls.

## Roles
Each terminal has a **role**, which the user can change at any moment right there (menu/shortcut in the terminal).
- **For now: just `leader` and `subagent`.** Always exactly one leader, picked by the user. E.g. the leader's quota ran
  out → the user promotes another participant to leader and the old one becomes a subagent (or sits idle until its
  quota comes back).
- **Switching leaders must lose nothing:** state lives in the room (minutes, board, memory), not in the leader's head.
  The new leader reads the room and carries on. So every CLI must come ready to lead: the app configures the room's MCP
  in it and injects the role instructions (e.g. `CLAUDE.md`/`AGENTS.md`/`GEMINI.md` or an initial prompt), with no
  user fiddling.
- **Future: more roles for the leader to prioritize** (junior, senior, reviewer, intern...). Each role says what that
  participant should get: junior → grunt/mechanical work; senior → black-box problems, decisions, review. Routing
  combines **role + quota headroom**: the leader picks the right role that still has quota. Roles live in room files
  (`memory/roles/`), editable, with sensible defaults.
- **The leader controls the others through the app's own MCP** ("send this task to Codex"), never by typing into the
  others' TUIs (menus, confirmations = fragile).

## Terminals inside the app
- **The app stores no login/token for anything.** Each official CLI runs in an app terminal, logged in the official way.
- **The app owns the PTY** of each terminal (attaching to a process the app didn't spawn is fragile: ptrace etc.).
- **Detect the tool:** the PTY's foreground process (Linux: `/proc`).
- **Measure from logs, not by scraping the screen:** agy in
  `~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript_full.jsonl`, Claude Code in
  `~/.claude/projects/*/*.jsonl`, Codex in `~/.codex/sessions/`.

## Reading each subscription's quota
- **Claude Code:** with `--output-format stream-json`, a `rate_limit_event` with `five_hour.utilization` and
  `resetsAt`. `isUsingOverage:true` = spending extra credit.
- **Gemini/agy:** the `swarm{action:"models"}` trick, or an estimate from the tokens in the logs. Weekly quota; both
  input and output count (see above).
- **Codex:** every `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` carries `rate_limits` (`primary` = 5 h window,
  `secondary` = weekly; `used_percent`, `resets_at`, `plan_type`); the app-server also returns the exact quota
  without calling the model.
- **Show confidence honestly:** exact readings (Codex, Claude) as a number; estimates (agy) as a **range**, e.g.
  `90–95%`. As soon as a real data point arrives (e.g. a 429 "quota exhausted" error = 100%, or an exact reading),
  it replaces the estimate. Every reading shows its age.
- **OpenRouter:** the key endpoint returns `free_model_daily_requests` (used/limit/remaining).
- Risk: the differentiator depends on undocumented things (the Gemini trick). Isolate each reader in an adapter so it's
  easy to swap when a provider changes.

## Participants = adapters
Each participant is an adapter: how to call it headless, how to resume a session, where its logs are, how to read its
quota. Anything that runs in a terminal can join (tests, linters, scripts) as a non-AI participant.
- **Routing:** by what each participant is good at + quota headroom, among the participants that are actually
  installed. Strengths are editable defaults per adapter (e.g. cheap/reading tasks → a free or cheap model; long
  autonomous coding → Codex; decisions/review → a top model), never hardcoded to a vendor. Refuse to call whoever is
  close to their limit.
- **One-click local model:** the app detects the GPU and VRAM/RAM → suggests the largest model that fits → installs
  Ollama and downloads it on its own → it becomes a "light, no-rush tasks" participant: background queue, runs while
  the PC is idle, never on the critical path.
- Known limit: **the leader is the bottleneck** (whoever it is) and usually runs out of quota first. Answer: switch leaders on the spot
  (see "Roles") and open anyone's CLI instantly.

## First launch (goal: "as simple as logging into each CLI")
The app detects which CLIs are installed (claude, codex, agy, ollama...) → offers to install the missing ones → opens a
terminal with each one's official login → the user picks the leader among what's installed (changeable any time) →
done, it detects and measures on its own. No JSON editing, no manual MCP setup. Nothing is mandatory: one CLI (even a
free one, e.g. OpenCode with a free model) is a valid room.

## Stack (Rust)
- **UI: GPUI** (Zed's engine), native and GPU-rendered. **Decided: upstream `gpui` + `gpui_platform` from the Zed
  repo as a git dependency pinned to a commit** (phase 0: rev `48293a7`), bumped deliberately. It's a library
  dependency, not a fork of Zed; no community distribution, no Tauri/Electron fallback.
- **Codex adapter: the app-server** (the JSON-RPC protocol behind Codex's VS Code extension) instead of
  `codex exec resume`: headless turns, live streaming, exact quota, and the user can open `codex resume <id>` on the
  same thread with no lock fight. Use the stable stdio transport (phase 1: test `codex app-server proxy` to reach the
  TUI's daemon over stdio); the WebSocket transport (worked in phase 0, officially experimental) only as a fallback,
  isolated in the adapter.
- **Terminal:** `alacritty_terminal` (Alacritty's engine as a library; Zed uses it) + PTY via `portable-pty` (WezTerm).
- **Log watching:** inotify (the `notify` crate), never a polling loop.
- **License:** (verify) Zed the editor = GPL, GPUI = Apache. Do NOT copy code from Zed's terminal; depending on GPUI
  and `alacritty_terminal` is fine. This project is **GPL-3.0** (the Apache and MIT dependencies are compatible).
- **Platforms:** Linux first; Windows later; macOS via community PR (welcome).
  - GPUI, `alacritty_terminal`, `portable-pty` (ConPTY on Windows) and `notify` already work on all three.
  - Whatever is Linux-only in the design is **isolated in a `platform/` module** from day 1 (one trait, one
    implementation per OS): detecting the foreground process (`/proc` → much harder on Windows with ConPTY),
    freeze/thaw (`SIGSTOP`/`SIGCONT` → Windows: suspend threads/`NtSuspendProcess`; macOS: same as Linux), each CLI's
    log paths (`~/.claude`, `%APPDATA%`...).
  - **Windows/macOS only once the app is mature on Linux.** Until then, Linux-only CI; no time spent on other OSes.
    The only thing worth doing now is the `platform/` isolation (nearly free, avoids a rewrite later). When the time
    comes: CI building Windows/macOS on GitHub Actions.
- **Blazing fast, with targets measured from the start:** launch in < 200 ms; no perceptible typing latency in the
  terminal; low memory with 6+ terminals. The app must never be the bottleneck; the only slowness left should be the
  models'.

## Build order
0. **Spikes (throwaway, in `spikes/`), before any real code:** answer the riskiest questions first.
   - **Sessions:** call claude/agy/codex headless, continue the same session, then open it interactively with full
     history; freeze (`SIGSTOP`) and thaw a pre-warmed CLI without breaking it. (Codex headless resume: already works.)
   - **Quotas:** reliably read what's left on Claude, agy and Codex from logs/output only.
   - **GPUI + terminal:** a GPUI window running a shell through `alacritty_terminal`: launch < 200 ms? typing latency?
     memory?
   - **Done 2026-12-01, all three work** (details and numbers: `spikes/RESULTS.md`). GPUI: first frame 125–216 ms, typing latency judged instant by the user,
     ~165 MB with 6 terminals. Next GPUI step: render shaped text runs per row instead of one div per cell.
1. **Core (Linux only, personal use):** library + CLI with no UI: room state, adapters (Claude + agy + Codex + OpenCode for free models),
   headless calls with persistent sessions, quota reading from logs, an MCP server for the leader to delegate.
2. **GPUI interface:** leader terminal, worker little windows (pre-warmed/frozen), role switching (leader ↔ subagent)
   in each terminal, live output panel, quota panel.
3. **Useful to others:** guided first launch, routing by headroom, one-click local model, open source.
4. **Windows** (official), only once the app is mature on Linux. macOS when someone sends a PR.
5. **Bells and whistles, over time:** in-app graph, mobile (follow/approve remotely), voice, automations, plugins.

## Repository
`.gitignore` covers `.env`, tokens and keys BEFORE the first `git add` (a secret leaked into history must be revoked;
deleting it isn't enough). License: **GPL-3.0** (nobody can ship a closed paid version on top of the code).
README with a GIF. Everything in English: docs, commits, release notes, code comments.

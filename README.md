# roomia

Put the AI coding CLIs you already pay for in the same room and let one of them run the show.

I have Claude Code, Codex and Gemini (`agy`) on cheap plans, plus free models through OpenCode and a small model
on my laptop GPU. Each one runs out at a different time and each is good at different things. roomia lets me
talk to one of them (the leader, any of them) and have it hand work to the others, with everyone reading the same
notes so nobody needs the whole story re-explained.

The bet: three US$ 20 plans, free models and a local model, used together, should do about as much as one
US$ 100 plan. If it can't get there, it isn't worth much.

Status: early. The core works as a CLI and an MCP server on Linux. The desktop app (GPUI) is still a prototype in
`spikes/gpui-term`.

## What works today

- Headless calls to `claude`, `codex`, `agy`, `opencode` and a local llama.cpp model, each keeping one persistent
  session per room, so a second call continues the first.
- Quota reading: Codex and Claude from their own logs and rate-limit events, Gemini as an estimated range until
  a real number shows up (a 429 means 100%).
- Routing: `roomia route` picks an agent from the task, a junior/senior hint, what each agent is good at
  (`room/routing.toml`) and how much weekly quota is left per remaining day.
- MCP server (`roomia mcp`) so the leader, whichever CLI it is, can delegate with a tool call.
- A background queue (`roomia worker`) that keeps feeding tasks to the local model while the laptop is plugged in,
  lid open and not too hot. Tasks can carry a `verify` command; the model's own report is never trusted.
- OpenCode runs inside bubblewrap: free and local models can write in the room and nowhere else.

## Try it

```bash
cargo build --release
```

```bash
target/release/roomia --room ./room init
```

```bash
target/release/roomia --room ./room quota
```

```bash
target/release/roomia --room ./room call auto "write unit tests for parse_header in src/header.rs"
```

```bash
target/release/roomia --room ./room backlog add "summarize today's minutes" --agent local --repeat
```

To use it from a leader CLI, register `roomia mcp --room <path>` as an MCP server in that CLI.
`crates/NOTES.md` has the setup for each one and the details of every adapter.

## How it works

A room is a folder:

```
room/
  minutes.md      what was said and decided, in order
  board.md        current goal and who is doing what
  memory/         facts worth keeping
  deliverables/   what the agents produced
  backlog/        queued tasks for the worker
  costs.log       tokens and time per call
  sessions.json   one session id per agent
  routing.toml    what each agent is good at
```

Workers don't listen in real time. Before a task they read the minutes and the board, do the work, and leave the
result in `deliverables/`. The leader reads it and moves on. Since everything lives in the room and not in the
leader's head, you can switch leaders when one runs out of quota and the new one just reads the room.

Each CLI keeps a single session. The plan for the app is that opening an agent's window resumes that same
session, so you can talk to it directly and it already knows what's going on. Only one side writes at a time:
Codex enforces that through its app-server, Claude Code through background sessions, and roomia does it for the
rest.

## Benchmarks

`bench/` holds a small suite I use to check the "US$ 60 vs US$ 100" claim. So far the surprise is that a free
DeepSeek model passed every well-specified task, including the hard set. Where paid models still win is speed and
vaguer work. Results in `bench/RESULTS.md`.

## Plans

1. Core on Linux (in progress).
2. The GPUI app: the leader's terminal, the other agents a click away, a live output panel, quota at a glance.
3. Make it usable by someone who isn't me: guided first launch, one-click local model.
4. Windows once Linux is solid. macOS if someone sends a PR.

Platform-specific code lives behind `crates/roomia-core/src/platform/` so this doesn't need a rewrite later.

## Notes

Most of the code here is written by AI agents, coordinated the same way roomia is meant to work. Design notes and
measurements from the early experiments are in `spikes/`. Related projects are listed in `REFERENCES.md`.

License: GPL-3.0.

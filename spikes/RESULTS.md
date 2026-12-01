# Phase 0 spike results (2026-12-01 overnight)

## Morning summary (PT)
- **Os 3 spikes passaram.** Sessões: claude, codex e agy fazem headless → continuam → abrem no TUI (PTY) com o
  histórico inteiro, e o turno do TUI volta pro headless. SIGSTOP/SIGCONT não quebra nenhum. RSS: ~300 MB cada (codex ~425 MB com o app-server).
- **Surpresa 1: pré-aquecer/congelar quase não precisa.** Abrir o TUI retomando a sessão leva claude 0,33 s, agy 0,13 s, codex 1,3–2 s. Sugiro tirar o SIGSTOP do design central.
- **Surpresa 2 (a mais importante): o Codex tem um daemon app-server (JSON-RPC sobre WebSocket).** Por ele a sala manda turnos
  com o TUI aberto na mesma thread; o TUI mostra ao vivo e lembra depois. De quebra dá a cota exata sem chamar o modelo. Já o
  `codex exec resume` falha com "active writer" enquanto houver TUI.
- **Surpresa 3: o Claude não tem trava:** turno headless com o TUI aberto **bifurca a sessão em silêncio** (o TUI fica desatualizado). A sala tem que garantir um escritor por sessão.
- **Cotas:** Codex exato (log ou daemon), Claude exato (evento do stream-json; nada em disco), agy estimativa (96,9% vs real 100%). **A cota semanal do agy acabou às 02:32** (volta 07/12 22:09).
- **GPUI:** Zed upstream fixado no rev `48293a7`, 6 terminais rodando zsh; 1º frame ~125–170 ms (frio 1,6 s), ~165 MB. **Testa a digitação:**
  `cd ~/lab/project/spikes/gpui-term && ./target/release/gpui-term --terms 1`
- Quem fez: Codex astra = GPUI (ótimo, mas comeu ~25% da janela de 5 h); Codex sol = quota.py e cliente do app-server; grátis: DeepSeek travou, gpt-oss revisou ok. Codex ficou em 29% (5 h) / 5% (semana).
- ⚠ Pendências suas: (1) minhas edições em `~/.claude/agy.md`/`codex.md` foram bloqueadas, as notas estão na seção "Who did what";
  (2) os commits `f5d52aa`..`cd060d2` têm seu e-mail num log do agy (corrigido em `a44eccc`): faça squash antes de qualquer push.

## 1. Sessions (`spikes/sessions/`)

Tool: `ptydrive.py` — drives any interactive CLI in a PTY from a JSON step list (wait-for-regex, send, sleep,
SIGSTOP/SIGCONT the process tree, RSS of the process tree, conditional "if prompt X shows up, answer Y").
It auto-answers common terminal queries (cursor position `ESC[6n`, device attributes, OSC 10/11 colors, kitty
keyboard query) so TUIs don't block waiting for a real terminal. Every run has a hard `timeout`.

### Claude Code (2.1.333) — WORKS end to end
- Headless start: `claude -p "..." --output-format stream-json --verbose` → `system/init` carries `session_id`.
- Headless continue: `claude -p "..." --resume <id>` → **same session id** (no fork unless `--fork-session`).
- Interactive resume in PTY: `claude --resume <id>` → shows full history; asked "what codeword and color?" →
  `PELICAN-42 (codeword) and TEAL (color).` ✅ (`run_claude_pty.sh`, logs `claude-pty.{raw,txt}`)
- Round trip back: a headless `claude -p --resume <id>` after the PTY session knew the question asked in the TUI
  (`123 + 321 → 444`). So headless ↔ interactive share one transcript both ways. ✅
- SIGSTOP 10 s → SIGCONT → answered a new question within ~1 s. ✅ RSS unchanged while frozen.
- RSS (single `claude` process, Haiku): ~300 MB idle after start, ~285 MB after answering, ~297 MB after thaw.
- **Gotchas found:**
  - First interactive run in a new folder shows a **trust dialog** ("No, exit" is the default!). Headless `-p` never
    asks, so a headless-created session can't be opened interactively without answering it. The app must answer it
    (Down + Enter, with pauses: sending both at once got lost) or pre-trust the folder.
  - **Env leakage:** when the app itself runs inside Claude Code (or any parent sets `CLAUDECODE` /
    `CLAUDE_CODE_CHILD_SESSION`...), the child TUI prints "Transcript saving is off" and **does not save the
    interactive turns**. The app must scrub `CLAUDE*` env vars when spawning worker CLIs.
  - Stripping ANSI is not enough to regex the screen: Ink renders spaces as cursor moves (`CSI n C/G`); replace
    those with spaces first. The real app reads the `alacritty_terminal` grid, so this only matters for tests.

### Codex (0.167.0) — WORKS, with a lock gotcha
- Headless start/continue: `codex exec --json ...` → `thread.started.thread_id`; `codex exec resume <id> "..."` keeps
  the same thread (rollout file `~/.codex/sessions/YYYY/MM/DD/rollout-*-<id>.jsonl`).
- Interactive resume in PTY: `codex resume <id>` → full history; answered `WALRUS-77` / `OCHRE` ✅ (`run_codex_pty.sh`).
  No trust dialog appeared in `/tmp/...` (the `if trust` step didn't fire).
- SIGSTOP 10 s → SIGCONT → answered `444` in ~1 s ✅.
- RSS: **two processes**: the TUI (~146 MB) + an **app-server** (~280–320 MB). Total ~425 MB idle, ~465 MB after use.
- **Big gotcha:** the interactive `codex resume` starts (or reuses) a **detached app-server daemon**
  (`~/.codex/packages/app-server-daemon/...`, control socket `~/.codex/app-server-control/app-server-control.sock`)
  that **survives the TUI** (it escaped the PTY's process-tree kill) and **keeps the thread's write lock**: a later
  `codex exec resume <id>` failed with `thread/resume failed: thread <id> already has an active writer (code -32600)`,
  still failing 45 s later. `codex app-server daemon stop` released it, and the headless resume then remembered the
  question asked in the TUI (`123 + 321 → 444`) ✅.
- **Design consequence:** a pre-warmed/frozen Codex TUI blocks headless calls on the same thread. Options:
  (a) for Codex, drive *both* headless and interactive through the app-server (it is an experimental JSON-RPC
  protocol: `codex app-server generate-json-schema`), so the TUI and the leader's calls share one writer; or
  (b) never pre-warm Codex on the thread the leader is using; kill TUI + stop daemon before each headless call.
  (a) looks like the clean answer and also gives live streaming for the "watch without opening" panel. Phase 1 should
  spike the app-server protocol.

### agy / Antigravity CLI (1.5.20) — WORKS (round trip verified from the log; quota ran out)
- Headless start: `agy -p "..." --output-format json` → `{"conversation_id", "response", "usage": {...}}`.
- Headless continue: `agy -p "..." --conversation <id>` → same `conversation_id`, `num_turns` 2.
- Interactive resume in PTY: `agy --conversation <id>` → **trust dialog** ("Yes, I trust this folder" is the default,
  Enter works), then the full history is shown; answered `Codeword: HERON-31; Color: MAUVE.` ✅. On exit it prints
  `Resume with ...: agy --conversation=<id>` (same id). (`run_agy_pty.sh`; the regex missed the answer because the
  streaming redraw split it as `HE`…`RON-3 1` — tests must read a terminal grid, not the byte stream.)
- SIGSTOP 10 s → SIGCONT → answered `444` ✅.
- RSS: single `agy` process, ~270–300 MB.
- Round trip back to headless: the final headless call hit **`RESOURCE_EXHAUSTED (429) Individual quota reached …
  Resets in 163h36m`** (weekly quota). But the conversation's `transcript_full.jsonl` contains the TUI turns
  ("What codeword…", "123 + 321"), so interactive turns land in the same conversation the headless side reads.
- The TUI header shows the plan name: `(Antigravity Starter Quota)`.
- Spinner never stops redrawing ("Generating…" frames), so "wait for N s of silence" never fires on agy: idle
  detection must be grid-based (e.g. prompt line visible) rather than "no bytes for N s".

### Cold start of the interactive resume (is pre-warming even needed?)
Time from spawn until the TUI shows the resumed history AND its prompt (3 runs each, short sessions, warm disk cache,
no model call): **claude 0.32–0.34 s · agy 0.12–0.14 s · codex 1.3–2.1 s** (codex also has to reach its app-server).
RSS at that moment: claude ~281 MB, agy ~260–270 MB.
**Recommendation:** drop SIGSTOP pre-warming from the core design. Spawn the TUI when the user opens the little
window, show it immediately with a placeholder, and it is live in <0.4 s for claude/agy. Keep pre-warm only as an
optional optimization for codex (and for long sessions, to be re-measured with big histories). This also removes
the stale-frozen-history problem and the ~300 MB/CLI idle cost.

### Claude quota via statusLine (zero-cost source?) — partial
`claude --settings '{"statusLine":{"type":"command","command":"<dump stdin>"}}'` works without touching user config:
the status line command receives JSON on stdin. But at TUI startup (before any API call) it has **no
`rate_limits` key** (keys: session_id, transcript_path, cwd, model, cost, context_window, ...). It should appear
after the first turn (the user's own statusline shows "5h N%"), so it's a free source only while a TUI is active.

### Summary table (sessions)

| CLI | headless start/continue | interactive resume (PTY) | interactive → headless | SIGSTOP/CONT | idle RSS |
|---|---|---|---|---|---|
| claude | ✅ `-p` / `-p --resume` | ✅ (trust dialog, default **No**) | ✅ | ✅ | ~300 MB (1 proc) |
| codex | ✅ `exec` / `exec resume` | ✅ | ✅ only after `codex app-server daemon stop` | ✅ | ~425 MB (TUI 146 + app-server 280) |
| agy | ✅ `-p` / `--conversation` | ✅ (trust dialog, default Yes) | ✅ (seen in log; quota hit) | ✅ | ~280 MB (1 proc) |

**Recommended README changes (sessions):**
- Pre-warm budget: ~300 MB per Node/TUI CLI, so 3 frozen workers ≈ 1 GB. A cap of 2–3 pre-warmed is reasonable;
  SIGSTOP doesn't free memory (RSS identical while frozen), it only saves CPU.
- Thaw latency is effectively zero (answers within ~1 s of SIGCONT, model latency dominates).
- Add to the adapter: "answer the trust dialog" (per CLI, different defaults) and "scrub `CLAUDE*` env".
- Codex: treat the app-server daemon as part of the adapter (start/stop it; one writer per thread). Spike the
  app-server JSON-RPC protocol in phase 1: it may replace both `exec resume` and the TUI-freeze trick.
- A stale frozen TUI is a real risk only for claude/agy (they don't lock); Codex refuses the second writer instead,
  which is safer but blocks the leader.

## 2. Quotas (`spikes/quotas/quota.py`, Python stdlib, written by Codex)
`python3 quota.py [--json] [codex|claude|agy|all]`, plus `--claude-probe` / `--claude-from FILE`.
Each row carries a reliability tag and the age of the value.

| Provider | Source | Reliability | Reading at 02:36 |
|---|---|---|---|
| Codex | last `rate_limits` in the newest `~/.codex/sessions/**/rollout-*.jsonl` | **exact**, as fresh as the last call (stale if idle; past `resets_at` ⇒ 0%) | 5 h 21%, week 3% (plan plus) |
| Claude | `rate_limit_event` in `claude -p --output-format stream-json --verbose` | **exact** at call time; nothing on disk, so either piggyback on the app's own headless calls or pay a tiny probe (Haiku "Reply OK") | 5 h 14%, week 51% |
| agy | sum of `input_tokens`/`output_tokens` in `transcript_full.jsonl` within the weekly window × cost model | **estimate**; read 96.9% while the real quota was 100% (429 hit) → within ~3 pts here | week 96.9% (real: exhausted) |

Notes:
- Claude `utilization` is a **fraction** (0.14 = 14%); the event has both `five_hour` and `seven_day` under
  `unifiedWindows`, plus `isUsingOverage`/`overageStatus`. Our own statusline showed "5h 6%" two minutes after an
  event with 0.04, consistent with the fraction reading.
- Claude probe costs one Haiku call with a ~10K-token Claude Code system prompt; fine every few minutes at most.
  Better: the app makes headless calls anyway with `stream-json`, so it gets the event for free on every call.
- agy: `input_tokens` in the transcript already **excludes** `cache_read_tokens` (later turns show ~2K input +
  ~9K cache_read). The "subtract cache" variant (51.9%) was clearly wrong; the plain formula matched reality.
  The only exact agy signal is the 429 `RESOURCE_EXHAUSTED … Resets in 163h36m53s` (gives the exact reset time:
  2026-12-08T01:09Z, matches the anchor in agy.md). The `swarm{action:"models"}` trick wasn't tried (no quota left).
- Codex `rate_limits` also appear in `codex exec --json` stream? Not checked; the rollout file is enough.

**Recommended README changes (quotas):** reliability is not uniform, so the quota panel must show *exact vs
estimate* and *age* per provider (the reader already returns both). Claude: capture `rate_limit_event` from every
headless call the app makes instead of probing. agy: calibrate the estimate against the 429 reset string and the
swarm trick when quota is back; treat it as "estimate ± 5 pts".

## 3. GPUI + terminal (`spikes/gpui-term/`, Rust, built by Codex `gpt-6.2-astra`) — WORKS
- GPUI source: **upstream Zed repo, git dep pinned to `48293a780e93c758b15fe947a6a8e235fa6bde91`** (`gpui` 0.2.2 +
  `gpui_platform` with `wayland`,`x11` features). `alacritty_terminal` 0.26.0, `portable-pty` 0.9.0. ~380 lines.
- Each pane: own `$SHELL` on a PTY, reader thread → alacritty VTE parser; UI checks a dirty flag every 16 ms and
  paints per-cell divs (9×18 px cells, blank default cells skipped). Keys: printable, Enter, Backspace, Tab, arrows
  (app cursor mode), Ctrl+letter, Esc. Click selects pane. Resize → grid + PTY resize (not verified live).
- Screenshot: `screenshot-6-terms.png` (6 live zsh prompts with colors). Nerd-Font powerline glyphs render as
  wrong fallback glyphs (font fallback for private-use codepoints not configured) — cosmetic, fix in phase 2.

| Measurement (outside the sandbox, Hyprland/Wayland, real GPU) | 1 terminal | 6 terminals |
|---|---|---|
| First frame (ms since `main`), warm | 124, 132 | 147, 150, 172 |
| First frame, very first cold run | 1602 (shader/pipeline + disk cache) | — |
| RSS of the GUI process (shells excluded) | ~165 MB | ~167 MB |

Inside Codex's sandbox (no `/dev/dri`, Mesa fell back to software) it was 190–561 ms and ~265 MB.
- **< 200 ms launch target: met when warm** (~125–170 ms). Cold first launch after build/boot is ~1.6 s → worth
  checking whether wgpu pipeline caching can be persisted.
- Adding terminals is nearly free in memory (+~0.5 MB per pane, excluding the shells themselves).
- Build: first full release build ~4 min (plus a slow wgpu git fetch Codex worked around with a shallow fetch);
  incremental ~35 s; `target/` is 1.5 GB.
- Not done: selection, clipboard, scrollback, IME, wide chars, throughput benchmark (`cat` a big file), typing
  latency measurement.

**Typing latency — Mateus, run this and type:**
```bash
cd ~/lab/project/spikes/gpui-term && ./target/release/gpui-term --terms 1
```
(`--terms 6` for the 3×2 grid; click a pane to focus it.)

**Recommended README changes (GPUI):** GPUI works standalone from the upstream Zed repo pinned by rev, so pick
**upstream `gpui` + `gpui_platform` at a pinned rev** instead of a community fork; bump the rev deliberately.
No need for the Tauri/Electron fallback. Next GPUI spike: replace per-cell divs with shaped text runs per row (the
div-per-cell approach will not scale to full-screen redraws like `htop`/TUI CLIs), and measure throughput.

## Who did what (delegation log — data for sala's routing)
| Work | Agent | Cost | Quality |
|---|---|---|---|
| Plan, specs (`TASK.md` per spike), review, sessions spike (`ptydrive.py` + PTY runs), measurements outside the sandbox, write-up | Claude Opus (leader) | Claude 5 h window: ~4% → ~14%+ over the night so far (shared with Mateus) | — |
| GPUI + terminal spike: read gpui source, wrote ~380 lines, built, measured | Codex `gpt-6.2-astra` | Codex 5 h: 0 → ~21% for run 1 (killed by my 10-min background limit mid-build, not logged), run 2 (resume): 2.35M input (99% cached), 9.3K output, 239 s, 5 h → 26% | **Excellent**: built and rendered on first resume; worked around a slow wgpu fetch by itself; honest notes (flagged software rendering) |
| Quota reader `quota.py` (353 lines) | Codex `gpt-6.2-sol` | 125K input, 4.5K output, 103 s | **Good**: correct first try, respected the privacy rule; one wrong idea kept as an alternative (the "subtract cache" estimate) |
| Codex session test turns | Codex `gpt-6-luna` | ~15–100K input each, ~0% | fine |
| agy session test turns | agy (Gemini 4 Hydrogen low) | ~0.6% each; the 3rd call hit the weekly limit | fine; answers correct |
| Review of `ptydrive.py` | DeepSeek v4.1 flash (free, OpenCode) | 0 | **Failed**: no output in 150 s (timeout) |
| Review of `ptydrive.py` | gpt-oss-120b (free, Cloudflare via OpenCode) | 0, 24 s | **OK**: 5 plausible points (UTF-8 split in char-by-char send is real), but missed the real cleanup bug (detached daemons escape the tree kill) |
| Codex app-server client (extra spike) | Codex `gpt-6.2-sol` | see section 4 | see section 4 |

Lessons for routing: astra is worth it for the poorly documented, multi-step Rust/GPUI job (it would have cost me
far more context), but it burns the 5 h window fast (~25% for one spike). sol is the right default for
well-specified small tools. Free models: fine for a quick second opinion, unreliable availability (one of two
timed out) → always with a timeout and a fallback. Codex's input tokens are huge but almost all cached.

**Notes for Mateus' manuals (my edits to `~/.claude/agy.md` / `codex.md` were blocked by the unattended
permission mode — please paste or let me apply them next session):**
- agy.md: weekly quota exhausted 2026-12-01 02:32 (`429 … Resets in 163h36m53s` = 12-08 01:09Z, matches anchor);
  `agy-run` logs **0 tokens** for `--conversation <id>` calls on an existing conversation (it only scans new brain
  dirs) → should diff the transcript instead; transcript `input_tokens` already excludes `cache_read_tokens`; TUI
  trust dialog defaults to Yes; interactive resume ~0.13 s; RSS ~270 MB.
- codex.md: `codex resume` (TUI) leaves a detached **app-server daemon** holding the thread's writer lock
  (`already has an active writer (-32600)` for `exec resume`) until `codex app-server daemon stop`; codex-run in a
  Claude background task needs an explicit `timeout` (default kill at 10 min; `resume <thread>` recovered fine);
  `-s workspace-write -c sandbox_workspace_write.network_access=true --add-dir ~/.cargo` lets cargo fetch/build;
  astra ≈ 25% of the 5 h window for one GPUI spike; sol 103 s for a 350-line tool.

## 4. Extra: Codex app-server (`spikes/codex-appserver/`, client by Codex `gpt-6.2-sol`, live tests by me) — WORKS, and it fixes the lock problem
- `codex app-server` = JSON-RPC (NDJSON over stdio, no `jsonrpc` field). Methods used: `initialize` (+`initialized`),
  `thread/start`, `thread/resume`, `turn/start`, notifications `item/agentMessage/delta`, `item/completed`,
  `turn/completed`, `thread/tokenUsage/updated`, `account/rateLimits/updated`; also `turn/interrupt`,
  `thread/read`, `account/rateLimits/read`. Schema: `codex app-server generate-json-schema --out schema/`
  (4.6 MB, not committed; regenerate).
- The **daemon** (the one the TUI uses) is reached via `codex app-server proxy` (or its unix socket
  `~/.codex/app-server-control/app-server-control.sock`) and speaks **WebSocket**, not NDJSON (I found this with a
  raw HTTP upgrade probe: `101 Switching Protocols`; the first client hung silently; Codex fixed it in one round).
- **`account/rateLimits/read` returns exact, live Codex quota with no model call** (5 h 29%, week 5%, resets,
  plan) → better than parsing rollout files (no staleness).
- **Shared writer test:** TUI `codex resume <id>` open in a PTY; 12 s later `client.py --daemon resume <id>
  "Say PANDA…"` → answered `PANDA OTTER-55` while the TUI stayed alive; **the TUI rendered that turn live**, and the
  next question typed in the TUI ("quote my previous message") answered with the PANDA message. Plain
  `codex exec resume <id>` in the same situation fails with `active writer`. ✅
- On TUI exit it prints "Disconnected from this task. Any running work continues" — the daemon owns the threads,
  TUIs are just viewers/editors.

**Recommended README change (Codex adapter):** use the app-server daemon (WebSocket JSON-RPC) for Codex instead of
`codex exec resume`: headless turns, live streaming for the "watch" panel, exact quota, and the user can open
`codex resume <id>` at any time on the same thread with no lock fight and no pre-warm. (Protocol is marked
experimental → isolate in the adapter.) Ask the same question of Claude (`--input-format stream-json` / SDK) and
agy in phase 1: if they have a server mode, same pattern.

## 5. Extra: Claude with the TUI open during a headless turn — stale TUI + forked transcript ⚠
TUI `claude --resume S` open in a PTY; 10 s later `claude -p --resume S "Say GIRAFFE"` → answered `GIRAFFE` (no
lock, no error). The TUI **never showed** that turn, and its next turn ("quote my previous message") answered from
its own stale context. In the transcript both the headless `GIRAFFE` turn and the TUI's turn have the **same
`parentUuid`** → the session **forked silently**; whichever leaf is newest wins the next `--resume`, the other
branch disappears from the conversation.
**Consequence for the design (confirms the README caveat, now measured):** for Claude (and probably agy, which also
has no lock) the app must enforce "one writer per session": while a worker's window is open, the leader's tasks go
*through that PTY* (or wait), and the window is closed/respawned before headless calls resume. Codex solves this
natively via its daemon (section 4). Phase 1 should check whether Claude's `--input-format stream-json` long-lived
process (or the Agent SDK) can play the daemon role.

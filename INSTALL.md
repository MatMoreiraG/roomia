# Installing roomia

roomia runs several AI coding CLIs on one project at once: one leader delegates jobs to the others, each in its own checkout. This guide gets you from a fresh machine to a first delegated call.

Linux only for now. It is tested on Arch Linux with Hyprland, and about 90% of the testing uses Claude Code as the leader. Other distributions and other leaders should work but have had much less use. macOS and Windows are not supported yet.

## What you need

### Required

- **Linux.** The only supported platform.
- **Rust 1.88 or newer (stable).** The workspace uses edition 2024 and let-chains. CI builds with `stable`; there is no pinned toolchain file. Install with [rustup](https://rustup.rs) or your distro's package.
- **git.** Job checkouts are Git worktrees and the room keeps its own state in files.
- **bubblewrap (`bwrap`) on Linux.** Headless calls are wrapped in it by default: it unshares user and PID namespaces, mounts the workspace and room with the right read/write split, and hides credential folders (`~/.ssh`, `~/.gnupg`, cloud and CLI credential dirs) from called agents. Roomia looks for it at the fixed path `/usr/bin/bwrap`, so it must be installed there.
  - Arch: `pacman -S bubblewrap`
  - Debian/Ubuntu: `apt install bubblewrap`

  It needs unprivileged user namespaces. On Ubuntu 24.04, AppArmor can block them; CI sets `kernel.apparmor_restrict_unprivileged_userns=0` for this. Containers need `--privileged` or the equivalent.

- A C toolchain (`gcc`, `make`) is needed to build the dependencies.

### For the desktop app

The app is a separate workspace in `app/` and builds GPUI (Zed's UI framework). It links against system libraries for Wayland/X11, fonts and input. CI installs exactly these on Ubuntu:

```sh
sudo apt-get install -y \
  libfontconfig-dev libfreetype-dev libwayland-dev \
  libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev libx11-xcb-dev
```

plus `pkg-config`. To run the built binary you need the runtime libraries instead: `libfontconfig1`, `libfreetype6`, `libwayland-client0`, `libxcb1`, `libxkbcommon0`, `libxkbcommon-x11-0`, `libx11-xcb1`.

Arch equivalents: `pacman -S fontconfig freetype2 wayland libxcb libx11 libxkbcommon pkgconf`.

The renderer uses wgpu, so you also need a working Vulkan (or GL fallback) driver for your GPU — on Arch that is typically `vulkan-icd-loader` plus your vendor's driver (for example `vulkan-mesa-implicit-layers` / `mesa` for Intel and AMD). The app reads the driver's manifests under `/usr/share/vulkan/icd.d` to pick the right GPU.

The core and CLI do not need any of this; you can skip the app entirely.

### Optional: the agent CLIs

roomia drives the official CLIs with your own logins. It finds each one on `PATH` by name:

| Agent in roomia | Executable on PATH | What it runs |
| --- | --- | --- |
| `claude` | `claude` | `claude -p` (Claude Code) |
| `codex` | `codex` | `codex exec` |
| `agy` | `agy` | headless `agy -p` (Antigravity / Gemini) |
| `opencode` | `opencode` | `opencode run`, including free models |
| `copilot` | `copilot` | `copilot -p` |
| `cursor` | `agent` (`cursor-agent` is the same program) | `agent -p` |
| `devin` | `devin` | `devin -p` |
| `local` | `opencode` plus `llm-local` | a local model through OpenCode |

Install and sign in to each CLI the way its own docs say. roomia never reads their credential files.

You need **at least one leader CLI** to do anything useful: `claude`, `codex`, `agy`, `opencode` or `copilot` can all lead a room through `roomia lead`. `cursor` and `devin` only take delegated calls and cannot lead. `local` needs a running `llm-local` server (`llm-local ok` / `http://127.0.0.1:8085/health`); override the helper with `ROOMIA_LOCAL_CTL`.

Cursor and Devin count as installed only when their CLI is on PATH *and* logged in (`agent status` / `devin auth status` exit 0).

## Build and install

### Core and CLI

From the repo root:

```sh
cargo build --release
```

The binary is `target/release/roomia`. To put it on your PATH:

```sh
install -Dm755 target/release/roomia ~/.local/bin/roomia
```

(`~/.local/bin` must be on your PATH; or use `cargo install --path crates/roomia-cli` and let cargo place it.)

### Desktop app

The app is its own workspace, excluded from the root one, so build it with `--manifest-path`:

```sh
cargo build --release --manifest-path app/Cargo.toml -p roomia-app
```

The binary lands in `app/target/release/roomia-app`. Run it with:

```sh
cargo run --release --manifest-path app/Cargo.toml -p roomia-app -- --room /path/to/project
```

or the built binary directly. The app finds `roomia` next to itself first, then on `PATH`; pass `--roomia /path/to/roomia` to be sure. `roomia-app --help` lists the flags (`--room`, `--theme`, `--exit-after-ms`, ...).

### Tests

```sh
cargo test --all                                        # core + CLI
cargo test --manifest-path app/Cargo.toml               # app with GUI
cargo test --manifest-path app/Cargo.toml --no-default-features  # app without GUI
```

CI also runs `cargo fmt --all --check` and `cargo clippy --all-targets -- -D warnings` on stable. Tests that need bubblewrap's user namespaces probe it first and skip when the kernel or container blocks them.

## First run

The shortest path, using Claude Code as the leader. Run everything from your project folder.

1. Create the room. `init` asks whether to trust the workspace; answer yes for your own project.

   ```sh
   /path/to/roomia init
   ```

   This makes `./.roomia` (or `./room` if it exists). `--room DIR` overrides the room location everywhere; without it roomia uses `./room` or the nearest `.roomia` above the current folder.

2. Check what roomia sees:

   ```sh
   /path/to/roomia quota
   ```

3. Give your leader CLI the roomia MCP server. For Claude Code the easiest path is `roomia lead`, which starts an interactive Claude session with the server configured (and registers the finished-job channel on Claude Code 2.1.80+):

   ```sh
   /path/to/roomia lead claude
   ```

   To wire Claude Code yourself instead:

   ```sh
   claude mcp add roomia -- /path/to/roomia --room /path/to/.roomia mcp
   ```

   and set `MCP_TOOL_TIMEOUT=660000` in the environment for slow calls. For Codex, add to `~/.codex/config.toml`:

   ```toml
   [mcp_servers.roomia]
   command = "/path/to/roomia"
   args = ["--room", "/path/to/.roomia", "mcp"]
   tool_timeout_sec = 660
   ```

   For Antigravity and Copilot, `roomia lead agy` and `roomia lead copilot` register the MCP server and load the room’s startup cards through session-local rules. The [MCP notes](crates/NOTES.md#mcp) cover Claude Code’s instruction length setting and the Codex startup and compaction hook.

4. Make a first call. From your shell:

   ```sh
   /path/to/roomia call auto "summarize the README in one paragraph" --plan none --reason "standalone: first smoke test"
   ```

   or from inside the leader session, ask it to use the roomia tools — `call_agent` needs a `plan`, so a standalone job uses `"plan": "none"` with a reason starting `standalone: <why>`.

   `roomia call auto` routes to the best installed agent; name one explicitly (`roomia call claude ...`) to pick. Writing jobs get their own git worktree by default; results go through a merge queue that runs your `[tests]` commands.

Other commands worth knowing early: `roomia jobs` (chairs and queue), `roomia job 3` (one job), `roomia status`, `roomia route "task"`, `roomia agents` (roles), `roomia agents --manual claude` (what the leader is told about each agent), `roomia quota`, `roomia cost`, `roomia lead --help` for resume/fork.

## Not verified

Things this guide could not confirm from the code alone:

- `roomia --version` does not exist: the CLI has no version flag, only `--help`. For a bug report, give the git commit or build date instead.
- Whether Arch's `libxkbcommon` package includes the `libxkbcommon-x11` library the app links. If the app fails to start on Arch, check `pacman -Ql libxkbcommon | grep x11` and install whatever provides it.
- Manual MCP registration snippets for OpenCode and Copilot: `roomia lead` configures both automatically (`OPENCODE_CONFIG_CONTENT` and `--additional-mcp-config`), but the docs only give the exact file format for Claude Code, Codex and Gemini/agy.
- The exact interactive flags of each agent CLI (`claude -p`, `codex exec`, `agy -p`, `opencode run`, `copilot -p`, `agent -p`, `devin -p`) are taken from the adapters and NOTES.md, which records they were checked against each CLI's `--help` at the versions listed there — not re-verified here.
- Debian package names for the app's *runtime* libraries are inferred from the CI `-dev` packages; only the `-dev` list is confirmed by CI.

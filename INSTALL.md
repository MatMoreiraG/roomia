# Installing roomia

## Quick start for a newcomer

The shortest path on Ubuntu or Debian, reusing the README's commands. The full guide, with every distribution and the details, is below.

1. Install Rust 1.89 or newer with rustup, and the system packages the README lists:

   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   . "$HOME/.cargo/env"
   sudo apt-get install -y git bubblewrap curl build-essential
   ```

2. bubblewrap is required, not optional. On Ubuntu 24.04 it also needs unprivileged user namespaces, which AppArmor blocks by default:

   ```bash
   sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
   ```

3. Clone the repository and build:

   ```bash
   git clone https://github.com/MatMoreiraG/roomia.git
   cd roomia
   cargo build --release -p roomia-cli -p roomia-plugin-host
   cargo build --release --manifest-path app/Cargo.toml   # optional: the desktop app
   ```

4. Put the binaries on your PATH. The status line, the MCP server and the app all look for `roomia` on PATH:

   ```bash
   install -Dm755 target/release/roomia ~/.local/bin/roomia
   install -Dm755 target/release/roomia-plugin-host ~/.local/bin/roomia-plugin-host
   install -Dm755 app/target/release/roomia-app ~/.local/bin/roomia-app
   ```

   Skip the `roomia-app` line if you did not build the app. `~/.local/bin` must be on your PATH.

5. Install and log in to at least one agent CLI, such as Claude Code or Codex.

6. From your project folder, which must already be a git repository, run:

   ```bash
   roomia init
   ```

roomia runs several AI coding CLIs on one project at once: one leader delegates jobs to the others, each in its own checkout. This guide takes you from a fresh machine to a first delegated call. Pick the path for your system, follow its steps in order, then continue with "First run".

Linux is the main platform for now. It is tested on Arch Linux with Hyprland, and about 90% of the testing uses Claude Code as the leader. Other distributions and other leaders should work but have had much less use. Windows support is new and checked only in CI so far (see "Path C: Windows"). macOS is not supported yet; "Path D: macOS" installs what is there.

What you are setting up:

- The core and the CLI (`roomia`). This is all you need to use roomia from a terminal.
- The desktop app (`roomia-app`). Optional, and still early. It is a separate workspace in `app/` that builds GPUI (Zed's UI framework).
- At least one agent CLI, such as Claude Code, to lead a room. See "The agent CLIs" below.
- Git, from your system's packages. roomia runs Git outside the sandbox, so it takes it only from the system's program folders (`/usr/bin`, Homebrew, Nix profiles; Git for Windows' own folders), never from PATH, where an agent's writable folder could hold another `git`. `ROOMIA_GIT` set to Git's full path picks another one. The other helpers roomia runs itself (`gh` for the Copilot quota, `curl`, `wl-copy`/`xclip`, `xdg-open`, `ps`, `stty`) come from the same folders plus `/snap/bin` and `~/.local/bin`; on Windows also `System32` and the folders winget, the GitHub CLI installer, Scoop and Chocolatey use.

Requirements in short:

- Rust 1.89 or newer (stable). The workspace uses edition 2024.
- git. Job checkouts are Git worktrees.
- On Linux, bubblewrap, installed at `/usr/bin/bwrap`. It is required, not optional. Headless calls run inside it by default: it unshares user and PID namespaces, mounts the workspace and room with the right read/write split, and hides credential folders (`~/.ssh`, `~/.gnupg`, cloud and CLI credential dirs) from called agents. roomia calls the fixed path `/usr/bin/bwrap`, so it must be there. The sandbox hides `/run` and the session bus. Copilot and agy keep their login in the desktop keyring and reach it through `xdg-dbus-proxy`. Install it if you use those CLIs. README's "Your logins" says what they can reach.
- A C toolchain (`gcc` and `make`) to build the dependencies.
- Network access. Cargo downloads the crates, and the app build also fetches GPUI from a git revision (`app/Cargo.toml`), so the first app build needs network too.

## Path A: Arch Linux

The short way is the package in this repository. It builds the CLI and the app together, installs both, and pulls in the system packages itself. `makepkg -si` asks for sudo to install them.

```sh
git clone https://github.com/MatMoreiraG/roomia.git
cd roomia/packaging/aur
makepkg -si
```

The package is not on the AUR yet. The steps below build it by hand and also work on any Arch based system.

1. Install the system packages. These are the ones CI installs on Arch:

   ```sh
   sudo pacman -Syu git bubblewrap curl gcc make
   ```

2. Install Rust with rustup (the same way CI does), then load its environment:

   ```sh
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   . "$HOME/.cargo/env"
   rustc --version
   ```

   The version must be 1.89 or newer. Whether Arch's own `rust` package is enough was not checked here.

3. Clone the repo:

   ```sh
   git clone https://github.com/MatMoreiraG/roomia.git
   cd roomia
   ```

4. Build the core and the CLI:

   ```sh
   cargo build --release
   ```

   The binaries are `target/release/roomia` and `target/release/roomia-plugin-host`.

5. Optional, for the desktop app: install its libraries. Not verified: CI only tests the Ubuntu package names, so this Arch list is an equivalent and has not been proven:

   ```sh
   sudo pacman -S fontconfig freetype2 wayland libxcb libx11 libxkbcommon libxkbcommon-x11 pkgconf
   ```

   The app also needs a working Vulkan (or GL fallback) driver for your GPU. On Arch that is typically `vulkan-icd-loader` plus your vendor's driver (for example `mesa` with `vulkan-intel` or `vulkan-radeon`; these package names were not verified). The app reads the driver's manifests under `/usr/share/vulkan/icd.d` to pick the right GPU.

6. Optional, build the desktop app. This needs network, because it fetches GPUI from git. It is its own workspace, so use `--manifest-path`:

   ```sh
   cargo build --release --manifest-path app/Cargo.toml -p roomia-app
   ```

   The binary is `app/target/release/roomia-app`.

   A package manager that builds this for you can set `ROOMIA_PACKAGE_MANAGER=NAME` (for example `pacman`) on the build; the About page's disabled Update button then says updates are handled by NAME instead of "Coming later" (`packaging/aur/NOTES.md`).

7. Put the binaries on your PATH. The app looks for `roomia` next to itself first, then on PATH, so install them into the same folder:

   ```sh
   install -Dm755 target/release/roomia ~/.local/bin/roomia
   install -Dm755 target/release/roomia-plugin-host ~/.local/bin/roomia-plugin-host
   install -Dm755 app/target/release/roomia-app ~/.local/bin/roomia-app
   ```

   Skip the `roomia-app` line if you did not build the app. `~/.local/bin` must be on your PATH (check with `echo $PATH`); the status line and the MCP server also call `roomia` by name. For the CLI alone you can run `cargo install --path crates/roomia-cli` and `cargo install --path crates/roomia-plugin-host` instead; cargo places them in `~/.cargo/bin`, which must be on your PATH too.

8. Check that it works:

   ```sh
   roomia --version
   roomia --help
   ```

9. Install and sign in to at least one agent CLI (see "The agent CLIs"), then go to "First run".

## Path B: Ubuntu 24.04

1. Install the system packages. `bubblewrap` is what CI installs on Ubuntu. `git`, `curl` and `build-essential` (the C toolchain) are the names CI uses on Debian:

   ```sh
   sudo apt-get update
   sudo apt-get install -y git bubblewrap curl build-essential
   ```

2. Allow bubblewrap to create user namespaces. Ubuntu 24.04 blocks this through AppArmor, and without it sandboxed calls fail. This is the setting CI uses:

   ```sh
   sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
   ```

   That lasts until the next reboot. To keep it, put it in a file under `/etc/sysctl.d/` and reload:

   ```sh
   echo 'kernel.apparmor_restrict_unprivileged_userns = 0' | sudo tee /etc/sysctl.d/60-roomia-userns.conf
   sudo sysctl --system
   ```

   Be aware that this relaxes a protection for the whole system, not only for roomia: every program can then create unprivileged user namespaces. Check with `cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns`, which must print `0`, also after a reboot. Not verified: that the file name above is read after every distro file that sets the same key.

   Inside a container you need `--privileged` or the equivalent.

3. Install Rust with rustup. Do not rely on the rustc from Ubuntu's own packages: it may be older than the 1.89 this workspace needs (not checked here), and rustup is the safe path:

   ```sh
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   . "$HOME/.cargo/env"
   rustc --version
   ```

   The version must be 1.89 or newer.

4. Clone the repo:

   ```sh
   git clone https://github.com/MatMoreiraG/roomia.git
   cd roomia
   ```

5. Build the core and the CLI:

   ```sh
   cargo build --release
   ```

   The binaries are `target/release/roomia` and `target/release/roomia-plugin-host`.

6. Optional, for the desktop app: install its development libraries. This is the list CI installs on Ubuntu:

   ```sh
   sudo apt-get install -y \
     libfontconfig-dev libfreetype-dev libwayland-dev \
     libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev libx11-xcb-dev
   ```

   Also install `pkg-config` if it is missing. Not verified: CI does not list it, because the runner image already has it.

   The app also needs a working Vulkan (or GL fallback) driver for your GPU. The exact packages for your card were not verified. The app reads the driver's manifests under `/usr/share/vulkan/icd.d` to pick the right GPU.

7. Optional, build the desktop app. This needs network, because it fetches GPUI from git. It is its own workspace, so use `--manifest-path`:

   ```sh
   cargo build --release --manifest-path app/Cargo.toml -p roomia-app
   ```

   The binary is `app/target/release/roomia-app`.

   A package manager that builds this for you can set `ROOMIA_PACKAGE_MANAGER=NAME` (for example `apt`) on the build; the About page's disabled Update button then says updates are handled by NAME instead of "Coming later" (`packaging/aur/NOTES.md`).

8. Put the binaries on your PATH. The app looks for `roomia` next to itself first, then on PATH, so install them into the same folder:

   ```sh
   install -Dm755 target/release/roomia ~/.local/bin/roomia
   install -Dm755 target/release/roomia-plugin-host ~/.local/bin/roomia-plugin-host
   install -Dm755 app/target/release/roomia-app ~/.local/bin/roomia-app
   ```

   Skip the `roomia-app` line if you did not build the app. `~/.local/bin` must be on your PATH (check with `echo $PATH`; open a new login shell if the folder was just created); the status line and the MCP server also call `roomia` by name. For the CLI alone you can run `cargo install --path crates/roomia-cli` and `cargo install --path crates/roomia-plugin-host` instead; cargo places them in `~/.cargo/bin`, which must be on your PATH too.

9. Check that it works:

   ```sh
   roomia --version
   roomia --help
   ```

10. Install and sign in to at least one agent CLI (see "The agent CLIs"), then go to "First run".

## Other distributions

The build steps are the ones in Path B, from step 3 on: rustup, clone, `cargo build --release`, put the binaries on PATH. The AppArmor setting in step 2 of Path B is for Ubuntu 24.04. The packages CI installs are:

- Debian stable: `sudo apt-get install -y git bubblewrap curl ca-certificates build-essential procps`.
- Fedora: `sudo dnf install -y git bubblewrap curl gcc make tar gzip procps-ng /usr/bin/script`. The last entry is a file path; dnf installs the package that owns it (`util-linux`).

For the desktop app, Debian uses the same development libraries as Ubuntu (step 6 of Path B). CI does not build the app on other systems.

## Path C: Windows

On Windows the senior role runs inside [roomwrap](https://github.com/MatMoreiraG/roomwrap), a bubblewrap for Windows: the agent sees your home read-only, with credential folders hidden, and writes only to its own checkout. The installer script sets up the CLI, the plugin host, the desktop app (with a roomia shortcut in the Start menu; `-SkipApp` leaves the app out) and roomwrap together. The app on Windows is early: starting a leader from it does not work yet.

1. Install Git for Windows (https://git-scm.com/download/win) and Rust with rustup (https://rustup.rs). rustup asks for the Visual Studio C++ build tools; accept them. Open a new terminal afterwards, so both are on PATH. roomia runs Git from Git for Windows' own folder (`Program Files\Git`, your user's `Programs\Git`, or Scoop's), not the first `git` on PATH; set `ROOMIA_GIT` to the full path of `git.exe` to use another.

2. Clone the repo and run the installer from it:

   ```powershell
   git clone https://github.com/MatMoreiraG/roomia.git
   cd roomia
   powershell -ExecutionPolicy Bypass -File packaging\windows\install.ps1
   ```

   It builds and installs `roomia.exe` and `roomwrap.exe` into cargo's bin folder (usually `%USERPROFILE%\.cargo\bin`), so roomia finds roomwrap next to itself. roomwrap is built from a fixed commit the script was tested with; `-RoomwrapRev` takes another full commit hash or a release tag, never a branch (a tag can still be moved, so a commit is safer).

3. At the end it shows one Windows administrator prompt, that does what `roomwrap --allow-loopback` does with Windows' own `CheckNetIsolation`, so nothing built on your machine runs as an administrator. That lets agents in the sandbox reach `localhost`, such as a dev server or a local model. If you decline, everything else still works; you can run that command later from an elevated prompt. `-SkipLoopback` skips the step.

4. Check that it works:

   ```powershell
   roomia --version
   ```

5. Install and sign in to at least one agent CLI (see "The agent CLIs"), then go to "First run".

The first senior call, or OpenCode model list or usage reading, on a machine can take a while, because roomwrap grants its sandbox read access to your profile once. Programs installed outside your home and Windows' own folders are not visible inside the sandbox.

## Path D: macOS

macOS is not supported yet. CI builds and tests roomia there, but runs no test with the real sandbox.

Delegated calls run inside [roomwrap](https://github.com/MatMoreiraG/roomwrap), which uses a macOS Seatbelt profile. It is required, and without it every delegated call fails.

1. Install the command line tools (`xcode-select --install`) and Rust with rustup (https://rustup.rs). Open a new terminal afterwards.

2. Clone the repo and run the installer from it:

   ```sh
   git clone https://github.com/MatMoreiraG/roomia.git
   cd roomia
   sh packaging/macos/install.sh
   ```

   It builds and installs `roomia`, `roomia-plugin-host`, the desktop app `roomia-app` and `roomwrap` into cargo's bin folder (usually `~/.cargo/bin`), and adds `~/Applications/roomia.app`, meant to start that `roomia-app` from Finder or Spotlight. It goes through your login shell, so the app sees the PATH your `~/.zprofile` sets, where your agent CLIs are. `--skip-app` leaves the app and `roomia.app` out; the app takes the longest to build. Running the script again upgrades all of them and replaces `roomia.app`, but never a `roomia.app` it did not make. To remove the app, delete `~/Applications/roomia.app` and `roomia-app` from cargo's bin folder. The app and `roomia.app` have only been checked in CI, not on a real Mac yet. roomia looks for `roomwrap` next to its own executable, then in the system's program folders (such as `/opt/homebrew/bin` and `/usr/local/bin`), never on `PATH`. If you move `roomia`, move `roomwrap` with it. roomwrap is built from a fixed commit; `ROOMWRAP_REV` takes another full commit hash.

3. Check that it works:

   ```sh
   roomia --version
   ```

4. Install and sign in to at least one agent CLI (see "The agent CLIs"), then go to "First run".

Known limit: the sandbox has no access to the Keychain. A CLI that keeps its login only there, which includes Claude Code by default, is expected to report that it is logged out when roomia calls it (not verified on a Mac). Leading with it through `roomia lead` is not sandboxed and is not affected.

## Running the app

Point it at your project:

```sh
roomia-app --room /path/to/project
```

The app finds `roomia` next to itself first, then on `PATH`; pass `--roomia /path/to/roomia` to be sure. `roomia-app --help` lists the flags (`--room`, `--theme`, `--exit-after-ms`, ...). From the repo you can also run `cargo run --release --manifest-path app/Cargo.toml -p roomia-app -- --room /path/to/project`.

The graphics card comes from the `render.gpu` setting: `auto` (the default), `integrated` or `discrete`.

## The agent CLIs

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
| `local` | `opencode`, plus an optional helper | a local model through OpenCode |

Install and sign in to each CLI the way its own docs say. roomia never reads their credential files.

You need at least one leader CLI to do anything useful: `claude`, `codex`, `agy`, `opencode`, `copilot` or `devin` can all lead a room through `roomia lead`. `cursor` only takes delegated calls and cannot lead.

The `local` agent is optional; skip it unless you want to run a model on your own machine. It drives OpenCode against a local server you set up yourself; [docs/local-models.md](docs/local-models.md) has the steps and what roomia checks. roomia can also use a control command that starts and stops the server (`llm-local` by default, `ROOMIA_LOCAL_CTL` to name another). That command is not part of roomia: write or pick your own. Without it, roomia never starts or stops a server.

Cursor and Devin count as installed only when their CLI is on PATH and logged in (`agent status` / `devin auth status` exit 0).

## Tests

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
   roomia init
   ```

   This makes `./.roomia` (or `./room` if it exists). `--room DIR` overrides the room location everywhere; without it roomia uses `./room` or the nearest `.roomia` above the current folder.

   The folder must already be a git repository, because roomia gives each chair its own git worktree. roomia never runs `git init` for you. On a folder with no repository, `init` stops with an error and creates no room files; run `git init && git add -A && git commit -m "first commit"` there and try again. The app's New room checks the same.

2. Check what roomia sees:

   ```sh
   roomia quota
   ```

3. Give your leader CLI the roomia MCP server. For Claude Code the easiest path is `roomia lead`, which starts an interactive Claude session with the server configured (and registers the finished-job channel on Claude Code 2.1.80+):

   ```sh
   roomia lead claude
   ```

   To wire Claude Code yourself instead:

   ```sh
   claude mcp add roomia -- /path/to/roomia --room /path/to/.roomia mcp
   ```

   A running Claude Code session does not see a server added with `claude mcp add`. Start a new session or restart it after registering; `roomia lead` starts a leader session that already has the server, so it is the way around it. Then set `MCP_TOOL_TIMEOUT=660000` in the environment for slow calls. For Codex, add to `~/.codex/config.toml`:

   ```toml
   [mcp_servers.roomia]
   command = "/path/to/roomia"
   args = ["--room", "/path/to/.roomia", "mcp"]
   tool_timeout_sec = 660
   ```

   For Antigravity and Copilot, `roomia lead agy` and `roomia lead copilot` register the MCP server and load the room’s startup cards through session-local rules. agy stops a tool call after three minutes, so `roomia lead agy` registers the server with a 180 s call limit: `call_agent` and `job_continue` then start jobs in the background even when asked to wait. For Devin, register the roomia MCP server with `devin mcp add` and start the leader with `roomia lead devin`; a Devin leader waits for mail with the blocking `awaitmail` (or `roomia mail await` in the foreground), because a background shell finishing does not start a new turn in Devin. The [MCP notes](crates/NOTES.md#mcp) cover Claude Code’s instruction length setting and the Codex startup and compaction hook.

4. Make a first call. From your shell, run this once to get the model menu (without `--model` nothing starts):

   ```sh
   roomia call auto "summarize the README in one paragraph" --read README.md --plan none --reason "standalone: first smoke test"
   ```

   A junior or senior call must declare the files it may edit, move or only read (`--edit`, `--move`, `--read`; MCP `access`). An intern call needs none.

   or from inside the leader session, ask it to use the roomia tools. `call_agent` takes an optional `plan`; a standalone job leaves it out.

   Pick a row and run the command the menu prints for it, which names the agent and the `--model` and keeps your task. Add `--plan none` and `--reason` as above. Writing jobs get their own git worktree by default; results go through a merge queue that runs your `[tests]` commands.

For Rust projects, the merge gate runs a plain `cargo test` command through [cargo-nextest](https://nexte.st) when it is installed (optional, Linux and macOS; `cargo install --locked cargo-nextest`), so tests run side by side.

Other commands worth knowing early: `roomia jobs` (chairs and queue), `roomia job 3` (one job), `roomia status`, `roomia route "task"`, `roomia agents` (roles), `roomia agents --manual claude` (what the leader is told about each agent), `roomia quota`, `roomia cost`, `roomia lead --help` for resume/fork.

If a sandboxed call fails on Ubuntu with a bubblewrap error, roomia prints a hint when AppArmor is the cause. The fix is step 2 of Path B.

## Not verified

Things this guide could not confirm from the code alone:

- The Arch package list for the app and the Vulkan driver package names. Only the Ubuntu `-dev` list is confirmed by CI.
- Whether Ubuntu 24.04's own `rustc` package is new enough. Use rustup.
- Whether the `/etc/sysctl.d/` file name used above is read after every distro file that sets the same key.
- Runtime library names for the app when you copy the binary to another machine (`libfontconfig1`, `libfreetype6`, `libwayland-client0`, `libxcb1`, `libxkbcommon0`, `libxkbcommon-x11-0`, `libx11-xcb1`). They are inferred from the CI `-dev` packages.
- Manual MCP registration snippets for OpenCode and Copilot: `roomia lead` configures both automatically (`OPENCODE_CONFIG_CONTENT` and `--additional-mcp-config`), but the docs only give the exact file format for Claude Code, Codex and Gemini/agy.
- The exact interactive flags of each agent CLI (`claude -p`, `codex exec`, `agy -p`, `opencode run`, `copilot -p`, `agent -p`, `devin -p`) are taken from the adapters and NOTES.md, which records they were checked against each CLI's `--help` at the versions listed there. They were not re-verified here.

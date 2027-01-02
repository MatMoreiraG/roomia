# roomia

[Website](https://roomia.dev) · [Documentation](docs/how-it-works.md)

roomia is a desktop app and CLI that orchestrates coding agents on one Git repository. A leader agent delegates jobs to Claude Code, Codex, Copilot, OpenCode, Antigravity, Cursor, Devin or a local model, each driven through its own official CLI.

<!-- screenshot after the visual revamp -->

Whatever you pay, the credits run out sooner than you would like. A lot of them go on work that does not need your best model: reading files, running builds, writing docs and small fixes.

Each call picks an agent, model and effort, and roomia tracks every account's quota and stops at the cap you set. Design and review stay with the leader; the rest can go to cheaper models or free ones, up to 1.5B free tokens a month from the providers you connect.

Jobs run in parallel, each in its own Git worktree and sandbox. A merge queue runs your tests and lands what passes as a commit; a failure goes back to the same agent session. Decisions and job reports are saved as linked notes in the project, so a new leader picks up from there.

Use the desktop app, or run `roomia lead claude` in your own terminal and roomia attaches to that session as an MCP server. It never asks for a password or API key.

## Install

You need Git, [Rust](https://rustup.rs) 1.89 or newer and at least one agent CLI, installed and signed in.

### Linux

Packages on Arch:

```bash
sudo pacman -S git bubblewrap curl gcc make xdg-dbus-proxy fontconfig freetype2 wayland libxcb libx11 libxkbcommon libxkbcommon-x11 pkgconf
```

Packages on Ubuntu and Debian:

```bash
sudo apt-get install git bubblewrap curl build-essential xdg-dbus-proxy pkg-config libfontconfig-dev libfreetype-dev libwayland-dev libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev libx11-xcb-dev
```

On Ubuntu 24.04, bubblewrap also needs `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`, which relaxes a protection for the whole system.

Build and install:

```bash
git clone https://github.com/MatMoreiraG/roomia.git
cd roomia
cargo build --release -p roomia-cli -p roomia-plugin-host
cargo build --release --manifest-path app/Cargo.toml
install -Dm755 -t ~/.local/bin target/release/roomia target/release/roomia-plugin-host app/target/release/roomia-app
```

### Windows

With Git for Windows and Rust installed:

```powershell
git clone https://github.com/MatMoreiraG/roomia.git
cd roomia
powershell -ExecutionPolicy Bypass -File packaging\windows\install.ps1
```

### macOS

With the command line tools (`xcode-select --install`) and Rust installed:

```bash
git clone https://github.com/MatMoreiraG/roomia.git
cd roomia
sh packaging/macos/install.sh
```

## First run

In your project, which must be a Git repository:

```bash
roomia init
roomia lead claude
```

Or open the desktop app with `roomia-app`.

## Documentation

- [How roomia works](docs/how-it-works.md): delegation, roles, quota, the sandbox, the vault and the merge queue
- [Full install guide](INSTALL.md): other distributions and troubleshooting
- [roomia.dev](https://roomia.dev)

## Contributing

Bug reports and ideas are welcome in the [issues](https://github.com/MatMoreiraG/roomia/issues).

## License

[GPL-3.0](LICENSE)

The desktop app embeds the Inter Tight font, under the [SIL Open Font License](app/roomia-app/assets/fonts/inter-tight/OFL.txt).

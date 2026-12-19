# `profile`

Purpose: a profile is a named set of room settings that a new room is made from (#67). It is one
TOML file, `profiles/NAME.toml` under `quota::config_root()` (`$XDG_CONFIG_HOME/roomia` or
`~/.config/roomia`), plus the built-in `STANDARD` shipped as `profiles/standard.toml`. A profile
holds every room setting: `description`, `agents`, the room.toml tables in `ROOM_TABLES` (including
`[workspace] path`, `[tests]`, `[posture] leader`, `[limits.AGENT]`) and one `[routing.AGENT]`
table per agent. It must not name three things: `profile` (the room's own link), `languages` (the
room's test-command approvals and proposals) and `admission` (this machine's memory reserve).
The submodules `setup`, `leader`, `custom` and `fields` hold the questionnaire, leader-change log,
room-vs-profile comparison and Room-tab field list.

## The parts

- `STANDARD` is the built-in profile name; `ROOM_TABLES` lists the room.toml tables a profile may
  set; `LEADER_MAY_CHANGE` is the key that marks settings the leader may change later.
- `valid_name(name) -> bool` accepts a non-empty name of at most 64 bytes that starts with a lowercase letter or digit and otherwise uses lowercase letters, digits, `-` and `_`.
  `dir() -> Result<PathBuf>` is the profiles folder.
- `Source` says where a profile's text came from: `Builtin` or `File(PathBuf)`. `read(name) -> Result<(Source, String)>`
  returns the text without checking its settings; it still refuses an invalid name and a missing file.
- `Profile` is a checked profile: `name`, `source`, `description`, `agents` (`None` means every
  built-in agent) and `leader_may_change`. Its `room` and `routing` tables are private; callers use
  `room_value(setting)`, `routing_value(agent, key)` and `leader_may_change(setting)`.
- `Entry` and `State` describe a listed profile: name, source, description and, for `State`, a
  `valid` flag and a `reason`. `list()`, `list_in(dir)`, `states()` and `states_in(dir)` build them.
- `AccountDir` is a registered account (`service`, `dir`) that `render` resolves. `Rendered` is the
  pair of file texts a new room gets.
- `Check` is what `check(room)` found: `problems`, the loaded `profile`, and the room's `settings`.

## The order of events

1. A caller names a profile. `default_name()` is the `profile.default` from `settings.json` or
   `STANDARD`; `configured_default()` reads that field.
2. `Profile::load(name)` calls `read`, then `Profile::parse(name, source, text)`, which parses the
   TOML, pulls `description` and `agents` out, validates everything (below), runs the room settings
   through `check_room_settings`, checks the `leader_may_change` marks with `leader::check_marks`,
   and builds the checked `Profile`.
3. `render(room, account)` makes the files for a new room: it starts from `roles::ROOM_DEFAULTS`,
   appends a `[profile] name = "NAME"` pointer and the profile's room tables, and checks the result
   with `RoomPolicy::parse`. Then it starts from `route::DEFAULT_CONFIG`, resolves each named
   account through the `account` closure into `adapter` and `config_dir`, writes the profile's
   `[routing.AGENT]` values, and disables every built-in agent that `agents` leaves out.
4. `room_profile(text)` reads the link back out of a room.toml, as `profile = "NAME"` or
   `[profile] name = "NAME"`.
5. Before a room starts, `check(room)` runs every room configuration reader and loads the room's
   profile, collecting all problems instead of stopping at the first. The CLI adds
   `Profile::missing_agents`, which reports a listed agent that is not installed or not logged in.

## What it refuses, and why

- `read` refuses an invalid profile name and a missing file (it points at `roomia profile list`).
- `parse` refuses `profile`, `languages` and `admission` (each has a stored reason), an unknown
  top-level setting, and a room table that is not a table.
- `agents = []` is refused; a name that is not a valid agent, a name listed twice, a
  `[routing.AGENT]` for an agent missing from `agents`, and an `enabled = false` that contradicts
  `agents` are all refused.
- `[routing.AGENT] limits` is refused (use `[limits.ACCOUNT]`), and `[routing.AGENT] config_dir`
  is refused (name the account and let `roomia account` supply its directory).
- `leader::check_marks` refuses a mark naming a setting the profile does not set, one that is never
  offered (quota, folder trust, sandbox, commit or push permission, `[tests]`, the workspace path,
  `[posture] leader`), and one that is not a setting.
- `render` refuses a named account that is neither built-in nor given an adapter, and an account
  directory that is not UTF-8.
- `room_profile` refuses a `profile` value that is neither a string nor a `[profile]` table, a
  table without `name`, an unknown key, and a name that is not valid.

## One caller

```rust
fn files_for(
    name: &str,
    room: &Path,
    account: impl Fn(&str) -> anyhow::Result<Option<AccountDir>>,
) -> anyhow::Result<Rendered> {
    let profile = Profile::load(name)?;
    profile.render(room, account)
}
```

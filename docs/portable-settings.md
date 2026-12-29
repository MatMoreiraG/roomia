# Portable settings

Which roomia files can move to another machine, which need a path check first, and which must
stay local. Verified against the code; when this page and the code disagree, the code wins.

## Where the files live

roomia keeps four roots (`roomia_platform::dirs`):

- Config: `$XDG_CONFIG_HOME/roomia`, else `~/.config/roomia` (`%APPDATA%\roomia` on Windows).
  `quota::config_root` is the one resolver every reader uses.
- State: `$XDG_STATE_HOME/roomia`, else `~/.local/state/roomia`
  (`%LOCALAPPDATA%\roomia\state` on Windows). `state::base_path`.
- Cache: `$XDG_CACHE_HOME/roomia`, else `~/.cache/roomia` (`quota::cache_dir`).
- Plugin payloads and plugin storage use `dirs::data_dir()/roomia`
  (`~/.local/share/roomia` on Linux, `~/Library/Application Support/roomia` on macOS),
  split differently from the other three: `install::Paths` puts installed modules under
  `data/plugins` and `plugin-data` under `data/plugin-data`, but grants, plugin settings,
  `my_plugins.toml` and the marketplace cache under `config/plugins`
  (`install::Paths::from_roots`).

A room's own files (`room.toml`, `routing.toml`, `sessions.json`, `jobs/`, the vault,
`deliverables/`, `workers/`) live in the room folder — usually `.roomia/` inside the project,
or `room/`. Whether they travel is a question of the project's Git tracking and of copying
the folder on purpose, not of roomia: `.roomia/` is commonly gitignored (this repository
ignores `/.roomia/`), and a job worktree carries only tracked files. Copy the room folder
deliberately when moving a room; the path-valued keys inside it are covered under "Needs a
path check", and its runtime files under "Must stay local".

## Portable as-is

Copy the file; a missing file means defaults.

- `profiles/*.toml` — the user's profiles (`profile::dir`). The built-in `standard` profile
  ships with roomia and needs no copy. A copied profile works only where its `agents` are
  installed, and a profile may set `[workspace] path` for a new room — check it if absolute.
  Profiles refuse an agent's `config_dir`, so no login paths hide inside them.
- `theme.toml` and `themes/*.toml` — the app theme (`theme::default_path`,
  `theme::theme_files`). `settings.json`'s `theme_file` names one file inside `themes/`.
- `budgets.toml` — the per-account quota caps (`quota::limits::FILE_NAME`). Entries are keyed
  by account id, so the file only means something together with `accounts.json`; copy both or
  neither. The legacy `budgets` file and `budgets.bak` are migration leftovers — leave them.
- `names.json` — account display names, id to name (`names::Names`). Harmless without the
  matching accounts; stale entries simply never show.
- `graph-filters.toml` — the app's memory-graph filter choices (`state/graph_filter.rs`).
  Booleans and name lists only.
- `workers/` — the global worker folders (`worker_folders::global_dir`), one per role and any you
  add: instructions, permissions, MCP servers and skills every room can use. Content may still reference paths;
  skim before copying. Room-local `workers/` folders live in the room folder and move only
  when the room folder is copied.
- `plugins/<state_key>.toml` — one settings file per installed plugin origin
  (`plugin::settings::file_path`). Portable only together with the plugin reinstalled from
  the same source: the file name ends in the origin hash, and settings from another origin
  are never loaded (tested in `plugin::settings` tests). Values are plugin-defined and may
  hold paths.

## Needs a path check

The file is plain settings, but something inside names a location on this machine — or the
file only resolves when another file comes along. Copy it after reading those keys; a
relative or `~` path may still resolve differently.

- `settings.json` — the general settings: `profile.default`, `theme_file`, `language`,
  `startup`, `sidebar`, `poll`, `quota`, `jobs`, `close`, `leader`, `switch`, `terminal`,
  `render`, `editor`, `project_editor`, `profile`, `posture`, `chairs`,
  `above_default`, `model_permissions`, `statusline`, `on_finish`, `approvals`, `garden`.
  Most of it is portable, but `roomia_binary` (the roomia binary for leader starts, quota
  refresh and job cancel), `editor.command`, `project_editor` and command strings in the
  `terminal`, `render` or `posture` sections can name this machine; empty means "find it on
  `PATH`", which is the portable choice. `profile.default` only resolves when the named
  profile is copied too, and `theme_file` only when the named file in `themes/` comes along.
  Unknown keys survive every write (`SettingsFile::set`, tested in `tests/settings_compat.rs`
  and `tests/settings_revamp.rs`), so a newer file is safe to carry to an older roomia.
- `my_plugins.toml` (`plugin::list_file`) — the restore list, `[plugins] id = "source"`.
  Folder and archive sources are the canonical absolute path recorded at install
  (`local_origin`); only `https` archive URLs travel as-is. Rewrite local sources to a URL or
  a path that exists on the target, or the entry fails on restore. The file can hold a URL
  query token — restore hides it when printing but the file stores it, so do not publish it.
- `accounts.json` (`accounts::store`) — account id to `service`, `dir`, `auth`, `scoped`,
  `aliases`, `order`. `dir` and `aliases` are absolute paths to provider config folders.
  Prefer recreating accounts on the target with `roomia account add`/`link` over copying
  this file; if you copy it, every `dir` must exist at the same path.
- Room `room.toml` — lives in the room folder, which travels only when copied or tracked.
  `[workspace] path` accepts a relative path (preferred, resolved against the folder
  holding `.roomia`) or an absolute one; `[limits.ACCOUNT]` `until` deadlines are instants
  and fine. The `[profile] name` link needs the profile file copied too, and a room that
  differs from its profile is recorded in `profile-custom.toml`, which sits beside
  `room.toml`.
- Room `routing.toml` — same folder caveat as `room.toml`. `[AGENT].config_dir` names a
  login folder (relative to the room or absolute, `~` allowed; it must already exist,
  `route::resolve_config_dir`), and agent `args` or command templates may embed paths.
  `route::rebase_config_dirs` repairs these when the room folder itself moves; a move to
  another machine needs the same check by hand.
- `workers/*` contents — instructions, permission rules and MCP server entries may name
  absolute paths or commands that only exist on this machine.

## Must stay local

Credentials, consent records and machine state. Copying these would either leak logins,
pre-grant permissions the user never confirmed on the new machine, or point roomia at folders
that do not exist.

- `accounts/<name>/` folders and every linked account `dir` from `accounts.json` — provider
  sign-in state, including `.roomia-secret` where older versions saved a pasted token or key
  (`accounts::SAVED_SECRET`). Sign in again on the target (`roomia account` flows, or the
  CLI's own login). roomia source never reads these files for jobs; they are the agents'
  own login folders.
- `worker-logins/<account>/` (`worker_folders::login_dir`) — the worker CLI login state per
  account. Re-run the login on the target.
- `plugins/grants.toml` (`plugin::grants::FILE_NAME`) — consent records and marketplace
  leases, keyed by `id.origin` state key. Grants are per machine by design: a fresh install
  asks again, and dangerous permissions are always re-confirmed. Do not copy it; let
  `roomia plugin restore` or `roomia plugin install` collect consent again.
- `plugins/market/` — the verified marketplace feed cache and revocation/rollback state
  (`install::Paths::market`). Rebuilt by `roomia plugin market refresh`.
- Installed plugin payloads, `data/plugins/<id>/<version>/`, and `data/plugin-data/` — the
  `.wasm` modules are verified against the manifest hash at load, and plugin storage records
  are keyed by state key. Reinstall through `roomia plugin restore` (or `install` of an
  exported archive) instead of copying; copy `plugin-data` by hand only if a plugin's stored
  records matter and the state key will match.
- State folder (`$XDG_STATE_HOME/roomia`): `rooms/` registry entries hold absolute room paths
  (rebuilt when a room is opened or registered; `roomia rooms relink` repairs a moved room),
  `trusted.json` lists trusted workspace paths (re-trust deliberately on the target),
  `leaders/`, job and session runtime state, `sandbox-ack/`, `approved/` and the transient
  `call-approvals/` files.
- Cache folder (`$XDG_CACHE_HOME/roomia`): quota readings, burn history and
  `spend-without-job.jsonl`. All regenerate.
- `hardware.toml` — the app's performance file (`settings::HARDWARE_FILE`): `level`, `[auto]`
  bounds and `[custom]` pins tuned to this machine's GPU and RAM. Copying it to different
  hardware overspends or underuses the machine; leave the default or re-tune.
- `config.toml` / `config.toml.migrated` — the legacy settings file, archived on migration to
  `settings.json`. Superseded; nothing reads it for new values.
- Room runtime files — `sessions.json`, `jobs/`, locks and logs in the room folder: machine
  state describing this machine's runs. They move only if the room folder is copied, and
  even then they are history, not configuration — a fresh room rebuilds them.

## Restoring plugins on another machine

`roomia plugin restore [FILE]` (`plugin::cli::restore_interactive`) reads the plugin list —
`my_plugins.toml` by default, any TOML `[plugins]` table if a file is given — and installs
every listed plugin whose id is not already installed, including ids whose install is broken
(restoring over a broken plugin is not the command's decision). Each entry goes through the
normal interactive install: package header, permission summary, one consent question for the
common permissions, and a separate yes/no for every dangerous permission, plus the usual
origin-adoption checks. One entry that fails does not stop the others; the command exits
nonzero if any failed.

What restore does not carry over:

- Grants. `grants.toml` is never copied or implied; consent is collected again per plugin.
- Plugin settings files and `plugin-data` storage. Both are keyed by `id.origin`, and the
  origin is a hash of the source (`url-<sha256 of the URL>`, `folder-`/`archive-<sha256 of
  the canonical path>`), so a plugin reinstalled from a different path or URL gets a
  different state key and neither its settings file nor its grants apply.
- The marketplace cache; refresh it separately.

For an offline move, `roomia plugin export ID` writes `ID.tar.gz` in the current directory:
the manifest, module, declared data files and the commit pin, verified again at install. The
archive still installs as a fresh origin, so treat it like any other source — plan to
re-answer the permission prompts and re-check plugin settings.

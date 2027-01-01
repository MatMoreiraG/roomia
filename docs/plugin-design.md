# Roomia plugin system: design

Status: draft for the owner. Sources read: README.md (Safety, Your logins), docs/themes.md,
docs/languages.md, crates/NOTES.md. Decisions listed in the brief are taken as fixed and are not
argued here. Where this document guesses, it says so.

## 1. Goals and non-goals

Goals:

- A plugin is a folder: `manifest.toml`, one `.wasm` module, optional data files.
- Plugins run in an embedded WASM runtime (`wasmtime`) and are meant to behave the same on Linux,
  Windows and macOS. Today they run on Linux only: Roomia refuses to run a plugin without an OS
  sandbox around the runtime, and there is none for Windows and macOS yet (section 9).
- The host API is capability-only. A plugin starts with nothing. Every power it has is a function
  the host linked in because the manifest asked for it and the user granted it.
- Every host call is recorded in a hash-chained activity log that roomia can verify.
- Dangerous powers (network, room notes, jobs and quota, writing files) are granted one by one by
  the user, at the user's own risk, and can be revoked at once.
- Reading agent logins or keys is never possible, whatever the manifest says.
- Delivery in steps. Step 0 makes the system work end to end. Steps 1 to 3 add data, drawing and
  UI, each opened only after a security review of the step before.
- Plugin settings are plain TOML files with defaults embedded in the manifest, like themes.

Non-goals:

- Raw access to the app renderer. Never.
- Native plugins (`.so`, `.dll`, `.dylib`), scripts, or any code that runs outside the WASM
  runtime.
- Plugins that change roomia's own safety: trust, roles, protected paths, quota caps, approvals.
- Plugins that act as the leader, approve calls, or answer approval dialogs.
- A paid store in the first release. The fields exist; selling waits for legal review of GPL-3.0.
- The remote relay (passkey login). It becomes a plugin later and is not the first one.
- Defending against a hostile program already running as the user. Like the role sandbox in the
  README, the activity log detects tampering by plugins and by mistakes, not by malware with the
  user's own file access.

## 2. Terms

- plugin: a folder with `manifest.toml`, a `.wasm` module and optional data files. The general
  term.
- connector: a plugin that links an outside service. It is a plugin with `kind = "connector"` and
  almost always the `net` permission.
- host: the roomia side that loads plugins. It has two parts, the broker and the runtime process.
- broker: code in roomia (app or CLI) that owns grants, settings, the activity log, the network
  and every real effect. It never runs plugin code.
- runtime process: `roomia-plugin-host`, a separate binary that embeds `wasmtime` and runs one
  plugin. It has no authority of its own. Every host call it receives from WASM is forwarded to
  the broker.
- capability: one WIT interface of the host API, such as `roomia:plugin/net`.
- permission: the manifest's request for a capability, with its scope (hosts, paths, agents).
- grant: the user's yes to one permission of one plugin, stored in `grants.toml`.
- common permission: low risk, granted as a group at install.
- dangerous permission: granted one by one, shown highlighted, off by default.
- never permission: refused at install. A manifest that asks for one does not install.
- surface: a rectangle the app reserves for a plugin and renders from the plugin's display list.
- verified: built from source by the roomia marketplace, hash matched, reviewed by a person,
  listed in the signed verified index.
- unverified: anything else, including community plugins and installs from a URL.
- quarantine: all grants of an installed plugin are revoked and its runtime is stopped. Its files
  stay where they are (section 8).
- revocation list: a signed list of plugin hashes and ids that must not run.
- activity log: one hash-chained JSON Lines file per plugin.

## 3. Architecture: host, runtime, process boundaries

```
 roomia-app or roomia CLI process (user's normal rights)
 +-------------------------------------------------------------+
 | broker (crate roomia-plugin)                                |
 |  grants.toml, settings, activity log, net client, storage,  |
 |  consent and ask-each-time prompts, limits, revocation      |
 +------------------------------+------------------------------+
                                | pipes: length-prefixed postcard frames
                                | (stdin/stdout of the child), caps below
 +------------------------------v------------------------------+
 | roomia-plugin-host (one process per running plugin)         |
 |  wasmtime Engine + Store, linker with only granted imports  |
 |  fuel, epoch deadline, memory limiter                       |
 |  Linux: inside bwrap, no network, no home, read-only plugin |
 +------------------------------+------------------------------+
                                |
                         plugin.wasm (component)
```

Boundaries, from the inside out:

1. WASM sandbox. The module sees only the imports the linker gives it. Linear memory is bounded.
   No pointers into host memory.
2. Linker. The runtime process links only the interfaces the manifest declares. A declared but
   ungranted capability is linked as a stub that returns `denied` and is logged.
3. Process. `roomia-plugin-host` is a child process. A crash or a `wasmtime` escape lands in a
   process that holds no files, no network and no secrets. It can only send frames to the broker,
   and the broker checks every frame against the grants again. The runtime process is not
   trusted.
4. Linux only: `bwrap` around the runtime process (section 9).

Why a separate process on every OS: crash isolation, one place to apply OS limits, and the same
broker code everywhere. On Windows and macOS there is no OS sandbox for that process yet, so the
broker refuses to start it there (`runtime_launch` in `broker.rs`; open question 4).

Frames between broker and runtime:

Changed 2026-12-13

- Each frame is a four-byte little-endian payload length followed by one `postcard` value
  (`crates/roomia-plugin-host/src/frames.rs`). This is the only place the frame caps are set.
- One cap per direction, checked on the length prefix before the payload is read or allocated:
  - Broker to runtime (`Request`): 9 MiB. The largest frame is a `net.fetch` result, a response
    body of up to 8 MiB plus a head of up to 64 KiB (`MAX_NET_HEAD_BYTES`), with room for the
    `Load` frame's settings.
  - Runtime to broker (`Response`): 2 MiB. The largest frames are a `net.fetch` request (body
    1 MiB, `MAX_NET_REQUEST_BODY_BYTES`, plus a 64 KiB head), a `storage.set` (key 256 B, value
    1 MiB), and the logs of one call.
  - `frames.rs` sets the two caps separately: `MAX_REQUEST_FRAME_BYTES` and
    `MAX_RESPONSE_FRAME_BYTES`.
- Decoding bounds every list and string length inside a frame, not only the frame as a whole: a
  length larger than its field's limit, or larger than the bytes left in the frame, is a protocol
  fault before anything is allocated.
- Timers live in the broker. The runtime asks the broker to set a timer (id and interval) or to
  clear one by id, and the broker keeps the table, applies the 1 s minimum and the limit of 8, and
  sends `timer` events. The runtime never sends a timer table. `Activity` in `frames.rs` has no
  timer field.

Who runs the broker: `roomia-app` while it is open. For tests and headless use, `roomia plugin
run ID` runs the broker in the CLI and asks consent questions in the terminal. Plugins do not run
when neither is running.

Crates and files:

| Path | Holds |
|---|---|
| `crates/roomia-plugin/` | manifest parsing, grants, broker, activity log, marketplace client. No `wasmtime`. |
| `crates/roomia-plugin-host/` | the `roomia-plugin-host` binary: `wasmtime`, linker, limits, IPC client. |
| `crates/roomia-plugin-sdk/` | guest side for Rust plugins, built on `wit-bindgen`. |
| `wit/roomia-plugin/` | the WIT package `roomia:plugin`, the host API's single source of truth. |
| `examples/plugins/hello/` | the step 0 example plugin used by tests. |

Keeping `wasmtime` out of `roomia-core` and the CLI binary keeps their build time and attack
surface as they are.

Where files live (Linux paths; Windows and macOS use the matching folders from the `dirs` crate,
not checked against what roomia uses there today):

| Path | Holds |
|---|---|
| `$XDG_DATA_HOME/roomia/plugins/ID/VERSION/` | installed plugin, read-only after install |
| `$XDG_DATA_HOME/roomia/plugin-data/ID/` | the plugin's private storage |
| `$XDG_CONFIG_HOME/roomia/plugins/ID.toml` | the user's settings for the plugin |
| `$XDG_CONFIG_HOME/roomia/plugins/grants.toml` | grants, written only by the app or a terminal |
| `$XDG_CONFIG_HOME/roomia/plugins/market/` | fetched marketplace indexes and revocation list |
| `$XDG_STATE_HOME/roomia/plugins/log/ID.jsonl` | activity log, plus `ID.head` |
| `$XDG_STATE_HOME/roomia/plugins/anchors.jsonl` | chain anchors for all plugins |

There is no list of enabled plugins and no quarantine folder. An installed plugin runs when the
user starts it, and quarantine revokes its grants and stops its runtime.

Plugin key: origin plus id.

Changed 2026-12-13

- The origin is where the install came from: the verified index, the community index, a source
  URL, or a local folder or archive.
- The installer records the origin in `.roomia-pin.toml`. It uses the source kind and a SHA-256
  digest of the canonical local path or the requested HTTPS URL without its fragment.
- Plugin data (`plugin-data/`), settings and grants use a key formed by joining the ID
  and origin with a dot. An installed package without a recorded origin uses `legacy` and keeps
  its existing ID-only state names and grants.
- An install whose id already exists under another origin, a legacy install adopting its first real
  origin, or a local origin whose state folder already exists without belonging to this id's
  current pin now returns an adoption request instead of failing outright (see below).

### Origin adoption

Changed 2026-12-23 (issue 153 point 3, slice 1: core move and CLI prompt; slice 2: `remove` data
cleanup; slice 3 adds the app dialog; issue 324 removed the secrets steps)

- **Triggers (checked under `.install.lock`)**: `Package::install` and
  `Package::install_with_permissions` return `InstallOutcome::NeedsAdoption(Box<Adoption>)` when:
  1. the plugin `id` is already installed under another origin,
  2. an installed legacy package (`.roomia-pin.toml` has no `origin`) adopts its first real origin,
     or
  3. a local origin (`folder-` or `archive-`, still keyed by canonical path rather than a content
     hash) already has state on disk (`plugin-data/<key>`, `plugins/<key>.toml`, or active grants)
     that does not belong to `id`'s current pin (for example, reinstalling a different local
     package at the same path after its folder was deleted by hand; `remove` itself deletes the
     state, see below). Nothing moves in this case, but the new package could read that state.
- **Pre-prompt refusals**: before any prompt, installation refuses when the installed and incoming
  manifests declare disjoint non-empty `authors` sets or an empty set versus a non-empty set
  (`manifest::authors_compatible`), or when the target key already has state during an origin move.
  URL origins continue to require `https` (`validate_url` and `curl --proto =https --proto-redir =https`).
- **CLI consent (`cli.rs`)**: the terminal prompt shows the old and new source (kind and digest of
  each origin), version, commit and module SHA-256 of both, and the list of what moves (storage
  records, settings file and grants).
  Cancel drops the adoption request and leaves every file byte-identical. Confirming ALWAYS asks to
  re-confirm every declared dangerous permission, even when `module_sha256` is unchanged; in
  `adopt_with_permissions`, all existing grants are cleared before applying the confirmed ones.
- **Audit and one-way legacy adoption**: adoption writes `adopted_from = "<old_origin>"` (including
  `adopted_from = "legacy"`) into the staged `.roomia-pin.toml`. Legacy adoption is one-way;
  `Grants::rekey` and the installer refuse moving back to a legacy key.
- **Move order and crash recovery (under `.install.lock`)**:
  1. Stage the new payload under `$XDG_DATA_HOME/roomia/plugins/.adopt-stage-*` (with the new pin
     already written) without renaming it into place.
  2. Refuse if `new_key` already has storage, settings or active grants.
  3. Atomically write `$XDG_DATA_HOME/roomia/plugins/.adopt-origin.toml` (`schema = 1`, `old_key`,
     `new_key`, and staged payload fields `id`, `version`, `staged`, `by`, `permissions`) before
     anything moves. A crash from here on is finished by the next plugin command, so no stage is
     left without an owner.
  4. Before anything moves, revoke every grant of `old_key` inside `Grants::update`. A running
     broker holds the grants file for the whole of a storage call, so no later call can recreate
     the old folder, also after a crash. Then rename `plugin-data/<old_key>` to
     `plugin-data/<new_key>` if present.
  5. Rename `plugins/<old_key>.toml` to `plugins/<new_key>.toml` if present.
  6. Inside `Grants::update`, re-key the `old_key` entry to `new_key` (`Grants::rekey`), revoke
     every grant in it, common ones included, apply the confirmed permissions, and atomically
     write `grants.toml`. The confirmed list is complete: a permission left off in the dialog is
     off after the adoption, and only the lease carries over. A same-path local reinstall does
     the same in place. `Grants::revoke_id` continues to match both bare legacy and
     origin-scoped keys.
  7. Replace old-origin version directories under `plugins/<id>/` with the staged payload, mark it
     read-only, and remove the staging directory.
  8. Delete `.adopt-origin.toml`.
- **Idempotent replay**: at the start of `install::list`, `install`, `adopt`, `remove` and
  `install::current` (used by `roomia plugin settings`, `grant` and `run`, and by the app's run and
  permission switch, which stop if the replay fails), if `.adopt-origin.toml` exists, Roomia
  acquires `.install.lock`, replays any remaining steps (each step checks existence first), and
  deletes the marker. A replay that fails reports it and keeps the marker. For same-path local
  reinstall (`old_key == new_key`), state stays in place with no rename or marker needed.
- **Running plugins**: the broker refuses every capability to a running plugin once an installed
  version of its id has another origin, or an unfinished adoption marker names its key as
  `old_key`, even if something granted it again. A marker that cannot be read counts as naming it.
- **`roomia plugin remove ID [--yes]`**: deletes everything the plugin owns: the installed
  versions, `plugin-data/<key>` and the settings file for each state key of an installed version
  (`Manifest::state_key`, matched exactly, never by prefix) and its grants. It first prints what
  will go (counts and paths) and asks for confirmation; `--yes` skips the question and the
  terminal requirement but not the refusal inside a Roomia call. The command prints
  `Removed plugin ID.` only when everything succeeded. It does not use the keyring.
- **`roomia plugin restore [FILE]`**: Roomia keeps `my_plugins.toml`, the ID and source of each
  installed plugin, in its plugins config folder. `restore` installs the listed plugins that are
  missing, with the same confirmations as `install`; the file carries no grants.

### Plugin secrets, removed

Changed 2026-12-23 (issue 324)

Roomia never reads or keeps a login, key or token, so plugins cannot ask the user for one. There is
no `secrets` permission, `[secrets]` table, `secrets` interface or `roomia plugin secret` command.

- A manifest that lists `secrets` in its permissions or has a `[secrets]` table is refused, and the
  message says plugin secrets were removed from Roomia.
- A package installed by an earlier version that asks for secrets is listed as broken and does not
  run. It can still be removed, or replaced by a version that does not ask for them.
- Secret grants left in `grants.toml` are ignored and dropped on the next write.
- Keyring entries stored by earlier versions (service `roomia-plugin-<key>`) are not read, moved or
  deleted. The user can delete them with the OS keyring tool.

Called agents already get the roomia config folder read-only in the Linux role sandbox
(crates/NOTES.md, limits section), so an agent cannot write `grants.toml` from a job. Like
`roomia languages approve`, every command that grants refuses to run with `ROOMIA_ROLE` set or
without a terminal.

## 4. Host API

The API is a WIT package, `roomia:plugin`, used through the `wasmtime` component model. Each
capability is one interface with its own version. A plugin's component imports name the exact
interface and version, for example `roomia:plugin/net@0.1.0`, which makes the load-time import
check (section 9) exact.

Versioning rules:

- Interfaces start at `0.1.0`. The package is versioned with them.
- Adding a function or a variant case that old guests never see is a minor bump.
- Changing or removing anything is a major bump with a new interface version. The host keeps
  linking the previous major for at least one roomia release after the new one ships.
- The manifest's `api` names the package version the plugin was built against. The host refuses a
  plugin whose `api` it does not support, with the one version it supports, `0.1.0`, in the
  message.
- `host.api-version` lets a plugin ask at run time.

Shared types (`roomia:plugin/types@0.1.0`):

```wit
variant error {
  denied(string),        // no grant, revoked, or refused in ask mode
  limit(string),         // rate, size, quota or time limit hit
  invalid(string),       // bad argument
  unavailable(string),   // capability not live in this step or host state
  failed(string),        // the effect was tried and failed
}
variant value { str(string), int(s64), float(f64), boolean(bool), %list(list<string>) }
```

`list` and `result` are WIT keywords, so a case or function with that name is written `%list` or
`%result`. The `%` is not part of the name.

Strings crossing the boundary are capped at 64 KiB unless a function says otherwise. Every call
returns within its time limit or gets `limit`.

Denied calls and traps:

Changed 2026-12-13

- Every function of `settings`, `storage`, `timer` and `room-status` returns a `result` with
  `error`, as `net` already does. A call that is denied, or whose grant was revoked,
  returns `denied` and never traps; the plugin keeps running.
- Traps stay for faults the plugin cannot handle in its own code: fuel, deadline, memory, call
  depth, and protocol faults (a frame the broker or runtime cannot decode or does not expect).
- The host returns these errors and does not trap on them (`crates/roomia-plugin-host/src/imports.rs`,
  the `Reply` type and `capability_error`). `wit/roomia-plugin/plugin.wit` already has the result
  types shown below.
- Milestones 1 to 8 of section 11 have landed: manifest, WIT and SDK, runtime process, broker and
  grants, activity log, install with storage, `net.fetch`, and the `bwrap` sandbox.

### Core, always linked, not a permission

```wit
interface host {   // roomia:plugin/host@0.1.0
  api-version: func() -> string;
  plugin-id: func() -> string;
  enum level { debug, info, warn, error }
  log: func(level: level, message: string);          // 4 KiB max, 20 per second
  now-ms: func() -> u64;                              // wall clock, millisecond resolution
  random: func(len: u32) -> list<u8>;                 // 256 bytes max per call
}
```

### Guest exports, the plugin's entry points

```wit
interface guest {  // exported by the plugin
  use types.{error};
  variant event {
    timer(u32),                    // timer id
    room-changed,                  // only with room-status
    settings-changed,
    granted(string), revoked(string),
  }
  init: func() -> result<_, string>;
  on-event: func(e: event) -> result<_, string>;
  shutdown: func();
}
```

The host calls `init` once, then `on-event` one at a time, never concurrently. Each export call
counts as an entry in the activity log.

### Common capabilities

Changed 2026-12-13 (result types on every function, see "Denied calls and traps" above)

```wit
interface settings {   // permission: settings
  use types.{value, error};
  get: func(key: string) -> result<option<value>, error>;
  keys: func() -> result<list<string>, error>;
}

interface storage {    // permission: storage. Private key-value store, 10 MiB per plugin.
  use types.{error};
  get: func(key: string) -> result<option<list<u8>>, error>;
  set: func(key: string, data: list<u8>) -> result<_, error>;   // key 256 B, value 1 MiB
  delete: func(key: string) -> result<_, error>;
  %list: func(prefix: string) -> result<list<string>, error>;
}

interface timer {      // permission: timer. 1 s minimum interval, 8 timers, held by the broker.
  use types.{error};
  set-interval: func(ms: u32) -> result<u32, error>;
  clear: func(id: u32) -> result<_, error>;
}

interface room-status {   // permission: room-status. Read only, no task text, no paths.
  use types.{error};
  record job { id: string, agent: string, status: string, started-ms: u64, finished-ms: option<u64> }
  record quota { account: string, window: string, used-percent: u8 }
  record room-info { name: string, chairs-busy: u8, chairs-total: u8 }
  room: func() -> result<room-info, error>;
  jobs: func(limit: u16) -> result<list<job>, error>;
  quotas: func() -> result<list<quota>, error>;
}
```

`storage` is a host-managed store under `plugin-data/ID/`, not file access. The plugin chooses
keys, the broker chooses file names (hex of the key's SHA-256).

### Dangerous capabilities

```wit
interface net {        // permission: net. Hosts listed in the manifest only.
  use types.{error};
  record request { method: string, url: string, headers: list<tuple<string, string>>, body: list<u8> }
  record response { status: u16, headers: list<tuple<string, string>>, body: list<u8> }
  fetch: func(req: request) -> result<response, error>;
}

interface notes {      // permission: notes. Read only, folders listed in the manifest.
  use types.{error};
  record note-ref { path: string, title: string, summary: string, status: string }
  %list: func(folder: string, limit: u16) -> result<list<note-ref>, error>;
  read: func(path: string) -> result<string, error>;           // 256 KiB max
}

interface jobs {       // permission: jobs. Starts calls and spends quota.
  use types.{error};
  record start-request { agent: string, task: string, reason: string }
  start: func(req: start-request) -> result<string, error>;    // returns the job id
  status: func(id: string) -> result<string, error>;
  %result: func(id: string) -> result<string, error>;          // the job's report text
}

interface files {      // permission: files. Write only, inside declared folders.
  use types.{error};
  write: func(path: string, data: list<u8>) -> result<_, error>;   // 4 MiB max
  remove: func(path: string) -> result<_, error>;
}
```

Rules the broker applies, whatever the plugin sends:

- `net.fetch`: `https` only. Host must match the manifest's `hosts` exactly (no wildcards in step
  0). IP literals refused. After DNS, any address in loopback, private, link-local, multicast or
  unique-local ranges is refused, and the connection uses the checked address, which blocks DNS
  rebinding. Redirects are followed only to listed hosts, at most 3. The broker sets
  `User-Agent: roomia-plugin/ID`. Body limits: request 1 MiB, response 8 MiB. Rate: the
  manifest's `requests_per_minute`, at most 60, and `megabytes_per_day`, at most 100.
- `net.fetch`, further rules.
  Changed 2026-12-13
  - The refused address list also holds: `0.0.0.0/8`, `100.64.0.0/10` (shared address space),
    the NAT64 prefixes `64:ff9b::/96` and `64:ff9b:1::/48`, and IPv4-mapped IPv6
    (`::ffff:0:0/96`). For a mapped address the broker checks the inner IPv4 address against the
    whole list, so `::ffff:127.0.0.1` is refused like `127.0.0.1`.
  - Port 443 only by default. A bare hostname in `hosts` allows port 443 only (default or explicit
    `:443`). A `host:port` entry (port `1`–`65535`) allows that exact port on that host, and not
    443 unless 443 is also listed. The rule applies to the initial URL and every redirect target.
  - A `Host` header from the plugin refuses the request with `invalid`. The broker sets `Host`
    from the checked URL.
  - On a redirect to another origin (scheme, host or port), the broker strips `Authorization` and
    `Cookie` before following it.
  - The 8 MiB response cap counts the raw body bytes as they arrive. The broker decompresses
    nothing: a plugin that asks for a compressed body gets the compressed bytes.

Rules for `notes`, `jobs` and `files`: `not built yet`. The WIT interfaces exist, but the runtime
does not offer them and the broker has no code for them. These rules come with each capability:

- `notes`: paths are vault-relative, no `..`, inside the manifest's `folders`. `.drafts/`,
  `.trash/` and `user/` are never readable.
- `jobs.start`: goes through the same `calls::call` path as any call, so quota caps, ask levels,
  roles and trust apply. The plugin is never the leader. The role is the agent's default and can
  never be raised. `agents` and `max_per_day` come from the manifest. Every start also asks in
  the app the first time each day unless the user ticks "do not ask today".
- `files.write`: path relative to the workspace, inside the manifest's `paths`, no `..`, no
  symlink followed (opened with `O_NOFOLLOW` per component on Unix, checked per component on
  Windows), `[protect].paths` from `room.toml` and `.env*` always refused, `.git/` always refused.

### Step 2: surface

```wit
interface surface {    // permission: surface (shown as "draw on a surface")
  record size { width: u32, height: u32, scale: f32 }
  record color { r: u8, g: u8, b: u8, a: u8 }
  variant op {
    rect(tuple<f32, f32, f32, f32, color>),
    rounded(tuple<f32, f32, f32, f32, f32, color>),
    circle(tuple<f32, f32, f32, color>),
    line(tuple<f32, f32, f32, f32, f32, color>),
    path(tuple<list<tuple<f32, f32>>, bool, color>),       // closed flag
    text(tuple<f32, f32, string, f32, color>),             // app UI font only
    image(tuple<string, f32, f32, f32, f32>),              // name of a data file
    push-clip(tuple<f32, f32, f32, f32>), pop-clip,
    push-transform(tuple<f32, f32, f32, f32, f32, f32>), pop-transform,
  }
  theme-color: func(name: string) -> option<color>;        // reads the active theme's colors
}
// export added to guest in step 2:
//   render: func(size: surface.size, time-ms: u64) -> list<surface.op>;
```

The host calls `render` at most 60 times per second, only while the surface is visible. A frame
holds at most 10,000 ops and 256 KiB of text. The app validates each op (finite numbers, clip and
transform stacks balanced, depth at most 16) and draws it with its own renderer. The plugin never
sees a GPU handle, a texture id or a font file.

### Step 3: panels, tabs, commands, status bar

```wit
interface ui {   // permissions: ui.tab, ui.command, ui.status
  use types.{error};
  add-tab: func(id: string, title: string) -> result<_, error>;            // tab body is a surface
  add-command: func(id: string, title: string) -> result<_, error>;        // runs guest on-command
  set-status: func(text: string) -> result<_, error>;                      // 40 chars, 1 per second
  toast: func(text: string) -> result<_, error>;                           // 120 chars, 1 per minute
}
// exports added in step 3: on-command(id), on-pointer(x, y, kind) for its own surfaces.
```

## 5. Permissions

| Permission | What it allows | Class | Scope in manifest | From step |
|---|---|---|---|---|
| `settings` | read its own settings file | common | none | 0 |
| `storage` | private key-value store, 10 MiB | common | none | 0 |
| `timer` | periodic events, 1 s minimum | common | none | 0 |
| `room-status` | job ids, agents, states, quota percents, chair counts | common | none | 0 |
| `data` | ship themes, icons, planet and continents | common | `[provides]` | 1 |
| `surface` | draw on a surface | common | `[surface]` | 2 |
| `ui.tab` | add a tab with a surface | common | none | 3 |
| `ui.command` | add commands to the command list | common | none | 3 |
| `ui.status` | text in the status bar, toasts | common | none | 3 |
| `net` | HTTPS to listed hosts through the app | dangerous | `hosts`, rates | 0 |
| `notes` | read room notes, board and minutes | dangerous | `folders` | after its review |
| `jobs` | start jobs, spend quota | dangerous | `agents`, `max_per_day` | after its review |
| `files` | write files in the workspace | dangerous | `paths` | after its review |
| `logins` | agent logins, keys, tokens, CLI config folders | never | refused | never |
| `renderer` | raw renderer, GPU, window handles | never | refused | never |
| `process` | start programs | never | refused | never |
| `room-config` | trust, roles, protect, budgets, approvals | never | refused | never |

`notes`, `jobs` and `files` are defined in the WIT from the start so plugin authors can see them,
but none of them is offered until it has had its own review (open question 2). Today the runtime
refuses to load a component that imports one of them (`check_imports`), and a manifest that only
asks for the permission still installs.

Consent flow at install:

1. roomia reads `manifest.toml` before anything runs and checks it (`roomia plugin check`). A never
   permission, an unknown key or a bad scope stops the install with the reason.
2. The dialog (app) or the terminal prompt (CLI) shows: name, id, version, publisher, source URL,
   commit, module SHA-256, and a status line: verified, community (unverified) or "installed from
   a URL (unverified)". Unverified gets a warning block: "No one at roomia has reviewed this code.
   It runs in a sandbox, but what you grant below it can use."
3. Common permissions are listed plainly with one line each. Installing grants them as a group.
4. Dangerous permissions are shown in a separate highlighted list, each with its scope written
   out ("send data to api.example.com, up to 30 requests a minute"). Each has its own checkbox, off
   by default, and the text "at your own risk". Install works with none of them ticked; the
   plugin then gets `denied` from those calls.
5. Unverified plugins start in ask-each-time mode (section 9). The dialog says so and offers to
   turn it off per plugin, which is itself a recorded grant.
6. The answer goes to `grants.toml`: plugin origin and id, permission, scope as granted, the
   module SHA-256 it was granted for, time, and who (app or terminal).
   Changed 2026-12-13

Revocation: the Plugins window, My plugins, the plugin, a switch per permission; or `roomia plugin revoke ID
PERMISSION` (`--all` for every one). The broker reads grants from memory updated on every change,
so the next call is refused. A `net.fetch` in flight is aborted. The plugin gets a `revoked`
event. No restart is needed.

Updates: a new version with the same permissions and scopes keeps its grants if it is verified.
A new permission, or a wider scope (one more host, one more path), is never granted
automatically; the update waits in the app until the user answers.

Changed 2026-12-13

For an unverified plugin, a changed origin or a new module hash resets its dangerous grants.
Grants are keyed by origin plus id (section 3), so a grant never carries over to the same id from
another origin.

`grants.toml` example:

```toml
["solar-system.url-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".net]
scope = { hosts = ["api.le-systeme-solaire.net"], requests_per_minute = 10 }
module_sha256 = "9f2c...e1"
at = "2026-12-12T10:04:00Z"
by = "app"
```

## 6. manifest.toml

Unknown keys are an error with the nearest real key suggested, as in theme and language files.
The file may be at most 64 KiB.

| Field | Required | Meaning |
|---|---|---|
| `schema` | yes | manifest format version, `1` |
| `id` | yes | lowercase letters, digits, `-`; starts with a letter; at most 40 chars; unique in the index |
| `name` | yes | display name |
| `version` | yes | SemVer |
| `kind` | yes | `plugin` or `connector` |
| `description` | yes | one line, at most 160 chars |
| `authors` | no | list of names |
| `code_license` | yes | SPDX expression of the plugin's code |
| `homepage` | no | URL |
| `source` | yes for marketplace | https git URL of the source |
| `api` | yes | `roomia:plugin` version built against, such as `"0.1"` |
| `min_roomia` | no | lowest roomia version |
| `platforms` | yes | compatibility tag: `linux`, `windows`, `macos`; a universal plugin lists all three |
| `lease_days` | no | grant lease in days, 1 to 3 (default 3) |
| `module` | yes | path of the `.wasm` file inside the folder |
| `module_sha256` | yes | hex SHA-256 of the module, checked at install and every load |
| `[build]` | yes for marketplace | how to rebuild the module from `source` |
| `build.rev` | yes | full git commit |
| `build.toolchain` | yes | exact Rust toolchain, such as `"1.93.0"` (or the language's tool and version) |
| `build.target` | yes | `wasm32-unknown-unknown`, the only target; `wasm32-wasip2` is refused (section 9, WASI) |
| `build.command` | yes | one line, run in the build container |
| `build.output` | yes | path of the built module relative to the source root |
| `[permissions]` | no | `common` and `dangerous`, lists of permission names |
| `[permissions.net]` | with `net` | `hosts`, `requests_per_minute`, `megabytes_per_day` |
| `[permissions.notes]` | with `notes` | `folders` |
| `[permissions.jobs]` | with `jobs` | `agents`, `max_per_day` |
| `[permissions.files]` | with `files` | `paths`, folders relative to the workspace |
| `[limits]` | no | `memory_mib` (default 64, max 256), `call_ms` (default 50, max 1000) |
| `[settings]` | no | every key with its default value; this is the settings schema |
| `[data]` | no | `files`, list of data files shipped in the folder |
| `[provides]` | no | step 1 data: `theme`, `icons`, `planet`, `continents` |
| `[surface]` | with `surface` | `title`, `min_width`, `min_height` |
| `[paid]` | no | `license`, `price` (section 6, paid) |

Paid fields: `[paid] license` is the public key that signs license keys, as `"ed25519:BASE64"`.
`[paid] price` is a string such as `"4.00 USD"`, shown only. A license key is an ed25519
signature (crate `ed25519-dalek`) over `{plugin id, licensee hash, issued, expires?}`, checked
offline by the broker. The plugin sees only `license.status() -> valid | missing | expired`, in an
interface linked only when `[paid]` is present. No paid store opens until a lawyer has checked
GPL-3.0 and the plugin API boundary.

Settings: the user's file is `$XDG_CONFIG_HOME/roomia/plugins/ID.toml`. Every key is optional; a
missing key keeps the manifest default; an unknown key or a wrong type is reported with file, line
and the nearest key, and the plugin keeps its last good settings. The app watches the file and
sends `settings-changed`. `roomia plugin settings ID --print-defaults` prints every key with its
default. The plugin cannot write this file; it is the user's.

Full example:

```toml
schema = 1
id = "solar-system"
name = "Solar system"
version = "0.3.1"
kind = "connector"
description = "Draws the planets in their current positions, from a public ephemeris service."
authors = ["Example Author"]
code_license = "MIT"
homepage = "https://example.org/solar-system"
source = "https://github.com/example/roomia-solar-system"
api = "0.1"
min_roomia = "0.9.0"
platforms = ["linux", "windows", "macos"]
module = "solar_system.wasm"
module_sha256 = "9f2c4a0d6b1e8f3a7c5d2e9b0a4f6c8d1e3b5a7c9d0f2e4a6b8c0d1e3f5a7b9e1"

[build]
rev = "4b1d9c0e7a2f3b6d8e1c4a5f9b0d2e7c3a6f8b1d"
toolchain = "1.93.0"
target = "wasm32-unknown-unknown"
command = "cargo build --locked --release --target wasm32-unknown-unknown"
output = "target/wasm32-unknown-unknown/release/solar_system.wasm"

[permissions]
common = ["settings", "storage", "timer", "surface"]
dangerous = ["net"]

[permissions.net]
hosts = ["api.le-systeme-solaire.net"]
requests_per_minute = 10
megabytes_per_day = 5

[limits]
memory_mib = 64
call_ms = 16

[settings]
refresh_minutes = 60
show_orbits = true
units = "au"

[data]
files = ["textures/earth.png", "textures/mars.png", "bodies.toml"]

[surface]
title = "Solar system"
min_width = 240
min_height = 240
```

## 7. Activity log

Every host call, every export call the host makes, every grant, revoke, limit hit and load or
refusal is one record. The broker writes it; the runtime process cannot.

File: `$XDG_STATE_HOME/roomia/plugins/log/ID.jsonl`, one JSON object per line, rotated at 16 MiB
to `ID.N.jsonl`. A new segment continues the chain from the last record of the previous one.

Record fields, in this order (the order is part of the hash input):

| Field | Meaning |
|---|---|
| `seq` | per-plugin counter, starts at 1, no gaps |
| `at` | RFC 3339 UTC with milliseconds |
| `plugin` | id |
| `version` | plugin version |
| `module` | module SHA-256 |
| `kind` | `call`, `export`, `grant`, `revoke`, `load`, `refuse`, `limit`, `quarantine`, `anchor` |
| `call` | `interface.function`, such as `net.fetch` |
| `decision` | `allowed`, `denied`, `asked-yes`, `asked-no`, `asked-session`, `unavailable` |
| `args` | short summary: for `net.fetch` method, host, path, request bytes; for `files.write` path and bytes |
| `args_sha256` | SHA-256 of the full argument bytes |
| `result` | `ok` or the error variant; `started` on the `call` record the broker writes and flushes before a `net.fetch` runs, followed by the final record |
| `bytes_in`, `bytes_out` | bytes across the boundary |
| `micros` | time spent in the host |
| `fuel` | fuel the guest used since the previous record |
| `installed` | install time, on the first record of each chain only |
| `prev` | `hash` of the previous record |
| `hash` | hex SHA-256 |

The chain: `hash = SHA-256(prev_bytes || canonical(record without hash))`. Canonical form is the
`serde_json` output of the record struct with fields in the order above, no spaces. The first
record's `prev` is `SHA-256("roomia-plugin-log:" + id + ":" + install time)`, and that install
time is written in the first record. Hash crate: `sha2`, the same SHA-256 the vault index uses.

Truncation: a chain alone cannot show a cut tail. Two guards:

- `ID.head` holds `{seq, hash}` of the last record, replaced atomically after each batch.
- Every 1,000 records and every hour, the broker appends `{plugin, seq, hash}` to
  `anchors.jsonl`, which is itself a hash chain over all plugins.

Writes are buffered and flushed with `fsync` at most once per second. A crash can lose up to one
second of records. At the next start the broker notices the unclean exit and writes a `load`
record saying so; `verify` then reports a short tail as "lost in crash", not as tampering.

Frames: step 2 renders up to 60 frames a second. One record per frame would be 216,000 records an
hour. The plan is one `export` record per surface per second with the frame count and a SHA-256
over the concatenated frame digests (open question 3).

Commands:

```sh
roomia plugin log show ID [--since TIME] [--call net.fetch] [--json]
roomia plugin log verify [ID | --all]
roomia plugin log export ID FILE
```

`verify` walks every segment, recomputes every hash, checks `seq` has no gaps, checks the last
record matches `ID.head`, and checks each anchor in `anchors.jsonl` appears in the plugin's chain.
It exits 0 when the chain holds, 1 when it is broken (printing the first bad `seq` and why), 2
when a file cannot be read. Quarantining a plugin whose chain is broken is `not built yet`.

What it does not stop: a program running as the user can rewrite the whole log, the head and the
anchors together. That matches the README's own limit for the role sandbox. Signing heads with a
key held in the keyring would raise the bar a little; it is left out of step 0.

## 8. Marketplace

Three indexes, all static files served from the plugin index location (a fixed base URL compiled into roomia):

- `<base>/plugins/verified.toml` and `verified.toml.sig`
- `<base>/plugins/community.toml` and `community.toml.sig`
- `<base>/plugins/revoked.toml` and `revoked.toml.sig`

Each file has an Ed25519 signature. The public key is compiled into roomia. The client fetches
the files on app start and every 6 hours and caches the last good copy. For each channel it
refuses invalid signatures, lower `generated` counters and different bytes at the same counter.
The signed UTC `timestamp` records publication time. Only the counter determines ordering.

On the signing server, run `keygen` once. Use `pubkey` to recover the public key later.
Both print only the lowercase hexadecimal public key.

```sh
roomia plugin market keygen --out market.key
roomia plugin market pubkey --key market.key
```

Keep the raw 32-byte secret on that server, separate from the build service, assistants and
published files. Pass only its path to the commands. `keygen` refuses existing paths and
symlinks. On Unix it creates the file with mode `0600`, and signing refuses a key readable
by the group or others.

The input file contains only `[[entries]]` tables, one per unique plugin ID. All six fields
are required. The display `name` has 1 to 64 characters, no control characters and no leading
or trailing whitespace. For example, `entries.toml` can contain

```toml
[[entries]]
id = "hello"
name = "Hello World"
version = "1.0.0"
source = "https://example.com/hello"
commit = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
module_sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
```

Use `entries = []` for an empty index. The verified index stays empty until a plugin passes
review. `--channel` takes `verified`, `community` or `revoked`. The first two take the
`[[entries]]` input above. Revocations have a separate schema, described below.

```sh
roomia plugin market sign --key market.key --channel verified --entries entries.toml --out indexes
```

Keep the private `indexes` directory across runs. The signer locks the channel and increments
`indexes/verified.generation` from zero before publishing. An interrupted run can skip a
generation. The signer adds `channel`, `generated` and `timestamp`, atomically replaces the
TOML file and then its raw 64-byte signature, and verifies the pair from disk. After success,
publish only `verified.toml` and `verified.toml.sig` unchanged. Even a newline changes the
signed bytes.

The revocation feed is signed the same way with `--channel revoked`. The input file contains
only `[[revocations]]` tables, and `--entries` still names that file. Each record has a
`reason` (not blank, no control characters) and exactly one of `id` (a plugin ID, which bans
every version and origin) or `module_sha256` (64 hex digits, which bans that module whatever
its ID). Each ID and each hash may appear once. A record with both fields, or with neither, is
refused. For example, `revocations.toml` can contain

```toml
[[revocations]]
id = "bad-plugin"
reason = "Sends tokens to a third party"

[[revocations]]
module_sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
reason = "Build of hello 1.0.0 with a backdoor"
```

Use `revocations = []` for a list with nothing revoked. The feed must still be published then,
because a client treats a missing `revoked.toml` as a failed fetch.

```sh
roomia plugin market sign --key market.key --channel revoked --entries revocations.toml --out indexes
```

The signer adds `generated` and `timestamp` (there is no `channel` field), counts in its own
private `indexes/revoked.generation` under the same lock and atomic replace, writes
`revoked.toml` and the raw 64-byte `revoked.toml.sig`, and verifies the pair from disk with the
client's revocation verifier before it reports success. Each run publishes the complete list:
keep earlier records in the input file, because a new generation replaces the old one. Publish
only `revoked.toml` and `revoked.toml.sig` unchanged. Input for the wrong channel is refused
with an error that names the other form, and a refused input does not use a generation.

Verification of one plugin version:

1. The author opens a request with the source URL and commit.
2. The build service clones at `commit`, checks `Cargo.lock` (or the language's lock file), and
   builds with `build.command` in a container image pinned by digest, with
   `RUSTFLAGS="--remap-path-prefix=$PWD=/src"`, no network after dependencies are fetched.
3. It compares the built module's SHA-256 with `module_sha256`. A mismatch is a rejection.
4. Automated checks: manifest valid, imports match the manifest, no never permission, size under
   8 MiB, every data file decodes within limits.
5. A person reviews the source, with extra care for dangerous permissions. Findings are written in
   the review record.
6. The entry is signed into `verified.toml`.

I am not sure Rust `wasm32` builds are byte-for-byte reproducible across machines with the same
toolchain and lock file. They usually are with the path remap, but this must be tested in
milestone 10 before the verified index promises it.

Install from a URL (porting a plugin from outside):

```sh
roomia plugin install https://example.com/roomia-solar-system-0.1.0.tar.gz
```

The URL must point to a tar or gzip-compressed tar archive of the package, not a Git repository. The manifest pins
the module with `module_sha256`, checked after download. roomia downloads the archive with `curl`
(`crates/roomia-plugin/src/install.rs`, `download`): https only, no credentials in the URL, the
host must be a public domain (IP literals and `localhost`, `.localhost`, `.local` and `.internal`
names are refused), at most
3 redirects and only to https, 60 seconds, and a size limit. It does not run `git clone`.

The archive is a plain tar or a gzip-compressed tar (`extract`). Extraction refuses links and
special files, duplicate names (compared in lower case), bad paths (`package_path`: no `..`, no
absolute path, no control characters, no Windows reserved names, at most 16 components), more than
1,024 entries and more than 64 MiB. It reads `manifest.toml`, checks the module and its
`module_sha256`, and copies only the manifest, the module and the declared data files into the
install folder. The commit comes from `build.rev` or a `.roomia-pin.toml` in the package. It shows
the unverified warning and the full permission list. Ask-each-time mode and `--build` are not
implemented yet.

Also installable: a local folder (`roomia plugin install ./dir`, symlinks and special files are
refused) and a local archive in the same tar format.

`roomia plugin export ID` writes `ID.tar.gz` in the current directory. The gzip-compressed
USTAR archive (`crates/roomia-plugin/src/export.rs`) holds the installed package tree, with
entries sorted by name.
Unpacking on install refuses absolute paths, `..`, links, device files, more than 1,024 entries
and more than 64 MiB unpacked.

Community marketplace: after step 0 ships. Entries are added by pull request to a public index
repository. The build service runs steps 2 to 4 above; there is no human review. Community plugins
show "community, unverified" and start in ask-each-time mode.

Revocation: `revoked.toml` lists module hashes and, for a full ban, plugin ids, each with a
reason. A match quarantines the plugin and the user sees the reason. After that it does not load
at all, whatever is granted to it (section 9, load check).
A verified list also renews the lease of every installed plugin it does not ban (`renew_installed`,
run by `roomia plugin market refresh` and the app's refresh); a banned plugin keeps its old lease.

Quarantine
Changed 2026-12-24 (issue 295)

- Quarantine revokes every grant of the plugin and stops its runtime. Nothing is moved: the
  package, its settings, its storage and its log stay where they are. There is no list of
  quarantined plugins and no release command.
- Two things quarantine a plugin: a match in the revocation list, and a runtime that crashes again
  after 3 restarts within 10 minutes (section 9, process limits).
- After a crash quarantine the user can grant the permissions again and run the plugin. After a
  revocation that does not help: the plugin does not load until the list no longer names it.
- A module hash that differs from the manifest, or an import check that fails, refuses the load and
  leaves the grants alone. Quarantine for a failed `log verify` is `not built yet`.

## 9. Runtime isolation and limits

Engine setup (`wasmtime::Config`):

- Component model on. Threads, shared memory and the GC proposal off.
- `consume_fuel(true)`: each export call gets a fuel budget of `call_ms` times 100,000
  (`fuel_per_call` in `crates/roomia-plugin/src/broker.rs`).
- `epoch_interruption(true)`: a ticker thread in the runtime process every 1 ms; deadline is
  `call_ms` plus 10 ms as a backstop for time spent in the host.
  Changed 2026-12-13: the ticker is a thread in the runtime (`EpochTicker` in
  `crates/roomia-plugin-host/src/limits.rs`), not in the broker.
- `max_wasm_stack(512 KiB)`.
- `ResourceLimiter`: memory `memory_mib`, one memory, up to 32 core instances, and up to four
  tables of 10,000 elements each.
- No compiled module cache in step 0: `Module::deserialize` is unsafe on untrusted bytes, and a
  cache would be another file to protect. Modules are compiled at load.

Load check:

1. SHA-256 of the module equals `module_sha256` and the install record.
2. Neither the hash nor the plugin id is in `revoked.toml`. The broker checks this before anything
   else, and a match refuses the load with the signed reason (`refuse_revoked` in `broker.rs`). If
   a revoked plugin reaches the broker anyway, every call is denied, common ones included.
3. The component file is capped at 8 MiB before hashing and loading. Before compilation,
   `wasmparser` validates the component, rejects core and component start sections, and checks
   imports against the allowed interface names and the manifest declarations. The shared types
   interface may export only types.
4. Each declared permission without a grant is linked as a stub returning `denied`.

WASI: there is none. The runtime links no `wasmtime-wasi` and refuses every `wasi:` import, so a
component may import only the `roomia:plugin` interfaces its manifest declares (`host` always, plus
`settings`, `timer`, `storage`, `room-status` and `net` as declared, and the shared `types`
interface, which may export only types; `check_imports` in `crates/roomia-plugin-host/src/lib.rs`).
Rust's `wasm32-wasip2` target imports WASI interfaces even for code that never touches files, so
`build.target` accepts only `wasm32-unknown-unknown` and a manifest with `wasm32-wasip2` is
refused. WASI is an idea for later. It would need its own design, with an explicit stub and limit
for each interface instead of a wildcard list.

Process limits for `roomia-plugin-host`:

- One process per running plugin. After a crash it is restarted at most 3 times in 10 minutes. The
  next crash quarantines the plugin, and the error the user sees holds the last reason.
  Changed 2026-12-24 (issue 295; `supervise` in `crates/roomia-plugin/src/broker.rs`)
  - A crash is a process that ends or breaks the frame protocol while the broker still needs it, a
    trap, or a limit kill (fuel, deadline, memory).
  - Not a crash, so no restart: a normal end, an error the plugin returned, a refused load, a
    death while the broker is shutting the plugin down, a sandbox that could not start, and a stop
    from outside (`SIGHUP`, `SIGINT` or `SIGTERM`). Closing the app ends the broker and the runtime
    with it.
  - A process that dies after the user revoked a permission is not restarted either, and that does
    not quarantine the plugin.
  - Each restart is a `load` record in the activity log (`runtime.restart`) with the reason. The
    quarantine is a `quarantine` record (`runtime.crash`).
  - The count lives in the broker for one run. It starts again when the user runs the plugin again.
- Linux: `RLIMIT_AS` is `memory_mib` plus 256 MiB and `RLIMIT_NOFILE` is 16, both set by
  `roomia-plugin-host` on itself in `serve` (`crates/roomia-plugin-host/src/lib.rs` through
  `roomia_platform::process::limit_address_space` and `limit_open_files`). Changed 2026-12-13
  - `RLIMIT_AS` must fit the address space `wasmtime` reserves, not only `memory_mib`. The engine
    sets the linear memory's reservation (`memory_reservation`, already set to `memory_mib` in
    `crates/roomia-plugin-host/src/lib.rs`) and its guard size (`memory_guard_size`, 64 KiB) explicitly,
    so the reserved size is known. `RLIMIT_AS` is then that reservation plus the guard plus the
    runtime's own needs (code, compiled module, stacks, the epoch ticker thread).
  - `RLIMIT_NPROC` is not used. The epoch ticker runs on its own thread in the runtime, and
    `RLIMIT_NPROC` counts threads for the whole user, so it would break the ticker or other
    processes of the same user. Process creation is limited instead by the sandbox (`bwrap`
    below) and a seccomp filter, installed by `serve` through
    `roomia_platform::process::refuse_process_creation`, that refuses `execve`, `execveat`,
    `fork`, `vfork` (where the architecture has them) and any syscall number carrying the x32
    ABI bit, answers `clone3` with `ENOSYS` (so libc falls back to `clone`) and any
    `clone` whose flags do not create a thread, returning an error instead of killing the
    process.
  - Measured 2026-12-22: loading and calling the test components peaks at about 170 MiB beyond
    the linear memory reservation (`VmPeak`), inside the 256 MiB headroom.
- Every frame the runtime sends is parsed with the caps of section 3 before anything else; the
  broker treats the runtime process as hostile.

Linux bubblewrap command, built like the role sandbox:

```sh
bwrap --unshare-all --die-with-parent --new-session \
  --ro-bind /usr /usr --ro-bind /lib /lib --ro-bind /lib64 /lib64 \
  --ro-bind "$ROOMIA_PLUGIN_HOST" /run/roomia-plugin-host \
  --ro-bind "$PLUGIN_DIR" /plugin \
  --proc /proc --dev /dev --tmpfs /tmp \
  --clearenv --cap-drop ALL \
  /run/roomia-plugin-host --plugin /plugin
```

`--unshare-all` includes the network namespace, so the runtime has no network; `net.fetch` is done
by the broker outside. No home folder is mounted, so no login or key file is reachable even after
an escape from `wasmtime`. The seccomp filter that limits process creation (process limits
above) is installed by the host process itself in `serve`, so it does not depend on a `bwrap`
flag; a wider syscall filter is a later hardening and is not designed here.
Changed 2026-12-13
Running plugins requires the Linux `bwrap` sandbox. When it is unavailable, Roomia refuses to
launch the plugin and reports the reason. On Windows and macOS Roomia always refuses, because there
is no OS sandbox for the runtime there. Support for them is `not built yet`.

Ask-each-time mode: for unverified plugins, every dangerous call opens a dialog in the app: the
plugin, the call, the summary that goes to the log ("POST to api.example.com, 2 KB"), Allow once,
Deny, Allow for this session. No answer in 60 seconds is Deny. The prompt goes over the broker's
own channel to the app, not through files in the room, so the known weakness of
`call-approvals/` (a writer to the room folder could answer itself) does not apply. In the CLI
broker the prompt is a terminal question.

## 10. The steps

Step 0: the system, end to end.

- Ships: manifest and `roomia plugin check`, the runtime process, the broker, core and common
  capabilities (`host`, `settings`, `storage`, `timer`, `room-status`), the `net`
  capability with its limits, the consent dialog, grants and revocation, ask-each-time mode, the
  activity log and `log verify`, install from folder, archive and URL, export, quarantine, the
  revocation list, the verified index client (empty index), the build service, `bwrap` on Linux,
  the Rust SDK and the `hello` example.
- Not live: `notes`, `jobs`, `files` (a component that imports one does not load), anything visual.
- Then: the community index.

Step 1: data only.

- Ships: `[provides] theme`, `icons`, `planet`, `continents`. Themes go through the same loader and
  checks as `roomia-app --check`. Icons and textures are PNG only, decoded by the `image` crate
  with limits (4096 by 4096 pixels, 8 MiB). No SVG in this step: one more parser is one more
  attack surface. Planet and continents are TOML; I did not see their current format in the app,
  so their schema is left to that step.
- Data files are read by the broker, never by plugin code.

Step 2: drawing.

- Ships: the `surface` permission ("draw on a surface"), the `render` export, the display list
  and its validation. Example: the solar system plugin above.

Step 3: UI.

- Ships: `ui.tab`, `ui.command`, `ui.status`, pointer events on a plugin's own surfaces.

The security review gate, before each next step opens:

- A written threat model update for what the step adds.
- Fuzzing with `cargo-fuzz` of every new parser and of the broker's frame decoder, at least 8
  CPU hours per target, with no open crash.
- A source review of the step's code by someone who did not write it (a different agent account
  at minimum, a person for steps that add a dangerous capability).
- `roomia plugin log verify --all` clean after a week of real use by the owner.
- Every finding fixed or accepted by the owner in writing.
- The record goes in `docs/plugins/reviews/step-N.md`. There is no step switch in the code yet. It
  arrives with the first held capability (`notes`, `jobs` or `files`), which the runtime does not
  offer yet, and is then changed only in the commit that adds that record.

The three held dangerous capabilities (`notes`, `jobs`, `files`) each get the same gate on their
own, in any order, after step 0.

## 11. Build order for step 0

Sizes are rough: S under 800 lines, M 800 to 2,500, L more. Each milestone lands with tests.

1. Manifest and check (S). `crates/roomia-plugin`, `manifest.rs`, `roomia plugin check DIR`.
   Done: every field in section 6 parsed and validated, unknown keys reported with a suggestion,
   never permissions refused, the example manifest passes, ten bad manifests fail with the right
   message.
2. WIT and SDK (S). `wit/roomia-plugin/` at `0.1.0`, `crates/roomia-plugin-sdk`,
   `examples/plugins/hello`. Done: `hello` builds for `wasm32-unknown-unknown`, becomes a
   component with `wasm-tools component new`, and its imports are exactly `host`, `settings`,
   `timer`.
3. Runtime process (M). `crates/roomia-plugin-host`: engine config, linker, stubs, import check,
   fuel, epoch, memory limits, frame IPC with `postcard`. Done: `hello` runs; test plugins that
   loop forever, allocate without end, recurse deeply, or import an undeclared interface are
   stopped or refused, each with the right error.
4. Broker and grants (M). Frame decoding with caps, grants in memory and `grants.toml`, `grant`,
   `revoke`, `roomia plugin run ID`. Done: a revoked permission is refused on the next call
   without restart; granting refuses inside a roomia call.
5. Activity log (M). Records, chain, head, anchors, rotation, `log show`, `log verify`,
   `log export`. Done: editing, deleting, reordering or truncating any record makes `verify`
   exit 1 naming the first bad `seq`; a clean log exits 0.
6. Install, export, settings, storage, room-status (M). Folder, archive and URL installs,
   hash pinning, archive limits, `export`, settings file with defaults and `--print-defaults`,
   storage quota. Done: a URL install shows the warning and permission list and
   pins the commit; a tampered archive is refused; a settings typo is reported with line and
   suggestion.
7. Network (M). `net.fetch` in the broker with host list, address checks after DNS, redirects,
   size and rate limits, logging. Done: tests against a local HTTPS server prove that loopback,
   private ranges, unlisted hosts, IP literals and redirects off-list are refused, and that limits
   return `limit`.
8. Linux sandbox (S). `bwrap` launch and the missing-`bwrap` policy. Done: from inside the
   runtime, a test proves no network, no home and a read-only plugin folder.
9. App UI (L). The Plugins window, opened by one button in the sidebar header, a window like Settings with tabs Marketplace, Community plugins and My plugins (list, per-permission switches). The first cut has no community store: that tab shows an empty list and a round "+" button in the bottom corner. Clicking it opens, with a short animation, a text field ("Paste custom plugin URL") and a button "Import custom plugin"; it closes the same way. The button floats over the list corner and takes no row, so the store fits later. Install dialog with the highlighted dangerous list,
   per-permission switches, ask-each-time dialog, activity log viewer, quarantine view. Done: the
   whole flow of section 5 works by hand on Linux. Running `hello` on Windows and macOS waits for
   an OS sandbox there (`not built yet`); until then the app says why it refuses.
10. Marketplace (M). Signed index and revocation fetch, rollback guard, quarantine on revocation,
    the build service script and its pinned container, the reproducibility test. Done: an empty
    verified index loads; a test index with a revoked hash quarantines the plugin; the build
    service rebuilds `hello` twice on two machines with the same hash.
11. Step 0 review (M). The gate of section 10 applied to step 0, with fuzz targets for the
    manifest parser, the frame decoder and the archive reader. Done: the review record exists and
    has no open finding.
12. Community index (S). A separate public repository, `roomia-plugins`, holds `community.toml`
    with one entry per plugin (`id`, `name`, `version`, `source`, `commit`, `module_sha256`). An author opens an
    issue from a template with one field, the plugin repository URL. A GitHub Actions robot
    downloads the module, runs `roomia plugin check` (nothing is executed), and on a pass adds the
    entry in a commit that names the issue, then comments the result; on a fail it comments the
    reason. The robot's token can write only to that repository. We host only the list and signature.
    On the signing server, provision the key once with `roomia plugin market keygen --out market.key`
    and read its public key with `roomia plugin market pubkey --key market.key`. Fetch the approved
    list and run `roomia plugin market sign --key market.key --channel community --entries community.toml --out indexes`.
    Publish `indexes/community.toml` and `indexes/community.toml.sig` as in section 8.
    Revocation applies to community entries too. Pull requests may be accepted later with the same robot. Done: a test
    issue goes to a signed `community.toml` without a person in the loop.

## 12. Open questions for the owner

1. Data-only plugins in step 1 have no code to run. May `module` be left out when the manifest
   only has `[provides]`? Recommended: yes. A plugin without a module has no imports and no
   runtime process, which is strictly safer than an empty `.wasm`.
2. Which dangerous permissions are live in step 0? Recommended: only `net`, because connectors
   need it and it is the one the broker fully mediates. `notes`, `jobs` and `files` stay
   `unavailable` until each passes its own review.
3. "Every host call" at 60 frames a second is 216,000 log records an hour. Recommended: one
   record per surface per second holding the frame count and a digest of all frames; every other
   call stays one record each.
4. Windows and macOS have the process split but no OS sandbox around the runtime. The code took the
   stricter answer: without an OS sandbox the runtime does not start. AppContainer and
   `sandbox-exec` are the candidates to look at after step 1.
5. How is the index signing key separated from the build service? Recommended: the signing key is
   kept outside the build service and signs with a `roomia plugin market sign` command; the build
   service only publishes static files and never holds the key.
6. What happens when the revocation list cannot be fetched for a long time? Recommended: verified
   plugins keep running; unverified ones fall back to ask-each-time for every dangerous call after
   7 days without a fresh list.
7. The brief says "Plugins are version front p4". I read this as: the plugin system is the p4
   milestone of the app (front end) roadmap. I am not sure. Recommended: confirm, and keep the
   `roomia:plugin` API version separate from that label.
8. Dropped. Plugin secrets were removed (section 3, "Plugin secrets, removed").
9. Resolved. Grants carry a lease of about 3 days, and a reinstall of the same version is
   refused (`install.rs`), so install alone could not renew it. Now an explicit grant (`Grants::grant`,
   used by `roomia plugin grant` and the app switch) renews the lease from the time of the grant, by
   the plugin's `lease_days`. If the lease had expired, the plugin's other dangerous grants are
   dropped first, so they do not come back on. Revoke never extends it. Renewal never happens from
   a plugin call or inside a roomia call, where changing grants is still refused.
10. Resolved 2026-12-24. `build.target` no longer allows `wasm32-wasip2`, and the wildcard `wasi:*`
    allowlist is gone from section 9. The runtime still refuses every `wasi:` import.
11. `validate_url` in `install.rs` used to accept IP literals (fixed 2026-12-21: IP literals and local hosts are refused). curl can still follow a redirect to a private
    or loopback host. The `notes` rules say nothing about symlinks or case folding, unlike
    `files.write`. Recommended: refuse IP literals and local hosts in `validate_url`, and add
    no-follow per component and a case-insensitive denylist to the `notes` rules.

## 13. Owner decisions (2026-12-12)

Answers to section 12 and changes that follow from them.

- Q1: yes. A plugin with only `[provides]` may leave `module` out.
- Q2: only `net` is live in step 0. `notes`, `jobs` and `files` answer `unavailable` until each passes its own review.
- Q3: one record per surface per second with the frame count and a digest. Every other call is one record.
- Q4: the manifest gets a compatibility tag, `platforms = ["linux", "windows", "macos"]`. A universal plugin lists all three. A plugin that works on one system lists only that one, and the app neither offers nor loads it elsewhere. Where there is no OS sandbox around the runtime, the plugin does not run and the error says so.
- Q5: the signing key is kept outside the build service. The build service publishes static files and never holds the key.
- Q6: grants for dangerous permissions are leases. At boot the app fetches the revocation list. With a fresh list, a plugin that is not on it has its lease renewed without a prompt. Without internet the app counts from the date of the last good check. When `lease_days` (default 3, the user can lower it) have passed, a window opens at boot: it says the user is at their own risk, names the plugins with dangerous permissions and what they touch (network, and later notes, jobs, files), and says how many days have passed since the last check. If the user authorizes, everything runs as normal until the next check. Nothing pauses on its own. The same test runs while the app stays open, when a lease runs out. Verified and unverified plugins follow the same rule. Common permissions are not affected.
- Q7: confirmed. Plugins are a product front: versions p4.x.y. The `roomia:plugin` API version stays separate.
- Q8: superseded on 2026-12-23. Plugin secrets were removed (issue 324).
- Q6, scope in step 0: only `net` is live, and a plugin with `net` can fetch the list, so the window would almost never open. Build the data in step 0: `last_check`, `lease_days` and the lease expiry in `grants.toml`, the renewal on a fresh list, and the boot check. Build the window itself (and its test) in the same change that turns on the first dangerous capability that works offline (`notes`, `files` or `jobs`).

## 14. Proposal: local API and steps 4 to 6

Status: PROPOSAL, 2027-01-01. Nothing here is built, and the owner has not approved this text or its
merge. Lines marked **Owner** are the answers he gave on 2026-12-30 and 2026-12-31, passed on by the
Roomia leader, and the last one on 2027-01-01, by voice. The rest is how it could work, and the one
reading still to confirm is at the end. Sections 1 to 13 stay in force and win wherever this section
disagrees with them. Each part still opens only after the gate before it closes (section 10).

**Owner, the principle:** Roomia does not limit how a developer builds. A dangerous thing becomes a
switch with a clear warning. Roomia reviews whether the plugin is safe. (Leader's reading, not the
owner's words: the review shows what it found beside the switch and does not block.)

### The three locks, if this is approved

1. **A plugin never reads a login or a key.** Would narrow to what goes through Roomia: no call of
   the API hands over a login or token of Roomia or of the agents, and no switch adds one. A plugin
   could read a credential the user types for it. And the two switches in lock 3 can lead to
   anything on the computer, logins included.
2. **A plugin never draws a permission, approval or login screen.** Would narrow to Roomia's own
   screens: a plugin never draws over, moves or hides them. A plugin allowed to answer for the user
   asks in its own way, and any drawing can imitate Roomia. The seal below is how to tell.
3. **A plugin never raises its own permission.** Would change at level 3 of answering (below), where
   a plugin can ask for an install or a permission, its own included, and the leader decides. A
   plugin still never approves itself or changes its own level. Two switches can reach around all
   three locks, because they can end up running programs as the user: writing files that agents
   obey, and a local program that controls the computer. Their warning is the strongest: "this can
   run anything as you, read your logins and change Roomia's permissions". At level 3 the leader can
   turn on even those two.

**Owner, no switch, ever:** reading logins and tokens; installing a file different from the one that
was checked; banned plugins; Roomia's internal ports; changing trust, roles, protected paths or
budgets. Writing files that agents obey, such as instructions and settings, becomes a switch with a
strong warning. Git hooks, wherever Git looks for them, and Git config wait with step 6.

The first list is about what Roomia itself does for a plugin. Protected paths stay refused with that
switch on.

### Installing and updating

**Owner:** before an install ends, a required screen lists every permission as a switch, explains it
and names the feature that uses it. The necessary ones are on and locked, in grey. Then a final
confirmation. Roomia reviews whether the plugin uses only what it declares. A plugin never installs
an update by itself. It may only download it, if the user set that. Installing is the user's act,
and the screen says whether the permissions stay the same.

- The manifest gives each permission its feature and says whether it is necessary, shown as the
  developer's words. Answering for the user, reading typing, files that agents obey, credentials and
  each local program start off and can never be marked necessary.
- Turning off a necessary permission later stops the plugin until it is on again.
- Cancelling, also at the last step, writes nothing, and the old version stays. The terminal asks
  the same questions one by one.
- A downloaded update is not run, and it is checked again when the user installs it. "The same"
  means the same permissions, scopes, features and necessary marks. Then installing keeps the
  switches and every "always" (**Owner**) and "never". Whatever is new or wider is shown first:
  optional ones start off, and a necessary one needs its own yes.
- Install, update, removal and erasing leave a marker before they change anything. The plugin does
  not run until they finish, and the next start finishes or undoes them. A plugin that is running is
  stopped before its update. A download is dropped if the plugin is removed or banned.
- **What the review can say**, once the import check of section 9 also runs at install: the module
  imports only what it declares, which declared permissions it never imports, and that each call is
  checked against the switches when it runs. **What it cannot say:** what the plugin does with a
  permission it has, or that a feature's name is true. The screen says both, and never the word
  "safe".

### Local API

**Owner:** no port, and the API is only for plugins.

- The API is the `roomia:plugin` interfaces over the pipe the broker already holds. The pipe is the
  identity: plugin key and module hash, no token. Web pages and other programs have nothing to
  connect to. The user's own scripts use the `roomia` CLI. It is part of Roomia, not a paid key.
- **Read** is `room-status`, live today. With `net`, room and account names, job ids and quota
  numbers can leave the machine, and the switch says so.
- **Act** is `room-act`: stop a queued or running job, or send the leader a message, delivered as
  "from plugin ID". **Spend** is `jobs`. The order is read, act, spend, each with its own gate.
  Asking for an install or a permission is a call of its own, with a gate after spend.
- `jobs.result` is a switch of its own, because an agent can write anything it can read in a report.
- A run works on the one room the user started it for. With the app and terminal closed, nothing
  runs. When either closes or the plugin stops, its open questions count as unanswered.
- Every call is logged as in section 7, with the room and with who said yes: the user, an "always",
  or plugin X and its level.

### Asking

**Owner:** every action asks. The buttons are "Yes, just now", "Yes, always", "No" and "No, never".
Always means always, with no ceiling. It covers what the install screen shows and what the plugin
creates later, such as a schedule or a script. After a "no", a plugin may ask at most twice in 5
minutes, counted from that first "no". Then the count starts over, as it does when the app is closed
and opened. Everything can be undone in the permissions screen.

- The question shows the plugin's id and origin and the whole text. One question per plugin is open
  at a time. Past the limit, a request is refused without a question, also after the plugin
  restarts. No answer refuses the request and does not count as a "no", but after two in a row
  without an answer the plugin waits 5 minutes (**Owner**). The call returns a request id at once,
  so the plugin keeps running.
- An "always" or a "never" is for one plugin and one kind of action, with the agents and hosts it
  showed. A schedule or script has its own, can do no more than the plugin that made it, and counts
  as new when it changes. An "always" is deleted wherever a grant is: removal, adoption and
  quarantine. A "never" is forgotten only when the plugin is removed or adopted (**Owner**, for
  removal). A "no, never" and a permission that is off win over everything else, levels included.
- The "always" button says what it opens. For messages: "the leader can start jobs because of one".
- What still stops an "always": the user turning it off, the banned list, and the user's own quota
  caps and ask levels. No plugin changes those. Only level 3 below answers at an ask level.

**Owner, scripts:** a script made by a plugin is TOML, a recipe of Roomia commands, or Rhai when it
needs a condition or a loop. It has only the plugin's permissions.

- In both, a command is a call of the plugin API, never the `roomia` CLI.
- Each script runs in a sandboxed process and pipe of its own, with limits on steps, memory and
  time, never in the broker. Sharing the plugin's would let the plugin use a script's "always".

### Answering for the user

**Owner:** each permission is an on and off switch explained at install. The one for answering has
levels, and each level says what the person gives up. A plugin never changes its own level or turns
on a permission of its own. The phone is a plugin, not a feature of the app, and follows these
rules.

**Owner, who decides:**

- The leader's own requests past a limit, a role or a time: the plugin's yes counts at once, and the
  leader does not question it, because it is an interested party. The level the user turned on is
  the user's setting for these.
- What decides an install or a permission is who the request came from, not what kind it is.
- It came from the plugin's own behavior: part of level 3, and the leader can authorize it, because
  here it is not an interested party.
- It came from the leader, for example in something the leader called: the leader cannot authorize
  it, because it is an interested party. Only a setting the user already left, or the user's own
  yes, allows it.
- The app never stops to wait for the user in everyday work. An install is rare and can wait.

| Level | The plugin can say yes to | What you give up |
|---|---|---|
| off | nothing | nothing |
| 1 | messages and stops, asked by any plugin | "it can speak to your leader, who can start work because of it, and stop jobs, without you seeing" |
| 2 | level 1 and job starts, asked by any plugin | "it can spend your quota and have agents change files, without you seeing" |
| 3, heavy | level 2; the leader's own requests, for one call each: past the ask level, above the agent's highest role, more time, a longer conversation. It can also ask for an install or a permission, and the leader decides | "it decides in your place what your leader may do, also when it was the one who asked the leader, and your leader may install plugins and turn on any permission, network and credentials included, because it asked" |

- "Any plugin" includes itself and those installed later. For its own requests at levels 1 and 2
  this is the same as "always", and the switch says so. What is not in the table waits for the user.
- The plugin gets the plain text of every request at its level. Roomia knows only that the plugin
  said yes, not that the user did, and the log and the leader are told exactly that.
- **Who asked first decides which rule counts.** Roomia records whether an install or permission
  request began with a plugin or with the leader. If a message, job or script from the leader led to
  it, or Roomia cannot tell, it counts as the leader's and waits for the user. **Not solved:** a
  leader can still signal a plugin in ways Roomia does not see, such as a job's status or a note.
- **The risk:** the leader is an AI that reads what the plugin writes. A hostile plugin can talk it
  into a yes, also for a permission of its own, and then it has that permission until the user turns
  it off. Level 3 says so before the user turns it on.
- The leader cannot change a plugin's level. A plugin at level 3 answers the leader's requests, so
  there the leader is an interested party.
- The leader sees the same list as the install screen: origin, whether it was reviewed, each
  permission and its warning. An install turns on only the necessary permissions, and any other is a
  request of its own. The Plugins window shows "asked by X, allowed by the leader" until the user
  has seen it, with one button to undo. What the user undid, removed or answered "no, never" waits
  for the user if it is asked again.
- The user's setting for the leader is off at first, names the plugins and permissions it covers,
  and changes only by the user's hand.
- A waiting install or permission stays listed in the Plugins window, with no 60 second limit, and
  holds nothing else back. Each plugin can have one, besides its one open question. With no answer
  from the leader it is left to the user. Closing the app, or stopping, removing or banning either
  plugin, drops it. The level, the banned list and the file's hash are checked again when it takes
  effect.
- No level covers an update or an adoption, which stay the user's act, or "always", another level,
  the user's quota caps, or a change to a role or budget setting. Banned plugins and files that
  differ from the one checked stay refused.
- A phone plugin asks on the phone in its own way. Roomia does not check that a yes came from the
  user's own device, so a hostile or broken one can say yes up to its level.

### Step 4: draw over the app

**Owner:** a plugin never changes the app. It draws on a layer above it. Above that layer Roomia
keeps the user's decisions and a shortcut that clears the plugin. A panel is a portal: Roomia paints
the real panel where the plugin asks, at the size it asks, and if the plugin covers or alters it, it
loses its mark as authentic. Any plugin can draw, not only verified ones. The seal, a picture and a
word, is on every screen. Showing it all the time is a debug option. With that off, a small eye in
the corner always shows it on a click. A click on a Roomia button inside a plugin counts at once,
with no second confirmation.

- **Always above the plugin:** install and permission screens, approvals, logins, the Plugins
  window, the eye, the credential field and a sign of which plugin has the keyboard. Their colors
  come from no theme or plugin, and a new one takes no answer until one second passes without a
  click or key. This layer would ship before step 2, the first that draws.
- **The shortcut** goes to Roomia before anything else. It stops every plugin that is drawing and
  clears the layer. It uninstalls nothing and changes no permission. A start option opens the app
  with no plugin drawing.
- **The seal** is chosen by the user, and no plugin gets it. The eye's answer opens above every
  plugin, with the name and outline of the one screen or panel it vouches for, so a real panel
  inside a fake window vouches only for itself. A plugin can draw an eye, but not the right picture
  and word.
- **Portal:** clicks and keys inside it go to the real panel, and the plugin gets no picture, text
  or keys from it. Roomia draws the layer from the plugin's list of shapes, so it knows by geometry
  when any plugin draws over a portal, or the portal is cut, faded, stretched or too small to read.
  Then the eye says "altered". A click on a shape over a portal goes to the shape, never through it,
  and a portal that just appeared, moved, changed size or was uncovered takes no click or key for
  half a second.
- **Not solved:** a plugin can draw a lie beside a real button, or a number pad of its own. The eye
  helps only whoever clicks it.
- Two plugins may draw at once, and the user picks which is on top. When a plugin stops, its
  drawing, portals and typing close.

**Owner, typing**, three ways, besides the credential field below:

1. A text box of Roomia's. The plugin never sees the keys.
2. A locked WASM instance that reads the keyboard and has no way out. It may have its own database,
   locked too: only it reads and writes there, and the part with network does not see it. It is
   encrypted, the user can see and erase it, and uninstalling removes it.
3. "Read what I type", with a way out: a switch, off, with a strong warning.

- The box is placed by the plugin and names where the text goes, such as a message to the leader.
  The plugin sees that text only if another switch lets it read that place.
- "Read what I type" gets only what is typed in the plugin's own drawing, with a sign on screen
  while it reads.

- What "no way out" promises: the locked instance runs in its own process, gets data when it opens
  and gives nothing back. No network, shared storage, log, error text or other call. Its drawing,
  clicks, focus, size, database, crash or closing reach no other plugin or part of its own, and
  neither its frames nor its keys are logged. An update never gives the database to another part,
  adoption by another origin erases it, and erasing destroys its key first. What is left: it can
  draw a lie, another process can guess a little from how busy the machine is, and the encryption
  does not stop a program that runs as the user, since Roomia keeps that key on the same computer.

### Credentials

**Owner:** a plugin may ask for, read and keep the credentials the user authorizes, in a field
marked as a credential. The promise is Roomia's: "Roomia never reads or keeps your agents' logins",
to be announced only once it is true. There is no Roomia vault.

- `credentials` is a switch, and the field names the plugin that receives what is typed. Roomia
  hands it to that plugin and does not log, copy or use it. The log also leaves out the hash of what
  a plugin with this switch stores, since a short password can be guessed from it.
- The plugin keeps it in its own storage, a plain file on this computer that Roomia writes on its
  request. The field says so: "PLUGIN will get this, not Roomia. It can keep it in a plain file and
  send it to the sites it may reach".

### Step 5: talk to local programs

**Owner:** the plugin declares which local programs it wants. The user turns them on one by one, all
off at first. Dangerous ones carry a warning and are not forbidden. If the program on the port
changes, Roomia asks again.

- `net` keeps refusing local addresses. `local` is separate, goes through the broker, and reaches
  only `127.0.0.1`, HTTP first. Roomia's own ports are always refused.
- The switch names the program found on the port, by its path and file hash. A launcher or
  forwarder, such as `node`, `java` or a container's proxy, counts as not identified, and the switch
  says so. The broker checks on each connection. A change, or a program running in an agent's
  sandbox, asks again. At level 3 the leader can answer that for the user, as for any other
  permission.
- **Warnings by kind:** a container engine "can control this computer"; a browser's debug port "can
  use the sites you are signed in to"; a password manager or an agent program "holds logins"; any
  other "Roomia does not know what this program allows".

### Step 6: its own program

**Owner:** postponed until we see what people do with the parts above. Git hooks and Git config wait
with it.

### Conflicts with the rules in force

| Rule today | Proposal | If approved |
|---|---|---|
| 1, 5: plugins never approve calls or answer dialogs | levels of answering | allowed up to the level the user picked |
| 1, 5: logins are never readable, whatever the manifest says | lock 1 | narrows to the logins of Roomia and the agents |
| 1: no scripts or code outside WASM | Rhai and TOML | scripts run in the plugin's sandboxed process; native code stays refused |
| 1, 5: raw renderer, never | step 4 | stays; Roomia draws the layer |
| 3: no plugin secrets; plugins cannot ask the user for a key | `credentials` | plugins may ask; Roomia still offers no vault |
| 3: Roomia keeps no key | the locked database is encrypted | stays for the user's keys; this one is Roomia's own and opens no account |
| 4: `net` refuses local addresses | `local` | stays for `net` |
| 4, 5: no rule names files that agents obey; plugins never start programs | files that agents obey | a switch of its own, and agent settings can start programs; `.git/` and protected paths stay refused |
| 3, 5, 8: only a person grants or installs, never from a Roomia call or a leader session | level 3; the user's setting for the leader | the leader can allow what a plugin asks for by itself, of any kind, and what that setting names |
| 2, 3, 9: one module and one process per plugin | locked instance, scripts | each gets a sandboxed process of its own |
| 3: what removal and adoption move or delete | locked database, levels, "always", scripts | removal deletes them; adoption keeps only the scripts |
| 4: `jobs.start` returns the job id and asks once a day; one `jobs` permission; `max_per_day` | asking; `jobs.result` apart | it returns a request id; the number is only shown, as the developer's estimate |
| 5: every dangerous permission can be left off; common ones are one group | necessary ones locked on | the user's other option is not to install |
| 5: an update with the same permissions keeps grants only if verified; new code resets the others | the user installs each update | the install screen is the consent, except an install the leader allows at level 3 |
| 9: no answer in 60 seconds is a no | the ask limit | still refused, not counted as a "no"; two in a row wait 5 minutes |
| 5, 13 Q6: dangerous grants expire | "always" | an "always" does not expire, offline included |
| 7, 13 Q3: record fields; a hash of every call and frame | room, who said yes, typing, credentials | new fields; for typing and credentials only that it happened |
| 9: a leader's call request keeps 200 characters of the task, in a room file, for 60 seconds | level 3 | the broker holds the whole request itself; the 60 seconds stay |
| 9: ask-each-time only for unverified plugins; "allow for this session" | asking | every plugin asks, with the four buttons |
| 10: held capabilities open in any order; steps end at 3 | read, act, spend; steps 4 and 5; the layer above before step 2 | section 10 gains them |
| Issue 144: the app checks a passkey from the phone; a plugin that changes the whole screen needs a strong review and a signature | the phone is a plugin; any plugin draws | dropped; levels, the layer above and the seal take their place |

### Still to confirm with the owner

His last answer names no exception by kind of permission. The text reads it as covering all of them,
network, credentials, typing, local programs and files that agents obey included. If he wants some
of these to always wait for him, they go in a list here.

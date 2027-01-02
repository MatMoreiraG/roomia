# Threat model: plugins, step 0

What step 0 of the plugin system (`docs/plugin-design.md`) protects, from whom, and with what. Step
0 is the runtime, the broker, the common permissions, `net`, the activity log, install, the signed
indexes, the build service and the Plugins window. Each later step updates this file before its gate
opens.

Limits that the owner accepts are listed under "What is left". A flaw that is not fixed yet is not
described here. It is reported in private, and the step's review names it once it is fixed.

## What is worth protecting

| Asset | Where it is |
|---|---|
| Logins, keys and tokens of the agents and the user | the CLIs' own folders, the keyring |
| The user's files and the room's code | the home folder, the workspace |
| Quota and money | the agents' accounts |
| The rules of the room: trust, roles, protected paths, approvals | `room.toml`, roomia's config folder |
| Grants | `grants.toml` in roomia's config folder |
| What `room-status` shows: the room's name, job ids, states and times, agent and account names, chairs, quota percentages | the broker's memory |
| A plugin's own storage and settings | `plugin-data/`, `plugins/ID.toml` |
| The record of what plugins did | the activity log, `ID.head`, `anchors.jsonl` |
| The marketplace's word: indexes, revocations, the signing key | roomia.dev; the key stays off the build service |

## Who attacks

1. **A hostile plugin.** Its author controls the module, the manifest, the data files and the server
   it talks to. The design is built around this attacker.
2. **A good plugin with hostile input**, such as an answer from its server.
3. **A plugin that got past the WebAssembly engine** and runs code in the runtime process.
4. **Whoever serves or changes a download**: the archive, an index, the revocation list.
5. **An author who sends hostile source** to the build service.
6. **An agent in a roomia call** that is led by a prompt injection and wants to give a plugin more
   power.

Not defended against, as in section 1 of the design: a hostile program that already runs as the user.
It can read the same files as roomia, and can rewrite the log, its head and its anchors together. The
leader is such a program too: it runs outside the sandbox, and only its own rules keep it from
answering in the user's place.

## Boundaries

### 1. Module to runtime

The module gets only the imports its manifest declares, and an undeclared permission's import refuses
the load. Memory, tables, stack, instruction count and time are limited. There is no WASI, no thread,
no shared memory and no cache of compiled code.

Held by: `check_imports` and `limits.rs` in `crates/roomia-plugin-host`. Tested by `tests/runtime.rs`:
endless loops, endless allocation, deep recursion, undeclared imports, start functions, too many
tables, a component over 8 MiB.

What is left: a bug in `wasmtime`. The next boundary is there for it.

### 2. Runtime to the rest of the machine

The runtime is a process of its own, one per plugin, in `bwrap`: no network, no home folder, no
capability, an empty environment, the plugin's folder read-only. It cannot start programs (seccomp)
and sets limits on its own memory and open files before it loads the module. Without `bwrap`, and on
Windows and macOS, no plugin runs.

Held by: `plugin_sandbox_command` in `crates/roomia-core/src/platform/linux/plugin.rs` and `serve` in
`crates/roomia-plugin-host`. Tested from inside the sandbox.

What is left:

- A bug in the kernel. The seccomp filter only stops new processes. A filter of all other system
  calls is a later hardening.
- A plugin's own work stays within `call_ms` per call. Compiling it at load has no time limit, and
  the number of plugins that run at once has none either.

### 3. Runtime to broker

The broker takes the runtime for hostile. Every frame has a size limit that is checked before it is
read, and every list and text inside it a limit of its own. The broker reads the grants again on every
call. A stub that the runtime leaves out changes nothing. Text from the runtime is escaped and cut
before it reaches the log.

Held by: `frames.rs` and `broker.rs`. Tested in both, and fuzzed (`frame`).

What is left: the fuel and the plugin's own answers in the log come from the runtime and can be false.

### 4. Broker to network (`net`)

HTTPS only, to hosts and ports the manifest lists and the user granted. The broker resolves the name
itself, refuses every address that is not public, and connects to the address it checked. Redirects
follow the same rules, at most three, and lose `Authorization` and `Cookie` on another origin. Size,
rate and daily volume are limited per plugin, and taking the grant away ends a request under way.

Held by: `net.rs`. Tested there against a local HTTPS server, and fuzzed (`response`).

What is left: **a granted host receives whatever the plugin sends it.** `room-status` is a common
permission, so a plugin with `net` can send out all that it shows. The consent dialog names the hosts,
an unverified plugin asks each time, and the log holds each request's host and size.

### 5. Broker to the user's files

A plugin has no file access. Storage keys become hashed file names in its own folder, with a limit on
size and number. Settings are read-only for it. `room-status` holds no task text and no path.

Held by: `storage.rs`, `settings.rs`, `room_status.rs`, with tests in each.

### 6. The user's consent

Common permissions come with the install. A dangerous one has a box of its own, off by default. A
grant is tied to the plugin's origin, to its module's hash and to the scope that was shown, so an
update, a wider scope or another source with the same id starts without it. Dangerous grants stop
after at most three days without a fresh revocation list, until a refresh or a new consent. Granting,
installing and signing need a person at a terminal or in the app, and roomia's config folder
is read-only in an agent's sandbox. Names and texts that a plugin chose are one line of limited length
without control or text direction characters, in the terminal and in the app.

Held by: `grants.rs`, `lease.rs`, `approval.rs`, `manifest.rs`, `cli.rs`, with tests in each.

What is left: a person can allow something harmful. The dialog can only say what is asked for.

### 7. Install

An archive comes over HTTPS from a public host. Links, special files, bad or repeated paths, too many
files and too many bytes are refused, and only what the manifest names is kept. The module's hash is
checked at install and before each start. An interrupted adoption is finished, and what an interrupted
install left is swept. A plugin from another origin with the same id takes over only through an
adoption that the user confirms. An update keeps the version before it. Going back to that one asks for
its permissions again, and a revoked version is refused. A disabled plugin does not start, and one that
runs is refused every call and stopped.

Held by: `install/`. Tested there, and fuzzed (`archive`, `manifest`).

What is left: `curl` follows up to three HTTPS redirects without the address check that `net` has
(open question 11 of the design). The answer still has to be a valid package, and nothing of it goes
back to the redirecting server. Data files have no hash of their own; step 0 does not use them.

### 8. Marketplace

Indexes and revocations are signed with Ed25519, checked before they are parsed, and refused when
older than the last one accepted. A download that was signed more than 14 days ago is refused too. A
revoked plugin loses its grants, stops, and does not load again.

The build service (`scripts/plugin-build`) rebuilds a verified plugin from its source in a container.
Its dependencies are fetched first, through a proxy that reaches public HTTPS hosts only, and the
plugin's own command runs without network. A match
proves that this command on this commit gives this module. It does not prove that the module holds
nothing else, or that the source is harmless. That is a person's review.

Held by: `market/`, `revocation.rs` and `scripts/plugin-build`, with tests in each.

What is left: whoever has the signing key can publish anything. It is kept off the build service and
off the assistants' machines. Someone who blocks the network can hold back a revocation for up to
three days for dangerous permissions, and common ones go on.

### 9. The activity log

Only the broker writes it. Each record holds the hash of the one before, so an edit, a cut or a
changed order shows. `ID.head` and `anchors.jsonl` show a cut end. A large jump of the clock leaves a
mark, which accuses nobody. Calls over a rate share a record, so a plugin cannot fill the disk fast.

Held by: `crates/roomia-plugin-log` and `session_log.rs`. Tested with changed, cut, damaged and
reordered logs, with a simulated week of crashes and clock jumps, and fuzzed (`log`).

What is left:

- Whoever rewrites the log, its head and the anchors together leaves no trace, a clock mark included.
- A clock that is wrong but consistent from the first record on passes. Section 7 of the design lists
  the other cases that leave no mark.
- Records after the last written head, about a second's worth, can be lost in a power cut, and a
  change to them reads as that.
- Old segments are never deleted: per plugin about 45 MB a day at worst, 100 MB more with `net` at its
  limit.
- Refusals after the first 256 of a session have no record. A permission that was given and taken
  away between two runs has none either.
- `log verify` only reports. Quarantine for a broken log is not built yet.

## Assumptions

- The kernel, `bwrap`, `curl`, Docker, `wasmtime` and the TLS library do what they promise.
- roomia's own release is the one its author built.
- The user's account is not already taken over.

# `roomia-plugin/src/broker.rs`: maintainer overview

## Purpose
The broker is the trusted side of a running plugin. It starts `roomia-plugin-host` in the OS sandbox, answers each import the plugin makes after checking the grants on disk, writes the activity log, and decides what happens when the runtime dies. It never runs plugin code and treats every frame from the runtime as hostile.

## How the parts fit together
- `run_in_room_with_approver` is the entry the CLI and the app use. It and its siblings end in `run_session`.
- `run_session` does the load checks, opens the activity log and builds one `Broker` for the whole run.
- `supervise` runs the runtime process until it ends for good. `Restarts` counts the restarts of the last 10 minutes.
- `run_process` starts one process, runs `Broker::session` against its pipes and sorts the end into `Exit::Clean`, `Exit::Crashed` or an error.
- `Broker::session` is the conversation: load, `init`, then events until no timer is left, then `shutdown`.
- `CommonCapabilities` holds the grants, the settings, the storage and the revocation list. `block` and `has_grant` decide each call.
- `Crash` marks the errors that count as the death of the runtime.

## Order of events in the main flow
1. Refuse a plugin whose ID or module hash is revoked.
2. Check the component's SHA-256 against the manifest and the recorded origin against the pin.
3. Prepare the sandbox command, lock and open the activity log.
4. Start the process, load the component, call `init`.
5. Loop: read the grants again, send `revoked` for each permission that is gone, send `settings-changed` and due timers.
6. With no timer left, call `shutdown` and end.
7. After a crash, go back to step 4, at most 3 times in 10 minutes. The next crash revokes every grant, writes a `quarantine` record and returns an error with the reason.

## What it refuses and why
- A revoked plugin: it does not load, and `block` denies it every capability. A ban must not depend on which permission the plugin uses.
- Dangerous permissions on an expired lease or after the clock moved back: the revocation list may be out of date. Common permissions keep working.
- Any system without an OS sandbox: the runtime does not start.
- A restart after a normal end, an error the plugin returned, a refused load, a sandbox that could not start or a signal from outside: none of these is a crash.
- A restart after the user revoked a permission: starting the plugin again would work against the user.

## Example caller
```rust
fn start(host: &Path, id: &str, log_dir: &Path) -> anyhow::Result<()> {
    let paths = Paths::user()?;
    let (dir, manifest) = install::current(&paths, id)?;
    broker::check_not_revoked(&paths, &manifest)?;
    // No room and no approver: room-status is unavailable and nobody can be asked.
    broker::run_in_room_with_approver(host, &dir, manifest, &paths, log_dir, None, None)
}
```

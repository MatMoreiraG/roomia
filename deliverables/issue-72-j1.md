# Issue 72 J1: merge and test config

## Changes

- `crates/roomia-core/src/call_policy.rs`
  - Added `OnConflict` (`ask_leader`, `same_agent`, `resolver`) and
    `LandWhenDirty` (`if_disjoint`, `never`) enums with `FromStr` errors that
    name the key.
  - Added `MergePolicy` and `TestPolicy` with `Default` and exactly these public
    fields:
    - `MergePolicy`: `on_conflict`, `resolver_agent`, `test_timeout`,
      `retry_failed_test`, `max_retests`, `excerpt_lines`, `land_when_dirty`,
      `sandbox_tests`.
    - `TestPolicy`: `command`, `always`, `env`, `folders`, with `always` as
      `Vec<PathBuf>`, `env` as `BTreeMap<String, String>` and `folders` as
      `BTreeMap<PathBuf, String>`.
  - `RoomPolicy` now carries `pub merge: MergePolicy` and
    `pub tests: TestPolicy`; missing sections use the defaults.
  - `[merge]` and `[tests]` are parsed with the existing `field`, `parsed`,
    `duration` and `known_fields` helpers. Unknown keys report
    `unknown setting merge.<key>` / `unknown setting tests.<key>`.
  - `test_timeout` defaults to 10 minutes, `retry_failed_test` to true,
    `max_retests` to 2, `excerpt_lines` to 40, `land_when_dirty` to
    `if_disjoint`, and `sandbox_tests` to true.
  - `on_conflict = "resolver"` requires a non-empty `resolver_agent`.
  - Folder keys in `[tests.folders]` and every `[tests] always` entry must be
    relative and must not contain `..`.
  - `worktrees` remains `false`; its default was not changed.
- `crates/roomia-core/src/roles.rs`
  - Added commented `[merge]`, `[tests]` and `[tests.folders]` keys to
    `ROOM_DEFAULTS`. No other template values changed.

## Tests added in `call_policy.rs`

- Defaults when both sections are missing, including `worktrees = false`.
- Unknown keys in `[merge]` and `[tests]`.
- Folder keys are relative and reject `..`; `always` follows the same rule.
- Bad duration names `test_timeout`.
- `on_conflict` and `land_when_dirty` enumerations.
- `resolver` requires a non-empty `resolver_agent`.
- Full `[merge]`, `[tests]` and `[tests.folders]` parse.
- `ROOM_DEFAULTS` parses after its commented table/key lines are uncommented.

## Commands and results

Focused suite:

```text
test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 248 filtered out; finished in 0.00s
```

`cargo test --workspace --no-fail-fast`:

```text
test result: ok. 43 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.13s
test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s
test result: FAILED. 36 passed; 34 failed; 0 ignored; 0 measured; 0 filtered out; finished in 30.53s
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
test result: FAILED. 256 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 2.04s
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

The 34 `roomia-cli` failures are environmental: the sandbox cannot create a
nested bubblewrap namespace (`bwrap: Creating new namespace failed ... ENOSPC`),
and a few tests cannot find an `opencode` executable. The single `roomia-core`
failure is the warned-about
`jobs::tests::replacing_chair_six_removes_its_marker_and_preserves_job_history`
(`assertion failed: jobs.overview_with_unread()?.1.is_empty()`). It was rerun
alone once more and failed the same way:

```text
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 257 filtered out; finished in 0.01s
```

`cargo clippy --workspace --all-targets` passed with no warnings (`Finished
dev profile ... in 12.49s`).

## Deviation

`/var/tmp/roomia-shared-target` is read-only inside this call's sandbox
(`Read-only file system` on `touch`), so cargo could not use it. Builds and
tests used `CARGO_TARGET_DIR=$PWD/target` in the checkout instead, with
`CARGO_BUILD_JOBS=4`. Generated output is under the ignored `target/` folder.

# `crates/roomia-core/src/culprit.rs`

## Purpose

When the merge queue's test run of a batch fails, this module says which job of the batch the
output points to, from the failing file or test (#350 slice 6a). The queue takes that job out of the
batch and tests the others again first (slice 6b).

## How the parts fit together

- `find_culprit` is the entry point. It takes the commands of the failed run, the checkout they ran
  in, a function giving the Cargo root of a command's folder (`test_runner::cargo_root`) and one
  `Member` per job: the files the job changed and the tests its diff added.
- `added_tests` reads a unified diff (`Worktree::rust_diff`) for new `fn` lines under `#[test]` or
  `#[...::test]`.
- The answer is a `Culprit`: `Member` with the job's index and what points at it, or `Unknown` with
  the reason.
- `merge_queue.rs` calls it from `name_culprit`.

## Order of events in the main flow

For each command that failed, `find_culprit` checks that it can be read at all, then reads both the
first run's output and the retry's. `read` turns an output into compile errors (with every `-->`
and `:::` place) and failing tests (with their panic places), and checks that nothing is missing.
`attribute` maps each place to a workspace path and collects the jobs that changed that file or
added that test. All failures must end at the same single job.

## What it refuses and why

A wrong name costs a test run and puts a job behind others for a failure it did not cause, so any
doubt gives `Unknown`: two jobs match; a failure matches no job; a command is not made of plain `cargo` steps,
so its relative paths have no known start; it timed out, was killed or ran out of memory; a test
program crashed; the output was cut; or the first run and the retry point to different jobs.
Warnings are not failures and are left out.

A match on a file means that the job changed the file, not that its change is the broken one. The
queue therefore fails the named job only when its own test run, after the other jobs', fails.

## Example caller

```rust
let root = |folder: &Path| test_runner::cargo_root(checkout.path(), folder);
match culprit::find_culprit(&run.commands, checkout.path(), root, &members) {
    Culprit::Member { index, why } => log.line(format!("job {}: {why}", ids[index])),
    Culprit::Unknown(why) => log.line(why),
}
```

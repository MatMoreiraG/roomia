Done: Audited vault staleness and lock handling across `crates/roomia-core/src/vault/stale.rs` and `crates/roomia-core/src/jobs.rs`.
Learned: `jobs.rs`: the idle timer polls workspace mtimes every 2 seconds in addition to adapter stdout.
[[merge_queue.rs]] tests each worktree in a clean checkout before fast-forwarding the main branch.
session-lock: wrong: the runner uses an open-file-description `fcntl` lock on `jobs/<id>.run`, not `flock`.
Left: nothing

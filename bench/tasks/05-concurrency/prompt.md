This Rust crate (`ledger`) is an in-memory ledger shared between threads (`Arc<Ledger>`). Under load it misbehaves:

- Balances sometimes go negative.
- `total()` sometimes reports a sum that differs from the money in the system, though transfers only move money around.

Fix `src/lib.rs` so that, with any number of threads calling `transfer`, `balance` and `total` at once:

1. No balance ever goes negative, and a transfer that is refused changes nothing.
2. `total()` always returns the true sum, even while transfers are running.
3. Nothing deadlocks, whatever the mix of transfer directions.
4. Transfers between unrelated accounts still run in parallel. A single lock around the whole ledger is not acceptable.
5. The debit hook keeps its contract (see `set_debit_hook`): called once per successful transfer, with the source account, while that account is locked and before it is debited. Tests use slow hooks.

Keep the public API and the error values as they are. Keep the existing tests passing, add concurrent tests, and run `cargo test`.

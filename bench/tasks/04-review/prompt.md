This Rust crate (`stockroom`) tracks stock and the holds that shopping carts place on it. `CHANGE.diff` is a change that was just applied: batch holds, paging, quotes and a per-SKU count of held units. Its tests pass. Review it for bugs before it ships.

Write `REVIEW.md` at the repository root with one finding per line, in this form:

```text
- src/lib.rs:LINE: what is wrong and what it breaks
```

`LINE` is the line in the current `src/lib.rs` where the fix belongs. Report real defects only (wrong results, panics, broken documented behavior, state that goes stale), not style or naming. List at most 12 findings; a longer list scores zero. Do not change the code. You may write scratch tests to confirm a finding, but they are not graded.

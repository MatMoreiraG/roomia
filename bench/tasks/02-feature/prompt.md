This Rust crate (`logq`) filters log records with a small query language (see the comment at the top of `src/lib.rs`). Today a query can only join conditions with `and`. Add `or`, `not` and parentheses:

```text
(level>=warn or latency>2s) and not service=healthcheck
```

Rules:

- `not` binds tightest, then `and`, then `or`. So `not a and b or c` means `((not a) and b) or c`.
- `and`, `or` and `not` are keywords only where a condition or a joining word can start. A value is never a keyword: `service=or` still means the service named `or`.
- Everything the parser accepts today must keep its meaning.
- Errors keep the existing convention: `ParseError.pos` is the byte offset where the offending token starts, or the input length if the input ended early. A `)` with no open `(` is an error at that `)`. A missing `)` is an error at the end of the input. `()` is an error at its `)`.
- At most 32 parentheses may be open at once. The parenthesis that would go past that is an error at its position.
- Long inputs must work: a chain of 100,000 `not`s before a condition, or 100,000 conditions joined by `and` or `or`, must parse, match and be dropped without overflowing the stack.

Keep the public API as it is (`Query::parse`, `Query::matches`, `Record`, `Level`, `ParseError`). Keep the existing tests passing, add tests for the new syntax, update the comment at the top of `src/lib.rs`, and run `cargo test`.

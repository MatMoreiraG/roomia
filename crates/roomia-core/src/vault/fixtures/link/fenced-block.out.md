---
type: how
summary: Fenced code stays untouched
writer: claude
---
Outside fences, [[vault.rs]] and [[Chair|chair]] get linked.

```sh
cat crates/roomia-core/src/vault.rs
echo chair `merge_queue.rs`
```

~~~markdown
Inside tilde fence: vault.rs and chair stay plain.
~~~

After the fence, [[merge_queue.rs]] links again.

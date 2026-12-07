---
type: how
summary: Path matching precedence
writer: claude
---
Full path [[vault-lint.rs|crates/roomia-core/src/vault/lint.rs]] wins over suffix [[vault-lint.rs|vault/lint.rs]] and bare [[vault-lint.rs|lint.rs]].
Unique suffix [[vault-mod.rs|vault/mod.rs]] links, while ambiguous bare mod.rs stays plain text.

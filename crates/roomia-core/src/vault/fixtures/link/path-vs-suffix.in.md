---
type: how
summary: Path matching precedence
writer: claude
---
Full path crates/roomia-core/src/vault/lint.rs wins over suffix vault/lint.rs and bare lint.rs.
Unique suffix vault/mod.rs links, while ambiguous bare mod.rs stays plain text.

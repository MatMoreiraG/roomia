# `roomia-core/src/vault/link.rs` – Maintainer Overview

## Purpose
The *linker* automatically inserts Markdown `[[link]]` references into vault notes. It builds a *term table* from all notes, respects `exceptions.md`, and produces a set of `Edit`s that can be applied safely.

## Main Flow
1. **Parse notes** – `Target::from_note` extracts searchable forms (title, aliases, paths, keys, etc.) from each note.
2. **Load exceptions** – `Exceptions::parse` reads `exceptions.md` and builds a map of forbidden or forced links.
3. **Build term table** – `term_table` groups all `Target`s, resolves ambiguities, and creates `Terms` containing:
   * `targets` – the list of notes.
   * `forms` – folded forms with resolution (`Note`, `Blocked`).
   * `ambiguous` – forms that map to multiple notes.
4. **Plan edits** – `plan(&terms, path, text)` scans the note text, skips protected regions (front‑matter, code fences, tables, comments), finds the first occurrence of each linkable form, and creates an `Edit` with the replacement `[[title|surface]]`.
5. **Apply** – `apply(text, &plan)` builds the new text by splicing in the replacements.
6. **Run over vault** – `Vault::link_locked` iterates over all notes, calls `plan`, aggregates statistics in `LinkRun`, and optionally writes the changes (`write: true`).

## Important Types & Functions
- `pub const EXCEPTIONS_FILE` – name of the exceptions note.
- `struct Target` – one note as a link target (fields `title`, `aliases`, `kind`, `path`, …).
- `enum Exception` – `Never` or `Only(String)` rules from `exceptions.md`.
- `struct Exceptions` – collection of exception rules.
- `struct Ambiguous` – a form that maps to several notes.
- `struct Edit` – a single replacement (`range`, `target`, `surface`, `replacement`).
- `struct LinkPlan` – a list of `Edit`s for one note.
- `struct LinkRun` – summary of a run (`changed`, `added`).
- Functions:
  - `fn is_user_note(path: &str, text: &str) -> bool`
  - `fn plan(terms: &Terms, path: &str, text: &str) -> LinkPlan`
  - `fn apply(text: &str, plan: &LinkPlan) -> String`
  - `fn link(terms: &Terms, path: &str, text: &str) -> String`
- `impl Vault`
  - `fn link_terms(&self) -> Result<(Terms, Vec<(String, String)>)>`
  - `fn link_locked(&self, only: Option<&[String]>, write: bool) -> Result<LinkRun>`
  - `fn link(&self, only: Option<&[String]>, write: bool) -> Result<LinkRun>`

## What It Refuses & Why
- **The person's own notes**: `is_user_note` is true for notes under `user/` and notes that name no writer. They are never edited.
- **The exceptions note itself** (`EXCEPTIONS_FILE`) gets no links.
- **Exceptions**: a form marked `Never` is not linked. `Only` links a form to one note, whatever else claims it.
- **Protected text**: front matter, code fences, tables, comments and existing links are left as they are.
- **Repeats**: only the first mention of a note is linked.

## Example Caller
`only` takes note paths relative to the vault, not source files. With `write` false nothing is saved.

```rust
fn preview(vault: &Vault, note: &str) -> Result<()> {
    let run = vault.link(Some(&[note.to_owned()]), false)?;
    println!("{} notes would change, {} links", run.changed.len(), run.added);
    Ok(())
}
```

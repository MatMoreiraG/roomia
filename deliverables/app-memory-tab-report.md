# Memory tab

Implemented the app's Memory tab with the requested three-tab navigation, vault folder tree,
plain-text search, note detail with frontmatter chips and staleness, clickable wikilinks, backlinks,
and a static folder-grouped graph. The graph uses stable writer colours, a legend, link edges,
faded retired or stale notes, thick trap/rule borders, and a toggle for log notes. Obsidian opening
is disabled with an installation tooltip when no `obsidian` executable is available.

Vault reads run through the background executor. The small `Vault::all_notes` helper reuses the
core parser, index and staleness calculation and can include log notes. User notes are created in
`user/` without frontmatter, edited as plain text, atomically saved and committed as `user`.
Agent notes remain read-only; mark, comment and copy actions are disabled with separate button
helpers for later command wiring. Added focused state and filesystem tests and updated
`app/roomia-app/NOTES.md`.

**Validation:** `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and
`cargo test` passed from `app/`. The requested `/var/tmp/roomia-app-target` was read-only, so the
checks used the ignored checkout `../target` directory instead. Cargo still reports the existing
unused optional `gpui_platform` dependency in `roomia-term`.

**Unavailable references:** `.roomia/deliverables/vault-structure/final.md` and
`.roomia/deliverables/app-jobs-tab.md` were not present in this checkout. The referenced board and
minutes under `/home/user/lab/project/.roomia/` could not be read because access was denied.

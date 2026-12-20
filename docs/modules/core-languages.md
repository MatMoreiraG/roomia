# `languages`

Purpose: language specs. A spec is a data-only TOML file that tells the inventory a language's
extensions, which folders to skip, where packages start, and how to find imports and
outline items with regexes and file docs with comment markers; it also tells the test gate how to find a test command. Nothing in a
spec runs code except `test_command`, and only a built-in command, or a user or room command identical to it, is run without asking (see
`CommandTrust`). The writing guide is `docs/languages.md`.

## Where specs come from

Later sources replace earlier ones with the same id (the file name without `.toml`):

- built in: `src/languages/builtin/*.toml`, embedded in `BUILT_IN` (the list also sets the order the
  test gate tries markers in);
- the user: `<config>/roomia/languages/*.toml`, under `DIR_NAME`;
- the room: `<room>/languages/*.toml`.

`LanguageSet::load(room)` reads all three; `LanguageSet::built_in()` reads only the built-ins, and
`LanguageSet::from_dirs(user, room)` takes explicit folders. A file that does not parse or check is
skipped with a reason in `invalid()`, which `roomia languages` prints. Loading never
fails.

## The parts

- `Origin` says where a spec came from: `BuiltIn`, `User(PathBuf)` or `Room(PathBuf)`; `describe`
  and `is_built_in` read it. `LanguageSpec` is one loaded language: `id`, `name`, `module_label`,
  the string lists, the compiled `import_patterns` and `outline_patterns`, the `doc_comments` markers,
  `test_markers`, `test_command`, its `origin` and the `replaces` it shadowed.
- `DocMarker` is a `Line(prefix)` or a `Block { open, close }`. `OutlinePattern` is a compiled
  `regex` and `has_vis` (whether a `vis` capture decides if a match goes to *Defines*).
- `InvalidFile` is a skipped file: `path`, `line`, `reason` and the `action` roomia took instead.
- `CommandTrust` says how the gate may use `test_command`: `Trusted`, `Approved` (the room approved
  this exact text) or `Proposed` (shown, never run).
- `LanguageSet` holds the specs and lookups. `specs()`, `get(id)`, `invalid()`, `notes()`,
  `for_path(rel)`, `ignores_dir(name)`, `generic_imports()` and `command_trust(spec, approved)`
  are its readers.
- `IMPORT_CAPTURES` and `OUTLINE_CAPTURES` name the captures a pattern may use.

## The order of events

`from_dirs` first compiles the `GENERIC_IMPORTS` patterns (used for files whose language has no
spec), then adds each built-in spec, then records `built_in_commands` (id to command). It scans the
user folder and then the room folder with `add_dir`, which reads every `*.toml` in sorted order,
runs `read_spec` and `parse_spec`, and replaces an earlier spec with the same id (recording it in
`replaces`). Finally `index()` orders the specs (built-in order first, then other ids
alphabetically) and builds the extension and ignore lookups.

`for_path` looks an extension up. A room spec beats a user spec beats a built-in one; within a
level the gate order wins, and two specs claiming one extension produce a `note`. A folder is
skipped when some spec lists it in `ignore_dirs`, either as a plain name or as a glob.

## What it refuses, and why

- `read_spec` skips a file larger than `MAX_SPEC_BYTES` and one that is not UTF-8.
- `valid_id` skips a file whose name is not lowercase letters, digits, `-` or `_`, starting with a
  letter or digit.
- `parse_spec` refuses an empty `name`; an empty `module_label`; empty `extensions`; an extension
  written with a leading dot or with anything but lowercase letters, digits, `_`, `-` or `+`.
- `names` refuses an `ignore_dirs` or `test_markers` entry that is empty, contains a path separator,
  or looks like a glob but is not one. `rel_paths` refuses an `entry_points` or `module_roots` entry
  that is empty, absolute, contains `\`, or has a `..` part.
- `compile` refuses a pattern that is not a valid regex, that lacks the required capture
  (`path` for imports, `name` for outline), or that uses a capture name outside the allowed list.
- `doc_comments` refuses an entry that is neither one prefix nor an open-and-close pair; a
  `test_command` that is empty or spans more than one line is refused.
- `limited` refuses a list with more than `MAX_LIST` entries.
- `command_trust` returns `Proposed` (never run) for a user or room command that is not the
  built-in text and that the room has not approved exactly.

## One caller

```rust
fn command_for(room: &Path, rel: &str) -> anyhow::Result<Option<CommandTrust>> {
    let set = LanguageSet::load(Some(room));
    let approved = approved(room)?;
    Ok(set
        .for_path(rel)
        .and_then(|spec| set.command_trust(spec, &approved)))
}
```

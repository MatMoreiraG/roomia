# Writing a language file

Roomia reads a project to build its inventory: which files exist, what language each one is,
what each file is about, what it defines and what it imports. It also looks for a test command
for each folder. For Rust it uses a real parser. For every other language it uses a language
file: a small TOML file with data only. Nothing in it runs, with one exception (`test_command`),
and that one needs your approval first.

This guide explains every field, how roomia uses it, and how to check a file before you rely
on it. The built-in TypeScript file is the reference example:
`crates/roomia-core/src/languages/builtin/typescript.toml`. Read it next to this guide.

## Where language files live

Roomia loads language files from three places, in this order:

1. Built in. The files in `crates/roomia-core/src/languages/builtin/` are compiled into the
   roomia binary. Among them are `rust.toml`, `typescript.toml` and `javascript.toml`.
2. Your config folder: `~/.config/roomia/languages/` (or `$XDG_CONFIG_HOME/roomia/languages/`
   when that variable is set). These apply to every room you open.
3. The room: `languages/` inside the room folder. For a project room that is
   `.roomia/languages/` at the project root. These apply to that room only.

The file name without `.toml` is the language id. A later file with the same id replaces the
earlier one completely; fields are not merged. So a room can replace the built-in TypeScript
file by adding `.roomia/languages/typescript.toml`, and you can add Nim for all your rooms
with `~/.config/roomia/languages/nim.toml`.

The id must be lowercase letters, digits, `-` and `_`, and must start with a letter or a digit.
`python.toml`, `c.toml`, `cpp.toml` and `objective-c.toml` are fine. `Python.toml` and
`c++.toml` are refused.

The id is also the `lang` that every file of that language gets in the inventory. Roomia
already gives some files a label without any language file: `rust`, `typescript`,
`javascript` (.js, .mjs, .cjs), `shell` (.sh, .bash, .zsh), `toml`, `markdown`, `json`,
`yaml`, `html`, `css`, `text`, `dockerfile`, `makefile`, and `unknown` for everything else. If
you write a file for one of those, use the same id (for example `javascript.toml`, not
`js.toml`) so the label stays the same.

## A complete example

This is a full Python file, which is also a built-in language; a copy in your room replaces the built-in one. Every field is used once. The sections below explain each one.

```toml
# Python.
name = "Python"
module_label = "package"
extensions = ["py", "pyi"]
ignore_dirs = ["__pycache__", ".venv", "*.egg-info"]
entry_points = ["pyproject.toml", "setup.py"]
module_roots = ["src", "."]
import_patterns = [
  # from a.b import c; from . import c; from ..x import y
  '''^\s*from\s+(?<path>\.*[\w.]*)\s+import\b''',
  # import a.b, import a.b as c
  '''^\s*import\s+(?<path>[\w.]+)''',
]
doc_comments = ['""" """', "#"]
outline_patterns = [
  '''^(?<kind>class)\s+(?<name>[A-Za-z_]\w*)''',
  '''^(?:async\s+)?(?<kind>def)\s+(?<name>[A-Za-z_]\w*)''',
]
test_markers = ["pyproject.toml", "pytest.ini"]
test_command = "python -m pytest"
```

## Fields

Only `name` and `extensions` are required. Every other field may be left out, and then it is
empty (or `module` for `module_label`). Any field name not listed here makes roomia skip the
whole file, so a typo such as `extension` instead of `extensions` is reported, not ignored.

Each list except `extensions` may have at most 64 entries; `extensions` has no cap. A file may be at most 256 KiB.

### name

The name people read, in `roomia languages` and in messages.

```toml
name = "Python"
```

It must not be empty.

### module_label

What a package of this language is called: `crate` for Rust, `package` for TypeScript, `gem`
for Ruby, `module` for Go. Roomia shows it next to the name in `roomia languages` and stores it
as the `label` of each package it finds through `entry_points`. When you leave it out it is
`module`.

```toml
module_label = "package"
```

### extensions

The file extensions of this language, written without the dot, in lowercase. Allowed
characters are lowercase letters, digits, `_`, `-` and `+`.

```toml
extensions = ["py", "pyi"]
```

Roomia compares only the last extension of a file name and ignores case, so `Main.PY` is Python
and `types.d.ts` counts as `ts`. That is also why an entry may not contain a dot: write `ts`,
not `d.ts`, and never `.py`.

Files without an extension (`Makefile`, `Dockerfile`, `Gemfile`, `Rakefile`) cannot be claimed
by a language file.

When two languages claim the same extension, one of them wins and `roomia languages` prints a
note under Notes. A room file wins over a file in your config folder, which wins over a
built-in file. Between two files at the same level, the one earlier in gate order wins: the
built-in ids in their built-in order (`rust`, then `typescript`), then every other id
alphabetically. So if `c.toml` and `cpp.toml` both claim `h`, the `.h` files are `c`. Leave
`h` out of one of them if that is not what you want.

### ignore_dirs

Folders roomia never reads: build output, caches, vendored dependencies.

```toml
ignore_dirs = ["__pycache__", ".venv", "*.egg-info"]
```

Each entry is one folder name, never a path: `build` is fine, `app/build` is refused. An entry
may be a glob with `*`, `?` or `[...]`, matched against the folder name only.

These names apply to the whole project, whatever language the folder holds, and they are used
both by the inventory and by the search for test commands. Pick names that are always
generated output for this toolchain. `__pycache__` is safe. A plain `build` or `out` may hide a
real source folder in some other project, so think twice before adding those.

Roomia always skips `.git`, `target`, `node_modules` and `fixtures`, and in a folder walk it
skips every hidden folder. You do not need to list those.

### entry_points

Files that mark the root of a package of this language. Each folder holding one becomes a
package of this language in the inventory (with your `module_label`), and that folder is where
`module_roots` start.

```toml
entry_points = ["pyproject.toml", "setup.py"]
```

An entry is a file name, which matches in any folder, or a relative path with `/` such as
`src/main.py`, which makes the folder above `src/` the package root. Globs are not supported
here. Paths may not start with `/` or contain `..` or `\`.

A folder gets at most one package per language. When several entry points are present in the
same folder, the first one in your list is recorded.

### module_roots

Folders, relative to the package root, where imports that are not relative are looked up.
In TypeScript, `import config from 'util'` with `baseUrl: "src"` means `src/util.ts`, so the
TypeScript file has `module_roots = ["src"]`. In Python with a src layout, `import mypkg.core`
means `src/mypkg/core.py`. Use `"."` for the package folder itself.

```toml
module_roots = ["src", "."]
```

The same path rules as `entry_points` apply: relative, with `/`, no `..`.

### import_patterns

Regexes that find the imports in a file. Each pattern must have a capture named `path`, and
that is the only name allowed. See "Regexes" and "How an import becomes an edge" below.

```toml
import_patterns = [
  '''^\s*from\s+(?<path>\.*[\w.]*)\s+import\b''',
  '''^\s*import\s+(?<path>[\w.]+)''',
]
```

Every pattern runs on every line, and every match on a line counts, so
`require('./a'); require('./b')` gives two imports. The same path on the same line is counted
once even when two patterns find it.

Patterns see one line at a time. For an import spread over several lines, match the line that
holds the path. The TypeScript file does this with a pattern for the closing line,
`} from './a'`.

Leave the field out (or empty) when the language has no imports worth following.

### doc_comments

The comment markers roomia reads as documentation: the file's doc (the first paragraph of the
comment at the top of the file) and each item's doc (the comment right above it).

```toml
doc_comments = ['""" """', "#"]
```

Each entry is either one marker, which is a line comment prefix such as `"//"`, `"#"` or
`"--"`, or two markers separated by one space, which are the opening and closing of a block
comment such as `"/** */"`, `"/* */"` or `'""" """'`. Longer markers are tried first, so with
`["//", "///"]` a line starting with `///` is read as `///`.

The file doc is read like this. A first line starting with `#!` (a shebang) is skipped, then
blank lines. If the next line starts with one of your markers, roomia collects that comment's
text until the first blank comment line, the end of the block, or the first line that is not a
comment. The lines are joined with spaces. Inside a block, a leading `*` on each line is
removed. So in TypeScript:

```ts
/**
 * Entry point of the sample package.
 * Wires the store to the helpers.
 *
 * This second paragraph is not part of the file doc.
 */
```

gives the doc `Entry point of the sample package. Wires the store to the helpers.`

An item's doc is the first non-empty line of the comment directly above it. Lines starting
with `@` (decorators and annotations) between the comment and the item are skipped. A blank
line ends the comment. For a block comment, roomia sees the lines that start with the opener
or end with the closer, and, when the opener starts with `/`, the lines that start with `*`.
A docstring placed below a definition, as Python does, is not read as the item's doc; only the
file docstring at the top is.

Use only markers that really are documentation in the language, or the first comment of
every file (a license header, for example) becomes its doc. Rust uses `//!` and `/*! */` for
that reason.

### outline_patterns

Regexes that find the definitions in a file: functions, classes, types, constants. Each
pattern must have a capture named `name`. It may also have `kind` and `vis`. No other names
are allowed.

```toml
outline_patterns = [
  '''^(?<kind>class)\s+(?<name>[A-Za-z_]\w*)''',
  '''^(?:async\s+)?(?<kind>def)\s+(?<name>[A-Za-z_]\w*)''',
]
```

For each line, the patterns are tried in your order and the first one that matches wins, so a
line gives at most one item. Put the most specific pattern first.

`name` is the item's name. A match where `name` is empty is dropped.

`kind` is the keyword that says what the item is. Roomia maps the first word it knows to a kind;
the words are compared in lowercase:

| Words | Kind shown |
|---|---|
| `fn`, `func`, `function`, `def`, `defn`, `method`, `sub`, `proc` | `Fn` |
| `class`, `struct`, `record`, `object`, `data` | `Struct` |
| `enum` | `Enum` |
| `interface`, `trait`, `protocol` | `Trait` |
| `type`, `typedef`, `typealias`, `alias` | `Type` |
| `const`, `let`, `var`, `val`, `static` | `Const` |
| `module`, `mod`, `namespace`, `package` | `Mod` |
| `macro`, `defmacro` | `Macro` |
| `union` | `Union` |
| `impl`, `extension` | `Impl` |

Anything else is `Fn`. Without a `kind` capture roomia looks for these words in the whole
match, which can pick up a word from the item's name (a function called `data-load` would read
as `Struct`). Always capture `kind` when the line has a keyword.

`vis` marks an item as public. When a pattern has a `vis` capture, only the matches where that
capture took part and is not empty go to the file's Defines list; the others stay in the
outline only. When a pattern has no `vis` capture, every match goes to Defines. The trimmed text
of `vis` is stored as the item's visibility. The TypeScript file uses `(?<vis>export\s+)?` so
that `export function add` is defined and `function helper` is outline only.

What roomia keeps for each item: the kind, the name, the visibility, a signature (the matched
line with spaces collapsed, a trailing `{` removed, at most 200 characters), the doc described
above, and a line range. The range starts at the matched line and ends on the line before the
next item, with trailing blank lines left out. The last item runs to the end of the file.

Every file gets its Defines list. The full outline, with every match, is kept only for files
longer than 900 lines. `roomia languages scan` always shows the full outline, whatever the
length.

Because a line range ends where the next item starts, match only top-level definitions when you
can. The TypeScript patterns start with `^` and no spaces for that reason, so class members are
left out. For languages where nesting matters (Python methods, Ruby methods inside a class),
allowing leading spaces is fine; the outline then lists methods too.

### test_markers

File names that tell roomia a folder has tests it can run with `test_command`.

```toml
test_markers = ["pyproject.toml", "pytest.ini"]
```

Each entry is one file or folder name, or a glob such as `*.csproj`; never a path. Two names
are read, not just found: `package.json` counts only when it has a `test` script, and
`Makefile` only when it has a `test:` target.

A marker without a `test_command` does nothing.

### test_command

The command that runs this language's tests in a folder that has one of the `test_markers`.
It is one line, and it must not be empty (leave the field out instead).

```toml
test_command = "python -m pytest"
```

This is the only field that makes roomia run something, so it has a safety rule. See
"The test_command rule" below.

## Regexes

Patterns use the Rust `regex` crate syntax. The main points:

- Named captures are written `(?<name>...)`. `(?P<name>...)` also works. Plain groups
  `(...)` and non-capturing groups `(?:...)` are fine and are ignored by roomia.
- Each pattern is matched against one line at a time, without its line ending. `^` is the
  start of the line and `$` its end.
- There are no lookahead, lookbehind or backreferences. Write the pattern so that it does not
  need them; if you cannot, match a little too much and accept it.
- `\w`, `\d` and `\s` understand Unicode. `(?i)` at the start makes the pattern ignore case,
  useful for languages such as SQL or Fortran.
- The engine runs in linear time, so a pattern cannot hang roomia. A pattern that compiles to
  more than 1 MiB is refused.

Write patterns in TOML literal strings, `'...'` or `'''...'''`, so backslashes stay as they
are. In a basic string, `"..."`, every backslash must be doubled (`"\\s+"`), which is easy to
get wrong. Use `'''...'''` when the pattern itself contains a `'`, as import patterns with
quotes do. Keep each pattern on one line.

Capture names, all together:

| Field | Required | Allowed |
|---|---|---|
| `import_patterns` | `path` | `path` |
| `outline_patterns` | `name` | `name`, `kind`, `vis` |

Lines longer than 2,000 characters (minified code) are not scanned. Files larger than 1 MiB
are listed with their line count but not scanned.

## How an import becomes an edge

Every `path` your import patterns find is listed in the file's imports. When it leads to a file
in the project, roomia also records an edge from the importing file to that file, which the
vault uses to link notes. Imports that lead nowhere (a package from the registry, a standard
library module) stay listed with no target.

Roomia turns a path into a file like this:

1. A path that is `.` or `..`, or starts with `./` or `../`, is relative to the importing
   file's folder.
2. A path starting with `/` is relative to the project root.
3. A path starting with dots and no slash is a Python-style relative import: one dot is the
   importing file's folder, each extra dot is one folder up, and the dots after that are
   folder separators. So `..c` in `pkg/a/m.py` is `pkg/c`.
4. Any other path is looked up in this order: under each `module_roots` folder of the package
   that holds the importing file (the deepest folder with one of this language's
   `entry_points`, or the project root when there is none); with no `module_roots`, in the
   package folder itself; then under each `module_roots` folder from the project root; then in
   the importing file's own folder. A path with no `/` that contains `.` or `::` is also tried
   with those turned into `/`, so `com.example.Foo` is tried as `com/example/Foo`.

For each candidate, roomia takes the first of these that is a file in the project:

- the candidate itself (`util.h`, `styles.css`);
- the candidate plus `.EXT` for each of your `extensions`, in order (`./util` to `./util.ts`);
- the candidate with its extension swapped for each of yours (`./x.js` to `./x.ts`);
- `index.EXT`, `__init__.EXT` or `mod.EXT` inside the candidate as a folder (`./models` to
  `./models/index.ts`).

An import of the file itself is never an edge.

## Files with no language file

A file whose extension no language file claims still appears in the inventory with its line
count and its label from the list in "Where language files live". If it is code (anything but
`toml`, `markdown`, `json`, `yaml`, `text`, `html` and `css`), roomia also tries two generic
patterns on it: C-style `#include "x"` and `#include <x>`, and a line starting with `import`,
`from`, `use`, `require_relative`, `require`, `include`, `source` or `load` followed by a path.
It resolves what they find with the rules above, using the file's own extension, and keeps only
the imports that lead to a project file. No doc and no outline are read. A language file does
much better, which is why it is worth writing one.

## Rust

Rust is read with a real parser (`syn`), so `rust.toml` has empty `import_patterns` and
`outline_patterns`. Its `doc_comments`, `extensions`, `ignore_dirs`, `entry_points` and test
fields are used like any other file's. A room or user `rust.toml` can change those fields; the
parser is still used for files with the `rust` id.

## The test_command rule

A language file can come from anywhere: you wrote it, a teammate committed it to
`.roomia/languages/`, or you downloaded it. Its `test_command` would run in your checkouts with
your permissions, so roomia never runs one it has not been told to trust.

- A `test_command` from a built-in file is trusted.
- A user or room file that replaces a built-in one and keeps exactly the built-in command is
  trusted too.
- Any other `test_command` is a proposal. Roomia shows it and never runs it until the room
  approves that exact text once.

To approve, run this yourself in a terminal inside the room:

```sh
roomia languages approve nim
```

Roomia shows the command and the file it came from, and asks. Agents cannot approve (the
command refuses when it runs inside a roomia call or without a terminal). Your answer is
recorded in the room's `room.toml`:

```toml
[languages.approved]
nim = "nimble test"
```

The approval is for that room and that exact text. If the file's command changes later, even
by one character, it is a proposal again and needs a new approval. Delete the line from
`room.toml` to withdraw an approval.

Approving does not change the check by itself. The check runs the commands in the `[tests]`
table of `room.toml`. `roomia tests detect` prints the table roomia would use, with unapproved
proposals as comments, and `roomia tests detect --write` adds the detected commands to
`room.toml` and records the proposals under `[languages.proposed]`.

How detection picks a command: roomia looks at the project root and at folders up to two levels
below it, skipping hidden folders, `target`, `node_modules` and every `ignore_dirs` entry. In
each folder it tries the language files in gate order (built-in `rust`, then `typescript`, then
every other id alphabetically). The first language with a `test_command` and a marker present
in that folder whose command is trusted or approved gives the folder its command. A proposal
does not stop the search, so a later language or one of roomia's fallbacks (`pyproject.toml`
gives `python -m pytest`, `go.mod` gives `go test ./...`, a `Makefile` with a `test` target
gives `make test`) may still apply. A `Cargo.toml` with a `[workspace]` table turns
`cargo test` into `cargo test --workspace`.

## Checking your file

Run `roomia languages` after every change. It lists each language with where it came from,
the extensions it claims, how many import, outline and doc comment patterns it has, and its
test command with its trust. Any file that was skipped is listed with the file, the line, what
is wrong and what roomia did instead. For example:

```
1 language file was skipped:
  .roomia/languages/nim.toml line 4: unknown field `extension`, expected one of `name`, ... Roomia skipped this file; no nim language is loaded.
```

A skipped file never stops roomia. If it replaced a language, the earlier one stays in use and
the message says so ("kept the built-in typescript spec").

To try a file before putting it in a room, make a folder with a `languages/` folder inside, put
your file there, and point `--room` at the folder. It does not need to be a full room:

```sh
mkdir -p /work/try/languages
cp python.toml /work/try/languages/
roomia --room /work/try languages
roomia --room /work/try languages scan /work/project/app/main.py /work/project/app/util.py
```

`roomia languages scan FILE...` shows what roomia reads from each file: its `lang`, its doc, its
full outline (each item with its line range, kind, name, whether it goes to Defines, and its
doc) and its imports with their line numbers. Scan a few real files of different shapes: one
with a file doc, one with many imports, one with nested definitions, one with a multi-line
import. Check that:

- the doc is the first paragraph you expect and not a license header;
- every top-level definition is in the outline, with the right kind and the right end line;
- public items say `defines` and private ones say `outline only`, if you used `vis`;
- every import line in the file appears once, with the path only (no quotes, no `;`).

`scan` does not resolve imports to files; to see edges, run `roomia vault inventory` in a room
and read `vault-inventory.json` (`edges` and each file's `imports`).

## Adding a language to roomia itself

To ship a language file with roomia rather than keep it in your config:

1. Put the file in `crates/roomia-core/src/languages/builtin/ID.toml`, with a comment at the top
   saying what it covers and anything left out on purpose.
2. Add `("ID", include_str!("languages/builtin/ID.toml"))` to `BUILT_IN` in
   `crates/roomia-core/src/languages.rs`. The order of that list is the gate order. Update the
   list of ids in the test `every_built_in_file_is_listed_and_valid`, which also fails when a
   file in `builtin/` is missing from `BUILT_IN`, when a built-in file does not load, or when
   two built-in files claim the same extension.
3. Add a small sample project under `crates/roomia-core/src/languages/fixtures/ID-repo/`: a
   handful of files that use relative imports, a package import, a multi-line import if the
   language has them, a file doc, a documented public item and a private item. Use neutral
   text only: no real names, and paths such as `/work/project`, never a home folder. The
   inventory skips every `fixtures` folder, so the sample does not leak into roomia's own vault.
4. Add a test in `crates/roomia-core/src/vault/inventory.rs` next to
   `typescript_repo_is_read_through_its_spec`: collect the sample with
   `LanguageSet::built_in()` and assert the `lang`, the doc, the Defines with their kinds and
   line ranges, the edges, and one import that stays unresolved.
5. Run `cargo test -p roomia-core languages` and `cargo test -p roomia-core inventory`.

A built-in `test_command` is trusted in every room, so only add one that is the standard way
to run that language's tests and that does nothing else.

## Checklist

- The file name is the id: lowercase, and the same as roomia's existing label when there is one.
- `name` and `extensions` are set; extensions have no dot and are lowercase.
- No extension is claimed by another language unless you mean to take it over.
- `ignore_dirs` holds only folder names that are always generated output.
- `entry_points` are file names or relative paths, without globs.
- `module_roots` are relative to the package folder; `"."` is the folder itself.
- Every import pattern has `(?<path>...)` and nothing else named; every outline pattern has
  `(?<name>...)` and at most `kind` and `vis` besides.
- Patterns are in `'''...'''` strings, one line each, and start with `^` when they should only
  match at the start of a line.
- Outline patterns capture `kind`, list the most specific first, and use `vis` if the language
  marks public items.
- `doc_comments` holds only markers that mean documentation.
- `test_command`, if any, is one line, and you know it will wait for approval unless it is the
  built-in one.
- `roomia languages` lists the language and no skipped file.
- `roomia languages scan` on several real files shows the doc, outline and imports you expect.

# Translating the roomia app

The roomia desktop app keeps its interface texts in flat TOML files under
`crates/roomia-i18n/lang/`. Adding a language takes one new file and one line of code. You do
not need to know Rust.

## What can be translated

Buttons, headings, tooltips, status lines and dialog texts in `roomia-app` live in the
translation catalog. Agent replies, command output, file paths and CLI help stay as they are.
See `crates/roomia-i18n/lang/pt-BR.toml` for a working example.

## Adding a language

1. Copy `crates/roomia-i18n/lang/en.toml` to `crates/roomia-i18n/lang/<code>.toml`, where
   `<code>` is a language tag such as `es`, `fr` or `pt-BR`.
2. Open your new file and translate only the text on the right of each `=`. Never change the
   key on the left.
3. Keep every `{placeholder}` (such as `{count}`, `{error}` or `{room}`) spelled the same way;
   you may move it to wherever it fits your language's word order.
4. Leave out any line you are not ready to translate. Missing keys are allowed and fall back to
   English automatically. Do not leave an empty string (`""`).
5. Register the file with one line in `LANGUAGES` inside `crates/roomia-i18n/src/lib.rs`:

```rust
const LANGUAGES: &[(&str, &str)] = &[
    ("pt-BR", include_str!("../lang/pt-BR.toml")),
    ("es", include_str!("../lang/es.toml")),
];
```

## Checking and trying your translation

Run the catalog check:

```sh
cargo test -p roomia-i18n
```

What its messages mean:

- `<code>.toml is invalid TOML`: a syntax error, usually an unescaped quote (`\"`) or missing
  closing quote.
- `key does not exist in en.toml`: the key on the left has a typo or was removed from the app.
- `translation is empty`: the text on the right is blank; either translate it or delete the line.
- `placeholders differ`: a `{placeholder}` was renamed, dropped or added compared to English.
- `<code>.toml: N of M keys missing`: informational only — missing keys do not fail the check.

To try it in the app, start `roomia-app`, open **Settings -> General**, and pick your code under
**Language**. The window redraws right away.

When everything looks right, open a pull request with the language name in the title (for
example, `Add Spanish (es) translation`).

## Updating a translation

When the app gains new texts, `crates/roomia-i18n/lang/en.toml` is updated with them. Compare
your `lang/<code>.toml` against `en.toml`, add any new keys you want to translate, remove keys
that `cargo test -p roomia-i18n` reports as no longer in `en.toml`, and re-run the check.

## For developers

Wrap user-facing text in `roomia_i18n::t("section.key", "English text")` with a short, stable
dotted key. When a sentence includes dynamic values, use a template with named `{placeholders}`
(for example, `t("jobs.count_many", "{count} jobs").replace("{count}", &n.to_string())`) rather
than concatenating fragments, so translators can reorder words naturally.

After adding, changing or removing `t(...)` calls, regenerate `en.toml` and verify:

```sh
ROOMIA_UPDATE_LANG=1 cargo test -p roomia-i18n --test catalog
cargo test -p roomia-i18n
```

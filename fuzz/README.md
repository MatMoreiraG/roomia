# Plugin parser fuzzing

One target per parser that reads what a plugin, its package, a server or a changed file holds:

| Target | Reads |
|---|---|
| `manifest` | `manifest.toml` |
| `frame` | what the runtime process and the broker send each other |
| `archive` | a package, as tar or gzip-compressed tar |
| `response` | the answer of a server to `net.fetch` |
| `log` | the activity log, its head and the anchors |

Not here, with the reason: the signed index and revocation list are parsed only after their
signature holds; `grants.toml`, the settings and the network quota are the user's own files; the
pin in a package is at most 1 KiB of TOML, read by the parser `manifest` covers; the component is
read by `wasmparser` and `wasmtime`, which their own project fuzzes, inside the sandbox.

Install `cargo-fuzz` and the nightly toolchain, then run from the repository root:

```sh
cargo install cargo-fuzz
rustup toolchain install nightly
cargo +nightly fuzz run manifest
```

Seed inputs live in `fuzz/corpus/TARGET/`. LibFuzzer writes new inputs there and crashes to
`fuzz/artifacts/TARGET/`. A crash can be a security problem: do not commit it or put it in an
issue.

The review gate in `docs/plugin-design.md` asks for at least 8 CPU hours per target without an
open crash. The `fuzz` workflow, started by hand, does that on GitHub's runners (4 cores for 2
hours and 15 minutes each) and prints the CPU hours and commit for the review record. The log of
a public repository is public, so on a crash it says only that the run stopped early. Give the
workflow a certificate to get the input, encrypted, as an artifact:

```sh
openssl req -x509 -newkey rsa:3072 -nodes -subj /CN=fuzz -keyout fuzz.key -out fuzz.pem
base64 -w0 fuzz.pem                               # the workflow's certificate input
openssl cms -decrypt -inform DER -in crash.cms -inkey fuzz.key | tar -x
```

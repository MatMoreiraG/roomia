# Plugin parser fuzzing

Install Cargo Fuzz with `cargo install cargo-fuzz` and install the nightly Rust
toolchain with `rustup toolchain install nightly`. Run from the repository root.

```sh
cargo +nightly fuzz run manifest
cargo +nightly fuzz run frame
cargo +nightly fuzz run archive
```

Seed inputs live in `fuzz/corpus/manifest/`, `fuzz/corpus/frame/`, and
`fuzz/corpus/archive/`. The frame corpus covers both wire directions, and the
archive corpus contains both raw tar and gzip-compressed tar. LibFuzzer writes
new inputs to the target's corpus directory and crash artifacts to
`fuzz/artifacts/<target>/` by default.

The step 0 review gate in `docs/plugin-design.md` requires at least eight CPU
hours per target without an open crash.

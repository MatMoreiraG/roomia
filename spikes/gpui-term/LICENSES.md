# Dependency licenses (spikes/gpui-term, x86_64 Linux)

roomia is GPL-3.0-only. Checked with cargo-deny 0.22 and `deny.toml`:

```
cargo deny --manifest-path spikes/gpui-term/Cargo.toml --config spikes/gpui-term/deny.toml check licenses
```

Result: every dependency passes the allow list. The one error is the spike crate itself, which has no
`license` field; add `license = "GPL-3.0-only"`. The check reads declared licenses and license files;
it is not a legal review.

`zed-scap` is in the lock metadata but `cargo tree` does not list it in the Linux build. `oo7` comes in
through `gpui_linux`; whether a feature can drop it was not checked.

## Counts

| License | Crates |
|---|---|
| MIT OR Apache-2.0 | 216 |
| MIT | 106 |
| Apache-2.0 OR MIT | 52 |
| Unicode-3.0 | 22 |
| MIT/Apache-2.0 | 17 |
| Apache-2.0 | 17 |
| BSD-3-Clause | 8 |
| MIT OR Apache-2.0 OR Zlib | 7 |
| Unlicense OR MIT | 5 |
| BSD-2-Clause | 4 |
| Zlib OR Apache-2.0 OR MIT | 3 |
| Zlib | 3 |
| Apache-2.0/MIT | 3 |
| Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | 3 |
| Unlicense/MIT | 2 |
| MIT OR Zlib OR Apache-2.0 | 2 |
| BSD-3-Clause OR Apache-2.0 | 2 |
| BSD-2-Clause OR Apache-2.0 OR MIT | 2 |
| Apache-2.0 OR MIT OR Zlib | 2 |
| not declared | 1 |
| MPL-2.0 | 1 |
| MIT / Apache-2.0 | 1 |
| ISC | 1 |
| CC0-1.0 OR Apache-2.0 | 1 |
| CC0-1.0 | 1 |
| BSD-2-Clause OR Apache-2.0 | 1 |
| Apache-2.0 OR GPL-2.0-only | 1 |
| Apache-2.0 OR BSL-1.0 | 1 |
| 0BSD OR MIT OR Apache-2.0 | 1 |
| (MIT OR Apache-2.0) AND Unicode-3.0 | 1 |
| (Apache-2.0 OR MIT) AND BSD-3-Clause | 1 |

## Not plain MIT, Apache-2.0 or BSD

| Crate | Version | License |
|---|---|---|
| adler2 | 2.0.1 | 0BSD OR MIT OR Apache-2.0 |
| aho-corasick | 1.1.5 | Unlicense OR MIT |
| bytemuck | 1.25.2 | Zlib OR Apache-2.0 OR MIT |
| bytemuck_derive | 1.12.1 | Zlib OR Apache-2.0 OR MIT |
| byteorder | 1.5.0 | Unlicense OR MIT |
| byteorder-lite | 0.1.0 | Unlicense OR MIT |
| cursor-icon | 1.2.0 | MIT OR Apache-2.0 OR Zlib |
| foldhash | 0.2.0 | Zlib |
| glow | 0.18.0 | MIT OR Apache-2.0 OR Zlib |
| gpui-term | 0.1.0 | not declared |
| icu_collections | 2.4.0 | Unicode-3.0 |
| icu_locale_core | 2.4.0 | Unicode-3.0 |
| icu_locale_fallback | 2.4.0 | Unicode-3.0 |
| icu_locale_fallback_data | 2.4.0 | Unicode-3.0 |
| icu_normalizer | 2.4.0 | Unicode-3.0 |
| icu_normalizer_data | 2.4.0 | Unicode-3.0 |
| icu_properties | 2.4.0 | Unicode-3.0 |
| icu_properties_data | 2.4.0 | Unicode-3.0 |
| icu_provider | 2.4.0 | Unicode-3.0 |
| icu_segmenter | 2.4.0 | Unicode-3.0 |
| icu_segmenter_data | 2.4.0 | Unicode-3.0 |
| imgref | 1.12.3 | CC0-1.0 OR Apache-2.0 |
| libloading | 0.8.9 | ISC |
| litemap | 0.8.3 | Unicode-3.0 |
| macro_rules_attribute | 0.2.3 | Apache-2.0 OR MIT OR Zlib |
| macro_rules_attribute-proc_macro | 0.2.3 | Apache-2.0 OR MIT OR Zlib |
| memchr | 2.8.3 | Unlicense OR MIT |
| miniz_oxide | 0.8.9 | MIT OR Zlib OR Apache-2.0 |
| miniz_oxide | 0.9.1 | MIT OR Zlib OR Apache-2.0 |
| option-ext | 0.2.0 | MPL-2.0 |
| potential_utf | 0.1.6 | Unicode-3.0 |
| raw-window-handle | 0.6.2 | MIT OR Apache-2.0 OR Zlib |
| ryu | 1.0.23 | Apache-2.0 OR BSL-1.0 |
| same-file | 1.0.6 | Unlicense/MIT |
| self_cell | 1.3.0 | Apache-2.0 OR GPL-2.0-only |
| slotmap | 1.1.1 | Zlib |
| termcolor | 1.4.1 | Unlicense OR MIT |
| tiny-keccak | 2.0.2 | CC0-1.0 |
| tinystr | 0.8.5 | Unicode-3.0 |
| tinyvec | 1.13.3 | Zlib OR Apache-2.0 OR MIT |
| unicode-ident | 1.0.27 | (MIT OR Apache-2.0) AND Unicode-3.0 |
| walkdir | 2.5.1 | Unlicense/MIT |
| writeable | 0.6.4 | Unicode-3.0 |
| xkeysym | 0.2.1 | MIT OR Apache-2.0 OR Zlib |
| yoke | 0.8.4 | Unicode-3.0 |
| yoke-derive | 0.8.4 | Unicode-3.0 |
| zerofrom | 0.1.8 | Unicode-3.0 |
| zerofrom-derive | 0.1.8 | Unicode-3.0 |
| zerotrie | 0.2.5 | Unicode-3.0 |
| zerovec | 0.11.9 | Unicode-3.0 |
| zerovec-derive | 0.11.7 | Unicode-3.0 |
| zlib-rs | 0.6.9 | Zlib |
| zune-core | 0.5.4 | MIT OR Apache-2.0 OR Zlib |
| zune-inflate | 0.2.54 | MIT OR Apache-2.0 OR Zlib |
| zune-jpeg | 0.5.15 | MIT OR Apache-2.0 OR Zlib |

## Crates from git

| Crate | Version | License |
|---|---|---|
| derive_refineable | 0.1.0 | Apache-2.0 |
| gpui | 0.2.2 | Apache-2.0 |
| gpui_linux | 0.1.0 | Apache-2.0 |
| gpui_macros | 0.1.0 | Apache-2.0 |
| gpui_platform | 0.1.0 | Apache-2.0 |
| gpui_shared_string | 0.1.0 | Apache-2.0 |
| gpui_util | 0.1.0 | Apache-2.0 |
| gpui_wgpu | 0.1.0 | Apache-2.0 |
| http_client | 0.1.0 | Apache-2.0 |
| naga | 30.0.0 | MIT OR Apache-2.0 |
| naga-types | 30.0.0 | MIT OR Apache-2.0 |
| oo7 | 0.6.0 | MIT |
| refineable | 0.1.0 | Apache-2.0 |
| scheduler | 0.1.0 | Apache-2.0 |
| sum_tree | 0.1.0 | Apache-2.0 |
| wgpu | 30.0.0 | MIT OR Apache-2.0 |
| wgpu-core | 30.0.0 | MIT OR Apache-2.0 |
| wgpu-core-deps-linux-android-bsd | 30.0.0 | MIT OR Apache-2.0 |
| wgpu-hal | 30.0.0 | MIT OR Apache-2.0 |
| wgpu-naga-bridge | 30.0.0 | MIT OR Apache-2.0 |
| wgpu-sync | 30.0.0 | MIT OR Apache-2.0 |
| wgpu-types | 30.0.0 | MIT OR Apache-2.0 |
| xim-ctext | 0.3.0 | MIT |
| xim-parser | 0.2.1 | MIT |
| zed-font-kit | 0.14.1-zed | MIT OR Apache-2.0 |
| zed-scap | 0.0.8-zed | MIT |
| zed-xim | 0.4.0-zed | MIT |

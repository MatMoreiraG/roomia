#![no_main]

use std::path::Path;

use libfuzzer_sys::fuzz_target;
use roomia_plugin::manifest::Manifest;

fuzz_target!(|bytes: &[u8]| {
    let _ = Manifest::parse_bytes(Path::new("manifest.toml"), bytes);
});

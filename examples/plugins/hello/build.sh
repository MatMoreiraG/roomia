#!/bin/sh
set -eu

cd "$(dirname "$0")"
wasm_tools=${WASM_TOOLS:-"$HOME/.local/bin/wasm-tools"}
target_dir=${CARGO_TARGET_DIR:-"$PWD/target"}
output_dir="$target_dir/wasm32-unknown-unknown/release"

cargo build --locked --release --target wasm32-unknown-unknown --target-dir "$target_dir"
"$wasm_tools" component new "$output_dir/roomia_plugin_hello.wasm" -o "$output_dir/plugin.wasm"
"$wasm_tools" component wit "$output_dir/plugin.wasm"

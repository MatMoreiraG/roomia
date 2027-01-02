# What the build service compiles plugins in. Every input is pinned by its SHA-256, so two machines
# get the same tools. A new Rust version is a new file like this one.
FROM rust:1.93.0-slim-bookworm@sha256:776861219cd851131c1cec3bbd7cbeb16b99a794048097eb69ad9682a8ed0d57
ADD --checksum=sha256:06b0afb67b970be83152b3c342ce881f4b68bea619eb6ab95fd504e92210891f https://static.rust-lang.org/dist/rust-std-1.93.0-wasm32-unknown-unknown.tar.gz /tmp/std.tar.gz
ADD --checksum=sha256:cd8f0476b2cf39b5ea938b1617cfd26b288323049ba623db111b49da718fd4a1 https://github.com/bytecodealliance/wasm-tools/releases/download/v1.264.0/wasm-tools-1.264.0-x86_64-linux.tar.gz /tmp/wasm-tools.tar.gz
COPY relay.rs /tmp/
RUN cd /tmp \
    && rustc -O --edition=2024 -o /usr/local/bin/relay relay.rs \
    && tar xzf std.tar.gz && rust-std-*/install.sh --prefix="$(rustc --print sysroot)" --disable-ldconfig \
    && tar xzf wasm-tools.tar.gz && install wasm-tools-*/wasm-tools /usr/local/bin \
    && rm -r /tmp/*

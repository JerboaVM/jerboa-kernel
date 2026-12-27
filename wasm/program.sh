#!/bin/sh
# Builds a Rust program as native WebAssembly for the wasm kernel, with the
# flags that measured best on V8 (see wasm/README.md):
#   wasm/program.sh PATH/Cargo.toml [cargo arguments]
set -eu
manifest=$1; shift
features=+simd128,+bulk-memory,+tail-call,+sign-ext,+nontrapping-fptoint,+multivalue,+extended-const
RUSTFLAGS="-Ctarget-feature=$features -Cllvm-args=-force-vector-interleave=4 -Cllvm-args=-unroll-runtime -Cllvm-args=-unroll-count=4 ${RUSTFLAGS:-}" \
    cargo build --release --target wasm32-wasip1 --manifest-path "$manifest" "$@"

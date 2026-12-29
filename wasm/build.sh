#!/bin/sh
# Builds the kernel as a wasm64 module (experimental), linked with the
# emulator wasm/kwemu.sh builds, or with the object KWEMU names.
#
#   wasm/build.sh           target/wasm64-unknown-unknown/release/jkernel.wasm
#   wasm/build.sh clippy    clippy instead, any warning an error
set -eu
cd "$(dirname "$0")/.."
# wasm64 has no prebuilt core library: a nightly builds it. Pinned, as the
# other targets' toolchain is in rust-toolchain.toml.
: "${TOOLCHAIN:=nightly-2026-12-01}"
if ! cargo "+$TOOLCHAIN" clippy --version >/dev/null 2>&1; then
    rustup toolchain install "$TOOLCHAIN" --profile minimal -c rust-src -c clippy
fi
std="-Zbuild-std=core,alloc -Zbuild-std-features=compiler-builtins-mem --target wasm64-unknown-unknown"
if [ "${1:-}" = clippy ]; then
    # What the nightly deprecates before the pinned toolchain has what
    # replaces it is not this kernel's to change.
    exec cargo "+$TOOLCHAIN" clippy --locked $std -p jk-core -p jk-hal -p jk-kernel -p jk-image -- -D warnings -A deprecated
fi
if [ -z "${KWEMU:-}" ]; then
    KWEMU=$PWD/wasm/work/kwemu.o
    wasm/kwemu.sh
fi
[ -f "$KWEMU" ] || { echo "no emulator object at $KWEMU" >&2; exit 1; }
link=""
for arg in --no-entry --export=jk_wasm_boot --export=jk_hal_thread_entry \
    --export=__stack_pointer --export=__heap_base --export-table --growable-table \
    -zstack-size=1048576 "$KWEMU"; do
    link="$link -C link-arg=$arg"
done
# Cargo does not see that a link argument's file changed: link again if the
# object is not the one the last kernel was linked with.
wasm=target/wasm64-unknown-unknown/release/jkernel.wasm
sum=$(cksum <"$KWEMU")
if [ "$(cat "$wasm.kwemu" 2>/dev/null)" != "$sum" ]; then touch crates/image/src/main.rs; fi
RUSTFLAGS="$link" cargo "+$TOOLCHAIN" build --locked --release $std -p jk-image
echo "$sum" >"$wasm.kwemu"

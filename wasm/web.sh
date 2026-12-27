#!/bin/sh
# Puts what the page needs in wasm/web/dist: the kernel without its debug
# sections and the test programs. Serve wasm/ with any static server and
# open web/index.html.
set -eu
cd "$(dirname "$0")/.."
: "${STRIP:=$(command -v llvm-strip || echo /opt/homebrew/opt/llvm/bin/llvm-strip)}"
dist=wasm/web/dist
mkdir -p "$dist"
"$STRIP" -o "$dist/jkernel.wasm" target/wasm64-unknown-unknown/release/jkernel.wasm
bin=user/target/aarch64-unknown-linux-musl
for p in hello-std threads signals events conform forks shmem net usock; do
    [ -f "$bin/debug/$p" ] && cp "$bin/debug/$p" "$dist/$p"
done
[ -f "$bin/release/bench" ] && cp "$bin/release/bench" "$dist/bench"
ls -l "$dist"

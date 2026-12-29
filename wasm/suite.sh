#!/bin/sh
# What the suite (`cargo xtask test --vmm wasm`) does not have, because it
# is only of the wasm kernel: floating point against the hardware's bits,
# and native WebAssembly programs through every way one can end.
set -eu
cd "$(dirname "$0")/.."
target=aarch64-unknown-linux-musl
(cd user && cargo build --locked --release --target $target -p fpcheck)
wasm/program.sh user/wasi/Cargo.toml --locked
out=${TMPDIR:-/tmp}/jk-wasm-suite
mkdir -p "$out"
pass=0; fail=0
t() { # name program expected-exit args...
    name=$1; prog=$2; want=$3; shift 3
    got=0
    node wasm/run.mjs "$prog" -- -- "$(basename "$prog")" "$@" >"$out/$name.log" 2>&1 || got=$?
    if [ "$got" = "$want" ]; then pass=$((pass+1)); echo "ok    $name"
    else fail=$((fail+1)); echo "FAIL  $name: exit $got, wanted $want"; sed 's/^/    | /' "$out/$name.log"; fi
}
t fp-bit-exact user/target/$target/release/fpcheck 0
wasi=user/target/wasm32-wasip1/release/wasi.wasm
t wasi-exit $wasi 42 exit
t wasi-panic $wasi 132 panic
t wasi-bounds $wasi 139 bounds
t wasi-stack $wasi 139 stack
t wasi-kill $wasi 143 kill
t wasi-grow $wasi 0 grow
echo "$pass passed, $fail failed"
[ $fail = 0 ]

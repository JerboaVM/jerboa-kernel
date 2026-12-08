#!/usr/bin/env bash
# Miri over jk-core: the formats and algorithms run under an interpreter
# that reports undefined behaviour, out-of-bounds accesses and leaks.
# jk-core has no `unsafe` of its own; this checks what it builds on
# (alloc, core) the way it uses them, and keeps it so.
#
# The randomized soaks are cut to a few seeds: under Miri a test runs
# a few hundred times slower. The tests that still take minutes (the
# exhaustive crash, model and corruption sweeps) are ignored under Miri
# with `cfg_attr(miri, ignore)`: the native run covers them.
set -euo pipefail
nightly=nightly-2026-12-01
cd "$(dirname "$0")/../.."
rustup toolchain install --profile minimal --component miri,rust-src "$nightly" >/dev/null
cargo +"$nightly" miri setup
BURROW_SOAK=2 cargo +"$nightly" miri test --locked -p jk-core --lib

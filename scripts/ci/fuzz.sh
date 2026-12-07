#!/usr/bin/env bash
# Runs every fuzz target for SECONDS from its corpus and seeds. A crash
# fails the run and is kept under fuzz/artifacts/TARGET.
#
#   scripts/ci/fuzz.sh SECONDS [TARGET...]
set -euo pipefail
seconds=$1
shift
nightly=nightly-2026-12-01
cd "$(dirname "$0")/../../fuzz"
rustup toolchain install --profile minimal "$nightly" >/dev/null
command -v cargo-fuzz >/dev/null || cargo install --locked cargo-fuzz@0.13.2
targets=("$@")
[ ${#targets[@]} -gt 0 ] || mapfile -t targets < <(cargo +"$nightly" fuzz list)
cargo +"$nightly" fuzz build -O
for t in "${targets[@]}"; do
    dirs=()
    mkdir -p "corpus/$t"
    dirs+=("corpus/$t")
    [ -d "seeds/$t" ] && dirs+=("seeds/$t")
    echo "::group::$t, $seconds s"
    cargo +"$nightly" fuzz run -O "$t" "${dirs[@]}" -- -max_total_time="$seconds" -print_final_stats=1
    echo "::endgroup::"
done
echo "fuzz: ${#targets[@]} targets, $seconds s each, no crash"

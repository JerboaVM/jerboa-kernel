#!/usr/bin/env bash
# The kernel, its tools and its test programs have no third-party
# dependencies (README): every package of their lock files is a path in
# this repository. The fuzz targets are the exception, with libFuzzer.
# The lock files must also be up to date.
set -euo pipefail
cd "$(dirname "$0")/../.."
bad=0
for lock in Cargo.lock user/Cargo.lock; do
    if grep -q '^source = ' "$lock"; then
        echo "$lock: third-party packages:"
        grep -B2 '^source = ' "$lock" | grep '^name' | sed 's/^/  /'
        bad=1
    fi
done
cargo metadata --locked --format-version 1 >/dev/null
(cd user && cargo metadata --locked --format-version 1 >/dev/null)
[ $bad = 0 ] && echo "dependencies: none outside the repository; lock files up to date"
exit $bad

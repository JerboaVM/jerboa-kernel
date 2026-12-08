#!/usr/bin/env bash
# Runs a command inside the CI's Linux image, with the repository at /src
# and the machine's KVM device when it has one.
#
#   scripts/ci/container.sh cargo xtask test --strict
#
# The image is Debian trixie, pinned by digest: its QEMU (10) has every
# device the suite tests, which Ubuntu 24.04's (8.2) does not. The cargo
# and rustup homes live in $JK_CI_CACHE (default ~/.cache/jk-ci) so that
# a CI cache can keep them between runs.
set -euo pipefail

image=debian:trixie-20261123@sha256:3cda3ca472ce45507a5109c6a3907093e24d9ae67d55954c9a07a45665dafba2
root=$(cd "$(dirname "$0")/../.." && pwd)
cache=${JK_CI_CACHE:-$HOME/.cache/jk-ci}
mkdir -p "$cache"

args=(--rm --init -v "$root:/src" -v "$cache:/cache" -w /src
      -e CARGO_HOME=/cache/cargo -e RUSTUP_HOME=/cache/rustup
      -e CARGO_TERM_COLOR=always -e JK_FIRECRACKER -e JK_SPARK -e JK_CONSOLE -e JK_GIC)
if [ -e /dev/kvm ]; then
    args+=(--device /dev/kvm)
    echo "container: with KVM"
else
    echo "container: no /dev/kvm here, guests of this architecture are emulated"
fi
[ -t 0 ] && args+=(-it)
exec docker run "${args[@]}" "$image" /src/scripts/ci/in-container.sh "$@"

#!/usr/bin/env bash
# The inside of scripts/ci/container.sh: the packages the suite needs,
# the pinned Rust toolchain, then the command.
set -euo pipefail

export DEBIAN_FRONTEND=noninteractive
host=$(uname -m)
packages=(ca-certificates curl git build-essential golang-go
          qemu-system-x86 qemu-system-arm qemu-utils)
case $host in
x86_64) packages+=(gcc-aarch64-linux-gnu libc6-dev-arm64-cross) ;;
aarch64) packages+=(gcc-x86-64-linux-gnu libc6-dev-amd64-cross) ;;
esac
apt-get update -qq
apt-get install -y -qq --no-install-recommends "${packages[@]}" >/dev/null

export PATH=$CARGO_HOME/bin:$PATH
if ! command -v rustup >/dev/null; then
    curl -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal --default-toolchain none
fi
# rust-toolchain.toml names the version, its components and targets.
rustup show active-toolchain >/dev/null 2>&1 || rustup toolchain install
git config --global --add safe.directory /src

qemu-system-x86_64 --version | head -1
exec "$@"

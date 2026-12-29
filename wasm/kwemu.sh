#!/usr/bin/env bash
# Builds the emulator the wasm kernel is linked with: kwemu, from the
# unkernel project, unmodified, at the commit wasm/kwemu.version names.
#
#   wasm/kwemu.sh           fetch that commit and build it, if not done yet
#   wasm/kwemu.sh update    write the newest commit into wasm/kwemu.version
#                           and build it: run the tests before committing it
#
# kwemu is GPL-2.0-or-later and no part of this repository: the sources
# and the object stay in wasm/work, which git ignores.
set -euo pipefail
cd "$(dirname "$0")"
repo=https://github.com/pithings/unkernel.git
if [ "${1:-}" = update ]; then
    git ls-remote "$repo" refs/heads/main | cut -f1 >kwemu.version
fi
commit=$(cat kwemu.version)
echo "kwemu: unkernel $commit"
[ "$(cat work/kwemu.commit 2>/dev/null)" != "$commit" ] || [ ! -f work/kwemu.o ] || exit 0
src=work/unkernel
if [ ! -d "$src/.git" ]; then
    mkdir -p "$src"
    git -C "$src" init -q
fi
git -C "$src" fetch -q --depth 1 "$repo" "$commit"
git -C "$src" checkout -q --force --detach "$commit"
# The Zig it is built with: $ZIG, or the official build of this version,
# known by its digest.
zig=${ZIG:-}
if [ -z "$zig" ]; then
    version=0.16.0
    case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) name=x86_64-linux sum=70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00 ;;
    Linux-aarch64) name=aarch64-linux sum=ea4b09bfb22ec6f6c6ceac57ab63efb6b46e17ab08d21f69f3a48b38e1534f17 ;;
    Darwin-x86_64) name=x86_64-macos sum=0387557ed1877bc6a2e1802c8391953baddba76081876301c522f52977b52ba7 ;;
    Darwin-arm64) name=aarch64-macos sum=b23d70deaa879b5c2d486ed3316f7eaa53e84acf6fc9cc747de152450d401489 ;;
    *) echo "no Zig $version for this system: set ZIG" >&2; exit 1 ;;
    esac
    zig=$PWD/work/zig-$name-$version/zig
    if [ ! -x "$zig" ]; then
        curl -fsSL --retry 3 -o work/zig.tar.xz "https://ziglang.org/download/$version/zig-$name-$version.tar.xz"
        echo "$sum  work/zig.tar.xz" | shasum -a 256 -c - >/dev/null
        tar xJf work/zig.tar.xz -C work
    fi
fi
(cd "$src" && "$zig" build -Doptimize=ReleaseFast)
cp "$src/zig-out/lib/kwemu-jit.o" work/kwemu.o
echo "$commit" >work/kwemu.commit

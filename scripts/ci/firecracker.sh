#!/usr/bin/env bash
# Downloads the pinned Firecracker release into DIR/firecracker after
# checking its digest.
#
#   scripts/ci/firecracker.sh DIR
set -euo pipefail
version=v1.18.0
sha256=1ac8eec866dd5eea14efecf6323e22b23eea24054545338a5b34bc5bca6623cd
dir=$1
mkdir -p "$dir"
tgz=$dir/firecracker-$version-x86_64.tgz
curl -fsSL -o "$tgz" "https://github.com/firecracker-microvm/firecracker/releases/download/$version/firecracker-$version-x86_64.tgz"
echo "$sha256  $tgz" | sha256sum -c -
tar -xzf "$tgz" -C "$dir"
mv "$dir/release-$version-x86_64/firecracker-$version-x86_64" "$dir/firecracker"
rm -rf "$tgz" "$dir/release-$version-x86_64"
"$dir/firecracker" --version | head -1

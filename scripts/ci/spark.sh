#!/usr/bin/env bash
# Downloads the pinned Spark release into DIR/spark, the VMM Jerboa runs
# this kernel on, after checking its digest against the one pinned here
# and, with gh and GH_TOKEN, its build provenance: built by Spark's own
# release workflow.
#
#   scripts/ci/spark.sh DIR
set -euo pipefail
version=v0.2.0
repo=JerboaVM/Spark
case $(uname -s)-$(uname -m) in
Linux-x86_64)
    target=x86_64-unknown-linux-musl
    sha256=4fcfc36e563e641007aae0af405dc32f959a59b4ef44ac96047f0eb9907f8a92
    ;;
Linux-aarch64)
    target=aarch64-unknown-linux-musl
    sha256=fa3d217814e9bc24a60a481fcc79619097c374038de28f4df3d1b1e0020d70a1
    ;;
*)
    echo "spark.sh: no pinned Spark for $(uname -s) $(uname -m)" >&2
    exit 1
    ;;
esac
dir=$1
mkdir -p "$dir"
tgz=$dir/spark-$target.tar.gz
curl -fsSL --retry 3 -o "$tgz" "https://github.com/$repo/releases/download/$version/spark-$target.tar.gz"
echo "$sha256  $tgz" | sha256sum -c -
if command -v gh >/dev/null && [ -n "${GH_TOKEN:-}" ]; then
    gh attestation verify "$tgz" --owner "${repo%%/*}" \
        --signer-workflow "$repo/.github/workflows/release.yml" >/dev/null
    echo "spark.sh: provenance verified"
else
    echo "spark.sh: provenance not checked (no gh or GH_TOKEN)"
fi
tar -xzf "$tgz" -C "$dir" ./spark
rm -f "$tgz"
chmod +x "$dir/spark"
"$dir/spark" --version | head -1

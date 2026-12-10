#!/usr/bin/env bash
# The official images, as published, on this kernel, with their own tests.
#
# This is the exit check of the images phase. For each image and version
# it pulls what the registry publishes for the Rust kernel (a Burrow disk
# whose manifest names the program, its arguments and its environment),
# boots a copy of that disk and runs the image's check.sh from the
# jerboa-images repository, the way that repository's scripts/test.sh
# does:
#
#   1. boot, the image's PORTS forwarded from 127.0.0.1, until `ready`
#      (120 s at most);
#   2. `exercise`;
#   3. when image.env sets DATA: boot with a new volume there, run
#      `write_data`, wait FLUSH_WAIT seconds, cut the power, boot again on
#      the same volume and run `read_data`;
#   4. the consoles must show no crash and no missing system call. A
#      program refused a new process passes, and the PASS line says so.
#
# What test.sh does and this does not: stop the VM by asking the guest
# (here the power is cut: the harness has no stop), and run on a network
# of the daemon. The pull goes through a daemon of its own, started with
# a temporary HOME; nothing of the user's ~/.jerboa is read or written.
#
# Every VM runs on Spark, the one VMM Jerboa has, and boots the kernel of
# this checkout: `cargo xtask run --vmm spark` builds it, and the daemon
# that pulls is given the same boot image.
#
#   scripts/official.sh --images DIR --jerboa DIR [--spark PATH] [--arch A]
#                       [--work DIR] [--keep-going] NAME[:VERSION]... | all
#
# --images is a checkout of jerboa-images; --jerboa holds `jerboa` and
# `jerboad` (make build in the jerboa repository); --spark is the Spark
# executable (default $JK_SPARK, else spark on the PATH; scripts/ci/spark.sh
# installs the pinned release). `all` is every image at every version it
# lists. It prints one PASS or FAIL line per image and version, and keeps
# the consoles in the work directory.
set -euo pipefail

arch=$(uname -m)
[ "$arch" = arm64 ] && arch=aarch64
spark=${JK_SPARK:-$(command -v spark || true)}
images=
bin=
work=
keep_going=0
names=()
while [ $# -gt 0 ]; do
    case $1 in
    --arch) arch=$2; shift 2 ;;
    --spark) spark=$2; shift 2 ;;
    --images) images=$(cd "$2" && pwd); shift 2 ;;
    --jerboa) bin=$(cd "$2" && pwd); shift 2 ;;
    --work) work=$2; shift 2 ;;
    --keep-going) keep_going=1; shift ;;
    -*) echo "official.sh: unknown option $1" >&2; exit 2 ;;
    *) names+=("$1"); shift ;;
    esac
done
[ -n "$images" ] && [ -f "$images/scripts/checks.sh" ] || {
    echo "official.sh: --images must be a checkout of jerboa-images" >&2
    exit 2
}
[ -n "$bin" ] && [ -x "$bin/jerboa" ] && [ -x "$bin/jerboad" ] || {
    echo "official.sh: --jerboa must hold jerboa and jerboad" >&2
    exit 2
}
[ -n "$spark" ] && [ -x "$spark" ] || {
    echo "official.sh: no Spark executable: pass --spark PATH or set JK_SPARK" >&2
    exit 2
}
spark=$(cd "$(dirname "$spark")" && pwd)/$(basename "$spark")
export JK_SPARK=$spark
[ ${#names[@]} -gt 0 ] || { echo "official.sh: which images? (or all)" >&2; exit 2; }
case $arch in
aarch64) platform=linux/arm64 ;;
x86_64) platform=linux/amd64 ;;
*) echo "official.sh: $arch is not aarch64 or x86_64" >&2; exit 2 ;;
esac

root=$(cd "$(dirname "$0")/.." && pwd)
[ -n "$work" ] || work=$(mktemp -d)
mkdir -p "$work"
work=$(cd "$work" && pwd)
cd "$root"
cargo build -q --release -p burrow -p xtask
burrow=$root/target/release/burrow
cargo xtask build --release --arch "$arch" >/dev/null
kernel=$(ls -d "$root"/target/"$arch"-unknown-none*/release | head -1)/jkernel.boot
[ -f "$kernel" ] || { echo "official.sh: no boot image at $kernel" >&2; exit 1; }

# A daemon of its own, only to pull. The socket's path is relative: a
# full path in a temporary directory can be longer than a socket allows.
home=$work/home
mkdir -p "$home"
daemon=
stop_daemon() {
    [ -n "$daemon" ] || return 0
    kill "$daemon" 2>/dev/null || true
    wait "$daemon" 2>/dev/null || true
    daemon=
}
(cd "$home" && HOME=$home exec "$bin/jerboad" -H unix://d.sock --store "$home/images" \
    --spark-bin "$spark" --jerboa-kernel "$kernel" >"$home/daemon.log" 2>&1) &
daemon=$!
pull() { (cd "$home" && HOME=$home "$bin/jerboa" -H unix://d.sock "$@"); }
for _ in $(seq 1 50); do
    pull images ls >/dev/null 2>&1 && break
    kill -0 "$daemon" 2>/dev/null || {
        echo "official.sh: the daemon stopped:" >&2
        tail -5 "$home/daemon.log" >&2
        exit 1
    }
    perl -e 'select(undef, undef, undef, 0.2)'
done

kill_tree() {
    local child
    for child in $(pgrep -P "$1" 2>/dev/null); do
        kill_tree "$child"
    done
    kill -9 "$1" 2>/dev/null || true
}
pid=
stop_vm() {
    [ -n "$pid" ] || return 0
    # The VMM is a child of xtask: the power goes off, nothing is asked.
    # The whole tree goes, children first, so that no helper Spark starts
    # outlives the VM and holds its disk or its forwarded ports.
    kill_tree "$pid"
    wait "$pid" 2>/dev/null || true
    pid=
}
trap 'stop_vm; stop_daemon' EXIT

# check.sh reads the console with `jerboa logs NAME`, sometimes from
# `sh -c`: a command on the PATH that prints the console of the VM.
mkdir -p "$work/shim"
cat >"$work/shim/jerboa" <<'EOF'
#!/bin/sh
[ "$1" = logs ] || { echo "jerboa $1: not in this harness" >&2; exit 1; }
cat "$CONSOLE"
EOF
chmod +x "$work/shim/jerboa"

if [ "${names[0]}" = all ]; then
    names=()
    for dir in "$images"/images/*/; do
        name=$(basename "$dir")
        for version in $(. "$dir/image.env"; echo "$VERSIONS"); do
            names+=("$name:$version")
        done
    done
fi

# One image at one version, in a subshell of its own: check.sh defines
# functions and variables that must not reach the next.
one() (
    set -euo pipefail
    trap stop_vm EXIT
    name=${1%%:*}
    dir=$images/images/$name
    [ -f "$dir/image.env" ] || { echo "no image $name"; return 1; }
    # shellcheck disable=SC1091
    . "$dir/image.env"
    VERSION=${1#*:}
    [ "$VERSION" != "$1" ] || VERSION=${VERSIONS%% *}
    case " $PLATFORMS " in
    *" $platform "*) ;;
    *) echo "not built for $platform"; return 0 ;;
    esac
    out=$work/$name-$VERSION
    rm -rf "$out"
    mkdir -p "$out"

    pull pull --platform "$platform" "jerboa/$name:$VERSION" >"$out/pull.log" 2>&1 ||
        { tail -3 "$out/pull.log"; return 1; }
    tag="jerboa%2F$name:$VERSION.json"
    disk=$(find "$home/images" -path "*/tags/$tag" | head -1)
    [ -n "$disk" ] || { echo "pulled, but not in the store"; return 1; }
    disk=$(dirname "$(dirname "$disk")")
    memory=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["config"].get("memory","256M"))' \
        "$disk/manifest.json")
    case $memory in
    *G) mem=$((${memory%G} * 1024)) ;;
    *M) mem=${memory%M} ;;
    *) mem=256 ;;
    esac
    kernel_of=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("kernel",""))' \
        "$disk/manifest.json")
    [ "$kernel_of" = jerboa ] || { echo "not an image of the Rust kernel (kernel: ${kernel_of:-none})"; return 1; }
    # A copy: the VM writes to its disk, and the store's must stay as pulled.
    cp "$disk/disk.img" "$out/root.img"
    "$burrow" manifest "$out/root.img" >"$out/manifest.txt" 2>&1 ||
        { tail -3 "$out/manifest.txt"; return 1; }

    forward=()
    i=0
    for p in $PORTS; do
        guest=${p%/*} proto=tcp
        [ "$guest" = "$p" ] || proto=${p#*/}
        port=$((18000 + i))
        forward+=(--forward "$port:$guest/$proto")
        export "ADDR_$guest=127.0.0.1:$port"
        i=$((i + 1))
    done
    STATE=$out/state
    mkdir -p "$STATE"
    export STATE vm=$name
    export PATH="$work/shim:$PATH"
    # check.sh names the VM by $vm.
    # shellcheck disable=SC1091
    . "$images/scripts/checks.sh"
    # shellcheck disable=SC1090
    . "$dir/check.sh"

    boot() {
        local console=$1
        shift
        export CONSOLE=$console
        cargo xtask run --release --arch "$arch" --vmm spark --smp 2 --mem "$mem" \
            --disk "$out/root.img" "$@" "${forward[@]}" --timeout 900 image >"$console" 2>&1 &
        pid=$!
        local start=$SECONDS
        until ready >/dev/null 2>&1; do
            if [ $((SECONDS - start)) -ge 120 ]; then
                echo "not ready within 120 s"
                ready || true
                return 1
            fi
            kill -0 "$pid" 2>/dev/null || { echo "stopped while starting"; return 1; }
            sleep 1
        done
        echo "ready after $((SECONDS - start)) s" >>"$out/steps.log"
    }
    crashed() {
        grep -nE 'signal (4|6|7|8|11) received|kernel panic|KERNEL PANIC|page fault in kernel|fork failed|popen failure|unimplemented (syscall|system call)|core dump' "$@"
    }
    fail() {
        echo "$1"
        stop_vm
        for log in "$out"/console-*.log; do
            echo "--- $(basename "$log")"
            tail -n 25 "$log"
        done
        return 1
    }

    boot "$out/console-1.log" || fail "boot"
    exercise >>"$out/steps.log" 2>&1 || fail "exercise: $(tail -5 "$out/steps.log")"
    stop_vm
    if [ -n "${DATA:-}" ]; then
        "$burrow" mkfs "$out/data.img" --size "${DATA_SIZE:-1G}" --label data >/dev/null
        boot "$out/console-2.log" --disk "$out/data.img" --mount "data:$DATA" || fail "boot with a volume"
        write_data >>"$out/steps.log" 2>&1 || fail "write_data: $(tail -5 "$out/steps.log")"
        sleep "${FLUSH_WAIT:-15}"
        stop_vm
        boot "$out/console-3.log" --disk "$out/data.img" --mount "data:$DATA" || fail "boot again on the volume"
        read_data >>"$out/steps.log" 2>&1 || fail "read_data: $(tail -5 "$out/steps.log")"
        stop_vm
    fi
    if crashed "$out"/console-*.log; then
        fail "the console shows a crash or a missing system call"
    fi
    # A program that asks for a process and is refused is told on the PASS
    # line, not failed.
    note=
    grep -q 'asks for a new process' "$out"/console-*.log && note=" (was refused a process)"
    if [ -n "${DATA:-}" ]; then
        echo "data survived a power cut$note"
    else
        echo "${note# }"
    fi
)

passed=0
failed=0
for item in "${names[@]}"; do
    start=$SECONDS
    if result=$(one "$item" 2>&1); then
        echo "PASS  $item  ($((SECONDS - start)) s) $(echo "$result" | tail -1)"
        passed=$((passed + 1))
    else
        echo "FAIL  $item  ($((SECONDS - start)) s)"
        echo "$result" | sed 's/^/    | /'
        failed=$((failed + 1))
        [ $keep_going = 1 ] || break
    fi
    stop_vm
done
echo "$passed passed, $failed failed"
[ $failed = 0 ]

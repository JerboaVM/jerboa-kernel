#!/usr/bin/env bash
# The official PostgreSQL image, unmodified, on the Jerboa kernel.
#
# This is the exit check of the processes phase: a server that forks a
# process per connection, shares memory between them and sends them
# signals. It needs Docker, which gives the server's files and the client
# tools; everything else is this repository.
#
#   scripts/postgres.sh [--arch aarch64|x86_64] [--vmm qemu|spark]
#                       [--seconds N] [--work DIR]
#
# It prints one "ok:" line per check and "postgres: ok" at the end, and
# leaves the consoles of the two boots in DIR.
set -euo pipefail

arch=$(uname -m)
[ "$arch" = arm64 ] && arch=aarch64
vmm=()
seconds=20
work=
while [ $# -gt 0 ]; do
    case $1 in
    --arch) arch=$2; shift 2 ;;
    --vmm) vmm=(--vmm "$2"); shift 2 ;;
    --seconds) seconds=$2; shift 2 ;;
    --work) work=$2; shift 2 ;;
    *) echo "postgres.sh: unknown argument $1" >&2; exit 2 ;;
    esac
done
case $arch in
aarch64) platform=linux/arm64 ;;
x86_64) platform=linux/amd64 ;;
*) echo "postgres.sh: $arch is not aarch64 or x86_64" >&2; exit 2 ;;
esac

image=postgres:17
port=55432
root=$(cd "$(dirname "$0")/.." && pwd)
[ -n "$work" ] || work=$(mktemp -d)
mkdir -p "$work"
cd "$root"

# The clients run in the image's own container. On Linux the forwarded
# port is on the host's loopback, which a container sees only when it
# shares the host's network.
if [ "$(uname -s)" = Linux ]; then
    client=(docker run --rm --network host -e PGPASSWORD=jerboa "$image")
    host=127.0.0.1
else
    client=(docker run --rm -e PGPASSWORD=jerboa "$image")
    host=host.docker.internal
fi
pg() {
    local tool=$1
    shift
    "${client[@]}" "$tool" -h "$host" -p "$port" -U postgres "$@"
}
sql() { pg psql -X -A -t -v ON_ERROR_STOP=1 -c "$1" postgres; }
ok() { echo "ok: $*"; }
fail() {
    echo "FAIL: $*" >&2
    exit 1
}

vm=
stop_vm() {
    [ -n "$vm" ] || return 0
    # The VMM is a child of xtask: the power goes off, nothing is asked.
    pkill -9 -P "$vm" 2>/dev/null || true
    kill -9 "$vm" 2>/dev/null || true
    wait "$vm" 2>/dev/null || true
    vm=
}
trap stop_vm EXIT

boot() {
    cargo xtask run --release --arch "$arch" ${vmm[@]+"${vmm[@]}"} --smp 4 --mem 1024 \
        --disk "$work/pg.img" --forward "$port:5432" --timeout 600 \
        --append 'fork=128 user=999:999' \
        image:/usr/lib/postgresql/17/bin/postgres -- -D /pgdata >"$1" 2>&1 &
    vm=$!
    for _ in $(seq 1 120); do
        if pg pg_isready -q 2>/dev/null; then
            return 0
        fi
        kill -0 "$vm" 2>/dev/null || break
        sleep 1
    done
    cat "$1" >&2
    fail "the server did not come up"
}

# The server's files: the image as published, with a cluster its own
# entry point made on Linux.
if [ ! -f "$work/pg.img" ]; then
    name=jk-postgres-$$
    docker run -d --platform "$platform" --name "$name" \
        -e PGDATA=/pgdata -e POSTGRES_PASSWORD=jerboa "$image" >/dev/null
    for _ in $(seq 1 60); do
        docker logs "$name" 2>&1 | grep -q 'PostgreSQL init process complete' && break
        sleep 1
    done
    docker stop "$name" >/dev/null
    rm -rf "$work/rootfs"
    mkdir -p "$work/rootfs"
    # Device nodes cannot be made by an ordinary user and are not needed.
    docker export "$name" | tar -x -C "$work/rootfs" --exclude 'dev/*' 2>/dev/null || true
    docker rm "$name" >/dev/null
    [ -f "$work/rootfs/pgdata/PG_VERSION" ] || fail "the cluster was not made"
    cargo build -q --release -p burrow
    # Extracted without being root, the files lost their owners: all of
    # them go to the server's user, which is the one that must own the
    # cluster.
    target/release/burrow mkfs "$work/pg.img" --from "$work/rootfs" \
        --owner 999:999 --size 2G --label pg >/dev/null
fi
cargo build -q --release -p xtask

boot "$work/console-1.log"
grep -q 'listening on IPv4 address "0.0.0.0", port 5432' "$work/console-1.log" ||
    fail "the server does not listen on IPv4"
ok "the server starts and answers: $(sql 'select version()' | cut -d, -f1)"

pg pgbench -q -i -s 10 postgres >/dev/null 2>&1 || fail "pgbench could not load its tables"
pg pgbench -n -c 16 -j 4 -T "$seconds" postgres >"$work/pgbench.log" 2>&1 ||
    fail "pgbench failed: $(tail -3 "$work/pgbench.log")"
grep -q 'number of failed transactions: 0 ' "$work/pgbench.log" || fail "transactions failed"
ok "sixteen clients for $seconds s: $(grep '^tps' "$work/pgbench.log")"

plan=$(pg psql -X -A -t postgres -c "set parallel_setup_cost=0; set parallel_tuple_cost=0;
    set min_parallel_table_scan_size=0; set max_parallel_workers_per_gather=4;
    explain (analyze, costs off, timing off) select count(*) from pgbench_accounts")
echo "$plan" | grep -q 'Workers Launched: 4' || fail "no parallel workers: $plan"
ok "a query runs on four workers that share memory with their leader"

balances='select (select sum(abalance) from pgbench_accounts),
    (select sum(bbalance) from pgbench_branches),
    (select sum(tbalance) from pgbench_tellers),
    (select coalesce(sum(delta), 0) from pgbench_history)'
before=$(sql "$balances")
[ "$(echo "$before" | tr '|' '\n' | sort -u | wc -l)" -eq 1 ] || fail "balances differ: $before"
ok "the four sums of the balances agree: $before"

# The power goes off with sixteen clients writing.
pg pgbench -n -c 16 -j 4 -T 600 postgres >"$work/pgbench-cut.log" 2>&1 &
load=$!
sleep 8
stop_vm
wait "$load" 2>/dev/null || true
boot "$work/console-2.log"
grep -q 'automatic recovery in progress' "$work/console-2.log" ||
    fail "the server did not notice the cut"
after=$(sql "$balances")
[ "$(echo "$after" | tr '|' '\n' | sort -u | wc -l)" -eq 1 ] || fail "balances differ after the cut: $after"
[ "$after" != "$before" ] || fail "nothing was written before the cut"
ok "after a power cut under load the server recovers, and the sums agree: $after"

for log in "$work/console-1.log" "$work/console-2.log"; do
    if grep -E 'KERNEL PANIC|unimplemented system call|PANIC:|TRAP' "$log"; then
        fail "the console has what it should not: $log"
    fi
done
ok "no system call was missing"
echo "postgres: ok"

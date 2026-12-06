# B6: processes

Two questions: what processes cost a program that has none, and whether
PostgreSQL runs.

## The cost with the capability off

The same program, `user/bench`, on the kernel as it was before any of
this phase (`6d80c53`) and as it is now, both release builds, started
without `fork=`:

```sh
cargo xtask run --release bench
```

Six runs of each, alternated, three in each order, on QEMU 11.1.1 with
HVF on an Apple M5, 4 CPUs. Nanoseconds per operation: the median of the
six runs, and the lowest and highest of them.

| | before | now | change of the median |
|---|---|---|---|
| system call (getppid) | 76.7 (74.9 to 77.3) | 75.2 (74.7 to 76.1) | -1.9% |
| clock_gettime (vDSO) | 12.5 (12.4 to 12.5) | 12.5 (12.4 to 12.5) | 0.0% |
| pipe round trip, 2 threads | 3671.9 (3664.2 to 3735.1) | 3668.2 (3643.5 to 3737.2) | -0.1% |
| pipe write + read, 4 KiB | 1020.5 (1002.0 to 1040.7) | 1040.2 (1023.9 to 1069.6) | +1.9% |
| mmap + touch + munmap, 1 page | 747.4 (739.7 to 760.5) | 752.0 (739.8 to 764.7) | +0.6% |
| page fault, 256 pages mapped | 79714.5 (77168.8 to 82520.9) | 77894.8 (77058.3 to 82639.6) | -2.3% |
| thread create + join | 8312.5 (7069.3 to 9908.8) | 8966.6 (7875.9 to 9834.2) | +7.9% |
| mutex, 4 threads contending | 17.8 (17.4 to 18.5) | 17.9 (17.6 to 20.0) | +0.8% |

Every row's two ranges overlap: no difference is measured beyond what two
runs of the same kernel differ by. The two rows with the largest medians
apart are the two noisiest (thread creation is between 7.1 and 9.9 µs on
the old kernel alone), and nothing on the path of a pipe's read and write
changed in the phase.

One real cost was found by this measurement and removed: `getppid` had
come to take a lock and a reference to look its answer up, 4 ns more per
call (80.9 against 77.0 in the first three pairs). It reads a number
again.

Not measured: x86_64 (only emulated here), KVM, and Spark.

## PostgreSQL

`scripts/postgres.sh` takes the official `postgres:17` image (17.12,
Debian) as Docker gives it, with a cluster made by the image's own entry
point, writes its files to a Burrow disk and starts
`/usr/lib/postgresql/17/bin/postgres -D /pgdata` with
`fork=128 user=999:999`, 4 CPUs and 1 GiB. Nothing in the image is
changed. The clients (`psql`, `pgbench`) run in a container on the host
and reach the server through a forwarded port.

On the same Mac, ARM64, 2026-12-06:

| | Spark (HVF) | QEMU (HVF) |
|---|---|---|
| `pgbench -c 16 -j 4 -T 20`, scale 10 | 894 tps, no failed transactions | 4041 tps, no failed transactions |
| query on four parallel workers | yes | yes |
| power cut with 16 clients writing, then start | recovers, balances agree | recovers, balances agree |
| system calls the kernel did not have | none | none |

The two VMMs differ by more than four times. The script does not say
why; the likely place is what each does with a flush of the disk, which
PostgreSQL asks for at every commit, and that is not established.

What PostgreSQL uses and the kernel did not have before this phase:
`fork`, `wait4`, `kill` between processes, `setsid`, shared anonymous
memory and `shm_open` segments with futexes in them, System V `shmget`
for its interlock, `signalfd` for its latches, a user
that is not root, the dynamic loader, one listening socket per address
family, and `sync_file_range`.

Not run: the server's own regression tests (`make check` needs a shell
and `exec`), x86_64, KVM.

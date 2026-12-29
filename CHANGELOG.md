# Changelog

What the kernel can do, by roadmap phase. "Verified" names the command that
shows it; anything not run on a platform is listed as such.

## Unreleased

### Kernel

- Writes through a descriptor with `O_SYNC` or `O_DSYNC` are durable when they
  return, and so are those with `O_DIRECT`, which `fcntl(F_SETFL)` now sets
  and `F_GETFL` tells. All three were accepted and dropped: InnoDB, which with
  `O_DIRECT` never syncs its doublewrite copy, could find after a power cut a
  page half written and no copy to repair it, and not start. `O_DIRECT` on a
  pipe, a socket or a device is `EINVAL`. Verified by `cargo xtask powercut`,
  whose steps now use the three.
- Requests that were accepted and not carried out now are, or are refused.
  Verified by `cargo xtask test` (`honest`, `fork-honest`, a program that
  passes on Linux too) and `cargo test -p jk-core`.
  - `pwrite` and `pwritev` through a descriptor with `O_APPEND` write at the
    end, as on Linux; they overwrote what was at the offset.
  - `SO_SNDTIMEO` bounds how long a TCP `send` and `connect` wait, and
    `SO_RCVTIMEO` an `accept`: with a peer that stopped reading a `send`
    never returned. `TCP_USER_TIMEOUT`, `TCP_SYNCNT` and `TCP_MAXSEG` act.
  - `MADV_WIPEONFORK` and `MADV_DONTFORK`: the child of a `fork` had the
    memory all the same, the state of a random number generator with it.
    `MADV_REMOVE` empties shared memory.
  - `fallocate` sets the space aside, or answers `ENOSPC`. The disk is not
    told: it is until the machine ends. In a folder of the host it is
    `EOPNOTSUPP`, for which C libraries have a way of their own.
  - `setrlimit` and `prlimit64` keep what they are given and tell it back,
    and `RLIMIT_NOFILE` is kept to.
  - `inotify` tells a directory what happens to the files in it: opened,
    read, written, closed, their attributes changed.
  - `recvmsg` tells the address, interface, time to live and type of service
    a datagram came with, when asked (`IP_PKTINFO`, `IP_RECVTTL`,
    `IP_RECVTOS`, `IPV6_RECVPKTINFO`), and `sendmsg` takes them for one
    datagram. `IP_TTL` and `IP_TOS` act. Sending to a broadcast address
    needs `SO_BROADCAST`.
  - `recvmmsg` looks at its timeout and at `MSG_WAITFORONE`, `faccessat2` at
    its flags, and `O_PATH` gives a descriptor that does not read.
    `MAP_32BIT` on x86_64 maps below 2 GiB. `flock` works between two opens
    of a file in a folder of the host.
  - Refused, as Linux does what it does not have: unknown socket options
    (`ENOPROTOOPT`), joining a multicast group (`ENODEV`), a congestion
    control other than `reno` (`ENOENT`), `SO_PASSCRED`, `MSG_OOB`,
    `MSG_ERRQUEUE` with nothing queued (`EAGAIN`), `MAP_SYNC`,
    `MAP_HUGETLB`, `O_ASYNC`. An option that is only a hint is kept and
    told back.
- A signal to a process was lost if the only thread that could take it
  unblocked it at that instant, as the C library does in the child of a
  `fork`: a `kill` right after a `fork` could leave the child alive for
  ever. Verified by a thousand of them in the `fork` tests.
- On a PC the old interrupt controllers are masked at boot. If its timer
  fired before the kernel had its own interrupts set up, as in a QEMU on a
  loaded host, the kernel died of a general protection fault. Verified by
  300 ms of delay put there: every boot failed, and none does.

### WebAssembly (experimental)

- The kernel builds as a wasm64 module that runs unmodified ARM64 programs
  and images under Node, on an emulated processor (`wasm/README.md`). Not in
  the releases. Verified: `cargo xtask test --vmm wasm`, `wasm/suite.sh`.

## 0.2.4 - 2026-12-28

### Kernel

- Ordered ARM64 page-table writes before hardware page-table walker accesses
  and TLB maintenance (`dsb ishst` / `isb` per ARMv8 ARM D5.10.2) in
  `crates/hal` (`pte_barrier`, `pte_publish`, `tlb_flush_page`,
  `tlb_flush_all`, `set_ttbr0`, and `build_page_tables`). Fixes an intermittent
  (~10%) early-boot Level-3 translation fault on ARMv8.0 Cortex-A72 hardware
  (Raspberry Pi KVM) immediately after `Mmio::map`. Verified with 50/50
  consecutive boots on Raspberry Pi ARM64 KVM and the full 18-job CI suite.

## 0.2.3 - 2026-12-27

### Kernel

- Fixed TCP receive window right-edge retraction in `Tcb::window`: when window
  scaling (`WSCALE`) rounds the advertised window down to a multiple of
  `1 << rcv_wscale` (128 bytes), `rcv_adv` now only moves forward and never
  retracts up to 127 already-promised bytes, preventing unnecessary trimming
  and retransmission of in-flight segments. Verified by `cargo test --locked -p jk-core`
  (`window_rounding_never_retracts_rcv_adv`) and the full KVM/ARM64/fuzz CI suite.

## 0.2.2 - 2026-12-23

### Kernel

- `clock_gettime`, `clock_getres` and `timer_create` now accept negative
  dynamic per-thread and per-process CPU clock IDs (`pthread_getcpuclockid`
  and `clock_getcpuclockid`, Linux `posix-timers.h` encoding), rejecting
  FD clocks (`which == 3`) and missing TIDs/PIDs with `EINVAL`.
- Synthesised read-only virtual files `/sys/devices/system/cpu/{possible,online,present}`,
  `/proc/cpuinfo`, `/proc/stat`, and `/proc/meminfo` from the live online
  CPU count and physical frame usage so allocators and runtimes (`tcmalloc`,
  MongoDB 8.x/9.x, JVM, glibc) detect guest topology and memory cleanly.
  Verified by `user/conform` and by running MongoDB 9.0.9 and 8.3.18
  (`images/mongodb/check.sh`) end-to-end on KVM.

## 0.2.1 - 2026-12-22

### burrow

- `burrow export IMAGE [TAR]` writes a Burrow image's filesystem as a POSIX
  PAX/USTAR tar archive (stdout when omitted or `-`), preserving contents,
  exact POSIX modes, per-file UID/GID owners, symbolic links, hard links and
  case-sensitive filenames identically on Linux, macOS and Windows.
- `burrow mkfs IMAGE --from-tar TAR` (`-` for stdin) builds a Burrow image
  directly from a POSIX PAX/USTAR tar archive without extracting guest files
  to the host filesystem, preserving per-file ownership unless `--owner` is
  explicitly passed. Verified by `cargo test --locked -p jk-core -p burrow`
  on Linux, macOS ARM64 and Windows 2025, plus the full kernel suite on KVM
  (x86_64 QEMU/Firecracker) and ARM64 (GICv3 and GICv2).

## 0.2.0 - 2026-12-08

The kernel on ARM64 hosts whose GIC cannot be a virtual GICv3, and on
ARMv8.0 cores: verified on a Raspberry Pi 4 under Spark and KVM (suite
71 passed, 0 failed, 8 skipped: the control channel tests run on QEMU
only). The repository moved to `JerboaVM/jerboa-kernel`; releases are
signed as such from this one on, and Miri now runs every night over the
187 tests of `jk-core` that finish under it.

### ARM64 hosts without a GICv3

- The kernel runs on a GICv2 as well as a GICv3, whichever the device
  tree describes (`arm,cortex-a15-gic` with the distributor and the CPU
  interface; contract `machine.md` 2.2): what Spark gives a guest under
  KVM on a host whose GIC-400 cannot be a virtual GICv3, such as a
  Raspberry Pi 4 or 5. Up to 8 CPUs; the timer, the UART and MSIs through
  GICv2m are unchanged. `JK_GIC=2` runs the suite on QEMU's GICv2 (emulated
  on a Mac, where HVF has none), and CI runs it on every push. A software
  interrupt is now sent after a `dsb ishst`, on either GIC, so the CPU that
  takes it sees what the sender wrote before.

### ARMv8.0 cores (Raspberry Pi 4, Cortex-A72)

Found on a Raspberry Pi 4 under Spark and KVM, where every program died
of `SIGILL` and one CPU never came up:

- A page the kernel wrote and then mapped executable could run what was
  there before: a core without coherent instruction and data caches
  (CTR_EL0 DIC and IDC clear) needs the data cache cleaned and the
  instruction cache invalidated for it, and now gets both.
- A secondary CPU read its page table root before its caches were on,
  from memory the boot CPU had not written back: it now cleans that line
  to the point of coherency first.
- Before ARMv8.4 an EL0 read of an identification register (glibc and Go
  read `MIDR_EL1` and the `ID_AA64*` registers) arrives as an undefined
  instruction, not as a trapped system register access: the kernel now
  decodes it there too and answers, as Linux does.
- An exception from user mode the kernel does not decode prints its class
  and syndrome before the program gets `SIGILL`.

## 0.1.0 - 2026-12-07

### Fixes found by CI

- A thread could sleep for ever with its wake-up already spent: the
  sleeper's store of its state and the waker's store of the condition each
  needed a full fence before the other side's load. x86_64 with several
  CPUs hung in about one run of `glibc-threads` in eight; 240 runs after the
  fix hung none.
- A TCP segment with more SACK blocks than the three the kernel keeps (two
  SACK options) indexed past the array and panicked the kernel: a remote
  peer could stop the VM with one segment. Found by the nightly fuzzer;
  the input is kept as a seed.
- On x86_64 the kernel takes an NMI from the host and answers it with its
  state (threads, CPUs, last trace events); the suite sends one through
  QEMU's monitor to a guest that times out.

### Continuous integration and releases

- The repository is public, `JerboaVM/jerboa-kernel` (`AitorConS/jerboa-kernel`
  until after 0.1.0), and its CI runs on
  every push and pull request (`.github/workflows/ci.yml`): commits and
  dependencies, format, clippy with `-D warnings` on every crate and target,
  the system call table; host tests on Linux, macOS and Windows; the kernel
  and every program for both architectures in both profiles; the suite
  with `--strict` on KVM under QEMU and Firecracker and on an ARM64 runner;
  power cuts from four seeds; every fuzz target for 60 s; the official
  PostgreSQL image. Every night (`nightly.yml`) the release profile with 1
  and 8 CPUs, ARM64 emulated on x86_64, power cuts from eight seeds of 2000
  steps, the file system's 700-seed soak, every fuzz target for 10
  minutes, Miri over `jk-core` (the 28 exhaustive sweeps that take minutes
  each under Miri run natively only), PostgreSQL for 5 minutes and every official
  image with its own checks.
- `cargo xtask test --strict`: a test the machine cannot run (a compiler,
  a library or a VMM missing) fails instead of being skipped; `cargo xtask
  build --strict` fails when a program cannot be built. `cargo xtask
  programs DIR` builds every test program into `DIR/ARCH/NAME`.
- A tag `vX.Y.Z` publishes the kernel, its test programs and `burrow` for
  four hosts, with `SHA256SUMS`, `release.json` and build provenance, after
  the suite passes for the tagged commit (`docs/RELEASES.md`).
- Not run by CI: Spark's fault injection (the four `fault-*` tests; Spark's
  own CI runs the suite on Spark), KVM on ARM64 (GitHub's ARM64 runners have
  none: ARM64 guests are emulated there), macOS HVF and Windows WHP. The
  `self-hosted` workflow runs the suite on Jerboa's KVM machines by hand
  once they are registered to this repository.

### B1. Base

Exit criterion: a static "hello world" on x86_64 and ARM64. Met.

- Boots on ARM64 (`virt` machine, GICv3, PL011, PSCI, device tree) and on
  x86_64 (PVH entry, x2APIC or xAPIC, ACPI MADT), with every CPU the VM has.
- Memory: buddy frame allocator with a reference count per frame, kernel
  heap, address spaces with demand paging, guard pages under kernel stacks.
- Scheduler: per-CPU run queues, work stealing, time slices, tickless idle,
  timers.
- Runs static Linux ELF programs: without a C library, Rust `std` on musl,
  and C on glibc. 32 system calls (`docs/SYSCALLS.md`).
- A program killed by a fault ends with status 128 + signal and its
  mappings on the console. A kernel panic prints a backtrace and the kernel
  state and powers off with status 255.
- Debugger, traces and state dump (`docs/DEBUGGING.md`).

Verified on an Apple Silicon Mac with QEMU 11, ARM64 under HVF and x86_64
under TCG: `cargo xtask test` (11 passed, 1 skipped) and
`cargo test -p jk-core` (15 passed).

Not verified: x86_64 with hardware virtualization (KVM, WHP), ARM64 under
KVM, glibc on x86_64 (no cross compiler on the development machine), and
anything on the Jerboa VMM, which does not boot guests yet.

Limits of B1 lifted since: threads, signals, futex, epoll, the vDSO, secure
random numbers and address space randomization arrived in B2.

### B2. Linux compatibility

Exit criterion: Go, Rust and C binaries with glibc and musl, and a system
call conformance battery. Met on ARM64; on x86_64 met except for glibc,
which was not run.

- Threads (`clone`, thread-local storage, `set_tid_address`,
  robust lists), futexes with timeouts and requeue, and per-CPU scheduling
  of every thread of the program.
- Signals: handlers on the normal or an alternate stack, masks, `SA_RESTART`,
  `sigtimedwait`, signals to one thread or to the process, default actions,
  and synchronous faults delivered as `SIGSEGV`, `SIGBUS`, `SIGILL` and
  `SIGFPE`.
- Descriptors: pipes, `eventfd`, `timerfd`, `epoll` (level and edge
  triggered, one-shot), `poll`, `ppoll`, `select`, `dup`, `fcntl`, and the
  devices `/dev/null`, `/dev/zero`, `/dev/urandom`.
- Timers and clocks: `nanosleep`, `clock_nanosleep`, interval timers, and a
  vDSO that answers `clock_gettime`, `gettimeofday` and `time` without
  entering the kernel.
- Random numbers from ChaCha20, seeded from the VMM (`/chosen/rng-seed`) or
  the processor (`RDRAND`, `RNDR`); `getrandom`, `AT_RANDOM` and stack
  canaries use it.
- The program's stack, heap, mappings and, for position-independent
  programs, load address are randomized at every boot. `aslr=off` on the
  kernel command line fixes them for debugging.
- 116 system calls: 58 full, 48 partial, 10 stubs (`docs/SYSCALLS.md`).
- A conformance battery (`user/conform`, 146 checks) that compares each
  call's results and error codes with Linux's.

Verified on an Apple Silicon Mac with QEMU 11, ARM64 under HVF and x86_64
under TCG: `cargo xtask test` and `cargo xtask test --release` (41 passed,
3 skipped) and `cargo test -p jk-core` (32 passed). The suite runs Rust on
musl, Go 1.27 static binaries and, on ARM64, C on glibc, each with one and
with several CPUs.

Verified on the Jerboa VMM (`spark`, ARM64 under HVF, 4 vCPUs) by hand:
`conform`, `events`, `signals`, `threads`, `hello-glibc` and
`threads-glibc` end with `jk: exit 0`.

Measurements: `docs/benchmarks/b2-linux-compat.md`.

Not verified: glibc on x86_64 (no cross compiler on the development
machine; the three tests are reported as skipped), x86_64 with hardware
virtualization, ARM64 under KVM, the suite as a whole on `spark` (the test
driver only knows QEMU), and a comparison with the C kernel, which waits
for B3.

Known limits, to be lifted in the phase named:

- The program is passed in memory by the test driver; there is no block
  device or file system (B3).
- No control channel: the exit status is printed as `jk: exit N` (B3).
- No sockets (B4), no files beyond the devices above (B3), no `fork` (B6).

### B3. Storage (in progress)

Exit criterion: boot from disk and a file system that passes the crash
bench and beats the current kernel in sequential and random writes. Not met
yet: what follows is the part that exists.

- A crash test bench (`jk-core`, `block::crash`): a disk that records every
  write, flush and discard, rebuilds each state a power cut could leave
  (unflushed writes lost in any combination, torn at 512-byte sectors) and
  injects read, write and flush errors.
- Burrow, the file system of images and volumes (`docs/BURROW.md`): data in
  place through extents, metadata through a journal, atomic namespace
  operations, `fsync` that means it, and a full consistency check. It is a
  library without hardware: nothing in the kernel mounts it yet.
- Devices: the PCI bus (ECAM from the device tree or ACPI MCFG; register
  ranges kept where the VMM put them or placed by the kernel), the virtio
  transport (modern, MSI-X, split queues with event index) and the
  virtio-blk driver with flush and discard. Interrupts are message
  signalled: GICv2m on ARM64, local APIC vectors on x86_64.
- What a device says is parsed in `jk-core` and tested on the host: the
  queue against a device written from the specification, including one
  that lies; the PCI capabilities against malformed and looping lists.
- Files: the first disk, if it holds a Burrow file system, is `/`. The
  kernel resolves paths (symbolic links, `..`, working directory,
  directory descriptors) and implements the calls programs use on files:
  `openat` with creation and truncation, `read`/`write` with positions,
  `pread`/`pwrite`, `lseek`, `getdents64`, `mkdirat`, `unlinkat`,
  `renameat2`, `linkat`, `symlinkat`, `readlinkat`, `fchmodat`, `fchownat`,
  `utimensat`, `truncate`, `fallocate`, `fsync`, `statfs`, `chdir`,
  `getcwd`, and `mmap` of a file. A file removed while
  open lives until it is closed. 154 system calls: 94 full, 47 partial, 13
  stubs (`docs/SYSCALLS.md`).
- A mapped file takes its pages from the page cache when they are touched:
  the cache's own frame while the program only reads, a private copy from
  the first write. A shared read-only mapping follows what is written to
  the file. `read` into, and `write` from, memory that is a mapping not
  yet touched works, the mapping of the same file included. Before, a
  mapping was a copy of the whole range made at `mmap`. `mremap` moves
  and resizes a mapping of a file, which goes on being the file as far
  as it now reaches (before, the part added was zeros).
  Verified by `cargo xtask test --filter disk-files` on both
  architectures; four mutations of the fault path (a kernel fault that
  sleeps, no second copy after the page is brought, the cache's frame
  mapped writable, a copy under the cache's lock that waits) each fail
  it. Not run on Linux, where the program is meant to pass as it is.
- A program on disk is mapped, not read: it starts with its headers and
  takes its pages from the page cache as it runs. A program of 70 MiB
  runs in a VM of 64 (`cargo xtask test --filter disk-large-program`,
  both architectures); with the segments read whole it does not start.
  Leaving out the zeros after a segment's last file bytes fails that test
  and `disk-hello`; leaving them out only for a page that is read before
  it is written fails `disk-zeros-after-data`, a program with no C
  library that reads that page first, in a file the harness fills with
  ones there. The time to start was not measured. Not run on Linux.
- A shared mapping of a file can be written: the write goes to the file,
  is seen by `read` at once, and reaches the disk with the next
  write-back, `fsync` or `msync`. Pages are tracked by write protection,
  so only the ones that changed since the last write-back are written
  again. A file cut short leaves no page past its end in a mapping.
  `msync` is no longer a stub. Verified by `disk-files`, in the guest and
  by reading the disk afterwards from the host; five mutations (no write
  protection at write-back, no mark at the fault, a hole left without a
  page, pages left after a truncate, `mprotect` opening a mapping of a
  file open only to read) each fail it. Not covered: a power cut with
  writes through a mapping in flight.
- Memory the page cache holds is given back when a program's page finds
  none: clean pages are evicted, and if there are none the dirty ones
  are written first. Before, only the cache's own thread gave memory
  back, about once a second, and a program that asked faster was killed
  for lack of memory with half of it in the cache. The last sixty-fourth
  of memory (between 256 KiB and 4 MiB) is kept from programs and the
  cache for the kernel to do this with. `disk-memory-pressure` (a file of
  40 MiB cached in a VM of 64, then 40 and 54 MiB asked for at once)
  killed the program, and then the kernel, before; without the reclaim
  or without the reserve it still does. Writing dirty pages to make room
  is not shown by any test: with it left out the test passes, because
  the flusher keeps few pages dirty.
- A page of a mapping that its file ends before is `SIGBUS` when touched
  and `EFAULT` in a system call, and the file of the running program is
  `ETXTBSY` to open for writing or truncate: both as on Linux, both in
  `disk-files`, each failing it when left out.
- Boot from disk: without a program in memory, the kernel runs the file
  named by the first argument. Changes are committed every five seconds
  and when the VM stops in an orderly way.
- The page cache (`fs/cache.rs`): reads come from memory and go to the
  disk only for missing pages, 32 at a time; writes change pages and
  return, and a flusher thread writes them back, up to 256 pages per
  request and straight from the frames. Blocks are reserved when the
  application writes, so a full disk is an error of `write`. Writers wait
  when more than an eighth of memory is dirty; the cache keeps at most
  half of memory and gives it back when little is free. A file's pages
  outlive its last descriptor. `fsync` writes the file's pages and
  commits; a write lost to a disk error is reported by the next `fsync`
  of that file. The protocol a crash can interrupt (`Fs::place`,
  `Fs::written`) is in `jk-core` and runs on the crash bench.
- A write-back takes its pages under the file's lock and carries them to
  the disk without it, so a file is read and written while its pages
  travel; a `sync` carries the pages of many files in one transfer;
  `fdatasync` of bytes written over existing ones is one write and one
  flush, with the time of the change recorded later.
- Burrow verifies the checksum of a metadata block or an inode when it is
  read from the disk and computes it when the transaction is committed,
  instead of on every use. The format is unchanged.
- A virtio device on a machine without message-signalled interrupts uses
  its INTx line: the kernel and its disk run on QEMU's ARM64 `virt`
  machine as the Jerboa daemon starts it on a Mac.
- Fixed: a write could wait for ever for room in the disk's queue, which
  was full of the page cache's own requests. `disk.queue=N` on the command
  line narrows the queue for tests.
- An orderly stop prints how many reads, writes and flushes the disk got.
- Fixed: on ARM64 a driver could read an entry of a queue's used ring
  before the index that covers it, take an entry of the previous lap for
  the device breaking the rules, and stop using the device. It showed on
  Spark as "net: the device broke the send queue's rules" under four TCP
  connections at once (1 of 2 runs of `cargo xtask nbench`, then a hang;
  0 of 5 with the barrier the standard asks for).
- `read` reads ahead only while a file is read in order: 32 pages, then
  twice as many each time up to 256 while the reads go on from where the
  last one ended. A read anywhere else brings what it asked for. Every
  missing page used to bring 32, so a random read of 4 KiB read 128 KiB
  from the disk: fio's random reads on Spark went from 63 to 103 MiB/s a
  job, above the C kernel's 93 (`jk-core::readahead`, host tests).
- A disk nothing was written to or discarded from is not flushed at the
  stop. The root of most programs is only read, and its flush is a full
  sync of the host's file on Spark: about 20 ms added to one start in
  two. The start of `jerboa run` (benchmark-regressions, 3 x 20 runs)
  went from a median of 75-87 ms to 67-72, the C kernel 67 (test
  `disk-hello`).
- A writer held back for too many dirty pages first writes a batch of
  its own file, unless the flusher is on that file, and waits only if
  that was not enough. The flusher alone kept at most eight requests in
  flight while every writer waited for it: fio's random writes (4 jobs,
  4 KiB, buffered, 256 MiB of memory) made 45,000 requests a second
  where the C kernel makes 63,000 on the same Spark. 187 to 276 MiB/s,
  the C kernel 273 in the same session.
- `cargo xtask powercut`: a workload runs under the kernel while QEMU
  records every write, and each disk a power cut could have left is
  mounted and compared with what `fsync`, `fdatasync` and `sync` had
  promised by then. 1500 steps: 35 247 disks at 11 208 instants, none
  rejected (ARM64 on HVF; 400 steps on emulated x86_64). A kernel whose
  disk never flushes, whose `sync` does nothing, or whose `fsync` skips
  the journal or the pages is rejected. A run of 60 steps is part of
  `cargo xtask test`.
- Fuzz targets (`fuzz/`) for the ELF headers, the device tree, a PCI
  configuration space, the virtqueue against a hostile device and a
  damaged Burrow image.
- Fixed, found by the fuzzer: removing a directory whose parent's link
  count is zero on disk, and freeing an inode when the root block says
  none is in use, overflowed a subtraction and stopped the kernel.
  Counters read from the disk are no longer trusted to leave room.
- A transaction that changes a few bytes of a few blocks is written to
  the journal as one sector, the bytes and where they go, instead of the
  blocks whole between two more. An append made durable with `fsync`
  went from 191.8 µs to 108.5 µs (the C kernel: 84.0 µs).
- `user/fbench`, a file benchmark that runs on both kernels, and its
  results (`docs/benchmarks/b3-storage.md`).
- A read or write whose buffer ends part of the way transfers what fits
  and returns the count, as on Linux, instead of failing with `EFAULT`.
- `burrow`, a host tool (`tools/burrow`) that makes an image from a
  directory, checks one and reads one, with the kernel's own file system
  code. With a fixed UUID and time the image is a function of its inputs.
- The test driver starts VMs on Spark as well as on QEMU (`--vmm`), and
  attaches disks (`--disk`).

Verified on an Apple Silicon Mac: `cargo test -p jk-core` (107 passed) and
`cargo test -p burrow` (5 passed); the randomized crash tests with 700 seeds
(`BURROW_SOAK=700 cargo test -p jk-core burrow`, 29 passed in 388 s; soaks
of 150 and 400 seeds each found a bug that the default run did not, both
fixed and described in `burrow/tests.rs`); `cargo xtask test` and `cargo
xtask test --release` (81 passed, 3 skipped: glibc on x86_64), where the
tests with a disk run on QEMU for x86_64 (TCG) and on Spark for ARM64
(HVF); and the whole ARM64 suite on Spark, `cargo xtask test --arch aarch64
--vmm spark` (31 passed, also with `--release`), which B2 had left
unverified, and on QEMU with HVF, `--vmm qemu` (31 passed). The tests that boot from a disk end with the host checking the
image: every structure consistent, an empty journal, and the files the
guest left intact. The cached write path was run on the crash bench with
300 seeds (`BURROW_SOAK=300 cargo test -p jk-core cache`, 294 s), and
removing the step that makes a pending truncation durable before its
block is rewritten makes seed 2 fail. `disk-churn` applies six thousand
random writes, reads, truncations, renames and removals to six files
against a copy of what they must hold, then writes and reads back a
160 MiB file in a VM of 256 MiB (24 thousand pages given back and 14
thousand read again in one run), and syncs nothing at the end: the host
then compares the hash of every file. It ends with one file that a thread
writes, cuts and reads back while two others sync it; that part fails if a
truncation does not wait for the write-back under way, or if two
write-backs of one file overlap. `disk-churn-narrow-queue` runs it with a
disk queue of eight entries and hangs without the fix above. After the
change to checksums the crash bench ran with 200 seeds
(`BURROW_SOAK=200 cargo test -p jk-core burrow`, 34 passed in 81 s), and
leaving out either the block's or the inode's checksum at commit fails
twelve tests. The file benchmark ran fifteen times on each kernel on the
same QEMU: the new kernel is faster in eleven of twelve workloads, among
them every write measured: the ones that end in one `fsync` (+17% and
+105% sequential, 25% random), the write with `fdatasync` each (2%) and
the append with `fsync` each (4%); it is 1.7 times slower removing files
(`docs/benchmarks/b3-storage.md`). The append was 2.3 times slower and
then 29%: its transaction now carries the bytes the file grows by, so one
flush makes it durable, and the page travels with the journal. A crash at
any instant of it leaves the file as it was or grown with what was
written, on the host's bench (`an_append_made_durable...`, where each of
seven changes to the rules fails) and under the kernel (`cargo xtask
powercut --release 300` with seeds 21 to 23, and 1500 steps with seed
21: 23,104 disks at 9,719 instants; with the kernel made to forget the
rule that keeps the journal's copy from coming back over newer bytes,
seeds 21 and 22 fail). `stat` was 25% slower and is 11% faster; removing
was 2.9 times slower.

The power-cut workload now makes half of its appends short and half of
its rewrites through a shared mapping made durable with `msync`; an
`msync` that syncs nothing fails seeds 21 and 22. Booting a program from
the disk takes the same time with the loader that maps it as with the
one that read it whole, to the 10 ms the test driver reports
(`disk-hello` 0.03 s and `disk-files` 0.16 s, twelve runs each on QEMU
with HVF).

- The control channel of the contract (`control.md`), on the virtio console
  in slot 1: `HELLO`, `CONFIG` (time, host name and environment applied;
  interfaces, mounts and DNS read and reported as not set up until B4 and
  B5), `READY`, `SHUTDOWN` with its acknowledgement and grace period,
  `SIGNAL`, and `EXIT` with the 32-bit status. A host that does not answer
  in five seconds, or answers with something else, means the program is
  not started (status 124). Garbage after the start closes the channel and
  the program goes on. A machine without the device behaves as before.
  The format has its own tests and a fuzz target (`control`, 2.7 million
  runs clean). Seven tests per architecture play the host's part over a
  socket of QEMU, and each of ten changes to the kernel (environment, time
  or host name not applied, no `READY`, no `EXIT`, no acknowledgement, no
  kill after the grace period, signal not raised, no time limit for
  `CONFIG`, a bad frame skipped) fails at least one of them. On Spark,
  which speaks the host's part itself, every ARM64 test with a disk now
  runs through the handshake.

Against Spark itself, started by hand with `--hostname` and `--env`: the
program sees the host name, a variable the host replaces, one it adds and
one of the command line it leaves alone; a `SIGTERM` to Spark reaches the
program as signal 15 and the machine ends with the program's status
(`ctl term`, `jk: exit 7`); and a program that ignores it is killed when
Spark's ten seconds of grace run out (`ctl deaf`).

The test programs were then run on Linux itself, to check that what the
suite expects of this kernel is what Linux does: on ARM64 (Linux 7.0 in a
container) and on x86_64 (Linux 6.6 booted in QEMU, the programs in its
initramfs). Every program prints and exits as the suite expects, but for
the lines only this kernel prints and for the checks of `conform` that
are this kernel's on purpose (`fork` refused without the capability, the
layout with `aslr=off`). One check differed and was a bug here:

- Fixed: `epoll_ctl` on a file that cannot be polled answered `EINVAL`
  when the first descriptor was not an epoll either; Linux answers
  `EPERM` whatever else is wrong. `conform` has the check (147 now), and
  its check of `mremap` on an address that is not mapped no longer
  depends on what happens to be mapped there.

With a compiler for glibc on x86_64 (gcc in a container, on `PATH` as
`x86_64-linux-gnu-gcc`) the three tests that were skipped run and pass:
`cargo xtask test` and `cargo xtask test --release`, 84 passed, 0 skipped.

`disk-memory-pressure` has a third step: three megabytes left dirty,
fewer than start the flusher, and then all the memory that was free when
the program started, less two and a half megabytes. A cache that does
not write dirty pages for an allocation that failed, which no test
noticed before, now fails it on both architectures.

The suite was then run on Spark under KVM by its own project, on x86_64
(an Intel host) and on ARM64 (nested in a Mac), confined and not
(`contract/vmm-answers.md`). Two things came of it:

- Fixed: the kernel sent `EXIT` and then printed `jk: exit N`. On x86_64
  the host ends the machine when it has `EXIT`, and the line was never
  seen: 31 of 34 tests on Spark reported no exit status. The line is
  printed first. The suite was run there again with that commit: 34
  passed, 8 skipped (the ones that need QEMU), on x86_64 and ARM64,
  debug and release, confined and not. No test here fails with the old
  order.
- `conform` failed "CPU time stands still while it sleeps" on ARM64 under
  nested KVM. The kernel was right: the check measured from before it
  wrote a line to the console, which costs 5 ms there. It reads the clock
  again after writing. Reproduced and run here under nested KVM (1, 2, 4
  and 8 CPUs, 64 and 256 MiB: 147 checks, 0 failed); a kernel that
  charges the sleep to the thread still fails it.

There too: `SIGNAL` and `SHUTDOWN` against Spark on both architectures,
the disk tests, `fbench`, and 1 to 8 CPUs with 64 and 256 MiB.

Spark then learnt to record what its disk is sent and to make its devices
misbehave (`--disk-log`, `--fault`), and the kernel was run against both:

- Fixed: a control device that never gave a message back hung whoever
  sent it, the start of the program and the shutdown among them. The
  driver waits five seconds and gives the port up. Without the limit,
  `fault-control-first-message-kept` and `fault-control-ready-kept` end
  in a timeout.
- `cargo xtask powercut --vmm spark` cuts the power on Spark's disk (the
  change to the test driver is Spark's project's): 300 steps with seeds
  21 and 22 on ARM64 with HVF, 4,781 and 4,114 disks, all as promised.
  The suite's `disk-power-cut` runs there too.
- Four tests ask Spark for a fault and run wherever Spark does: the two
  above, one error from the disk in the middle of the work (the program
  is told, the disk goes on, what is left is consistent) and a
  completion the driver never asked for (the driver says so and stops
  using the device; the kernel stands).

`cargo xtask test` and `--release`: 88 passed, 4 skipped (the fault tests
on x86_64, which Spark does not run on a Mac); `--vmm spark --arch
aarch64 --release`: 39 passed, 7 skipped (the control tests).

Known limits of the drivers against a device that does wrong: a disk
that never completes a request hangs whoever waits for it (there is no
safe way to use the disk after giving up on a request, so there is no
time limit); a length or descriptors the device changed are not noticed,
because nothing is read from them (what the control port receives is cut
to its buffer); and a completion given twice, or one too many, is not
noticed on the control port's receiving queue.

Not verified: `LOG` (not sent), WHP, ARM64 under KVM on bare metal
and AMD hosts. The fault tests and the power cut were then run on Spark
under KVM by its project: on ARM64 as they were, and on x86_64 after the
two of the disk stopped asking for what depends on which request fails
(there it is one of the program's own sync). Of what a device can do wrong, the real driver has been run
against the faults above and the ones in `contract/vmm-answers.md`; the
rest of the queue's rules are tested on the host only.

Known limits: an append longer than about 400 bytes, or one that crosses
into a new block, made durable with `fsync` costs two flushes of the
device, because the data is flushed before the transaction that grows
the file; a write on a full disk that has to
write the file's own pages back to make room unlocks the file meanwhile,
so another thread's append can land between two parts of it.

Measured against the C
kernel on one machine and one monitor only: ARM64 on QEMU with HVF.

Since then, found with the profiler on a run with one CPU:

- **The cache no longer evicts the file in use.** With more than half of
  memory cached, every read and write evicted pages of its own file and
  read them back: with one CPU, 4 KiB sequential writes ran at a sixth
  of their speed and reads of a cached file at a third. The cache now
  keeps what it has until an eighth of memory is left, and the coldest
  file gives all it can first.
- The flusher stops at a quarter of the dirty limit when it runs for
  being behind, and does not chase a program that is writing.
- Dirty pages are kept as runs: marking a page of a file written in
  order no longer costs a tree insertion (11 % of a sequential write).
- `profile=HZ` and `cargo xtask profile` (`docs/DEBUGGING.md`).

### B4. Network (in progress)

Exit criterion: a TCP/IP stack with offloads and several queues, equal to
or better than lwIP between two VMs and towards the host. Not met yet:
bulk data is level with or above lwIP and round trips are slower on the
one machine measured (`docs/benchmarks/b4-network.md`), and the
measurement on KVM is pending.

- virtio-net, ARP, IPv4, ICMP echo, UDP and TCP, with a loopback. The TCP
  machine and every format read from the wire are in `jk-core`, tested on
  the host over a wire that loses, repeats and reorders, and fuzzed
  (`net_wire`, `net_tcp`). Checksums and large segments are left to the
  device when it offers them. One pair of queues.
- The card asks for its gateway when it comes up. The request is aimed
  at the gateway, the one ARP message every stack learns the sender
  from. Spark's user network asks for the guest before its card is up
  when a published port is reached during the boot, gets no answer, and
  asked again only a second later: the first answer of jerboa-bench's
  test app came at 1030 ms, now at 42-83 ms (C kernel: 1030). Test
  `net-jumbo-two-machines`, whose cards now have a gateway as Jerboa's
  networks do.
- Sockets as Linux programs use them: `socket`, `bind`, `listen`,
  `accept4`, `connect`, `send*`, `recv*`, `shutdown`, the options the
  standard libraries set, `poll` and `epoll` on them
  (`docs/SYSCALLS.md`).
- TCP repairs a run of losses without waiting for its timer. In a
  recovery each acknowledgment sends again the next hole the peer's
  selective acknowledgments show, not one hole per round trip, and a
  hole in what was sent during the recovery keeps it going instead of
  leaving the timer to find it. Data held beyond a hole is bounded by the
  receive buffer, a segment's worth each, no longer by 64 pieces. iperf3
  between two VMs on Spark stood still for seconds at a time at about
  1 Gbit/s; it now runs at 3.4 Gbit/s with no interval empty (host test
  `a_full_queue_on_the_way_costs_no_timeout`).
- UDP sockets share a port when each asked to with `SO_REUSEADDR` or
  `SO_REUSEPORT`, a datagram going to the socket connected to its
  sender, else to one that is not connected, as on Linux. iperf3 accepts
  a UDP test that way and timed out without it.
- `TCP_INFO` reports the connection's state, round-trip time, timeout,
  segment size, congestion window and retransmissions, the rest of
  `struct tcp_info` as 0. It used to be refused, and iperf3, which reads
  it after every interval, gave up on the test.
- Unix sockets: stream, datagram and sequenced packet, by path or by
  abstract name, and `socketpair`. `SCM_RIGHTS` is refused until B6.
- The MTU is the one the host gives in the control channel, up to 9000
  on a card whose received packets join up buffers. It was cut to the
  1500 the device states, and Spark states 1500 on the links of Jerboa's
  networks on macOS, which carry 9000: the C kernel used 9000 there, this
  one moved six packets for each of its. The device's MTU feature is no
  longer asked for; with no MTU from the host it is 1500. A datagram
  larger than a packet's header room (about 2 KiB) was dropped without a
  word by the send queue; what does not fit there now goes in pages.
  `cargo xtask nbench` on Spark runs on a switch that behaves as
  Jerboa's (jumbo frames, and the announcement that makes Spark carry
  whole TSO frames): send 358 to 654 MiB/s, receive 241 to 657 MiB/s,
  round trip of 1 byte 78 to 55 µs (test `net-jumbo-two-machines`,
  which fails on the datagrams without the change to the send queue).
- `/etc/resolv.conf` holds the name servers the host gave.
- `/etc/hosts` names `localhost` (127.0.0.1) and the machine (its first
  address), as the name servers are: the host's word, whatever the image
  has. Without it a resolver asked the name server for `localhost`;
  PostgreSQL, which looks it up at start, waited 10 s for the question
  to time out before it was ready, and then ran without its statistics
  collector. The C kernel failed the lookup at once. The `net` tests
  check that `localhost` is found, in under a second.
- Addresses come from the control channel: static IPv4, no DHCP, no IPv6.
- `idle.poll=MICROSECONDS` on the command line lets an idle CPU stay awake
  before it halts. Off by default.
- `cargo xtask nbench`, `cargo xtask switch` and `run --net-tap`.

Verified on an Apple Silicon Mac at `474d8e3`: `cargo test -p jk-core`
(135 passed), `cargo xtask test --release --arch aarch64` (55 passed),
`--vmm spark --arch aarch64` (48 passed, 7 skipped: the control tests),
`--arch x86_64` under TCG (51 passed, 4 skipped: Spark's fault tests).
On x86_64 with KVM, by the Spark project at `49381ce`: the `net-` and
`unix-` tests pass on Spark and on QEMU; `net-two-machines` hung in 2 of
10 runs on Spark, not explained yet.

Not verified: the changes after `49381ce` on KVM; several queues (not
implemented; Spark offers one); a tap; IPv6.

### B6. Restricted processes (in progress)

Exit criterion: current PostgreSQL unmodified, and zero cost measured
with the capability off. Not met yet.

- `fork` without `exec`, off unless the kernel is started with `fork=N`
  (what the `fork` capability of an image will set, B7): up to N
  processes at once with the first. Without it `fork` is `ENOSYS`, as
  before; at the limit it is `EAGAIN`.
- A copy of the process: its memory is copied when either writes to it,
  its descriptors are the same open files, its signal actions and mask,
  working directory and umask are the parent's.
- `wait4` and `waitid`, `SIGCHLD` with who ended and how,
  `kill` to a process, to a group and to all, `tgkill` across processes,
  `getppid`, `setsid`, `setpgid`, `getpgid`, `getsid`,
  `PR_SET_PDEATHSIG`. A child whose parent ends passes to the first
  process.
- The VM ends when the first process ends, whatever else is running.
- Memory the copies share: `mmap(MAP_SHARED | MAP_ANONYMOUS)`, the
  files of `/dev/shm` (`shm_open`), `memfd_create` and System V
  segments (`shmget`, `shmat`, `shmdt`, `shmctl`). A futex in shared
  memory is one futex for every process that maps it, so semaphores and
  locks that live there work across processes.
- A user and a group per process: `setuid`, `setgid`, `setresuid`,
  `setresgid`, `setreuid`, `setregid`, `setgroups` and what reads them
  back keep real, effective and saved identities, with the rules of
  Linux for who may change to what. Files are created as the caller's
  effective user. `user=UID[:GID]` on the command line starts the program
  as that user (servers that refuse to run as root). File permissions
  are still not enforced.
- `signalfd` reads the signals of the process that reads, so a child
  that inherits the descriptor gets its own.
- Programs linked against shared libraries: the interpreter the program
  names (`PT_INTERP`) is mapped from the image and started with
  `AT_BASE`. Verified with a glibc program that loads `libm` and a
  library through `dlopen` and forks (`dynamic-program`, ARM64 only:
  there is no x86_64 C compiler on the development machine).
- An IPv6 socket with `IPV6_V6ONLY` bound to an IPv6 address leaves the
  IPv4 port of the same number free: a server that opens one socket per
  family got "address in use" on the second.
- `sync_file_range`.
- `scripts/postgres.sh`: the official `postgres:17` image, unmodified,
  as a Burrow disk (`burrow mkfs --from`, files owned by the server's
  user), started with `fork=128 user=999:999`. It checks that the server
  answers, `pgbench` with sixteen clients, a query on four parallel
  workers, and recovery after a power cut under load with the balances
  in agreement. `cargo xtask run` takes `image:/PATH` to start a program
  that is on the disk and `--forward HOST:GUEST` for a port.
- File locks: `flock`, and `fcntl` with `F_SETLK`, `F_SETLKW`,
  `F_GETLK` and the open-file variants (`F_OFD_*`). Before, `flock`
  succeeded without locking and the `fcntl` commands were `EINVAL`.
  A process's record locks go when it closes any descriptor of the file
  or ends; an open file's go with its last descriptor. Not done:
  `EDEADLK`, and exclusion between two opens of a file in a folder of
  the host. Tests `file-locks`, `fork-file-locks` and
  `fork-file-locks-on-one-cpu`; five ways of breaking it (no exclusion,
  nothing freed at a process's end, at `close`, at the last close of an
  open file, nobody woken) each fail them.
- No `vfork`, no `exec`, no stopped processes.

Fixed after the round on x86_64 with KVM (Spark):

- The timer never fired on a CPU that starts with its APIC disabled, as
  every CPU does under Spark, which has no firmware: the timer's entry
  was written before the APIC was enabled and came out masked. Threads
  hung in their first sleep (25 tests). The APIC is enabled first now,
  and a masked entry stops the boot with a message instead of a hang.
  Not reproducible here: QEMU under TCG has no TSC deadline.
- `statfs` and `burrow info` gave a total of inodes below the free ones
  on a file system with few files; `burrow info` panicked on a
  converted image. The total is now the free ones and those in use.
- The suite stopped at the first test program that did not build; such
  a program now fails its own tests. `user/c/dynamic.c` did not build
  with the warnings of Ubuntu's compiler.
- A test of `burrow` depended on the umask of the host.

### B5. Volumes and compatibility (in progress)

Exit criterion: existing TFS volumes readable or migrated without loss,
and `run -v` working on a path the image does not have. Not closed yet:
the tests on x86_64 with KVM are asked for and not back.

- Volumes: the host names a disk by slot or by the label of its file
  system and the path it goes on. Several at once, one inside another.
  Each has its own journal and device number.
- Folders of the host: a 9P2000.L client over virtio-9p. Files,
  directories, links, attributes, `statfs`, `fsync`. Nothing of a folder
  is cached in the guest.
- **A mount point that does not exist is made**, with the directories
  above it, in the VM's own file system.
- A mount that cannot be set up is said on the console and the program
  starts without it.
- Limits of a folder of the host: `mmap` is a private copy made at the
  call and a shared mapping is `ENODEV`; no program is run from one; no
  Unix socket is bound in one; nothing is mounted inside one.
- `cargo xtask run --mount LABEL:/PATH` and `--share HOSTDIR:/PATH[,ro]`;
  `JK_CONSOLE=1` prints the console of the tests that pass.
- `burrow convert TFS IMAGE` copies an image or a volume of the C kernel
  into a Burrow image and verifies the copy against the source, which is
  only read: files and their bytes, holes, symbolic and hard links,
  times, the read-only mark, the label and the UUID. `burrow tfs info`
  and `burrow tfs ls` show what a TFS file system holds. Tested against
  a volume the C `mkfs` made and a file system the C kernel wrote.

Compatibility with the C kernel:

- **A TFS volume is not mounted by this kernel: it is converted first**
  (`burrow convert`), and a converted volume is not read by the C
  kernel. Why: one file system in the kernel, the one B3 measured and
  proved against power cuts. To migrate: convert once, when the image
  that uses the volume moves to this kernel; the TFS file is left as it
  was and is the way back. Not carried, and said by the tool: names of
  unix sockets, and extended attributes (the conversion stops for these
  unless `--drop-attributes`).

- A program that maps a file of a host folder shared (`MAP_SHARED`) gets
  `ENODEV` where the C kernel mapped it. Why: a shared mapping needs
  pages the guest keeps and writes back, and a folder the host or
  another VM can change under them. To migrate: put the file on a
  volume. Whether any of the official images does this is checked in B7.
- Symbolic links in a host folder are resolved in the guest's view, as
  the contract says; a link to an absolute path of the host does not
  lead out of the folder.

### B7. Images and tools (in progress)

Exit criterion: tools (mkfs, dump), the image format and its manifest;
the 41 official images start and pass their tests. Not met yet.

- An image says what it runs: `burrow mkfs --program --arg --env --cwd
  --user --fork` writes a manifest beside the superblock, outside the
  file system, in two copies. The kernel runs it when the host gives no
  program; what the command line says wins, setting by setting. A
  manifest with both copies damaged stops the boot with status 125;
  a directory that cannot be entered, with 126.
- `cargo xtask build` writes `jkernel.boot` beside `jkernel`: the same
  ELF without its debug sections, 1.5 MB instead of 25 MB on ARM64, and
  the build checks that it loads the same segments, bytes and entry.
  It is the file to give a VMM (`jerboad --jerboa-kernel`); `jkernel`
  stays for gdb and for the names of a backtrace. Spark keeps the whole
  kernel file in memory for the machine's life: with `jkernel` a
  machine of the jerboa.dev test app took 68 MB on the host, with
  `jkernel.boot` 44 MB, the C kernel 52 MB (xtask `boot` tests).
- `burrow manifest IMAGE [--json]` prints it; `burrow dump IMAGE DIR`
  writes the tree of an image back into an empty directory, holes,
  modes, times and hard links kept, nothing written outside `DIR`.
- `burrow convert` carries the program, arguments and environment of a
  C kernel image into the manifest of the new one.
- `burrow` builds for Windows, for the daemon that runs there without WSL.
  `burrow mkfs` without `--uuid` takes its random identifier from the
  system's generator there (`ProcessPrng`, as the standard library does)
  instead of `/dev/urandom`, with no new dependency. `burrow dump` stays
  Unix-only and says so on Windows: it writes owners, modes and symlinks.
- `madvise(MADV_FREE)` is `EINVAL`, as in the C kernel and in Linux
  before 4.5; it was the same as `MADV_DONTNEED`, which is what an
  allocator told `EINVAL` uses instead. Redis on ARM64 forks at start to
  test Linux for a bug when `MADV_FREE` exists, and stopped without the
  fork capability.
- `scripts/official.sh`: the official images as the registry publishes
  them, converted with `burrow convert` and run with the `check.sh` of
  each from jerboa-images: ready, exercise, data on a volume across a
  power cut, and a console without crashes or missing calls.
  `cargo xtask run image` runs what the disk's manifest says;
  `--forward HOST:GUEST[/udp]` may be repeated.
- Tests: `image-runs-what-it-says`, `image-command-line-wins`,
  `image-damaged-manifest`, `image-fork-capability` in the suite; the
  manifest's reader in `jk-core` and `fuzz/fuzz_targets/manifest.rs`.

What the first round of official images on ARM64 asked for (22 of 42
passed; these are the reasons of the other 20):

- `AF_NETLINK` sockets of the route family answer `RTM_GETLINK`,
  `RTM_GETADDR` and `RTM_GETROUTE` with the loopback and the VM's
  interfaces, its IPv4 addresses and its default route; requests to
  change anything are `EPERM`. Go's `net.Interfaces` and
  `net.InterfaceAddrs` read them (AdGuard Home). Test `go-interfaces`;
  the codec in `jk-core` and `fuzz/fuzz_targets/netlink.rs`.
- ARM64: a program's read of an identification register
  (`ID_AA64ISAR0_EL1` and the rest of `ID_AA64*`, `MIDR_EL1`) is
  answered, as Linux does and says with `HWCAP_CPUID`, with the
  hardware's value less what the kernel does not enable for programs
  (pointer authentication, SVE, SME, MTE, BTI, MOPS). Go programs that
  use `golang.org/x/sys/cpu` died of `SIGILL` (etcd 3.7, NATS, Loki,
  Traefik, Jaeger, OpenBao and seven more). `AT_HWCAP2` is now in the
  auxiliary vector, and both say the same as the registers.
- `sendfile`, from a file with positions to anything (nginx).
- `pidfd_open`, `pidfd_send_signal` and `waitid(P_PIDFD)` (the
  OpenTelemetry Collector).
- `inotify_init`, `inotify_init1`, `inotify_add_watch` and
  `inotify_rm_watch`, on volumes: names made, removed and renamed in a
  watched directory, attribute changes, writes and closes of a watched
  file, a watched file removed. A folder of the host accepts a watch
  and tells nothing; a directory is not told of writes to its files.
  With no watch the cost is one counter read (PocketBase, AdGuard Home).
- `timer_create`, `timer_settime`, `timer_gettime`, `timer_getoverrun`
  and `timer_delete`, with `SIGEV_SIGNAL`, `SIGEV_THREAD_ID` and
  `SIGEV_NONE`, on the wall and monotonic clocks and on the CPU time of
  the process or the thread. A signal that is still waiting counts the
  expirations after it as overruns. A CPU-time timer looks at the clock
  when it could have expired: never early, late by one look at most
  (HAProxy's watchdog).

Across phases:

- The kernel sends `LOG` on the control channel, with a syslog level,
  for what the operator of a VM must see even when the console is the
  program's: a system call it lacks and a `clone` that asks for a
  process it will not make (warning, 4); a program out of memory, an
  image that cannot run, a disk that cannot be mounted or a file system
  that stopped writing (error, 3). Spark writes them to its standard
  error as `guest: <4> ...`. Test `control-log`; checked by hand under
  Spark on ARM64.
- `xtask` signs a Spark given with `JK_SPARK` with the entitlements of
  the checkout it was built in.
- An image build says which system calls its program makes that the
  kernel does not have. `burrow mkfs` and `convert` read the program's
  code (immediates before `svc`/`syscall`, and the first argument of
  Go's `syscall.Syscall6` and the like, found by symbol table or
  `.gopclntab`) and warn of the calls a program may need; `burrow
  syscalls` lists every call it finds with what the kernel does with
  it. Over the 42 official images on ARM64: every Go program links
  `splice`, `copy_file_range` and the calls of `os/exec`, which are not
  warned of; qdrant makes the `sched_*` family and `setpriority`,
  traefik the xattr calls, `mknodat` and a few more. A dynamically
  linked program's calls are in its C library and are not read. Fuzz
  target `uses`.
- A descriptor argument is read as Linux reads it, an `int`: the low 32
  bits of its register. PostgreSQL 17.12 on x86_64 passes `AT_FDCWD` to
  `openat` without sign-extending it, and the kernel answered `EBADF`,
  so the server stopped at start ("could not open directory
  \"pg_notify\""). Checked by `disk-files` on both architectures and by
  `scripts/postgres.sh --arch x86_64`.
- Boots on Firecracker on x86_64 (1.13 and later, with `--enable-pci`).
  Firecracker has no virtio-console, so on a machine without one the
  control channel runs over virtio-vsock: a stream connection to port
  `0x4a4b4354` of the host, with the same frames (`dev/vsock.rs`; the
  header and the credit of the connection in `jk-core::vsock`, host
  tests and fuzz target `vsock`). A range a VMM placed above 4 GiB is
  kept when it is 64-bit, aligned and clear of RAM: Firecracker puts
  every register block at 256 GiB, which the kernel used to leave
  unused. On x86_64 without the debug exit port the kernel powers off by
  the keyboard controller's reset, which ends Firecracker. `cargo xtask
  test --vmm firecracker` runs the suite there (`$JK_FIRECRACKER` or
  `firecracker` on the path), without the tests of the user network,
  the switch, 9p and the balloon, which Firecracker does not have. Not
  on ARM64: Firecracker's machine there loads a Linux `Image`, takes
  message-signalled interrupts through an ITS and has a 16550 for a
  console, none of which the kernel has.
  Checked on ARM64 that nothing else changed (Spark 70/0/8, QEMU
  74/0/4). First run on Firecracker 1.17 with KVM at `72d3019`: 34
  passed, 32 failed, 12 skipped. Every failure was one cause: the
  driver told the device ACKNOWLEDGE and DRIVER in one write, which
  Firecracker refuses, and the device stayed in reset with no disk and
  no control channel. The status now goes one bit at a time and is read
  back after each step, and a device that does not take one is given
  up. Copying a device's configuration space no longer reads the data
  window of its `VIRTIO_PCI_CAP_PCI_CFG` capability, which reaches the
  device's registers and made Firecracker warn. Again at `193f84d`: 57
  passed, 13 failed, 8 skipped. Firecracker takes one piece of data per
  disk request and does not say so (no `VIRTIO_BLK_F_SEG_MAX`): a
  request of several pages was refused and the program got EIO. The
  driver now reads `seg_max` when the device offers it and sends one
  piece otherwise, as Linux does; Spark (254) and QEMU are unchanged.
  The `disk` test no longer expects the contract's slot 8, which
  Firecracker numbers 1. Run again by the Spark project at `307ddef` on
  an EC2 m7i-flex.large (x86_64, KVM, Firecracker 1.17.0): Firecracker
  70 passed, 0 failed, 8 skipped (the harness's networks, 9p, the
  balloon and a dynamic program without its loader), QEMU 72/0/6, Spark
  69/0/9; the daemon runs, stops and restarts a program with a volume on
  both monitors (`contract/results/fc-x86_64-kvm-307ddef/`).
- Free page reporting. With a virtio-balloon that offers it (slot 4 of
  the contract; Spark with `memory_reclaim`, QEMU with
  `free-page-reporting=on`), the kernel tells the host about free blocks
  of 2 MiB and more two seconds after they are freed, and the host drops
  the memory behind them. The buddy allocator keeps reported blocks apart
  and hands them out last (`take_unreported`, `put_reported`, tests and
  the model test in `buddy.rs`); a request takes at most half of the free
  memory. An unmap now frees the page tables it empties: before, they
  kept a frame in every 2 MiB of memory a program had freed, and nothing
  was large enough to report. The shutdown says `memory: N MiB reported
  free to the host`. Test `mem-reporting` (program `reclaim`): memory in
  use keeps its contents while the kernel reports, memory freed and taken
  again reads as zeros, and the kernel reports at least what the program
  freed; on ARM64 under QEMU and Spark. `xtask` gives every VM the
  balloon, so the whole suite runs with the reporter on.
- Fixed: a page freed beside reported memory merged with it into a fresh
  block of up to 4 MiB. Fresh blocks are handed out first, so the next
  allocations landed on memory the host had dropped and faulted it back
  in, and two seconds later the whole block was reported again. A busy
  program ran on refaulted memory: iperf3 between two VMs on Spark fell
  from 9.7 to about 7 Gbit/s within three seconds, and kept 9.4 with
  reporting off. Fresh and reported blocks no longer merge; memory freed
  is handed out again before reported memory and reported once a whole
  2 MiB block of it is free. iperf3 now holds 9.1 to 9.6 Gbit/s, the C
  kernel 9.6 (host tests
  `pages_freed_beside_reported_memory_do_not_make_it_fresh` and
  `a_block_reported_stays_apart_from_a_fresh_buddy`).
- What that found in the official images, now in the kernel: the
  `sched_*` family (`sched_setscheduler`, `sched_getscheduler`,
  `sched_setparam`, `sched_getparam`, `sched_get_priority_max` and
  `_min`), which check and keep the policy and priority per process and
  tell them back, with `SCHED_RESET_ON_FORK`; `getpriority` and
  `setpriority`, which keep the nice value (a copy made by fork keeps
  it); and the twelve extended-attribute calls, which answer as a file
  system without attributes does: an empty list, and `EOPNOTSUPP` for
  the rest once the file is found. None changes how threads are
  scheduled. qdrant's build no longer warns of anything. Checks in
  `conform` and `forks`. 225 calls: 124 full, 89 partial, 12 stubs.

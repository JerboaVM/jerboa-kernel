# Changelog

What the kernel can do, by roadmap phase. "Verified" names the command that
shows it; anything not run on a platform is listed as such.

## Unreleased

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

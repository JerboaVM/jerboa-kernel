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
- `burrow`, a host tool (`tools/burrow`) that makes an image from a
  directory, checks one and reads one, with the kernel's own file system
  code. With a fixed UUID and time the image is a function of its inputs.
- The test driver starts VMs on Spark as well as on QEMU (`--vmm`), and
  attaches disks (`--disk`).

Verified on an Apple Silicon Mac: `cargo test -p jk-core` (85 passed) and
`cargo test -p burrow` (5 passed); the
randomized crash tests with 700 seeds (`BURROW_SOAK=700 cargo test -p
jk-core burrow`, 29 passed in 388 s; soaks of 150 and 400 seeds each found
a bug that the default run did not, both fixed and described in
`burrow/tests.rs`); `cargo xtask test` (45 passed, 3 skipped: glibc on
x86_64), where the disk tests run on QEMU for x86_64 (TCG) and on Spark for
ARM64 (HVF); and the whole ARM64 suite on Spark, `cargo xtask test --arch
aarch64 --vmm spark` (24 passed), which B2 had left unverified.

Not verified: devices on ARM64 under QEMU, which cannot work there (its
`virt` machine has no message-signalled interrupts under HVF), x86_64 on
Spark and with hardware virtualization, and a device that returns errors
or breaks the queue's rules against the real driver (the queue's part is
tested on the host).

Not done: the kernel's file layer and page cache, the control channel,
boot from disk, fuzz targets for the format, and every measurement against the C kernel.

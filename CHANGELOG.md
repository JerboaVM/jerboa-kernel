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

Known limits, to be lifted in the phase named:

- The program is passed in memory by the test driver; there is no block
  device or file system (B3).
- No control channel: the exit status is printed as `jk: exit N` (B3).
- One thread per program; no signals, futex, epoll or vDSO (B2).
- Random numbers are not cryptographically secure, and the program's
  address space is not randomized (B2).

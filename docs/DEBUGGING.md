# Debugging the kernel

Three tools, all available from the first phase: a debugger, traces and a
state dump.

## A debugger

```bash
cargo xtask run --gdb hello-std one two          # ARM64 on an Apple Silicon Mac
cargo xtask run --arch x86_64 --gdb hello-std
```

The VM stops before its first instruction and waits on `127.0.0.1:1234`.
In another terminal:

```bash
lldb target/aarch64-unknown-none-softfloat/debug/jkernel -o 'gdb-remote 127.0.0.1:1234'
# or
gdb target/aarch64-unknown-none-softfloat/debug/jkernel -ex 'target remote 127.0.0.1:1234'
```

For x86_64 the kernel is `target/x86_64-unknown-none/debug/jkernel`.

- Use hardware breakpoints (`breakpoint set --hardware -n jk_kernel::main` in
  lldb, `hbreak` in gdb). Under Hypervisor.framework a software breakpoint
  set before the kernel has mapped itself is lost.
- The kernel is built with full debug information and frame pointers, in
  debug and in release, so `bt` shows source lines and inlined frames.
- Each virtual CPU is a thread: `thread list`, `thread select 2`.
- The early boot code runs at physical addresses; symbols apply from
  `jk_hal_start` on.

Verified with lldb on QEMU 11 with HVF (ARM64) and TCG (x86_64): attach,
hardware breakpoint in `jk_kernel::start_program`, backtrace with source
lines, continue to exit.

## Traces

Kernel options go on the command line, before the program's arguments:

```bash
cargo xtask run --append 'trace=syscall,echo' hello-std
```

| Option | Effect |
|---|---|
| `trace=CLASS[,CLASS...]` | Record events of these classes: `sched`, `syscall`, `mm`, `irq`, `proc`, or `all` |
| `echo` (inside `trace=`) | Also print each event on the console as it happens |
| `dump` | Print the kernel state when the program ends |
| `profile=HZ` | Sample where every CPU is that many times a second and print the counts at the end (see Profiles) |
| `idle.poll=MICROSECONDS` | Let an idle CPU stay awake up to that long before it halts (`docs/DESIGN.md`, Scheduling) |
| `env.KEY=VALUE` | Add a variable to the program's environment |
| `selftest=panic` | Panic instead of starting the program (used by the test suite) |

Events go to a ring per CPU, so tracing does not serialize the CPUs and can
stay on while chasing a race. The rings are printed by the state dump.
Without `echo`, a trace costs one branch when its class is off.

A system call the kernel does not implement returns `ENOSYS` and is logged
once per call number as `unimplemented system call N`.

## Profiles

Where the time goes, on any machine the kernel runs on:

```bash
cargo xtask run --release --append 'profile=4000' --disk disk.img fbench /work 100 > console.log
cargo xtask profile --release < console.log
```

The kernel's timer interrupts each CPU `HZ` times a second and counts the
address it was at; at the end it prints `profile: ADDRESS COUNT` lines,
and `cargo xtask profile` adds them up by function for the kernel built
with the same options (`--arch`, `--release`). The console can come from
anywhere: a run on another machine or another VMM gives the same lines.

- Time in the program is one line, `(the program)`.
- A halted CPU is counted in `idle_loop`: that share is waiting, for a
  device or for work.
- Code that runs with interrupts off is counted where they come on again.
- Sampling costs an interrupt each time: the figures of a profiled run
  are not the ones to publish.

## The console of a test

`JK_CONSOLE=1 cargo xtask test --filter NAME` prints the console of every
test that passes too, not only of those that fail: the way to see what a
test did, and that it did it.

## State dump

Printed on a kernel panic, and at exit with `dump`: frames in use, heap
usage, what each CPU runs and has queued, how often it switched thread,
halted (and for how long), wrote its timer and interrupted another CPU,
what each network card sent and received with its interrupts and
notifications to the device, and the trace rings. A program
killed by a fault prints its mappings and where its heap ends, like
`/proc/self/maps`.

## Panics

```
KERNEL PANIC on cpu 0: panicked at crates/kernel/src/lib.rs:83:9:
self-test: panic requested on the command line
  at 0xffffffff8012925c  core::panicking::panic_fmt+0x2c
  at 0xffffffff8010c0d9  jk_kernel::main+0x3c9
  at 0xffffffff8010a049  jk_main+0x9
  at 0xffffffff80123af9  jk_hal_start+0x789
---- kernel state ----
...
jk: exit 255
```

The kernel prints addresses only: it carries no symbol table. `cargo xtask
run` and a failing `cargo xtask test` add the names. For a log saved
elsewhere:

```bash
cargo xtask symbolize --arch x86_64 < console.log
```

It must be the same kernel build that produced the log.

A panic stops the other CPUs, prints the backtrace and the state once, and
powers the VM off with status 255. A second panic while reporting the first
prints its message only; a third powers off at once.

//! The test suite: VMs booted under QEMU or Spark and judged by what a user
//! would see, their console output and exit status.

use std::time::Duration;

use crate::qemu::{Vm, Vmm};
use crate::symbols::Symbols;
use crate::{Arch, Options, build_kernel, build_program, root};

struct Test {
    name: &'static str,
    /// The program to run; empty for a test the kernel runs by itself.
    program: &'static str,
    /// Kernel options.
    append: &'static str,
    /// Arguments after the program's name.
    args: &'static [&'static str],
    smp: u32,
    /// The size of an empty disk to attach; 0 for none.
    disk_mib: u32,
    exit: i32,
    /// Text no line of the console may contain.
    reject: &'static [&'static str],
    /// Lines the console must contain, in this order.
    expect: &'static [&'static str],
}

const TESTS: &[Test] = &[
    Test {
        name: "raw-hello",
        program: "hello-raw",
        append: "",
        args: &["one", "two"],
        smp: 4,
        disk_mib: 0,
        exit: 14,
        reject: &[],
        expect: &[
            "Hello from user mode (raw system calls)",
            "arg: hello-raw",
            "arg: one",
            "arg: two",
            "raw: ok",
        ],
    },
    Test {
        name: "raw-hello-one-cpu",
        program: "hello-raw",
        append: "",
        args: &[],
        smp: 1,
        disk_mib: 0,
        exit: 0,
        reject: &[],
        expect: &["1 of 1 CPUs online", "raw: ok"],
    },
    Test {
        name: "std-hello",
        program: "hello-std",
        append: "env.GREETING=hola",
        args: &["one"],
        smp: 4,
        disk_mib: 0,
        exit: 1,
        reject: &[],
        expect: &[
            "4 of 4 CPUs online",
            "Hello from user mode (Rust std on musl)",
            "arg 0: hello-std",
            "arg 1: one",
            "env GREETING=hola",
            "heap: 4096 pages touched, checksum 522240, 10000 entries",
            "float: 671.462947",
            "std: ok",
        ],
    },
    Test {
        name: "std-threads",
        program: "threads",
        append: "",
        args: &[],
        smp: 4,
        disk_mib: 0,
        exit: 0,
        reject: &[],
        expect: &[
            "ok: a mutex under contention loses no update",
            "ok: floating point state is per thread",
            "ok: a condition variable delivers every item once",
            "ok: a timed wait times out",
            "ok: 400 short-lived threads come and go",
            "threads: ok",
        ],
    },
    Test {
        name: "std-threads-one-cpu",
        program: "threads",
        append: "",
        args: &[],
        smp: 1,
        disk_mib: 0,
        exit: 0,
        reject: &[],
        expect: &["threads: ok"],
    },
    Test {
        name: "std-signals",
        program: "signals",
        append: "",
        args: &[],
        smp: 4,
        disk_mib: 0,
        exit: 0,
        reject: &[],
        expect: &[
            "ok: floating point survives a handler",
            "ok: the handler ran on the alternate stack",
            "ok: the faulting instruction ran again",
            "ok: a timer signal interrupts nanosleep",
            "ok: with SA_RESTART the read goes on and gets the byte",
            "signals: ok",
        ],
    },
    Test {
        name: "std-signals-one-cpu",
        program: "signals",
        append: "",
        args: &[],
        smp: 1,
        disk_mib: 0,
        exit: 0,
        reject: &[],
        expect: &["signals: ok"],
    },
    // A signal nobody handles ends the program with 128 + its number.
    Test {
        name: "std-signals-fatal",
        program: "signals",
        append: "",
        args: &["--die"],
        smp: 2,
        disk_mib: 0,
        exit: 143,
        reject: &[],
        expect: &["signals: sending SIGTERM to myself"],
    },
    Test {
        name: "std-signals-segv",
        program: "signals",
        append: "",
        args: &["--segv"],
        smp: 2,
        disk_mib: 0,
        exit: 139,
        reject: &[],
        expect: &["signals: reading a bad address"],
    },
    Test {
        name: "std-events",
        program: "events",
        append: "",
        args: &[],
        smp: 4,
        disk_mib: 0,
        exit: 0,
        reject: &[],
        expect: &[
            "ok: a megabyte crosses a pipe intact, then end of file",
            "ok: a periodic timer counts the periods missed",
            "ok: edge-triggered: reported once",
            "ok: a sleeping epoll_wait is woken by another thread",
            "ok: select: both ends are ready",
            "events: ok",
        ],
    },
    Test {
        name: "std-events-one-cpu",
        program: "events",
        append: "",
        args: &[],
        smp: 1,
        disk_mib: 0,
        exit: 0,
        reject: &[],
        expect: &["events: ok"],
    },
    // Every system call at its edges: wrong arguments, bad addresses,
    // limits. The program prints each check; one line says how many failed.
    Test {
        name: "std-conform",
        program: "conform",
        append: "",
        args: &[],
        smp: 2,
        disk_mib: 0,
        exit: 0,
        reject: &[],
        expect: &[
            "ok: layout: the stack and the mappings move from boot to boot",
            "checks, 0 failed",
        ],
    },
    Test {
        name: "std-conform-fixed-layout",
        program: "conform",
        append: "aslr=off",
        args: &["--fixed-layout"],
        smp: 2,
        disk_mib: 0,
        exit: 0,
        reject: &[],
        expect: &[
            "ok: layout: aslr=off puts the stack and the mappings where they always were",
            "checks, 0 failed",
        ],
    },
    // The clock is read through the vDSO: with every system call echoed
    // on the console, none of them may be a clock call.
    Test {
        name: "std-vdso",
        program: "conform",
        append: "trace=syscall,echo",
        args: &["--clock-only"],
        smp: 2,
        disk_mib: 0,
        exit: 0,
        reject: &["clock_gettime(", "gettimeofday("],
        expect: &["clock: read 3000 times without going back"],
    },
    Test {
        name: "go-vdso",
        program: "go-hello",
        append: "trace=syscall,echo env.GREETING=hola",
        args: &[],
        smp: 2,
        disk_mib: 0,
        exit: 7,
        reject: &["clock_gettime(", "gettimeofday("],
        expect: &["go: ok"],
    },
    Test {
        name: "glibc-hello",
        program: "hello-glibc",
        append: "env.GREETING=hola",
        args: &["one", "two"],
        smp: 2,
        disk_mib: 0,
        exit: 2,
        reject: &[],
        expect: &[
            "Hello from user mode (C on glibc)",
            "arg 1: one",
            "arg 2: two",
            "GREETING=hola",
            "glibc: ok",
        ],
    },
    Test {
        name: "glibc-threads",
        program: "threads-glibc",
        append: "",
        args: &[],
        smp: 4,
        disk_mib: 0,
        exit: 0,
        reject: &[],
        expect: &[
            "ok: a condition variable delivers every item once",
            "ok: the signal interrupted that thread's sleep",
            "ok: a cancelled thread ends as cancelled",
            "ok: a robust mutex reports that its owner died",
            "glibc-threads: ok",
        ],
    },
    Test {
        name: "glibc-threads-one-cpu",
        program: "threads-glibc",
        append: "",
        args: &[],
        smp: 1,
        disk_mib: 0,
        exit: 0,
        reject: &[],
        expect: &["glibc-threads: ok"],
    },
    // The Go runtime is the test: threads, futexes, preemption by signal
    // on an alternate stack, epoll and the garbage collector.
    Test {
        name: "go-hello",
        program: "go-hello",
        append: "env.GREETING=hola",
        args: &[],
        smp: 4,
        disk_mib: 0,
        exit: 7,
        reject: &[],
        expect: &[
            "ok: channels deliver every item once",
            "ok: timers fire while every CPU is busy",
            "ok: the collector ran and gave memory back",
            "ok: a goroutine blocked on a pipe is woken",
            "ok: a nil dereference becomes a recoverable panic",
            "go: ok",
        ],
    },
    Test {
        name: "go-hello-one-cpu",
        program: "go-hello",
        append: "env.GREETING=hola",
        args: &[],
        smp: 1,
        disk_mib: 0,
        exit: 7,
        reject: &[],
        expect: &["go: ok"],
    },
    // The disk driver against a real device: interrupts, several CPUs at
    // once, flush and discard. On ARM64 it runs on Spark.
    Test {
        name: "disk",
        program: "",
        append: "selftest=disk",
        args: &[],
        smp: 4,
        disk_mib: 64,
        exit: 0,
        reject: &["FAIL"],
        expect: &[
            "disk 0: slot 8, 64 MiB",
            "selftest disk: ok (131072 sectors",
        ],
    },
    Test {
        name: "disk-one-cpu",
        program: "",
        append: "selftest=disk",
        args: &[],
        smp: 1,
        disk_mib: 64,
        exit: 0,
        reject: &["FAIL"],
        expect: &["selftest disk: ok"],
    },
    // A program that faults must end as it would on Linux, 128 + SIGSEGV,
    // and take the VM down with it instead of hanging.
    Test {
        name: "raw-fault",
        program: "hello-raw",
        append: "",
        args: &["--fault"],
        smp: 2,
        disk_mib: 0,
        exit: 139,
        reject: &[],
        expect: &["fatal Page"],
    },
    // A kernel panic must say where it happened, dump the kernel's state
    // and stop the VM with a failure instead of hanging.
    Test {
        name: "kernel-panic",
        program: "hello-raw",
        append: "selftest=panic",
        args: &[],
        smp: 4,
        disk_mib: 0,
        exit: 255,
        reject: &[],
        expect: &[
            "KERNEL PANIC on cpu 0",
            "self-test: panic requested",
            "  at 0x",
            "jk: exit 255",
        ],
    },
];

/// Whether `expect` appears in `console` in order, each on a line of its own
/// or inside one (kernel lines carry a time stamp).
fn missing<'a>(console: &[String], expect: &[&'a str]) -> Option<&'a str> {
    let mut lines = console.iter();
    expect
        .iter()
        .find(|want| !lines.any(|l| l.contains(**want)))
        .copied()
}

pub fn run(o: &Options) -> Result<u8, String> {
    let (mut passed, mut failed, mut skipped) = (0, 0, 0);
    for &arch in &o.archs {
        let kernel = build_kernel(arch, o.release)?;
        // Emulated x86_64 on an ARM64 host is an order of magnitude slower.
        let timeout = Duration::from_secs(if arch == Arch::host() { 30 } else { 120 });
        for t in TESTS.iter().filter(|t| {
            o.filter
                .as_ref()
                .is_none_or(|f| t.name.contains(f.as_str()))
        }) {
            let label = format!("{:8} {}", arch.name(), t.name);
            let vmm = match Vmm::choose(o.vmm, arch, t.disk_mib > 0) {
                Ok(vmm) => vmm,
                Err(why) => {
                    println!("SKIP  {label}: {why}");
                    skipped += 1;
                    continue;
                }
            };
            let payload = if t.program.is_empty() {
                None
            } else {
                let Some(payload) = build_program(arch, t.program)? else {
                    println!(
                        "SKIP  {label}: the compiler for {} is not installed",
                        t.program
                    );
                    skipped += 1;
                    continue;
                };
                Some(payload)
            };
            let mut argv = Vec::new();
            if payload.is_some() {
                argv.push(t.program.to_string());
                argv.extend(t.args.iter().map(|a| a.to_string()));
            }
            // An empty disk of the test's own, sparse, gone when it ends.
            let mut disks = Vec::new();
            if t.disk_mib > 0 {
                let dir = root().join("target").join("xtask");
                let path = dir.join(format!("{}-{}.img", arch.name(), t.name));
                std::fs::create_dir_all(&dir)
                    .and_then(|()| std::fs::File::create(&path))
                    .and_then(|f| f.set_len(u64::from(t.disk_mib) << 20))
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                disks.push(path);
            }
            let on_qemu = matches!(vmm, Vmm::Qemu);
            let vm = Vm {
                arch,
                vmm: &vmm,
                kernel: &kernel,
                payload: payload.as_deref(),
                disks: &disks,
                smp: t.smp,
                mem_mib: 256,
                append: t.append,
                args: &argv,
                gdb: false,
            };
            let out = vm.boot(Some(timeout), |_| {});
            for disk in &disks {
                let _ = std::fs::remove_file(disk);
            }
            let out = out?;
            let problem = if out.timed_out {
                Some(format!("no exit after {} s", timeout.as_secs()))
            } else if out.guest_exit != Some(t.exit) {
                Some(format!(
                    "exit status {:?}, expected {}",
                    out.guest_exit, t.exit
                ))
            } else if on_qemu
                && arch == Arch::X86_64
                && out.qemu_exit != Some(((t.exit & 0x7f) << 1) | 1)
            {
                // isa-debug-exit: QEMU exits with (value << 1) | 1.
                Some(format!(
                    "QEMU exit status {:?} does not carry the guest's {}",
                    out.qemu_exit, t.exit
                ))
            } else if let Some(bad) = t
                .reject
                .iter()
                .find(|bad| out.console.iter().any(|l| l.contains(**bad)))
            {
                Some(format!("console has {bad:?}"))
            } else {
                missing(&out.console, t.expect).map(|want| format!("console lacks {want:?}"))
            };
            match problem {
                None => {
                    println!("PASS  {label}  ({:.2} s)", out.elapsed.as_secs_f64());
                    passed += 1;
                }
                Some(why) => {
                    println!("FAIL  {label}: {why}");
                    let symbols = Symbols::load(&kernel).ok();
                    for line in &out.console {
                        println!(
                            "    | {}",
                            symbols.as_ref().map_or(line.clone(), |s| s.annotate(line))
                        );
                    }
                    failed += 1;
                }
            }
        }
    }
    println!("{passed} passed, {failed} failed, {skipped} skipped");
    Ok(if failed == 0 { 0 } else { 1 })
}

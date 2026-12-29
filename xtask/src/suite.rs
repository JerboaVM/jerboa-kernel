//! The test suite: VMs booted under QEMU or Spark and judged by what a user
//! would see, their console output and exit status.

use std::path::Path;
use std::time::Duration;

use crate::control::{self, Host, Say};
use crate::netpeer::{self, Card, Net};
use crate::powercut;
use crate::qemu::{Vm, Vmm, VmmKind};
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
    /// The memory of the VM, in MiB.
    mem_mib: u32,
    /// The size of an empty disk to attach; 0 for none.
    disk_mib: u32,
    /// Boot from a disk instead of from memory: an image with the program
    /// in `/bin` and a few files to find. Afterwards the image is checked
    /// from the host.
    root: bool,
    exit: i32,
    /// Text no line of the console may contain.
    reject: &'static [&'static str],
    /// Lines the console must contain, in this order.
    expect: &'static [&'static str],
    /// The host's end of the control channel, for a test of it.
    control: Option<&'static Host>,
    /// Other statuses that are as good as `exit`, where which of them it
    /// is depends on something the test does not decide.
    exit_or: &'static [i32],
    /// What a device is to do wrong, as Spark's `--fault` takes it; empty
    /// for nothing. Such a test runs on Spark, which is who can.
    fault: &'static str,
    /// What the test asks of the network.
    net: Net,
    /// Volumes to mount, as `(label, path in the guest)`: each a disk
    /// of its own with `seed.txt` in it, which holds the label. The
    /// images are checked from the host afterwards.
    mounts: &'static [(&'static str, &'static str)],
    /// Folders of the host to mount, as `(tag, path in the guest,
    /// read-only)`: each a directory made for the test, with what
    /// `share_folder` puts in it. They are checked afterwards.
    shares: &'static [(&'static str, &'static str, bool)],
}

const TESTS: &[Test] = &[
    Test {
        name: "mem-reporting",
        program: "reclaim",
        append: "",
        args: &["160"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["memory balloon:"],
        expect: &[
            "ok: memory in use is not taken while the kernel reports what is free",
            "ok: memory freed and taken again reads as zeros",
            "ok: and holds what is written to it",
            "reclaim: ok",
            "memory: ",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "raw-hello",
        program: "hello-raw",
        append: "",
        args: &["one", "two"],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 14,
        reject: &[],
        expect: &[
            "Hello from user mode (raw system calls)",
            "arg: hello-raw",
            "arg: one",
            "arg: two",
            "raw: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "raw-hello-one-cpu",
        program: "hello-raw",
        append: "",
        args: &[],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &[],
        expect: &["1 of 1 CPUs online", "raw: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "std-hello",
        program: "hello-std",
        append: "env.GREETING=hola",
        args: &["one"],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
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
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "std-threads",
        program: "threads",
        append: "",
        args: &[],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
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
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "std-threads-one-cpu",
        program: "threads",
        append: "",
        args: &[],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &[],
        expect: &["threads: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "std-signals",
        program: "signals",
        append: "",
        args: &[],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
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
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "std-signals-one-cpu",
        program: "signals",
        append: "",
        args: &[],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &[],
        expect: &["signals: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // A signal nobody handles ends the program with 128 + its number.
    Test {
        name: "std-signals-fatal",
        program: "signals",
        append: "",
        args: &["--die"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 143,
        reject: &[],
        expect: &["signals: sending SIGTERM to myself"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "std-signals-segv",
        program: "signals",
        append: "",
        args: &["--segv"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 139,
        reject: &[],
        expect: &["signals: reading a bad address"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "std-events",
        program: "events",
        append: "",
        args: &[],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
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
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "std-events-one-cpu",
        program: "events",
        append: "",
        args: &[],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &[],
        expect: &["events: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // Every system call at its edges: wrong arguments, bad addresses,
    // limits. The program prints each check; one line says how many failed.
    Test {
        name: "std-conform",
        program: "conform",
        append: "",
        args: &[],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &[],
        expect: &[
            "ok: layout: the stack and the mappings move from boot to boot",
            "checks, 0 failed",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "std-conform-fixed-layout",
        program: "conform",
        append: "aslr=off",
        args: &["--fixed-layout"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &[],
        expect: &[
            "ok: layout: aslr=off puts the stack and the mappings where they always were",
            "checks, 0 failed",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // The clock is read through the vDSO: with every system call echoed
    // on the console, none of them may be a clock call.
    Test {
        name: "std-vdso",
        program: "conform",
        append: "trace=syscall,echo",
        args: &["--clock-only"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["clock_gettime(", "gettimeofday("],
        expect: &["clock: read 3000 times without going back"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "go-vdso",
        program: "go-hello",
        append: "trace=syscall,echo env.GREETING=hola",
        args: &[],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 7,
        reject: &["clock_gettime(", "gettimeofday("],
        expect: &["go: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "glibc-hello",
        program: "hello-glibc",
        append: "env.GREETING=hola",
        args: &["one", "two"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 2,
        reject: &[],
        expect: &[
            "Hello from user mode (C on glibc)",
            "arg 1: one",
            "arg 2: two",
            "GREETING=hola",
            "glibc: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "glibc-threads",
        program: "threads-glibc",
        append: "",
        args: &[],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &[],
        expect: &[
            "ok: a condition variable delivers every item once",
            "ok: the signal interrupted that thread's sleep",
            "ok: a cancelled thread ends as cancelled",
            "ok: a robust mutex reports that its owner died",
            "glibc-threads: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "glibc-threads-one-cpu",
        program: "threads-glibc",
        append: "",
        args: &[],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &[],
        expect: &["glibc-threads: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // The Go runtime is the test: threads, futexes, preemption by signal
    // on an alternate stack, epoll and the garbage collector.
    Test {
        name: "go-hello",
        program: "go-hello",
        append: "env.GREETING=hola",
        args: &[],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 7,
        // What Go asks of the kernel at start is all there.
        reject: &["unimplemented system call"],
        expect: &[
            "ok: channels deliver every item once",
            "ok: timers fire while every CPU is busy",
            "ok: the collector ran and gave memory back",
            "ok: a goroutine blocked on a pipe is woken",
            "ok: a nil dereference becomes a recoverable panic",
            "go: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // Route netlink, as Go reads the machine's interfaces and addresses.
    Test {
        name: "go-interfaces",
        program: "go-hello",
        append: "env.GREETING=hola",
        args: &["interfaces"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 7,
        // What Go asks of the kernel at start is all there.
        reject: &["unimplemented system call"],
        expect: &[
            "ok: the interfaces can be listed",
            "ok: the first is the loopback, up",
            "ok: the second is the card, with its hardware address",
            "ok: the card has the address the host gave",
            "ok: every address of the machine",
            "ok: an interface by its name",
            "go: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::Echo,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "go-hello-one-cpu",
        program: "go-hello",
        append: "env.GREETING=hola",
        args: &[],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 7,
        // What Go asks of the kernel at start is all there.
        reject: &["unimplemented system call"],
        expect: &["go: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // The disk driver against a real device: interrupts, several CPUs at
    // once, flush and discard. On ARM64 it runs on Spark.
    Test {
        name: "disk",
        program: "",
        append: "selftest=disk",
        args: &[],
        smp: 4,
        mem_mib: 256,
        disk_mib: 64,
        root: false,
        exit: 0,
        reject: &["FAIL"],
        expect: &[
            // "disk 0: slot 8, 64 MiB" on the contract's machines;
            // Firecracker numbers its devices from 1.
            ", 64 MiB",
            "selftest disk: ok (131072 sectors",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "disk-one-cpu",
        program: "",
        append: "selftest=disk",
        args: &[],
        smp: 1,
        mem_mib: 256,
        disk_mib: 64,
        root: false,
        exit: 0,
        reject: &["FAIL"],
        expect: &["selftest disk: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // Booting from a disk, and everything a program does with files. The
    // host then checks the image and reads what the guest left in it.
    Test {
        name: "disk-hello",
        program: "hello-std",
        append: "env.GREETING=hola",
        args: &["one"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 1,
        reject: &[],
        expect: &[
            "/ is disk 0",
            "arg 0: /bin/hello-std",
            "arg 1: one",
            "std: ok",
            // A disk only read is not flushed at the stop: on Spark that
            // is a full sync of the host's file, 20 ms of every start.
            " writes, 0 flushes",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // An image that says what it runs: the program, its arguments (one
    // with a space, which no command line carries), its environment, the
    // directory and the user. The command line adds to the environment
    // and wins where both speak.
    Test {
        name: "image-runs-what-it-says",
        program: "hello-std",
        append: "env.GREETING=hola env.EXTRA=1",
        args: &[
            "@image",
            "@cwd=/fixture",
            "@user=999:998",
            "@env=GREETING=from the image",
            "@env=KEPT=yes",
            "one",
            "two words",
        ],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 2,
        reject: &["KERNEL PANIC", "panicked", "arg 3", "from the image"],
        expect: &[
            "arg 0: /bin/hello-std",
            "arg 1: one",
            "arg 2: two words",
            "user 999:998",
            "cwd /fixture",
            "env EXTRA=1",
            "env GREETING=hola",
            "env KEPT=yes",
            "std: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "image-command-line-wins",
        program: "hello-std",
        append: "user=5:6",
        args: &[
            "@image-beside",
            "@user=999:998",
            "@cwd=/fixture",
            "@env=KEPT=yes",
            "from",
            "the",
            "image",
        ],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 1,
        reject: &["KERNEL PANIC", "panicked", "arg 2", "arg 1: from"],
        expect: &[
            "arg 0: /bin/hello-std",
            "arg 1: beside",
            "user 5:6",
            "cwd /fixture",
            "env KEPT=yes",
            "std: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "image-damaged-manifest",
        program: "hello-std",
        append: "",
        args: &["@image-damaged", "one"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 125,
        reject: &["KERNEL PANIC", "panicked", "Hello from user mode"],
        expect: &["the image's manifest cannot be read"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "image-fork-capability",
        program: "forks",
        append: "",
        args: &["@image", "@fork=64", "@user=70:71", "/work"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked", "FAILED"],
        expect: &[
            "forks: what the copy writes the parent does not see",
            "forks: the files it makes are its own",
            "forks: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "disk-files",
        program: "files",
        append: "",
        args: &[],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["FAIL"],
        expect: &[
            "ok: a file put in the image by the host is read",
            "ok: eight megabytes come back as written",
            "ok: a mapped file shows the file's bytes",
            "ok: a write to a private mapping stays in the mapping",
            "ok: a read into a mapping of the file read from",
            "ok: a write from a mapping onto the file it maps",
            "ok: a shared mapping follows the file",
            "ok: a mapping of a file moved and made longer",
            "ok: and shorter",
            "ok: a read into a mapping past the end of its file is EFAULT",
            "ok: touching a mapping past the end of its file is SIGBUS",
            "ok: four threads read one mapping",
            "ok: a write to a shared mapping is a write to the file",
            "ok: a read into a shared mapping changes its file",
            "ok: a shared mapping is written to again after msync",
            "ok: a hole mapped shared is written both ways",
            "ok: a page cut off from under a mapping is SIGBUS, then zeros",
            "ok: a file open only to read is not mapped shared to write",
            "ok: the running program cannot be opened for writing",
            "ok: a rename replaces what had the name",
            "ok: an open file outlives its name",
            "ok: AT_FDCWD in the low 32 bits of the register is the working directory",
            "ok: a directory descriptor with the high bits set is that descriptor",
            "ok: it is told of a file and a directory made, a rename and two removals, in order",
            "ok: a write and a close of the file are told to its watch",
            "ok: the working directory has a path",
            "ok: appends from four threads never overlap",
            "files: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "disk-files-one-cpu",
        program: "files",
        append: "",
        args: &[],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["FAIL"],
        expect: &["files: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // The control channel, with the harness as the host. What the VMM
    // configures reaches the program: the environment over what the
    // command line gave, the host name and the time.
    Test {
        name: "control-config",
        program: "ctl",
        append: "env.GREETING=old env.KEEP=yes",
        args: &[],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 3,
        reject: &["FAIL", "control:"],
        expect: &[
            "env GREETING=hola",
            "env KEEP=yes",
            "env ADDED=by the host",
            "host burrow-7",
            "clock 10000000xx",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: Some(&Host {
            answers: true,
            hostname: "burrow-7",
            env: &[("GREETING", "hola"), ("ADDED", "by the host")],
            time: 1_000_000_000,
            steps: &[],
            heard: &[
                "Hello { version: 1, features: 1, kernel: \"Jerboa kernel",
                "Ready",
                "Exit(3)",
            ],
        }),
    },
    // What an operator must see reaches the host as LOG, with its level:
    // here a system call the kernel lacks, a warning.
    Test {
        name: "control-log",
        program: "ctl",
        append: "",
        args: &["missing"],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 3,
        reject: &["FAIL"],
        expect: &[
            "unimplemented system call 400",
            "ctl: system call 400 gave -1",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: Some(&Host {
            answers: true,
            hostname: "",
            env: &[],
            time: 1_000_000_000,
            steps: &[],
            heard: &[
                "Hello {",
                "Ready",
                "Log { level: 4, message: \"unimplemented system call 400",
                "Exit(3)",
            ],
        }),
    },
    // An orderly stop: acknowledged, the signal to the program, and the
    // status the program chose to end with.
    Test {
        name: "control-shutdown",
        program: "ctl",
        append: "",
        args: &["term"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 7,
        reject: &["FAIL", "control:", "still running"],
        expect: &["ctl: listening", "ctl: signal 15"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: Some(&Host {
            answers: true,
            hostname: "",
            env: &[],
            time: 1_000_000_000,
            steps: &[(
                "ctl: listening",
                Say::Shutdown {
                    id: 77,
                    grace_ms: 20_000,
                    signal: 15,
                },
            )],
            heard: &["Ready", "ShutdownAck(77)", "Exit(7)"],
        }),
    },
    // A program that does not heed it ends when the grace does.
    Test {
        name: "control-shutdown-ignored",
        program: "ctl",
        append: "",
        args: &["deaf"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 137,
        reject: &["FAIL", "control:"],
        expect: &[
            "ctl: listening",
            "still running 300 ms after the host asked it to stop",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: Some(&Host {
            answers: true,
            hostname: "",
            env: &[],
            time: 1_000_000_000,
            steps: &[(
                "ctl: listening",
                Say::Shutdown {
                    id: 1,
                    grace_ms: 300,
                    signal: 15,
                },
            )],
            heard: &["Ready", "ShutdownAck(1)", "Exit(137)"],
        }),
    },
    Test {
        name: "control-signal",
        program: "ctl",
        append: "",
        args: &["usr1"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["FAIL", "control:"],
        expect: &["ctl: listening", "ctl: signal 10"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: Some(&Host {
            answers: true,
            hostname: "",
            env: &[],
            time: 1_000_000_000,
            steps: &[("ctl: listening", Say::Signal(10))],
            heard: &["Ready", "Exit(0)"],
        }),
    },
    // A host that never answers: the program is not started with half a
    // configuration.
    Test {
        name: "control-silence",
        program: "ctl",
        append: "",
        args: &[],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 124,
        reject: &["FAIL", "ctl: listening"],
        expect: &["control: no configuration from the host (Silence); not starting"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: Some(&Host {
            answers: false,
            hostname: "",
            env: &[],
            time: 0,
            steps: &[],
            heard: &["Hello"],
        }),
    },
    // A host that says something that is not the protocol: the channel
    // closes, and the program goes on as it was.
    Test {
        name: "control-garbage",
        program: "ctl",
        append: "",
        args: &["nap"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 3,
        reject: &["FAIL", "PANIC"],
        expect: &[
            "ctl: listening",
            "control: channel closed (Protocol); the program goes on",
            "ctl: still here",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: Some(&Host {
            answers: true,
            hostname: "",
            env: &[],
            time: 1_000_000_000,
            // A frame of a type nobody knows and nobody may ignore.
            steps: &[("ctl: listening", Say::Raw(&[3, 0, 0, 0, 0x55, 1, 2]))],
            heard: &["Ready"],
        }),
    },
    // A length no frame may have.
    Test {
        name: "control-garbage-length",
        program: "ctl",
        append: "",
        args: &["nap"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 3,
        reject: &["FAIL", "PANIC"],
        expect: &[
            "ctl: listening",
            "control: channel closed (Protocol); the program goes on",
            "ctl: still here",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: Some(&Host {
            answers: true,
            hostname: "",
            env: &[],
            time: 1_000_000_000,
            steps: &[("ctl: listening", Say::Raw(&[0xff, 0xff, 0xff, 0xff, 0x10]))],
            heard: &["Ready"],
        }),
    },
    // The page a program's data ends in, read before it is written:
    // zeros after the data, though the file has ones there.
    Test {
        name: "disk-zeros-after-data",
        program: "raw-bss",
        append: "",
        args: &[],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["FAIL"],
        expect: &[
            "ok: memory after the data, read first, is zeros",
            "raw-bss: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // A program of 70 MiB in a VM of 64, the least Spark gives: it runs
    // only if its pages are
    // read as it touches them.
    Test {
        name: "disk-large-program",
        program: "large",
        append: "",
        args: &[],
        smp: 2,
        mem_mib: 64,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["FAIL"],
        expect: &[
            "ok: data all over a program larger than memory",
            "ok: data the program writes to",
            "ok: memory the file does not hold is zeros",
            "large: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // A file of 40 MiB in the cache of a VM of 64, and then 40 MiB of
    // memory asked for at once: the cache has to give its pages up when
    // the memory is asked for, not when it next looks.
    Test {
        name: "disk-memory-pressure",
        program: "pressure",
        append: "",
        // The second request, with dirty pages in the cache, is nearly
        // all the memory there is. The third leaves 3 MiB dirty, under
        // the half of the limit (8 MiB with this memory) at which the
        // flusher starts, and asks for everything.
        args: &["/work", "40", "54", "3"],
        smp: 2,
        mem_mib: 64,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["FAIL", "out of memory"],
        expect: &[
            "ok: memory the cache held clean",
            "ok: memory the cache held dirty",
            "ok: the file is whole after that",
            "ok: memory that only writing the dirty pages gives",
            "ok: and the file is whole after that",
            "pressure: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // The page cache: files changed at random against a copy of what
    // they must hold, and a file larger than the cache may keep. The host
    // then reads every file the guest left and compares hashes.
    Test {
        name: "disk-churn",
        program: "churn",
        append: "",
        args: &["/work", "160"],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["FAIL"],
        expect: &[
            "ok: six files hold what six thousand operations left",
            "ok: a write from a buffer that ends early is short",
            "ok: and leaves the file as it was",
            "ok: and reads back as written, start to end",
            "ok: and in pieces from anywhere",
            "ok: and the rest of those pages is still the file's",
            "ok: a file changed while it is synced reads as it was written",
            "ok: and was synced many times meanwhile",
            "ok: and holds at the end what its copy holds",
            "churn: ok",
            "page cache: ",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "disk-churn-one-cpu",
        program: "churn",
        append: "",
        args: &["/work", "48"],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["FAIL"],
        expect: &["churn: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // A queue of eight entries holds two requests, so every transfer
    // finds it full: a request that waits for room must be woken when
    // the device gives entries back, and a thread must not wait for room
    // that its own uncollected requests hold. Both once hung a write.
    Test {
        name: "disk-churn-narrow-queue",
        program: "churn",
        append: "disk.queue=8",
        args: &["/work", "24"],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["FAIL"],
        expect: &["churn: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "disk-no-such-program",
        program: "",
        append: "-- /bin/missing",
        args: &[],
        smp: 1,
        mem_mib: 256,
        disk_mib: 64,
        root: false,
        exit: 127,
        reject: &[],
        expect: &[
            "disk 0 holds no file system",
            "cannot run /bin/missing: ENOENT",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // A program that faults must end as it would on Linux, 128 + SIGSEGV,
    // and take the VM down with it instead of hanging.
    Test {
        name: "raw-fault",
        program: "hello-raw",
        append: "",
        args: &["--fault"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 139,
        reject: &[],
        expect: &["fatal Page"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // A kernel panic must say where it happened, dump the kernel's state
    // and stop the VM with a failure instead of hanging.
    Test {
        name: "kernel-panic",
        program: "hello-raw",
        append: "selftest=panic",
        args: &[],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 255,
        reject: &[],
        expect: &[
            "KERNEL PANIC on cpu 0",
            "self-test: panic requested",
            "  at 0x",
            "jk: exit 255",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // Sockets. Over the loopback first: the whole of TCP and UDP with no
    // device under them.
    Test {
        name: "net-loopback",
        program: "net",
        append: "",
        args: &[],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked"],
        expect: &[
            "ok: a connection over the loopback carries a message and its answer, then end of file",
            "ok: a connection to a port nobody listens on is refused, waiting or not",
            "ok: megabytes cross both ways at once, intact, each side closing its half",
            "ok: accept, read and write say when they would wait; a read gives up after its time",
            "ok: a peer that closes with data unread resets the connection; writing then fails",
            "ok: three hundred connections, a hundred of them at once, each answered",
            "ok: one thread serves twenty connections with epoll",
            "ok: datagrams keep their edges, a connected socket hears only its peer",
            "ok: UDP sockets that ask share a port, each datagram to the one connected to its sender",
            "ok: an IPv6 socket listens for IPv4, and says there is no way to an IPv6 address",
            "ok: an IPv6-only socket leaves the same IPv4 port to another socket",
            "ok: a port is one listener's, is free once given up, and an address must be the machine's",
            "net: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "net-loopback-one-cpu",
        program: "net",
        append: "",
        args: &[],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked"],
        expect: &["net: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "net-loopback-little-memory",
        program: "net",
        append: "",
        args: &[],
        smp: 2,
        mem_mib: 64,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked"],
        expect: &["net: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // Then over the card, to a service on the host that sends back what
    // it is sent.
    Test {
        name: "net-host",
        program: "net",
        append: "env.EXPECT_DNS=10.0.2.3",
        args: &["host", "{host}", "{port}"],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked"],
        expect: &[
            "ok: the host answers over the card",
            "ok: eight megabytes go to the host and come back intact",
            "ok: fifty connections to the host, one after another",
            "ok: datagrams go to the host and come back",
            "ok: the name servers are the ones the host gave",
            "ok: localhost is found in /etc/hosts at once",
            "net: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::Echo,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // And the other way: the host connects to a port of the guest.
    Test {
        name: "net-served",
        program: "net",
        append: "",
        args: &["serve", "7000"],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked"],
        expect: &[
            "listening on 7000",
            "ok: a connection from outside is accepted and answered",
            "net: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::Serve(7000),
        mounts: &[],
        shares: &[],
        control: None,
    },
    // Unix sockets: first without a disk, with names that are no files,
    // then with one, bound to files of it.
    Test {
        name: "unix-sockets",
        program: "usock",
        append: "",
        args: &[],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked"],
        expect: &[
            "ok: a pair of streams carries sixteen megabytes each way at once",
            "ok: shutting one way and closing are seen by the other end",
            "ok: a full socket makes its writer wait, and reading makes room",
            "ok: a listener on an abstract name serves its connections",
            "ok: a connection nobody accepted ends when the listener closes",
            "ok: datagrams keep their edges and say who sent them",
            "ok: sequenced packets keep their edges and end when the peer closes",
            "ok: eight threads write one stream and nothing is lost",
            "usock: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "unix-sockets-one-cpu",
        program: "usock",
        append: "",
        args: &[],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked"],
        expect: &["usock: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    Test {
        name: "unix-sockets-on-disk",
        program: "usock",
        append: "",
        args: &["/work"],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked"],
        expect: &[
            "ok: a listener on a file serves its connections",
            "ok: a name that is a file is made by bind, found by connect and freed by unlink",
            "usock: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // A file read again and again while a larger one that nobody reads
    // holds more than half of memory, on one CPU: no page leaves the
    // cache, because both fit. The kernel's last line says how many did.
    Test {
        name: "cache-keeps-the-file-in-use",
        program: "cached",
        append: "",
        args: &["/work", "150", "16"],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked"],
        expect: &["cached: ok", " written, 0 given back"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[],
        shares: &[],
    },
    // B6: `fork` without `exec`, for an image with the capability. A copy
    // of the process has its own memory and the same open files; the
    // parent waits for it, signals it and outlives it.
    Test {
        name: "fork-copies-the-process",
        program: "forks",
        append: "fork=64 user=70:71",
        args: &["/work"],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked", "FAILED"],
        expect: &[
            "forks: what the copy writes the parent does not see",
            "forks: parent and copy write through one position",
            "forks: a signal to the group reaches its members and nobody else",
            "forks: a signalfd is ready when the signal comes, and reads who sent it",
            "forks: the files it makes are its own",
            "forks: two hundred copies later the memory is back",
            "forks: waitid through it is ECHILD: no process is its own child",
            "forks: waitid through it gives the child's end",
            "forks: a signal through a descriptor ends the child",
            "forks: a copy keeps the nice value and the policy, but not with SCHED_RESET_ON_FORK",
            "forks: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[],
        shares: &[],
    },
    // File locks: within one process, which every program can have, and
    // between the processes of a program that forks.
    Test {
        name: "file-locks",
        program: "locks",
        append: "",
        args: &["/work"],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked", "FAILED"],
        expect: &[
            "locks: flock is one lock per open file, shared or not, gone with its last descriptor",
            "locks: a thread that waits for a lock gets it when it is given up",
            "locks: ranges are locked per open file, cut and asked about, and go when it is closed",
            "locks: a process's ranges are its own through any descriptor, and go when it closes one",
            "locks: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[],
        shares: &[],
    },
    Test {
        name: "fork-file-locks",
        program: "locks",
        append: "fork=16",
        args: &["/work", "fork"],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked", "FAILED"],
        expect: &[
            "locks: flock is one lock per open file, shared or not, gone with its last descriptor",
            "locks: a thread that waits for a lock gets it when it is given up",
            "locks: ranges are locked per open file, cut and asked about, and go when it is closed",
            "locks: a process's ranges are its own through any descriptor, and go when it closes one",
            "locks: two processes exclude each other, say who holds what, and a process's end frees its locks",
            "locks: six processes add to one number twelve hundred times under each kind of lock",
            "locks: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[],
        shares: &[],
    },
    Test {
        name: "fork-file-locks-on-one-cpu",
        program: "locks",
        append: "fork=16",
        args: &["/work", "fork"],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked", "FAILED"],
        expect: &[
            "locks: two processes exclude each other, say who holds what, and a process's end frees its locks",
            "locks: six processes add to one number twelve hundred times under each kind of lock",
            "locks: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[],
        shares: &[],
    },
    // What a kernel could say it did without doing it: each request is
    // carried out or refused. 10.0.2.99 is on the card's network, and
    // nobody has it.
    Test {
        name: "honest",
        program: "honest",
        append: "",
        args: &["/work", "jerboa", "full", "nobody=10.0.2.99"],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked"],
        expect: &[
            "honest: a write at a place in a file open for appending goes to its end",
            "honest: space asked for is set aside, or refused when there is not as much",
            "honest: a limit on descriptors is kept to, and every limit told back",
            "honest: shared memory that is removed is empty for all who map it",
            "honest: a send, an accept and a silent peer are waited for as long as was said",
            "honest: a datagram comes with the address, time to live and service it was sent with",
            "honest: a queue of errors has no data, and many messages take the time they are given",
            "honest: an option nobody knows is refused, and the others are told back",
            "honest: a directory that is watched tells of what happens to its files",
            "honest: a descriptor that only names a file does not read it",
            "honest: a file with space set aside is written on a disk others filled",
            "honest: connecting gives up after the time a send may take",
            "honest: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::Echo,
        control: None,
        mounts: &[],
        shares: &[],
    },
    Test {
        name: "fork-honest",
        program: "honest",
        append: "fork=8",
        args: &["/work", "jerboa", "full", "fork"],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked"],
        expect: &[
            "honest: a write at a place in a file open for appending goes to its end",
            "honest: space asked for is set aside, or refused when there is not as much",
            "honest: a limit on descriptors is kept to, and every limit told back",
            "honest: shared memory that is removed is empty for all who map it",
            "honest: a send, an accept and a silent peer are waited for as long as was said",
            "honest: a datagram comes with the address, time to live and service it was sent with",
            "honest: a queue of errors has no data, and many messages take the time they are given",
            "honest: an option nobody knows is refused, and the others are told back",
            "honest: a directory that is watched tells of what happens to its files",
            "honest: a descriptor that only names a file does not read it",
            "honest: a file with space set aside is written on a disk others filled",
            "honest: a child finds wiped, or not at all, the memory that was to be so",
            "honest: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::Echo,
        control: None,
        mounts: &[],
        shares: &[],
    },
    Test {
        name: "fork-on-one-cpu",
        program: "forks",
        append: "fork=64",
        args: &[],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked", "FAILED"],
        expect: &[
            "forks: a dozen at once, each with its own memory",
            "forks: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[],
        shares: &[],
    },
    // Off unless the image asks for it, and bounded when it does.
    Test {
        name: "fork-needs-the-capability",
        program: "forks",
        append: "",
        args: &["--off"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked", "FAILED"],
        expect: &[
            "needs the fork capability of the image",
            "forks: without the capability fork is ENOSYS",
            "forks: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[],
        shares: &[],
    },
    Test {
        name: "fork-has-a-limit",
        program: "forks",
        append: "fork=4",
        args: &["--limit", "4"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked", "FAILED"],
        expect: &["forks: at the limit fork is EAGAIN", "forks: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[],
        shares: &[],
    },
    // Memory the copies share: anonymous, by name and by key, with the
    // locks that live in it.
    Test {
        name: "fork-shares-memory",
        program: "shmem",
        append: "fork=64",
        args: &[],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked", "FAILED"],
        expect: &[
            "shmem: a futex in shared memory is one futex for both",
            "shmem: a semaphore in shared memory excludes across processes",
            "shmem: a copy that opens it by name writes the same memory",
            "shmem: the copy has it attached too, and says so",
            "shmem: all of it given back",
            "shmem: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[],
        shares: &[],
    },
    Test {
        name: "fork-shares-memory-on-one-cpu",
        program: "shmem",
        append: "fork=64",
        args: &[],
        smp: 1,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked", "FAILED"],
        expect: &[
            "shmem: a futex in shared memory is one futex for both",
            "shmem: a semaphore in shared memory excludes across processes",
            "shmem: a copy that opens it by name writes the same memory",
            "shmem: the copy has it attached too, and says so",
            "shmem: all of it given back",
            "shmem: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[],
        shares: &[],
    },
    Test {
        name: "fork-shared-memory-comes-back",
        program: "shmem",
        append: "fork=64",
        args: &["rounds"],
        smp: 4,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked", "FAILED"],
        expect: &["shmem: what is free settles", "shmem: ok"],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[],
        shares: &[],
    },
    // A program linked against the shared C library: the kernel maps the
    // dynamic loader it names, which maps the rest. Its `fork` is the C
    // library's, as a database server calls it.
    Test {
        name: "dynamic-program",
        program: "dynamic",
        append: "fork=8",
        args: &["fork"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked", "FAIL"],
        expect: &[
            "dynamic: a thread ran with its own thread-local storage",
            "dynamic: a library opened at run time answers",
            "dynamic: fork made a copy and waited for it",
            "dynamic: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[],
        shares: &[],
    },
    // Two volumes on paths the image does not have, the second inside
    // the first.
    Test {
        name: "mount-volumes",
        program: "mounts",
        append: "",
        args: &["/srv/data", "/srv/data/nested/inner"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked"],
        expect: &[
            "/srv/data is disk 1",
            "/srv/data/nested/inner is disk 2",
            "ok: each volume is a directory with a device of its own",
            "ok: what the host put in each volume is there",
            "ok: `..` leaves a volume by the directory it is mounted on",
            "ok: files are written, renamed, read and removed in each volume",
            "ok: a rename or a link from one volume to another is refused",
            "ok: a mount point is not removed or renamed",
            "ok: the working directory can be in a volume, and relative paths leave it",
            "ok: links lead from a volume to the root and from the root into a volume",
            "mounts: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[("outer", "/srv/data"), ("inner", "/srv/data/nested/inner")],
        shares: &[],
    },
    // A mount that cannot be made, on a path that is a file: it is said
    // and the program runs without it.
    Test {
        name: "mount-on-a-file",
        program: "hello-std",
        append: "",
        args: &["one"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 1,
        reject: &["KERNEL PANIC", "is disk 1"],
        expect: &[
            "mount /fixture/hello.txt: a name on the way there is not a directory",
            "std: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[("spare", "/fixture/hello.txt")],
        shares: &[],
    },
    // Two folders of the host, the first on a path the image does not
    // have and the second read-only.
    Test {
        name: "share-folders",
        program: "shares",
        append: "",
        args: &["/srv/host/data", "/mnt/ro"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked"],
        expect: &[
            "/srv/host/data is the folder \"data\" of the host",
            "/mnt/ro is the folder \"fixed\" of the host",
            "ok: each folder is a directory with a device of its own",
            "ok: what the host put in each folder is there, and is listed",
            "ok: `..` leaves a folder by the directory it is mounted on",
            "ok: files are made, written, read at any place, cut and removed",
            "ok: directories are made, listed, renamed and removed",
            "ok: links are followed inside the folder, to the root and up out of it",
            "ok: a rename or a link out of a folder is refused",
            "ok: a mount point is not removed or renamed",
            "ok: the working directory can be in a folder",
            "ok: a file is mapped privately, and not shared",
            "ok: attributes and sizes are the host's",
            "ok: a read-only folder refuses every change",
            "shares: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[],
        shares: &[
            ("data", "/srv/host/data", false),
            ("fixed", "/mnt/ro", true),
        ],
    },
    // A folder asked for on a path inside another folder: it is said,
    // and the program runs with the first alone.
    Test {
        name: "share-inside-a-share",
        program: "hello-std",
        append: "",
        args: &["one"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 1,
        reject: &["KERNEL PANIC", "is the folder \"fixed\""],
        expect: &[
            "/srv/host is the folder \"data\" of the host",
            "mount /srv/host/sub/more: the path is inside a folder of the host",
            "std: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::None,
        control: None,
        mounts: &[],
        shares: &[
            ("data", "/srv/host", false),
            ("fixed", "/srv/host/sub/more", true),
        ],
    },
    // Two machines on a switch: one echoes, the other is the client the
    // host test has, and tells the first to end.
    Test {
        name: "net-two-machines",
        program: "net",
        append: "",
        args: &["host", "{host}", "7000", "quit"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked"],
        expect: &[
            "ok: eight megabytes go to the host and come back intact",
            "ok: fifty connections to the host, one after another",
            "ok: datagrams go to the host and come back",
            "ok: localhost is found in /etc/hosts at once",
            "net: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::Peer(&["echo", "7000"]),
        mounts: &[],
        shares: &[],
        control: None,
    },
    // The same on a network of jumbo frames, as Jerboa's are on macOS:
    // the host's MTU is used though the device states 1500, and a
    // datagram larger than a packet's header room still leaves whole.
    Test {
        name: "net-jumbo-two-machines",
        program: "net",
        append: "env.NET_JUMBO=1",
        args: &["host", "{host}", "7000", "quit"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &["KERNEL PANIC", "panicked"],
        expect: &[
            "mtu 9000",
            "ok: eight megabytes go to the host and come back intact",
            "ok: datagrams go to the host and come back",
            "ok: datagrams of a jumbo frame go to the host and come back",
            "ok: localhost is found in /etc/hosts at once",
            "net: ok",
        ],
        exit_or: &[],
        fault: "",
        net: Net::JumboPeer(&["echo", "7000"]),
        mounts: &[],
        shares: &[],
        control: None,
    },
    // A device that does wrong, against the real driver. Spark is asked
    // to misbehave; the kernel must say so, or carry on, and never hang.
    //
    // The control device never gives back the first message: the kernel
    // stops waiting and does not start the program.
    Test {
        name: "fault-control-first-message-kept",
        program: "hello-std",
        append: "",
        args: &[],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 124,
        reject: &[],
        expect: &["no configuration from the host"],
        exit_or: &[],
        fault: "control:drop@1/1",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // It never gives back the second, which says the program is about
    // to start: the program starts all the same, late, and the channel is
    // given up.
    Test {
        name: "fault-control-ready-kept",
        program: "hello-std",
        append: "",
        args: &[],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: false,
        exit: 0,
        reject: &[],
        expect: &["std: ok"],
        exit_or: &[],
        fault: "control:drop@2/1",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // The disk answers one request with an error, well into the program's
    // work: the program is told (and this one gives up, status 134), the
    // disk goes on being used, and what is left on it is consistent.
    // Which request it is differs between architectures: a write of the
    // flusher's, which the kernel reports and the next sync returns, or
    // one of the sync itself.
    Test {
        name: "fault-disk-one-error",
        program: "churn",
        append: "",
        args: &["/work", "8"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 134,
        reject: &["KERNEL PANIC", "no longer used"],
        expect: &["panicked at"],
        exit_or: &[],
        fault: "disk0:ioerr@400",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
    // The disk completes a request the driver never made: the driver
    // says so and stops using the device, every request after that
    // fails, and the kernel stands. The program gives up when it is told
    // (status 134), or dies of a page of its own it cannot read while it
    // does (135): which, depends on what was in memory.
    Test {
        name: "fault-disk-breaks-the-queue",
        program: "churn",
        append: "",
        args: &["/work", "8"],
        smp: 2,
        mem_mib: 256,
        disk_mib: 0,
        root: true,
        exit: 135,
        reject: &["KERNEL PANIC"],
        expect: &["the device broke the queue's rules and is no longer used"],
        exit_or: &[134],
        fault: "disk0:head@400",
        net: Net::None,
        mounts: &[],
        shares: &[],
        control: None,
    },
];

/// The name of the test that `powercut::trial` is.
const POWER_CUT: &str = "disk-power-cut";

/// The bytes the `files` program expects in `/fixture/pattern.bin`.
fn pattern(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// Builds the image a test boots from: the program in `/bin` and a few
/// files for it to find.
fn root_image(
    arch: Arch,
    image: &Path,
    name: &str,
    program: &Path,
    manifest: Option<jk_core::manifest::Manifest>,
) -> Result<(), String> {
    let staging = image.with_extension("root");
    let io = |e: std::io::Error| format!("{}: {e}", staging.display());
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(staging.join("bin")).map_err(io)?;
    std::fs::create_dir_all(staging.join("fixture")).map_err(io)?;
    if name == "raw-bss" {
        let mut bytes = std::fs::read(program).map_err(io)?;
        fill_after_data(&mut bytes)?;
        let to = staging.join("bin").join(name);
        std::fs::write(&to, bytes).map_err(io)?;
        let mode = std::fs::metadata(program).map_err(io)?.permissions();
        std::fs::set_permissions(&to, mode).map_err(io)?;
    } else {
        std::fs::copy(program, staging.join("bin").join(name)).map_err(io)?;
    }
    if crate::is_dynamic(name) {
        for (path, host) in crate::dynamic_libraries(arch)? {
            let to = staging.join(&path);
            std::fs::create_dir_all(to.parent().expect("a path under lib")).map_err(io)?;
            std::fs::copy(&host, &to).map_err(|e| format!("{}: {e}", host.display()))?;
        }
        // As the compiler's own tree has it: the loader looks in one or
        // the other depending on how it was built.
        #[cfg(unix)]
        for (link, to) in [("lib64", "lib"), ("lib", "lib64")] {
            if !staging.join(link).exists() {
                std::os::unix::fs::symlink(to, staging.join(link)).map_err(io)?;
            }
        }
    }
    std::fs::write(staging.join("fixture/hello.txt"), "hello from the host\n").map_err(io)?;
    std::fs::write(
        staging.join("fixture/pattern.bin"),
        pattern(1 << 20 | 5, 99),
    )
    .map_err(io)?;
    #[cfg(unix)]
    std::os::unix::fs::symlink("hello.txt", staging.join("fixture/link")).map_err(io)?;
    let built = burrow::build(
        image,
        &burrow::Build {
            size: Some(256 << 20),
            from: Some(staging.clone()),
            label: "test-root".into(),
            uuid: Some([0x4a; 16]),
            time: Some(1_750_000_000),
            manifest,
            ..burrow::Build::default()
        },
    );
    let _ = std::fs::remove_dir_all(&staging);
    built.map(|_| ())
}

/// The manifest a test asks its image to have: `@image` as the first
/// argument, then settings that start with `@` (`@fork=N`,
/// `@user=UID:GID`, `@cwd=DIR`, `@env=KEY=VALUE`), then the arguments the
/// image gives the program. `@image-beside` is the same image started
/// with a program and arguments on the command line, which win;
/// `@image-damaged` is one whose manifest was written over.
fn image_manifest(t: &Test) -> Result<Option<jk_core::manifest::Manifest>, String> {
    if !t.args.first().is_some_and(|a| a.starts_with("@image")) {
        return Ok(None);
    }
    let mut m = jk_core::manifest::Manifest {
        program: Some(format!("/bin/{}", t.program)),
        ..Default::default()
    };
    for arg in &t.args[1..] {
        if let Some(n) = arg.strip_prefix("@fork=") {
            m.fork = Some(n.parse().map_err(|e| format!("{arg}: {e}"))?);
        } else if let Some(who) = arg.strip_prefix("@user=") {
            m.user = who
                .split_once(':')
                .and_then(|(u, g)| Some((u.parse().ok()?, g.parse().ok()?)));
        } else if let Some(dir) = arg.strip_prefix("@cwd=") {
            m.cwd = Some(dir.to_string());
        } else if let Some(pair) = arg.strip_prefix("@env=") {
            m.env.push(pair.to_string());
        } else {
            m.args.push(arg.to_string());
        }
    }
    Ok(Some(m))
}

/// Writes over both copies of an image's manifest, leaving their first
/// bytes: a manifest that is there and cannot be read.
fn damage_manifest(image: &Path) -> Result<(), String> {
    use std::io::{Seek, SeekFrom, Write};
    let io = |e: std::io::Error| format!("{}: {e}", image.display());
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(image)
        .map_err(io)?;
    for copy in [1u64, 9] {
        file.seek(SeekFrom::Start(copy * 512 + 24)).map_err(io)?;
        file.write_all(&[0xa5; 16]).map_err(io)?;
    }
    Ok(())
}

/// Builds a volume for a test to mount: `seed.txt` holds the label.
fn volume_image(image: &Path, label: &str) -> Result<(), String> {
    let staging = image.with_extension("vol");
    let io = |e: std::io::Error| format!("{}: {e}", staging.display());
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(io)?;
    std::fs::write(staging.join("seed.txt"), format!("{label}\n")).map_err(io)?;
    let built = burrow::build(
        image,
        &burrow::Build {
            size: Some(64 << 20),
            from: Some(staging.clone()),
            label: label.into(),
            time: Some(1_750_000_000),
            ..burrow::Build::default()
        },
    );
    let _ = std::fs::remove_dir_all(&staging);
    built.map(|_| ())
}

/// Makes the folder of the host a test mounts, as new: `seed.txt` holds
/// the tag, and there is a directory, a link to a file beside it, a link
/// that leaves the folder by an absolute path and one that climbs out.
fn share_folder(host: &Path, tag: &str) -> Result<(), String> {
    let io = |e: std::io::Error| format!("{}: {e}", host.display());
    let _ = std::fs::remove_dir_all(host);
    std::fs::create_dir_all(host.join("sub")).map_err(io)?;
    std::fs::write(host.join("seed.txt"), format!("{tag}\n")).map_err(io)?;
    std::fs::write(host.join("sub/inner.txt"), "inner\n").map_err(io)?;
    let bulk: Vec<u8> = (0..700_000u32).map(|n| (n % 241) as u8).collect();
    std::fs::write(host.join("bulk.bin"), bulk).map_err(io)?;
    std::fs::write(host.join("to-remove.txt"), "remove me\n").map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink("seed.txt", host.join("beside")).map_err(io)?;
        symlink("/fixture/hello.txt", host.join("to-root")).map_err(io)?;
        symlink("../../../../fixture/hello.txt", host.join("sub/climbs")).map_err(io)?;
    }
    Ok(())
}

/// Checks a folder a guest had mounted, from the host: what the `shares`
/// program leaves in one it may write, and nothing changed in one it may
/// not or that another program had.
fn check_share(share: &crate::qemu::Share, program: &str) -> Result<(), String> {
    let at = |name: &str| share.host.join(name);
    let text = |name: &str| {
        std::fs::read_to_string(at(name)).map_err(|e| format!("{}: {e}", at(name).display()))
    };
    let seed = text("seed.txt")?;
    if seed != format!("{}\n", share.tag) {
        return Err(format!("{}: seed.txt holds {seed:?}", share.tag));
    }
    if share.read_only || program != "shares" {
        let mut names: Vec<_> = std::fs::read_dir(&share.host)
            .map_err(|e| format!("{}: {e}", share.host.display()))?
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect();
        names.sort();
        let expect = [
            "beside",
            "bulk.bin",
            "seed.txt",
            "sub",
            "to-remove.txt",
            "to-root",
        ];
        if names != expect {
            return Err(format!(
                "{}: a folder nothing was to change holds {names:?} after the guest",
                share.tag
            ));
        }
        return Ok(());
    }
    let left = text("made/deeper/left.txt")?;
    if left != format!("the guest was in {}\n", share.tag) {
        return Err(format!("{}: left.txt holds {left:?}", share.tag));
    }
    if at("to-remove.txt").exists() {
        return Err(format!("{}: to-remove.txt is still there", share.tag));
    }
    let big = std::fs::read(at("made/big.bin")).map_err(|e| format!("big.bin: {e}"))?;
    if big.len() != 3_000_000
        || big
            .iter()
            .enumerate()
            .any(|(n, b)| *b != (n as u32 % 239) as u8)
    {
        return Err(format!(
            "{}: big.bin is {} bytes or not what the guest wrote",
            share.tag,
            big.len()
        ));
    }
    let cut = std::fs::metadata(at("made/cut.bin")).map_err(|e| format!("cut.bin: {e}"))?;
    if cut.len() != 1234 {
        return Err(format!("{}: cut.bin is {} bytes", share.tag, cut.len()));
    }
    Ok(())
}

/// Checks a volume a guest had mounted: every structure consistent,
/// nothing left in the journal, and the file the `mounts` program leaves
/// in it.
fn check_volume(image: &Path, label: &str, program: &str) -> Result<(), String> {
    let mut fs = burrow::open(image)?;
    fs.check()
        .map_err(|e| format!("the check of {label} fails: {e:?}"))?;
    let (used, _) = fs.journal_usage();
    if used != 0 {
        return Err(format!(
            "{label}: {used} journal blocks were left to replay after an orderly shutdown"
        ));
    }
    if program != "mounts" {
        return Ok(());
    }
    let mut left = Vec::new();
    burrow::cat(&mut fs, "/left.txt", &mut left)?;
    let expect = format!("the guest was in {label}\n");
    if left != expect.as_bytes() {
        return Err(format!(
            "{label}: /left.txt holds {:?}",
            String::from_utf8_lossy(&left)
        ));
    }
    Ok(())
}

/// Fills with ones what follows a program's data in its file, up to the
/// end of that page: the bytes a loader must not show the program where
/// its zeroed memory begins. An error if the program has no such page,
/// because the test that uses this would then prove nothing.
fn fill_after_data(elf: &mut Vec<u8>) -> Result<(), String> {
    const PAGE: u64 = 4096;
    let word = |elf: &[u8], at: usize, len: usize| -> Option<u64> {
        let mut raw = [0u8; 8];
        raw[..len].copy_from_slice(elf.get(at..at + len)?);
        Some(u64::from_le_bytes(raw))
    };
    let bad = || "raw-bss: not the ELF file this expects".to_string();
    if elf.get(..5) != Some(b"\x7fELF\x02") {
        return Err(bad());
    }
    let phoff = word(elf, 32, 8).ok_or_else(bad)? as usize;
    let phentsize = word(elf, 54, 2).ok_or_else(bad)? as usize;
    let phnum = word(elf, 56, 2).ok_or_else(bad)? as usize;
    let mut loads = Vec::new();
    for i in 0..phnum {
        let at = phoff + i * phentsize;
        if word(elf, at, 4).ok_or_else(bad)? != 1 {
            continue;
        }
        let flags = word(elf, at + 4, 4).ok_or_else(bad)?;
        let offset = word(elf, at + 8, 8).ok_or_else(bad)?;
        let filesz = word(elf, at + 32, 8).ok_or_else(bad)?;
        let memsz = word(elf, at + 40, 8).ok_or_else(bad)?;
        loads.push((flags, offset, filesz, memsz));
    }
    let (_, offset, filesz, _) = *loads
        .iter()
        .find(|(flags, _, filesz, memsz)| flags & 2 != 0 && memsz > filesz && *filesz > 0)
        .ok_or("raw-bss: no segment with data and zeroed memory after it")?;
    let from = offset + filesz;
    if from % PAGE == 0 {
        return Err("raw-bss: its data ends at the end of a page".into());
    }
    let page_end = from.next_multiple_of(PAGE);
    // Another segment's bytes may follow in the same page of the file:
    // those stay, and are as good if they are not zeros themselves.
    let to = loads
        .iter()
        .map(|(_, o, _, _)| *o)
        .filter(|o| *o >= from && *o < page_end)
        .min()
        .unwrap_or(page_end);
    if (elf.len() as u64) < page_end {
        elf.resize(page_end as usize, 0);
    }
    elf[from as usize..to as usize].fill(0xff);
    if elf[from as usize..page_end as usize]
        .iter()
        .all(|b| *b == 0)
    {
        return Err("raw-bss: nothing but zeros follows the data in its page".into());
    }
    Ok(())
}

/// Checks an image a guest has used: every structure consistent, and, for
/// the `files` program, the file it leaves behind intact.
fn check_image(image: &Path, program: &str) -> Result<(), String> {
    let mut fs = burrow::open(image)?;
    fs.check().map_err(|e| format!("the check fails: {e:?}"))?;
    let (used, _) = fs.journal_usage();
    if used != 0 {
        return Err(format!(
            "{used} journal blocks were left to replay after an orderly shutdown"
        ));
    }
    if program == "churn" {
        // The guest synced nothing at the end: what it wrote reached the
        // disk because the shutdown was orderly.
        let mut manifest = Vec::new();
        burrow::cat(&mut fs, "/work/manifest", &mut manifest)?;
        let manifest = String::from_utf8(manifest).map_err(|e| format!("the manifest: {e}"))?;
        let mut files = 0;
        for line in manifest.lines() {
            let mut fields = line.split(' ');
            let (Some(name), Some(size), Some(hash)) =
                (fields.next(), fields.next(), fields.next())
            else {
                return Err(format!("the manifest has the line {line:?}"));
            };
            let mut left = Vec::new();
            burrow::cat(&mut fs, &format!("/work/{name}"), &mut left)?;
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            for b in &left {
                h = (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3);
            }
            if size.parse() != Ok(left.len()) || format!("{h:016x}") != hash {
                return Err(format!(
                    "/work/{name} has {} bytes with hash {h:016x}; the guest wrote {size} with {hash}",
                    left.len()
                ));
            }
            files += 1;
        }
        if files != 8 {
            return Err(format!("the manifest lists {files} files, not 8"));
        }
    }
    if program == "files" {
        // What the guest wrote through a shared mapping, the last of it
        // after the file had been synced and with no sync after: the
        // page cache had to know by itself that it changed again.
        let (mut shared, mut expect) = (Vec::new(), Vec::new());
        burrow::cat(&mut fs, "/work/shared", &mut shared)?;
        burrow::cat(&mut fs, "/work/shared.expect", &mut expect)?;
        if shared != expect || shared.is_empty() {
            let at = shared.iter().zip(&expect).position(|(a, b)| a != b);
            return Err(format!(
                "/work/shared is not what the guest wrote through its mapping: {} bytes, {} expected, first difference at {at:?}",
                shared.len(),
                expect.len()
            ));
        }
        let mut left = Vec::new();
        burrow::cat(&mut fs, "/work/persist.txt", &mut left)?;
        if left != "written by the guest\n".repeat(1000).as_bytes() {
            return Err(format!(
                "/work/persist.txt has {} bytes that are not what the guest wrote",
                left.len()
            ));
        }
    }
    Ok(())
}

/// For `reclaim`, which frees the megabytes its argument says: whether
/// the kernel reported fewer than those to the host. What was free from
/// the start is reported too, but the program holds the megabytes then,
/// and the VM has fewer than twice as many.
fn unreported(t: &Test, console: &[String]) -> Option<String> {
    if t.program != "reclaim" {
        return None;
    }
    let freed: u64 = t.args.first()?.parse().ok()?;
    let said = console.iter().find_map(|l| {
        let rest = &l[l.find("memory: ")? + "memory: ".len()..];
        rest.strip_suffix(" MiB reported free to the host")?
            .parse::<u64>()
            .ok()
    });
    match said {
        Some(mib) if mib >= freed => None,
        Some(mib) => Some(format!(
            "the kernel reported {mib} MiB free to the host; the program freed {freed}"
        )),
        None => Some("the kernel did not say what it reported to the host".into()),
    }
}

/// Whether `expect` appears in `console` in order, each on a line of its own
/// or inside one (kernel lines carry a time stamp).
fn missing<'a>(console: &[String], expect: &[&'a str]) -> Option<&'a str> {
    let mut lines = console.iter();
    expect
        .iter()
        .find(|want| !lines.any(|l| l.contains(**want)))
        .copied()
}

/// What a test needs that the wasm kernel or its host does not have.
fn not_on_wasm(t: &Test) -> Option<&'static str> {
    if !t.shares.is_empty() {
        return Some("the wasm host has no virtio-9p");
    }
    if t.program == "reclaim" {
        return Some("the wasm host has no balloon");
    }
    t.name
        .ends_with("-vdso")
        .then_some("the wasm kernel's vDSO asks the kernel for the time")
}

/// A test this machine cannot run: a skip, or with `--strict` a failure,
/// so that a CI run missing a compiler or a VMM does not pass by running
/// less.
fn unable(o: &Options, label: &str, why: &str, skipped: &mut u32, failed: &mut u32) {
    if o.strict {
        println!("FAIL  {label}: cannot run here: {why}");
        *failed += 1;
    } else {
        println!("SKIP  {label}: {why}");
        *skipped += 1;
    }
}

pub fn run(o: &Options) -> Result<u8, String> {
    let (mut passed, mut failed, mut skipped) = (0u32, 0u32, 0u32);
    for &arch in &o.archs {
        let wasm = o.vmm == Some(VmmKind::Wasm);
        let kernel = if wasm {
            crate::build_wasm_kernel()?
        } else {
            build_kernel(arch, o.release)?
        };
        // An emulated guest is an order of magnitude slower: the other
        // architecture, or this one on a host without KVM (a CI runner).
        let timeout = Duration::from_secs(if crate::qemu::accelerated(arch) && !wasm {
            30
        } else {
            120
        });
        for t in TESTS.iter().filter(|t| {
            o.filter
                .as_ref()
                .is_none_or(|f| t.name.contains(f.as_str()))
        }) {
            let label = format!("{:8} {}", arch.name(), t.name);
            // Another VMM asked for by name cannot stand in: what is tested
            // is how the kernel takes Spark's misbehaving devices.
            if !t.fault.is_empty()
                && matches!(
                    o.vmm,
                    Some(VmmKind::Qemu | VmmKind::Firecracker | VmmKind::Wasm)
                )
            {
                println!("SKIP  {label}: only Spark makes its devices misbehave");
                skipped += 1;
                continue;
            }
            let asked = if t.fault.is_empty() {
                o.vmm
            } else {
                Some(VmmKind::Spark)
            };
            let vmm = match Vmm::choose(asked, arch, t.disk_mib > 0 || t.root) {
                // Spark answers the control channel itself: what the
                // harness would say is not said there.
                Ok(Vmm::Spark(_)) if t.control.is_some() => {
                    println!(
                        "SKIP  {label}: the harness is the host of the control channel only on QEMU"
                    );
                    skipped += 1;
                    continue;
                }
                // Firecracker has none of the harness's networks, no
                // 9p, and a balloon the kernel is not tested with.
                Ok(Vmm::Firecracker(_))
                    if !matches!(t.net, Net::None)
                        || !t.shares.is_empty()
                        || t.program == "reclaim" =>
                {
                    println!(
                        "SKIP  {label}: Firecracker has no user network, switch, 9p or tested balloon"
                    );
                    skipped += 1;
                    continue;
                }
                Ok(Vmm::Wasm) if let Some(why) = not_on_wasm(t) => {
                    println!("SKIP  {label}: {why}");
                    skipped += 1;
                    continue;
                }
                Ok(Vmm::Qemu) if t.program == "reclaim" && !crate::qemu::balloon(arch) => {
                    unable(
                        o,
                        &label,
                        "this QEMU's virtio-balloon has no free page reporting or no vectors property",
                        &mut skipped,
                        &mut failed,
                    );
                    continue;
                }
                Ok(vmm) => vmm,
                Err(why) => {
                    unable(o, &label, &why, &mut skipped, &mut failed);
                    continue;
                }
            };
            let payload = if t.program.is_empty() {
                None
            } else {
                // A program that does not build fails its own tests, not
                // the whole run: the rest still says what it says.
                let payload = match build_program(arch, t.program) {
                    Ok(Some(payload)) => payload,
                    Ok(None) => {
                        let why = format!("the compiler for {} is not installed", t.program);
                        unable(o, &label, &why, &mut skipped, &mut failed);
                        continue;
                    }
                    Err(why) => {
                        println!("FAIL  {label}: {} does not build: {why}", t.program);
                        failed += 1;
                        continue;
                    }
                };
                // A compiler that links against the shared C library and
                // has none to put in the image: nothing to run.
                if crate::is_dynamic(t.program)
                    && let Err(why) = crate::dynamic_libraries(arch)
                {
                    let why = format!("no shared C library for the image ({why})");
                    unable(o, &label, &why, &mut skipped, &mut failed);
                    continue;
                }
                Some(payload)
            };
            let manifest = image_manifest(t)?;
            let mut argv = Vec::new();
            if manifest.is_some() {
                // The image says what runs; the command line only when
                // the test is about it winning.
                if t.args[0] == "@image-beside" {
                    argv.push(format!("/bin/{}", t.program));
                    argv.push("beside".to_string());
                }
            } else if let Some(program) = &payload {
                // From a disk a program is named by its path there.
                argv.push(if t.root {
                    format!("/bin/{}", t.program)
                } else {
                    t.program.to_string()
                });
                let port = match t.net {
                    Net::Echo => netpeer::echo()?,
                    _ => 0,
                };
                let host = match t.net {
                    Net::Peer(_) | Net::JumboPeer(_) => [10, 0, 3, 1],
                    _ => netpeer::GATEWAY,
                }
                .map(|b| b.to_string())
                .join(".");
                argv.extend(t.args.iter().map(|a| {
                    a.replace("{port}", &port.to_string())
                        .replace("{host}", &host)
                }));
                let _ = program;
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
            if let (true, Some(program)) = (t.root, &payload) {
                let image = root().join("target").join("xtask").join(format!(
                    "{}-{}.img",
                    arch.name(),
                    t.name
                ));
                root_image(arch, &image, t.program, program, manifest.clone())?;
                if t.args.first() == Some(&"@image-damaged") {
                    damage_manifest(&image)?;
                }
                disks.push(image);
            }
            // The volumes, after the root disk.
            let mut mounts = Vec::new();
            for (label, path) in t.mounts {
                let image = root().join("target").join("xtask").join(format!(
                    "{}-{}-{label}.img",
                    arch.name(),
                    t.name
                ));
                volume_image(&image, label)?;
                disks.push(image);
                mounts.push((label.to_string(), path.to_string()));
            }
            let mut shares = Vec::new();
            for (tag, path, read_only) in t.shares {
                let host = root().join("target").join("xtask").join(format!(
                    "{}-{}-{tag}.dir",
                    arch.name(),
                    t.name
                ));
                share_folder(&host, tag)?;
                shares.push(crate::qemu::Share {
                    tag: tag.to_string(),
                    host,
                    path: path.to_string(),
                    read_only: *read_only,
                });
            }
            let on_qemu = matches!(vmm, Vmm::Qemu);
            let served = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let socket = std::env::temp_dir().join(format!("jk-{}.sw", std::process::id()));
            let mut switch = None;
            let card = match t.net {
                Net::None => None,
                Net::Echo => Some(Card::user(Vec::new())),
                Net::Serve(guest) => {
                    let host = netpeer::free_port()?;
                    netpeer::check_served(host, timeout, served.clone());
                    Some(Card::user(vec![crate::netpeer::Forward {
                        udp: false,
                        host,
                        guest,
                    }]))
                }
                Net::Peer(_) => {
                    switch = Some(netpeer::Switch::start(&socket)?);
                    Some(Card::on_switch(&socket, 2))
                }
                Net::JumboPeer(_) => {
                    switch = Some(netpeer::Switch::start_large(&socket)?);
                    Some(Card::on_jumbo_switch(&socket, 2))
                }
            };
            // The other machine of a test between two: the same kernel
            // and program, with its own arguments.
            let peer_args: Vec<String> = match t.net {
                Net::Peer(args) | Net::JumboPeer(args) => std::iter::once(t.program)
                    .chain(args.iter().copied())
                    .map(String::from)
                    .collect(),
                _ => Vec::new(),
            };
            let peer = matches!(t.net, Net::Peer(_) | Net::JumboPeer(_)).then(|| Vm {
                arch,
                vmm: &vmm,
                kernel: &kernel,
                payload: payload.as_deref(),
                disks: &[],
                log_writes: None,
                fault: "",
                net: Some(if matches!(t.net, Net::JumboPeer(_)) {
                    Card::on_jumbo_switch(&socket, 1)
                } else {
                    Card::on_switch(&socket, 1)
                }),
                smp: t.smp,
                mem_mib: t.mem_mib,
                append: "",
                args: &peer_args,
                gdb: false,
                control: None,
                mounts: &[],
                shares: &[],
            });
            let vm = Vm {
                arch,
                vmm: &vmm,
                kernel: &kernel,
                payload: payload.as_deref().filter(|_| !t.root),
                disks: &disks,
                log_writes: None,
                fault: t.fault,
                net: card,
                smp: t.smp,
                mem_mib: t.mem_mib,
                append: t.append,
                args: &argv,
                gdb: false,
                control: t.control,
                mounts: &mounts,
                shares: &shares,
            };
            let (out, peer_out) = std::thread::scope(|scope| {
                let peer = peer
                    .as_ref()
                    .map(|peer| scope.spawn(|| peer.boot(Some(timeout), |_| {})));
                let out = vm.boot(Some(timeout), |_| {});
                (out, peer.map(|p| p.join().expect("the peer's thread")))
            });
            // A machine on a network with a gateway asks for it when its card
            // comes up: the request teaches the gateway its address, which
            // a gateway that asked first, while the card was not up, would
            // otherwise wait for (a second on Spark's user network).
            let silent = switch.as_ref().and_then(|switch| {
                let cards: Vec<&Card> = vm
                    .net
                    .iter()
                    .chain(peer.as_ref().and_then(|p| p.net.as_ref()))
                    .collect();
                cards
                    .into_iter()
                    .find(|card| card.gateway != [0; 4] && !switch.asked(card.ip, card.gateway))
                    .map(|card| {
                        format!(
                            "{:?} never asked for its gateway {:?}",
                            card.ip, card.gateway
                        )
                    })
            });
            drop(switch);
            // What the guest left on its root disk, seen from the host.
            let left = match (&out, t.root) {
                // After a device that failed, the disk is as a power cut
                // leaves it: consistent, and no more is asked.
                (Ok(out), true) if !out.timed_out && !t.fault.is_empty() => burrow::open(&disks[0])
                    .and_then(|mut fs| fs.check().map_err(|e| format!("the check fails: {e:?}")))
                    .err(),
                (Ok(out), true) if !out.timed_out => {
                    check_image(&disks[0], t.program)
                        .and_then(|()| {
                            let first = disks.len() - t.mounts.len();
                            t.mounts.iter().zip(&disks[first..]).try_for_each(
                                |((label, _), image)| check_volume(image, label, t.program),
                            )
                        })
                        .and_then(|()| {
                            shares
                                .iter()
                                .try_for_each(|share| check_share(share, t.program))
                        })
                        .err()
                }
                _ => None,
            };
            for disk in &disks {
                let _ = std::fs::remove_file(disk);
            }
            let out = out?;
            let problem = if out.timed_out {
                Some(format!("no exit after {} s", timeout.as_secs()))
            } else if out.guest_exit != Some(t.exit)
                && !out.guest_exit.is_some_and(|code| t.exit_or.contains(&code))
            {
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
                // The wasm kernel has one CPU whatever it is given, and its
                // return addresses are on a stack of the engine's that it
                // cannot read.
                let expect: Vec<&str> = t
                    .expect
                    .iter()
                    .filter(|want| !wasm || **want != "  at 0x")
                    .map(|want| match *want {
                        "4 of 4 CPUs online" if wasm => "1 of 1 CPUs online",
                        want => want,
                    })
                    .collect();
                missing(&out.console, &expect)
                    .map(|want| format!("console lacks {want:?}"))
                    .or(t.control.and_then(|host| {
                        control::missing(&out.heard, host.heard).map(|want| {
                            format!("the host did not hear {want:?}, but {:?}", out.heard)
                        })
                    }))
                    .or(left.map(|e| format!("the disk afterwards: {e}")))
                    .or(silent)
                    .or(unreported(t, &out.console))
                    .or((matches!(t.net, Net::Serve(_))
                        && !served.load(std::sync::atomic::Ordering::Acquire))
                    .then(|| "the host did not get back what it sent the guest".to_string()))
                    .or(match &peer_out {
                        Some(Err(why)) => Some(format!("the other machine: {why}")),
                        Some(Ok(peer))
                            if peer.guest_exit != Some(0)
                                || !peer.console.iter().any(|l| l.contains("net: ok")) =>
                        {
                            Some(format!(
                                "the other machine did not end well:\n{}",
                                peer.console.join("\n")
                            ))
                        }
                        _ => None,
                    })
            };
            match problem {
                None => {
                    println!("PASS  {label}  ({:.2} s)", out.elapsed.as_secs_f64());
                    // The console of a test that passes, for whoever
                    // wants to read what it did.
                    if std::env::var_os("JK_CONSOLE").is_some() {
                        for line in &out.console {
                            println!("    | {line}");
                        }
                    }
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
        // The power cut at every instant of a short workload, on a VMM
        // that keeps the record of writes: QEMU, and Spark where it runs
        // this architecture.
        if o.filter
            .as_ref()
            .is_none_or(|f| POWER_CUT.contains(f.as_str()))
        {
            let label = format!("{:8} {POWER_CUT}", arch.name());
            if wasm {
                println!("SKIP  {label}: the wasm host keeps no record of writes");
                skipped += 1;
                continue;
            }
            let cannot = matches!(o.vmm, Some(VmmKind::Spark))
                .then(|| Vmm::choose(o.vmm, arch, true).err())
                .flatten();
            if let Some(why) = cannot {
                unable(o, &label, &why, &mut skipped, &mut failed);
            } else {
                let start = std::time::Instant::now();
                match powercut::trial(o, arch, 60, 1) {
                    Ok(_) => {
                        println!("PASS  {label}  ({:.2} s)", start.elapsed().as_secs_f64());
                        passed += 1;
                    }
                    Err(why) => {
                        println!("FAIL  {label}: {why}");
                        failed += 1;
                    }
                }
            }
        }
    }
    println!("{passed} passed, {failed} failed, {skipped} skipped");
    Ok(if failed == 0 { 0 } else { 1 })
}

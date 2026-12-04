//! The Jerboa kernel.
//!
//! One application per VM, with the Linux ABI. This crate is safe Rust: it
//! reaches the machine only through `jk-hal`.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use jk_hal::boot::BootInfo;
use jk_hal::sync::Once;
use jk_hal::{TrapFrame, cpu, power, println};

pub mod arch;
pub mod debug;
pub mod loader;
pub mod log;
pub mod mm;
pub mod process;
pub mod random;
pub mod sched;
pub mod syscall;
pub mod time;
pub mod trap;

/// What the kernel command line asks for.
struct Options {
    /// Arguments of the program: everything after `--`.
    args: Vec<String>,
    /// `env.KEY=VALUE` options, as `KEY=VALUE`.
    env: Vec<String>,
    /// `dump`: print the kernel state when the program ends.
    dump: bool,
    /// `selftest=panic`: panic instead of starting the program.
    selftest_panic: bool,
}

static OPTIONS: Once<Options> = Once::new();

fn parse_cmdline(cmdline: &str) -> Options {
    let mut options = Options { args: Vec::new(), env: Vec::new(), dump: false, selftest_panic: false };
    let mut words = cmdline.split_ascii_whitespace();
    for word in words.by_ref() {
        if word == "--" {
            break;
        }
        if let Some(spec) = word.strip_prefix("trace=") {
            log::configure(spec);
        } else if let Some(pair) = word.strip_prefix("env.") {
            options.env.push(pair.into());
        } else if word == "dump" {
            options.dump = true;
        } else if word == "selftest=panic" {
            options.selftest_panic = true;
        }
        // Anything else is for another kernel or a loader: ignore it.
    }
    options.args = words.map(String::from).collect();
    options
}

/// Entry of the boot CPU.
pub fn main(boot: &'static BootInfo) -> ! {
    mm::frames::init(boot);
    sched::init_cpu();
    let options = OPTIONS.call_once(|| parse_cmdline(boot.cmdline));
    let ram: u64 = boot.ram.as_slice().iter().map(|r| r.len()).sum();
    klog!("Jerboa kernel {} on {}, {} MiB of RAM", env!("CARGO_PKG_VERSION"), arch::NAME, ram >> 20);
    let cpus = cpu::start_secondaries();
    klog!("{cpus} of {} CPUs online", boot.cpus);

    let Some((addr, len)) = boot.payload else {
        klog!("no program to run: boot with a payload (-initrd on QEMU)");
        shutdown(125);
    };
    if options.selftest_panic {
        // The test suite checks that a kernel panic prints where it
        // happened and stops the VM with a failure instead of hanging.
        panic!("self-test: panic requested on the command line");
    }
    let image = loader::Image { addr, len };
    let name = options.args.first().cloned().unwrap_or_else(|| "program".into());
    let started = sched::spawn("init", None, None, move || start_program(image, name));
    assert!(started.is_some(), "no memory to start the program");
    cpu::irq_enable();
    sched::idle_loop()
}

/// Entry of every other CPU.
pub fn secondary_main() -> ! {
    sched::init_cpu();
    cpu::irq_enable();
    sched::idle_loop()
}

/// Loads the program and starts its first thread.
fn start_program(image: loader::Image, name: String) {
    let options = OPTIONS.get().expect("options are parsed at boot");
    let mut args = options.args.clone();
    if args.is_empty() {
        args.push(name.clone());
    }
    let space = mm::AddressSpace::new().expect("no memory for the program's address space");
    let mut seed = [0u8; 16];
    random::fill(&mut seed);
    let start = match loader::load(&space, image, &args, &options.env, seed) {
        Ok(start) => start,
        Err(e) => {
            klog!("cannot run {name}: {e:?}");
            shutdown(126);
        }
    };
    let pid = sched::new_tid();
    let process = process::Process::new(pid, &name, space);
    let frame = TrapFrame::new_user(start.entry, start.sp);
    let main = sched::spawn(&name, Some((process, pid)), None, move || jk_hal::thread::enter_user(&frame));
    assert!(main.is_some(), "no memory for the program's first thread");
}

/// Ends the running user thread. When it is the last of its process, and the
/// process is the application, the VM ends with the process's exit code.
pub fn exit_thread() -> ! {
    // One application per VM: its end is the VM's end. This grows into
    // thread groups and child processes with the phases that add them.
    let code = sched::current_process().map_or(0, |p| p.exit_code());
    shutdown(code)
}

static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

/// Stops the VM, reporting `code` as the program's exit status.
pub fn shutdown(code: i32) -> ! {
    if SHUTTING_DOWN.swap(true, Ordering::AcqRel) {
        // Another CPU is already shutting down.
        cpu::irq_disable();
        power::halt();
    }
    if OPTIONS.get().is_some_and(|o| o.dump) {
        debug::dump_state();
    }
    // The line the host reads the exit status from where the machine has no
    // way to carry it (ARM64 without the control channel).
    println!("jk: exit {code}");
    cpu::irq_disable();
    power::stop_other_cpus();
    power::exit(code)
}

/// How many panics have started: a panic while reporting one must not hide
/// the first, nor loop.
static PANICS: AtomicUsize = AtomicUsize::new(0);

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    cpu::irq_disable();
    let nth = PANICS.fetch_add(1, Ordering::AcqRel);
    let print = jk_hal::console::print_unlocked;
    if nth < 2 {
        power::stop_other_cpus();
        print(format_args!("\nKERNEL PANIC on cpu {}: {}\n", cpu::id(), info));
    }
    if nth == 0 {
        jk_hal::backtrace(|addr| print(format_args!("  at {addr:#x}\n")));
        debug::dump_state();
    }
    print(format_args!("jk: exit 255\n"));
    power::exit(255)
}

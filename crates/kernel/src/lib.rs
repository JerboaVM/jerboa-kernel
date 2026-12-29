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

use jk_core::layout::Layout;
use jk_hal::addr::USER_END;
use jk_hal::boot::BootInfo;
use jk_hal::sync::Once;
use jk_hal::{TrapFrame, cpu, power, println};

pub mod arch;
pub mod control;
pub mod debug;
pub mod dev;
pub mod fs;
pub mod futex;
pub mod loader;
pub mod log;
pub mod mm;
pub mod net;
pub mod process;
pub mod profile;
pub mod random;
pub mod sched;
pub mod signal;
pub mod sync;
pub mod syscall;
pub mod time;
pub mod timers;
pub mod trap;
pub mod uaccess;
mod vdso;
#[cfg(target_family = "wasm")]
pub mod wasi;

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
    /// `selftest=disk`: exercise the last disk, destroying what it holds,
    /// instead of starting the program.
    selftest_disk: bool,
    /// `time=SECONDS`: the wall-clock time at boot, in seconds since the
    /// Unix epoch, for a machine without a clock.
    time: Option<u64>,
    /// `aslr=off` clears it: the program's addresses are then the same at
    /// every boot.
    aslr: bool,
    /// `fork=N`: the application may make copies of itself, up to N
    /// processes at once with the first. Over what the image says.
    fork: Option<u32>,
    /// `user=UID[:GID]`: who the application runs as. Over what the image
    /// says.
    user: Option<(u32, u32)>,
}

static OPTIONS: Once<Options> = Once::new();

fn parse_cmdline(cmdline: &str) -> Options {
    let mut options = Options {
        args: Vec::new(),
        env: Vec::new(),
        dump: false,
        selftest_panic: false,
        selftest_disk: false,
        time: None,
        aslr: true,
        fork: None,
        user: None,
    };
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
        } else if word == "selftest=disk" {
            options.selftest_disk = true;
        } else if word == "aslr=off" {
            options.aslr = false;
        } else if let Some(entries) = word.strip_prefix("disk.queue=") {
            // `disk.queue=N`: disks use a queue of at most N entries, for
            // tests of a queue that is full most of the time.
            if let Ok(entries) = entries.parse() {
                dev::blk::limit_queue(entries);
            }
        } else if let Some(micros) = word.strip_prefix("idle.poll=") {
            // `idle.poll=MICROSECONDS`: the longest an idle CPU stays
            // awake before it halts; see `sched::idle_loop`.
            if let Ok(micros) = micros.parse::<u64>() {
                sched::set_idle_poll(micros.saturating_mul(1000));
            }
        } else if let Some(hz) = word.strip_prefix("profile=") {
            // `profile=HZ`: sample where every CPU is that often, and
            // print the count at the end; see `profile`.
            if let Ok(hz) = hz.parse() {
                profile::start(hz);
            }
        } else if let Some(most) = word.strip_prefix("fork=") {
            options.fork = most.parse().ok();
        } else if let Some(who) = word.strip_prefix("user=") {
            let (uid, gid) = who.split_once(':').unwrap_or((who, who));
            if let (Ok(uid), Ok(gid)) = (uid.parse(), gid.parse()) {
                options.user = Some((uid, gid));
            }
        } else if let Some(seconds) = word.strip_prefix("time=") {
            options.time = seconds.parse().ok();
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
    random::init(boot);
    // The machine's clock where it has one; a `time=` option otherwise,
    // until the control channel brings the time.
    if let Some(seconds) = boot.wall_clock.or(options.time) {
        time::set_realtime(seconds.saturating_mul(1_000_000_000));
    }
    vdso::init();
    let ram: u64 = boot.ram.as_slice().iter().map(|r| r.len()).sum();
    klog!(
        "Jerboa kernel {} on {}, {} MiB of RAM",
        env!("CARGO_PKG_VERSION"),
        arch::NAME,
        ram >> 20
    );
    let cpus = cpu::start_secondaries();
    klog!("{cpus} of {} CPUs online", boot.cpus);
    dev::init(boot);

    if options.selftest_disk {
        let started = sched::spawn(
            sched::Spawn {
                name: "selftest",
                process: None,
                tls: None,
                inherit: false,
            },
            || shutdown(dev::selftest::disk()),
        );
        assert!(started.is_some(), "no memory to start the self-test");
        cpu::irq_enable();
        sched::idle_loop()
    }

    if options.selftest_panic {
        // The test suite checks that a kernel panic prints where it
        // happened and stops the VM with a failure instead of hanging.
        panic!("self-test: panic requested on the command line");
    }
    let payload = boot
        .payload
        .map(|(addr, len)| loader::Image::Memory { addr, len });
    let started = sched::spawn(
        sched::Spawn {
            name: "init",
            process: None,
            tls: None,
            inherit: false,
        },
        move || start_program(payload),
    );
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

/// Mounts the root disk, finds the program and starts its first thread.
fn start_program(payload: Option<loader::Image>) {
    let options = OPTIONS.get().expect("options are parsed at boot");
    // What the VMM says the program runs with. A machine with the
    // channel and a host that does not answer does not start: running
    // with half a configuration is worse than not running.
    let config = match control::configure() {
        Ok(config) => config,
        Err(e) => {
            klog!("control: no configuration from the host ({e:?}); not starting");
            shutdown(124);
        }
    };
    fs::disk::mount_root();
    // What the image says of itself. An image whose manifest is damaged
    // does not start as if it had none: it might then run as somebody
    // else, or something else.
    let manifest = match fs::disk::root_manifest() {
        Ok(manifest) => manifest.unwrap_or_default(),
        Err(e) => {
            report!(
                crate::log::ERR,
                "the image's manifest cannot be read ({e:?}); not starting"
            );
            shutdown(125);
        }
    };
    if let Some(most) = options.fork.or(manifest.fork) {
        process::allow_fork(most);
    }
    if let Some((uid, gid)) = options.user.or(manifest.user) {
        process::start_as(uid, gid);
    }
    // The environment: the image's, then the command line's over it, then
    // the host's over both, key by key.
    let mut env = manifest.env.clone();
    let set = |env: &mut Vec<String>, pair: String| {
        let key = |p: &str| p.split_once('=').map_or(p.len(), |(k, _)| k.len());
        let name = String::from(&pair[..key(&pair)]);
        env.retain(|p| p[..key(p)] != name);
        env.push(pair);
    };
    for pair in &options.env {
        set(&mut env, pair.clone());
    }
    if let Some(config) = &config {
        if config.boot_time_ns != 0 {
            time::set_realtime(config.boot_time_ns);
        }
        for (key, value) in &config.env {
            set(&mut env, alloc::format!("{key}={value}"));
        }
    }
    match &config {
        Some(config) => net::init(&config.nets, &config.dns),
        // No host to say: the machine still talks to itself.
        None => net::init(&[], &[]),
    }
    if let Some(config) = &config {
        fs::mount::set_up(&config.mounts);
    }
    // The program is the one the boot loader put in memory, or else the
    // file the first argument names; with no arguments, what the image
    // says it runs.
    let mut args = options.args.clone();
    if args.is_empty()
        && payload.is_none()
        && let Some(program) = &manifest.program
    {
        args.push(program.clone());
        args.extend(manifest.args.iter().cloned());
    }
    let image = match (payload, args.first()) {
        (Some(image), _) => image,
        (None, Some(path)) => match loader::Image::open(path) {
            Ok(image) => image,
            Err(e) => {
                report!(crate::log::ERR, "cannot run {path}: {}", e.name());
                shutdown(127);
            }
        },
        (None, None) => {
            klog!(
                "no program to run: the image names none; name one after `--`, or boot with one in memory"
            );
            shutdown(125);
        }
    };
    let name = args.first().cloned().unwrap_or_else(|| "program".into());
    if args.is_empty() {
        args.push(name.clone());
    }
    // Where the image, the heap, the mappings and the stack go: different
    // at every boot unless `aslr=off` asks for addresses that repeat.
    let layout = if options.aslr {
        let mut bits = [0u8; 16];
        random::fill(&mut bits);
        let half = |at: usize| u64::from_le_bytes(bits[at..at + 8].try_into().unwrap_or([0; 8]));
        Layout::randomized(USER_END, [half(0), half(8)])
    } else {
        Layout::fixed(USER_END)
    };
    let space = mm::AddressSpace::new(layout).expect("no memory for the program's address space");
    let mut seed = [0u8; 16];
    random::fill(&mut seed);
    // A program that is WebAssembly itself has no registers to start with:
    // the host runs its entry.
    let native = loader::is_wasm(&image);
    let loaded = if native {
        loader::load_wasm(&space, &image, &args, &env)
    } else {
        loader::load(&space, image, &args, &env, seed)
    };
    let start = match loaded {
        Ok(start) => start,
        Err(e) => {
            report!(crate::log::ERR, "cannot run {name}: {e:?}");
            shutdown(126);
        }
    };
    let pid = sched::new_tid();
    let process = process::Process::new(pid, &name, space);
    process.sigreturn.store(start.sigreturn, Ordering::Relaxed);
    if let Some(cwd) = &manifest.cwd {
        match fs::disk::working_directory(cwd) {
            Ok(dir) => *process.cwd.lock() = Some(dir),
            Err(e) => {
                report!(crate::log::ERR, "cannot start in {cwd}: {}", e.name());
                shutdown(126);
            }
        }
    }
    let running = process.clone();
    let frame = TrapFrame::new_user(start.entry, start.sp);
    let main = sched::spawn(
        sched::Spawn {
            name: &name,
            process: Some((process, pid)),
            tls: None,
            inherit: false,
        },
        move || {
            #[cfg(target_family = "wasm")]
            if native {
                wasi::run()
            }
            jk_hal::thread::enter_user(&frame)
        },
    );
    assert!(main.is_some(), "no memory for the program's first thread");
    control::started(&running);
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
    profile::report();
    // What the program wrote and never synced is written now: an orderly
    // end loses nothing.
    fs::disk::settle();
    if let Some(bytes) = dev::balloon::reported() {
        klog!("memory: {} MiB reported free to the host", bytes >> 20);
    }
    // The line the host reads the exit status from where the machine has no
    // way to carry it (ARM64 without the control channel). Before `EXIT`:
    // a host may end the machine the moment it has that, and the line
    // would never be seen.
    println!("jk: exit {code}");
    control::exit(code);
    cpu::irq_disable();
    power::stop_other_cpus();
    power::exit(code)
}

/// How many panics have started: a panic while reporting one must not hide
/// the first, nor loop.
static PANICS: AtomicUsize = AtomicUsize::new(0);

/// The CPU that reports the panic.
static PANIC_CPU: AtomicUsize = AtomicUsize::new(usize::MAX);

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    cpu::irq_disable();
    // Only the first CPU to panic reports: a second CPU that panics at the
    // same time (usually on the same broken state) would interleave its
    // report with the first and race it to the power-off.
    let me = cpu::id();
    if let Err(owner) =
        PANIC_CPU.compare_exchange(usize::MAX, me, Ordering::AcqRel, Ordering::Acquire)
        && owner != me
    {
        power::halt();
    }
    let nth = PANICS.fetch_add(1, Ordering::AcqRel);
    let print = jk_hal::console::print_unlocked;
    if nth < 2 {
        power::stop_other_cpus();
        print(format_args!(
            "\nKERNEL PANIC on cpu {}: {}\n",
            cpu::id(),
            info
        ));
    }
    if nth == 0 {
        jk_hal::backtrace(|addr| print(format_args!("  at {addr:#x}\n")));
        debug::dump_state();
    }
    print(format_args!("jk: exit 255\n"));
    power::exit(255)
}

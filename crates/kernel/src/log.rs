//! Kernel messages and the trace buffers.
//!
//! `klog!` writes a timestamped line to the console. `trace!` records an
//! event in the per-CPU ring of its CPU when its category is enabled on the
//! command line (`trace=sched,syscall`); `trace=...,echo` also prints each
//! event as it happens. The rings are printed by the state dump, so a panic
//! shows what every CPU did last.

use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use jk_hal::cpu::{self, MAX_CPUS};
use jk_hal::sync::SpinLock;
use jk_hal::{println, time};

/// Writes a timestamped line to the console.
#[macro_export]
macro_rules! klog {
    ($($arg:tt)*) => { $crate::log::log(format_args!($($arg)*)) };
}

/// Writes a line to the console and, when the host listens on the control
/// channel, sends it as `LOG` with a syslog level: what an operator of the
/// VM must see even when the console is the program's.
#[macro_export]
macro_rules! report {
    ($level:expr, $($arg:tt)*) => { $crate::log::report($level, format_args!($($arg)*)) };
}

/// Records a trace event of category `$cat` (a [`Cat`](crate::log::Cat) variant).
#[macro_export]
macro_rules! trace {
    ($cat:ident, $($arg:tt)*) => {
        if $crate::log::enabled($crate::log::Cat::$cat) {
            $crate::log::trace($crate::log::Cat::$cat, format_args!($($arg)*));
        }
    };
}

/// Prints `args` with the time since boot in front.
pub fn log(args: fmt::Arguments) {
    let ns = time::now_ns();
    println!(
        "[{:5}.{:06}] {}",
        ns / 1_000_000_000,
        (ns / 1000) % 1_000_000,
        args
    );
}

/// The syslog levels `report!` uses.
pub const ERR: u8 = 3;
pub const WARNING: u8 = 4;

pub fn report(level: u8, args: fmt::Arguments) {
    log(args);
    crate::control::log(level, args);
}

/// What a trace event is about.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Cat {
    Sched = 0,
    Syscall = 1,
    Mm = 2,
    Irq = 3,
    Proc = 4,
}

const NAMES: [(&str, Cat); 5] = [
    ("sched", Cat::Sched),
    ("syscall", Cat::Syscall),
    ("mm", Cat::Mm),
    ("irq", Cat::Irq),
    ("proc", Cat::Proc),
];

static ENABLED: AtomicU32 = AtomicU32::new(0);
static ECHO: AtomicBool = AtomicBool::new(false);

/// Enables the categories of a `trace=` option: names separated by commas,
/// `all`, and `echo`. Unknown names are reported and ignored.
pub fn configure(spec: &str) {
    for name in spec.split(',').filter(|n| !n.is_empty()) {
        match name {
            "echo" => ECHO.store(true, Ordering::Relaxed),
            "all" => ENABLED.store(u32::MAX, Ordering::Relaxed),
            _ => match NAMES.iter().find(|(n, _)| *n == name) {
                Some(&(_, cat)) => {
                    ENABLED.fetch_or(1 << cat as u8, Ordering::Relaxed);
                }
                None => klog!("trace: unknown category {name:?}"),
            },
        }
    }
}

/// Whether events of `cat` are recorded.
pub fn enabled(cat: Cat) -> bool {
    ENABLED.load(Ordering::Relaxed) & (1 << cat as u8) != 0
}

const TEXT: usize = 104;
const EVENTS: usize = 256;

#[derive(Clone, Copy)]
struct Event {
    ns: u64,
    cat: Cat,
    len: u8,
    text: [u8; TEXT],
}

struct Ring {
    events: [Event; EVENTS],
    next: usize,
    count: usize,
}

static RINGS: [SpinLock<Ring>; MAX_CPUS] = [const {
    SpinLock::new(Ring {
        events: [Event {
            ns: 0,
            cat: Cat::Sched,
            len: 0,
            text: [0; TEXT],
        }; EVENTS],
        next: 0,
        count: 0,
    })
}; MAX_CPUS];

/// Formats into a fixed buffer, dropping what does not fit.
struct Cut<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl Write for Cut<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let room = self.buf.len() - self.len;
        // Cut on a character boundary so the text stays valid UTF-8.
        let mut n = s.len().min(room);
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

/// Records one event. Use the `trace!` macro, which checks the category first.
pub fn trace(cat: Cat, args: fmt::Arguments) {
    let mut event = Event {
        ns: time::now_ns(),
        cat,
        len: 0,
        text: [0; TEXT],
    };
    let mut cut = Cut {
        buf: &mut event.text,
        len: 0,
    };
    let _ = cut.write_fmt(args);
    event.len = cut.len as u8;
    let cpu = cpu::id();
    if ECHO.load(Ordering::Relaxed) {
        print_event(cpu, &event);
    }
    let mut ring = RINGS[cpu].lock();
    let at = ring.next;
    ring.events[at] = event;
    ring.next = (at + 1) % EVENTS;
    ring.count = (ring.count + 1).min(EVENTS);
}

fn print_event(cpu: usize, e: &Event) {
    let text = core::str::from_utf8(&e.text[..e.len as usize]).unwrap_or("?");
    println!(
        "[{:5}.{:06}] cpu{cpu} {:?}: {text}",
        e.ns / 1_000_000_000,
        (e.ns / 1000) % 1_000_000,
        e.cat
    );
}

/// Prints the last `last` events of every CPU, oldest first.
pub fn dump(last: usize) {
    for (cpu, ring) in RINGS.iter().enumerate() {
        // The dump may run from a panic on a CPU that holds its ring.
        let Some(ring) = ring.try_lock() else {
            println!("trace: cpu{cpu} ring is locked");
            continue;
        };
        let n = ring.count.min(last);
        for i in 0..n {
            print_event(cpu, &ring.events[(ring.next + EVENTS - n + i) % EVENTS]);
        }
    }
}

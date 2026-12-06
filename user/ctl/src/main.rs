//! What a program sees of the control channel: its environment, the host
//! name and the time it was given, and the signals the host sends.
//!
//! The first argument says what to do after printing those: `term` waits
//! for SIGTERM and exits with 7, `usr1` waits for SIGUSR1 and exits with
//! 0, `deaf` ignores SIGTERM and never exits, `nap` exits with 3 after
//! half a second, `missing` makes a system call no kernel has (400) and
//! exits with 3. Without one it exits with 3 at once.

use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

unsafe extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
    fn gethostname(name: *mut c_void, len: usize) -> i32;
    fn pause() -> i32;
    fn syscall(nr: i64, ...) -> i64;
}

const SIGUSR1: i32 = 10;
const SIGTERM: i32 = 15;
const SIG_IGN: usize = 1;

static GOT: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(sig: i32) {
    GOT.store(sig, Ordering::SeqCst);
}

/// Sleeps until a handler has run, and returns its signal.
fn wait() -> i32 {
    loop {
        let got = GOT.load(Ordering::SeqCst);
        if got != 0 {
            return got;
        }
        // SAFETY: returns when a signal has been handled. One that came
        // just before is found by the short sleeps a signal also ends.
        unsafe { pause() };
    }
}

fn main() {
    for name in ["GREETING", "KEEP", "ADDED"] {
        match std::env::var(name) {
            Ok(value) => println!("env {name}={value}"),
            Err(_) => println!("env {name} is not set"),
        }
    }
    let mut name = [0u8; 65];
    // SAFETY: a buffer of the length given.
    unsafe { gethostname(name.as_mut_ptr().cast(), name.len()) };
    let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
    println!("host {}", String::from_utf8_lossy(&name[..end]));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // To the hundred seconds: the VM has been up for less.
    println!("clock {}xx", now / 100);

    let mode = std::env::args().nth(1).unwrap_or_default();
    // SAFETY: handlers that store one integer.
    unsafe {
        match mode.as_str() {
            "term" => signal(SIGTERM, on_signal as *const () as usize),
            "usr1" => signal(SIGUSR1, on_signal as *const () as usize),
            "deaf" => signal(SIGTERM, SIG_IGN),
            _ => 0,
        };
    }
    println!("ctl: listening");
    match mode.as_str() {
        "term" | "usr1" => {
            let got = wait();
            println!("ctl: signal {got}");
            std::process::exit(if got == SIGTERM { 7 } else { 0 });
        }
        "deaf" => loop {
            std::thread::sleep(Duration::from_secs(3600));
        },
        "nap" => {
            // Long enough for the kernel to have read what the host
            // said when this program started listening.
            std::thread::sleep(Duration::from_millis(500));
            println!("ctl: still here");
        }
        "missing" => {
            // SAFETY: a number no Linux assigns; the answer is ENOSYS.
            let r = unsafe { syscall(400) };
            println!("ctl: system call 400 gave {r}");
        }
        _ => {}
    }
    std::process::exit(3);
}

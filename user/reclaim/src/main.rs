//! Memory a program frees goes back to the host, and what the program
//! holds does not.
//!
//! The program takes the megabytes its argument says, writes every page,
//! waits past the kernel's reporting delay and checks that every page
//! still holds what it wrote. Then it frees them, waits again, so the
//! kernel can tell the host they are free, and takes them once more:
//! they must read as zeros, as new memory does, wherever the host put
//! them. The last line is `reclaim: ok`. It passes on Linux as it is.
//!
//! That the memory reached the host is the kernel's to say, at the end:
//! `memory: N MiB reported free to the host`.

use std::ffi::c_void;
use std::time::Duration;

unsafe extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64)
    -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
}

const PAGE: usize = 4096;
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_PRIVATE: i32 = 2;
const MAP_ANONYMOUS: i32 = 0x20;
/// Longer than the kernel waits before it reports freed memory.
const WAIT: Duration = Duration::from_secs(3);

fn check(what: &str, ok: bool) {
    if ok {
        println!("ok: {what}");
    } else {
        println!("FAIL: {what}");
        std::process::exit(1);
    }
}

fn take(len: usize) -> &'static mut [u64] {
    // SAFETY: a new private anonymous mapping, used only through the
    // slice until `give_back`.
    unsafe {
        let p = mmap(
            core::ptr::null_mut(),
            len,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            -1,
            0,
        );
        check("the memory is given", p as isize != -1);
        core::slice::from_raw_parts_mut(p.cast(), len / 8)
    }
}

fn give_back(words: &'static mut [u64]) {
    let len = words.len() * 8;
    // SAFETY: the whole mapping from `take`, not used again.
    check(
        "the memory is freed",
        unsafe { munmap(words.as_mut_ptr().cast(), len) } == 0,
    );
}

/// A value for word `i` that no other word, and no page of zeros, holds.
fn pattern(i: usize) -> u64 {
    (i as u64 ^ 0x5a5a_5a5a_5a5a_5a5a).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1
}

fn main() {
    let mib: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .expect("usage: reclaim MEGABYTES");
    let len = mib << 20;
    let step = PAGE / 8;

    let words = take(len);
    for i in (0..words.len()).step_by(step) {
        words[i] = pattern(i);
    }
    std::thread::sleep(WAIT);
    check(
        "memory in use is not taken while the kernel reports what is free",
        (0..words.len())
            .step_by(step)
            .all(|i| words[i] == pattern(i)),
    );
    give_back(words);
    std::thread::sleep(WAIT);

    let words = take(len);
    check(
        "memory freed and taken again reads as zeros",
        words.iter().all(|&w| w == 0),
    );
    for i in (0..words.len()).step_by(step) {
        words[i] = pattern(i);
    }
    check(
        "and holds what is written to it",
        (0..words.len())
            .step_by(step)
            .all(|i| words[i] == pattern(i)),
    );
    give_back(words);
    println!("reclaim: ok");
}

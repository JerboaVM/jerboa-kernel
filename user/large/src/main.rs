//! A program whose file is larger than the memory it is given: it can
//! only run if its pages come from the disk as they are touched, and are
//! not all read when it starts.
//!
//! The last line is `large: ok`. It passes on Linux as it is.

use std::hint::black_box;
use std::sync::atomic::{AtomicU8, Ordering};

const PAGE: usize = 4096;
/// Data the program only reads: most of the file.
const BALLAST: usize = 68 << 20;
/// Data it may write.
const CHANGED: usize = 2 << 20;
/// Memory that is not in the file at all.
const EMPTY: usize = 1 << 20;

static READ_ONLY: [u8; BALLAST] = [0xa5; BALLAST];
static WRITABLE: [AtomicU8; CHANGED] = [const { AtomicU8::new(0x5a) }; CHANGED];
static ZEROS: [AtomicU8; EMPTY] = [const { AtomicU8::new(0) }; EMPTY];

fn check(what: &str, ok: bool) {
    if ok {
        println!("ok: {what}");
    } else {
        println!("FAIL: {what}");
        std::process::exit(1);
    }
}

fn main() {
    // A byte in every sixty-fourth page, and the two ends.
    let data = black_box(&READ_ONLY);
    let sampled = (0..BALLAST).step_by(64 * PAGE).all(|i| data[i] == 0xa5);
    check(
        "data all over a program larger than memory",
        sampled && data[0] == 0xa5 && data[BALLAST - 1] == 0xa5,
    );

    // Writing to the program's data changes the page written and no
    // other: the neighbours still come from the file.
    let writable = black_box(&WRITABLE);
    for i in (0..CHANGED).step_by(16 * PAGE) {
        writable[i + 1].store(i as u8, Ordering::Relaxed);
    }
    let kept = (0..CHANGED).step_by(16 * PAGE).all(|i| {
        writable[i].load(Ordering::Relaxed) == 0x5a
            && writable[i + 1].load(Ordering::Relaxed) == i as u8
            && writable[i + 2].load(Ordering::Relaxed) == 0x5a
            && writable[(i + 8 * PAGE).min(CHANGED - 1)].load(Ordering::Relaxed) == 0x5a
    });
    check("data the program writes to", kept);

    // What follows the data in memory is zeros, whatever follows it in
    // the file.
    let zeros = black_box(&ZEROS);
    check(
        "memory the file does not hold is zeros",
        zeros.iter().all(|b| b.load(Ordering::Relaxed) == 0),
    );
    println!("large: ok");
}

//! State dumps for debugging.

use jk_hal::println;

use crate::mm::frames;
use crate::{log, sched};

/// Prints what the kernel knows about itself to the console: memory, CPUs,
/// threads and the last trace events. Safe to call from the panic path.
pub fn dump_state() {
    println!("---- kernel state ----");
    let (total, used) = frames::usage();
    let (small, large) = jk_hal::heap::usage();
    println!(
        "memory: {used} of {total} frames in use; heap {small} frames in size classes, {large} in large blocks"
    );
    sched::dump();
    crate::net::dump();
    log::dump(32);
    println!("----------------------");
}

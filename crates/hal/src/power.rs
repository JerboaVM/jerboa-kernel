//! Stopping the machine.

use crate::arch;

/// Powers the VM off, reporting `code` where the machine has a way to.
pub fn exit(code: i32) -> ! {
    arch::exit(code)
}

/// Stops this CPU for good, with interrupts off.
pub fn halt() -> ! {
    arch::halt()
}

/// Stops every other CPU. Used by the panic path so its report is not
/// interleaved with, or made worse by, CPUs that keep running.
pub fn stop_other_cpus() {
    arch::stop_other_cpus();
}

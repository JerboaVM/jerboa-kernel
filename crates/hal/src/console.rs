//! The kernel console: the architecture's UART, output only.

use core::fmt::{self, Write};

use crate::arch;
use crate::sync::SpinLock;

struct Uart;

impl Write for Uart {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        write_raw(s.as_bytes());
        Ok(())
    }
}

fn write_raw(bytes: &[u8]) {
    for &b in bytes {
        if b == b'\n' {
            arch::console_putc(b'\r');
        }
        arch::console_putc(b);
    }
}

static LOCK: SpinLock<()> = SpinLock::new(());

/// Writes formatted text. Lines from different CPUs do not interleave.
pub fn print(args: fmt::Arguments) {
    let _guard = LOCK.lock();
    let _ = Uart.write_fmt(args);
}

/// Writes bytes as they are (the application's stdout and stderr).
pub fn write(bytes: &[u8]) {
    let _guard = LOCK.lock();
    write_raw(bytes);
}

/// Writes without taking the lock. Only for the panic path, which may have
/// interrupted a CPU that holds it.
pub fn print_unlocked(args: fmt::Arguments) {
    let _ = Uart.write_fmt(args);
}

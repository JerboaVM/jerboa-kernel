//! A program with no C library that reads the memory after its data
//! before it writes anything.
//!
//! That memory is not in the file: it must be zeros. The page it starts in
//! is also the page the data ends in, and in the file that page goes on
//! with whatever comes next (the test harness fills it with ones, to be
//! sure). A kernel that maps the file's page as it is shows that here, and
//! only to a program that reads before it writes: a C library writes
//! first, which is why this one has none.
#![no_std]
#![no_main]

use core::arch::asm;

#[cfg(target_arch = "x86_64")]
mod nr {
    pub const WRITE: usize = 1;
    pub const EXIT_GROUP: usize = 231;
}

#[cfg(target_arch = "aarch64")]
mod nr {
    pub const WRITE: usize = 64;
    pub const EXIT_GROUP: usize = 94;
}

#[cfg(target_arch = "x86_64")]
unsafe fn syscall3(nr: usize, a0: usize, a1: usize, a2: usize) -> isize {
    let ret: isize;
    // SAFETY: the Linux system call convention on x86_64.
    unsafe {
        asm!("syscall", inlateout("rax") nr => ret, in("rdi") a0, in("rsi") a1, in("rdx") a2,
             out("rcx") _, out("r11") _, options(nostack));
    }
    ret
}

#[cfg(target_arch = "aarch64")]
unsafe fn syscall3(nr: usize, a0: usize, a1: usize, a2: usize) -> isize {
    let ret: isize;
    // SAFETY: the Linux system call convention on ARM64.
    unsafe {
        asm!("svc #0", in("x8") nr, inlateout("x0") a0 => ret, in("x1") a1, in("x2") a2, options(nostack));
    }
    ret
}

fn write(bytes: &[u8]) -> isize {
    // SAFETY: `bytes` is a valid buffer for the call.
    unsafe { syscall3(nr::WRITE, 1, bytes.as_ptr() as usize, bytes.len()) }
}

fn exit(code: usize) -> ! {
    loop {
        // SAFETY: ends the process.
        unsafe { syscall3(nr::EXIT_GROUP, code, 0, 0) };
    }
}

/// Data the file holds: it ends in the middle of a page.
static mut DATA: [u8; 24] = *b"data the file does hold\n";
/// Memory the file does not hold. It starts in the page `DATA` ends in,
/// where the file goes on with something else, and takes two more.
static mut ZEROS: [u8; 3 * 4096] = [0; 3 * 4096];

unsafe extern "C" fn start(_stack: *const usize) -> ! {
    let zeros = &raw mut ZEROS as *mut u8;
    let data = &raw mut DATA as *mut u8;
    // Before anything else touches these pages: reading must find zeros
    // already, without a write having made the page the program's own.
    let mut clean = true;
    for i in 0..3 * 4096 {
        // SAFETY: inside `ZEROS`; nothing else runs.
        clean &= unsafe { core::ptr::read_volatile(zeros.add(i)) } == 0;
    }
    if !clean {
        write(b"FAIL: memory after the data, read first, is not zeros\n");
        exit(1);
    }
    write(b"ok: memory after the data, read first, is zeros\n");
    let expected = b"data the file does hold\n";
    let mut same = true;
    for (i, byte) in expected.iter().enumerate() {
        // SAFETY: inside `DATA`.
        same &= unsafe { core::ptr::read_volatile(data.add(i)) } == *byte;
    }
    // Writing next to it changes neither the data nor the other zeros.
    // SAFETY: inside the two statics.
    unsafe {
        core::ptr::write_volatile(zeros.add(1), 7);
        core::ptr::write_volatile(data, b'D');
        same &= core::ptr::read_volatile(zeros) == 0
            && core::ptr::read_volatile(zeros.add(1)) == 7
            && core::ptr::read_volatile(zeros.add(2)) == 0
            && core::ptr::read_volatile(data) == b'D'
            && core::ptr::read_volatile(data.add(1)) == b'a';
    }
    if !same {
        write(b"FAIL: the data next to the zeros\n");
        exit(1);
    }
    write(b"raw-bss: ok\n");
    exit(0)
}

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".global _start",
    "_start:",
    "mov rdi, rsp",
    "and rsp, -16",
    "call {start}",
    "ud2",
    start = sym start,
);

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    ".global _start",
    "_start:",
    "mov x0, sp",
    "bl {start}",
    "brk #1",
    start = sym start,
);

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    write(b"raw-bss: panic\n");
    exit(101)
}

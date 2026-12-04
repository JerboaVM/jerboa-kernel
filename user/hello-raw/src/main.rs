//! Hello world with nothing underneath: two system calls made by hand.
//!
//! This is the first program the kernel runs. It needs an ELF loader, a
//! stack, `write` and `exit_group`, and nothing else, so a failure here is a
//! failure of the kernel's foundations rather than of some library call.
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

/// Counts the NUL-terminated string at `p`.
unsafe fn strlen(p: *const u8) -> usize {
    let mut n = 0;
    // SAFETY: the caller passes a NUL-terminated string from the kernel.
    while unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    n
}

/// Called with the stack the kernel built: argc, argv, envp, auxv.
unsafe extern "C" fn start(stack: *const usize) -> ! {
    write(b"Hello from user mode (raw system calls)\n");
    // SAFETY: the kernel's initial stack layout.
    let argc = unsafe { *stack };
    for i in 0..argc {
        // SAFETY: argv has `argc` valid pointers.
        let arg = unsafe { *stack.add(1 + i) as *const u8 };
        write(b"arg: ");
        // SAFETY: each argument is NUL-terminated.
        write(unsafe { core::slice::from_raw_parts(arg, strlen(arg)) });
        write(b"\n");
    }
    // A write to a bad address must fail with EFAULT, not kill the program.
    // SAFETY: the kernel must reject the pointer.
    let bad = unsafe { syscall3(nr::WRITE, 1, 0x10, 8) };
    if bad != -14 {
        write(b"FAIL: write from a bad address did not return EFAULT\n");
        exit(1);
    }
    // `--fault`: the program dies on a bad pointer, as a broken one would.
    // SAFETY: argv[1] is a valid NUL-terminated string when argc is 2.
    if argc == 2
        && unsafe {
            let arg = *stack.add(2) as *const u8;
            core::slice::from_raw_parts(arg, strlen(arg)) == b"--fault"
        }
    {
        // SAFETY: none; the write is meant to fault.
        unsafe { core::ptr::write_volatile(0x1000 as *mut u8, 1) };
        write(b"FAIL: a write to an unmapped page went through\n");
        exit(1);
    }
    write(b"raw: ok\n");
    exit(argc.saturating_sub(1) * 7)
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
    write(b"hello-raw: panic\n");
    exit(101)
}

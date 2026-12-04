// The code of the vDSO: functions the kernel maps into every program and
// that run in user mode, with the C calling convention.
//
// The kernel copies these bytes to offset 0x800 of the vDSO page and maps
// the clock's data page right before that page, so the data is 0x1800
// bytes below jk_vdso_text. It holds three 64-bit words: the counter value
// at boot, nanoseconds per counter tick as a 32.32 fixed-point number, and
// what to add to the time since boot to get the time since the Unix epoch.
// The arithmetic is the kernel's own (arch::now_ns), so that a time read
// here and one read through a system call are on the same clock.
//
// Position independent, no stack, only caller-saved registers.

.pushsection .rodata.vdso, "a"
.balign 16
.global jk_vdso_text
.global jk_vdso_clock_gettime
.global jk_vdso_gettimeofday
.global jk_vdso_sigreturn
.global jk_vdso_text_end
jk_vdso_text:

// x12 = nanoseconds since boot. Uses x9, x13, x14.
.macro vdso_now
    adr     x9, jk_vdso_text
    sub     x9, x9, #0x1000
    sub     x9, x9, #0x800
    isb                             // read the counter after what came before
    mrs     x12, cntvct_el0
    ldp     x13, x14, [x9]
    sub     x12, x12, x13
    mul     x13, x12, x14
    umulh   x12, x12, x14
    extr    x12, x12, x13, #32      // the 128-bit product >> 32
.endm

// x14 = x12 / 10^9, x12 = x12 % 10^9. Uses x13.
.macro vdso_split
    mov     x13, #0xca00
    movk    x13, #0x3b9a, lsl #16   // 1 000 000 000
    udiv    x14, x12, x13
    msub    x12, x14, x13, x12
.endm

// int __kernel_clock_gettime(clockid_t clock, struct timespec *ts)
// The clocks that only need the counter are answered here; the others
// (CPU time, unknown ids) go to the kernel.
jk_vdso_clock_gettime:
    cmp     w0, #7
    b.hi    2f
    mov     w10, #1
    lsl     w10, w10, w0
    mov     w15, #0xd2              // MONOTONIC, MONOTONIC_RAW, MONOTONIC_COARSE, BOOTTIME
    tst     w10, w15
    b.ne    1f
    mov     w15, #0x21              // REALTIME, REALTIME_COARSE
    tst     w10, w15
    b.eq    2f
    vdso_now
    ldr     x11, [x9, #16]
    add     x12, x12, x11
    vdso_split
    stp     x14, x12, [x1]
    mov     w0, #0
    ret
1:  vdso_now
    vdso_split
    stp     x14, x12, [x1]
    mov     w0, #0
    ret
2:  mov     x8, #113                // clock_gettime
    svc     #0
    ret

// int __kernel_gettimeofday(struct timeval *tv, struct timezone *tz)
jk_vdso_gettimeofday:
    cbz     x0, 1f
    vdso_now
    ldr     x11, [x9, #16]
    add     x12, x12, x11
    vdso_split
    mov     x13, #1000
    udiv    x12, x12, x13           // microseconds
    stp     x14, x12, [x0]
1:  cbz     x1, 2f
    str     xzr, [x1]               // UTC, no daylight saving
2:  mov     w0, #0
    ret

// Where a signal handler returns to when it names no restorer of its own.
// The two instructions are what debuggers and unwinders recognize as a
// signal frame.
jk_vdso_sigreturn:
    mov     x8, #139                // rt_sigreturn
    svc     #0
jk_vdso_text_end:
.popsection

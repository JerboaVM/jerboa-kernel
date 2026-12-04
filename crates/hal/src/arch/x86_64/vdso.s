# The code of the vDSO: functions the kernel maps into every program and
# that run in user mode, with the C calling convention.
#
# The kernel copies these bytes to offset 0x800 of the vDSO page and maps
# the clock's data page right before that page, so the data is 0x1800
# bytes below jk_vdso_text. It holds three 64-bit words: the TSC value at
# boot, nanoseconds per TSC tick as a 32.32 fixed-point number, and what
# to add to the time since boot to get the time since the Unix epoch. The
# arithmetic is the kernel's own (arch::now_ns), so that a time read here
# and one read through a system call are on the same clock.
#
# Position independent, no stack, only caller-saved registers.

.pushsection .rodata.vdso, "a"
.balign 16
.global jk_vdso_text
.global jk_vdso_clock_gettime
.global jk_vdso_gettimeofday
.global jk_vdso_time
.global jk_vdso_sigreturn
.global jk_vdso_text_end
jk_vdso_text:

.set VDSO_DATA, jk_vdso_text - 0x1800

# rax = nanoseconds since boot. Uses rdx.
.macro vdso_now
    lfence                          # read the TSC after what came before
    rdtsc
    shlq    $32, %rdx
    orq     %rdx, %rax
    subq    VDSO_DATA(%rip), %rax
    mulq    VDSO_DATA+8(%rip)       # rdx:rax = ticks * nanoseconds per tick
    shrdq   $32, %rdx, %rax         # the 128-bit product >> 32
.endm

# int __vdso_clock_gettime(clockid_t clock, struct timespec *ts)
# The clocks that only need the TSC are answered here; the others (CPU
# time, unknown ids) go to the kernel.
jk_vdso_clock_gettime:
    cmpl    $7, %edi
    ja      2f
    movl    %edi, %ecx
    movl    $1, %r8d
    shll    %cl, %r8d
    xorl    %r9d, %r9d
    testl   $0xd2, %r8d             # MONOTONIC, MONOTONIC_RAW, MONOTONIC_COARSE, BOOTTIME
    jnz     1f
    testl   $0x21, %r8d             # REALTIME, REALTIME_COARSE
    jz      2f
    movq    VDSO_DATA+16(%rip), %r9
1:  vdso_now
    addq    %r9, %rax
    xorl    %edx, %edx
    movl    $1000000000, %ecx
    divq    %rcx
    movq    %rax, (%rsi)
    movq    %rdx, 8(%rsi)
    xorl    %eax, %eax
    ret
2:  movl    $228, %eax              # clock_gettime
    syscall
    ret

# int __vdso_gettimeofday(struct timeval *tv, struct timezone *tz)
jk_vdso_gettimeofday:
    testq   %rdi, %rdi
    jz      1f
    vdso_now
    addq    VDSO_DATA+16(%rip), %rax
    xorl    %edx, %edx
    movl    $1000000000, %ecx
    divq    %rcx
    movq    %rax, (%rdi)
    movq    %rdx, %rax
    xorl    %edx, %edx
    movl    $1000, %ecx
    divq    %rcx                    # microseconds
    movq    %rax, 8(%rdi)
1:  testq   %rsi, %rsi
    jz      2f
    movq    $0, (%rsi)              # UTC, no daylight saving
2:  xorl    %eax, %eax
    ret

# time_t __vdso_time(time_t *t)
jk_vdso_time:
    vdso_now
    addq    VDSO_DATA+16(%rip), %rax
    xorl    %edx, %edx
    movl    $1000000000, %ecx
    divq    %rcx
    testq   %rdi, %rdi
    jz      1f
    movq    %rax, (%rdi)
1:  ret

# Where a signal handler returns to when it names no restorer of its own.
jk_vdso_sigreturn:
    movl    $15, %eax               # rt_sigreturn
    syscall
jk_vdso_text_end:
.popsection

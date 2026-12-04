# Trap entry, system call entry, the context switch and the user copy
# routine on x86_64.
#
# The frame built here is `TrapFrame` in trap.rs: r15 at offset 0 up to ss at
# offset 168, with cs at offset 144.

.macro PUSH_REGS
    pushq   %rdi
    pushq   %rsi
    pushq   %rdx
    pushq   %rcx
    pushq   %rax
    pushq   %r8
    pushq   %r9
    pushq   %r10
    pushq   %r11
    pushq   %rbx
    pushq   %rbp
    pushq   %r12
    pushq   %r13
    pushq   %r14
    pushq   %r15
.endm

.macro POP_REGS
    popq    %r15
    popq    %r14
    popq    %r13
    popq    %r12
    popq    %rbp
    popq    %rbx
    popq    %r11
    popq    %r10
    popq    %r9
    popq    %r8
    popq    %rax
    popq    %rcx
    popq    %rdx
    popq    %rsi
    popq    %rdi
.endm

.section .text
.code64

# One 16-byte stub per vector. Each leaves an error code (0 where the CPU
# pushes none) and its vector number above the frame.
.balign 16
.global jk_trap_stubs
jk_trap_stubs:
    .set    vec, 0
    .rept   256
    .balign 16
    .if (vec == 8) || ((vec >= 10) && (vec <= 14)) || (vec == 17) || (vec == 21) || (vec == 29) || (vec == 30)
    .else
    pushq   $0
    .endif
    pushq   $vec
    jmp     jk_trap_common
    .set    vec, vec + 1
    .endr

.balign 16
jk_trap_common:
    PUSH_REGS
    testb   $3, 144(%rsp)
    jz      1f
    swapgs
1:  movq    %rsp, %rdi
    cld
    call    jk_hal_trap
    testb   $3, 144(%rsp)
    jz      2f
    swapgs
2:  POP_REGS
    addq    $16, %rsp
    iretq

# System call entry: rcx = user rip, r11 = user rflags, interrupts off
# (SFMASK). The per-CPU area holds the kernel stack top at 8 and a scratch
# slot at 16.
.balign 16
.global jk_syscall_entry
jk_syscall_entry:
    swapgs
    movq    %rsp, %gs:16
    movq    %gs:8, %rsp
    pushq   $0x1b                   # user ss
    pushq   %gs:16                  # user rsp
    pushq   %r11                    # user rflags
    pushq   $0x23                   # user cs
    pushq   %rcx                    # user rip
    pushq   $0
    pushq   $0x100                  # not a CPU vector: a system call
    PUSH_REGS
    movq    %rsp, %rdi
    xorl    %ebp, %ebp
    call    jk_hal_syscall
    testb   %al, %al
    jz      jk_iret_to_user
    POP_REGS
    addq    $16, %rsp
    popq    %rcx                    # rip
    addq    $8, %rsp
    popq    %r11                    # rflags
    popq    %rsp
    swapgs
    sysretq

# Return to user mode through iretq, restoring every register from the frame
# at the top of the stack. Interrupts are off.
jk_iret_to_user:
    swapgs
    POP_REGS
    addq    $16, %rsp
    iretq

# fn jk_enter_user(frame: *const TrapFrame, stack_top: usize) -> !
# Copies the frame to the top of the kernel stack and returns to user mode
# through it. The copy is done here, on registers alone and from the last
# word down: the frame may itself be on this stack, and the destination
# covers the stack frames of whoever called.
.global jk_enter_user
jk_enter_user:
    leaq    -176(%rsi), %rdx
    movq    $22, %rcx
1:  movq    -8(%rdi,%rcx,8), %rax
    movq    %rax, -8(%rdx,%rcx,8)
    decq    %rcx
    jnz     1b
    movq    %rdx, %rsp
    jmp     jk_iret_to_user

# fn jk_switch_stacks(prev_sp: *mut usize, next_sp: usize)
.global jk_switch_stacks
jk_switch_stacks:
    pushq   %rbp
    pushq   %rbx
    pushq   %r12
    pushq   %r13
    pushq   %r14
    pushq   %r15
    movq    %rsp, (%rdi)
    movq    %rsi, %rsp
    popq    %r15
    popq    %r14
    popq    %r13
    popq    %r12
    popq    %rbx
    popq    %rbp
    ret

# Where a new context starts: r12 = entry, r13 = argument.
.global jk_thread_start
jk_thread_start:
    movq    %r12, %rdi
    movq    %r13, %rsi
    xorl    %ebp, %ebp
    call    jk_hal_thread_entry
    ud2

# Entry of a secondary CPU in the high half, from the start-up code:
# rdi = boot record, rsi = stack top, rdx = the kernel's root table.
.global jk_ap_high
jk_ap_high:
    movq    %rdx, %cr3
    movq    %rsi, %rsp
    xorl    %ebp, %ebp
    call    jk_hal_secondary_start
    ud2

# fn jk_copy_user(dst: *mut u8, src: *const u8, len: usize) -> usize
# Returns 0, or 1 if an access faulted and could not be resolved: the trap
# handler resumes at jk_copy_user_fixup for a fault between the two labels.
.global jk_copy_user
.global jk_copy_user_start
.global jk_copy_user_end
.global jk_copy_user_fixup
jk_copy_user_start:
jk_copy_user:
    movq    %rdx, %rcx
    rep movsb
    xorl    %eax, %eax
    ret

# fn jk_user_load32(addr: *const u32, out: *mut u32) -> usize
# One atomic load of a user word. Inside the copy routine's range, so a
# fault ends it the same way.
.global jk_user_load32
jk_user_load32:
    movl    (%rdi), %eax
    movl    %eax, (%rsi)
    xorl    %eax, %eax
    ret

# fn jk_user_cas32(addr: *mut u32, expected: *mut u32, new: u32) -> usize
# Stores `new` in the user word if it holds `*expected`; `*expected`
# receives what the word held.
.global jk_user_cas32
jk_user_cas32:
    movl    (%rsi), %eax
    lock cmpxchgl %edx, (%rdi)
    movl    %eax, (%rsi)
    xorl    %eax, %eax
    ret
jk_copy_user_end:
jk_copy_user_fixup:
    movl    $1, %eax
    ret

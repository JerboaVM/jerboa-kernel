// Exception vectors, the context switch and the user copy routine on ARM64.

.cpu generic+fp+simd

.macro SAVE_REGS el
    stp     x0, x1, [sp, #0]
    stp     x2, x3, [sp, #16]
    stp     x4, x5, [sp, #32]
    stp     x6, x7, [sp, #48]
    stp     x8, x9, [sp, #64]
    stp     x10, x11, [sp, #80]
    stp     x12, x13, [sp, #96]
    stp     x14, x15, [sp, #112]
    stp     x16, x17, [sp, #128]
    stp     x18, x19, [sp, #144]
    stp     x20, x21, [sp, #160]
    stp     x22, x23, [sp, #176]
    stp     x24, x25, [sp, #192]
    stp     x26, x27, [sp, #208]
    stp     x28, x29, [sp, #224]
    .if \el == 0
    mrs     x9, sp_el0
    .else
    add     x9, sp, #272
    .endif
    stp     x30, x9, [sp, #240]
    mrs     x10, elr_el1
    mrs     x11, spsr_el1
    stp     x10, x11, [sp, #256]
.endm

.macro RESTORE_REGS el
    ldp     x10, x11, [sp, #256]
    msr     elr_el1, x10
    msr     spsr_el1, x11
    ldp     x30, x9, [sp, #240]
    .if \el == 0
    msr     sp_el0, x9
    .endif
    ldp     x0, x1, [sp, #0]
    ldp     x2, x3, [sp, #16]
    ldp     x4, x5, [sp, #32]
    ldp     x6, x7, [sp, #48]
    ldp     x8, x9, [sp, #64]
    ldp     x10, x11, [sp, #80]
    ldp     x12, x13, [sp, #96]
    ldp     x14, x15, [sp, #112]
    ldp     x16, x17, [sp, #128]
    ldp     x18, x19, [sp, #144]
    ldp     x20, x21, [sp, #160]
    ldp     x22, x23, [sp, #176]
    ldp     x24, x25, [sp, #192]
    ldp     x26, x27, [sp, #208]
    ldp     x28, x29, [sp, #224]
    add     sp, sp, #272
    eret
.endm

.macro VECTOR target
    .balign 128
    b       \target
.endm

.section .text
.balign 2048
.global jk_vectors
jk_vectors:
    // Current EL with SP_EL0: never used.
    VECTOR  bad_trap
    VECTOR  bad_trap
    VECTOR  bad_trap
    VECTOR  bad_trap
    // Current EL with SP_EL1: the kernel.
    VECTOR  el1_sync
    VECTOR  el1_irq
    VECTOR  bad_trap
    VECTOR  bad_trap
    // Lower EL, AArch64: the application.
    VECTOR  el0_sync
    VECTOR  el0_irq
    VECTOR  bad_trap
    VECTOR  bad_trap
    // Lower EL, AArch32: not supported.
    VECTOR  bad_trap
    VECTOR  bad_trap
    VECTOR  bad_trap
    VECTOR  bad_trap

el1_sync:
    sub     sp, sp, #272
    // A kernel stack is the upper half of a 64 KiB slot. If the frame would
    // land in the lower half the stack has overflowed and cannot hold it:
    // test bit 15 of sp without a scratch register.
    add     sp, sp, x0
    sub     x0, sp, x0
    tbz     x0, #15, stack_overflow
    sub     x0, sp, x0
    sub     sp, sp, x0
    SAVE_REGS 1
    mov     x0, sp
    bl      jk_hal_el1_sync
    RESTORE_REGS 1

stack_overflow:
    mrs     x0, tpidr_el1
    ldr     x0, [x0, #32]
    mov     sp, x0
    mov     x29, xzr
    mrs     x0, elr_el1
    mrs     x1, far_el1
    bl      jk_hal_stack_overflow
1:  b       1b

el1_irq:
    sub     sp, sp, #272
    SAVE_REGS 1
    mov     x0, sp
    bl      jk_hal_el1_irq
    RESTORE_REGS 1

el0_sync:
    sub     sp, sp, #272
    SAVE_REGS 0
    mov     x29, xzr
    mov     x0, sp
    bl      jk_hal_el0_sync
    RESTORE_REGS 0

el0_irq:
    sub     sp, sp, #272
    SAVE_REGS 0
    mov     x29, xzr
    mov     x0, sp
    bl      jk_hal_el0_irq
    RESTORE_REGS 0

bad_trap:
    sub     sp, sp, #272
    SAVE_REGS 1
    mov     x0, sp
    bl      jk_hal_bad_trap
1:  b       1b

// fn jk_enter_user(frame: *const TrapFrame, stack_top: usize) -> !
// Copies the frame to the top of the kernel stack and returns to user mode
// through it. The copy is done here, on registers alone and from the last
// word down: the frame may itself be on this stack, and the destination
// covers the stack frames of whoever called.
.global jk_enter_user
jk_enter_user:
    sub     x2, x1, #272
    mov     x3, #272
1:  sub     x3, x3, #8
    ldr     x4, [x0, x3]
    str     x4, [x2, x3]
    cbnz    x3, 1b
    mov     sp, x2
    RESTORE_REGS 0

// fn jk_switch_stacks(prev_sp: *mut usize, next_sp: usize)
.global jk_switch_stacks
jk_switch_stacks:
    sub     sp, sp, #96
    stp     x19, x20, [sp, #0]
    stp     x21, x22, [sp, #16]
    stp     x23, x24, [sp, #32]
    stp     x25, x26, [sp, #48]
    stp     x27, x28, [sp, #64]
    stp     x29, x30, [sp, #80]
    mov     x9, sp
    str     x9, [x0]
    mov     sp, x1
    ldp     x19, x20, [sp, #0]
    ldp     x21, x22, [sp, #16]
    ldp     x23, x24, [sp, #32]
    ldp     x25, x26, [sp, #48]
    ldp     x27, x28, [sp, #64]
    ldp     x29, x30, [sp, #80]
    add     sp, sp, #96
    ret

// Where a new context starts: x19 = entry, x20 = argument.
.global jk_thread_start
jk_thread_start:
    mov     x0, x19
    mov     x1, x20
    mov     x29, xzr
    bl      jk_hal_thread_entry
1:  b       1b

// fn jk_copy_user(dst: *mut u8, src: *const u8, len: usize) -> usize
// Returns 0, or 1 if an access faulted and could not be resolved: the trap
// handler resumes at jk_copy_user_fixup for a fault between the two labels.
.global jk_copy_user
.global jk_copy_user_start
.global jk_copy_user_end
.global jk_copy_user_fixup
jk_copy_user_start:
jk_copy_user:
    cmp     x2, #32
    b.lo    5f
0:  ldp     x3, x4, [x1], #16
    ldp     x5, x6, [x1], #16
    stp     x3, x4, [x0], #16
    stp     x5, x6, [x0], #16
    sub     x2, x2, #32
    cmp     x2, #32
    b.hs    0b
5:  cmp     x2, #8
    b.lo    2f
1:  ldr     x3, [x1], #8
    str     x3, [x0], #8
    sub     x2, x2, #8
    cmp     x2, #8
    b.hs    1b
2:  cbz     x2, 4f
3:  ldrb    w3, [x1], #1
    strb    w3, [x0], #1
    subs    x2, x2, #1
    b.ne    3b
4:  mov     x0, #0
    ret

// fn jk_user_load32(addr: *const u32, out: *mut u32) -> usize
// One atomic load of a user word. Inside the copy routine's range, so a
// fault ends it the same way.
.global jk_user_load32
jk_user_load32:
    ldr     w2, [x0]
    str     w2, [x1]
    mov     x0, #0
    ret

// fn jk_user_cas32(addr: *mut u32, expected: *mut u32, new: u32) -> usize
// Stores `new` in the user word if it holds `*expected`; `*expected`
// receives what the word held. Exclusive load and store, which every
// ARMv8 CPU has.
.global jk_user_cas32
jk_user_cas32:
    ldr     w3, [x1]
1:  ldxr    w4, [x0]
    cmp     w4, w3
    b.ne    2f
    stxr    w5, w2, [x0]
    cbnz    w5, 1b
2:  clrex
    str     w4, [x1]
    mov     x0, #0
    ret
jk_copy_user_end:
jk_copy_user_fixup:
    mov     x0, #1
    ret

// fn jk_fp_save(state: *mut UserState), fn jk_fp_restore(state: *const UserState)
// Layout: tls (8), fpcr (4), fpsr (4), v0..v31 (16 each) from offset 16.
.global jk_fp_save
jk_fp_save:
    mrs     x1, fpcr
    mrs     x2, fpsr
    str     w1, [x0, #8]
    str     w2, [x0, #12]
    add     x0, x0, #16
    stp     q0, q1, [x0, #0]
    stp     q2, q3, [x0, #32]
    stp     q4, q5, [x0, #64]
    stp     q6, q7, [x0, #96]
    stp     q8, q9, [x0, #128]
    stp     q10, q11, [x0, #160]
    stp     q12, q13, [x0, #192]
    stp     q14, q15, [x0, #224]
    stp     q16, q17, [x0, #256]
    stp     q18, q19, [x0, #288]
    stp     q20, q21, [x0, #320]
    stp     q22, q23, [x0, #352]
    stp     q24, q25, [x0, #384]
    stp     q26, q27, [x0, #416]
    stp     q28, q29, [x0, #448]
    stp     q30, q31, [x0, #480]
    ret

.global jk_fp_restore
jk_fp_restore:
    ldr     w1, [x0, #8]
    ldr     w2, [x0, #12]
    msr     fpcr, x1
    msr     fpsr, x2
    add     x0, x0, #16
    ldp     q0, q1, [x0, #0]
    ldp     q2, q3, [x0, #32]
    ldp     q4, q5, [x0, #64]
    ldp     q6, q7, [x0, #96]
    ldp     q8, q9, [x0, #128]
    ldp     q10, q11, [x0, #160]
    ldp     q12, q13, [x0, #192]
    ldp     q14, q15, [x0, #224]
    ldp     q16, q17, [x0, #256]
    ldp     q18, q19, [x0, #288]
    ldp     q20, q21, [x0, #320]
    ldp     q22, q23, [x0, #352]
    ldp     q24, q25, [x0, #384]
    ldp     q26, q27, [x0, #416]
    ldp     q28, q29, [x0, #448]
    ldp     q30, q31, [x0, #480]
    ret

// Boot entry of the Jerboa kernel on ARM64.
//
// Entered per the machine contract: EL1h, MMU and caches off, interrupts
// masked, x0 = physical address of the device tree. This code is linked at
// its physical address; everything else in the kernel is linked high, so
// nothing outside this file may be touched until the MMU is on.

.equ PTE_BLOCK_NORMAL, 0x0000000000000701   // valid, AF, inner shareable, attr 0
.equ PTE_BLOCK_DEVICE, 0x0060000000000405   // valid, AF, attr 1, UXN, PXN
.equ PTE_TABLE,        0x3

// MAIR: attr 0 = normal write-back, attr 1 = device nGnRE.
.equ MAIR_VALUE, 0x04ff
// 48-bit addresses in both halves, 4 KiB granule, write-back inner-shareable walks.
.equ TCR_VALUE, 0x00000000b5103510
// MMU, caches, stack alignment checks; EL0 may use DC ZVA, CTR_EL0, cache
// maintenance, WFI and WFE.
.equ SCTLR_VALUE, 0x0000000034d5d99d

.section .boot.text, "ax"
.global _start
_start:
    msr     daifset, #0xf
    mov     x19, x0
    mrs     x1, CurrentEL
    cmp     x1, #(1 << 2)
    b.ne    3f
    adrp    x1, jk_boot_ttbr1
    bl      jk_enable_mmu
    ldr     x1, =__boot_stack_top
    mov     sp, x1
    mov     x29, xzr
    mov     x0, x19
    ldr     x1, =jk_hal_start
    br      x1
3:  wfi
    b       3b

// Entry of a secondary CPU, from PSCI CPU_ON. x0 = address (in the direct
// map) of its boot record: { stack top, per-CPU pointer }.
.global jk_secondary_entry
jk_secondary_entry:
    msr     daifset, #0xf
    mov     x19, x0
    adrp    x1, jk_secondary_ttbr1
    ldr     x1, [x1, #:lo12:jk_secondary_ttbr1]
    bl      jk_enable_mmu
    ldr     x1, [x19]
    mov     sp, x1
    mov     x29, xzr
    mov     x0, x19
    ldr     x1, =jk_hal_secondary_start
    br      x1

// Turns the MMU on with the identity map in TTBR0 and x1 in TTBR1.
jk_enable_mmu:
    adrp    x2, jk_boot_ttbr0
    msr     ttbr0_el1, x2
    msr     ttbr1_el1, x1
    ldr     x2, =MAIR_VALUE
    msr     mair_el1, x2
    mrs     x3, id_aa64mmfr0_el1
    and     x3, x3, #7
    mov     x4, #5
    cmp     x3, x4
    csel    x3, x3, x4, ls
    ldr     x2, =TCR_VALUE
    orr     x2, x2, x3, lsl #32
    msr     tcr_el1, x2
    mov     x2, #(3 << 20)
    msr     cpacr_el1, x2
    // EL0 may read the virtual counter and its frequency (CNTKCTL_EL1
    // EL0VCTEN), as on Linux: user-space clocks and the Go runtime do.
    mov     x2, #2
    msr     cntkctl_el1, x2
    isb
    tlbi    vmalle1
    dsb     nsh
    isb
    ldr     x2, =SCTLR_VALUE
    msr     sctlr_el1, x2
    isb
    ret

.ltorg

.section .boot.data, "aw"
.balign 4096
// Identity map of the first 512 GiB: the first gigabyte is devices in the
// machine contract, the rest is treated as RAM.
jk_boot_l1:
    .quad   PTE_BLOCK_DEVICE
    .set    i, 1
    .rept   511
    .quad   (i << 30) + PTE_BLOCK_NORMAL
    .set    i, i + 1
    .endr
jk_boot_ttbr0:
    .quad   jk_boot_l1 + PTE_TABLE
    .fill   511, 8, 0
// Direct map (root entry 256) and the kernel image (root entry 511).
jk_boot_ttbr1:
    .fill   256, 8, 0
    .quad   jk_boot_l1 + PTE_TABLE
    .fill   254, 8, 0
    .quad   jk_boot_l1_kernel + PTE_TABLE
// KERNEL_BASE is the last 2 GiB: entry 510 maps the gigabyte the kernel is
// loaded in.
jk_boot_l1_kernel:
    .fill   510, 8, 0
    .quad   0x40000000 + PTE_BLOCK_NORMAL
    .quad   0
.global jk_secondary_ttbr1
jk_secondary_ttbr1:
    .quad   0

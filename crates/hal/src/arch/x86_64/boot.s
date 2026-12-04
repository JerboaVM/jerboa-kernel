# Boot entry of the Jerboa kernel on x86_64 (PVH).
#
# Entered per the machine contract: 32-bit protected mode, paging off, flat
# segments, ebx = physical address of hvm_start_info. This code and its data
# are linked at their physical address; the rest of the kernel is linked in
# the last 2 GiB and is reachable only once paging is on.

.section .note.pvh, "a", @note
    .balign 4
    .long   4                       # name size
    .long   4                       # descriptor size
    .long   18                      # XEN_ELFNOTE_PHYS32_ENTRY
    .asciz  "Xen"
    .long   _start

.section .boot.text, "ax"
.code32
.global _start
_start:
    cli
    cld
    movl    %ebx, %edi
    movl    $jk_boot_stack32_top, %esp
    movl    %cr4, %eax
    orl     $0x20, %eax             # PAE
    movl    %eax, %cr4
    movl    $jk_boot_pml4, %eax
    movl    %eax, %cr3
    movl    $0xc0000080, %ecx       # EFER
    rdmsr
    orl     $0x901, %eax            # SCE | LME | NXE
    wrmsr
    movl    %cr0, %eax
    orl     $0x80010001, %eax       # PG | WP | PE
    movl    %eax, %cr0
    lgdtl   jk_boot_gdt_ptr
    pushl   $0x08
    pushl   $jk_long_entry
    lretl

.code64
jk_long_entry:
    movw    $0x10, %ax
    movw    %ax, %ds
    movw    %ax, %es
    movw    %ax, %ss
    xorl    %eax, %eax
    movw    %ax, %fs
    movw    %ax, %gs
    movl    %edi, %edi              # zero-extend the start_info address
    movabsq $__boot_stack_top, %rsp
    xorl    %ebp, %ebp
    movabsq $jk_hal_start, %rax
    # A call, not a jump: the callee expects a return address on the stack,
    # both for its alignment and so that a backtrace ends inside the stack.
    call    *%rax
    ud2

.section .boot.data, "aw"
.balign 4096
# Identity map and direct map of the first 4 GiB, and the kernel's 2 GiB
# window onto the first gigabyte, all with 2 MiB pages.
.global jk_boot_pml4
jk_boot_pml4:
    .quad   jk_boot_pdpt_low + 3
    .fill   255, 8, 0
    .quad   jk_boot_pdpt_low + 3
    .fill   254, 8, 0
    .quad   jk_boot_pdpt_kernel + 3
jk_boot_pdpt_low:
    .quad   jk_boot_pd + 0x0003
    .quad   jk_boot_pd + 0x1003
    .quad   jk_boot_pd + 0x2003
    .quad   jk_boot_pd + 0x3003
    .fill   508, 8, 0
jk_boot_pdpt_kernel:
    .fill   510, 8, 0
    .quad   jk_boot_pd + 3
    .quad   0
jk_boot_pd:
    .set    i, 0
    .rept   2048
    .quad   (i << 21) + 0x83        # present, writable, 2 MiB
    .set    i, i + 1
    .endr

.balign 16
jk_boot_gdt:
    .quad   0
    .quad   0x00af9a000000ffff      # 0x08: 64-bit code
    .quad   0x00cf92000000ffff      # 0x10: data
jk_boot_gdt_ptr:
    .word   23
    .long   jk_boot_gdt

.balign 16
    .fill   1024, 1, 0
jk_boot_stack32_top:

# Start-up code of the other CPUs. The kernel copies it to physical address
# 0x8000 and sends each CPU there in real mode; every address below is
# therefore written relative to that copy.
.equ AP_BASE, 0x8000
.balign 16
.global jk_ap_trampoline
jk_ap_trampoline:
.code16
    cli
    cld
    xorw    %ax, %ax
    movw    %ax, %ds
    lgdtl   AP_BASE + (jk_ap_gdt_ptr - jk_ap_trampoline)
    movl    %cr0, %eax
    orl     $1, %eax
    movl    %eax, %cr0
    ljmpl   $0x08, $(AP_BASE + (jk_ap_protected - jk_ap_trampoline))
.code32
jk_ap_protected:
    movw    $0x10, %ax
    movw    %ax, %ds
    movw    %ax, %es
    movw    %ax, %ss
    movl    %cr4, %eax
    orl     $0x20, %eax
    movl    %eax, %cr4
    movl    $jk_boot_pml4, %eax
    movl    %eax, %cr3
    movl    $0xc0000080, %ecx
    rdmsr
    orl     $0x901, %eax
    wrmsr
    movl    %cr0, %eax
    orl     $0x80010000, %eax
    movl    %eax, %cr0
    ljmpl   $0x18, $(AP_BASE + (jk_ap_long - jk_ap_trampoline))
.code64
jk_ap_long:
    # Still on the boot tables, which do not map the stack: hand the final
    # root and the stack to the code in the high half and let it switch.
    movq    AP_BASE + (jk_ap_stack - jk_ap_trampoline), %rsi
    movq    AP_BASE + (jk_ap_arg - jk_ap_trampoline), %rdi
    movq    AP_BASE + (jk_ap_root - jk_ap_trampoline), %rdx
    movq    AP_BASE + (jk_ap_entry - jk_ap_trampoline), %rax
    jmp     *%rax
.balign 8
jk_ap_gdt:
    .quad   0
    .quad   0x00cf9a000000ffff      # 0x08: 32-bit code
    .quad   0x00cf92000000ffff      # 0x10: data
    .quad   0x00af9a000000ffff      # 0x18: 64-bit code
jk_ap_gdt_ptr:
    .word   31
    .long   AP_BASE + (jk_ap_gdt - jk_ap_trampoline)
.balign 8
.global jk_ap_stack
jk_ap_stack:
    .quad   0
.global jk_ap_arg
jk_ap_arg:
    .quad   0
.global jk_ap_entry
jk_ap_entry:
    .quad   0
.global jk_ap_root
jk_ap_root:
    .quad   0
.global jk_ap_trampoline_end
jk_ap_trampoline_end:

# Addresses of the symbols above, for the Rust code linked in the high half.
.section .rodata
.balign 8
.global jk_boot_symbols
jk_boot_symbols:
    .quad   jk_ap_trampoline
    .quad   jk_ap_trampoline_end
    .quad   jk_ap_stack
    .quad   jk_ap_arg
    .quad   jk_ap_entry
    .quad   __kernel_start
    .quad   jk_ap_root

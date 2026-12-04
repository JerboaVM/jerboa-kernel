/*
 * Jerboa kernel image, ARM64.
 *
 * The machine contract loads each PT_LOAD segment at its physical address
 * (from 0x4020_0000) and enters at `_start` with the MMU off. The boot code
 * is therefore linked where it is loaded; the rest of the kernel is linked
 * in the last 2 GiB of the address space, which the boot code maps onto the
 * gigabyte of RAM the image sits in.
 */
OUTPUT_ARCH(aarch64)
ENTRY(_start)

KERNEL_PHYS = 0x40200000;
KERNEL_OFFSET = 0xffffffff80000000 - 0x40000000;

PHDRS
{
    boot PT_LOAD FLAGS(7);
    text PT_LOAD FLAGS(5);
    rodata PT_LOAD FLAGS(4);
    data PT_LOAD FLAGS(6);
}

SECTIONS
{
    . = KERNEL_PHYS;
    __kernel_start = .;
    .boot : { KEEP(*(.boot.text)) *(.boot.data) } :boot

    . = ALIGN(4096);
    . += KERNEL_OFFSET;

    __text_start = .;
    .text : AT(ADDR(.text) - KERNEL_OFFSET) { *(.text .text.*) } :text
    . = ALIGN(4096);
    __text_end = .;

    __rodata_start = .;
    .rodata : AT(ADDR(.rodata) - KERNEL_OFFSET) { *(.rodata .rodata.*) } :rodata
    . = ALIGN(4096);
    __rodata_end = .;

    __data_start = .;
    .data : AT(ADDR(.data) - KERNEL_OFFSET) { *(.data .data.*) *(.got .got.*) } :data
    .bss (NOLOAD) : AT(ADDR(.bss) - KERNEL_OFFSET)
    {
        *(.bss .bss.*) *(COMMON)
        /* The boot stack follows the layout of every kernel stack: the
           upper half of a 64 KiB aligned slot. */
        . = ALIGN(65536);
        . += 65536;
        __boot_stack_top = .;
    } :data
    . = ALIGN(4096);
    __kernel_end = .;

    /DISCARD/ : { *(.eh_frame*) *(.comment) *(.note.*) }
}

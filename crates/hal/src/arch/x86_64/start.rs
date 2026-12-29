//! Bringing the machine up on x86_64: PVH start info, ACPI, descriptor
//! tables, final page tables, and the other CPUs.

use alloc::boxed::Box;
use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::Ordering;

use super::{ONLINE_MASK, RAM, apic, features, image_phys, rdmsr, wrmsr};
use crate::addr::{KSTACK_BASE, MMIO_BASE, PHYS_OFFSET, PhysAddr};
use crate::boot::{self, BootInfo, Regions};
use crate::cpu::{self, MAX_CPUS};
use crate::paging::{self, Prot};
use crate::sync::Once;
use crate::{thread, upcall};

unsafe extern "C" {
    /// Addresses of low-linked symbols; see boot.s.
    static jk_boot_symbols: [u64; 7];
    fn jk_ap_high();
    static jk_trap_stubs: u8;
    fn jk_syscall_entry();
    static __text_start: u8;
    static __text_end: u8;
    static __rodata_start: u8;
    static __rodata_end: u8;
    static __data_start: u8;
    static __kernel_end: u8;
}

const EMERGENCY_STACK: usize = 16 * 1024;

#[repr(C, align(16))]
struct EmergencyStack(UnsafeCell<[u8; EMERGENCY_STACK]>);
// SAFETY: each stack is used by one CPU, on faults that cannot use its own.
unsafe impl Sync for EmergencyStack {}
static EMERGENCY: [EmergencyStack; MAX_CPUS] =
    [const { EmergencyStack(UnsafeCell::new([0; EMERGENCY_STACK])) }; MAX_CPUS];

#[repr(C)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    flags: u8,
    offset_mid: u16,
    offset_high: u32,
    reserved: u32,
}

struct Idt(UnsafeCell<[IdtEntry; 256]>);
// SAFETY: written once by the boot CPU before any other CPU loads it.
unsafe impl Sync for Idt {}
static IDT: Idt = Idt(UnsafeCell::new(
    [IdtEntry {
        offset_low: 0,
        selector: 0,
        ist: 0,
        flags: 0,
        offset_mid: 0,
        offset_high: 0,
        reserved: 0,
    }; 256],
));

#[repr(C, packed)]
struct TablePointer {
    limit: u16,
    base: u64,
}

static BOOT_INFO: Once<BootInfo> = Once::new();
static CMDLINE: Once<&'static str> = Once::new();

struct CmdlineBuffer(UnsafeCell<[u8; 4096]>);
// SAFETY: written once by the boot CPU, then only read.
unsafe impl Sync for CmdlineBuffer {}
static CMDLINE_BUFFER: CmdlineBuffer = CmdlineBuffer(UnsafeCell::new([0; 4096]));

fn build_idt() {
    // SAFETY: boot CPU, before the table is loaded anywhere.
    let idt = unsafe { &mut *IDT.0.get() };
    for (vector, entry) in idt.iter_mut().enumerate() {
        let handler = &raw const jk_trap_stubs as usize + vector * 16;
        *entry = IdtEntry {
            offset_low: handler as u16,
            selector: 0x08,
            // NMI, double fault and machine check may arrive on a stack
            // that cannot be used: give them the emergency stack.
            ist: if matches!(vector, 2 | 8 | 18) { 1 } else { 0 },
            // Interrupt gates; breakpoint and overflow may be raised by
            // user code with an instruction.
            flags: if matches!(vector, 3 | 4) { 0xee } else { 0x8e },
            offset_mid: (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            reserved: 0,
        };
    }
}

/// Everything a CPU needs before it can take a trap: control registers,
/// descriptor tables, the per-CPU pointer and the system call entry.
fn init_cpu(id: usize) {
    let slot = cpu::slot(id);
    let f = features();
    let emergency_top = EMERGENCY[id].0.get() as usize + EMERGENCY_STACK;
    slot.emergency_sp.set(emergency_top);
    // SAFETY: this CPU's own tables, registers and MSRs, set to values the
    // rest of the hardware layer relies on; the features used were probed.
    unsafe {
        let tss = slot.arch.tss.get();
        (*tss).ist1 = emergency_top as u64;
        let gdt = &mut *slot.arch.gdt.get();
        let tss_addr = tss as u64;
        *gdt = [
            0,
            0x00af_9a00_0000_ffff, // 0x08 kernel code
            0x00cf_9200_0000_ffff, // 0x10 kernel data
            0x00cf_f200_0000_ffff, // 0x18 user data
            0x00af_fa00_0000_ffff, // 0x20 user code
            // 0x28: the TSS, a 16-byte descriptor.
            103 | ((tss_addr & 0xff_ffff) << 16) | (0x89 << 40) | (((tss_addr >> 24) & 0xff) << 56),
            tss_addr >> 32,
        ];
        let gdt_ptr = TablePointer {
            limit: 7 * 8 - 1,
            base: gdt.as_ptr() as u64,
        };
        let idt_ptr = TablePointer {
            limit: 256 * 16 - 1,
            base: IDT.0.get() as u64,
        };
        asm!(
            "lgdt [{gdt}]",
            "lidt [{idt}]",
            "mov ax, 0x10",
            "mov ds, ax",
            "mov es, ax",
            "mov ss, ax",
            "xor eax, eax",
            "mov fs, ax",
            "mov gs, ax",
            "mov ax, 0x28",
            "ltr ax",
            // Reload CS with a far return.
            "push 0x08",
            "lea rax, [rip + 2f]",
            "push rax",
            "retfq",
            "2:",
            gdt = in(reg) &gdt_ptr,
            idt = in(reg) &idt_ptr,
            out("rax") _,
        );
        wrmsr(0xc000_0101, slot as *const _ as u64); // GS base: this CPU's slot
        wrmsr(0xc000_0102, 0); // the user's GS base, swapped in on exit

        // CR0: native x87 errors, no emulation. CR4: SSE, global pages and
        // what the CPU offers of FSGSBASE, XSAVE and SMEP.
        let mut cr0: u64;
        asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags));
        cr0 = (cr0 & !(1 << 2) & !(1 << 3)) | (1 << 1) | (1 << 5);
        asm!("mov cr0, {}", in(reg) cr0, options(nomem, nostack, preserves_flags));
        let mut cr4: u64;
        asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
        cr4 |= (1 << 7) | (1 << 9) | (1 << 10);
        if f.fsgsbase {
            cr4 |= 1 << 16;
        }
        if f.xsave {
            cr4 |= 1 << 18;
        }
        if f.smep {
            cr4 |= 1 << 20;
        }
        asm!("mov cr4, {}", in(reg) cr4, options(nomem, nostack, preserves_flags));
        if f.xsave {
            asm!("xsetbv", in("ecx") 0u32, in("eax") f.xcr0 as u32, in("edx") (f.xcr0 >> 32) as u32, options(nomem, nostack, preserves_flags));
            let size = super::cpuid(0xd, 0)[1] as usize;
            assert!(
                size <= super::FP_AREA,
                "extended state of {size} bytes does not fit the save area"
            );
        }
        asm!("fninit", options(nomem, nostack, preserves_flags));

        // SYSCALL: kernel segments from 0x08, user segments from 0x10 + 8
        // and + 16; interrupts, traps and direction off on entry.
        wrmsr(0xc000_0081, (0x10 << 48) | (0x08 << 32));
        wrmsr(0xc000_0082, jk_syscall_entry as *const () as u64);
        wrmsr(0xc000_0084, 0x4_4700);
        let _ = rdmsr(0xc000_0080);
    }
}

/// Bytes of physical memory below 4 GiB, which the boot tables map.
///
/// # Safety
/// The range must hold data nothing writes to while the slice is alive.
unsafe fn phys_bytes(pa: u64, len: usize) -> Option<&'static [u8]> {
    if pa == 0 || pa.checked_add(len as u64)? > 1 << 32 {
        return None;
    }
    // SAFETY: mapped by the boot tables; immutability is the caller's.
    Some(unsafe { core::slice::from_raw_parts(PhysAddr(pa).as_ptr::<u8>(), len) })
}

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn le64(b: &[u8], off: usize) -> u64 {
    u64::from(le32(b, off)) | (u64::from(le32(b, off + 4)) << 32)
}

/// A table of the ACPI tree: its bytes, once its length is known.
fn acpi_table(pa: u64) -> Option<&'static [u8]> {
    // SAFETY: firmware tables are not modified while the kernel boots.
    let header = unsafe { phys_bytes(pa, 36)? };
    let len = le32(header, 4) as usize;
    if !(36..=1 << 20).contains(&len) {
        return None;
    }
    // SAFETY: as above.
    unsafe { phys_bytes(pa, len) }
}

/// Looks for the ACPI root pointer where firmware puts it, between 0xe0000
/// and 1 MiB on a 16-byte boundary. The start info is meant to carry the
/// address; QEMU's PVH loader leaves it at zero. Returns 0 if there is none.
fn scan_for_rsdp() -> u64 {
    // SAFETY: the BIOS area below 1 MiB is mapped and never allocated.
    let Some(area) = (unsafe { phys_bytes(0xe_0000, 0x2_0000) }) else {
        return 0;
    };
    area.as_chunks::<16>()
        .0
        .iter()
        .position(|c| &c[..8] == b"RSD PTR ")
        .filter(|&i| {
            area[i * 16..].len() >= 20
                && area[i * 16..i * 16 + 20]
                    .iter()
                    .fold(0u8, |a, &b| a.wrapping_add(b))
                    == 0
        })
        .map_or(0, |i| 0xe_0000 + i as u64 * 16)
}

/// Finds the ACPI table with a signature.
fn find_table(rsdp: u64, signature: &[u8; 4]) -> Option<&'static [u8]> {
    // SAFETY: firmware data, not modified while the kernel boots.
    let r = unsafe { phys_bytes(rsdp, 36)? };
    if &r[..8] != b"RSD PTR " {
        return None;
    }
    let (root, wide) = if r[15] >= 2 && le64(r, 24) != 0 {
        (le64(r, 24), true)
    } else {
        (u64::from(le32(r, 16)), false)
    };
    let root = acpi_table(root)?;
    let width = if wide { 8 } else { 4 };
    root[36..].chunks_exact(width).find_map(|c| {
        let table = acpi_table(if wide {
            le64(c, 0)
        } else {
            u64::from(le32(c, 0))
        })?;
        (&table[..4] == signature).then_some(table)
    })
}

/// The window device registers are placed in. ACPI describes it in the
/// DSDT, in a language this kernel does not interpret; the machine contract
/// fixes it, and it is free on the QEMU machine the tests use as well.
const PCI_MMIO: (u64, u64) = (0xc000_0000, 0x2000_0000);

/// Bits of a physical address the CPU has.
fn phys_bits() -> u32 {
    if super::cpuid(0x8000_0000, 0)[0] >= 0x8000_0008 {
        (super::cpuid(0x8000_0008, 0)[0] & 0xff).clamp(32, 52)
    } else {
        36
    }
}

/// Reads where the PCI configuration space is from the MCFG table.
fn find_pci(rsdp: u64) -> Option<boot::PciHost> {
    let mcfg = find_table(rsdp, b"MCFG")?;
    // After the header and eight reserved bytes: base, segment, first and
    // last bus. Only segment 0 from bus 0 is used.
    mcfg.get(44..)?.as_chunks::<16>().0.iter().find_map(|e| {
        let (base, segment, first, last) = (le64(e, 0), le32(e, 8) & 0xffff, e[10], e[11]);
        (segment == 0 && first == 0 && base != 0).then(|| boot::PciHost {
            ecam: PhysAddr(base),
            buses: u32::from(last) + 1,
            mmio: PCI_MMIO,
            high: (1 << 32, (1u64 << phys_bits()).saturating_sub(1 << 32)),
        })
    })
}

/// Reads the APIC ids of the enabled CPUs from the MADT into the per-CPU
/// slots, the boot CPU first. Returns how many CPUs there are.
fn find_cpus(rsdp: u64, boot_apic_id: u32) -> usize {
    cpu::slot(0).arch.apic_id.set(boot_apic_id);
    let mut cpus = 1;
    let mut add = |apic_id: u32, flags: u32| {
        if flags & 0b11 != 0 && apic_id != boot_apic_id && cpus < MAX_CPUS {
            cpu::slot(cpus).arch.apic_id.set(apic_id);
            cpus += 1;
        }
    };
    let Some(madt) = find_table(rsdp, b"APIC") else {
        return 1;
    };
    let mut at = 44;
    while at + 2 <= madt.len() {
        let (kind, len) = (madt[at], madt[at + 1] as usize);
        if len < 2 || at + len > madt.len() {
            break;
        }
        let e = &madt[at..at + len];
        match (kind, len) {
            (0, 8..) => add(u32::from(e[3]), le32(e, 4)),
            (9, 16..) => add(le32(e, 4), le32(e, 8)),
            _ => {}
        }
        at += len;
    }
    cpus
}

#[unsafe(no_mangle)]
extern "C" fn jk_hal_start(start_info: u64) -> ! {
    super::console_init();
    build_idt();
    init_cpu(0);

    // SAFETY: the PVH start info and what it points to are below 4 GiB and
    // are not modified; everything needed is copied out before the first
    // allocation could reuse that memory.
    let info = unsafe { phys_bytes(start_info, 56) }.expect("no PVH start info");
    assert!(le32(info, 0) == 0x336e_c578, "bad PVH start info magic");
    assert!(le32(info, 4) >= 1, "PVH start info without a memory map");
    let (modules, modlist) = (le32(info, 12) as usize, le64(info, 16));
    let (cmdline_at, rsdp) = (le64(info, 24), le64(info, 32));
    let (memmap, entries) = (le64(info, 40), le32(info, 48) as usize);

    let mut ram = Regions::new();
    // SAFETY: as above.
    let map =
        unsafe { phys_bytes(memmap, entries.min(128) * 24) }.expect("PVH memory map out of reach");
    for e in map.as_chunks::<24>().0 {
        if le32(e, 16) == 1 {
            ram.add(le64(e, 0), le64(e, 0).saturating_add(le64(e, 8)));
        }
    }
    assert!(
        !ram.as_slice().is_empty(),
        "PVH memory map describes no RAM"
    );
    RAM.call_once(|| ram);

    let cmdline = *CMDLINE.call_once(|| {
        // SAFETY: boot CPU, single use; the source is read up to its NUL or
        // the buffer size, whichever comes first.
        unsafe {
            let buf = &mut *CMDLINE_BUFFER.0.get();
            let mut len = 0;
            if let Some(src) = phys_bytes(cmdline_at, buf.len()) {
                len = src.iter().position(|&b| b == 0).unwrap_or(src.len());
                buf[..len].copy_from_slice(&src[..len]);
            }
            core::str::from_utf8(&buf[..len]).unwrap_or("")
        }
    });
    let payload = (modules > 0)
        // SAFETY: as above.
        .then(|| unsafe { phys_bytes(modlist, 32) })
        .flatten()
        .map(|m| (PhysAddr(le64(m, 0)), le64(m, 8) as usize))
        .filter(|&(_, len)| len > 0)
        .or_else(|| boot::payload_from_cmdline(cmdline, &ram));

    // A PC's old interrupt controllers are masked before the APIC stops
    // listening to them. One that raised its line before (the timer, 18
    // times a second, from the reset on) would leave the CPU with an
    // interrupt that nobody gives a number to: QEMU makes a general
    // protection fault of it at the first `sti`. The contract's machine has
    // neither of them, and ignores these.
    // SAFETY: writing the masks of the two 8259, whose interrupts are not
    // used.
    unsafe {
        super::outb(0x21, 0xff);
        super::outb(0xa1, 0xff);
    }
    let boot_apic_id = apic::init_cpu();
    let rsdp = if rsdp != 0 { rsdp } else { scan_for_rsdp() };
    let cpus = find_cpus(rsdp, boot_apic_id);
    let pci = find_pci(rsdp);

    // Free memory: RAM without the first megabyte (firmware tables, the
    // start-up code of the other CPUs), the kernel image and the payload.
    let mut free = ram;
    free.remove(0, 0x10_0000);
    // SAFETY: reading addresses the linker wrote.
    let image_start = unsafe { jk_boot_symbols[5] };
    free.remove(image_start, image_phys(&raw const __kernel_end as usize));
    if let Some((at, len)) = payload {
        free.remove(at.0, at.0 + len as u64);
    }
    boot::set_free(free);

    build_page_tables(&ram);
    super::init_time();
    apic::init_timer();
    apic::set_timer(None);
    ONLINE_MASK.fetch_or(1, Ordering::AcqRel);
    cpu::mark_online();

    // Neither a seed nor a clock comes with the machine: the CPU gives
    // random numbers and the control channel gives the time.
    upcall::jk_main(BOOT_INFO.call_once(|| BootInfo {
        ram,
        cmdline,
        payload,
        cpus,
        seed: boot::Seed::from_bytes(&[]),
        wall_clock: None,
        pci,
    }))
}

/// Replaces the boot tables: all memory up to the end of RAM in the direct
/// map without execute permission, the kernel image with each section's own
/// permissions, and no identity mapping.
fn build_page_tables(ram: &Regions) {
    let sym = |s: *const u8| s as usize;
    let (text, text_end, rodata, rodata_end, data, end) = (
        sym(&raw const __text_start),
        sym(&raw const __text_end),
        sym(&raw const __rodata_start),
        sym(&raw const __rodata_end),
        sym(&raw const __data_start),
        sym(&raw const __kernel_end),
    );
    let root = paging::init_kernel_root();
    // The firmware's tables sit between RAM ranges, so map everything below
    // the end of RAM. The read-only part of the image gets no writable alias.
    let top = ram.as_slice().iter().map(|r| r.end).max().unwrap_or(0);
    let mut direct = Regions::new();
    direct.add(0, top);
    direct.remove(image_phys(text), image_phys(rodata_end));
    for r in direct.as_slice() {
        paging::kernel_map(
            PHYS_OFFSET + r.start as usize,
            r.start,
            r.len() as usize,
            Prot::READ | Prot::WRITE,
            true,
        );
    }
    paging::kernel_map(
        text,
        image_phys(text),
        text_end - text,
        Prot::READ | Prot::EXEC,
        false,
    );
    paging::kernel_map(
        rodata,
        image_phys(rodata),
        rodata_end - rodata,
        Prot::READ,
        false,
    );
    paging::kernel_map(
        data,
        image_phys(data),
        end - data,
        Prot::READ | Prot::WRITE,
        false,
    );
    // Every address space copies the kernel half of this root when it is
    // created, so the entries of the areas that grow later must exist now.
    paging::kernel_reserve_root_entry(KSTACK_BASE);
    paging::kernel_reserve_root_entry(MMIO_BASE);
    super::write_cr3(root);
}

/// What a secondary CPU needs before it can run Rust.
struct SecondaryBoot {
    id: usize,
}

#[unsafe(no_mangle)]
extern "C" fn jk_hal_secondary_start(record: &'static SecondaryBoot) -> ! {
    init_cpu(record.id);
    apic::init_cpu();
    apic::set_timer(None);
    ONLINE_MASK.fetch_or(1 << record.id, Ordering::AcqRel);
    cpu::mark_online();
    upcall::jk_secondary_main()
}

fn delay_ns(ns: u64) {
    let end = super::now_ns() + ns;
    while super::now_ns() < end {
        core::hint::spin_loop();
    }
}

pub(crate) fn start_secondaries() {
    let cpus = BOOT_INFO.get().map_or(1, |b| b.cpus);
    if cpus <= 1 {
        return;
    }
    const AP_BASE: u64 = 0x8000;
    // SAFETY: reading addresses the linker wrote.
    let [start, end, stack, arg, entry, _, root] = unsafe { jk_boot_symbols };
    // SAFETY: the first megabyte is kept out of the allocator for this; the
    // source is the kernel image; both are in the direct map.
    unsafe {
        core::ptr::copy_nonoverlapping(
            PhysAddr(start).as_ptr::<u8>(),
            PhysAddr(AP_BASE).as_ptr::<u8>(),
            (end - start) as usize,
        );
    }
    let slot = |sym: u64| PhysAddr(AP_BASE + (sym - start)).as_ptr::<u64>();
    for id in 1..cpus {
        let Some(stack_top) = thread::alloc_boot_stack() else {
            break;
        };
        let record = Box::leak(Box::new(SecondaryBoot { id }));
        // SAFETY: writing the copy's parameter slots; the CPU that reads
        // them has not been started yet.
        unsafe {
            slot(stack).write_volatile(stack_top as u64);
            slot(arg).write_volatile(record as *const _ as u64);
            slot(entry).write_volatile(jk_ap_high as *const () as u64);
            slot(root).write_volatile(paging::kernel_root());
        }
        let before = cpu::online();
        let apic_id = cpu::slot(id).arch.apic_id.get();
        apic::send_init(apic_id);
        delay_ns(10_000_000);
        for _ in 0..2 {
            if cpu::online() != before {
                break;
            }
            apic::send_startup(apic_id, (AP_BASE >> 12) as u8);
            let deadline = super::now_ns() + 500_000_000;
            while cpu::online() == before && super::now_ns() < deadline {
                core::hint::spin_loop();
            }
        }
        if cpu::online() == before {
            crate::println!("jk: CPU {id} (APIC id {apic_id}) did not come up");
        }
    }
}
